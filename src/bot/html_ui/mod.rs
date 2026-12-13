//! HTML is a presentation adapter for existing routes, not a second command engine.
pub(crate) mod chart_export;
#[cfg(test)]
mod ingress_tests;
pub(crate) mod media_pending;
mod origin;
pub(crate) mod pending;
mod presentation;
pub(crate) mod range;
mod recovery;
pub(crate) mod temperature;
#[cfg(test)]
mod tests;
pub(crate) mod transport;

use super::{handlers, models::View, router::Payload};
use crate::{
    db,
    models::{AppConfig, UiMessageMode},
};
use anyhow::{Context, Result};
use dashmap::DashMap;
pub(super) use presentation::supported;
use presentation::{Page, Prepared};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use teloxide::{
    prelude::*,
    types::{CallbackQuery, ChatId, MessageId},
};
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

const HTML: &str = include_str!("../../../ui/widgets/dist/release.html");
const GRAPH_HTML: &str = include_str!("../../../ui/widgets/dist/graph.html");
const RANGE_HTML: &str = include_str!("../../../ui/widgets/dist/range.html");
const TEMPERATURE_HTML: &str = include_str!("../../../ui/widgets/dist/temperature.html");
// Leave room for the Bot API's eight-second acknowledgement request.
pub(super) const WIDGET_ACK_PREPARATION_BUDGET: Duration = Duration::from_secs(5);
static SEQUENCE: AtomicU64 = AtomicU64::new(1);
fn sequence() -> u64 {
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
struct WidgetSession {
    message: i32,
    generation: String,
    view: View,
    pages: Vec<Page>,
    actions: HashMap<String, Payload>,
    index: usize,
    claimed: bool,
    page_sync_pending: bool,
    anchor: Option<Payload>,
    origin: origin::Trail,
    origin_request: Option<Payload>,
    /// One-shot source-list destination and direction (backwards opens its last part).
    list_navigation: Option<(Payload, bool)>,
}

impl WidgetSession {
    fn matches_passive_home(
        &self,
        message: MessageId,
        generation: &str,
        view: &View,
        pages: &[Page],
        actions: &HashMap<String, Payload>,
        index: usize,
    ) -> bool {
        self.message == message.0
            && self.generation == generation
            && matches!(self.view.payload, Payload::Home)
            && self.view.next_state.is_none()
            && !self.claimed
            && !self.page_sync_pending
            && self.anchor.is_none()
            && self.origin_request.is_none()
            && self.list_navigation.is_none()
            && self.index == index
            && self.actions == *actions
            && self.view.displayed_resources == view.displayed_resources
            && self.view.notifications.len() == view.notifications.len()
            && self
                .view
                .notifications
                .iter()
                .zip(&view.notifications)
                .all(|(old, new)| {
                    old.source == new.source && old.additional_sources == new.additional_sources
                })
            && self.pages.len() == pages.len()
            && self.pages.iter().zip(pages).all(|(old, new)| {
                // The old revision still owns all of the delivered page keys.
                let mut old = old.clone();
                old.rev.clone_from(&new.rev);
                old.seq = new.seq;
                old.json()
                    .ok()
                    .zip(new.json().ok())
                    .is_some_and(|(a, b)| a == b)
            })
    }
}
#[derive(Default)]
pub struct HtmlUi {
    pub enabled: bool,
    widget_updates_disabled: AtomicBool,
    failed_deliveries: DashMap<u64, String>,
    sessions: DashMap<u64, WidgetSession>,
    ranges: DashMap<u64, range::Draft>,
    pub(crate) pending: pending::PendingCommands,
    pub(crate) media: media_pending::Registry,
    pub(crate) ingress: Arc<transport::WidgetIngress>,
}
impl HtmlUi {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Default::default()
        }
    }
    pub fn available(&self) -> bool {
        self.enabled && !self.widget_updates_disabled.load(Ordering::Acquire)
    }
    pub fn disable_widget_updates(&self) {
        self.widget_updates_disabled.store(true, Ordering::Release);
    }
    pub fn retry_delivery(&self, user: u64) {
        self.failed_deliveries.remove(&user);
    }
    pub fn delivery_failed(&self, user: u64, generation: &str) {
        self.failed_deliveries.insert(user, generation.to_owned());
    }
    pub fn clear_view(&self, user: u64) {
        self.sessions.remove(&user);
        self.ranges.remove(&user);
    }
    pub(crate) fn clear_menu(&self, user: u64, message: i32, generation: &str) {
        if self
            .sessions
            .remove_if(&user, |_, session| {
                session.message == message && session.generation == generation
            })
            .is_some()
        {
            self.ranges.remove(&user);
        }
    }
    pub fn clear(&self, user: u64) {
        self.clear_view(user);
        self.pending.clear(user);
    }
    pub fn input_is_open(&self, user: u64, message: i32) -> bool {
        self.sessions
            .get(&user)
            .is_some_and(|session| session.message == message && session.view.next_state.is_some())
    }
    pub fn has_message(&self, user: u64, message: i32) -> bool {
        self.sessions
            .get(&user)
            .is_some_and(|session| session.message == message)
    }
}

