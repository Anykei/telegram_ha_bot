use log::{error, info, warn};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use teloxide::prelude::ChatId;
use teloxide::types::MessageId;
use teloxide::Bot;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{interval, sleep, Duration, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::bot::handlers::{refresh_queued_view, RefreshDisposition};
use crate::bot::router::{AdminPayload, ControlPayload, Payload};
use crate::bot::utils::md;
use crate::db;
use crate::ha::NotifyEvent;
use crate::models::{AppConfig, NotificationData, NotificationScope, UserSession};

const UI_REFRESH_CAPACITY: usize = 256;
const UI_REFRESH_WORKERS: usize = 4;

struct RefreshQueueFull;

struct RefreshTarget {
    message_id: MessageId,
    context: String,
    generation: String,
    timing: RefreshTiming,
    telegram_ready_at: Option<DateTime<Utc>>,
}

impl RefreshTarget {
    fn ready_at(&self) -> Option<DateTime<Utc>> {
        let event_ready_at = match self.timing {
            RefreshTiming::HaEventAt(at) => Some(at),
            _ => None,
        };
        event_ready_at.max(self.telegram_ready_at)
    }

    fn same_view(&self, other: &Self) -> bool {
        self.message_id == other.message_id
            && self.context == other.context
            && self.generation == other.generation
    }
}

#[derive(Clone, Copy)]
enum RefreshTiming {
    Immediate,
    HaEvent,
    HaEventAt(DateTime<Utc>),
}

impl RefreshTiming {
    fn coalesce(self, previous: Self) -> Self {
        match (self, previous) {
            (Self::Immediate, _) | (_, Self::Immediate) => Self::Immediate,
            (Self::HaEvent, timing) | (timing, Self::HaEvent) => timing,
            (Self::HaEventAt(next), Self::HaEventAt(previous)) => {
                Self::HaEventAt(next.min(previous))
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct LatestRefreshes {
    pending: Mutex<BTreeMap<u64, RefreshTarget>>,
    ready: tokio::sync::Notify,
    closed: AtomicBool,
}

impl LatestRefreshes {
    fn insert(&self, user_id: u64, mut target: RefreshTarget) -> bool {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.closed.load(Ordering::Acquire)
            || (pending.len() >= UI_REFRESH_CAPACITY && !pending.contains_key(&user_id))
        {
            return false;
        }
        if let Some(previous) = pending
            .get(&user_id)
            .filter(|previous| target.same_view(previous))
        {
            // Let both changes share the earliest attempt already waiting for this view.
            // Every attempt must still respect Telegram's rate limit.
            target.timing = target.timing.coalesce(previous.timing);
            target.telegram_ready_at = target.telegram_ready_at.max(previous.telegram_ready_at);
        }
        pending.insert(user_id, target);
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        // Serialize closure with inserts: a producer that has passed an earlier
        // check cannot add work after the consumer has finished draining.
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.closed.store(true, Ordering::Release);
        let now = Utc::now();
        pending.retain(|_, target| {
            if target.ready_at().is_some_and(|at| at > now) {
                return false;
            }
            target.timing = RefreshTiming::Immediate;
            target.telegram_ready_at = None;
            true
        });
        self.ready.notify_one();
    }

    fn defer(&self, user_id: u64, target: RefreshTarget) -> Result<(), RefreshQueueFull> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A producer can publish a newer anchor while this refresh is running.
        if self.closed.load(Ordering::Acquire) || pending.contains_key(&user_id) {
            return Ok(());
        }
        if pending.len() >= UI_REFRESH_CAPACITY {
            return Err(RefreshQueueFull);
        }
        pending.insert(user_id, target);
        self.ready.notify_one();
        Ok(())
    }

    pub(crate) fn notify_view_update_finished(&self) {
        self.ready.notify_one();
    }

    fn take(&self, can_run: impl Fn(u64) -> bool) -> Option<(u64, RefreshTarget)> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Utc::now();
        let user_id = pending
            .iter()
            .find(|(user_id, target)| {
                can_run(**user_id) && target.ready_at().is_none_or(|at| at <= now)
            })
            .map(|(&user_id, _)| user_id)?;
        pending.remove_entry(&user_id)
    }

    fn next_deadline(&self, can_run: impl Fn(u64) -> bool) -> Option<DateTime<Utc>> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending
            .iter()
            .filter(|(user_id, _)| can_run(**user_id))
            .filter_map(|(_, target)| target.ready_at())
            .min()
    }

    fn len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// Heartbeat and HA events share the same bounded, coalescing delivery queue.
/// Snapshot session and admission together, without holding the lifecycle lock
/// during rendering, Telegram calls, or a rate-limit wait.
pub(crate) async fn enqueue_current_refresh(
    config: &AppConfig,
    user_id: u64,
) -> anyhow::Result<bool> {
    enqueue_refresh(
        config,
        user_id,
        &config.notification_delivery.refreshes,
        None,
        RefreshTiming::Immediate,
    )
    .await
}

pub(crate) async fn enqueue_view_refresh(
    config: &AppConfig,
    user_id: u64,
    message_id: MessageId,
    context: &str,
) -> anyhow::Result<bool> {
    enqueue_refresh(
        config,
        user_id,
        &config.notification_delivery.refreshes,
        Some((message_id, context)),
        RefreshTiming::Immediate,
    )
    .await
}

async fn enqueue_refresh(
    config: &AppConfig,
    user_id: u64,
    refreshes: &LatestRefreshes,
    expected: Option<(MessageId, &str)>,
    timing: RefreshTiming,
) -> anyhow::Result<bool> {
    if refreshes.closed.load(Ordering::Acquire) {
        return Ok(false);
    }
    let accepted = {
        let _lifecycle = config.admission_lifecycle.lock().await;
        let Some(generation) = db::admission_generation(user_id, &config.db).await? else {
            return Ok(false);
        };
        let now = Utc::now();
        let Some(target) = config.sessions.get(&user_id).and_then(|session| {
            if session.last_menu_id <= 0
                || expected.is_some_and(|(message_id, context)| {
                    session.last_menu_id != message_id.0 || session.current_context != context
                })
            {
                return None;
            }
            Some(RefreshTarget {
                message_id: MessageId(session.last_menu_id),
                context: session.current_context.clone(),
                generation,
                timing: match timing {
                    RefreshTiming::HaEvent => event_ready_at(
                        session.last_ui_refresh_at,
                        now,
                        config.event_refresh_min_interval_s,
                    )
                    .map_or(timing, RefreshTiming::HaEventAt),
                    _ => timing,
                },
                telegram_ready_at: session.ui_refresh_blocked_until.filter(|at| *at > now),
            })
        }) else {
            return Ok(false);
        };
        refreshes.insert(user_id, target)
    };
    let mut status = config.runtime_status.write().await;
    status.ui_refresh_queued = refreshes.len();
    if !accepted && !refreshes.closed.load(Ordering::Acquire) {
        status.ui_refresh_overflow += 1;
        warn!(
            "operation=ui_refresh owner={} stage=enqueue result=overflow",
            user_id
        );
    }
    Ok(accepted)
}

pub fn spawn_notification_processor(
    rx: mpsc::Receiver<NotifyEvent>,
    bot: Bot,
    config: Arc<AppConfig>,
    cancel_token: CancellationToken,
) -> JoinHandle<()> {
    info!("Core: Notification processor started");

    tokio::spawn(async move {
        let refreshes = &config.notification_delivery.refreshes;
        let heartbeat_cancel = cancel_token.child_token();
        tokio::join!(
            async {
                process_inputs(rx, &config, refreshes, cancel_token).await;
                heartbeat_cancel.cancel();
            },
            process_refreshes(bot, &config),
            refresh_heartbeat(&config, &heartbeat_cancel),
        );
    })
}

async fn refresh_heartbeat(config: &AppConfig, cancel: &CancellationToken) {
    let mut ticks = interval(Duration::from_secs(
        config.background_maintenance_interval_s,
    ));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = ticks.tick() => {}
        }
        let users = config
            .sessions
            .iter()
            .map(|entry| *entry.key())
            .collect::<Vec<_>>();
        for user_id in users {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = enqueue_current_refresh(config, user_id) => {
                    if let Err(error) = result {
                        log::debug!("Heartbeat: cannot enqueue refresh for {}: {}", user_id, error);
                    }
                }
            }
        }
    }
}

