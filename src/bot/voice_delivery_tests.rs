use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Notify};

struct Reply {
    status: u16,
    body: String,
    release: Option<Arc<Notify>>,
}

impl Reply {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            body: body.to_string(),
            release: None,
        }
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Result<Value> {
    let mut bytes = Vec::new();
    let body_start = loop {
        let mut chunk = [0; 4096];
        let size = socket.read(&mut chunk).await?;
        anyhow::ensure!(size != 0, "Incomplete HTTP request");
        bytes.extend_from_slice(&chunk[..size]);
        if let Some(index) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..body_start]);
    let method = headers.lines().next().unwrap().to_owned();
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < body_start + length {
        let mut chunk = [0; 4096];
        let size = socket.read(&mut chunk).await?;
        anyhow::ensure!(size != 0, "Incomplete HTTP body");
        bytes.extend_from_slice(&chunk[..size]);
    }
    let mut body = serde_json::from_slice::<Value>(&bytes[body_start..body_start + length])
        .unwrap_or(json!({}));
    body["method"] = method.into();
    Ok(body)
}

async fn respond(socket: &mut tokio::net::TcpStream, status: u16, body: &str) -> Result<()> {
    socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    Ok(())
}

fn message_reply(user: u64) -> Value {
    json!({"ok":true,"result":{"message_id":7,"date":1_700_000_000,"chat":{"id":user,"type":"private"},"text":"ok"}})
}

async fn api(
    user: u64,
    replies: Vec<Reply>,
) -> Result<(
    Bot,
    mpsc::UnboundedReceiver<Value>,
    tokio::task::JoinHandle<Result<()>>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?).parse()?;
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut replies = replies.into_iter();
        loop {
            let (mut socket, _) = listener.accept().await?;
            tx.send(read_request(&mut socket).await?)?;
            let reply = replies
                .next()
                .unwrap_or_else(|| Reply::json(message_reply(user)));
            if let Some(release) = reply.release {
                release.notified().await;
            }
            // Cancellation can close the client connection while a reply waits.
            let _ = respond(&mut socket, reply.status, &reply.body).await;
        }
    });
    let client = teloxide::net::default_reqwest_settings()
        .no_proxy()
        .build()?;
    Ok((
        Bot::with_client("123:test", client).set_api_url(url),
        rx,
        task,
    ))
}

async fn request(rx: &mut mpsc::UnboundedReceiver<Value>) -> Result<Value> {
    tokio::time::timeout(StdDuration::from_secs(5), rx.recv())
        .await?
        .context("API stopped")
}

#[tokio::test]
async fn voice_replay_is_stopped_before_get_file() -> Result<()> {
    use crate::bot::{published_form_tests, telegram_message_tests};

    let path = telegram_message_tests::temporary_database();
    let url = format!("sqlite://{}", path.display());
    let config = telegram_message_tests::runtime(&url).await?;
    let update = json!({
        "update_id": 45,
        "message": {
            "message_id": 10, "date": 1,
            "from": {"id": 1, "is_bot": false, "first_name": "Owner"},
            "chat": {"id": 1, "type": "private"},
            "voice": {"file_id": "voice", "file_unique_id": "unique", "file_size": 5, "duration": 1, "mime_type": "audio/ogg"}
        }
    });
    let message: Message = serde_json::from_value(update["message"].clone())?;
    assert!(message.voice().is_some(), "{message:?}");
    assert!(config.voice_enabled);
    // Both getFile and sendMessage can parse this reply. The large file size
    // ends the accepted voice attempt before any file download or recognition.
    let mut reply = message_reply(config.root_user);
    reply["result"]["file_id"] = json!("voice");
    reply["result"]["file_unique_id"] = json!("unique");
    reply["result"]["file_size"] = json!(50_000_000);
    let (bot, mut requests, server) = api(
        config.root_user,
        vec![Reply::json(reply.clone()), Reply::json(reply)],
    )
    .await?;
    assert!(
        published_form_tests::dispatch(&config, &bot, &InMemStorage::new(), update.clone())
            .await
            .context("First voice dispatch")?
    );
    let mut methods = Vec::new();
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while let Some(request) = requests.recv().await {
            let method = request["method"].as_str().unwrap_or("");
            methods.push(method.to_owned());
            if method.to_ascii_lowercase().contains("/getfile") {
                return true;
            }
        }
        false
    })
    .await
    .with_context(|| {
        format!("Waiting for getFile from the first voice attempt; observed {methods:?}")
    })?
    .then_some(())
    .with_context(|| format!("First voice test transport stopped; observed {methods:?}"))?;
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while config.view_updates.contains_key(&config.root_user) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("Waiting for the accepted voice command to finish")?;
    server.abort();
    config.db.close().await;

    let config = telegram_message_tests::runtime(&url).await?;
    telegram_message_tests::reject_replay(&config, &InMemStorage::new(), update)
        .await
        .context("Replayed voice dispatch after reopen")?;
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}