pub async fn preferred(config: &AppConfig, user: u64) -> bool {
    if !config.html_ui.available() {
        return false;
    }
    let failed_generation = config
        .html_ui
        .failed_deliveries
        .get(&user)
        .map(|entry| entry.value().clone());
    if let Some(generation) = failed_generation {
        if db::user::admission_is_current(user, &generation, &config.db)
            .await
            .unwrap_or(true)
        {
            return false;
        }
        config
            .html_ui
            .failed_deliveries
            .remove_if(&user, |_, failed| *failed == generation);
    }
    db::interface::get(user, &config.db).await.ok() == Some(db::interface::InterfaceMode::Html)
}
pub fn renderer_matches(config: &AppConfig, user: u64, view: &View) -> bool {
    config
        .html_ui
        .sessions
        .get(&user)
        .is_some_and(|session| renderer(&session.view) == renderer(view))
}
/// The shared command router historically returns the room after on/off. Keep
/// an HTML command issued inside the device's own controls on that device.
pub(crate) fn device_write_origin(
    config: &AppConfig,
    user: u64,
    action: &Payload,
) -> Option<Payload> {
    if !config
        .sessions
        .get(&user)
        .is_some_and(|s| s.ui_message_mode == UiMessageMode::Html)
    {
        return None;
    }
    let Payload::Control(super::router::ControlPayload::QuickAction { room, device, cmd }) = action
    else {
        return None;
    };
    if !super::router::action_requires_control(cmd) {
        return None;
    }
    let session = config.html_ui.sessions.get(&user)?;
    if session.view.html_chart.is_some()
        || session.view.html_range.is_some()
        || session.view.html_media_controls
    {
        return None;
    }
    let expected = Payload::Control(super::router::ControlPayload::DeviceControl {
        room: *room,
        device: *device,
    });
    (session.view.payload.for_refresh() == expected).then_some(expected)
}
fn renderer(view: &View) -> &'static str {
    if view.html_temperature.is_some() {
        TEMPERATURE_HTML
    } else if view.html_chart.is_some() {
        GRAPH_HTML
    } else if view.html_range.is_some() {
        RANGE_HTML
    } else {
        HTML
    }
}
pub async fn reject(bot: &Bot, query: &CallbackQuery, text: &str) -> Result<()> {
    answer(bot, query, if is_widget(query) { "denied" } else { text }).await
}
pub fn is_widget(query: &CallbackQuery) -> bool {
    transport::is_widget(query)
}
pub async fn answer(bot: &Bot, query: &CallbackQuery, text: &str) -> Result<()> {
    if is_widget(query) {
        let body = if text == "denied" {
            json!({"denied":true})
        } else {
            json!({"accepted":true})
        };
        transport::call(
            bot,
            "answerWidgetQuery",
            json!({"widget_query_id":&query.id.0[5..],"data":body.to_string()}),
        )
        .await?;
    } else {
        let reply = bot.answer_callback_query(query.id.clone());
        if text.is_empty() {
            reply.await?;
        } else {
            reply.text(text).await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum DeliveryContext<'a> {
    Direct(Option<&'a CancellationToken>),
    Background(&'a CancellationToken),
}

impl<'a> DeliveryContext<'a> {
    pub(super) fn cancellation(self) -> Option<&'a CancellationToken> {
        match self {
            Self::Direct(token) => token,
            Self::Background(token) => Some(token),
        }
    }
}

pub(super) enum DeliveryResult {
    Delivered(MessageId),
    Unchanged,
    Unavailable,
    Interrupted,
}

pub(super) async fn deliver(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user: u64,
    chat: ChatId,
    message: Option<MessageId>,
    view: &View,
    delivery: DeliveryContext<'_>,
) -> Result<DeliveryResult> {
    let cancellation = delivery.cancellation();
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Ok(DeliveryResult::Interrupted);
    }
    if !config.html_ui.available() || !supported(view) {
        return Ok(DeliveryResult::Unavailable);
    }
    let Some(generation) = handlers::view_admission(view, config, user, chat).await? else {
        return Ok(DeliveryResult::Interrupted);
    };
    let mut decorated = view.clone();
    let origin = origin::prepare(
        config.html_ui.sessions.get(&user).as_deref(),
        &generation,
        &mut decorated,
    );
    let media_receipt = config
        .html_ui
        .media
        .decorate(user, &generation, &mut decorated);
    let view = &decorated;
    let rev: String = sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
        .fetch_one(&config.db)
        .await?;
    let pending = config.html_ui.pending.kinds(user, &generation);
    let Prepared { mut pages, actions } =
        match presentation::prepare_with_pending(view, rev, sequence(), &pending) {
            Ok(prepared) => prepared,
            Err(error) => {
                log::debug!("HTML uses classic fallback: {error}");
                return Ok(DeliveryResult::Unavailable);
            }
        };
    for button in pages.iter_mut().flat_map(|p| p.rows.iter_mut().flatten()) {
        if actions
            .get(&button.key)
            .and_then(media_pending::Target::from_payload)
            .is_some_and(|target| config.html_ui.media.blocks(user, &generation, &target))
        {
            button.kind = "wait".into();
        }
    }
    let index = config
        .html_ui
        .sessions
        .get(&user)
        .filter(|old| {
            old.list_navigation.as_ref().is_some_and(|(target, _)| {
                target == &presentation::list_identity(&view.payload.for_refresh())
            }) || old.view.payload.for_refresh() == view.payload.for_refresh()
        })
        .map(|old| {
            if let Some((_, backwards)) = old.list_navigation.as_ref().filter(|(target, _)| {
                target == &presentation::list_identity(&view.payload.for_refresh())
            }) {
                return if *backwards { pages.len() - 1 } else { 0 };
            }
            old.anchor
                .as_ref()
                .and_then(|anchor| {
                    pages.iter().position(|page| {
                        page.rows
                            .iter()
                            .flatten()
                            .any(|button| actions.get(&button.key) == Some(anchor))
                    })
                })
                .unwrap_or_else(|| old.index.min(pages.len() - 1))
        })
        .unwrap_or(0);
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Ok(DeliveryResult::Interrupted);
    }
    if matches!(delivery, DeliveryContext::Background(_))
        && matches!(view.payload, Payload::Home)
        && view.next_state.is_none()
        && media_receipt.is_none()
        && message.is_some_and(|message| {
            config.html_ui.sessions.get(&user).is_some_and(|old| {
                old.matches_passive_home(message, &generation, view, &pages, &actions, index)
            })
        })
    {
        return Ok(DeliveryResult::Unchanged);
    }
    let data = match pages[index].json() {
        Ok(data) => data,
        Err(error) => {
            log::debug!("HTML uses classic fallback: {error}");
            return Ok(DeliveryResult::Unavailable);
        }
    };
    let id = if let Some(message) = message {
        let result = deliver_view_request(
            bot,
            config,
            user,
            &generation,
            Some(message),
            "editMessageWidgetData",
            json!({"chat_id":chat.0,"message_id":message.0,"chat_data":data}),
        )
        .await;
        if !matches!(
            result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<teloxide::RequestError>()),
            Some(teloxide::RequestError::Api(
                teloxide::ApiError::MessageNotModified
            )),
        ) {
            result?;
        }
        message
    } else {
        let html = renderer(view);
        let mut request = json!({
            "chat_id": chat.0, "html": html, "width": 0, "height": 600,
            "allow_queries": true, "chat_data": data
        });
        if config.ha_client.is_mock() {
            request["caption"] = json!(if view.lang == crate::i18n::Language::En {
                "Test home · Virtual devices"
            } else {
                "Тестовый дом · Устройства виртуальные"
            });
        }
        let sent =
            deliver_view_request(bot, config, user, &generation, None, "sendWidget", request)
                .await?;
        MessageId(
            sent["message_id"]
                .as_i64()
                .and_then(|id| i32::try_from(id).ok())
                .context("Missing widget message ID")?,
        )
    };
    if handlers::view_admission(view, config, user, chat)
        .await?
        .is_none()
    {
        config.html_ui.clear(user);
        let _ = transport::call(
            bot,
            "editMessageWidgetData",
            json!({"chat_id":chat.0,"message_id":id.0,"chat_data":"{\"denied\":true}"}),
        )
        .await;
        if message.is_none() {
            let _ = bot.delete_message(chat, id).await;
        }
        return Ok(DeliveryResult::Interrupted);
    }
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        if message.is_none() {
            let _ = bot.delete_message(chat, id).await;
        }
        return Ok(DeliveryResult::Interrupted);
    }
    if !matches!(
        view.html_kind.as_deref(),
        Some("range" | "calendar" | "time")
    ) {
        config.html_ui.ranges.remove(&user);
    }
    config.html_ui.media.mark_shown(user, media_receipt);
    config.html_ui.sessions.insert(
        user,
        WidgetSession {
            message: id.0,
            generation,
            view: view.clone(),
            pages,
            actions,
            index,
            claimed: false,
            page_sync_pending: false,
            list_navigation: None,
            anchor: None,
            origin,
            origin_request: None,
        },
    );
    Ok(DeliveryResult::Delivered(id))
}

