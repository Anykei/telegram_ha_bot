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
) -> Result<()> {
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
    Ok(())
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
