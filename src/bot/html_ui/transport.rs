//! Bot API widget methods and raw polling. Teloxide 0.17 drops widget_query updates.
use anyhow::{ensure, Context, Result};
use futures_util::{stream, Stream};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use teloxide::{
    prelude::*,
    stop::{mk_stop_token, StopFlag, StopToken},
    types::{CallbackQuery, Update, UpdateId, UpdateKind},
    update_listeners::{StatefulListener, UpdateListener},
    ApiError, RequestError,
};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

#[path = "widget_ingress.rs"]
mod ingress;
pub(crate) use ingress::WidgetArrival;
pub use ingress::WidgetIngress;

pub(super) fn is_widget(query: &CallbackQuery) -> bool {
    ingress::is_widget(query)
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;

pub async fn call(bot: &Bot, method: &str, body: Value) -> Result<Value> {
    let url = bot.api_url();
    let base = url.as_str().trim_end_matches('/');
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("HTTP client")
    });
    let response = client
        .post(format!("{base}/bot{}/{method}", bot.token()))
        .timeout(Duration::from_secs(if method == "getUpdates" {
            35
        } else {
            8
        }))
        .json(&body)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram {method}: network error"))?;
    let status = response.status();
    let result: Value = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram {method}: invalid response"))?;
    if result["ok"] != true {
        if let Some(seconds) = result["parameters"]["retry_after"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
        {
            return Err(
                RequestError::RetryAfter(teloxide::types::Seconds::from_seconds(seconds)).into(),
            );
        }
        let reason = result["description"]
            .as_str()
            .unwrap_or("request rejected")
            .replace(bot.token(), "<redacted>");
        let code = result["error_code"]
            .as_u64()
            .unwrap_or(u64::from(status.as_u16()));
        if method == "getUpdates" && rejects_widget_updates(code, &reason) {
            return Err(WidgetUpdatesUnsupported.into());
        }
        if method == "editMessageWidgetData" && code == 400 {
            if let Some(error) = widget_edit_error(&reason) {
                return Err(RequestError::Api(error).into());
            }
        }
        if result["ok"] == false && (400..500).contains(&code) && !status.is_server_error() {
            return Err(TelegramRequestRejected(format!("Telegram {method}: {reason}")).into());
        }
        anyhow::bail!("Telegram {method}: {reason}");
    }
    Ok(result["result"].clone())
}

#[derive(Debug)]
pub(super) struct TelegramRequestRejected(String);

impl std::fmt::Display for TelegramRequestRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TelegramRequestRejected {}

fn widget_edit_error(reason: &str) -> Option<ApiError> {
    let reason = reason.to_ascii_lowercase();
    let reason = reason.strip_prefix("bad request: ").unwrap_or(&reason);
    match reason {
        "message to edit not found" | "message_to_edit_not_found" => {
            Some(ApiError::MessageToEditNotFound)
        }
        "message_id_invalid" => Some(ApiError::MessageIdInvalid),
        "message is not modified" | "message_not_modified" => Some(ApiError::MessageNotModified),
        reason if reason.starts_with("message is not modified:") => {
            Some(ApiError::MessageNotModified)
        }
        _ => None,
    }
}

#[derive(Debug)]
struct WidgetUpdatesUnsupported;

impl std::fmt::Display for WidgetUpdatesUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Telegram rejected widget query updates")
    }
}

impl std::error::Error for WidgetUpdatesUnsupported {}

fn rejects_widget_updates(code: u64, reason: &str) -> bool {
    if code != 400 {
        return false;
    }
    let reason = reason.to_ascii_lowercase();
    (reason.contains("widget_query")
        && [
            "unsupported",
            "not supported",
            "unknown",
            "invalid",
            "not allowed",
        ]
        .iter()
        .any(|word| reason.contains(word)))
        || [
            "unsupported update type",
            "unknown update type",
            "invalid update type",
        ]
        .iter()
        .any(|phrase| reason.contains(phrase))
}

