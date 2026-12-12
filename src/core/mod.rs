pub(crate) mod action_groups;
pub(crate) mod action_results;
pub(crate) mod action_schedules;
pub(crate) mod camera_health;
pub(crate) mod camera_pre_roll;
pub(crate) mod camera_recording;
pub(crate) mod camera_recording_matcher;
pub(crate) mod camera_snapshots;
pub(crate) mod cameras;
pub(crate) mod climate_control;
pub(crate) mod commands;
pub mod devices;
pub(crate) mod maintenance;
mod notification;
pub(crate) use notification::{enqueue_current_refresh, enqueue_view_refresh};
#[cfg(test)]
mod header_tests;
pub(crate) mod notification_delivery;
pub(crate) mod presentation;
pub(crate) mod types;
pub(crate) mod ui_background;
pub(crate) mod voice;

use crate::db;
use crate::models::{AppConfig, UserSession};
use chrono::{DateTime, Utc};
pub use maintenance::spawn_background_maintenance;
pub use notification::spawn_notification_processor;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct HeaderItem {
    #[serde(default)]
    pub source: Option<crate::core::types::DisplaySource>,
    #[serde(default)]
    pub additional_sources: Vec<crate::core::types::DisplaySource>,
    pub icon: String,
    pub label: String,
    pub value: String,
    pub last_update: DateTime<Utc>,
}

