use super::*;
use futures_util::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use teloxide::update_listeners::AsUpdateStream;

fn message() -> Value {
    json!({
        "message_id":12,"date":1,
        "from":{"id":7,"is_bot":false,"first_name":"Test"},
        "chat":{"id":7,"type":"private"},
        "text":"/start",
        "entities":[{"type":"bot_command","offset":0,"length":6}]
    })
}

fn widget(update_id: u32, query_id: &str) -> Value {
    json!({"update_id":update_id,"widget_query":{
        "id":query_id,"from":message()["from"],"chat":message()["chat"],
        "message_id":12,"type":{"type":"data"},"data":"opaque-key"
    }})
}

fn callback(update: Update) -> CallbackQuery {
    let UpdateKind::CallbackQuery(query) = update.kind else {
        panic!("expected a callback");
    };
    query
}

#[tokio::test]
async fn widget_ticket_handoff_is_single_use_and_classic_cannot_supply_a_marker() -> Result<()> {
    let mut query = callback(normalize(&widget(18, "tracked"))?);
    let ingress = Arc::new(WidgetIngress::default());
    assert_eq!(ingress.arrival(&query), WidgetArrival::Untracked);
    let stop = CancellationToken::new();
    let mut bot = Bot::new("123:test");
    bot = bot.set_api_url("http://127.0.0.1:9".parse()?);
    let received_at = Instant::now();
    assert!(ingress.arm(&bot, &mut query, received_at, &stop));
    let ready = ingress.arrival(&query);
    assert!(matches!(ready, WidgetArrival::Ready(_)));
    assert_eq!(ingress.take(&query), ready);
    assert_eq!(ingress.take(&query), WidgetArrival::Expired);
    assert_eq!(ingress.arrival(&query), WidgetArrival::Expired);
    assert!(!ingress.arm(&bot, &mut query, received_at, &stop));

    let forged = callback(normalize(&json!({"update_id":19,"callback_query":{
        "id":query.id.0,"from":message()["from"],"chat_instance":query.chat_instance,
        "data":"different-route","message":message()
    }}))?);
    assert!(!is_widget(&forged));
    assert_eq!(ingress.arrival(&forged), WidgetArrival::Untracked);
    stop.cancel();
    Ok(())
}

#[tokio::test]
async fn widget_watchdog_arms_entire_poll_batch_before_yield_and_replies_once() -> Result<()> {
    // More expired queries than HTTP slots forces the bounded reply wait.
    let mut batch = vec![json!({"update_id":40,"message":message()})];
    let total = 27;
    for update in 0..total {
        batch.push(widget(41 + update, &format!("query-{update}")));
    }
    batch.push(widget(41 + total, "query-0"));
    let mut replies = vec![(200, json!({"ok":true,"result":batch}))];
    replies.extend((0..total).map(|_| (200, json!({"ok":true,"result":true}))));
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(replies).await?;
    let ingress = Arc::new(WidgetIngress::default());
    let mut listener = listener(bot, ingress.clone(), || panic!("unexpected fallback"));
    let updates = listener.as_stream();
    futures_util::pin_mut!(updates);
    assert_eq!(
        updates
            .next()
            .await
            .context("Expected an ordinary message")??
            .id
            .0,
        40
    );

    // Simulate the dispatcher stopping its polling after the first enqueue.
    let requests = tokio::time::timeout(Duration::from_secs(8), server).await???;
    let distinct = requests[1..]
        .iter()
        .map(|request| {
            assert!(request["method"]
                .as_str()
                .unwrap()
                .contains("answerWidgetQuery"));
            assert_eq!(request["data"], "{\"busy\":true}");
            request["widget_query_id"].as_str().unwrap()
        })
        .collect::<HashSet<_>>();
    assert_eq!(distinct.len(), total as usize);
    for update in 0..total {
        let query = callback(updates.next().await.context("Expected a queued widget")??);
        assert_eq!(query.id.0, format!("html:query-{update}"));
        assert_eq!(ingress.take(&query), WidgetArrival::Expired);
    }
    Ok(())
}

#[test]
fn batch_retains_wire_order_and_never_rolls_back_the_offset() {
    let (_, stop) = mk_stop_token();
    let mut state = PollState::<fn()> {
        bot: Bot::new("123:test"),
        ingress: Arc::default(),
        offset: 100,
        pending: VecDeque::new(),
        stop,
        watchdog_stop: CancellationToken::new(),
        on_rejection: None,
    };
    state.normalize_batch(
        [102, 98, 101, 102, 103]
            .into_iter()
            .map(|id| json!({"update_id":id,"message":message()}))
            .collect(),
        Instant::now(),
    );
    assert_eq!(
        state
            .pending
            .iter()
            .map(|update| update.id.0)
            .collect::<Vec<_>>(),
        [102, 101, 103]
    );
    assert_eq!(state.offset, 104);
    state.normalize_batch(
        vec![json!({"update_id":102,"message":message()})],
        Instant::now(),
    );
    assert_eq!(state.pending.len(), 3);
    assert_eq!(state.offset, 104);
}

