use super::*;
use crate::ha::client::HistoryResult;
use crate::ha::models::Entity;
use crate::ha::{HomeAssistantClient, Room};
use futures_util::{future, stream, Stream, StreamExt};
use serde_json::json;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use teloxide::stop::{mk_stop_token, StopToken};
use teloxide::types::{Message, UpdateId, UpdateKind};
use teloxide::update_listeners::{StatefulListener, UpdateListener};
use tokio::sync::Notify;
use tokio::time::timeout;

type TestUpdates = Pin<Box<dyn Stream<Item = Result<Update, Infallible>> + Send>>;

fn listener(updates: Vec<Update>) -> impl UpdateListener<Err = Infallible> + Send {
    fn as_stream(state: &mut (TestUpdates, StopToken)) -> &mut TestUpdates {
        &mut state.0
    }

    let (stop, flag) = mk_stop_token();
    let updates: TestUpdates = Box::pin(stream::iter(updates.into_iter().map(Ok)).chain(
        stream::once(flag).filter_map(|()| future::ready(None::<Result<Update, Infallible>>)),
    ));
    StatefulListener::new(
        (updates, stop),
        as_stream,
        |state: &mut (TestUpdates, StopToken)| state.1.clone(),
    )
}

#[derive(Default)]
struct InFlightHa {
    calls: AtomicUsize,
    dispatched: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl HomeAssistantClient for InFlightHa {
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    async fn fetch_rooms(&self) -> Result<Vec<Room>> {
        Ok(vec![])
    }

    async fn fetch_history(&self, _: &str, _: u32, _: i32) -> Result<HistoryResult> {
        anyhow::bail!("No history request expected")
    }

    async fn fetch_states_by_ids(&self, ids: &[String]) -> Result<Vec<Entity>> {
        assert_eq!(ids, &["light.desk"]);
        Ok(vec![serde_json::from_value(
            json!({"entity_id":"light.desk", "name":"Desk", "state":"off"}),
        )?])
    }

    async fn fetch_action_entities(&self) -> Result<Vec<Entity>> {
        Ok(vec![])
    }

    async fn call_service(&self, domain: &str, service: &str, id: &str) -> Result<()> {
        assert_eq!((domain, service, id), ("light", "toggle", "light.desk"));
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.dispatched.notify_one();
        self.release.notified().await;
        Ok(())
    }

    async fn call_service_with_data(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: serde_json::Value,
    ) -> Result<()> {
        anyhow::bail!("No parameterized command expected")
    }
}

#[tokio::test]
async fn shutdown_drains_accepted_text_command_before_database_close() -> Result<()> {
    let mut config = test_support::config().await;
    let ha = Arc::new(InFlightHa::default());
    Arc::get_mut(&mut config).unwrap().ha_client = ha.clone();
    db::add_user(42, &config.db).await?;
    db::rooms::sync_rooms_from_ha("study", "Study", &config.db).await?;
    db::devices::sync_device("light.desk", "study", "Desk", "light", &config.db).await?;
    db::subscriptions::toggle_hidden("light.desk", &config.db).await?;
    let candidates =
        crate::bot::text_commands::device_candidates(42, false, "desk", &config).await?;
    assert_eq!(
        candidates.len(),
        1,
        "The test command must resolve one device"
    );

    let get_me = json!({"ok":true,"result":{"id":1,"is_bot":true,"first_name":"Bot",
        "username":"test_bot","can_join_groups":false,"can_read_all_group_messages":false,
        "supports_inline_queries":false,"has_main_web_app":false}});
    let message = json!({"ok":true,"result":{"message_id":50,"date":1,"chat":{"id":42,"type":"private"},"text":"Sent"}});
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, get_me),
        (200, message),
        (200, json!({"ok":true,"result":true})),
    ])
    .await?;
    let update = |id| -> Result<Update> {
        let message = serde_json::from_value::<Message>(json!({
            "message_id":id,"date":1,"chat":{"id":42,"type":"private"},
            "from":{"id":42,"is_bot":false,"first_name":"Tester"},"text":"desk toggle"
        }))
        .context("Prepare Telegram text message for shutdown test")?;
        Ok(Update {
            id: UpdateId(id),
            kind: UpdateKind::Message(message),
        })
    };
    let cancel = CancellationToken::new();
    let entered = Arc::new(AtomicUsize::new(0));
    let inspect = {
        let entered = entered.clone();
        dptree::inspect(move || {
            entered.fetch_add(1, Ordering::SeqCst);
        })
    };
    let mut dispatcher = Dispatcher::builder(
        bot,
        gate_telegram_updates(cancel.clone(), inspect.chain(bot::schema())),
    )
    .default_handler(|_: Arc<Update>| async {})
    .dependencies(dptree::deps![
        config.clone(),
        InMemStorage::<bot::State>::new()
    ])
    .build();
    let shutdown = dispatcher.shutdown_token();
    let task = dispatcher.try_dispatch_with_listener(
        listener(vec![update(1)?, update(2)?]),
        LoggingErrorHandler::new(),
    );
    tokio::pin!(task);
    tokio::select! {
        result = &mut task => panic!("Dispatcher returned before the HA call: {result:?}"),
        started = timeout(Duration::from_secs(3), ha.dispatched.notified()) => {
            started.with_context(|| format!(
                "The accepted command did not reach HA; {} updates crossed the shutdown gate",
                entered.load(Ordering::SeqCst),
            ))?;
        }
    }
    cancel.cancel();
    mark_shutdown_status(&config, "test shutdown").await;
    let drain = finish_dispatching(task.as_mut(), &shutdown, None);
    tokio::pin!(drain);
    assert!(futures_util::poll!(&mut drain).is_pending());
    assert!(!config.db.is_closed());
    ha.release.notify_one();
    timeout(Duration::from_secs(3), drain)
        .await
        .context("The dispatcher did not drain the accepted command after HA replied")??;

    let status: String = sqlx::query_scalar(
        "SELECT status FROM activity_log WHERE user_id = 42 AND entity_type = 'command'",
    )
    .fetch_one(&config.db)
    .await?;
    let requests = timeout(Duration::from_secs(3), server)
        .await
        .context("Telegram did not receive getMe, sendMessage and deleteMessage")???;
    assert!(requests[1]["method"]
        .as_str()
        .unwrap()
        .contains("SendMessage"));
    assert!(requests[2]["method"]
        .as_str()
        .unwrap()
        .contains("DeleteMessage"));
    assert_eq!(status, "ok");
    assert_eq!(ha.calls.load(Ordering::SeqCst), 1);
    assert_eq!(entered.load(Ordering::SeqCst), 1);
    config.db.close().await;
    Ok(())
}