async fn process_inputs(
    mut rx: mpsc::Receiver<NotifyEvent>,
    config: &Arc<AppConfig>,
    refreshes: &LatestRefreshes,
    cancel_token: CancellationToken,
) {
    let mut draining = false;
    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled(), if !draining => {
                rx.close();
                refreshes.close();
                draining = true;
                info!("operation=ha_event stage=shutdown queued={}", rx.len());
            }
            event = rx.recv() => {
                match event {
                    Some(event) => {
                        config.runtime_status.write().await.ha_events_queued = rx.len();
                        if let Err(e) = process_and_dispatch(config.clone(), event, refreshes).await {
                            error!("operation=ha_event stage=optional_delivery result=failed reason={}", e);
                        }
                    }
                    None => break,
                }
            }
        }
    }
    refreshes.close();
}

async fn process_refreshes(bot: Bot, config: &Arc<AppConfig>) {
    let refreshes = &config.notification_delivery.refreshes;
    let mut jobs = JoinSet::new();
    let mut active = HashMap::new();
    loop {
        while jobs.len() < UI_REFRESH_WORKERS {
            let Some((user_id, mut target)) =
                refreshes.take(|user_id| can_start_refresh(config, refreshes, &active, user_id))
            else {
                break;
            };
            let bot = bot.clone();
            let config = config.clone();
            let job = jobs.spawn(async move {
                let admission = db::user::Admission {
                    user_id,
                    generation: target.generation.clone(),
                };
                db::user::with_admission(admission, async move {
                    // Pending work cannot restore a screen superseded by navigation.
                    if !db::admission_is_current(user_id, &target.generation, &config.db)
                            .await
                            .unwrap_or(false)
                    {
                        return;
                    }
                    let Some(last_refresh) = config.sessions.get(&user_id).and_then(|s| {
                        (s.last_menu_id == target.message_id.0 && s.current_context == target.context)
                            .then_some(s.last_ui_refresh_at)
                    }) else {
                        return;
                    };
                    let new_event_deadline = match target.timing {
                        RefreshTiming::HaEvent | RefreshTiming::HaEventAt(_) => event_ready_at(
                            last_refresh,
                            Utc::now(),
                            config.event_refresh_min_interval_s,
                        ),
                        _ => None,
                    };
                    let result = if let Some(at) = new_event_deadline {
                        // A preceding render may begin after this event was queued.
                        target.timing = RefreshTiming::HaEventAt(at);
                        Ok(RefreshDisposition::Deferred)
                    } else {
                        refresh_queued_view(
                            &bot,
                            &config,
                            user_id,
                            ChatId(user_id as i64),
                            target.message_id,
                            &target.context,
                        ).await
                    };
                    match result {
                        Ok(RefreshDisposition::Complete) => {}
                        Ok(RefreshDisposition::Deferred) => {
                            let Some(blocked_until) = config.sessions.get(&user_id).and_then(|s| {
                                (s.last_menu_id == target.message_id.0
                                    && s.current_context == target.context)
                                    .then_some(s.ui_refresh_blocked_until)
                            }) else {
                                return;
                            };
                            target.telegram_ready_at = target.telegram_ready_at.max(blocked_until);
                            if config.notification_delivery.refreshes.defer(user_id, target).is_err() {
                                config.runtime_status.write().await.ui_refresh_overflow += 1;
                                warn!("operation=ui_refresh owner={user_id} stage=defer result=overflow");
                            }
                        }
                        Err(error) => warn!("operation=ui_refresh owner={user_id} result=failed reason={error}"),
                    }
                })
                .await;
            });
            active.insert(job.id(), user_id);
        }
        config.runtime_status.write().await.ui_refresh_queued = refreshes.len();
        if refreshes.closed.load(Ordering::Acquire) && refreshes.len() == 0 && jobs.is_empty() {
            break;
        }
        let deadline = if jobs.len() < UI_REFRESH_WORKERS {
            refreshes
                .next_deadline(|user_id| can_start_refresh(config, refreshes, &active, user_id))
        } else {
            None
        };
        tokio::select! {
            _ = refreshes.ready.notified() => {},
            _ = async {
                if let Some(deadline) = deadline {
                    sleep((deadline - Utc::now()).to_std().unwrap_or_default()).await;
                }
            }, if deadline.is_some() => {},
            Some(result) = jobs.join_next_with_id(), if !jobs.is_empty() => {
                match result {
                    Ok((task, ())) => { active.remove(&task); }
                    Err(error) => {
                        active.remove(&error.id());
                        warn!("operation=ui_refresh result=failed reason={error}");
                    }
                }
            }
        }
    }
}

fn can_start_refresh(
    config: &AppConfig,
    refreshes: &LatestRefreshes,
    active: &HashMap<tokio::task::Id, u64>,
    user_id: u64,
) -> bool {
    !active.values().any(|running| *running == user_id)
        && (refreshes.closed.load(Ordering::Acquire) || !config.view_updates.contains_key(&user_id))
}