async fn deliver_view_request(
    bot: &Bot,
    config: &AppConfig,
    user: u64,
    generation: &str,
    message: Option<MessageId>,
    method: &str,
    body: Value,
) -> Result<Value> {
    let form = handlers::FormDelivery::capture(config, user, generation, message);
    let result = transport::call(bot, method, body).await;
    let may_have_changed = result.as_ref().err().is_none_or(|error| {
        !error.is::<transport::TelegramRequestRejected>()
            && error
                .downcast_ref::<teloxide::RequestError>()
                .is_none_or(handlers::telegram_may_have_changed_view)
    });
    if may_have_changed {
        form.invalidate().await;
    }
    result
}

pub(super) struct AcceptedWidgetCallback {
    pub payload: Payload,
    pub slots: handlers::CallbackSlots,
    pub update: Option<handlers::TrackedViewUpdate>,
    pub temperature: Option<handlers::QueuedCallbackTemperature>,
}

pub(super) async fn answer_widget_retry(bot: &Bot, query: &CallbackQuery) -> Result<()> {
    transport::call(
        bot,
        "answerWidgetQuery",
        json!({"widget_query_id":&query.id.0[5..],"data":"{\"busy\":true}"}),
    )
    .await?;
    Ok(())
}

pub(super) fn widget_page_sync_pending(config: &AppConfig, user: u64, message: MessageId) -> bool {
    config
        .html_ui
        .sessions
        .get(&user)
        .is_some_and(|session| session.message == message.0 && session.page_sync_pending)
}

