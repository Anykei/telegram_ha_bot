use super::*;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;

const LAMP: &str = "light.floor_lamp";
const DEADLINE: Duration = Duration::from_secs(5);

pub(super) fn temporary_database() -> PathBuf {
    std::env::temp_dir().join(format!(
        "ha-telegram-message-{}-{}.db",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ))
}

pub(super) async fn runtime(url: &str) -> Result<Arc<AppConfig>> {
    let pool = db::init(url, "migrations").await?;
    let (events, _) = tokio::sync::mpsc::channel(16);
    let ha = Arc::new(crate::ha::mock::MockHa::open(pool.clone(), events).await?);
    ha.seed_inventory().await?;
    let mut config = crate::test_support::config().await;
    let inner = Arc::get_mut(&mut config).unwrap();
    inner.db = pool;
    inner.ha_client = ha;
    inner.voice_enabled = true;
    Ok(config)
}

fn toggle(update_id: u32, message_id: i32) -> Value {
    json!({
        "update_id": update_id,
        "message": {
            "message_id": message_id, "date": 1,
            "from": {"id": 1, "is_bot": false, "first_name": "Owner"},
            "chat": {"id": 1, "type": "private"},
            "text": "переключи Торшер"
        }
    })
}

fn telegram_success() -> (u16, Value) {
    (
        200,
        json!({"ok": true, "result": {
            "message_id": 7, "date": 1, "chat": {"id": 1, "type": "private"}, "text": "OK"
        }}),
    )
}

async fn lamp_state(config: &AppConfig) -> Result<String> {
    Ok(
        config.ha_client.fetch_states_by_ids(&[LAMP.into()]).await?[0]
            .state
            .clone(),
    )
}

async fn dispatch_toggle(
    config: &Arc<AppConfig>,
    storage: &Arc<InMemStorage<State>>,
    update: Value,
) -> Result<()> {
    let (bot, server) = router::control_tests::mock_telegram_edits(vec![
        telegram_success(),
        (200, json!({"ok": true, "result": true})),
    ])
    .await?;
    assert!(published_form_tests::dispatch(config, &bot, storage, update).await?);
    let requests = tokio::time::timeout(DEADLINE, server).await???;
    assert_eq!(requests.len(), 2);
    Ok(())
}

pub(super) async fn reject_replay(
    config: &Arc<AppConfig>,
    storage: &Arc<InMemStorage<State>>,
    update: Value,
) -> Result<()> {
    let (bot, server) = router::control_tests::mock_telegram_edits(vec![]).await?;
    assert!(
        !tokio::time::timeout(
            DEADLINE,
            published_form_tests::dispatch(config, &bot, storage, update)
        )
        .await??
    );
    assert!(server.await??.is_empty());
    Ok(())
}

#[tokio::test]
async fn text_delivery_is_consumed_across_reopen_even_with_another_update_id() -> Result<()> {
    let path = temporary_database();
    let url = format!("sqlite://{}", path.display());
    let config = runtime(&url).await?;
    let storage = InMemStorage::new();
    assert_eq!(lamp_state(&config).await?, "off");
    dispatch_toggle(&config, &storage, toggle(41, 5)).await?;
    assert_eq!(lamp_state(&config).await?, "on");
    let view_token = config.begin_view_update(config.root_user);
    reject_replay(&config, &storage, toggle(41, 5)).await?;
    assert!(!view_token.is_cancelled());
    config.finish_view_update(config.root_user, &view_token);
    config.db.close().await;

    let config = runtime(&url).await?;
    let storage = InMemStorage::new();
    let admission = db::admission_generation(config.root_user, &config.db).await?;
    db::delete_user(config.root_user, &config.db).await?;
    db::add_user(config.root_user, &config.db).await?;
    assert_ne!(
        admission,
        db::admission_generation(config.root_user, &config.db).await?
    );
    reject_replay(&config, &storage, toggle(42, 5)).await?;
    assert_eq!(lamp_state(&config).await?, "on");
    dispatch_toggle(&config, &storage, toggle(43, 6)).await?;
    assert_eq!(lamp_state(&config).await?, "off");
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn interrupted_text_delivery_does_not_repeat_the_action_after_reopen() -> Result<()> {
    let path = temporary_database();
    let url = format!("sqlite://{}", path.display());
    let config = runtime(&url).await?;
    let started = Arc::new(tokio::sync::Notify::new());
    let (bot, server) = router::control_tests::mock_telegram_responses(
        vec![telegram_success()],
        Some((started.clone(), Arc::new(tokio::sync::Notify::new()))),
    )
    .await?;
    let active_config = config.clone();
    let task = tokio::spawn(async move {
        published_form_tests::dispatch(&active_config, &bot, &InMemStorage::new(), toggle(44, 8))
            .await
    });
    tokio::time::timeout(DEADLINE, started.notified()).await?;
    assert_eq!(lamp_state(&config).await?, "on");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    server.abort();
    config.db.close().await;

    let config = runtime(&url).await?;
    reject_replay(&config, &InMemStorage::new(), toggle(44, 8)).await?;
    assert_eq!(lamp_state(&config).await?, "on");
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}
