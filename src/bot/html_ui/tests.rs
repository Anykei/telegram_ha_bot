use super::super::personal::PersonalPayload;
use super::super::router::{router, AdminPayload, CameraPayload, ControlPayload, DeviceCmd};
use super::*;
use serde_json::{json, Value};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[path = "release_tests.rs"]
mod release_tests;

#[path = "recovery_tests.rs"]
mod recovery_tests;

#[path = "live_tests.rs"]
mod live_tests;

#[derive(Default)]
struct FakeHa {
    calls: Mutex<Vec<String>>,
    service_data: Mutex<Vec<Value>>,
    states: Mutex<HashMap<String, String>>,
    attributes: Mutex<HashMap<String, crate::ha::models::EntityAttributes>>,
    fail_reads: std::sync::atomic::AtomicBool,
    fail_service: std::sync::atomic::AtomicBool,
    pause_next_service: std::sync::atomic::AtomicBool,
    service_started: tokio::sync::Notify,
    release_service: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl crate::ha::HomeAssistantClient for FakeHa {
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
    async fn fetch_rooms(&self) -> Result<Vec<crate::ha::Room>> {
        Ok(vec![])
    }
    async fn fetch_history(
        &self,
        _: &str,
        _: u32,
        _: i32,
    ) -> Result<crate::ha::client::HistoryResult> {
        anyhow::bail!("No history")
    }
    async fn fetch_states_by_ids(&self, ids: &[String]) -> Result<Vec<crate::ha::models::Entity>> {
        anyhow::ensure!(!self.fail_reads.load(Ordering::Relaxed), "HA unavailable");
        Ok(ids
            .iter()
            .map(|id| crate::ha::models::Entity {
                entity_id: id.clone(),
                name: "Свет в гостиной".into(),
                state: self
                    .states
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "off".into()),
                device_class: None,
                attributes: self
                    .attributes
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect())
    }
    async fn fetch_action_entities(&self) -> Result<Vec<crate::ha::models::Entity>> {
        Ok(vec![])
    }
    async fn call_service(&self, domain: &str, service: &str, entity: &str) -> Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{domain}:{service}:{entity}"));
        if self.pause_next_service.swap(false, Ordering::SeqCst) {
            self.service_started.notify_one();
            self.release_service.notified().await;
        }
        anyhow::ensure!(
            !self.fail_service.load(Ordering::Relaxed),
            "Service response lost"
        );
        Ok(())
    }
    async fn call_service_with_data(
        &self,
        domain: &str,
        service: &str,
        entity: &str,
        data: Value,
    ) -> Result<()> {
        self.service_data.lock().unwrap().push(data);
        self.call_service(domain, service, entity).await
    }
}
async fn config() -> Result<(Arc<AppConfig>, Arc<FakeHa>)> {
    let mut config = crate::test_support::config().await;
    let ha = Arc::new(FakeHa::default());
    let value = Arc::get_mut(&mut config).unwrap();
    value.html_ui.enabled = true;
    value.ha_client = ha.clone();
    db::add_user(1, &config.db).await?;
    let generation = db::admission_generation(1, &config.db).await?.unwrap();
    db::record_user_activity(1, &generation, chrono::Utc::now(), &config.db).await?;
    db::rooms::sync_rooms_from_ha("living", "Гостиная", &config.db).await?;
    db::devices::sync_device(
        "light.living",
        "living",
        "Свет в гостиной",
        "light",
        &config.db,
    )
    .await?;
    sqlx::query("DELETE FROM hidden_entities")
        .execute(&config.db)
        .await?;
    db::interface::set(1, db::interface::InterfaceMode::Html, &config.db).await?;
    Ok((config, ha))
}

type UploadedFile = (String, Vec<u8>);

struct FakeTelegram {
    bot: Bot,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    uploads: Arc<Mutex<Vec<UploadedFile>>>,
    failures: Arc<Mutex<Vec<String>>>,
    update_batches: Arc<Mutex<std::collections::VecDeque<Vec<Value>>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for FakeTelegram {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl FakeTelegram {
    async fn new() -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let recorded_uploads = uploads.clone();
        let failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let failing = failures.clone();
        let update_batches = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let pending_updates = update_batches.clone();
        let task = tokio::spawn(async move {
            let mut id = 10;
            while let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_err() {
                    break;
                }
                let method = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string();
                let mut length = 0;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                    recorded_uploads
                        .lock()
                        .unwrap()
                        .push((method.clone(), bytes));
                    json!({})
                });
                recorded.lock().unwrap().push((method.clone(), body));
                let fail = {
                    let mut methods = failing.lock().unwrap();
                    methods
                        .iter()
                        .position(|m| m.eq_ignore_ascii_case(&method))
                        .map(|index| methods.remove(index))
                        .is_some()
                };
                id += 1;
                let result = if method == "getUpdates" {
                    json!(pending_updates
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_default())
                } else if method.to_ascii_lowercase().starts_with("send")
                    || method.to_ascii_lowercase().starts_with("editmessage")
                {
                    json!({"message_id":id,"date":1,"chat":{"id":1,"type":"private"},"text":"Test"})
                } else {
                    json!(true)
                };
                let body = if fail {
                    json!({"ok":false,"description":"simulated failure"})
                } else {
                    json!({"ok":true,"result":result})
                }
                .to_string();
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let bot = Bot::with_client(
            "123:test",
            teloxide::net::default_reqwest_settings()
                .no_proxy()
                .build()?,
        )
        .set_api_url(format!("http://{address}").parse()?);
        Ok(Self {
            bot,
            calls,
            uploads,
            failures,
            update_batches,
            task,
        })
    }
    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
    fn fail_next(&self, method: &str) {
        self.failures.lock().unwrap().push(method.to_owned());
    }
    fn clear(&self) {
        self.calls.lock().unwrap().clear();
        self.uploads.lock().unwrap().clear();
    }
}
fn query(session: &WidgetSession, key: &str) -> CallbackQuery {
    let raw = json!({"update_id":1,"widget_query":{"id":"42","from":{"id":1,"is_bot":false,"first_name":"Test"},"chat":{"id":1,"type":"private"},"message_id":session.message,"data":format!("r1:{}:{key}",session.pages[0].rev)}});
    let teloxide::types::UpdateKind::CallbackQuery(q) = transport::normalize(&raw).unwrap().kind
    else {
        panic!()
    };
    q
}
async fn publish(
    fake: &FakeTelegram,
    config: &Arc<AppConfig>,
    payload: Payload,
) -> Result<WidgetSession> {
    let view = router(payload, 1, config.clone()).await?;
    assert!(
        handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view, config.clone(), None).await?
    );
    Ok(config
        .html_ui
        .sessions
        .get(&1)
        .context("No HTML session")?
        .clone())
}

#[test]
fn normalization_preserves_original_sender_and_chat_for_admission_filters() -> Result<()> {
    let raw = json!({"update_id":3,"widget_query":{"id":"q","from":{"id":7,"is_bot":false,"first_name":"U"},"chat":{"id":8,"type":"private"},"message_id":12,"data":"x"}});
    let update = transport::normalize(&raw)?;
    assert!(!crate::bot::is_verified_private_update(&update));
    let mut raw = raw;
    raw["widget_query"]["chat"]["id"] = json!(7);
    assert!(crate::bot::is_verified_private_update(
        &transport::normalize(&raw)?
    ));
    raw["widget_query"]["chat"]["type"] = json!("group");
    raw["widget_query"]["chat"]["title"] = json!("G");
    assert!(!crate::bot::is_verified_private_update(
        &transport::normalize(&raw)?
    ));
    raw["widget_query"]["inline_message_id"] = json!("inline");
    assert!(transport::normalize(&raw).is_err());
    Ok(())
}

#[tokio::test]
async fn polling_delivers_both_interfaces_and_advances_past_invalid_updates() -> Result<()> {
    use futures_util::StreamExt;
    use teloxide::{
        types::UpdateKind,
        update_listeners::{AsUpdateStream, UpdateListener},
    };

    let fake = FakeTelegram::new().await?;
    let user = json!({"id":7,"is_bot":false,"first_name":"Test"});
    let chat = json!({"id":7,"type":"private"});
    let message = json!({"message_id":12,"date":1,"chat":chat,"from":user,"text":"/start"});
    fake.update_batches.lock().unwrap().extend([
        vec![
            json!({"update_id":10,"future_update":{}}),
            json!({"update_id":11,"message":{"text":"malformed"}}),
            json!({"update_id":12,"callback_query":{"id":"classic","from":user,
                "chat_instance":"chat","data":"route","message":message}}),
            json!({"update_id":13,"widget_query":{"id":"widget","from":user,
                "chat":chat,"message_id":12,"data":"opaque-key"}}),
            json!({"update_id":14,"message":message}),
            json!({"update_id":15,"widget_query":{"id":"invalid","message_id":12}}),
            json!({"update_id":16,"future_update":{}}),
        ],
        vec![json!({"update_id":17,"message":message})],
    ]);
    let mut listener = transport::listener(fake.bot.clone(), Arc::default(), || {});
    let stop = listener.stop_token();
    let updates = listener.as_stream();
    futures_util::pin_mut!(updates);
    let mut received = Vec::new();
    for id in [12, 13, 14, 17] {
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), updates.next())
            .await?
            .context("Polling stopped unexpectedly")??;
        assert_eq!(update.id.0, id);
        assert!(crate::bot::is_verified_private_update(&update));
        received.push(update.kind);
    }
    assert!(
        matches!(&received[0], UpdateKind::CallbackQuery(q) if !is_widget(q) && q.data.as_deref() == Some("route"))
    );
    assert!(
        matches!(&received[1], UpdateKind::CallbackQuery(q) if is_widget(q) && q.data.as_deref() == Some("opaque-key"))
    );
    assert!(matches!(&received[2], UpdateKind::Message(m) if m.text() == Some("/start")));
    let denied = json!({"widget_query_id":"invalid","data":"{\"denied\":true}"});
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !fake
            .calls()
            .iter()
            .any(|(method, body)| method == "answerWidgetQuery" && body == &denied)
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    stop.stop();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), updates.next())
            .await?
            .is_none()
    );

    let calls = fake.calls();
    let polls = calls
        .iter()
        .filter(|(method, _)| method == "getUpdates")
        .collect::<Vec<_>>();
    assert_eq!(polls.len(), 2);
    assert_eq!(polls[0].1["offset"], 0);
    assert_eq!(polls[1].1["offset"], 17);
    assert_eq!(
        polls[1].1["allowed_updates"],
        json!(["message", "callback_query", "widget_query"])
    );
    Ok(())
}

