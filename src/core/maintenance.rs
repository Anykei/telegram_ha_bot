use std::sync::Arc;

use anyhow::Context;
use chrono::{Duration as ChronoDuration, Utc};
use log::{debug, error, info};
use teloxide::Bot;
use tokio::task::JoinHandle;
use tokio::time::{interval, Duration, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::db;
use crate::ha::models::Entity;
use crate::ha::Room;
use crate::models::AppConfig;

pub fn spawn_background_maintenance(
    bot: Bot,
    config: Arc<AppConfig>,
    cancel_token: CancellationToken,
) -> JoinHandle<()> {
    info!("Core: Background maintenance started");

    tokio::spawn(async move {
        start_background_maintenance(bot, config, cancel_token).await;
    })
}

pub async fn start_background_maintenance(
    _bot: Bot,
    config: Arc<AppConfig>,
    cancel_token: CancellationToken,
) {
    let mut interval = interval(Duration::from_secs(
        config.background_maintenance_interval_s,
    ));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                record_maintenance_tick(&config).await;

                let ttl = config.ttl_notifications;
                match db::device_event_log::EventLogger::purge_old_events(ttl, &config.db).await {
                    Ok(count) => if count > 0 { debug!("Maintenance: удалено {} старых записей лога", count); },
                    Err(e) => error!("Maintenance error: {}", e),
                }

                cleanup_expired_sessions(&config).await;
                cleanup_activity_log(&config).await;
                cleanup_pending_commands(&config).await;
                if let Err(error) = db::ui_drafts::purge_expired(&config.db).await {
                    error!("UI draft cleanup error: {}", error);
                }
                cleanup_camera_recordings(&config).await;
                refresh_system_data(&config).await;
            }
            _ = cancel_token.cancelled() => {
                info!("⚙️ Core: Worker was stopped.");
                break;
            }
        }
    }
}

async fn cleanup_pending_commands(config: &Arc<AppConfig>) {
    if let Err(error) = db::ui_confirmations::purge_expired(&config.db).await {
        error!("UI confirmation cleanup error: {}", error);
    }
    if let Err(error) = db::ui_confirmations::purge_old_telegram_callbacks(&config.db).await {
        error!("Telegram callback claim cleanup error: {}", error);
    }
    if let Err(error) = db::telegram_message_claims::purge_old(&config.db).await {
        error!("Telegram message claim cleanup error: {}", error);
    }
    match db::pending_commands::expire_old(&config.db).await {
        Ok(count) if count > 0 => debug!("Maintenance: expired {} pending commands", count),
        Err(e) => error!("Pending command cleanup error: {}", e),
        _ => {}
    }
}

async fn cleanup_activity_log(config: &Arc<AppConfig>) {
    let retention_days =
        db::settings::get_i64(db::settings::ACTIVITY_LOG_RETENTION_DAYS, &config.db)
            .await
            .ok()
            .flatten()
            .unwrap_or(30);

    if retention_days <= 0 {
        return;
    }

    let cutoff = Utc::now() - ChronoDuration::days(retention_days);
    match db::activity_log::purge_older_than(cutoff, &config.db).await {
        Ok(count) if count > 0 => debug!("Maintenance: removed {} old activity log rows", count),
        Err(e) => error!("Activity log cleanup error: {}", e),
        _ => {}
    }
}

async fn refresh_system_data(config: &Arc<AppConfig>) {
    match config.ha_client.fetch_rooms().await {
        Ok(rooms) => match refresh_room(&rooms, config).await {
            Ok(()) => record_ha_sync_success(config).await,
            Err(e) => {
                let message = format!("{e:#}");
                error!("Background sync error: {}", message);
                record_ha_sync_error(config, message).await;
            }
        },
        Err(e) => {
            let message = e.to_string();
            error!("Failed to fetch rooms from HA: {}", message);
            record_ha_sync_error(config, message).await;
        }
    }
}

async fn record_maintenance_tick(config: &Arc<AppConfig>) {
    config.runtime_status.write().await.last_maintenance_tick_at = Some(Utc::now());
}