impl AppConfig {
    pub async fn get_header_data(&self, user_id: u64) -> Vec<HeaderItem> {
        use crate::core::presentation::StateFormatter;
        use crate::i18n::t;
        let mut items = Vec::new();
        let lang = db::get_user_language(user_id, &self.db)
            .await
            .ok()
            .flatten()
            .unwrap_or(self.default_language);

        if self.ha_client.is_mock() {
            items.push(HeaderItem {
                icon: "🧪".into(),
                label: if lang == crate::i18n::Language::Ru {
                    "Тестовый дом"
                } else {
                    "Test home"
                }
                .into(),
                value: if lang == crate::i18n::Language::Ru {
                    "Устройства виртуальные"
                } else {
                    "Virtual devices"
                }
                .into(),
                last_update: Utc::now(),
                ..Default::default()
            });
        }

        let window_mins = self.ttl_notifications;

        let runtime_status = self.runtime_status.read().await.clone();
        if let Some(shutdown_requested_at) = runtime_status.shutdown_requested_at {
            let reason = runtime_status
                .shutdown_reason
                .as_deref()
                .unwrap_or("shutdown signal");
            items.push(HeaderItem {
                source: None,
                additional_sources: Vec::new(),
                icon: "🛑".into(),
                label: t(lang, "system.shutdown.label").into(),
                value: format!("{}: {}", t(lang, "system.shutdown.value"), reason),
                last_update: shutdown_requested_at,
            });
        }

        // 1. Показываем активные записи камер как глобальный статус.
        match db::cameras::list_accessible_cameras(user_id, user_id == self.root_user, &self.db)
            .await
        {
            Ok(cameras) => {
                let camera_ids = cameras.iter().map(|camera| camera.id).collect::<Vec<_>>();
                match db::camera_recording_sessions::list_active_sessions_for_cameras(
                    &camera_ids,
                    &self.db,
                )
                .await
                {
                    Ok(sessions) => {
                        let mut active_by_camera = HashMap::new();
                        for session in sessions {
                            active_by_camera.entry(session.camera_id).or_insert(session);
                        }

                        for camera in cameras {
                            if let Some(session) = active_by_camera.get(&camera.id) {
                                let remaining = session
                                    .stop_after_at
                                    .signed_duration_since(Utc::now())
                                    .num_seconds()
                                    .max(0);
                                let remaining =
                                    crate::core::camera_recording::format_recording_duration(
                                        remaining,
                                    );

                                items.push(HeaderItem {
                                    source: Some(crate::core::types::DisplaySource::Camera {
                                        id: camera.id,
                                    }),
                                    additional_sources: Vec::new(),
                                    icon: "🔴".into(),
                                    label: format!(
                                        "{} · {}",
                                        t(lang, "recording.header"),
                                        camera.name
                                    ),
                                    value: format!(
                                        "{} · {} {}",
                                        t(lang, "recording.active"),
                                        t(lang, "recording.remaining"),
                                        remaining
                                    ),
                                    last_update: session.last_event_at,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        error!("Ошибка БД при сборе активных записей для шапки: {}", e);
                    }
                }
            }
            Err(e) => {
                error!("Ошибка БД при сборе камер для шапки: {}", e);
            }
        }

        // The journal determines which subscriptions appear and how many events
        // they have. The live view only supplies the current value for those rows.
        let alerts =
            db::device_event_log::EventLogger::fetch_active_alerts(user_id, window_mins, &self.db)
                .await;
        let mut current_by_entity = HashMap::new();
        let mut ha_states_fresh = false;
        if let Some(current_states) = &self.ha_current_states {
            let current = current_states.read().await;
            ha_states_fresh = current.fresh;
            if !current.fresh {
                items.push(HeaderItem {
                    icon: "⚠️".into(),
                    label: t(lang, "system.label").into(),
                    value: t(lang, "system.ha_state_stale").into(),
                    last_update: current.last_snapshot_at.unwrap_or_else(Utc::now),
                    ..Default::default()
                });
            }
            if let Ok(alerts) = &alerts {
                for alert in alerts {
                    if let Some(state) = current.by_entity.get(&alert.entity_id) {
                        current_by_entity.insert(alert.entity_id.clone(), state.clone());
                    }
                }
            }
        }

        match alerts {
            Ok(alerts) => {
                for alert in alerts {
                    // The rendered alert keeps the identity it disclosed. A
                    // later ACL check must not reconstruct a different set of
                    // currently visible devices and accept this old snapshot.
                    let Ok(Some(device_id)) =
                        sqlx::query_scalar::<_, i64>("SELECT id FROM devices WHERE entity_id = ?")
                            .bind(&alert.entity_id)
                            .fetch_optional(&self.db)
                            .await
                    else {
                        continue;
                    };
                    // А. Определяем домен и класс (для иконок)
                    let domain = alert.entity_id.split('.').next().unwrap_or("");
                    let current = current_by_entity.get(&alert.entity_id);
                    let class = current
                        .and_then(|state| state.device_class.as_deref())
                        .unwrap_or_default();
                    let raw_state = match current {
                        Some(state) => state.state.as_str(),
                        None if ha_states_fresh => "unavailable",
                        None => alert.last_state.as_str(),
                    };

                    // Б. Получаем локализованное имя устройства (Алиас)
                    let name = self
                        .name_aliases
                        .get(&alert.entity_id)
                        .map(|r| r.value().clone())
                        .unwrap_or_else(|| alert.entity_id.clone());

                    // В. Получаем префикс комнаты (Breadcrumbs)
                    let mut additional_sources = Vec::new();
                    let room_prefix = if let Ok(Some(rid)) =
                        db::devices::get_room_id_by_entity(&alert.entity_id, &self.db).await
                    {
                        if let Ok(Some(room)) = db::rooms::get_room_by_id(rid, &self.db).await {
                            additional_sources
                                .push(crate::core::types::DisplaySource::Room { id: room.id });
                            format!("{} • ", room.alias.as_deref().unwrap_or(&room.area))
                        } else {
                            "".to_string()
                        }
                    } else {
                        "".to_string()
                    };

                    // Г. Форматируем состояние и иконку через ядро
                    let inverted = db::devices::is_state_inverted(&alert.entity_id, &self.db)
                        .await
                        .unwrap_or(false);
                    let logical_state = StateFormatter::logical_state(raw_state, inverted);
                    let state_alias =
                        self.state_alias_for_display(&alert.entity_id, raw_state, inverted);
                    let icon = StateFormatter::get_icon(domain, class, &logical_state);
                    let human_state = StateFormatter::format_state_value_with_alias(
                        domain,
                        class,
                        raw_state,
                        inverted,
                        state_alias.as_deref(),
                    );

                    // Д. Форматируем мета-информацию (счетчик)
                    let count_suffix = if alert.event_count > 1 {
                        format!(" [x{}]", alert.event_count)
                    } else {
                        "".to_string()
                    };

                    // Собираем элемент для шапки
                    items.push(HeaderItem {
                        source: Some(crate::core::types::DisplaySource::Device {
                            id: device_id,
                            entity_id: alert.entity_id.clone(),
                        }),
                        additional_sources,
                        icon: icon.into(),
                        label: format!("{}{}", room_prefix, name),
                        value: format!("{human_state}{count_suffix}"),
                        last_update: alert.last_updated,
                    });
                }
            }
            Err(e) => {
                error!("Ошибка БД при сборе данных для шапки: {}", e);
                items.push(HeaderItem {
                    icon: "⚠️".into(),
                    label: t(lang, "system.label").into(),
                    value: t(lang, "system.event_log_unavailable").into(),
                    last_update: Utc::now(),
                    ..Default::default()
                });
            }
        }

        // 3. Если событий не было — выводим "чистый" статус
        if items.is_empty() {
            items.push(HeaderItem {
                source: None,
                additional_sources: Vec::new(),
                icon: "✅".into(), // Сменил 🏠 на ✅ для лучшего контраста при алерте
                label: t(lang, "system.label").into(),
                value: t(lang, "system.ok").into(),
                last_update: Utc::now(),
            });
        }

        items
    }
}

// TODO realization pinned in future
// pub async fn get_header_data(&self, user_id: u64) -> Vec<HeaderItem> {

// pub async fn get_header_data(&self, user_id: u64) -> Vec<HeaderItem> {
//     let mut items = Vec::new();

// let alerts = crate::db::active_alerts::get_user_alerts(&self.db, user_id).await.context("failed to get user alerts").unwrap();
//
// if let Some((eid, state, count, last_update_time)) = alerts.into_iter().next() {
//     let name = self.name_aliases.get(&eid)
//         .map(|s| s.clone())
//         .unwrap_or(eid);
//
//     // Senior Tip: если счетчик больше 1, пользователю полезно это видеть
//     let count_suffix = if count > 1 { format!(" (x{})", count) } else { "".to_string() };
//
//     items.push(HeaderItem {
//         icon: "🔔".into(),
//         label: "Последнее".into(),
//         value: format!("{}: {}{}", name, state, count_suffix),
//         last_update: last_update_time,
//     });
// }
//
// // --- 2. Персональные закрепленные сенсоры ---
// if let Some(session) = self.sessions.get(&user_id) {
//     for eid in &session.header_entities {
//         let name = self.name_aliases.get(eid)
//             .map(|s| s.clone())
//             .unwrap_or_else(|| eid.clone());
//
//         // if let Some(state_lock) = self.global_states.get(eid) {
//         //     let snapshot = state_lock.read();
//         //     items.push(HeaderItem {
//         //         icon: "📍".into(),
//         //         label: name,
//         //         value: snapshot.current_state.clone(),
//         //     });
//         // }
//     }
// }

// items
// }
// }

#[cfg(test)]
pub async fn update_user_state_with_mode(
    config: &Arc<AppConfig>,
    user_id: u64,
    msg_id: i32,
    context: &str,
    ui_message_mode: crate::models::UiMessageMode,
) {
    let Ok(Some(generation)) = db::user::admission_generation(user_id, &config.db).await else {
        return;
    };
    if !record_user_activity_for_admission(config, user_id, &generation)
        .await
        .unwrap_or(false)
    {
        return;
    }
    update_user_state_for_admission(
        config,
        user_id,
        msg_id,
        context,
        ui_message_mode,
        &generation,
    )
    .await;
}

/// Record an accepted Telegram update independently of UI delivery/persistence.
#[cfg(test)]
pub async fn record_user_activity_for_admission(
    config: &Arc<AppConfig>,
    user_id: u64,
    generation: &str,
) -> anyhow::Result<bool> {
    let _lifecycle = config.admission_lifecycle.lock().await;
    record_user_activity_locked(config, user_id, generation).await
}

/// The caller holds admission_lifecycle while validating the previous session.
pub(crate) async fn record_user_activity_locked(
    config: &AppConfig,
    user_id: u64,
    generation: &str,
) -> anyhow::Result<bool> {
    let now = Utc::now();
    if !db::record_user_activity(user_id, generation, now, &config.db).await? {
        return Ok(false);
    }
    if let Some(mut session) = config.sessions.get_mut(&user_id) {
        session.last_seen_at = now;
    }
    Ok(true)
}

pub async fn update_user_state_for_admission(
    config: &Arc<AppConfig>,
    user_id: u64,
    msg_id: i32,
    context: &str,
    ui_message_mode: crate::models::UiMessageMode,
    generation: &str,
) -> bool {
    let _lifecycle = config.admission_lifecycle.lock().await;
    let now = Utc::now();
    if !db::user::admission_is_current(user_id, generation, &config.db)
        .await
        .unwrap_or(false)
    {
        return false;
    }
    // A redraw can occur after a restart without an in-memory session. Restore
    // the persisted user activity, rather than creating a new inactivity lease.
    let last_seen_at = match db::user_activity_at(user_id, generation, &config.db).await {
        Ok(Some(at)) => at,
        Ok(None) => match config
            .sessions
            .get(&user_id)
            .map(|session| session.last_seen_at)
        {
            Some(at) => at,
            // A background result must not recreate a session removed by TTL
            // cleanup. Only authentication can establish new user activity.
            None => return false,
        },
        Err(error) => {
            log::warn!("Session activity lookup failed: {}", error);
            return false;
        }
    };
    let previous_persisted_at = config
        .sessions
        .get(&user_id)
        .and_then(|session| session.last_persisted_at);
    let should_persist = config.sessions.get(&user_id).is_none_or(|session| {
        session.last_menu_id != msg_id
            || session.current_context != context
            || session.ui_message_mode != ui_message_mode
            || session
                .last_persisted_at
                .is_none_or(|saved| now.signed_duration_since(saved).num_seconds() >= 300)
    });
    if should_persist {
        match db::save_user_session(
            user_id,
            msg_id,
            context,
            ui_message_mode,
            last_seen_at,
            generation,
            &config.db,
        )
        .await
        {
            Ok(db::user::SessionSave::Saved) => {}
            Ok(db::user::SessionSave::Revoked) => {
                log::info!(
                    "operation=session_save owner={} stage=commit result=revoked",
                    user_id
                );
                return false;
            }
            Err(error) => {
                log::warn!("Session persistence failed: {}", error);
                return false;
            }
        }
    }
    let previous = config.sessions.remove(&user_id).map(|(_, session)| session);
    config.sessions.insert(
        user_id,
        UserSession {
            last_menu_id: msg_id,
            current_context: context.to_owned(),
            ui_message_mode,
            header_entities: previous
                .as_ref()
                .map(|s| s.header_entities.clone())
                .unwrap_or_default(),
            recording_rule_wizard: previous.and_then(|s| s.recording_rule_wizard),
            last_ui_refresh_at: Some(now),
            ui_refresh_blocked_until: None,
            last_seen_at,
            last_persisted_at: if should_persist {
                Some(now)
            } else {
                previous_persisted_at
            },
        },
    );
    true
}
pub(crate) mod readonly;