fn assert_buttons_preserved(view: &View, prepared: &presentation::Prepared) -> Result<()> {
    let original = view.kb.inline_keyboard.iter().flatten().collect::<Vec<_>>();
    let rendered = prepared
        .pages
        .iter()
        .flat_map(|p| p.rows.iter().flatten())
        .collect::<Vec<_>>();
    for button in rendered
        .iter()
        .filter(|b| !prepared.actions.contains_key(&b.key))
    {
        let index: usize = button
            .key
            .strip_prefix('p')
            .context("Non-page synthetic action")?
            .parse()?;
        assert!(index < prepared.pages.len());
        assert!(
            matches!(button.kind.as_str(), "nav" | "status"),
            "Synthetic page links must remain read-only"
        );
    }
    let rendered = rendered
        .into_iter()
        .filter(|b| prepared.actions.contains_key(&b.key))
        .collect::<Vec<_>>();
    assert_eq!(
        prepared.actions.len(),
        original.len() + usize::from(prepared.actions.contains_key("back"))
    );
    if let Some(back) = prepared.actions.get("back") {
        assert_eq!(
            Some(back),
            crate::bot::screen_structure::parent(view).as_ref()
        );
    }
    let mut order = Vec::new();
    for (index, button) in original.iter().enumerate() {
        let key = format!("a{index}");
        let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) = &button.kind else {
            panic!("Unexpected non-callback")
        };
        assert_eq!(prepared.actions[&key], Payload::from_string(data)?);
        if let Some(visible) = rendered.iter().find(|b| b.key == key) {
            assert_eq!(
                visible.text,
                if prepared.pages[0].bounded {
                    presentation::bounded_label(
                        view.html_button_labels.get(data).unwrap_or(&button.text),
                    )
                } else {
                    view.html_button_labels
                        .get(data)
                        .unwrap_or(&button.text)
                        .clone()
                }
            );
            order.push(key);
        } else {
            assert!(
                prepared
                    .pages
                    .iter()
                    .any(|p| p.back.as_deref() == Some(&key))
                    || presentation::is_source_pager_button(view, index)
                    || (prepared.actions[&key] == Payload::Home
                        && presentation::redundant_home(view))
                    || presentation::redundant_detail_action(view, &prepared.actions[&key])
                    || crate::bot::screen_structure::parent(view).as_ref()
                        == Some(&prepared.actions[&key])
                    || original[..index].iter().any(|b| b.kind == button.kind)
                    || (button.text == crate::i18n::t(view.lang, "control.refresh")
                        && prepared.actions[&key] == view.payload.for_refresh()),
                "Missing action: {} on {:?}",
                button.text,
                view.payload
            );
        }
    }
    assert_eq!(
        rendered.iter().map(|b| b.key.clone()).collect::<Vec<_>>(),
        order
    );
    let mut seen = std::collections::HashSet::new();
    let parent = crate::bot::screen_structure::parent(view);
    for button in &rendered {
        let target = &prepared.actions[&button.key];
        assert!(
            seen.insert(target.to_string()),
            "Duplicate action on {:?}: {target:?}",
            view.payload
        );
        if presentation::redundant_home(view) {
            assert_ne!(
                target,
                &Payload::Home,
                "Home must not duplicate the main card or header"
            );
        }
        if parent.is_some() {
            assert_ne!(Some(target), parent.as_ref(), "Back belongs in the header");
        }
    }
    Ok(())
}