async fn record_ha_sync_success(config: &Arc<AppConfig>) {
    let mut status = config.runtime_status.write().await;
    status.last_ha_sync_at = Some(Utc::now());
    status.last_ha_sync_error = None;
}

async fn record_ha_sync_error(config: &Arc<AppConfig>, error: String) {
    config.runtime_status.write().await.last_ha_sync_error = Some(error);
}

async fn refresh_room(rooms: &Vec<Room>, config: &Arc<AppConfig>) -> anyhow::Result<()> {
    let mut all_synced_entity_ids = Vec::new();
    let mut sync_errors = Vec::new();

    for room in rooms {
        match db::rooms::sync_rooms_from_ha(&room.id, &room.name, &config.db).await {
            Ok(_) => {
                // Собираем все entity_id, которые были синхронизированы
                for entity in &room.entities {
                    all_synced_entity_ids.push(entity.entity_id.clone());
                }

                if let Err(e) = refresh_entities(&room.id, &room.entities, config).await {
                    let message = format!("Failed to refresh entities for room {}: {}", room.id, e);
                    error!("{}", message);
                    sync_errors.push(message);
                }
            }
            Err(e) => {
                let message = format!("Failed to sync room {}: {}", room.id, e);
                error!("{}", message);
                sync_errors.push(message);
            }
        }
    }

    if !sync_errors.is_empty() {
        anyhow::bail!(
            "HA sync completed with errors; skipped archiving missing devices: {}",
            sync_errors.join("; ")
        );
    }

    // После синхронизации всех устройств архивируем те, которых больше нет
    let archived = db::devices::archive_missing_devices(&all_synced_entity_ids, &config.db)
        .await
        .context("Failed to archive missing devices")?;
    if archived > 0 {
        info!("Архивировано {} устройств", archived);
    }

    Ok(())
}

async fn refresh_entities(
    area_id: &str,
    entities: &Vec<Entity>,
    config: &Arc<AppConfig>,
) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for ent in entities {
        let device_class = ent.device_class.as_deref().unwrap_or("undefined");

        if let Err(e) =
            db::devices::sync_device(&ent.entity_id, area_id, &ent.name, device_class, &config.db)
                .await
        {
            let message = format!("Failed to sync device {}: {}", ent.entity_id, e);
            error!("{}", message);
            errors.push(message);
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("; "))
    }
}

pub(crate) async fn cleanup_expired_sessions(config: &Arc<AppConfig>) {
    let Some(cutoff) =
        crate::options::session_expiration_cutoff(Utc::now(), config.session_ttl_hours)
    else {
        error!(
            "Cannot calculate session expiration cutoff for TTL {}h",
            config.session_ttl_hours
        );
        return;
    };

    let expired_user_ids: Vec<u64> = config
        .sessions
        .iter()
        .filter_map(|entry| {
            if entry.value().last_seen_at < cutoff {
                Some(*entry.key())
            } else {
                None
            }
        })
        .collect();

    if expired_user_ids.is_empty() {
        return;
    }

    for user_id in expired_user_ids {
        let _lifecycle = config.admission_lifecycle.lock().await;
        // A user can become active after the candidate snapshot was collected.
        // Serialize with activity/session saves and check the current lease.
        if config
            .sessions
            .get(&user_id)
            .is_none_or(|session| session.last_seen_at >= cutoff)
        {
            continue;
        }
        config.cancel_view_update(user_id);
        config.clear_form_binding(user_id);
        config.sessions.remove(&user_id);
        config.html_ui.clear(user_id);
        config.html_ui.retry_delivery(user_id);

        if let Err(e) = db::clear_user_session(user_id, &config.db).await {
            error!("Failed to clear expired session {}: {}", user_id, e);
        } else {
            debug!("Maintenance: cleared expired session {}", user_id);
        }
    }
}