async fn readonly_execution(config: &mut Arc<AppConfig>, user: u64) -> Result<CommandExecution> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let cfg = Arc::get_mut(config).unwrap();
    cfg.voice_command_engine = crate::options::VoiceCommandEngine::HaConversationReadonly;
    cfg.ha_url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        let (socket, _) = listener.accept().await?;
        let mut ws = tokio_tungstenite::accept_async(socket).await?;
        ws.send(WsMessage::Text(
            json!({"type":"auth_required"}).to_string().into(),
        ))
        .await?;
        ws.next().await.context("No auth")??;
        ws.send(WsMessage::Text(
            json!({"type":"auth_ok","ha_version":"2026.9.0"})
                .to_string()
                .into(),
        ))
        .await?;
        ws.next().await.context("No recognition request")??;
        ws.send(WsMessage::Text(
            json!({"type":"result","id":1,"success":true,"result":{"results":[{
                "match":true,"intent":{"name":"HassGetState"},"details":{},
                "targets":{"light.private":{"matched":true}},"source":"builtin"
            }]}})
            .to_string()
            .into(),
        ))
        .await?;
        drop(ws);
        let (mut socket, _) = listener.accept().await?;
        let req = read_request(&mut socket).await?;
        assert!(req["method"]
            .as_str()
            .unwrap()
            .contains("/api/states/light.private"));
        respond(
            &mut socket,
            200,
            &json!({"entity_id":"light.private","state":"PRIVATEVOICESTATE","attributes":{}})
                .to_string(),
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    });
    let execution =
        crate::core::commands::execute_voice_text(user, false, "какое состояние света", config)
            .await?;
    server.await??;
    assert!(
        matches!(&execution, CommandExecution::Done { message, displayed_resources, .. }
        if message.contains("PRIVATEVOICESTATE") && displayed_resources.len() == 1)
    );
    Ok(execution)
}