/// Publish the latest acknowledged page under the same UI lock as navigation.
pub(super) async fn sync_widget_page(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user: u64,
    chat_id: ChatId,
    message: MessageId,
    cancellation: Option<&CancellationToken>,
) -> Result<()> {
    let Some((view, generation, page)) = config
        .html_ui
        .sessions
        .get(&user)
        .filter(|session| session.message == message.0 && session.page_sync_pending)
        .map(|session| {
            (
                session.view.clone(),
                session.generation.clone(),
                session.pages[session.index].clone(),
            )
        })
    else {
        return Ok(());
    };
    if !config.sessions.get(&user).is_some_and(|session| {
        session.last_menu_id == message.0 && session.ui_message_mode == UiMessageMode::Html
    }) || !preferred(config, user).await
        || !db::user::admission_is_current(user, &generation, &config.db).await?
        || handlers::view_admission(&view, config, user, chat_id)
            .await?
            .is_none()
        || cancellation.is_some_and(CancellationToken::is_cancelled)
    {
        return Ok(());
    }
    if handlers::ui_refresh_is_blocked(config, user) {
        return Ok(());
    }
    let outcome = transport::call(
        bot,
        "editMessageWidgetData",
        json!({"chat_id":chat_id.0,"message_id":message.0,"chat_data":page.json()?}),
    )
    .await;
    if let Some(teloxide::RequestError::RetryAfter(retry_after)) = outcome
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref())
    {
        handlers::block_user_ui_refresh(config, user, retry_after.chrono_duration());
        return Ok(());
    }
    if let Some(mut session) = config.html_ui.sessions.get_mut(&user).filter(|session| {
        session.message == message.0
            && session.generation == generation
            && session.pages[session.index].rev == page.rev
            && session.pages[session.index].seq == page.seq
    }) {
        session.page_sync_pending = false;
    }
    match outcome {
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(teloxide::RequestError::Api(
                    teloxide::ApiError::MessageNotModified
                ))
            ) =>
        {
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

async fn answer_widget_busy(
    bot: &Bot,
    query: &CallbackQuery,
    snapshot: &WidgetSession,
    key: &str,
) -> Result<()> {
    let lang = snapshot.view.lang;
    let text = crate::i18n::t(lang, key);
    let mut page = snapshot.pages[snapshot.index].clone();
    page.seq = sequence();
    let original_alert = std::mem::replace(&mut page.alert, text.to_owned());
    let show_in_chat = page.json().is_err();
    if show_in_chat {
        page.alert = original_alert;
    }
    let result = transport::call(
        bot,
        "answerWidgetQuery",
        json!({
            "widget_query_id": &query.id.0[5..],
            "data": serde_json::to_string(&json!({"page":page}))?,
        }),
    )
    .await;
    if show_in_chat {
        if let Some(message) = query.message.as_ref() {
            if message.chat().id.0 == query.from.id.0 as i64 {
                let _ = bot.send_message(message.chat().id, text).await;
            }
        }
    }
    result.map(|_| ())
}

async fn accept_widget_refresh(
    bot: &Bot,
    query: &CallbackQuery,
    config: &Arc<AppConfig>,
    snapshot: &WidgetSession,
    deadline: Instant,
) -> Result<Option<AcceptedWidgetCallback>> {
    let slots = handlers::CallbackSlots::reserve_view();
    if Instant::now() >= deadline {
        drop(slots);
        answer_widget_retry(bot, query).await?;
        return Ok(None);
    }
    let Some(slots) = slots else {
        answer_widget_busy(bot, query, snapshot, "control.busy").await?;
        return Ok(None);
    };
    let update = handlers::TrackedViewUpdate::new(config, query.from.id.0, None);
    answer(bot, query, "").await?;
    Ok(Some(AcceptedWidgetCallback {
        payload: snapshot.view.payload.for_refresh(),
        slots,
        update: Some(update),
        temperature: None,
    }))
}

/// Resolve a server-issued key only after the normal admission middleware.
/// UI lock serializes claims with delivery, pagination, and view replacement.
/// Answers every query here; Some forwards a validated payload to the router.
#[cfg(test)]
pub async fn resolve(
    bot: &Bot,
    query: &CallbackQuery,
    config: &Arc<AppConfig>,
) -> Result<Option<String>> {
    Ok(resolve_for_callback(bot, query, config, None)
        .await?
        .map(|accepted| accepted.payload.to_string()))
}

pub(super) async fn resolve_for_callback(
    bot: &Bot,
    query: &CallbackQuery,
    config: &Arc<AppConfig>,
    deadline: Option<Instant>,
) -> Result<Option<AcceptedWidgetCallback>> {
    let deadline = deadline.unwrap_or_else(|| Instant::now() + WIDGET_ACK_PREPARATION_BUDGET);
    let expired = || Instant::now() >= deadline;
    if expired() {
        answer_widget_retry(bot, query).await?;
        return Ok(None);
    }
    let user = query.from.id.0;
    let Some(message) = query.message.as_ref() else {
        answer(bot, query, "denied").await?;
        return Ok(None);
    };
    let lock = config.ui_lock_for(user);
    let Ok(guard) = lock.try_lock() else {
        // An older UI request may already be in flight. Preserve its order,
        // and answer this unaccepted tap without a stale page or new sequence.
        answer_widget_retry(bot, query).await?;
        return Ok(None);
    };
    if query.data.as_deref() == Some("r1:home") {
        recovery::home(bot, query, config, deadline).await?;
        return Ok(None);
    }
    let snapshot = config
        .html_ui
        .sessions
        .get(&user)
        .map(|value| value.clone());
    let Some(snapshot) = snapshot else {
        answer(bot, query, "denied").await?;
        return Ok(None);
    };
    let current = config.sessions.get(&user).is_some_and(|session| {
        session.last_menu_id == message.id().0 && session.ui_message_mode == UiMessageMode::Html
    });
    let allowed = timeout_at(deadline, async {
        anyhow::Ok(
            current
                && snapshot.message == message.id().0
                && preferred(config, user).await
                && db::user::admission_is_current(user, &snapshot.generation, &config.db).await?
                && handlers::view_admission(&snapshot.view, config, user, message.chat().id)
                    .await?
                    .is_some(),
        )
    })
    .await;
    let allowed = match allowed {
        Ok(Ok(allowed)) if !expired() => allowed,
        _ => {
            drop(guard);
            answer_widget_retry(bot, query).await?;
            return Ok(None);
        }
    };
    if !allowed {
        answer(bot, query, "denied").await?;
        return Ok(None);
    }
    let data = query.data.as_deref().unwrap_or("");
    let parts: Vec<_> = data.split(':').collect();
    if data.len() > 64
        || parts.len() != 3
        || parts[0] != "r1"
        || parts[1].len() != 32
        || !parts[1].bytes().all(|b| b.is_ascii_hexdigit())
        || parts[2].is_empty()
        || !parts[2]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        answer(bot, query, "denied").await?;
        return Ok(None);
    }
    let refresh_input =
        parts[2] == "read" && snapshot.view.next_state.is_some() && !snapshot.claimed;
    if parts[2] == "read" && !refresh_input {
        let accepted = accept_widget_refresh(bot, query, config, &snapshot, deadline).await?;
        drop(guard);
        if accepted.is_some() {
            config
                .html_ui
                .pending
                .reconcile(config, user, &snapshot.generation)
                .await;
        }
        return Ok(accepted);
    }
    if snapshot.claimed {
        answer(bot, query, "").await?;
        return Ok(None);
    }
    // Telegram may deliver a tap just after a background refresh replaced the
    // revision. Admission and message identity were checked above. Never run
    // the obsolete key against the new action map, or treat this race as ACL
    // revocation: return the current page and let the user tap its fresh controls.
    let stale = parts[1] != snapshot.pages[0].rev;
    let page = if refresh_input || stale {
        if stale {
            log::info!("HTML: resynchronizing a tap after a background refresh");
        }
        Some(snapshot.index)
    } else {
        parts[2]
            .strip_prefix('p')
            .and_then(|p| p.parse::<usize>().ok())
            .filter(|&p| p < snapshot.pages.len())
    };
    if let Some(index) = page {
        let mut page = snapshot.pages[index].clone();
        page.seq = sequence();
        // Answer contains the same bounded page; no unrelated backend action is executed.
        if page.json().is_err() || expired() {
            drop(guard);
            answer_widget_retry(bot, query).await?;
            return Ok(None);
        }
        transport::call(bot,"answerWidgetQuery",json!({"widget_query_id":&query.id.0[5..],"data":serde_json::to_string(&json!({"page":page}))?})).await?;
        if let Some(mut session) = config.html_ui.sessions.get_mut(&user).filter(|session| {
            session.message == message.id().0
                && session.generation == snapshot.generation
                && session.pages[session.index].rev == page.rev
        }) {
            session.index = index;
            session.pages[index] = page;
            session.page_sync_pending = true;
            if !refresh_input && !stale {
                session.anchor = None;
            }
        }
        let context = config
            .sessions
            .get(&user)
            .map(|session| session.current_context.clone());
        let result =
            sync_widget_page(bot, config, user, message.chat().id, message.id(), None).await;
        drop(guard);
        if let Some(context) = context.filter(|_| handlers::ui_refresh_is_blocked(config, user)) {
            crate::core::enqueue_view_refresh(config, user, message.id(), &context).await?;
        }
        result?;
        return Ok(None);
    }
    let selected = temperature::resolve(&snapshot.view, &snapshot.actions, parts[2]);
    let Some(action) = selected.as_ref().or_else(|| snapshot.actions.get(parts[2])) else {
        answer(bot, query, "denied").await?;
        return Ok(None);
    };
    if media_pending::Target::from_payload(action).is_some_and(|target| {
        config
            .html_ui
            .media
            .blocks(user, &snapshot.generation, &target)
    }) {
        return accept_widget_refresh(bot, query, config, &snapshot, deadline).await;
    }
    if let Payload::Control(super::router::ControlPayload::QuickAction { device, cmd, .. }) = action
    {
        if super::router::action_requires_control(cmd)
            && config
                .html_ui
                .pending
                .blocks(user, *device, &snapshot.generation)
        {
            // A refreshed revision must not turn a still-pending command into a new write.
            return accept_widget_refresh(bot, query, config, &snapshot, deadline).await;
        }
    }
    let slots = handlers::CallbackSlots::reserve(action);
    if expired() {
        drop(slots);
        drop(guard);
        answer_widget_retry(bot, query).await?;
        return Ok(None);
    }
    let Some(slots) = slots else {
        answer_widget_busy(bot, query, &snapshot, "control.busy").await?;
        return Ok(None);
    };
    // The enqueue completes in the same poll that hands off a climate request,
    // so a timeout during validation cannot lose an accepted receipt.
    let temperature = match timeout_at(
        deadline,
        handlers::enqueue_callback_temperature(config, user, action, Some(deadline)),
    )
    .await
    {
        // A successful queue handoff owns a real effect, even if its ACK
        // starts just after the deadline check in the climate worker registry.
        Ok(Ok(Some(request))) => Some(request),
        Ok(Ok(None)) if !expired() => None,
        Ok(Err(error))
            if !expired()
                && !error.is::<crate::core::climate_control::TemperatureEnqueueExpired>() =>
        {
            drop(slots);
            answer_widget_busy(bot, query, &snapshot, "climate.busy").await?;
            return Ok(None);
        }
        _ => {
            drop(slots);
            drop(guard);
            answer_widget_retry(bot, query).await?;
            return Ok(None);
        }
    };
    if let Some(mut session) = config.html_ui.sessions.get_mut(&user) {
        session.claimed = true;
        session.origin_request = origin::read_route(action);
        session.list_navigation =
            snapshot.pages[snapshot.index]
                .list
                .as_ref()
                .and_then(|(_, previous, next)| {
                    if previous.as_deref() == Some(parts[2]) {
                        Some((presentation::list_identity(&action.for_refresh()), true))
                    } else if next.as_deref() == Some(parts[2]) {
                        Some((presentation::list_identity(&action.for_refresh()), false))
                    } else {
                        None
                    }
                });
        if let Payload::Control(super::router::ControlPayload::QuickAction { room, device, cmd }) =
            action
        {
            if super::router::action_requires_control(cmd) {
                session.anchor = Some(Payload::Control(
                    super::router::ControlPayload::DeviceControl {
                        room: *room,
                        device: *device,
                    },
                ));
            }
        }
    }
    let update = (!handlers::callback_exports_chart(action)).then(|| {
        let transition = config.begin_form_transition(
            user,
            Some(message.id().0),
            handlers::payload_opens_text_form(action),
        );
        handlers::TrackedViewUpdate::new(config, user, transition)
    });
    // Acknowledge before handing off to handlers that may wait for HA. A failed
    // ACK keeps the claim consumed; recovery must read state, never retry a write.
    if let Err(error) = answer(bot, query, "").await {
        if temperature.is_none() {
            return Err(error);
        }
        // The climate queue already owns this operation and its result.
        log::warn!("Could not acknowledge an accepted climate callback for {user}");
    }
    Ok(Some(AcceptedWidgetCallback {
        payload: action.clone(),
        slots,
        update,
        temperature,
    }))
}
