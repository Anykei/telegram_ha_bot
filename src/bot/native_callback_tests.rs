use super::*;
use crate::bot::router::{ControlPayload, DeviceCmd, Payload};
use crate::models::UiMessageMode;
use anyhow::Result;
use serde_json::json;

const THERMOSTAT: &str = "climate.bedroom";

async fn runtime(url: &str) -> Result<(Arc<AppConfig>, Payload)> {
    let pool = db::init(url, "migrations").await?;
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
    let update = json!({"update_id":update_id,"callback_query":{
        "id":callback_id,"from":{"id":1,"is_bot":false,"first_name":"Owner"},
        "chat_instance":"private","data":action.to_string(),
        "message":{"message_id":7,"date":1,"chat":{"id":1,"type":"private"},"text":"Control"}
    }});
    let mut responses = vec![(200, json!({"ok":true,"result":true}))];
    if accepted {
        responses.push((
            200,
            json!({"ok":true,"result":{"message_id":7,"date":1,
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
async fn redelivered_temperature_step_never_reaches_ha_twice_even_after_reopen() -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "ha-telegram-native-step-{}-{}.db",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let url = format!("sqlite://{}", path.display());
    let (config, action) = runtime(&url).await?;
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

    let (reopened, action) = runtime(&url).await?;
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
    let url = format!("sqlite://{}", path.display());
    let (config, action) = runtime(&url).await?;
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