#[tokio::test]
async fn real_routes_keep_every_action_and_every_text_byte_within_telegram_limits() -> Result<()> {
    let (config, ha) = config().await?;
    for payload in [
        Payload::Home,
        Payload::Control(ControlPayload::ListRooms),
        Payload::Control(ControlPayload::RoomDetail { room: 1 }),
        Payload::Personal(PersonalPayload::Settings),
        Payload::Personal(PersonalPayload::Interface),
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 }),
        Payload::Help,
        Payload::Admin(AdminPayload::ListActions),
        Payload::Camera(CameraPayload::ListCameras),
    ] {
        let home = matches!(payload, Payload::Home);
        let mut view = router(payload, 1, config.clone()).await?;
        view.notifications = vec![crate::core::HeaderItem {
            label: "Общие события".into(),
            value: "Маркер статуса дома".into(),
            ..Default::default()
        }];
        let prepared = presentation::prepare(&view, "a".repeat(32), 1)?;
        assert_buttons_preserved(&view, &prepared)?;
        let body = prepared
            .pages
            .iter()
            .map(|p| p.body.as_str())
            .collect::<String>();
        assert!(body.contains(&view.text));
        let rendered = serde_json::to_string(&prepared.pages)?;
        assert_eq!(rendered.contains("Маркер статуса дома"), home);
        assert_eq!(view.notifications.len(), 1);
        for page in &prepared.pages {
            assert!(page.json()?.len() <= 1000);
            assert!(serde_json::to_string(&json!({"page":page}))?.len() <= 1024);
            assert!(page.rows.iter().all(|row| row.len() <= 2));
        }
    }
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn more_than_five_room_controls_share_a_page_across_command_phases() -> Result<()> {
    let (config, ha) = config().await?;
    for index in 1..6 {
        db::devices::sync_device(
            &format!("light.extra_{index}"),
            "living",
            &format!("Лампа {index}"),
            "light",
            &config.db,
        )
        .await?;
    }
    sqlx::query("DELETE FROM hidden_entities")
        .execute(&config.db)
        .await?;
    let view = router(
        Payload::Control(ControlPayload::RoomDetail { room: 1 }),
        1,
        config.clone(),
    )
    .await?;
    let ready = presentation::prepare(&view, "a".repeat(32), 1)?;
    assert_eq!(ready.pages[0].kind, "room");
    for row in ready.pages[0]
        .rows
        .iter()
        .filter(|row| row.iter().any(|b| b.kind == "action"))
    {
        assert_eq!(row.len(), 2);
        assert_eq!(row[0].text.lines().count(), 2);
        assert_eq!(row[0].text.lines().nth(1), Some("ВЫКЛ"));
        assert_eq!(row[1].text, "💡\nВключить");
    }
    assert!(
        view.kb
            .inline_keyboard
            .iter()
            .flatten()
            .all(|b| !b.text.contains('\n')),
        "Classic labels must retain their original presentation"
    );
    assert!(ready.pages[0].rows.len() > 5);
    assert_eq!(
        ready.pages[0]
            .rows
            .iter()
            .flatten()
            .filter(|b| b.kind == "action")
            .count(),
        6,
        "All six devices can be controlled from the first server page"
    );
    let keys = |pages: &[presentation::Page]| {
        pages
            .iter()
            .map(|p| {
                p.rows
                    .iter()
                    .flatten()
                    .map(|b| b.key.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let devices: Vec<i64> = sqlx::query_scalar("SELECT id FROM devices WHERE room_id=1")
        .fetch_all(&config.db)
        .await?;
    for phase in ["wait", "uncertain"] {
        let pending = devices.iter().map(|id| (*id, phase)).collect();
        let prepared = presentation::prepare_with_pending(&view, "b".repeat(32), 2, &pending)?;
        assert_eq!(
            keys(&ready.pages),
            keys(&prepared.pages),
            "Command phase must not move controls"
        );
        assert_buttons_preserved(&view, &prepared)?;
        for page in &prepared.pages {
            assert!(page.json()?.len() <= 1000);
            assert!(serde_json::to_string(&json!({"page":page}))?.len() <= 1024);
        }
    }
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn widget_capacity_rejection_keeps_the_same_action_retryable() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 }),
    )
    .await?;
    let key = session
        .actions
        .iter()
        .find_map(|(key, action)| {
            matches!(
                action,
                Payload::Control(ControlPayload::QuickAction {
                    cmd: DeviceCmd::TurnOn,
                    ..
                })
            )
            .then_some(key)
        })
        .context("Light turn-on action")?;
    let dialogue = teloxide::dispatching::dialogue::Dialogue::new(
        teloxide::dispatching::dialogue::InMemStorage::new(),
        ChatId(1),
    );
    let press = || {
        handlers::handle_callback(
            fake.bot.clone(),
            query(&session, key),
            config.clone(),
            dialogue.clone(),
            None,
        )
    };
    db::user::with_test_admission_capacity(1, async {
        let held = db::user::reserve_admission_task().unwrap();
        fake.clear();
        press().await?;
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "answerWidgetQuery");
        let answer: Value = serde_json::from_str(calls[0].1["data"].as_str().unwrap())?;
        assert_eq!(
            answer["page"]["alert"],
            crate::i18n::t(session.view.lang, "control.busy")
        );
        assert_eq!(answer["page"]["rev"], session.pages[0].rev);
        assert!(!config.html_ui.sessions.get(&1).unwrap().claimed);
        assert!(ha.calls.lock().unwrap().is_empty());
        assert!(!config.view_updates.contains_key(&1));

        fake.clear();
        assert!(resolve(&fake.bot, &query(&session, "p0"), &config)
            .await?
            .is_none());
        assert!(fake
            .calls()
            .iter()
            .any(|(method, _)| method == "editMessageWidgetData"));
        drop(held);
        db::wait_admission_tasks().await;
        press().await?;
        db::wait_admission_tasks().await;
        assert_eq!(
            ha.calls.lock().unwrap().as_slice(),
            ["light:turn_on:light.living"]
        );
        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn widget_ack_stays_responsive_during_widget_edit_and_classic_fallback() -> Result<()> {
    use crate::bot::router::control_tests::mock_telegram_responses_with_pauses;
    use std::time::Duration;
    use tokio::sync::Notify;

    for fallback in [false, true] {
        let (config, ha) = config().await?;
        let tap_bot = FakeTelegram::new().await?;
        let card = Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 });
        let initial = publish(&tap_bot, &config, card.clone()).await?;
        let action = Payload::Control(ControlPayload::QuickAction {
            room: 1,
            device: 1,
            cmd: DeviceCmd::TurnOn,
        });
        let tap_key = |session: &WidgetSession| {
            session
                .actions
                .iter()
                .find(|(_, candidate)| *candidate == &action)
                .map(|(key, _)| key.clone())
                .context("Current turn-on action")
        };
        let first = (0, Arc::new(Notify::new()), Arc::new(Notify::new()));
        let second = (1, Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut pauses = vec![first.clone()];
        let responses = if fallback {
            pauses.push(second.clone());
            vec![
                (
                    400,
                    json!({"ok":false,"error_code":400,"description":"Bad Request: widget disabled"}),
                ),
                (
                    200,
                    json!({"ok":true,"result":{"message_id":81,"date":1,
                    "chat":{"id":1,"type":"private"},"text":"Classic"}}),
                ),
                (200, json!({"ok":true,"result":true})),
            ]
        } else {
            vec![(200, json!({"ok":true,"result":true}))]
        };
        let (bot, delivery) =
            mock_telegram_responses_with_pauses(responses, pauses.clone()).await?;
        let worker = tokio::spawn({
            let config = config.clone();
            let context = card.to_string();
            let message = initial.message;
            async move {
                handlers::refresh_current_view(
                    &bot,
                    &config,
                    1,
                    ChatId(1),
                    MessageId(message),
                    &context,
                )
                .await
            }
        });
        let dialogue = handlers::MyDialogue::new(
            teloxide::dispatching::dialogue::InMemStorage::new(),
            ChatId(1),
        );
        for (_, started, release) in pauses {
            tokio::time::timeout(Duration::from_secs(3), started.notified()).await?;
            tap_bot.clear();
            tokio::time::timeout(
                Duration::from_secs(7),
                handlers::handle_callback(
                    tap_bot.bot.clone(),
                    query(&initial, &tap_key(&initial)?),
                    config.clone(),
                    dialogue.clone(),
                    None,
                ),
            )
            .await
            .context("widget acknowledgement while delivery holds the UI lock")??;
            let calls = tap_bot.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "answerWidgetQuery");
            assert_eq!(
                serde_json::from_str::<Value>(calls[0].1["data"].as_str().unwrap())?,
                json!({"busy":true})
            );
            let unchanged = config.html_ui.sessions.get(&1).unwrap();
            assert!(!unchanged.claimed);
            assert_eq!(
                unchanged.pages[unchanged.index].seq,
                initial.pages[initial.index].seq
            );
            assert!(ha.calls.lock().unwrap().is_empty());
            release.notify_one();
        }
        tokio::time::timeout(Duration::from_secs(3), worker).await???;
        let calls = tokio::time::timeout(Duration::from_secs(3), delivery).await???;
        assert!(calls[0]["method"]
            .as_str()
            .unwrap()
            .contains("editMessageWidgetData"));
        let fresh = if fallback {
            assert!(calls[1]["method"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("sendphoto"));
            assert_eq!(config.sessions.get(&1).unwrap().last_menu_id, 81);
            serde_json::from_value(
                json!({"id":"fresh-classic","from":{"id":1,"is_bot":false,"first_name":"Owner"},
                "chat_instance":"private","data":action.to_string(),"message":{"message_id":81,"date":1,
                "chat":{"id":1,"type":"private"},"text":"Classic"}}),
            )?
        } else {
            let current = config.html_ui.sessions.get(&1).unwrap().clone();
            query(&current, &tap_key(&current)?)
        };
        db::user::with_test_admission_capacity(2, async {
            handlers::handle_callback(tap_bot.bot.clone(), fresh, config.clone(), dialogue, None)
                .await?;
            tokio::time::timeout(Duration::from_secs(3), db::wait_admission_tasks()).await?;
            anyhow::Ok(())
        })
        .await?;
        assert_eq!(
            ha.calls.lock().unwrap().as_slice(),
            ["light:turn_on:light.living"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn expired_widget_deadline_keeps_climate_and_current_view_untouched() -> Result<()> {
    use crate::core::climate_control::{TemperatureCommand, TemperatureEnqueueExpired};

    let (config, ha) = config().await?;
    db::devices::sync_device(
        "climate.living",
        "living",
        "Термостат",
        "climate",
        &config.db,
    )
    .await?;
    ha.states
        .lock()
        .unwrap()
        .insert("climate.living".into(), "heat".into());
    ha.attributes.lock().unwrap().insert(
        "climate.living".into(),
        crate::ha::models::EntityAttributes {
            temperature: Some(22.0),
            target_temp_step: Some(0.5),
            min_temp: Some(16.0),
            max_temp: Some(30.0),
            ..Default::default()
        },
    );
    let fake = FakeTelegram::new().await?;
    let original = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 2 }),
    )
    .await?;
    assert!(original.pages[original.index].slider.is_some());
    let navigation = config.begin_view_update(1);
    fake.clear();
    let dialogue = handlers::MyDialogue::new(
        teloxide::dispatching::dialogue::InMemStorage::new(),
        ChatId(1),
    );
    let expired = Instant::now();
    handlers::handle_callback(
        fake.bot.clone(),
        query(&original, "s22500"),
        config.clone(),
        dialogue,
        Some(expired),
    )
    .await?;
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "answerWidgetQuery");
    assert_eq!(
        serde_json::from_str::<Value>(calls[0].1["data"].as_str().unwrap())?,
        json!({"busy":true})
    );
    let current = config.html_ui.sessions.get(&1).unwrap().clone();
    assert_eq!(
        current.pages[current.index].seq,
        original.pages[original.index].seq
    );
    assert!(!current.claimed);
    assert!(!navigation.is_cancelled());
    config.finish_view_update(1, &navigation);

    let rejection = config
        .climate_controls
        .enqueue_before(
            config.clone(),
            1,
            2,
            TemperatureCommand::Step(1),
            Some(expired),
        )
        .await
        .err()
        .context("expired climate requests must be refused")?;
    assert!(rejection.is::<TemperatureEnqueueExpired>());
    config.climate_controls.shutdown().await?;
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn queued_widget_climate_receipt_survives_ack_failure_and_navigation() -> Result<()> {
    let (config, ha) = config().await?;
    db::devices::sync_device(
        "climate.living",
        "living",
        "Термостат",
        "climate",
        &config.db,
    )
    .await?;
    ha.states
        .lock()
        .unwrap()
        .insert("climate.living".into(), "heat".into());
    ha.attributes.lock().unwrap().insert(
        "climate.living".into(),
        crate::ha::models::EntityAttributes {
            temperature: Some(22.0),
            target_temp_step: Some(0.5),
            min_temp: Some(16.0),
            max_temp: Some(30.0),
            ..Default::default()
        },
    );
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 2 }),
    )
    .await?;
    assert!(session.pages[0].slider.is_some());
    let dialogue = teloxide::dispatching::dialogue::Dialogue::new(
        teloxide::dispatching::dialogue::InMemStorage::new(),
        ChatId(1),
    );

    db::user::with_test_admission_capacity(1, async {
        ha.pause_next_service.store(true, Ordering::SeqCst);
        fake.fail_next("answerWidgetQuery");
        handlers::handle_callback(
            fake.bot.clone(),
            query(&session, "s22500"),
            config.clone(),
            dialogue,
            Some(Instant::now() + WIDGET_ACK_PREPARATION_BUDGET),
        )
        .await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ha.service_started.notified(),
        )
        .await?;
        assert!(db::user::reserve_admission_task().is_none());
        let navigation = config.begin_view_update(1);
        let home = publish(&fake, &config, Payload::Home).await?;
        fake.clear();
        ha.release_service.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            db::wait_admission_tasks(),
        )
        .await?;
        config.finish_view_update(1, &navigation);

        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.eq_ignore_ascii_case("sendMessage"));
        assert!(calls[0].1["text"].as_str().unwrap().contains("22.5"));
        assert_eq!(
            config.html_ui.sessions.get(&1).unwrap().message,
            home.message
        );
        assert_eq!(
            ha.calls.lock().unwrap().as_slice(),
            ["climate:set_temperature:climate.living"]
        );
        anyhow::Ok(())
    })
    .await?;
    config.climate_controls.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn opaque_keys_are_bound_to_current_message_and_claimed_once() -> Result<()> {
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(&fake, &config, Payload::Home).await?;
    let (key, payload) = session.actions.iter().next().unwrap();
    let q = query(&session, key);
    assert_eq!(
        resolve(&fake.bot, &q, &config).await?,
        Some(payload.to_string())
    );
    assert_eq!(resolve(&fake.bot, &q, &config).await?, None);
    let stale = query(&session, "forged");
    assert_eq!(resolve(&fake.bot, &stale, &config).await?, None);
    publish(&fake, &config, Payload::Home).await?;
    assert_eq!(resolve(&fake.bot, &q, &config).await?, None);
    Ok(())
}