#[tokio::test]
async fn voice_answer_rechecks_sources_after_progress_delete_wait() -> Result<()> {
    for revoke in [
        "none",
        "room",
        "device",
        "admission",
        "voice",
        "cancel",
        "cancel_db",
    ] {
        let mut config = crate::test_support::config().await;
        db::add_user(42, &config.db).await?;
        db::rooms::sync_rooms_from_ha("room", "Room", &config.db).await?;
        sqlx::query(
            "INSERT INTO devices(id,room_id,entity_id,alias) VALUES(1,1,'light.private','Private')",
        )
        .execute(&config.db)
        .await?;
        let execution = readonly_execution(&mut config, 42).await?;
        let release = Arc::new(Notify::new());
        let (bot, mut requests, server) = api(
            42,
            vec![Reply {
                status: 200,
                body: json!({"ok":true,"result":true}).to_string(),
                release: Some(release.clone()),
            }],
        )
        .await?;
        let task_bot = bot.clone();
        let task_config = config.clone();
        let token = tokio_util::sync::CancellationToken::new();
        let task_token = token.clone();
        let task = tokio::spawn(async move {
            delete_voice_progress(&task_bot, ChatId(42), MessageId(7), &Default::default()).await?;
            finish_voice_execution(
                &task_bot,
                ChatId(42),
                42,
                execution,
                task_config,
                &task_token,
            )
            .await
        });
        assert!(request(&mut requests).await?["method"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("deletemessage"));
        match revoke {
            "room" => db::access::set_room_access(42, 1, false, false, &config.db).await?,
            "device" => {
                db::access::set_device_access(42, "light.private", false, false, &config.db).await?
            }
            "admission" => {
                db::delete_user(42, &config.db).await?;
                db::add_user(42, &config.db).await?;
            }
            "voice" => {
                db::access::toggle_user_voice_access(42, &config.db).await?;
            }
            "cancel" => token.cancel(),
            _ => {}
        }
        let held_connection = if revoke == "cancel_db" {
            Some(config.db.acquire().await?)
        } else {
            None
        };
        release.notify_one();
        if revoke == "cancel_db" {
            tokio::time::sleep(StdDuration::from_millis(20)).await;
            assert!(!task.is_finished());
            token.cancel();
        }
        tokio::time::timeout(StdDuration::from_secs(5), task).await???;
        drop(held_connection);
        if revoke == "none" {
            assert!(request(&mut requests).await?["text"]
                .as_str()
                .unwrap()
                .contains("PRIVATEVOICESTATE"));
        }
        bot.send_message(ChatId(42), "END_OF_TEST").await?;
        assert_eq!(
            request(&mut requests).await?["text"],
            "END_OF_TEST",
            "leak after {revoke}"
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn voice_progress_retries_only_an_unconfirmed_deletion() -> Result<()> {
    for rejected in [false, true] {
        let success = Reply::json(json!({"ok":true,"result":true}));
        let replies = if rejected {
            vec![
                Reply {
                    status: 400,
                    body: json!({"ok":false,"error_code":400,"description":"Bad Request: message can't be deleted"}).to_string(),
                    release: None,
                },
                success,
            ]
        } else {
            vec![success]
        };
        let (bot, mut requests, server) = api(42, replies).await?;
        let deleted = tokio::sync::Mutex::default();
        let delete = || delete_voice_progress(&bot, ChatId(42), MessageId(7), &deleted);
        let (first, retry) = tokio::join!(delete(), delete());
        assert_eq!(first.is_err(), rejected);
        retry?;
        delete().await?;
        let requests: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
        assert_eq!(requests.len(), 1 + usize::from(rejected));
        assert!(requests.iter().all(|request| {
            request["method"]
                .as_str()
                .unwrap()
                .contains("DeleteMessage")
                && request["message_id"] == 7
        }));
        server.abort();
    }
    Ok(())
}

fn voice_directories(user: u64) -> Result<Vec<std::path::PathBuf>> {
    let prefix = format!("telegram_ha_bot_voice_{user}_");
    Ok(std::fs::read_dir(std::env::temp_dir())?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .collect())
}

#[tokio::test]
async fn downloaded_voice_is_removed_on_progress_error_and_cancellation() -> Result<()> {
    for (user, cancel) in [(8_700_001, false), (8_700_002, true)] {
        let mut config = crate::test_support::config().await;
        Arc::get_mut(&mut config).unwrap().voice_enabled = true;
        db::add_user(user, &config.db).await?;
        let release = Arc::new(Notify::new());
        let replies = vec![
            Reply::json(json!({"ok":true,"result":{"file_id":"voice","file_unique_id":"voice_unique","file_size":3,"file_path":"voice/test.oga"}})),
            Reply { status:200, body:"oga".into(), release:None },
            Reply { status:429, body:json!({"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":1}}).to_string(), release:cancel.then(|| release.clone()) },
        ];
        let (bot, mut requests, server) = api(user, replies).await?;
        let msg: Message = serde_json::from_value(
            json!({"message_id":1,"date":1_700_000_000,"chat":{"id":user,"type":"private"},"voice":{"file_id":"voice","file_unique_id":"voice_unique","file_size":3,"duration":1,"mime_type":"audio/ogg"}}),
        )?;
        assert!(msg.voice().is_some());
        let task = tokio::spawn(async move {
            handle_voice_message_inner(
                &bot,
                &msg,
                user,
                ChatId(user as i64),
                config,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
        });
        assert!(request(&mut requests).await?["method"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("getfile"));
        assert!(request(&mut requests).await?["method"]
            .as_str()
            .unwrap()
            .contains("voice%2Ftest.oga"));
        assert!(request(&mut requests).await?["method"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("sendmessage"));
        if cancel {
            assert_eq!(voice_directories(user)?.len(), 1);
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            release.notify_one();
        } else {
            assert!(tokio::time::timeout(StdDuration::from_secs(5), task)
                .await??
                .is_err());
        }
        assert!(
            voice_directories(user)?.is_empty(),
            "temporary audio leaked"
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn confirmation_delivery_uses_fresh_text_after_device_revocation() -> Result<()> {
    let config = crate::test_support::config().await;
    db::add_user(42, &config.db).await?;
    db::rooms::sync_rooms_from_ha("room", "Room", &config.db).await?;
    sqlx::query("INSERT INTO devices(id,room_id,entity_id,alias,critical) VALUES(1,1,'light.private','PRIVATECONFIRMNAME',1)").execute(&config.db).await?;
    let execution = crate::core::commands::execute_text(
        42,
        false,
        CommandSource::Text,
        "выключи PRIVATECONFIRMNAME",
        &config,
    )
    .await?;
    let CommandExecution::NeedsConfirmation { pending_id } = &execution else {
        panic!("Expected confirmation")
    };
    assert!(
        crate::core::commands::pending_result_text(42, *pending_id, &config)
            .await?
            .contains("PRIVATECONFIRMNAME")
    );
    db::access::set_device_access(42, "light.private", false, false, &config.db).await?;
    let (bot, mut requests, server) = api(42, vec![]).await?;
    apply_command_execution(&bot, ChatId(42), 42, execution, config).await?;
    let sent = request(&mut requests).await?;
    assert!(!sent.to_string().contains("PRIVATECONFIRMNAME"));
    server.abort();
    Ok(())
}

#[tokio::test]
async fn cancelled_or_overlong_decoded_voice_never_starts_stt() -> Result<()> {
    for (user, cancelled) in [(8_700_003, false), (8_700_004, true)] {
        let mut config = crate::test_support::config().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = Arc::get_mut(&mut config).unwrap();
        options.voice_enabled = true;
        options.voice_max_audio_duration_s = 1;
        // These PCM headers and silence fit the mock transport's string body.
        options.voice_stt_sample_rate = 8_192;
        options.ha_url = format!("http://{}", listener.local_addr()?);
        let stt = tokio::spawn(async move { listener.accept().await });
        db::add_user(user, &config.db).await?;
        let samples = if cancelled { 8_192 } else { 12_288 };
        let wav = String::from_utf8(crate::core::voice::mono_wav_fixture(8_192, samples))?;
        let size = wav.len();
        let release = Arc::new(Notify::new());
        let (bot, mut requests, server) = api(
            user,
            vec![
                Reply::json(json!({"ok":true,"result":{"file_id":"voice","file_unique_id":"voice_unique","file_size":size,"file_path":"voice/test.oga"}})),
                Reply {
                    status: 200,
                    body: wav,
                    release: None,
                },
                Reply {
                    status: 200,
                    body: message_reply(user).to_string(),
                    release: Some(release.clone()),
                },
            ],
        )
        .await?;
        let msg: Message = serde_json::from_value(json!({
            "message_id":1,"date":1_700_000_000,"chat":{"id":user,"type":"private"},
            "voice":{"file_id":"voice","file_unique_id":"voice_unique","file_size":size,"duration":1,"mime_type":"audio/wav"}
        }))?;
        assert!(msg.voice().is_some(), "{msg:?}");
        let token = tokio_util::sync::CancellationToken::new();
        let task_token = token.clone();
        let mut task = tokio::spawn(async move {
            handle_voice_message_inner(&bot, &msg, user, ChatId(user as i64), config, &task_token)
                .await
        });
        for expected in ["getfile", "voice%2ftest.oga", "sendmessage"] {
            let incoming = tokio::select! {
                result = &mut task => anyhow::bail!("Voice handler finished before {expected}: {:?}", result?),
                incoming = request(&mut requests) => incoming.with_context(|| format!("Waiting for {expected}"))?,
            };
            assert!(
                incoming["method"]
                    .as_str()
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains(expected),
                "{incoming}"
            );
        }
        if cancelled {
            token.cancel();
        }
        release.notify_one();
        let result = tokio::time::timeout(StdDuration::from_secs(3), task).await??;
        if cancelled {
            result?;
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("предел длительности"));
        }
        assert!(
            !stt.is_finished(),
            "Unexpected connection to the STT pipeline"
        );
        assert!(request(&mut requests).await?["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("deletemessage"));
        stt.abort();
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn voice_cancel_during_telegram_wait_prevents_dispatch() -> Result<()> {
    use crate::bot::telegram_message_tests;
    for show_transcript in [false, true] {
        let database = telegram_message_tests::temporary_database();
        let url = format!("sqlite://{}", database.display());
        let mut config = telegram_message_tests::runtime(&url).await?;
        let user = config.root_user;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = Arc::get_mut(&mut config).unwrap();
        options.ha_url = format!("http://{}", listener.local_addr()?);
        options.voice_stt_sample_rate = 8192;
        options.voice_ha_pipeline_id = Some("fixture-stt".into());
        options.voice_show_recognized_text = show_transcript;
        let stt = tokio::spawn(async move {
            recognize_voice_fixture(&listener, "переключи Торшер").await
        });
        db::add_user(user, &config.db).await?;
        let wav = String::from_utf8(crate::core::voice::mono_wav_fixture(8192, 8192))?;
        let size = wav.len();
        let release = Arc::new(Notify::new());
        let mut replies = vec![
            Reply::json(
                json!({"ok":true,"result":{"file_id":"voice","file_unique_id":"voice_unique","file_size":size,"file_path":"voice/test.oga"}}),
            ),
            Reply {
                status: 200,
                body: wav,
                release: None,
            },
            Reply::json(message_reply(user)),
            Reply {
                status: 200,
                body: message_reply(user).to_string(),
                release: (!show_transcript).then(|| release.clone()),
            },
        ];
        if show_transcript {
            replies.push(Reply {
                status: 200,
                body: message_reply(user).to_string(),
                release: Some(release.clone()),
            });
        }
        replies.push(Reply::json(json!({"ok":true,"result":true})));
        let (bot, mut requests, server) = api(user, replies).await?;
        let msg: Message = serde_json::from_value(json!({
            "message_id":1,"date":1_700_000_000,"chat":{"id":user,"type":"private"},
            "voice":{"file_id":"voice","file_unique_id":"voice_unique","file_size":size,"duration":1,"mime_type":"audio/wav"}
        }))?;
        let token = config.begin_view_update(user);
        let task_token = token.clone();
        let task_config = config.clone();
        let task = tokio::spawn(async move {
            handle_voice_message_inner(
                &bot,
                &msg,
                user,
                ChatId(user as i64),
                task_config,
                &task_token,
            )
            .await
        });
        let mut expected = vec![
            "getfile",
            "voice%2ftest.oga",
            "sendmessage",
            "editmessagetext",
        ];
        if show_transcript {
            expected.push("sendmessage");
        }
        for expected in expected {
            let incoming = request(&mut requests)
                .await
                .with_context(|| format!("Waiting for {expected}"))?;
            assert!(
                incoming["method"]
                    .as_str()
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains(expected),
                "{incoming}"
            );
        }
        let lamp = ["light.floor_lamp".to_owned()];
        assert_eq!(
            config.ha_client.fetch_states_by_ids(&lamp).await?[0].state,
            "off"
        );
        cancel_voice_fixture_via_schema(&config, user).await?;
        assert!(token.is_cancelled());
        release.notify_one();
        tokio::time::timeout(StdDuration::from_secs(5), task).await???;
        let state = config
            .ha_client
            .fetch_states_by_ids(&lamp)
            .await?
            .remove(0)
            .state;
        stt.await??;
        server.abort();
        config.db.close().await;
        std::fs::remove_file(database)?;
        assert_eq!(
            state, "off",
            "HA received a cancelled command (transcript={show_transcript})"
        );
    }
    Ok(())
}

async fn recognize_voice_fixture(listener: &tokio::net::TcpListener, text: &str) -> Result<()> {
    use tungstenite::Message as Frame;
    let (connection, _) = listener.accept().await?;
    let mut ws = tokio_tungstenite::accept_async(connection).await?;
    ws.send(Frame::Text(
        json!({"type":"auth_required"}).to_string().into(),
    ))
    .await?;
    let _ = ws.next().await.context("Expected auth")??;
    ws.send(Frame::Text(json!({"type":"auth_ok"}).to_string().into()))
        .await?;
    let _ = ws.next().await.context("Expected pipeline start")??;
    for event in [
        json!({"type":"run-start","data":{"runner_data":{"stt_binary_handler_id":3}}}),
        json!({"type":"stt-start"}),
    ] {
        ws.send(Frame::Text(
            json!({"type":"event","id":2,"event":event})
                .to_string()
                .into(),
        ))
        .await?;
    }
    while let Some(frame) = ws.next().await {
        if matches!(frame?, Frame::Binary(bytes) if bytes.len() == 1) {
            ws.send(Frame::Text(json!({"type":"event","id":2,"event":{"type":"stt-end","data":{"stt_output":{"text":text}}}}).to_string().into())).await?;
            return Ok::<(), anyhow::Error>(());
        }
    }
    anyhow::bail!("Missing end of PCM")
}

async fn cancel_voice_fixture_via_schema(config: &Arc<AppConfig>, user: u64) -> Result<()> {
    let (bot, _requests, server) = api(user, vec![]).await?;
    let cancel_update = json!({"update_id":1234,"message":{"message_id":2,"date":1,
        "from":{"id":user,"is_bot":false,"first_name":"Owner"},
        "chat":{"id":user,"type":"private"},"text":"/cancel",
        "entities":[{"type":"bot_command","offset":0,"length":7}]}});
    let result = crate::bot::published_form_tests::dispatch(
        config,
        &bot,
        &InMemStorage::new(),
        cancel_update,
    )
    .await;
    server.abort();
    assert!(result?);
    Ok(())
}

#[tokio::test]
async fn voice_cancel_after_conversation_post_delivers_the_accepted_receipt() -> Result<()> {
    assert!(voice_receipt_after_conversation(false).await?);
    Ok(())
}

#[tokio::test]
async fn voice_access_revoked_after_conversation_post_suppresses_the_receipt() -> Result<()> {
    assert!(!voice_receipt_after_conversation(true).await?);
    Ok(())
}

async fn voice_receipt_after_conversation(revoke_voice: bool) -> Result<bool> {
    let mut config = crate::test_support::config().await;
    let user = 8_700_007;
    db::add_user(user, &config.db).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let options = Arc::get_mut(&mut config).unwrap();
    options.ha_url = format!("http://{}", listener.local_addr()?);
    options.voice_enabled = true;
    options.voice_stt_sample_rate = 8192;
    options.voice_ha_pipeline_id = Some("fixture-stt".into());
    options.voice_command_engine = crate::options::VoiceCommandEngine::HaConversationFull;
    options.voice_show_recognized_text = false;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut ha = tokio::spawn({
        let started = started.clone();
        let release = release.clone();
        async move {
            recognize_voice_fixture(&listener, "Проверь свет").await?;
            let (mut socket, _) = listener.accept().await?;
            let post = read_request(&mut socket).await?;
            assert!(post["method"]
                .as_str()
                .unwrap()
                .starts_with("POST /api/conversation/process "));
            assert_eq!(post["text"], "Проверь свет");
            started.notify_one();
            release.notified().await;
            respond(
                &mut socket,
                200,
                &json!({"response":{"speech":{"plain":{"speech":"ACCEPTEDVOICERESULT"}}}})
                    .to_string(),
            )
            .await
        }
    });
    let wav = String::from_utf8(crate::core::voice::mono_wav_fixture(8192, 8192))?;
    let size = wav.len();
    let (bot, mut requests, telegram) = api(user, vec![
        Reply::json(json!({"ok":true,"result":{"file_id":"voice","file_unique_id":"unique","file_size":size,"file_path":"voice/test.oga"}})),
        Reply { status: 200, body: wav, release: None },
    ]).await?;
    let msg: Message = serde_json::from_value(json!({
        "message_id":1,"date":1_700_000_000,"chat":{"id":user,"type":"private"},
        "voice":{"file_id":"voice","file_unique_id":"unique","file_size":size,"duration":1,"mime_type":"audio/wav"}
    }))?;
    assert!(msg.voice().is_some());
    let token = config.begin_view_update(user);
    let mut voice = tokio::spawn({
        let token = token.clone();
        let config = config.clone();
        async move {
            handle_voice_message_inner(&bot, &msg, user, ChatId(user as i64), config, &token).await
        }
    });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        tokio::select! {
            _ = started.notified() => Ok(()),
            result = &mut voice => anyhow::bail!("Voice handler finished before the Conversation POST: {:?}", result?),
            result = &mut ha => anyhow::bail!("HA fixture stopped before the Conversation POST: {:?}", result?),
        }
    }).await.context("Waiting for the Conversation POST")??;
    if revoke_voice {
        assert!(!db::access::toggle_user_voice_access(user, &config.db).await?);
        assert!(!token.is_cancelled());
    } else {
        cancel_voice_fixture_via_schema(&config, user).await?;
        assert!(token.is_cancelled());
    }
    assert!(!voice.is_finished());
    release.notify_one();
    tokio::time::timeout(StdDuration::from_secs(5), voice).await???;
    let received = std::iter::from_fn(|| requests.try_recv().ok()).any(|request| {
        request["chat_id"] == user
            && request["text"]
                .as_str()
                .is_some_and(|text| text.contains("ACCEPTEDVOICERESULT"))
    });
    ha.await??;
    telegram.abort();
    Ok(received)
}

#[tokio::test]
async fn incomplete_voice_download_releases_the_file_and_admission_slot() -> Result<()> {
    for cancel in [true, false] {
        let user = if cancel { 8_700_005 } else { 8_700_006 };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?).parse()?;
        let client = teloxide::net::default_reqwest_settings()
            .no_proxy()
            .build()?;
        let bot = Bot::with_client("123:test", client).set_api_url(url);
        let sent = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let telegram = tokio::spawn({
            let sent = sent.clone();
            let release = release.clone();
            async move {
                let (mut socket, _) = listener.accept().await?;
                let request = read_request(&mut socket).await?;
                assert!(request["method"]
                    .as_str()
                    .unwrap()
                    .contains("voice%2Ftest.oga"));
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
                socket
                    .write_all(if cancel { b"1234" } else { b"123456789" })
                    .await?;
                sent.notify_one();
                release.notified().await;
                Ok::<(), anyhow::Error>(())
            }
        });
        db::user::with_test_admission_capacity(1, async {
            let token = tokio_util::sync::CancellationToken::new();
            let (done, result) = tokio::sync::oneshot::channel();
            let slot = db::user::reserve_admission_task().unwrap();
            let worker_token = token.clone();
            assert!(slot.start(async move {
                let download =
                    download_voice_attachment(&bot, "voice/test.oga", user, 8, &worker_token).await;
                let _ = done.send(download);
            }));
            let deadline = StdDuration::from_secs(3);
            tokio::time::timeout(deadline, sent.notified()).await?;
            if cancel {
                let directories = voice_directories(user)?;
                assert_eq!(directories.len(), 1);
                let audio = directories[0].join("audio.oga");
                tokio::time::timeout(deadline, async {
                    while tokio::fs::metadata(&audio).await?.len() != 4 {
                        tokio::task::yield_now().await;
                    }
                    anyhow::Ok(())
                })
                .await??;
                assert!(db::user::reserve_admission_task().is_none());
                token.cancel();
            }
            let download = tokio::time::timeout(deadline, result).await??;
            if cancel {
                assert!(download?.is_none());
            } else {
                let Err(error) = download else {
                    anyhow::bail!("An oversized body was accepted")
                };
                assert!(error.to_string().contains("size limit"));
            }
            assert!(voice_directories(user)?.is_empty());
            tokio::time::timeout(deadline, async {
                loop {
                    if db::user::reserve_admission_task().is_some() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            anyhow::Ok(())
        })
        .await?;
        assert!(
            !telegram.is_finished(),
            "The client must finish before the server completes the body"
        );
        release.notify_one();
        telegram.await??;
    }
    Ok(())
}

#[tokio::test]
async fn slash_cancel_disarms_a_published_voice_confirmation_before_its_claim() -> Result<()> {
    use crate::bot::{published_form_tests, telegram_message_tests};
    use teloxide::types::InlineKeyboardButtonKind;

    let database = telegram_message_tests::temporary_database();
    let config =
        telegram_message_tests::runtime(&format!("sqlite://{}", database.display())).await?;
    let user = config.root_user;
    let chat = ChatId(user as i64);
    db::add_user(user, &config.db).await?;
    let generation = db::user::admission_generation(user, &config.db)
        .await?
        .unwrap();
    assert!(db::user::record_user_activity(user, &generation, Utc::now(), &config.db).await?);
    assert_eq!(
        sqlx::query("UPDATE devices SET critical = 1 WHERE entity_id = 'light.floor_lamp'")
            .execute(&config.db)
            .await?
            .rows_affected(),
        1,
    );
    let CommandExecution::NeedsConfirmation { pending_id } =
        crate::core::commands::execute_voice_text(user, true, "переключи Торшер", &config).await?
    else {
        anyhow::bail!("Expected a critical voice confirmation");
    };
    let route = Payload::Command(CommandPayload::Result { id: pending_id });
    let view = router(route.clone(), user, config.clone()).await?;
    let confirm_data = view
        .kb
        .inline_keyboard
        .iter()
        .flatten()
        .find_map(|button| {
            let InlineKeyboardButtonKind::CallbackData(data) = &button.kind else {
                return None;
            };
            matches!(Payload::from_string(data),
            Ok(Payload::Command(CommandPayload::ConfirmReviewed { id, .. })) if id == pending_id)
            .then(|| data.clone())
        })
        .context("Missing reviewed confirmation button")?;

    let (bot, _requests, server) = api(user, vec![]).await?;
    assert!(send_new_view_inner(&bot, chat, user, view, config.clone(), None).await?);
    let anchor = config.sessions.get(&user).unwrap().last_menu_id;
    assert_eq!(
        config.sessions.get(&user).unwrap().current_context,
        route.to_string()
    );
    let storage = InMemStorage::new();

    let release_ack = Arc::new(Notify::new());
    let (confirm_bot, mut confirm_requests, confirm_server) = api(
        user,
        vec![Reply {
            status: 200,
            body: json!({"ok":true,"result":true}).to_string(),
            release: Some(release_ack.clone()),
        }],
    )
    .await?;
    let confirm = json!({"update_id":100,"callback_query":{
        "id":"issued-before-slash-cancel",
        "from":{"id":user,"is_bot":false,"first_name":"Owner"},
        "chat_instance":"private","data":confirm_data,
        "message":{"message_id":anchor,"date":1,"chat":{"id":user,"type":"private"},"text":"Review"}
    }});
    let cancel = json!({"update_id":101,"message":{"message_id":101,"date":1,
        "from":{"id":user,"is_bot":false,"first_name":"Owner"},
        "chat":{"id":user,"type":"private"},"text":"/cancel",
        "entities":[{"type":"bot_command","offset":0,"length":7}]
    }});
    let state = db::user::with_test_admission_capacity(2, async {
        // A serial dispatcher must be able to accept the next update in this
        // chat even while the first acknowledgement is still waiting.
        assert!(
            tokio::time::timeout(
                StdDuration::from_secs(5),
                published_form_tests::dispatch(&config, &confirm_bot, &storage, confirm),
            )
            .await??
        );
        let incoming = request(&mut confirm_requests).await?;
        assert!(incoming["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("answercallbackquery"));
        let pending = db::pending_commands::get_pending(pending_id, user, &config.db)
            .await?
            .unwrap();
        assert_eq!(pending.status, "pending");

        assert!(published_form_tests::dispatch(&config, &bot, &storage, cancel).await?);
        assert!(matches!(
            current_input_payload(&config, user).await?,
            Some(Payload::Home)
        ));
        let after_cancel = db::pending_commands::get_pending(pending_id, user, &config.db)
            .await?
            .unwrap()
            .status;

        release_ack.notify_one();
        tokio::time::timeout(StdDuration::from_secs(5), db::wait_admission_tasks()).await?;
        let after_confirm = db::pending_commands::get_pending(pending_id, user, &config.db)
            .await?
            .unwrap()
            .status;
        let lamp = config
            .ha_client
            .fetch_states_by_ids(&["light.floor_lamp".into()])
            .await?
            .remove(0)
            .state;
        anyhow::Ok((after_cancel, after_confirm, lamp))
    })
    .await?;
    server.abort();
    confirm_server.abort();
    config.db.close().await;
    std::fs::remove_file(database)?;
    assert_eq!(
        state,
        (
            "cancelled".to_owned(),
            "cancelled".to_owned(),
            "off".to_owned()
        )
    );
    Ok(())
}
