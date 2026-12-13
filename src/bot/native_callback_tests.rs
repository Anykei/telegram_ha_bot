use super::*;
use crate::bot::router::{ControlPayload, DeviceCmd, Payload};
use crate::models::UiMessageMode;
use anyhow::Result;
use serde_json::json;
use std::path::Path;
use teloxide::types::MessageId;

const THERMOSTAT: &str = "climate.bedroom";

async fn runtime(path: &Path) -> Result<(Arc<AppConfig>, Payload)> {
    let pool = db::init(path, Path::new("migrations")).await?;
    let (events, _) = tokio::sync::mpsc::channel(16);
    let ha = Arc::new(crate::ha::mock::MockHa::open(pool.clone(), events).await?);
    ha.seed_inventory().await?;
    let (room, device): (i64, i64) =
        sqlx::query_as("SELECT room_id, id FROM devices WHERE entity_id=?")
            .bind(THERMOSTAT)
            .fetch_one(&pool)
            .await?;
    let mut config = crate::test_support::config().await;
    let inner = Arc::get_mut(&mut config).unwrap();
    inner.db = pool;
    inner.ha_client = ha;
    db::add_user(config.root_user, &config.db).await?;
    crate::core::update_user_state_with_mode(
        &config,
        config.root_user,
        7,
        &Payload::Control(ControlPayload::DeviceControl { room, device }).to_string(),
        UiMessageMode::Photo,
    )
    .await;
    Ok((
        config,
        Payload::Control(ControlPayload::QuickAction {
            room,
            device,
            cmd: DeviceCmd::AdjustTemp(1),
        }),
    ))
}

async fn press(
    config: &Arc<AppConfig>,
    storage: &Arc<InMemStorage<State>>,
    action: &Payload,
    update_id: u32,
    callback_id: &str,
    accepted: bool,
) -> Result<Vec<serde_json::Value>> {
    press_message(
        config,
        storage,
        action,
        (update_id, callback_id),
        7,
        accepted,
    )
    .await
}