#[tokio::test]
async fn final_html_header_overflow_switches_to_classic_and_keeps_preference() -> Result<()> {
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    let initial = publish(&fake, &config, Payload::Home).await?;
    let mut view = View {
        html_title: Some("Home".into()),
        payload: Payload::Home,
        ..Default::default()
    };
    for len in 0..=600 {
        view.html_context = Some("x".repeat(len));
        if presentation::prepare(&view, "a".repeat(32), 10).is_err() {
            break;
        }
    }
    assert!(presentation::prepare(&view, "a".repeat(32), 1).is_ok());
    assert!(presentation::prepare(&view, "a".repeat(32), 10).is_err());
    SEQUENCE.fetch_max(10, Ordering::Relaxed);

    fake.clear();
    handlers::update_view(
        &fake.bot,
        ChatId(1),
        MessageId(initial.message),
        1,
        view.clone(),
        config.clone(),
    )
    .await?;
    let replaced_message = {
        let session = config.sessions.get(&1).unwrap();
        assert_eq!(session.ui_message_mode, UiMessageMode::Photo);
        assert_ne!(session.last_menu_id, initial.message);
        session.last_menu_id
    };
    assert!(preferred(&config, 1).await);
    assert!(fake
        .calls()
        .iter()
        .any(|(method, _)| method.eq_ignore_ascii_case("sendPhoto")));
    assert!(!fake
        .calls()
        .iter()
        .any(|(method, _)| method == "editMessageWidgetData"));

    fake.clear();
    handlers::update_view(
        &fake.bot,
        ChatId(1),
        MessageId(replaced_message),
        1,
        view,
        config.clone(),
    )
    .await?;
    assert_eq!(
        config.sessions.get(&1).unwrap().last_menu_id,
        replaced_message
    );
    assert!(fake
        .calls()
        .iter()
        .any(|(method, _)| method.eq_ignore_ascii_case("editMessageMedia")));
    assert!(!fake
        .calls()
        .iter()
        .any(|(method, _)| method.eq_ignore_ascii_case("sendPhoto")));
    Ok(())
}

