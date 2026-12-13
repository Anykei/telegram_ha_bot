//! Check the callback deadline at the real Telegram polling/Dispatcher boundary.
use crate::bot::{html_ui::transport, router::Payload, State};
use crate::models::{AppConfig, UiMessageMode};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use teloxide::{dispatching::dialogue::InMemStorage, prelude::*, update_listeners::UpdateListener};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::time::timeout;

const BLOCKED_USER: u64 = 42;
const HEALTHY_USER: u64 = 43;
const ANCHOR: i32 = 7;
const LIMIT: Duration = Duration::from_secs(9);

fn person(user: u64) -> Value {
    json!({"id": user, "is_bot": false, "first_name": "Test"})
}

fn chat(user: u64) -> Value {
    json!({"id": user, "type": "private"})
}

fn widget(update: u32, user: u64, query: &str) -> Value {
    json!({"update_id": update, "widget_query": {
        "id": query, "from": person(user), "chat": chat(user),
        "message_id": ANCHOR, "type": {"type": "data"}, "data": "r1:home"
    }})
}

fn classic(update: u32, query: &str) -> Value {
    json!({"update_id": update, "callback_query": {
        "id": query, "from": person(BLOCKED_USER), "chat_instance": "fixture-chat",
        "data": "fixture-invalid-classic-route", "message": {
            "message_id": ANCHOR, "date": 1, "chat": chat(BLOCKED_USER), "text": "Old menu"
        }
    }})
}

#[derive(Debug)]
struct Call {
    method: String,
    body: Value,
}

impl Call {
    fn widget_data(&self, query: &str) -> Option<Value> {
        if self.method == "answerwidgetquery" && self.body["widget_query_id"] == query {
            Some(serde_json::from_str(self.body["data"].as_str().unwrap()).unwrap())
        } else {
            None
        }
    }
}

struct FakeBotApi {
    bot: Bot,
    batches: mpsc::UnboundedSender<Vec<Value>>,
    calls: mpsc::UnboundedReceiver<Call>,
    preceding: Arc<Notify>,
    release: Arc<Notify>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for FakeBotApi {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeBotApi {
    async fn start() -> Result<Self> {
        let server = TcpListener::bind("127.0.0.1:0").await?;
        let client = teloxide::net::default_reqwest_settings()
            .no_proxy()
            .build()?;
        let bot = Bot::with_client("123:test", client)
            .set_api_url(format!("http://{}", server.local_addr()?).parse()?);
        let (batches, batch_queue) = mpsc::unbounded_channel();
        let (record, calls) = mpsc::unbounded_channel();
        let preceding = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let server = tokio::spawn({
            let batches = Arc::new(Mutex::new(batch_queue));
            let preceding = preceding.clone();
            let release = release.clone();
            async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        next = server.accept() => {
                            let Ok((socket, _)) = next else { break };
                            let batches = batches.clone();
                            let record = record.clone();
                            let preceding = preceding.clone();
                            let release = release.clone();
                            connections.spawn(async move {
                                serve(socket, &batches, &record, &preceding, &release).await
                            });
                        }
                        done = connections.join_next(), if !connections.is_empty() => {
                            if let Some(Ok(Err(error))) = done {
                                // Dispatcher shutdown can abandon an empty long poll.
                                assert!(error.is::<std::io::Error>(), "Bad mock exchange: {error:#}");
                            }
                        }
                    }
                }
            }
        });
        Ok(Self {
            bot,
            batches,
            calls,
            preceding,
            release,
            server,
        })
    }

    async fn calls_until(
        &mut self,
        calls: &mut Vec<Call>,
        matches: impl Fn(&Call) -> bool,
    ) -> Result<()> {
        timeout(LIMIT, async {
            while !calls.iter().any(&matches) {
                calls.push(self.calls.recv().await.context("Mock Telegram stopped")?);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| format!("Mock Telegram call missing; saw {calls:?}"))??;
        Ok(())
    }
}

async fn serve(
    socket: TcpStream,
    batches: &Mutex<mpsc::UnboundedReceiver<Vec<Value>>>,
    record: &mpsc::UnboundedSender<Call>,
    preceding: &Notify,
    release: &Notify,
) -> Result<()> {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    if socket.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let method = line
        .split_whitespace()
        .nth(1)
        .and_then(|path| path.rsplit('/').next())
        .context("No Telegram method")?
        .to_ascii_lowercase();
    let mut length = 0;
    loop {
        line.clear();
        if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
            break;
        }
        if let Some((header, value)) = line.split_once(':') {
            if header.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse()?;
            }
        }
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).await?;
    let body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    let result = match method.as_str() {
        "getme" => json!({
            "id": 123, "is_bot": true, "first_name": "Test", "username": "fixture_bot",
            "can_join_groups": false, "can_read_all_group_messages": false,
            "supports_inline_queries": false, "has_main_web_app": false
        }),
        "getupdates" => json!(
            timeout(Duration::from_millis(100), batches.lock().await.recv())
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
        ),
        "answercallbackquery" if body["callback_query_id"] == "preceding" => {
            preceding.notify_one();
            release.notified().await;
            json!(true)
        }
        "answercallbackquery" | "answerwidgetquery" | "deletemessage" => json!(true),
        "sendwidget" => {
            let user = body["chat_id"].as_u64().context("No widget chat")?;
            json!({"message_id": 1000 + user, "date": 1, "chat": chat(user)})
        }
        _ => anyhow::bail!("Unexpected Telegram method {method}"),
    };
    let reply = json!({"ok": true, "result": result}).to_string();
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
    socket.get_mut().write_all(response.as_bytes()).await?;
    if !matches!(method.as_str(), "getme" | "getupdates") {
        let _ = record.send(Call { method, body });
    }
    Ok(())
}