async fn press_message(
    config: &Arc<AppConfig>,
    storage: &Arc<InMemStorage<State>>,
    action: &Payload,
    (update_id, callback_id): (u32, &str),
    message_id: i32,
    accepted: bool,
) -> Result<Vec<serde_json::Value>> {
    let update = json!({"update_id":update_id,"callback_query":{
        "id":callback_id,"from":{"id":1,"is_bot":false,"first_name":"Owner"},
        "chat_instance":"private","data":action.to_string(),
        "message":{"message_id":message_id,"date":1,"chat":{"id":1,"type":"private"},"text":"Control"}
    }});
    let mut responses = vec![(200, json!({"ok":true,"result":true}))];
    if accepted {
        responses.push((
            200,
            json!({"ok":true,"result":{"message_id":message_id,"date":1,
            "chat":{"id":1,"type":"private"},"text":"OK"}}),
        ));
    }
    let (bot, server) = router::control_tests::mock_telegram_edits(responses).await?;
    assert!(super::published_form_tests::dispatch(config, &bot, storage, update).await?);
    if accepted {
        tokio::time::timeout(Duration::from_secs(5), async {
            while config.view_updates.contains_key(&config.root_user) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
    }
    let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert_eq!(requests.len(), 1 + usize::from(accepted));
    Ok(requests)
}

async fn target(config: &AppConfig) -> Result<f32> {
    Ok(config
        .ha_client
        .fetch_states_by_ids(&[THERMOSTAT.into()])
        .await?[0]
        .attributes
        .temperature
        .unwrap())
}

#[tokio::test]
async fn old_classic_temperature_button_stays_inert_when_menu_deletion_is_rejected() -> Result<()> {
    let path = super::telegram_message_tests::temporary_database();
    let (config, action) = runtime(&path).await?;
    let storage = InMemStorage::new();
    let user = config.root_user;
    let context = config.sessions.get(&user).unwrap().current_context.clone();
    let view = router::router(Payload::from_string(&context)?, user, config.clone()).await?;
    let (bot, replacement) = router::control_tests::mock_telegram_edits(vec![
        (400, json!({"ok":false,"error_code":400,"description":"Bad Request: message to edit not found"})),
        (200, json!({"ok":true,"result":{"message_id":8,"date":1,
            "chat":{"id":1,"type":"private"},"text":"OK"}})),
        (400, json!({"ok":false,"error_code":400,"description":"Bad Request: message can't be deleted"})),
    ])
    .await?;
    handlers::update_view(&bot, ChatId(1), MessageId(7), user, view, config.clone()).await?;
    let calls = tokio::time::timeout(Duration::from_secs(5), replacement).await???;
    assert!(calls[2]["method"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase()
        .contains("deletemessage"));
    assert_eq!(calls[2]["message_id"], 7);
    assert_eq!(config.sessions.get(&user).unwrap().last_menu_id, 8);

    let active = config.begin_view_update(user);
    db::user::with_test_admission_capacity(2, async {
        press(&config, &storage, &action, 41, "late-tap-old-card", false).await?;
        config.finish_view_update(user, &active);
        tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
        Ok::<(), anyhow::Error>(())
    })
    .await?;
    let claimed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM telegram_callback_claims WHERE callback_id='late-tap-old-card')",
    )
    .fetch_one(&config.db)
    .await?;
    let stale_result = (active.is_cancelled(), claimed, target(&config).await?);
    assert_eq!(stale_result, (false, false, 22.0));

    config.sessions.get_mut(&user).unwrap().ui_message_mode = UiMessageMode::Html;
    press_message(
        &config,
        &storage,
        &action,
        (42, "native-on-widget"),
        8,
        false,
    )
    .await?;
    config.sessions.get_mut(&user).unwrap().ui_message_mode = UiMessageMode::Photo;
    let ui_lock = config.ui_lock_for(user);
    let guard = ui_lock.lock().await;
    let busy = tokio::time::timeout(
        Duration::from_secs(3),
        press_message(
            &config,
            &storage,
            &action,
            (43, "edit-in-progress"),
            8,
            false,
        ),
    )
    .await??;
    drop(guard);
    assert_eq!(
        busy[0]["text"],
        crate::i18n::t(config.default_language, "control.busy")
    );
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM telegram_callback_claims WHERE callback_id IN ('native-on-widget', 'edit-in-progress'))",
    )
    .fetch_one(&config.db)
    .await?);

    // A current Classic card remains usable after switching the saved preference.
    db::interface::set(user, db::interface::InterfaceMode::Html, &config.db).await?;
    press_message(
        &config,
        &storage,
        &action,
        (44, "tap-current-card"),
        8,
        true,
    )
    .await?;
    assert_eq!(target(&config).await?, 22.5);
    config.climate_controls.shutdown().await?;
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn redelivered_temperature_step_never_reaches_ha_twice_even_after_reopen() -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "ha-telegram-native-step-{}-{}.db",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let (config, action) = runtime(&path).await?;
    let storage = InMemStorage::new();
    assert_eq!(target(&config).await?, 22.0);
    press(&config, &storage, &action, 17, "original-tap", true).await?;
    let active_navigation = config.begin_view_update(config.root_user);
    press(&config, &storage, &action, 17, "original-tap", false).await?;
    assert!(!active_navigation.is_cancelled());
    config.finish_view_update(config.root_user, &active_navigation);
    assert_eq!(target(&config).await?, 22.5);
    config.climate_controls.shutdown().await?;
    config.db.close().await;

    let (reopened, action) = runtime(&path).await?;
    let storage = InMemStorage::new();
    press(&reopened, &storage, &action, 17, "original-tap", false).await?;
    assert_eq!(target(&reopened).await?, 22.5);
    press(&reopened, &storage, &action, 18, "second-tap", true).await?;
    assert_eq!(target(&reopened).await?, 23.0);
    reopened.climate_controls.shutdown().await?;
    reopened.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn full_admission_tracker_rejects_before_claim_and_keeps_accepted_climate_receipt(
) -> Result<()> {
    let path = super::telegram_message_tests::temporary_database();
    let (config, action) = runtime(&path).await?;
    let storage = InMemStorage::new();
    db::user::with_test_admission_capacity(1, async {
        let occupied = db::user::reserve_admission_task().unwrap();
        let user = config.root_user;
        let active_view = config.begin_view_update(user);
        let rejected = press(&config, &storage, &action, 21, "saturated", false).await?;
        assert_eq!(
            rejected[0]["text"],
            crate::i18n::t(config.default_language, "control.busy")
        );
        assert!(Arc::ptr_eq(
            &config.view_updates.get(&user).unwrap(),
            &active_view
        ));
        assert!(!active_view.is_cancelled());
        assert_eq!(target(&config).await?, 22.0);
        let claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM telegram_callback_claims WHERE callback_id='saturated')",
        )
        .fetch_one(&config.db)
        .await?;
        assert!(!claimed);

        drop(occupied);
        tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
        let accepted = press(&config, &storage, &action, 21, "saturated", true).await?;
        assert_eq!(
            accepted[0]["text"],
            crate::i18n::t(config.default_language, "climate.queued")
        );
        assert!(accepted[1]["multipart"]
            .as_str()
            .unwrap_or("")
            .contains(crate::i18n::t(config.default_language, "climate.requested")));
        assert_eq!(target(&config).await?, 22.5);
        assert!(active_view.is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
        Ok::<(), anyhow::Error>(())
    })
    .await?;
    config.climate_controls.shutdown().await?;
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}
