use super::*;
use crate::core::types::DisplaySource;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use teloxide::types::MessageId;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout, Duration};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn home_edit_reaches_telegram_while_event_cleanup_waits_for_sqlite() -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "ha-home-heartbeat-{}-{}.db",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(10)),
        )
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    let mut config = crate::test_support::config().await;
    Arc::get_mut(&mut config).unwrap().db = pool.clone();
    let user = 42;
    db::add_user(user, &pool).await?;
    let context = crate::bot::router::Payload::Home.to_string();
    update_user_state_with_mode(
        &config,
        user,
        1,
        &context,
        crate::models::UiMessageMode::Photo,
    )
    .await;
    db::device_event_log::EventLogger::record_event(
        "light.expired",
        "on",
        Utc::now() - chrono::Duration::hours(2),
        &pool,
    )
    .await?;

    let writer = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![(
        200,
        json!({"ok":true,"result":{"message_id":1,"date":1,"chat":{"id":42,"type":"private"},
            "photo":[{"file_id":"a","file_unique_id":"b","width":1,"height":1}]}}),
    )])
    .await?;
    let cancel = CancellationToken::new();
    let _stop = cancel.clone().drop_guard();
    let maintenance = spawn_background_maintenance(bot.clone(), config.clone(), cancel.clone());
    timeout(Duration::from_secs(3), async {
        while config
            .runtime_status
            .read()
            .await
            .last_maintenance_tick_at
            .is_none()
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let (_events, input) = mpsc::channel(10);
    let notification = spawn_notification_processor(input, bot, config.clone(), cancel.clone());
    let edits = timeout(Duration::from_secs(5), server).await???;
    assert!(edits[0]["method"]
        .as_str()
        .unwrap()
        .contains("EditMessageMedia"));
    assert_eq!(
        config.sessions.get(&user).unwrap().last_menu_id,
        MessageId(1).0
    );
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM device_event_log")
        .fetch_one(&pool)
        .await?;
    assert_eq!(events, 1, "cleanup must still be waiting for the writer");

    writer.rollback().await?;
    cancel.cancel();
    timeout(Duration::from_secs(5), notification).await??;
    timeout(Duration::from_secs(5), maintenance).await??;
    pool.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn home_recovers_subscribed_value_after_reconnect_without_inventing_an_event() -> Result<()> {
    let mut config = crate::test_support::config().await;
    let states = Arc::new(crate::ha::CurrentStates::default());
    Arc::get_mut(&mut config).unwrap().ha_current_states = Some(states.clone());
    let user = 42;
    let entity = "light.hall";
    db::add_user(user, &config.db).await?;
    db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
    db::devices::sync_device(entity, "hall", "Light", "light", &config.db).await?;
    db::subscriptions::toggle_subscription(i64::try_from(user)?, entity, &config.db).await?;
    db::device_event_log::EventLogger::record_event(entity, "off", Utc::now(), &config.db).await?;
    config.state_aliases.insert(
        entity.into(),
        HashMap::from([
            ("on".into(), "LIVE-VALUE".into()),
            ("off".into(), "HISTORY-VALUE".into()),
        ]),
    );

    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?;
    let (release, mut transitions) = mpsc::channel::<()>(2);
    let server = tokio::spawn(async move {
        for value in ["off", "on"] {
            let (socket, _) = tcp.accept().await.unwrap();
            let mut socket = accept_async(socket).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"auth_required"}).to_string().into(),
                ))
                .await
                .unwrap();
            let authenticate = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(authenticate.to_text().unwrap()).unwrap()["type"],
                "auth"
            );
            socket
                .send(Message::Text(json!({"type":"auth_ok"}).to_string().into()))
                .await
                .unwrap();
            let subscribe = socket.next().await.unwrap().unwrap();
            let subscribe: Value = serde_json::from_str(subscribe.to_text().unwrap()).unwrap();
            assert_eq!(subscribe["type"], "subscribe_events");
            socket
                .send(Message::Text(
                    json!({"type":"result", "id": subscribe["id"], "success":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let snapshot = socket.next().await.unwrap().unwrap();
            let snapshot: Value = serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
            assert_eq!(snapshot["type"], "get_states");
            socket.send(Message::Text(json!({"type":"result", "id": snapshot["id"], "success":true, "result":[{"entity_id":entity, "state":value}]}).to_string().into())).await.unwrap();
            transitions.recv().await.unwrap();
            socket.close(None).await.unwrap();
        }
    });
    let cancel = CancellationToken::new();
    let _stop_listener = cancel.clone().drop_guard();
    let (tx, mut events) = mpsc::channel(10);
    let listener = crate::ha::spawn_event_listener(
        format!("http://{address}"),
        "test-token".into(),
        cancel.clone(),
        tx,
        states.clone(),
    );

    wait_for_state(&states, true, entity, "off").await?;
    assert!(config
        .get_header_data(user)
        .await
        .iter()
        .any(|item| item.value == "HISTORY-VALUE"));
    release.send(()).await?;
    wait_for_state(&states, false, entity, "off").await?;
    assert!(config.get_header_data(user).await.iter().any(|item| {
        item.value == crate::i18n::t(config.default_language, "system.ha_state_stale")
    }));
    wait_for_state(&states, true, entity, "on").await?;
    let home = config.get_header_data(user).await;
    assert!(home.iter().any(|item| item.value == "LIVE-VALUE"
        && matches!(&item.source,
        Some(DisplaySource::Device { entity_id, .. }) if entity_id == entity)));
    let alerts =
        db::device_event_log::EventLogger::fetch_active_alerts(user, 5, &config.db).await?;
    assert_eq!(
        (alerts[0].last_state.as_str(), alerts[0].event_count),
        ("off", 1)
    );
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    release.send(()).await?;
    timeout(Duration::from_secs(3), server).await??;
    cancel.cancel();
    timeout(Duration::from_secs(3), listener).await??;
    Ok(())
}

async fn wait_for_state(
    states: &crate::ha::CurrentStates,
    fresh: bool,
    entity: &str,
    state: &str,
) -> Result<()> {
    timeout(Duration::from_secs(3), async {
        loop {
            let current = states.read().await;
            if current.fresh == fresh
                && current
                    .by_entity
                    .get(entity)
                    .is_some_and(|entry| entry.state == state)
            {
                break;
            }
            drop(current);
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}