#[test]
fn html_page_accepts_exact_wire_limit_and_rejects_an_extra_byte() -> Result<()> {
    let prepared = presentation::prepare(&View::default(), "a".repeat(32), 1)?;
    let mut page = prepared.pages.into_iter().next().unwrap();
    page.body = "x".repeat(1000 - page.json()?.len());
    assert_eq!(page.json()?.len(), 1000);
    page.body.push('x');
    assert!(page.json().is_err());
    Ok(())
}

#[tokio::test]
async fn long_classic_fallback_edits_the_existing_text_page() -> Result<()> {
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    let view = View {
        html_context: Some("x".repeat(601)),
        text: "One line of diagnostic data.\n".repeat(200),
        ..Default::default()
    };
    db::interface::set(1, db::interface::InterfaceMode::Classic, &config.db).await?;
    assert!(
        handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view.clone(), config.clone(), None)
            .await?
    );
    let old = MessageId(config.sessions.get(&1).unwrap().last_menu_id);
    db::interface::set(1, db::interface::InterfaceMode::Html, &config.db).await?;
    fake.clear();
    handlers::update_view(&fake.bot, ChatId(1), old, 1, view, config.clone()).await?;

    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.eq_ignore_ascii_case("editMessageText"));
    assert_eq!(calls[0].1["message_id"], old.0);
    assert!(calls[0].1["reply_markup"]["inline_keyboard"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty()));
    let session = config.sessions.get(&1).unwrap();
    assert_eq!(session.last_menu_id, old.0);
    assert!(matches!(
        Payload::from_string(&session.current_context)?,
        Payload::TextPage { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn home_refresh_edits_when_the_ha_warning_appears() -> Result<()> {
    let (mut config, _) = config().await?;
    Arc::get_mut(&mut config).unwrap().ha_current_states =
        Some(Arc::new(crate::ha::CurrentStates::default()));
    let fake = FakeTelegram::new().await?;
    let warning = crate::i18n::t(config.default_language, "system.ha_state_stale");
    let mut before = router(Payload::Home, 1, config.clone()).await?;
    before.notifications.retain(|item| item.value != warning);
    assert!(
        handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, before, config.clone(), None)
            .await?
    );
    let message = MessageId(config.sessions.get(&1).unwrap().last_menu_id);
    fake.clear();

    handlers::refresh_current_view(
        &fake.bot,
        &config,
        1,
        ChatId(1),
        message,
        &Payload::Home.to_string(),
    )
    .await?;
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "editMessageWidgetData");
    assert!(calls[0].1["chat_data"].as_str().unwrap().contains(warning));

    fake.clear();
    handlers::refresh_current_view(
        &fake.bot,
        &config,
        1,
        ChatId(1),
        message,
        &Payload::Home.to_string(),
    )
    .await?;
    assert!(fake.calls().is_empty());
    Ok(())
}

#[tokio::test]
async fn passive_html_home_keeps_its_revision_until_data_or_claim_changes() -> Result<()> {
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    let original = publish(&fake, &config, Payload::Home).await?;
    let message = MessageId(original.message);
    let context = Payload::Home.to_string();
    fake.clear();

    handlers::refresh_current_view(&fake.bot, &config, 1, ChatId(1), message, &context).await?;
    assert!(fake.calls().is_empty());
    assert_eq!(
        config.html_ui.sessions.get(&1).unwrap().pages[0].rev,
        original.pages[0].rev
    );

    db::subscriptions::toggle_subscription(1, "light.living", &config.db).await?;
    db::device_event_log::EventLogger::record_event(
        "light.living",
        "on",
        chrono::Utc::now(),
        &config.db,
    )
    .await?;
    handlers::refresh_current_view(&fake.bot, &config, 1, ChatId(1), message, &context).await?;
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "editMessageWidgetData");
    let changed_revision = config.html_ui.sessions.get(&1).unwrap().pages[0]
        .rev
        .clone();
    assert_ne!(changed_revision, original.pages[0].rev);

    // A reply to an accepted button must release the old revision's claim.
    config.html_ui.sessions.get_mut(&1).unwrap().claimed = true;
    fake.clear();
    handlers::refresh_current_view(&fake.bot, &config, 1, ChatId(1), message, &context).await?;
    assert_eq!(fake.calls().len(), 1);
    let session = config.html_ui.sessions.get(&1).unwrap();
    assert!(!session.claimed);
    assert_ne!(session.pages[0].rev, changed_revision);
    Ok(())
}