async fn persisted_home(config: &AppConfig, user: u64) -> Result<()> {
    use crate::db;
    db::add_user(user, &config.db).await?;
    db::interface::set(user, db::interface::InterfaceMode::Html, &config.db).await?;
    let generation = db::admission_generation(user, &config.db)
        .await?
        .context("No admission")?;
    db::save_user_session(
        user,
        ANCHOR,
        &Payload::Home.to_string(),
        UiMessageMode::Html,
        chrono::Utc::now(),
        &generation,
        &config.db,
    )
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum BlockedBy {
    SameChat,
    Admission,
}

async fn check_pre_dispatch_widget_deadline(blocked_by: BlockedBy) -> Result<()> {
    let mut config = crate::test_support::config().await;
    let storage_owner = if matches!(blocked_by, BlockedBy::Admission) {
        let owner = crate::core::cameras::TemporaryMedia::new()?;
        let path = owner.path().with_file_name("admission.sqlite");
        Arc::get_mut(&mut config).unwrap().db =
            crate::db::init(&path, std::path::Path::new("migrations")).await?;
        Some(owner)
    } else {
        None
    };
    Arc::get_mut(&mut config).unwrap().html_ui.enabled = true;
    persisted_home(&config, BLOCKED_USER).await?;
    persisted_home(&config, HEALTHY_USER).await?;
    let mut api = FakeBotApi::start().await?;
    let mut dispatcher =
        teloxide::dispatching::Dispatcher::builder(api.bot.clone(), crate::bot::schema())
            .worker_queue_size(1)
            .dependencies(dptree::deps![config.clone(), InMemStorage::<State>::new()])
            .build();
    let mut listener = transport::listener(api.bot.clone(), config.html_ui.ingress.clone(), || {
        panic!("Widget polling unexpectedly disabled")
    });
    let stop = listener.stop_token();
    let mut dispatcher_task = tokio::task::JoinSet::new();
    dispatcher_task.spawn(async move {
        dispatcher
            .try_dispatch_with_listener(
                listener,
                teloxide::error_handlers::LoggingErrorHandler::new(),
            )
            .await
    });

    let writer = if storage_owner.is_some() {
        Some(config.db.begin_with("BEGIN IMMEDIATE").await?)
    } else {
        None
    };
    let batch = match blocked_by {
        BlockedBy::SameChat => vec![
            classic(1, "preceding"),
            widget(2, HEALTHY_USER, "healthy"),
            // The one-item Dispatcher queue fills before the raw widget at the tail can yield.
            classic(3, "queued"),
            classic(4, "worker-queue-full"),
            widget(5, BLOCKED_USER, "busy"),
            classic(6, "drained"),
        ],
        BlockedBy::Admission => vec![widget(1, BLOCKED_USER, "busy")],
    };
    api.batches.send(batch)?;
    if matches!(blocked_by, BlockedBy::SameChat) {
        timeout(LIMIT, api.preceding.notified())
            .await
            .context("Previous Classic callback did not reach the Telegram barrier")?;
    } else {
        timeout(LIMIT, async {
            // Only the blocked widget has been delivered. Its admission sets
            // the dialogue generation before the SQLite write can block.
            while !config.dialogue_generations.contains_key(&BLOCKED_USER)
                || config.admission_lifecycle.try_lock().is_ok()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("Widget did not reach admission while the SQLite writer was held")?;
    }
    let mut calls = Vec::new();
    api.calls_until(&mut calls, |call| call.widget_data("busy").is_some())
        .await?;
    assert_eq!(
        calls.iter().find_map(|call| call.widget_data("busy")),
        Some(json!({"busy":true}))
    );
    assert!(!calls
        .iter()
        .any(|call| call.body["callback_query_id"] == "drained"));
    if matches!(blocked_by, BlockedBy::SameChat) {
        api.calls_until(&mut calls, |call| call.widget_data("healthy").is_some())
            .await?;
        api.release.notify_one();
    }
    if let Some(writer) = writer {
        assert!(
            config.admission_lifecycle.try_lock().is_err(),
            "Admission finished before the blocked widget received its busy reply"
        );
        writer
            .rollback()
            .await
            .context("Release the SQLite writer")?;
        api.batches.send(vec![
            classic(2, "drained"),
            widget(3, HEALTHY_USER, "healthy"),
        ])?;
    }

    api.calls_until(&mut calls, |call| {
        call.body["callback_query_id"] == "drained"
    })
    .await?;
    api.calls_until(&mut calls, |call| call.widget_data("healthy").is_some())
        .await?;
    assert_eq!(
        calls.iter().find_map(|call| call.widget_data("healthy")),
        Some(json!({"accepted":true}))
    );
    api.calls_until(&mut calls, |call| {
        call.method == "deletemessage" && call.body["chat_id"] == HEALTHY_USER
    })
    .await?;

    // The listener's stop flag is durable, and joining the dispatcher waits
    // for its chat workers. Teloxide's shutdown acknowledgement can be missed.
    stop.stop();
    let result = timeout(LIMIT, dispatcher_task.join_next())
        .await
        .context("Dispatcher did not drain after stopping its listener")?
        .context("Dispatcher task was not spawned")?;
    result
        .context("Dispatcher task failed")?
        .context("Mock Telegram dispatcher failed")?;
    calls.extend(std::iter::from_fn(|| api.calls.try_recv().ok()));
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.widget_data("busy").is_some())
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.widget_data("healthy").is_some())
            .count(),
        1
    );
    let sends: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "sendwidget")
        .map(|call| call.body["chat_id"].as_u64().unwrap())
        .collect();
    assert_eq!(sends, vec![HEALTHY_USER]);
    let saved: i32 = sqlx::query_scalar("SELECT last_menu_id FROM users WHERE id=?")
        .bind(BLOCKED_USER as i64)
        .fetch_one(&config.db)
        .await?;
    assert_eq!(saved, ANCHOR);
    if storage_owner.is_some() {
        config.db.close().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_poll_budget_answers_while_same_chat_dispatcher_is_blocked() -> Result<()> {
    check_pre_dispatch_widget_deadline(BlockedBy::SameChat).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_poll_budget_answers_while_admission_is_waiting_for_sqlite() -> Result<()> {
    check_pre_dispatch_widget_deadline(BlockedBy::Admission).await
}