#[test]
fn ordinary_command_survives_raw_polling() -> Result<()> {
    let update = normalize(&json!({"update_id":3,"message":message()}))?;
    assert_eq!(update.id, UpdateId(3));
    assert!(crate::bot::is_verified_private_update(&update));
    let UpdateKind::Message(message) = update.kind else {
        panic!("Expected a command message, got {:?}", update.kind);
    };
    assert_eq!(message.text(), Some("/start"));
    assert_eq!(message.entities().unwrap().len(), 1);
    Ok(())
}

#[test]
fn classic_callback_survives_raw_polling() -> Result<()> {
    let update = normalize(&json!({"update_id":4,"callback_query":{
        "id":"classic","from":{"id":7,"is_bot":false,"first_name":"Test"},
        "chat_instance":"chat","data":"existing-route","message":message()
    }}))?;
    assert!(crate::bot::is_verified_private_update(&update));
    let UpdateKind::CallbackQuery(query) = update.kind else {
        panic!("Expected a classic callback, got {:?}", update.kind);
    };
    assert_eq!(query.data.as_deref(), Some("existing-route"));
    assert!(!super::super::is_widget(&query));
    Ok(())
}

#[test]
fn form_reply_preserves_text_sender_and_reply() -> Result<()> {
    let mut reply = message();
    reply["text"] = json!("Название сценария");
    reply["entities"] = json!([]);
    reply["reply_to_message"] = message();
    let update = normalize(&json!({"update_id":5,"message":reply}))?;
    assert!(crate::bot::is_verified_private_update(&update));
    let UpdateKind::Message(message) = update.kind else {
        panic!("Expected a form reply");
    };
    assert_eq!(message.text(), Some("Название сценария"));
    assert_eq!(message.from.as_ref().unwrap().id.0, 7);
    assert_eq!(message.chat.id, ChatId(7));
    assert_eq!(message.reply_to_message().unwrap().id.0, 12);
    Ok(())
}

#[test]
fn voice_message_survives_raw_polling() -> Result<()> {
    let mut voice = message();
    voice.as_object_mut().unwrap().remove("text");
    voice.as_object_mut().unwrap().remove("entities");
    voice["voice"] = json!({
        "file_id":"voice-file","file_unique_id":"unique-voice","duration":2,
        "mime_type":"audio/ogg","file_size":128
    });
    let update = normalize(&json!({"update_id":6,"message":voice}))?;
    let UpdateKind::Message(message) = update.kind else {
        panic!("Expected a voice message");
    };
    assert_eq!(message.voice().unwrap().file.id.0, "voice-file");
    Ok(())
}

#[test]
fn unknown_and_malformed_updates_do_not_reach_dispatcher() {
    for raw in [
        json!({"update_id":7,"future_update":{"data":"private"}}),
        json!({"update_id":8,"message":{"message_id":1,"text":"private"}}),
        json!({"update_id":9,"callback_query":{"id":"q","data":"private"}}),
        json!({"update_id":10,"widget_query":{"id":"q","message_id":1}}),
        json!({"message":message()}),
        json!({"update_id":11}),
    ] {
        assert!(normalize(&raw).is_err());
    }
}

#[test]
fn normalizes_standard_widget_data_queries_and_rejects_wallet_queries() -> Result<()> {
    let mut raw = json!({"update_id":18,"widget_query":{
        "id":"remote-id",
        "from":{"id":7,"is_bot":false,"first_name":"Test"},
        "chat":{"id":7,"type":"private"},
        "chat_instance":"telegram-chat",
        "message_id":12,
        "type":{"type":"data"},
        "data":"opaque-key"
    }});
    let update = normalize(&raw)?;
    assert!(crate::bot::is_verified_private_update(&update));
    let UpdateKind::CallbackQuery(query) = update.kind else {
        panic!("Expected a widget callback");
    };
    assert!(super::super::is_widget(&query));
    assert_eq!(query.id.0, "html:remote-id");
    assert_eq!(query.data.as_deref(), Some("opaque-key"));
    assert_eq!(query.message.unwrap().id().0, 12);

    for kind in ["sign_data", "sent_transaction"] {
        raw["widget_query"]["type"]["type"] = json!(kind);
        assert!(normalize(&raw).is_err());
    }
    Ok(())
}

#[test]
fn fallback_requires_an_explicit_update_type_rejection() {
    for (code, reason) in [
        (400, "Bad Request: unknown update type \"widget_query\""),
        (400, "Bad Request: unsupported update type"),
        (400, "Bad Request: widget_query is not supported"),
        (
            400,
            "Bad Request: allowed_updates includes an invalid update type",
        ),
    ] {
        assert!(rejects_widget_updates(code, reason), "{code} {reason}");
    }
    for (code, reason) in [
        (400, "Bad Request: invalid offset"),
        (400, "Bad Request: could not parse allowed_updates"),
        (401, "Unauthorized"),
        (409, "Conflict: terminated by other getUpdates request"),
        (429, "Too Many Requests"),
        (503, "Service unavailable: widget_query not supported"),
    ] {
        assert!(!rejects_widget_updates(code, reason), "{code} {reason}");
    }
}