pub fn normalize(raw: &Value) -> Result<Update> {
    let Some(q) = raw.get("widget_query") else {
        // UpdateKind probes a borrowed &str key first. An owned Value consumes
        // that key on the failed probe, silently producing Error({}) even for
        // ordinary messages/callbacks. Borrow the JSON so the probe succeeds.
        let mut update = Update::deserialize(raw).context("Invalid Telegram update")?;
        ensure!(
            !matches!(update.kind, UpdateKind::Error(_)),
            "Unsupported or malformed Telegram update"
        );
        if let UpdateKind::CallbackQuery(query) = &mut update.kind {
            if ingress::widget_marker(&query.chat_instance) {
                query.chat_instance.clear();
            }
        }
        return Ok(update);
    };
    let id = q["id"]
        .as_str()
        .filter(|id| ingress::usable_query_id(id))
        .context("Missing or invalid query ID")?;
    ensure!(
        q["inline_message_id"].is_null() && q["message_id"].as_i64().is_some_and(|id| id > 0),
        "Unsupported inline/copy widget query"
    );
    ensure!(
        q.get("type").is_none_or(|kind| kind["type"] == "data"),
        "Unsupported widget query type"
    );
    ensure!(
        q["data"]
            .as_str()
            .is_some_and(|data| !data.is_empty() && data.len() <= 64),
        "Missing or invalid widget query data"
    );
    let callback=serde_json::from_value(json!({
        "id":format!("html:{id}"),"from":q["from"],"chat_instance":ingress::WIDGET_TRANSPORT,
        "data":q["data"],"message":{"message_id":q["message_id"],"date":1,"chat":q["chat"],"text":"HTML"}
    })).context("Invalid widget query")?;
    Ok(Update {
        id: UpdateId(
            raw["update_id"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .context("Missing update ID")?,
        ),
        kind: UpdateKind::CallbackQuery(callback),
    })
}

type Updates = Pin<Box<dyn Stream<Item = Result<Update>> + Send>>;
struct ListenerState {
    updates: Updates,
    stop: StopToken,
    _watchdogs: DropGuard,
}
fn as_stream(state: &mut ListenerState) -> &mut Updates {
    &mut state.updates
}

struct PollState<R> {
    bot: Bot,
    ingress: Arc<WidgetIngress>,
    offset: i64,
    pending: VecDeque<Update>,
    stop: StopFlag,
    watchdog_stop: CancellationToken,
    on_rejection: Option<R>,
}

impl<R> PollState<R> {
    fn normalize_batch(&mut self, values: Vec<Value>, received_at: Instant) {
        self.ingress.prune(received_at);
        let previous_offset = self.offset;
        let mut seen = HashSet::new();
        for raw in values {
            if let Some(id) = raw["update_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
            {
                if i64::from(id) < previous_offset || !seen.insert(id) {
                    continue;
                }
                self.offset = self.offset.max(i64::from(id) + 1);
            }
            match normalize(&raw) {
                Ok(mut update) => {
                    if raw.get("widget_query").is_some() {
                        if !crate::bot::is_verified_private_update(&update) {
                            self.deny_widget(&raw, received_at);
                            continue;
                        }
                        let UpdateKind::CallbackQuery(query) = &mut update.kind else {
                            continue;
                        };
                        if !self
                            .ingress
                            .arm(&self.bot, query, received_at, &self.watchdog_stop)
                        {
                            continue;
                        }
                    }
                    self.pending.push_back(update);
                }
                Err(_) => {
                    // Report envelope fields only, excluding callback data and names.
                    let fields = raw
                        .as_object()
                        .map(|object| object.keys().map(String::as_str).collect::<Vec<_>>())
                        .unwrap_or_default();
                    log::warn!(
                        "Skipping unsupported or malformed Telegram update: id={:?}, fields={:?}",
                        raw["update_id"].as_u64(),
                        fields
                    );
                    self.deny_widget(&raw, received_at);
                }
            }
        }
    }

    fn deny_widget(&self, raw: &Value, received_at: Instant) {
        if let Some(id) = raw["widget_query"]["id"].as_str() {
            self.ingress
                .deny(&self.bot, id, received_at, &self.watchdog_stop);
        }
    }
}

pub fn listener(
    bot: Bot,
    ingress: Arc<WidgetIngress>,
    on_widget_updates_rejected: impl FnOnce() + Send + 'static,
) -> impl UpdateListener<Err = anyhow::Error> {
    let (stop, stop_flag) = mk_stop_token();
    let watchdog_stop = CancellationToken::new();
    let watchdogs = watchdog_stop.clone().drop_guard();
    let updates = stream::unfold(
        PollState {
            bot,
            ingress,
            offset: 0,
            pending: VecDeque::new(),
            stop: stop_flag,
            watchdog_stop,
            on_rejection: Some(on_widget_updates_rejected),
        },
        |mut state| async move {
            loop {
                if state.stop.is_stopped() {
                    state.watchdog_stop.cancel();
                    return None;
                }
                if let Some(update) = state.pending.pop_front() {
                    return Some((Ok(update), state));
                }
                let allowed_updates: &[&str] = if state.on_rejection.is_some() {
                    &["message", "callback_query", "widget_query"]
                } else {
                    &["message", "callback_query"]
                };
                let result = tokio::select! {
                    _ = &mut state.stop => { state.watchdog_stop.cancel(); return None; }
                    result = call(&state.bot,"getUpdates",json!({"offset":state.offset,"timeout":25,"allowed_updates":allowed_updates})) => result,
                };
                match result {
                    // Arm every widget before yielding the first update. The
                    // dispatcher may stop polling while a chat queue is full.
                    Ok(Value::Array(values)) => state.normalize_batch(values, Instant::now()),
                    Ok(_) => {
                        return Some((Err(anyhow::anyhow!("Invalid Telegram updates")), state))
                    }
                    Err(error) => {
                        if let Some(on_rejection) = state
                            .on_rejection
                            .take_if(|_| error.is::<WidgetUpdatesUnsupported>())
                        {
                            log::warn!("{error}; continuing polling with Telegram buttons");
                            on_rejection();
                            // The failed request did not yield updates. Keep the last offset.
                            continue;
                        }
                        let delay = match error.downcast_ref::<RequestError>() {
                            Some(RequestError::RetryAfter(retry_after)) => {
                                Duration::from_secs(u64::from(retry_after.seconds()))
                            }
                            _ => Duration::from_secs(2),
                        };
                        tokio::select! {
                            _ = &mut state.stop => { state.watchdog_stop.cancel(); return None; }
                            _ = tokio::time::sleep(delay) => {},
                        }
                        return Some((Err(error), state));
                    }
                }
            }
        },
    );
    // The raw list above must survive Dispatcher hints, which know no widget_query.
    StatefulListener::new(
        ListenerState {
            updates: Box::pin(updates),
            stop,
            _watchdogs: watchdogs,
        },
        as_stream,
        |state: &mut ListenerState| state.stop.clone(),
    )
}