#[tokio::test]
async fn background_refresh_resynchronizes_old_buttons_without_denial_or_execution() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let route = Payload::Control(ControlPayload::RoomDetail { room: 1 });
    let old = publish(&fake, &config, route.clone()).await?;
    let view = router(route, 1, config.clone()).await?;
    deliver(
        &fake.bot,
        &config,
        1,
        ChatId(1),
        Some(MessageId(old.message)),
        &view,
        DeliveryContext::Direct(None),
    )
    .await?;
    let latest = config.html_ui.sessions.get(&1).unwrap().clone();
    assert_ne!(latest.pages[0].rev, old.pages[0].rev);
    // A delayed tap may be navigation, control, or a server-page arrow. None
    // may execute against a different revision, but access has not been revoked.
    for key in old
        .actions
        .keys()
        .cloned()
        .chain(std::iter::once("p0".into()))
    {
        fake.clear();
        assert_eq!(resolve(&fake.bot, &query(&old, &key), &config).await?, None);
        let calls = fake.calls();
        let answer: Value = serde_json::from_str(calls[0].1["data"].as_str().unwrap())?;
        assert_eq!(answer["page"]["rev"], latest.pages[0].rev);
        assert!(answer.get("denied").is_none());
        assert_eq!(calls[1].0, "editMessageWidgetData");
        assert!(!config.html_ui.sessions.get(&1).unwrap().claimed);
    }
    assert!(ha.calls.lock().unwrap().is_empty());
    let latest = config.html_ui.sessions.get(&1).unwrap().clone();
    let (key, action) = latest
        .actions
        .iter()
        .find(|(_, p)| matches!(p, Payload::Control(ControlPayload::DeviceControl { .. })))
        .unwrap();
    assert_eq!(
        resolve(&fake.bot, &query(&latest, key), &config).await?,
        Some(action.to_string())
    );
    // Resynchronization is not an admission bypass, even for a previously valid
    // revision: replacing a resource invalidates the rendered source identity.
    sqlx::query("UPDATE devices SET entity_id='light.replaced' WHERE id=1")
        .execute(&config.db)
        .await?;
    fake.clear();
    assert_eq!(resolve(&fake.bot, &query(&old, key), &config).await?, None);
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(calls[0].1["data"].as_str().unwrap())?,
        json!({"denied":true})
    );
    Ok(())
}

