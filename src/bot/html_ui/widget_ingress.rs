use super::super::WIDGET_ACK_PREPARATION_BUDGET;
use super::call;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use teloxide::{types::CallbackQuery, Bot};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::{sleep_until, timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

pub(super) const WIDGET_TRANSPORT: &str = "html-transport";
const TICKET_PREFIX: &str = "html-transport:";
const QUERY_ID_LIMIT: usize = 512;
const RECENT_LIMIT: usize = 4096;
const WATCHDOG_LIMIT: usize = 256;
const REPLY_LIMIT: usize = 24;
const RECENT_TTL: Duration = Duration::from_secs(60);
const REPLY_SLOT_GRACE: Duration = Duration::from_secs(2);
const REPLY_BUDGET: Duration = Duration::from_secs(14);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WidgetArrival {
    Untracked,
    Expired,
    Ready(Instant),
}

#[derive(Default)]
struct Arrivals {
    serial: u64,
    entries: HashMap<String, Ticket>,
}

struct Ticket {
    serial: u64,
    deadline: Instant,
    stop: CancellationToken,
    // Present until the dispatcher or the watchdog owns the answer.
    pending: Option<Arc<Notify>>,
}

pub struct WidgetIngress {
    arrivals: Mutex<Arrivals>,
    watchdogs: Arc<Semaphore>,
    replies: Arc<Semaphore>,
}

impl Default for WidgetIngress {
    fn default() -> Self {
        Self {
            arrivals: Mutex::default(),
            watchdogs: Arc::new(Semaphore::new(WATCHDOG_LIMIT)),
            replies: Arc::new(Semaphore::new(REPLY_LIMIT)),
        }
    }
}

pub(super) fn is_widget(query: &CallbackQuery) -> bool {
    query.id.0.starts_with("html:") && widget_marker(&query.chat_instance)
}

pub(super) fn widget_marker(instance: &str) -> bool {
    instance == WIDGET_TRANSPORT || instance.starts_with(TICKET_PREFIX)
}

pub(super) fn usable_query_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= QUERY_ID_LIMIT
}

impl WidgetIngress {
    pub(crate) fn arrival(&self, query: &CallbackQuery) -> WidgetArrival {
        self.access(query, false)
    }

    pub(crate) fn take(&self, query: &CallbackQuery) -> WidgetArrival {
        self.access(query, true)
    }

    fn access(&self, query: &CallbackQuery, take: bool) -> WidgetArrival {
        let Some(marker) = query.chat_instance.strip_prefix(TICKET_PREFIX) else {
            return WidgetArrival::Untracked;
        };
        let (Ok(serial), Some(id)) = (marker.parse::<u64>(), query.id.0.strip_prefix("html:"))
        else {
            return WidgetArrival::Expired;
        };
        let mut arrivals = self.arrivals.lock().unwrap();
        let Some(ticket) = arrivals.entries.get_mut(id).filter(|ticket| {
            ticket.serial == serial
                && ticket.pending.is_some()
                && !ticket.stop.is_cancelled()
                && Instant::now() < ticket.deadline
        }) else {
            return WidgetArrival::Expired;
        };
        if take {
            if let Some(notify) = ticket.pending.take() {
                notify.notify_one();
            }
        }
        WidgetArrival::Ready(ticket.deadline)
    }

    pub(super) fn prune(&self, now: Instant) {
        self.arrivals
            .lock()
            .unwrap()
            .entries
            .retain(|_, ticket| now < ticket.deadline + RECENT_TTL);
    }

    pub(super) fn arm(
        self: &Arc<Self>,
        bot: &Bot,
        query: &mut CallbackQuery,
        received_at: Instant,
        stop: &CancellationToken,
    ) -> bool {
        let Some(id) = query.id.0.strip_prefix("html:") else {
            return false;
        };
        let deadline = received_at + WIDGET_ACK_PREPARATION_BUDGET;
        let reply_deadline = received_at + REPLY_BUDGET;
        let permit = self.watchdogs.clone().try_acquire_owned().ok();
        let pending = permit.as_ref().map(|_| Arc::new(Notify::new()));
        let Some(serial) = self.insert(id, deadline, pending.clone(), stop) else {
            return false;
        };
        let (Some(permit), Some(handoff)) = (permit, pending) else {
            self.reply_now(bot, id, "{\"busy\":true}", reply_deadline, stop);
            return false;
        };
        query.chat_instance = format!("{TICKET_PREFIX}{serial}");
        let (ingress, bot, id, stop) = (self.clone(), bot.clone(), id.to_owned(), stop.clone());
        tokio::spawn(async move {
            let _watchdog = permit;
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = handoff.notified() => return,
                _ = sleep_until(deadline) => {}
            }
            if !ingress.expire(&id, serial) {
                return;
            }
            // Admitted watchdogs can briefly queue behind other expired
            // queries. Overflow and denials still use only an idle slot.
            let latest_start = deadline + REPLY_SLOT_GRACE;
            let permit = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = timeout_at(latest_start, ingress.replies.clone().acquire_owned()) => result,
            };
            let Ok(Ok(reply_slot)) = permit else {
                return;
            };
            if Instant::now() < latest_start {
                send_reply(bot, id, "{\"busy\":true}", reply_deadline, stop, reply_slot).await;
            }
        });
        true
    }

    pub(super) fn deny(&self, bot: &Bot, id: &str, received_at: Instant, stop: &CancellationToken) {
        if self
            .insert(id, received_at + WIDGET_ACK_PREPARATION_BUDGET, None, stop)
            .is_some()
        {
            self.reply_now(
                bot,
                id,
                "{\"denied\":true}",
                received_at + REPLY_BUDGET,
                stop,
            );
        }
    }

    fn insert(
        &self,
        id: &str,
        deadline: Instant,
        pending: Option<Arc<Notify>>,
        stop: &CancellationToken,
    ) -> Option<u64> {
        if !usable_query_id(id) || stop.is_cancelled() {
            return None;
        }
        let mut arrivals = self.arrivals.lock().unwrap();
        if arrivals.entries.len() >= RECENT_LIMIT || arrivals.entries.contains_key(id) {
            return None;
        }
        arrivals.serial = arrivals.serial.wrapping_add(1);
        let serial = arrivals.serial;
        arrivals.entries.insert(
            id.to_owned(),
            Ticket {
                serial,
                deadline,
                stop: stop.clone(),
                pending,
            },
        );
        Some(serial)
    }

    fn expire(&self, id: &str, serial: u64) -> bool {
        self.arrivals
            .lock()
            .unwrap()
            .entries
            .get_mut(id)
            .filter(|ticket| ticket.serial == serial)
            .and_then(|ticket| ticket.pending.take())
            .is_some()
    }

    fn reply_now(
        &self,
        bot: &Bot,
        id: &str,
        payload: &'static str,
        deadline: Instant,
        stop: &CancellationToken,
    ) {
        if let Ok(permit) = self.replies.clone().try_acquire_owned() {
            tokio::spawn(send_reply(
                bot.clone(),
                id.to_owned(),
                payload,
                deadline,
                stop.clone(),
                permit,
            ));
        }
    }
}

async fn send_reply(
    bot: Bot,
    id: String,
    payload: &'static str,
    deadline: Instant,
    stop: CancellationToken,
    _permit: OwnedSemaphorePermit,
) {
    if Instant::now() >= deadline {
        return;
    }
    tokio::select! {
        biased;
        _ = stop.cancelled() => {},
        _ = timeout_at(deadline, call(&bot, "answerWidgetQuery", json!({"widget_query_id":id,"data":payload}))) => {},
    }
}