#[tokio::test]
async fn shutdown_drains_notifications_after_dequeued_ha_events() -> Result<()> {
    let config = test_support::config().await;
    db::add_user(42, &config.db).await?;
    db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
    db::devices::sync_device("binary_sensor.door", "hall", "Door", "door", &config.db).await?;
    db::subscriptions::toggle_hidden("binary_sensor.door", &config.db).await?;
    db::subscriptions::toggle_subscription(42, "binary_sensor.door", &config.db).await?;
    assert_eq!(
        db::subscriptions::get_subscribers("binary_sensor.door", &config.db).await?,
        vec![42]
    );

    let message = json!({"ok":true,"result":{"message_id":50,"date":1,"chat":{"id":42,"type":"private"},"text":"Sent"}});
    let (bot, server) =
        crate::bot::router::control_tests::mock_telegram_edits(vec![(200, message)]).await?;
    let stop = CancellationToken::new();
    let delivery_stop = CancellationToken::new();
    let delivery = core::notification_delivery::spawn_worker(
        bot.clone(),
        config.clone(),
        delivery_stop.clone(),
    );
    let (events, rx) = mpsc::channel(1);
    let processor = core::spawn_notification_processor(rx, bot, config.clone(), stop.clone());
    let processor_status = processor.abort_handle();
    let db_connection = config.db.acquire().await?;
    events
        .send(crate::ha::NotifyEvent {
            received_at: Utc::now(),
            entity_id: "binary_sensor.door".into(),
            old_state: "off".into(),
            new_state: "on".into(),
            friendly_name: "Door".into(),
            device_class: Some("door".into()),
        })
        .await?;
    // The test pool has one connection. Once the event leaves the channel it
    // cannot finish looking up its recipients until that connection is released.
    drop(timeout(Duration::from_secs(3), events.reserve()).await??);
    stop.cancel();

    let (finish_recordings, held_recordings) = tokio::sync::oneshot::channel();
    let recordings = tokio::spawn(async move {
        held_recordings.await.expect("Release the recording worker");
    });
    let drain = wait_for_notification_workers(
        processor,
        recordings,
        delivery,
        delivery_stop.clone(),
        Instant::now() + Duration::from_secs(8),
    );
    tokio::pin!(drain);
    assert!(futures_util::poll!(&mut drain).is_pending());
    assert!(!delivery_stop.is_cancelled());
    drop(db_connection);

    let requests = timeout(Duration::from_secs(3), server).await???;
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["method"]
        .as_str()
        .unwrap()
        .contains("SendMessage"));
    timeout(Duration::from_secs(3), async {
        while !processor_status.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(futures_util::poll!(&mut drain).is_pending());
    assert!(!delivery_stop.is_cancelled());
    finish_recordings
        .send(())
        .expect("Recording worker is waiting");
    assert!(timeout(Duration::from_secs(3), drain).await?);
    assert_eq!(config.runtime_status.read().await.notification_overflow, 0);
    Ok(())
}

#[tokio::test]
async fn closed_notification_queue_is_a_delivery_failure() -> Result<()> {
    let config = test_support::config().await;
    db::add_user(42, &config.db).await?;
    drop(core::notification_delivery::hold_delivery(&config, 1));
    let error = core::notification_delivery::enqueue(
        &config,
        crate::models::NotificationData {
            recipients: vec![42],
            human_state: "test".into(),
            critical: false,
            scope: crate::models::NotificationScope::Camera(1),
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("queue is closed"));
    let status = config.runtime_status.read().await;
    assert_eq!(status.notification_overflow, 0);
    assert_eq!(status.notifications_failed, 1);
    Ok(())
}

#[tokio::test]
async fn shutdown_while_get_me_is_pending_does_not_start_dispatch() -> Result<()> {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let bot = bot::init("123:test-token".into())
        .set_api_url(format!("http://{}", server.local_addr()?).parse()?);
    let mut dispatcher = Dispatcher::builder(bot, bot::schema())
        .dependencies(dptree::deps![
            test_support::config().await,
            InMemStorage::<bot::State>::new()
        ])
        .build();
    let shutdown = dispatcher.shutdown_token();
    let task = dispatcher.try_dispatch_with_listener(listener(vec![]), LoggingErrorHandler::new());
    tokio::pin!(task);
    let (_socket, _) = tokio::select! {
        _ = &mut task => panic!("getMe must still be pending"),
        accepted = timeout(Duration::from_secs(3), server.accept()) => accepted??,
    };
    timeout(
        Duration::from_secs(1),
        finish_dispatching(task.as_mut(), &shutdown, None),
    )
    .await??;
    assert!(shutdown.shutdown().is_err());
    Ok(())
}

#[tokio::test]
async fn shutdown_reports_a_worker_aborted_at_the_shared_cutoff() {
    let handle = tokio::spawn(future::pending());
    let cutoff = Instant::now();
    let completed = wait_for_background_tasks(vec![("stuck test worker", handle)], cutoff).await;
    assert!(!completed);
}