pub(crate) async fn cleanup_camera_recordings(config: &Arc<AppConfig>) {
    config.camera_recording_recovery.retry_pending(config).await;
    if let Err(error) = config
        .camera_recording_recovery
        .retry_startup_recovery(config)
        .await
    {
        error!("Maintenance: interrupted recording recovery unavailable: {error:#}");
        return;
    }
    // Retry existing deletions first. Storage errors never hide additional archives.
    match crate::core::camera_recording::retry_pending_recording_deletes(config).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            error!("Maintenance: pending recording cleanup failed: {}", error);
            return;
        }
    }
    crate::core::camera_recording::cleanup_recording_tmp_files(config).await;

    match db::camera_recording_sessions::expired_session_ids(&config.db).await {
        Ok(session_ids) => {
            for session_id in session_ids {
                match crate::core::camera_recording::delete_recording_session_files_if_unpinned(
                    config, session_id,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(error) => {
                        error!(
                            "Maintenance: failed to delete expired recording session {}: {}",
                            session_id, error
                        );
                        return;
                    }
                }
            }
        }
        Err(error) => error!("Maintenance: failed to list expired recordings: {}", error),
    }

    let quota_mb = db::settings::get_i64(db::settings::CAMERA_RECORDING_MAX_STORAGE_MB, &config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(0);
    if quota_mb <= 0 {
        return;
    }

    let quota_bytes = quota_mb.saturating_mul(1024 * 1024);
    for _ in 0..128 {
        let size = match db::camera_recording_segments::sum_ready_size_bytes(&config.db).await {
            Ok(size) => size,
            Err(error) => {
                error!(
                    "Maintenance: failed to calculate recording quota: {}",
                    error
                );
                return;
            }
        };

        if size <= quota_bytes {
            break;
        }

        let session_id =
            match db::camera_recording_segments::oldest_quota_candidate(&config.db).await {
                Ok(Some(session_id)) => session_id,
                Ok(None) => break,
                Err(error) => {
                    error!("Maintenance: failed to find a quota recording: {}", error);
                    return;
                }
            };

        match crate::core::camera_recording::delete_recording_session_files_if_unpinned(
            config, session_id,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                error!(
                    "Maintenance: failed to delete quota recording session {}: {}",
                    session_id, error
                );
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_inventory_archive_preserves_last_success_until_the_next_sync(
    ) -> anyhow::Result<()> {
        let mut config = crate::test_support::config().await;
        let (events, _) = tokio::sync::mpsc::channel(1);
        let ha = crate::ha::mock::MockHa::open(config.db.clone(), events).await?;
        ha.seed_inventory().await?;
        Arc::get_mut(&mut config).unwrap().ha_client = Arc::new(ha);
        db::rooms::sync_rooms_from_ha("old-room", "Old room", &config.db).await?;
        db::devices::sync_device("light.stale", "old-room", "Old light", "light", &config.db)
            .await?;
        let previous = Utc::now() - ChronoDuration::days(1);
        config.runtime_status.write().await.last_ha_sync_at = Some(previous);
        sqlx::query(
            "CREATE TRIGGER reject_device_archive BEFORE UPDATE OF archived ON devices
             WHEN OLD.entity_id='light.stale' AND NEW.archived=1
             BEGIN SELECT RAISE(ABORT, 'fixture rejected archival'); END",
        )
        .execute(&config.db)
        .await?;

        refresh_system_data(&config).await;
        {
            let status = config.runtime_status.read().await;
            assert_eq!(status.last_ha_sync_at, Some(previous));
            assert!(status
                .last_ha_sync_error
                .as_deref()
                .is_some_and(|error| error.contains("archive missing devices")));
        }
        sqlx::query("DROP TRIGGER reject_device_archive")
            .execute(&config.db)
            .await?;
        refresh_system_data(&config).await;
        let status = config.runtime_status.read().await;
        assert!(status.last_ha_sync_at.is_some_and(|time| time > previous));
        assert!(status.last_ha_sync_error.is_none());
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT archived FROM devices WHERE entity_id='light.stale'"
            )
            .fetch_one(&config.db)
            .await?
        );
        Ok(())
    }
}