#[tokio::test]
async fn pagination_is_read_only_and_read_does_not_repeat_an_action() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let mut view = router(
        Payload::Personal(PersonalPayload::Settings),
        1,
        config.clone(),
    )
    .await?;
    // Pagination now depends on actual content, not a fixed number of rows.
    view.text.push_str(&"Дополнительные сведения. ".repeat(30));
    handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view, config.clone(), None).await?;
    let session = config.html_ui.sessions.get(&1).unwrap().clone();
    assert!(session.pages.len() > 1);
    fake.clear();
    assert_eq!(
        resolve(&fake.bot, &query(&session, "p1"), &config).await?,
        None
    );
    assert_eq!(fake.calls()[0].0, "answerWidgetQuery");
    assert_eq!(fake.calls()[1].0, "editMessageWidgetData");
    assert_eq!(config.html_ui.sessions.get(&1).unwrap().index, 1);
    fake.clear();
    assert_eq!(
        resolve(&fake.bot, &query(&session, "read"), &config).await?,
        Some(session.view.payload.for_refresh().to_string())
    );
    assert_eq!(fake.calls().len(), 1);
    assert_eq!(fake.calls()[0].0, "answerWidgetQuery");
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn acknowledged_widget_page_survives_rate_limiting_and_refresh() -> Result<()> {
    use crate::bot::{router::control_tests::mock_telegram_edits, State};
    use std::time::Duration;

    let (mut config, ha) = config().await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .telegram_retry_after_extra_delay_s = 0;
    let fake = FakeTelegram::new().await?;
    let dialogue = handlers::MyDialogue::new(
        teloxide::dispatching::dialogue::InMemStorage::new(),
        ChatId(1),
    );
    config.active_dialogues.insert(1, dialogue.clone());
    let mut view = router(
        Payload::Personal(PersonalPayload::Settings),
        1,
        config.clone(),
    )
    .await?;
    view.next_state = Some(State::PersonalQuietHours);
    view.text.push_str(&"Дополнительные сведения. ".repeat(90));
    handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view, config.clone(), None).await?;
    let original = config.html_ui.sessions.get(&1).unwrap().clone();
    assert!(original.pages.len() >= 3);
    assert!(config.published_form_is_current(1));

    let ack = (200, json!({"ok":true,"result":true}));
    let (bot, initial) = mock_telegram_edits(vec![
        ack.clone(),
        (
            429,
            json!({"ok":false,"error_code":429,"description":"Too Many Requests",
            "parameters":{"retry_after":1}}),
        ),
    ])
    .await?;
    let first_outcome = resolve(&bot, &query(&original, "p1"), &config).await;
    let initial_calls = tokio::time::timeout(Duration::from_secs(3), initial).await???;
    let acknowledged: Value = serde_json::from_str(initial_calls[0]["data"].as_str().unwrap())?;
    assert_eq!(acknowledged["page"]["page"], 2);
    assert_eq!(
        config.html_ui.sessions.get(&1).unwrap().index,
        1,
        "429 cannot undo the ACK page"
    );
    assert!(first_outcome?.is_none());
    assert_eq!(config.runtime_status.read().await.ui_refresh_queued, 1);

    let (bot, next) = mock_telegram_edits(vec![ack]).await?;
    assert!(resolve(&bot, &query(&original, "p2"), &config)
        .await?
        .is_none());
    let next_calls = tokio::time::timeout(Duration::from_secs(3), next).await???;
    let wanted: Value = serde_json::from_str(next_calls[0]["data"].as_str().unwrap())?;
    assert_eq!(wanted["page"]["page"], 3);
    assert_eq!(config.html_ui.sessions.get(&1).unwrap().index, 2);

    let (bot, refreshed) =
        mock_telegram_edits(vec![(200, json!({"ok":true,"result":true}))]).await?;
    let (events, input) = tokio::sync::mpsc::channel(1);
    let stop = CancellationToken::new();
    let worker =
        crate::core::spawn_notification_processor(input, bot, config.clone(), stop.clone());
    let calls = tokio::time::timeout(Duration::from_secs(5), refreshed).await???;
    stop.cancel();
    drop(events);
    tokio::time::timeout(Duration::from_secs(3), worker).await??;
    assert!(calls[0]["method"]
        .as_str()
        .unwrap()
        .contains("editMessageWidgetData"));
    assert_eq!(calls[0]["message_id"], original.message);
    let pushed: Value = serde_json::from_str(calls[0]["chat_data"].as_str().unwrap())?;
    assert_eq!(pushed, wanted["page"]);
    assert_eq!(config.html_ui.sessions.get(&1).unwrap().index, 2);
    assert!(config.published_form_is_current(1));
    assert!(matches!(
        dialogue.get().await?,
        Some(State::PersonalQuietHours)
    ));
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn acknowledged_page_retry_does_not_consume_the_live_view_refresh() -> Result<()> {
    use crate::bot::router::control_tests::mock_telegram_edits;
    use std::time::Duration;

    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let card = Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 });
    let mut view = router(card.clone(), 1, config.clone()).await?;
    view.html_summary = Some("Дополнительные сведения. ".repeat(90));
    handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view, config.clone(), None).await?;
    let original = config.html_ui.sessions.get(&1).unwrap().clone();
    assert!(original.pages.len() > 1);

    let success = (200, json!({"ok":true,"result":true}));
    let (bot, initial) = mock_telegram_edits(vec![
        success.clone(),
        (
            429,
            json!({"ok":false,"error_code":429,"description":"Too Many Requests",
            "parameters":{"retry_after":1}}),
        ),
    ])
    .await?;
    assert!(resolve(&bot, &query(&original, "p1"), &config)
        .await?
        .is_none());
    let initial_calls = tokio::time::timeout(Duration::from_secs(3), initial).await???;
    let acknowledged: Value = serde_json::from_str(initial_calls[0]["data"].as_str().unwrap())?;
    config
        .sessions
        .get_mut(&1)
        .unwrap()
        .ui_refresh_blocked_until = None;
    ha.states
        .lock()
        .unwrap()
        .insert("light.living".into(), "on".into());

    let (bot, requests) = mock_telegram_edits(vec![success.clone(), success]).await?;
    handlers::refresh_current_view(
        &bot,
        &config,
        1,
        ChatId(1),
        MessageId(original.message),
        &card.to_string(),
    )
    .await?;
    let calls = tokio::time::timeout(Duration::from_secs(3), requests).await???;
    let pages = calls
        .iter()
        .map(|call| {
            assert!(call["method"]
                .as_str()
                .unwrap()
                .contains("editMessageWidgetData"));
            assert_eq!(call["message_id"], original.message);
            serde_json::from_str::<Value>(call["chat_data"].as_str().unwrap())
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(pages[0], acknowledged["page"]);
    assert_ne!(pages[1]["rev"], pages[0]["rev"]);
    assert!(pages[1]["seq"].as_u64().unwrap() > pages[0]["seq"].as_u64().unwrap());
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn regrant_and_changed_resource_identity_invalidate_old_cards() -> Result<()> {
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::RoomDetail { room: 1 }),
    )
    .await?;
    sqlx::query("UPDATE devices SET entity_id='light.changed' WHERE id=1")
        .execute(&config.db)
        .await?;
    assert_eq!(
        resolve(&fake.bot, &query(&session, "read"), &config).await?,
        None
    );
    let session = publish(&fake, &config, Payload::Home).await?;
    db::delete_user(1, &config.db).await?;
    db::add_user(1, &config.db).await?;
    assert_eq!(
        resolve(&fake.bot, &query(&session, "read"), &config).await?,
        None
    );
    let answer = fake.calls().last().unwrap().1["data"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        serde_json::from_str::<Value>(&answer)?,
        json!({"denied":true})
    );
    Ok(())
}