async fn process_and_dispatch(
    config: Arc<AppConfig>,
    event: NotifyEvent,
    refreshes: &LatestRefreshes,
) -> anyhow::Result<()> {
    if event.new_state == event.old_state {
        return Ok(());
    }
    log::debug!("Core: New state change {}", event.entity_id);

    if let Err(error) =
        crate::core::camera_recording_matcher::process_event(config.clone(), &event).await
    {
        config.runtime_status.write().await.ha_rule_failures += 1;
        error!(
            "operation=ha_event stage=recording_rules result=failed reason={}",
            error
        );
    }
    config.runtime_status.write().await.ha_events_processed += 1;

    if let Err(error) = db::device_event_log::EventLogger::record_event(
        &event.entity_id,
        &event.new_state,
        event.received_at,
        &config.db,
    )
    .await
    {
        warn!(
            "operation=ha_event stage=event_log result=failed reason={}",
            error
        );
    }

    let room_id_opt = db::devices::get_room_id_by_entity(&event.entity_id, &config.db).await?;

    let recipients = db::subscriptions::get_subscribers(&event.entity_id, &config.db).await?;

    let recipients_set: std::collections::HashSet<u64> =
        recipients.iter().map(|&id| id as u64).collect();

    let mut refresh_targets = Vec::new();

    for entry in config.sessions.iter() {
        let user_id = *entry.key();
        let session = entry.value();

        let is_watching = room_id_opt.is_some_and(|rid| is_user_watching_room(session, rid));

        let is_subscriber = recipients_set.contains(&user_id);

        if (is_watching || is_subscriber) && is_live_refresh_allowed(session) {
            refresh_targets.push((
                user_id,
                MessageId(session.last_menu_id),
                session.current_context.clone(),
            ));
        }
    }

    for (user_id, message_id, context) in refresh_targets {
        if let Err(error) = enqueue_refresh(
            &config,
            user_id,
            refreshes,
            Some((message_id, &context)),
            RefreshTiming::HaEvent,
        )
        .await
        {
            warn!(
                "operation=ui_refresh owner={user_id} stage=enqueue result=failed reason={error}"
            );
        }
    }

    // let recipients = db::subscriptions::get_subscribers(&config.db, &event.entity_id).await?;
    if !recipients.is_empty() {
        use crate::core::presentation::StateFormatter;

        let room_prefix = if let Some(rid) = room_id_opt {
            if let Ok(Some(room)) = db::rooms::get_room_by_id(rid, &config.db).await {
                format!(
                    "{} • ",
                    md::bold(room.alias.as_deref().unwrap_or(&room.area))
                )
            } else {
                "".to_string()
            }
        } else {
            "".to_string()
        };

        // Определяем домен и класс для форматирования
        let domain = event.entity_id.split('.').next().unwrap_or("");
        let class = event.device_class.as_deref().unwrap_or("");

        // Используем наше ядро для красоты
        let inverted = db::devices::is_state_inverted(&event.entity_id, &config.db)
            .await
            .unwrap_or(false);
        let logical_state = StateFormatter::logical_state(&event.new_state, inverted);
        let state_alias =
            config.state_alias_for_display(&event.entity_id, &event.new_state, inverted);
        let icon = StateFormatter::get_icon(domain, class, &logical_state);
        let human_state = StateFormatter::format_state_value_with_alias(
            domain,
            class,
            &event.new_state,
            inverted,
            state_alias.as_deref(),
        );

        let display_name = config
            .name_aliases
            .get(&event.entity_id)
            .map(|r| r.value().clone())
            .unwrap_or_else(|| event.friendly_name.clone());

        let message_text = format!(
            "{}{} {}: {}",
            icon,
            room_prefix,
            md::plain(&display_name),
            md::bold(&human_state)
        );
        let critical = db::devices::is_device_critical(&event.entity_id, &config.db)
            .await
            .unwrap_or(false);

        let data = NotificationData {
            human_state: message_text,
            recipients,
            critical,
            scope: NotificationScope::Device(event.entity_id.clone()),
        };
        crate::core::notification_delivery::enqueue(&config, data).await?;
    }
    Ok(())
}

fn is_user_watching_room(session: &UserSession, room_id: i64) -> bool {
    if let Ok(payload) = Payload::from_string(&session.current_context) {
        match payload {
            Payload::Control(ControlPayload::RoomDetail { room }) => room == room_id,
            Payload::Control(ControlPayload::DeviceControl { room, .. }) => room == room_id,
            Payload::Control(ControlPayload::QuickAction { room, .. }) => room == room_id,
            _ => false,
        }
    } else {
        false
    }
}

fn is_live_refresh_allowed(session: &UserSession) -> bool {
    !matches!(
        Payload::from_string(&session.current_context),
        Ok(Payload::Admin(AdminPayload::ActivityLog { .. }))
    )
}