#[test]
fn recognizes_widget_edit_errors_by_description() {
    for (reason, expected) in [
        (
            "Bad Request: message to edit not found",
            ApiError::MessageToEditNotFound,
        ),
        (
            "Bad Request: MESSAGE_ID_INVALID",
            ApiError::MessageIdInvalid,
        ),
        (
            "Bad Request: message is not modified",
            ApiError::MessageNotModified,
        ),
        (
            "Bad Request: MESSAGE_NOT_MODIFIED",
            ApiError::MessageNotModified,
        ),
        (
            "Bad Request: message is not modified: new chat data match",
            ApiError::MessageNotModified,
        ),
    ] {
        assert_eq!(widget_edit_error(reason), Some(expected));
    }
    assert!(widget_edit_error("Bad Request: invalid widget data").is_none());
}

#[tokio::test]
async fn polling_continues_with_classic_updates_at_the_same_offset_after_widget_rejection(
) -> Result<()> {
    let callback = json!({"update_id":43,"callback_query":{
        "id":"classic","from":{"id":7,"is_bot":false,"first_name":"Test"},
        "chat_instance":"chat","data":"existing-route","message":message()
    }});
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, json!({"ok":true,"result":[{"update_id":41,"message":message()}]})),
        (401, json!({"ok":false,"error_code":401,"description":"Unauthorized"})),
        (400, json!({"ok":false,"error_code":400,"description":"Bad Request: widget_query is not supported"})),
        (200, json!({"ok":true,"result":[callback]})),
    ])
    .await?;
    let mut api_url = bot.api_url();
    api_url.set_path("/custom-bot-api/");
    let rejected = Arc::new(AtomicBool::new(false));
    let signal = rejected.clone();
    let mut listener = listener(bot.set_api_url(api_url), Arc::default(), move || {
        signal.store(true, Ordering::Relaxed);
    });
    let updates = listener.as_stream();
    futures_util::pin_mut!(updates);
    let first = tokio::time::timeout(Duration::from_secs(5), updates.next())
        .await?
        .context("Expected a command")??;
    assert_eq!(first.id.0, 41);
    assert!(matches!(first.kind, UpdateKind::Message(_)));
    assert!(!rejected.load(Ordering::Relaxed));
    let error = tokio::time::timeout(Duration::from_secs(5), updates.next())
        .await?
        .context("Expected an authorization error")?
        .unwrap_err();
    assert!(error.to_string().contains("Unauthorized"));
    assert!(!rejected.load(Ordering::Relaxed));
    let second = tokio::time::timeout(Duration::from_secs(5), updates.next())
        .await?
        .context("Expected a classic callback")??;
    assert_eq!(second.id.0, 43);
    assert!(matches!(second.kind, UpdateKind::CallbackQuery(query)
        if query.data.as_deref() == Some("existing-route") && !super::super::is_widget(&query)));
    assert!(rejected.load(Ordering::Relaxed));

    let polls = server.await??;
    let combined = json!(["message", "callback_query", "widget_query"]);
    let classic = json!(["message", "callback_query"]);
    assert_eq!(
        polls
            .iter()
            .map(|poll| (&poll["offset"], &poll["allowed_updates"]))
            .collect::<Vec<_>>(),
        vec![
            (&json!(0), &combined),
            (&json!(42), &combined),
            (&json!(42), &combined),
            (&json!(42), &classic)
        ]
    );
    assert!(polls.iter().all(|poll| poll["method"]
        .as_str()
        .is_some_and(|method| method.starts_with("POST /custom-bot-api/bot123:test/getUpdates "))));
    Ok(())
}

#[tokio::test]
async fn polling_observes_flood_wait_without_advancing_the_offset() -> Result<()> {
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (
            200,
            json!({"ok":true,"result":[{"update_id":41,"message":message()}]}),
        ),
        (
            429,
            json!({"ok":false,"error_code":429,"description":"Too Many Requests",
            "parameters":{"retry_after":3}}),
        ),
        (
            200,
            json!({"ok":true,"result":[{"update_id":42,"message":message()}]}),
        ),
    ])
    .await?;
    let mut listener = listener(bot, Arc::default(), || {
        panic!("Flood wait does not disable widgets")
    });
    let updates = listener.as_stream();
    futures_util::pin_mut!(updates);
    assert_eq!(
        updates.next().await.context("Missing first update")??.id.0,
        41
    );
    let started = tokio::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(8), updates.next())
        .await?
        .context("Missing flood-wait response")?
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<RequestError>(),
        Some(RequestError::RetryAfter(seconds)) if seconds.seconds() == 3
    ));
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert_eq!(
        updates.next().await.context("Missing second update")??.id.0,
        42
    );
    let requests = server.await??;
    assert_eq!(requests[1]["offset"], json!(42));
    assert_eq!(requests[2]["offset"], json!(42));
    assert_eq!(
        requests[1]["allowed_updates"],
        requests[2]["allowed_updates"]
    );
    Ok(())
}