#[tokio::test]
async fn original_confirmation_routes_are_used_for_widget_device_actions() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::RoomDetail { room: 1 }),
    )
    .await?;
    let (key, payload) = session
        .actions
        .iter()
        .find(|(_, payload)| {
            matches!(
                payload,
                Payload::Control(
                    ControlPayload::QuickAction { .. } | ControlPayload::ConfirmAction { .. }
                )
            )
        })
        .context("Missing light action")?;
    fake.clear();
    let data = resolve(&fake.bot, &query(&session, key), &config)
        .await?
        .unwrap();
    assert_eq!(fake.calls().len(), 1);
    assert_eq!(fake.calls()[0].0, "answerWidgetQuery");
    assert_eq!(&Payload::from_string(&data)?, payload);
    assert!(
        ha.calls.lock().unwrap().is_empty(),
        "The adapter cannot execute a physical command"
    );
    // Only the existing routing/confirmation engine may act after resolution.
    let original = crate::bot::confirmations::prepare_legacy_callback(
        Payload::from_string(&data)?,
        1,
        1,
        session.message,
        config.clone(),
    )
    .await?;
    router(original, 1, config.clone()).await?;
    assert!(ha.calls.lock().unwrap().len() <= 1);
    assert!(resolve(&fake.bot, &query(&session, key), &config)
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn widget_callback_is_acknowledged_once_before_result_delivery() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 }),
    )
    .await?;
    fake.clear();
    let storage = teloxide::dispatching::dialogue::InMemStorage::<crate::bot::State>::new();
    let dialogue = Dialogue::new(storage, ChatId(1));
    dialogue.update(crate::bot::State::default()).await?;
    handlers::handle_callback(
        fake.bot.clone(),
        query(&session, "read"),
        config.clone(),
        dialogue,
        None,
    )
    .await?;
    assert_eq!(fake.calls()[0].0, "answerWidgetQuery");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if config
                .html_ui
                .sessions
                .get(&1)
                .is_some_and(|current| current.pages[0].seq > session.pages[0].seq)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    let calls = fake.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "answerWidgetQuery")
            .count(),
        1
    );
    assert!(!calls
        .iter()
        .any(|(method, _)| method.eq_ignore_ascii_case("answerCallbackQuery")));
    assert!(calls
        .iter()
        .any(|(method, _)| method == "editMessageWidgetData"));
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn delivery_failure_and_unsupported_views_fall_back_without_changing_preference() -> Result<()>
{
    let (config, _) = config().await?;
    let fake = FakeTelegram::new().await?;
    fake.fail_next("sendWidget");
    let view = router(Payload::Home, 1, config.clone()).await?;
    assert!(
        handlers::send_new_view_inner(&fake.bot, ChatId(1), 1, view, config.clone(), None).await?
    );
    assert_ne!(
        config.sessions.get(&1).unwrap().ui_message_mode,
        UiMessageMode::Html
    );
    assert_eq!(
        db::interface::get(1, &config.db).await?,
        db::interface::InterfaceMode::Html
    );
    let message = MessageId(config.sessions.get(&1).unwrap().last_menu_id);
    fake.clear();
    for _ in 0..2 {
        handlers::refresh_current_view(
            &fake.bot,
            &config,
            1,
            ChatId(1),
            message,
            &Payload::Home.to_string(),
        )
        .await?;
    }
    let methods: Vec<_> = fake.calls().into_iter().map(|(method, _)| method).collect();
    assert_eq!(methods.len(), 2);
    assert!(methods
        .iter()
        .all(|method| method.eq_ignore_ascii_case("editMessageMedia")));
    assert_eq!(config.sessions.get(&1).unwrap().last_menu_id, message.0);
    assert!(
        !crate::core::notification_delivery::suppress_device_message(
            &config,
            1,
            &crate::models::NotificationScope::Device("light.living".into()),
        )
        .await
    );

    let mut view = router(Payload::Home, 1, config.clone()).await?;
    view.next_state = Some(crate::bot::State::PersonalQuietHours);
    assert!(supported(&view));
    view.next_state = None;
    view.image = Some(vec![1]);
    assert!(!supported(&view));

    let command = serde_json::from_value(
        json!({"message_id":99,"date":1,"from":{"id":1,"is_bot":false,"first_name":"U"},"chat":{"id":1,"type":"private"},"text":"/html"}),
    )?;
    let dialogue = Dialogue::new(
        teloxide::dispatching::dialogue::InMemStorage::new(),
        ChatId(1),
    );
    handlers::handle_command(
        fake.bot.clone(),
        command,
        handlers::Command::Html,
        config.clone(),
        dialogue,
    )
    .await?;
    assert_eq!(
        config.sessions.get(&1).unwrap().ui_message_mode,
        UiMessageMode::Html
    );
    Ok(())
}

#[tokio::test]
async fn mode_commands_preserve_safe_route_and_never_replay_quick_action() -> Result<()> {
    let (config, ha) = config().await?;
    let fake = FakeTelegram::new().await?;
    let session = publish(
        &fake,
        &config,
        Payload::Control(ControlPayload::DeviceControl { room: 1, device: 1 }),
    )
    .await?;
    config.sessions.get_mut(&1).unwrap().current_context =
        Payload::Control(ControlPayload::QuickAction {
            room: 1,
            device: 1,
            cmd: DeviceCmd::TurnOn,
        })
        .to_string();
    let message: teloxide::types::Message = serde_json::from_value(
        json!({"message_id":99,"date":1,"from":{"id":1,"is_bot":false,"first_name":"U"},"chat":{"id":1,"type":"private"},"text":"/classic"}),
    )?;
    let storage = teloxide::dispatching::dialogue::InMemStorage::<crate::bot::State>::new();
    let dialogue = Dialogue::new(storage, ChatId(1));
    handlers::handle_command(
        fake.bot.clone(),
        message,
        handlers::Command::Classic,
        config.clone(),
        dialogue,
    )
    .await?;
    assert_eq!(
        db::interface::get(1, &config.db).await?,
        db::interface::InterfaceMode::Classic
    );
    assert_ne!(
        config.sessions.get(&1).unwrap().ui_message_mode,
        UiMessageMode::Html
    );
    assert_ne!(
        config.sessions.get(&1).unwrap().last_menu_id,
        session.message
    );
    assert!(ha.calls.lock().unwrap().is_empty());
    Ok(())
}