fn event_ready_at(
    last_refresh: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    min_interval_s: u64,
) -> Option<DateTime<Utc>> {
    let last_refresh = last_refresh?;
    let interval = i64::try_from(min_interval_s)
        .ok()
        .and_then(chrono::TimeDelta::try_seconds)
        .unwrap_or(chrono::TimeDelta::MAX);
    let at = last_refresh
        .checked_add_signed(interval)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    (at > now).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[tokio::test]
    async fn one_unreadable_admission_leaves_other_refreshes_and_notices_queued(
    ) -> anyhow::Result<()> {
        let config = crate::test_support::config().await;
        db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
        let entity = "light.hall";
        db::devices::sync_device(entity, "hall", "Light", "light", &config.db).await?;
        for user in [41, 42, 43] {
            db::add_user(user, &config.db).await?;
            db::subscriptions::toggle_subscription(user as i64, entity, &config.db).await?;
            config.sessions.insert(user, session_for(Payload::Home));
        }
        sqlx::query("UPDATE users SET admission_generation=x'80' WHERE id=42")
            .execute(&config.db)
            .await?;
        assert!(db::admission_generation(42, &config.db).await.is_err());

        let _held = super::super::notification_delivery::hold_delivery(&config, 4);
        let refreshes = LatestRefreshes::default();
        process_and_dispatch(
            config.clone(),
            NotifyEvent {
                received_at: Utc::now(),
                entity_id: entity.into(),
                old_state: "off".into(),
                new_state: "on".into(),
                friendly_name: "Light".into(),
                device_class: None,
            },
            &refreshes,
        )
        .await?;
        let recipients: HashSet<_> =
            std::iter::from_fn(|| refreshes.take(|_| true).map(|(user, _)| user)).collect();
        assert_eq!(recipients, HashSet::from([41, 43]));
        let status = config.runtime_status.read().await;
        assert_eq!(status.notifications_queued, 2);
        assert_eq!(status.notifications_failed, 1);
        Ok(())
    }

    #[tokio::test]
    async fn html_state_events_keep_home_status_and_refresh_without_chat_messages(
    ) -> anyhow::Result<()> {
        let mut config = crate::test_support::config().await;
        Arc::get_mut(&mut config).unwrap().html_ui.enabled = true;
        db::add_user(42, &config.db).await?;
        db::interface::set(42, db::interface::InterfaceMode::Html, &config.db).await?;
        db::rooms::sync_rooms_from_ha("hall", "Коридор", &config.db).await?;
        db::devices::sync_device("light.hall", "hall", "Свет", "light", &config.db).await?;
        db::subscriptions::toggle_hidden("light.hall", &config.db).await?;
        db::subscriptions::toggle_subscription(42, "light.hall", &config.db).await?;
        let mut session = session_for(Payload::Home);
        session.ui_message_mode = crate::models::UiMessageMode::Html;
        config.sessions.insert(42, session);
        let _held = super::super::notification_delivery::hold_delivery(&config, 4);
        let refreshes = LatestRefreshes::default();
        process_and_dispatch(
            config.clone(),
            NotifyEvent {
                received_at: Utc::now(),
                entity_id: "light.hall".into(),
                old_state: "off".into(),
                new_state: "on".into(),
                friendly_name: "Свет".into(),
                device_class: None,
            },
            &refreshes,
        )
        .await?;
        let alerts =
            db::device_event_log::EventLogger::fetch_active_alerts(42, 5, &config.db).await?;
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].last_state, "on");
        assert_eq!(refreshes.len(), 1);
        assert_eq!(config.runtime_status.read().await.notifications_queued, 0);
        assert_eq!(config.runtime_status.read().await.notification_overflow, 0);
        Ok(())
    }

    #[tokio::test]
    async fn home_refresh_keeps_the_last_event_in_its_cooldown() -> anyhow::Result<()> {
        use crate::bot::router::control_tests::mock_telegram_edits;
        use serde_json::json;

        let mut config = crate::test_support::config().await;
        Arc::get_mut(&mut config)
            .unwrap()
            .event_refresh_min_interval_s = 2;
        db::add_user(42, &config.db).await?;
        let entity = "sensor.hall";
        db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
        db::devices::sync_device(entity, "hall", "Hall temperature", "sensor", &config.db).await?;
        db::subscriptions::toggle_hidden(entity, &config.db).await?;
        db::subscriptions::toggle_subscription(42, entity, &config.db).await?;
        let _held = super::super::notification_delivery::hold_delivery(&config, 4);

        let (bot, mut server) = mock_telegram_edits(vec![(
            200,
            json!({"ok":true,"result":{"message_id":1,"date":1,"chat":{"id":42,"type":"private"}}}),
        )])
        .await?;
        let mut session = session_for(Payload::Home);
        let last_attempt = Utc::now();
        let deadline = last_attempt + chrono::Duration::seconds(2);
        session.last_ui_refresh_at = Some(last_attempt);
        config.sessions.insert(42, session);
        let refreshes = &config.notification_delivery.refreshes;
        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        for (old_state, new_state) in [
            ("BEFORE", "INTERMEDIATEA"),
            ("INTERMEDIATEA", "INTERMEDIATEB"),
            ("INTERMEDIATEB", "LATESTSENSORVALUE"),
        ] {
            process_and_dispatch(
                config.clone(),
                NotifyEvent {
                    received_at: Utc::now(),
                    entity_id: entity.into(),
                    old_state: old_state.into(),
                    new_state: new_state.into(),
                    friendly_name: "Hall temperature".into(),
                    device_class: None,
                },
                refreshes,
            )
            .await?;
            assert_eq!(refreshes.len(), 1);
            assert_eq!(refreshes.next_deadline(|_| true), Some(deadline));
        }
        let early_window = (deadline - Utc::now())
            .to_std()
            .unwrap_or_default()
            .saturating_sub(Duration::from_millis(100));
        assert!(
            tokio::time::timeout(early_window, &mut server)
                .await
                .is_err(),
            "The bot must honor the cooldown"
        );

        let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
        assert!(Utc::now() >= deadline);
        let body = requests[0]["multipart"].as_str().unwrap();
        assert!(body.contains("LATESTSENSORVALUE"));
        assert!(!body.contains("INTERMEDIATE"));
        refreshes.close();
        tokio::time::timeout(Duration::from_secs(3), worker).await??;
        assert_eq!(refreshes.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn home_event_rechecks_a_refresh_that_started_after_enqueue() -> anyhow::Result<()> {
        assert_event_rechecks_later_refresh(RefreshTiming::HaEvent).await?;
        let elapsed_deadline = Utc::now() - chrono::Duration::seconds(1);
        assert_event_rechecks_later_refresh(RefreshTiming::HaEventAt(elapsed_deadline)).await
    }

    async fn assert_event_rechecks_later_refresh(timing: RefreshTiming) -> anyhow::Result<()> {
        use crate::bot::router::control_tests::mock_telegram_edits;

        let mut config = crate::test_support::config().await;
        Arc::get_mut(&mut config)
            .unwrap()
            .event_refresh_min_interval_s = 3600;
        db::add_user(42, &config.db).await?;
        config.sessions.insert(42, session_for(Payload::Home));
        let refreshes = &config.notification_delivery.refreshes;
        let context = Payload::Home.to_string();
        let original_deadline = match timing {
            RefreshTiming::HaEventAt(at) => Some(at),
            _ => None,
        };
        assert!(
            enqueue_refresh(
                &config,
                42,
                refreshes,
                Some((MessageId(1), &context)),
                timing,
            )
            .await?
        );
        assert_eq!(refreshes.len(), 1);
        assert_eq!(refreshes.next_deadline(|_| true), original_deadline);

        // The preceding render reaches its attempt marker after this event queued.
        let attempted_at = Utc::now();
        config.sessions.get_mut(&42).unwrap().last_ui_refresh_at = Some(attempted_at);
        let deadline = attempted_at + chrono::Duration::hours(1);
        let (bot, server) = mock_telegram_edits(vec![]).await?;
        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while refreshes.next_deadline(|_| true) != Some(deadline) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(refreshes.take(|_| true).is_none());
        refreshes.close();
        tokio::time::timeout(Duration::from_secs(3), worker).await??;
        assert!(server.await??.is_empty());
        assert_eq!(refreshes.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn queued_ha_refresh_waits_for_slash_start_and_discards_the_deleted_anchor(
    ) -> anyhow::Result<()> {
        use serde_json::json;

        check_slash_start_retirement(json!({"ok":true,"result":true})).await?;
        // Simulate an ambiguous response after Telegram accepted the request.
        check_slash_start_retirement(json!({"ok":true,"result":{"unexpected":true}})).await
    }

    async fn check_slash_start_retirement(
        delete_response: serde_json::Value,
    ) -> anyhow::Result<()> {
        use crate::bot::handlers::{handle_command, Command, MyDialogue};
        use crate::bot::router::control_tests::mock_telegram_responses;
        use crate::bot::State;
        use crate::models::UiMessageMode;
        use serde_json::json;
        use teloxide::dispatching::dialogue::InMemStorage;
        use tokio::sync::Notify;

        let config = crate::test_support::config().await;
        let last_seen = Utc::now();
        for (user, mode) in [(42, UiMessageMode::Unknown), (43, UiMessageMode::Photo)] {
            db::add_user(user, &config.db).await?;
            let generation = db::admission_generation(user, &config.db).await?.unwrap();
            let mut session = session_for(Payload::Home);
            session.last_menu_id = user as i32;
            session.ui_message_mode = mode;
            session.last_seen_at = last_seen;
            db::save_user_session(
                user,
                session.last_menu_id,
                &session.current_context,
                mode,
                last_seen,
                &generation,
                &config.db,
            )
            .await?;
            config.sessions.insert(user, session);
        }
        let generation = db::admission_generation(42, &config.db).await?.unwrap();
        let delete_started = Arc::new(Notify::new());
        let delete_release = Arc::new(Notify::new());
        let (bot, start_requests) = mock_telegram_responses(
            vec![
                (200, delete_response),
                (
                    400,
                    json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
                ),
            ],
            Some((delete_started.clone(), delete_release.clone())),
        )
        .await?;
        let msg = serde_json::from_value(json!({"message_id":44,"date":1,
            "from":{"id":42,"is_bot":false,"first_name":"Owner"},
            "chat":{"id":42,"type":"private"},"text":"/start"}))?;
        let dialogue = MyDialogue::new(InMemStorage::<State>::new(), ChatId(42));
        let start = tokio::spawn(handle_command(
            bot,
            msg,
            Command::Start,
            config.clone(),
            dialogue,
        ));
        tokio::time::timeout(Duration::from_secs(3), delete_started.notified()).await?;
        let refreshes = &config.notification_delivery.refreshes;
        assert!(enqueue_current_refresh(&config, 42).await?);
        assert!(enqueue_current_refresh(&config, 43).await?);

        let other_started = Arc::new(Notify::new());
        let other_release = Arc::new(Notify::new());
        let (bot, refresh_requests) = mock_telegram_responses(
            vec![(
                200,
                json!({"ok":true,"result":{"message_id":43,"date":1,
                "chat":{"id":43,"type":"private"},"photo":[{"file_id":"image",
                    "file_unique_id":"image","width":1,"height":1}]}}),
            )],
            Some((other_started.clone(), other_release.clone())),
        )
        .await?;
        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        tokio::time::timeout(Duration::from_secs(3), other_started.notified()).await?;
        let deferred_during_delete = refreshes.len();
        other_release.notify_one();
        delete_release.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(3), start)
            .await??
            .is_err());
        let nav_calls = tokio::time::timeout(Duration::from_secs(3), start_requests).await???;
        assert!(nav_calls[0]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("deletemessage"));
        assert_eq!(nav_calls[0]["message_id"], 42);
        assert!(nav_calls[1]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("sendphoto"));
        let refresh_calls =
            tokio::time::timeout(Duration::from_secs(3), refresh_requests).await???;
        assert!(refresh_calls[0]["multipart"]
            .as_str()
            .unwrap()
            .contains("\r\n\r\n43\r\n"));

        assert_eq!(
            deferred_during_delete, 1,
            "old Home refresh must wait for /start"
        );
        assert!(!enqueue_current_refresh(&config, 42).await?);
        assert!(!db::get_all_active_sessions(&config.db)
            .await?
            .iter()
            .any(|session| session.user_id == 42));
        assert_eq!(
            db::user_activity_at(42, &generation, &config.db).await?,
            Some(last_seen)
        );
        refreshes.close();
        tokio::time::timeout(Duration::from_secs(3), worker).await??;

        // Navigation can select an anchor before its UI-lock wait and then
        // encounter the retired menu. Its first request must create a new card.
        let (bot, recovery) = mock_telegram_responses(
            vec![(
                200,
                json!({"ok":true,"result":{"message_id":51,"date":1,
                "chat":{"id":42,"type":"private"},"photo":[{"file_id":"image",
                    "file_unique_id":"image","width":1,"height":1}]}}),
            )],
            None,
        )
        .await?;
        let help = crate::bot::router::router(Payload::Help, 42, config.clone()).await?;
        crate::bot::handlers::update_view_cancellable(
            &bot,
            ChatId(42),
            MessageId(42),
            42,
            help,
            config.clone(),
            None,
        )
        .await?;
        let calls = tokio::time::timeout(Duration::from_secs(3), recovery).await???;
        assert!(calls[0]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("sendphoto"));
        assert_eq!(config.sessions.get(&42).unwrap().last_menu_id, 51);
        Ok(())
    }

    #[tokio::test]
    async fn queued_ha_refresh_waits_for_navigation_ack_and_failed_replacement(
    ) -> anyhow::Result<()> {
        use crate::bot::handlers::{handle_callback, MyDialogue};
        use crate::bot::router::control_tests::mock_telegram_responses;
        use crate::bot::State;
        use serde_json::json;
        use teloxide::dispatching::dialogue::InMemStorage;
        use tokio::sync::Notify;

        let config = crate::test_support::config().await;
        for user in [42, 43] {
            db::add_user(user, &config.db).await?;
            let mut session = session_for(Payload::Home);
            session.last_menu_id = user as i32;
            config.sessions.insert(user, session);
        }
        let entity = "sensor.hall";
        db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
        db::devices::sync_device(entity, "hall", "Hall temperature", "sensor", &config.db).await?;
        db::subscriptions::toggle_hidden(entity, &config.db).await?;
        db::subscriptions::toggle_subscription(42, entity, &config.db).await?;
        let nav_started = Arc::new(Notify::new());
        let nav_release = Arc::new(Notify::new());
        let rejected = (
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
        );
        let card = |user| {
            (
                200,
                json!({"ok":true,"result":{"message_id":user,"date":1,
            "chat":{"id":user,"type":"private"},"photo":[{"file_id":"image","file_unique_id":"image","width":1,"height":1}]}}),
            )
        };
        let (bot, navigation_requests) = mock_telegram_responses(
            vec![
                (200, json!({"ok":true,"result":true})),
                rejected.clone(),
                rejected,
                card(42),
            ],
            Some((nav_started.clone(), nav_release.clone())),
        )
        .await?;
        let q = serde_json::from_value(
            json!({"id":"nav-help","from":{"id":42,"is_bot":false,"first_name":"Owner"},
            "chat_instance":"private","data":Payload::Help.to_string(),
            "message":{"message_id":42,"date":1,"chat":{"id":42,"type":"private"},"text":"Home"}}),
        )?;
        let dialogue = MyDialogue::new(InMemStorage::<State>::new(), ChatId(42));
        let nav = tokio::spawn(handle_callback(bot, q, config.clone(), dialogue, None));
        tokio::time::timeout(Duration::from_secs(3), nav_started.notified()).await?;

        let (events, rx) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let inputs = tokio::spawn({
            let config = config.clone();
            let stop = stop.clone();
            async move {
                process_inputs(rx, &config, &config.notification_delivery.refreshes, stop).await;
            }
        });
        events
            .send(NotifyEvent {
                received_at: Utc::now(),
                entity_id: entity.into(),
                old_state: "OLDVALUE".into(),
                new_state: "ACKHELDVALUE".into(),
                friendly_name: "Hall temperature".into(),
                device_class: None,
            })
            .await?;
        let refreshes = &config.notification_delivery.refreshes;
        tokio::time::timeout(Duration::from_secs(3), async {
            while refreshes.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(enqueue_current_refresh(&config, 43).await?);

        let other_started = Arc::new(Notify::new());
        let other_release = Arc::new(Notify::new());
        let (bot, refresh_requests) = mock_telegram_responses(
            vec![card(43), card(42)],
            Some((other_started.clone(), other_release.clone())),
        )
        .await?;
        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        tokio::time::timeout(Duration::from_secs(3), other_started.notified()).await?;
        assert_eq!(
            refreshes.len(),
            1,
            "navigation must retain the Home refresh while ACK is in flight"
        );
        other_release.notify_one();
        nav_release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), nav).await???;
        let nav_calls =
            tokio::time::timeout(Duration::from_secs(3), navigation_requests).await???;
        assert!(nav_calls[0]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("answercallbackquery"));
        let refresh_calls =
            tokio::time::timeout(Duration::from_secs(3), refresh_requests).await???;
        let target = refresh_calls[1]["multipart"].as_str().unwrap();
        assert!(target.contains("name=\"chat_id\"\r\n\r\n42\r\n"));
        assert!(target.contains("name=\"message_id\"\r\n\r\n42\r\n"));
        assert!(target.contains("ACKHELDVALUE"));
        assert_eq!(
            config.sessions.get(&42).unwrap().current_context,
            Payload::Home.to_string()
        );
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(3), inputs).await??;
        tokio::time::timeout(Duration::from_secs(3), worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn home_event_waits_for_navigation_without_blocking_another_user() -> anyhow::Result<()> {
        use crate::bot::router::control_tests::mock_telegram_responses;
        use serde_json::json;

        let config = crate::test_support::config().await;
        for user in [42, 43] {
            db::add_user(user, &config.db).await?;
            let mut session = session_for(Payload::Home);
            session.last_menu_id = user as i32;
            config.sessions.insert(user, session);
        }
        let entity = "sensor.hall";
        db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
        db::devices::sync_device(entity, "hall", "Hall temperature", "sensor", &config.db).await?;
        db::subscriptions::toggle_hidden(entity, &config.db).await?;
        db::subscriptions::toggle_subscription(42, entity, &config.db).await?;
        let navigation = config.begin_view_update(42);
        let (events, rx) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let inputs = tokio::spawn({
            let config = config.clone();
            let stop = stop.clone();
            async move {
                process_inputs(rx, &config, &config.notification_delivery.refreshes, stop).await;
            }
        });
        events
            .send(NotifyEvent {
                received_at: Utc::now(),
                entity_id: entity.into(),
                old_state: "OLDSENSORVALUE".into(),
                new_state: "LATESTSENSORVALUE".into(),
                friendly_name: "Hall temperature".into(),
                device_class: None,
            })
            .await?;
        let refreshes = &config.notification_delivery.refreshes;
        tokio::time::timeout(Duration::from_secs(3), async {
            while refreshes.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(enqueue_current_refresh(&config, 43).await?);

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (bot, server) = mock_telegram_responses(
            [43, 42]
                .map(|user| {
                    (
                        200,
                        json!({"ok":true,"result":{"message_id":user,"date":1,
                    "chat":{"id":user,"type":"private"},
                    "photo":[{"file_id":"image","file_unique_id":"image","width":1,"height":1}]}}),
                    )
                })
                .to_vec(),
            Some((started.clone(), release.clone())),
        )
        .await?;
        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        tokio::time::timeout(Duration::from_secs(3), started.notified()).await?;
        assert_eq!(
            refreshes.len(),
            1,
            "The occupied Home needs one deferred refresh"
        );
        assert!(Arc::ptr_eq(
            &config.view_updates.get(&42).unwrap(),
            &navigation
        ));
        assert!(!navigation.is_cancelled());

        release.notify_one();
        config.finish_view_update(42, &navigation);
        let requests = tokio::time::timeout(Duration::from_secs(3), server).await???;
        for (request, (user, has_event)) in requests.iter().zip([(43, false), (42, true)]) {
            let body = request["multipart"].as_str().unwrap();
            assert!(body.contains(&format!("name=\"chat_id\"\r\n\r\n{user}\r\n")));
            assert!(body.contains(&format!("name=\"message_id\"\r\n\r\n{user}\r\n")));
            assert_eq!(body.contains("LATESTSENSORVALUE"), has_event);
        }
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(3), inputs).await??;
        tokio::time::timeout(Duration::from_secs(3), worker).await??;
        assert_eq!(refreshes.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn blocked_telegram_does_not_delay_thousand_event_transitions() {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await.unwrap();
        db::rooms::sync_rooms_from_ha("kitchen", "Kitchen", &config.db)
            .await
            .unwrap();
        db::devices::sync_device("binary_sensor.door", "kitchen", "Door", "door", &config.db)
            .await
            .unwrap();
        db::subscriptions::toggle_hidden("binary_sensor.door", &config.db)
            .await
            .unwrap();
        db::subscriptions::toggle_subscription(42, "binary_sensor.door", &config.db)
            .await
            .unwrap();
        assert_eq!(
            db::subscriptions::get_subscribers("binary_sensor.door", &config.db)
                .await
                .unwrap(),
            vec![42]
        );
        let telegram_barrier = super::super::notification_delivery::hold_delivery(&config, 8);
        let (tx, rx) = mpsc::channel(100);
        let producer = tokio::spawn(async move {
            for index in 0..1000 {
                tx.send(NotifyEvent {
                    received_at: Utc::now(),
                    entity_id: "binary_sensor.door".into(),
                    old_state: (index % 2).to_string(),
                    new_state: ((index + 1) % 2).to_string(),
                    friendly_name: "Door".into(),
                    device_class: Some("door".into()),
                })
                .await
                .unwrap();
            }
        });
        let refreshes = LatestRefreshes::default();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            process_inputs(rx, &config, &refreshes, CancellationToken::new()),
        )
        .await
        .expect("events must drain while Telegram is still blocked");
        producer.await.unwrap();
        let status = config.runtime_status.read().await;
        assert_eq!(status.ha_events_processed, 1000);
        assert_eq!(status.ha_rule_failures, 0);
        assert_eq!(status.notifications_queued, 8);
        assert_eq!(status.notification_overflow, 992);
        assert_eq!(refreshes.len(), 0);
        drop(telegram_barrier);
    }

    #[test]
    fn refresh_queue_is_bounded_and_keeps_latest_per_user() {
        let refreshes = LatestRefreshes::default();
        for user_id in 0..UI_REFRESH_CAPACITY as u64 {
            assert!(refreshes.insert(
                user_id,
                RefreshTarget {
                    message_id: MessageId(1),
                    context: "old".into(),
                    generation: "test".into(),
                    timing: RefreshTiming::Immediate,
                    telegram_ready_at: None,
                }
            ));
        }
        assert!(!refreshes.insert(
            9999,
            RefreshTarget {
                message_id: MessageId(1),
                context: "overflow".into(),
                generation: "test".into(),
                timing: RefreshTiming::Immediate,
                telegram_ready_at: None,
            }
        ));
        assert!(refreshes.insert(
            0,
            RefreshTarget {
                message_id: MessageId(2),
                context: "latest".into(),
                generation: "test".into(),
                timing: RefreshTiming::Immediate,
                telegram_ready_at: None,
            }
        ));
        assert!(refreshes
            .defer(
                0,
                RefreshTarget {
                    message_id: MessageId(1),
                    context: "interrupted".into(),
                    generation: "superseded".into(),
                    timing: RefreshTiming::Immediate,
                    telegram_ready_at: None,
                },
            )
            .is_ok());
        assert_eq!(refreshes.len(), UI_REFRESH_CAPACITY);
        let (other, _) = refreshes.take(|user_id| user_id != 0).unwrap();
        assert_eq!(other, 1);
        let (user_id, target) = refreshes.take(|_| true).unwrap();
        assert_eq!(user_id, 0);
        assert_eq!(target.message_id, MessageId(2));
        assert_eq!(target.context, "latest");
        assert_eq!(target.generation, "test");
    }

    #[test]
    fn merged_event_and_heartbeat_keep_the_longest_telegram_hold() {
        let refreshes = LatestRefreshes::default();
        let now = Utc::now();
        let early = now + chrono::Duration::seconds(1);
        let later = now + chrono::Duration::seconds(2);
        let telegram = now + chrono::Duration::seconds(10);
        let target = |timing, telegram_ready_at| RefreshTarget {
            message_id: MessageId(1),
            context: "home".into(),
            generation: "current".into(),
            timing,
            telegram_ready_at,
        };
        assert!(refreshes.insert(42, target(RefreshTiming::HaEventAt(early), Some(telegram))));
        assert!(refreshes.insert(42, target(RefreshTiming::HaEventAt(later), None)));
        assert!(refreshes.insert(42, target(RefreshTiming::Immediate, None)));
        let pending = refreshes.pending.lock().unwrap();
        assert!(matches!(pending[&42].timing, RefreshTiming::Immediate));
        assert_eq!(pending[&42].ready_at(), Some(telegram));
    }

    #[tokio::test]
    async fn heartbeat_refresh_shares_capacity_and_shutdown_rejects_late_enqueues() {
        let config = crate::test_support::config().await;
        for user_id in 1..=UI_REFRESH_CAPACITY as u64 + 1 {
            db::add_user(user_id, &config.db).await.unwrap();
            config.sessions.insert(user_id, session_for(Payload::Home));
            assert_eq!(
                enqueue_current_refresh(&config, user_id).await.unwrap(),
                user_id <= UI_REFRESH_CAPACITY as u64
            );
        }
        let refreshes = &config.notification_delivery.refreshes;
        assert_eq!(refreshes.len(), UI_REFRESH_CAPACITY);
        assert_eq!(config.runtime_status.read().await.ui_refresh_overflow, 1);
        // Coalescing updates the same slot even when the queue is full.
        config.sessions.get_mut(&1).unwrap().last_menu_id = 2;
        assert!(enqueue_current_refresh(&config, 1).await.unwrap());
        let (user_id, target) = refreshes.take(|_| true).unwrap();
        assert_eq!(user_id, 1);
        assert_eq!(target.message_id, MessageId(2));
        assert_eq!(
            Some(target.generation),
            db::admission_generation(1, &config.db).await.unwrap()
        );
        // A producer already waiting for the lifecycle mutex cannot insert after close.
        let lifecycle = config.admission_lifecycle.lock().await;
        let late = {
            let config = config.clone();
            tokio::spawn(async move { enqueue_current_refresh(&config, 1).await })
        };
        tokio::task::yield_now().await;
        assert!(!late.is_finished());
        refreshes.close();
        drop(lifecycle);
        assert!(!late.await.unwrap().unwrap());
        assert_eq!(refreshes.len(), UI_REFRESH_CAPACITY - 1);
        assert_eq!(config.runtime_status.read().await.ui_refresh_overflow, 1);
    }

    #[tokio::test]
    async fn heartbeat_snapshot_cannot_mix_old_session_and_new_admission() {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await.unwrap();
        config.sessions.insert(42, session_for(Payload::Home));
        let old_generation = db::admission_generation(42, &config.db)
            .await
            .unwrap()
            .unwrap();
        let lifecycle = config.admission_lifecycle.lock().await;
        let pending = {
            let config = config.clone();
            tokio::spawn(async move { enqueue_current_refresh(&config, 42).await })
        };
        tokio::task::yield_now().await;
        assert!(!pending.is_finished());
        // Same lock order as administrative removal/session initialization.
        db::delete_user(42, &config.db).await.unwrap();
        config.sessions.remove(&42);
        db::add_user(42, &config.db).await.unwrap();
        let mut session = session_for(Payload::Home);
        session.last_menu_id = 2;
        config.sessions.insert(42, session);
        drop(lifecycle);
        assert!(pending.await.unwrap().unwrap());
        let (user_id, target) = config
            .notification_delivery
            .refreshes
            .take(|_| true)
            .unwrap();
        assert_eq!(user_id, 42);
        assert_eq!(target.message_id, MessageId(2));
        assert_ne!(target.generation, old_generation);
        assert!(db::admission_is_current(42, &target.generation, &config.db)
            .await
            .unwrap());
        assert!(!db::admission_is_current(42, &old_generation, &config.db)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn live_refresh_retries_latest_home_state_once_after_flood_wait() -> anyhow::Result<()> {
        use crate::bot::handlers::refresh_current_view;
        use crate::bot::router::control_tests::mock_telegram_edits;
        use serde_json::json;

        let mut config = crate::test_support::config().await;
        Arc::get_mut(&mut config)
            .unwrap()
            .telegram_retry_after_extra_delay_s = 0;
        db::add_user(42, &config.db).await?;
        db::rooms::sync_rooms_from_ha("hall", "Hall", &config.db).await?;
        db::devices::sync_device("sensor.hall", "hall", "Test", "sensor", &config.db).await?;
        db::subscriptions::toggle_hidden("sensor.hall", &config.db).await?;
        db::subscriptions::toggle_subscription(42, "sensor.hall", &config.db).await?;
        db::device_event_log::EventLogger::record_event(
            "sensor.hall",
            "oldvalue",
            Utc::now() - chrono::Duration::seconds(1),
            &config.db,
        )
        .await?;
        config.sessions.insert(42, session_for(Payload::Home));
        let (bot, server) = mock_telegram_edits(vec![
            (
                429,
                json!({"ok":false,"error_code":429,"description":"Too Many Requests",
                    "parameters":{"retry_after":1}}),
            ),
            (
                200,
                json!({"ok":true,"result":{"message_id":1,"date":1,
                    "chat":{"id":42,"type":"private"}}}),
            ),
        ])
        .await?;
        let started = tokio::time::Instant::now();
        let context = Payload::Home.to_string();
        refresh_current_view(&bot, &config, 42, ChatId(42), MessageId(1), &context).await?;
        let refreshes = &config.notification_delivery.refreshes;
        assert_eq!(refreshes.len(), 1);
        assert!(refreshes.take(|_| true).is_none());
        db::device_event_log::EventLogger::record_event(
            "sensor.hall",
            "newvalue",
            Utc::now(),
            &config.db,
        )
        .await?;
        assert!(enqueue_current_refresh(&config, 42).await?);
        assert!(enqueue_current_refresh(&config, 42).await?);
        assert_eq!(refreshes.len(), 1);

        let worker = tokio::spawn({
            let config = config.clone();
            async move { process_refreshes(bot, &config).await }
        });
        let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
        refreshes.close();
        tokio::time::timeout(Duration::from_secs(1), worker).await??;
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(requests[0]["multipart"]
            .as_str()
            .unwrap()
            .contains("oldvalue"));
        let retried = requests[1]["multipart"].as_str().unwrap();
        assert!(retried.contains("newvalue"));
        assert!(!retried.contains("oldvalue"));
        assert_eq!(refreshes.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn closing_refresh_queue_drops_future_retries_but_keeps_ready_work() -> anyhow::Result<()>
    {
        let config = crate::test_support::config().await;
        for user in [42, 43] {
            db::add_user(user, &config.db).await?;
            config.sessions.insert(user, session_for(Payload::Home));
        }
        config
            .sessions
            .get_mut(&42)
            .unwrap()
            .ui_refresh_blocked_until = Some(Utc::now() + chrono::Duration::hours(1));
        assert!(enqueue_current_refresh(&config, 42).await?);
        assert!(enqueue_current_refresh(&config, 43).await?);
        let refreshes = &config.notification_delivery.refreshes;
        refreshes.close();
        assert_eq!(refreshes.take(|_| true).unwrap().0, 43);
        assert!(refreshes.take(|_| true).is_none());
        Ok(())
    }

    fn session_for(payload: Payload) -> UserSession {
        UserSession {
            last_menu_id: 1,
            current_context: payload.to_string(),
            ui_message_mode: crate::models::UiMessageMode::Photo,
            header_entities: HashSet::new(),
            recording_rule_wizard: None,
            last_ui_refresh_at: None,
            ui_refresh_blocked_until: None,
            last_seen_at: Utc::now(),
            last_persisted_at: None,
        }
    }

    #[test]
    fn detects_room_context_from_compact_payload() {
        let session = session_for(Payload::Control(ControlPayload::RoomDetail { room: 42 }));

        assert!(is_user_watching_room(&session, 42));
        assert!(!is_user_watching_room(&session, 7));
    }

    #[test]
    fn ignores_invalid_legacy_context() {
        let session = UserSession {
            last_menu_id: 1,
            current_context: r#"{"Control":{"RoomDetail":{"room":42}}}"#.to_string(),
            ui_message_mode: crate::models::UiMessageMode::Photo,
            header_entities: HashSet::new(),
            recording_rule_wizard: None,
            last_ui_refresh_at: None,
            ui_refresh_blocked_until: None,
            last_seen_at: Utc::now(),
            last_persisted_at: None,
        };

        assert!(!is_user_watching_room(&session, 42));
    }

    #[test]
    fn activity_log_is_not_live_refreshed_by_ha_events() {
        let session = session_for(Payload::Admin(AdminPayload::ActivityLog {
            filter: crate::bot::router::ActivityLogFilter::All,
        }));

        assert!(!is_live_refresh_allowed(&session));
    }

    #[test]
    fn event_refresh_without_previous_attempt_is_ready() {
        assert_eq!(event_ready_at(None, Utc::now(), 5), None);
    }

    #[test]
    fn event_refresh_cooldown_waits_for_the_fixed_deadline() {
        let now = Utc::now();
        let last = now - chrono::Duration::seconds(1);
        assert_eq!(
            event_ready_at(Some(last), now, 5),
            Some(last + chrono::Duration::seconds(5))
        );
        assert_eq!(event_ready_at(Some(last), now, 1), None);
        assert_eq!(
            event_ready_at(Some(last), now, u64::MAX),
            Some(DateTime::<Utc>::MAX_UTC)
        );
    }

    #[test]
    fn ui_refresh_block_state_expires_by_time() {
        let now = Utc::now();
        let mut session = session_for(Payload::Control(ControlPayload::RoomDetail { room: 42 }));

        session.ui_refresh_blocked_until = Some(now + chrono::Duration::seconds(10));
        assert!(session.is_ui_refresh_blocked(now));

        session.ui_refresh_blocked_until = Some(now - chrono::Duration::seconds(1));
        assert!(!session.is_ui_refresh_blocked(now));
    }
}
