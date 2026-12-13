use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use log::{debug, info, warn};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, RwLock, RwLockReadGuard};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout, timeout_at, Instant};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use tungstenite::Message;

use super::models::NotifyEvent;
use super::{sanitized_websocket_connect_error, websocket_url};

const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(30);
const SUBSCRIBE_ID: u64 = 1;

type HaSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Debug)]
pub(crate) struct CurrentState {
    pub state: String,
    pub device_class: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub(crate) struct StateView {
    pub fresh: bool,
    pub last_snapshot_at: Option<DateTime<Utc>>,
    pub by_entity: HashMap<String, CurrentState>,
}

#[derive(Default)]
pub(crate) struct CurrentStates {
    view: RwLock<StateView>,
}

impl CurrentStates {
    pub async fn read(&self) -> RwLockReadGuard<'_, StateView> {
        self.view.read().await
    }

    async fn mark_stale(&self) -> bool {
        std::mem::take(&mut self.view.write().await.fresh)
    }
}

struct StateDelta {
    current: Option<CurrentState>,
    updated_at: Option<DateTime<Utc>>,
}

impl StateDelta {
    fn is_older_than(&self, updated_at: Option<DateTime<Utc>>) -> bool {
        self.updated_at
            .zip(updated_at)
            .is_some_and(|(incoming, existing)| incoming < existing)
    }

    fn apply(&self, states: &mut HashMap<String, CurrentState>, entity_id: &str) {
        if self.is_older_than(states.get(entity_id).and_then(|state| state.updated_at)) {
            return;
        }
        if let Some(state) = &self.current {
            states.insert(entity_id.to_owned(), state.clone());
        } else {
            states.remove(entity_id);
        }
    }
}

#[derive(PartialEq, Eq)]
enum ConnectionPhase {
    AwaitingAuth,
    Authenticating,
    Subscribing,
    Subscribed,
}

enum SnapshotRequest {
    RetryAt(Instant),
    Awaiting { id: u64, deadline: Instant },
}

impl SnapshotRequest {
    fn deadline(&self) -> Instant {
        match self {
            Self::RetryAt(at) => *at,
            Self::Awaiting { deadline, .. } => *deadline,
        }
    }

    fn retry_after(backoff: &mut Duration) -> Self {
        let retry = Self::RetryAt(Instant::now() + *backoff);
        *backoff = MAX_BACKOFF.min(backoff.saturating_mul(2));
        retry
    }
}

struct ConnectionTiming {
    request_timeout: Duration,
    ping_interval: Duration,
}

pub(crate) fn spawn_event_listener(
    url: String,
    token: String,
    cancel_token: CancellationToken,
    tx: mpsc::Sender<NotifyEvent>,
    states: Arc<CurrentStates>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        start_event_listener(url, token, cancel_token, tx, states).await;
        info!("HA event listener stopped");
    })
}

async fn start_event_listener(
    ha_url: String,
    ha_token: String,
    cancel: CancellationToken,
    tx: mpsc::Sender<NotifyEvent>,
    states: Arc<CurrentStates>,
) {
    let ws_url = match websocket_url(&ha_url) {
        Ok(url) => url,
        Err(error) => {
            warn!("Cannot start HA WebSocket listener: {error:#}");
            return;
        }
    };
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        info!("Connect WebSocket HA");
        let connection = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            connection = timeout(REQUEST_TIMEOUT, connect_async(&ws_url)) => connection,
        };
        let result = match connection {
            Ok(Ok((mut socket, _))) => {
                run_connection(
                    &mut socket,
                    &ha_token,
                    &cancel,
                    &tx,
                    &states,
                    ConnectionTiming {
                        request_timeout: REQUEST_TIMEOUT,
                        ping_interval: PING_INTERVAL,
                    },
                )
                .await
            }
            Ok(Err(error)) => Err(sanitized_websocket_connect_error(error)),
            Err(error) => {
                Err(anyhow::Error::new(error).context("HA WebSocket connection timed out"))
            }
        };
        if states.mark_stale().await {
            backoff = INITIAL_BACKOFF;
        }
        let Err(error) = result else { return };
        if !cancel.is_cancelled() {
            warn!("HA WebSocket disconnected: {error:#}. Retrying in {backoff:?}...");
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {},
        }
        backoff = MAX_BACKOFF.min(backoff.saturating_mul(2));
    }
}

async fn run_connection(
    socket: &mut HaSocket,
    ha_token: &str,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<NotifyEvent>,
    states: &CurrentStates,
    timing: ConnectionTiming,
) -> Result<()> {
    let mut phase = ConnectionPhase::AwaitingAuth;
    let mut deadline = Instant::now() + timing.request_timeout;
    let mut request_id = SUBSCRIBE_ID;
    let mut awaiting_pong = None;
    let mut snapshot = None::<SnapshotRequest>;
    let mut snapshot_backoff = INITIAL_BACKOFF;
    // Only the latest update per entity is needed to merge with the initial snapshot.
    // Real events continue to enter the ordered notification channel independently.
    let mut changes_during_sync = HashMap::<String, StateDelta>::new();

    loop {
        let snapshot_deadline = snapshot.as_ref().map(SnapshotRequest::deadline);
        let message = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            _ = sleep_until(deadline) => {
                if phase != ConnectionPhase::Subscribed || awaiting_pong.is_some() {
                    bail!("HA WebSocket response timed out");
                }
                request_id += 1;
                awaiting_pong = Some(request_id);
                deadline = Instant::now() + timing.request_timeout;
                send_json(socket, json!({"id": request_id, "type": "ping"}), deadline, cancel).await?;
                continue;
            }
            _ = sleep_until(snapshot_deadline.unwrap_or(deadline)), if snapshot_deadline.is_some() => {
                if matches!(snapshot, Some(SnapshotRequest::Awaiting { .. })) {
                    warn!("HA states snapshot timed out");
                    snapshot = Some(SnapshotRequest::retry_after(&mut snapshot_backoff));
                } else {
                    request_id += 1;
                    let deadline = Instant::now() + timing.request_timeout;
                    send_json(
                        socket,
                        json!({"id": request_id, "type": "get_states"}),
                        deadline,
                        cancel,
                    )
                    .await?;
                    snapshot = Some(SnapshotRequest::Awaiting { id: request_id, deadline });
                }
                continue;
            }
            message = socket.next() => message.context("HA closed the WebSocket")??,
        };
        let received_at = Utc::now();
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => bail!("HA closed the WebSocket"),
            _ => continue,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                debug!("Failed to parse HA WebSocket message: {error}");
                continue;
            }
        };
        let kind = value["type"].as_str();
        let id = value["id"].as_u64();
        match (kind, &phase) {
            (Some("auth_required"), ConnectionPhase::AwaitingAuth) => {
                phase = ConnectionPhase::Authenticating;
                deadline = Instant::now() + timing.request_timeout;
                send_json(
                    socket,
                    json!({"type": "auth", "access_token": ha_token}),
                    deadline,
                    cancel,
                )
                .await?;
            }
            (Some("auth_invalid"), _) => bail!("HA WebSocket authentication rejected"),
            (Some("auth_ok"), ConnectionPhase::Authenticating) => {
                phase = ConnectionPhase::Subscribing;
                deadline = Instant::now() + timing.request_timeout;
                send_json(
                    socket,
                    json!({"id": SUBSCRIBE_ID, "type": "subscribe_events", "event_type": "state_changed"}),
                    deadline,
                    cancel,
                ).await?;
            }
            (Some("result"), ConnectionPhase::Subscribing) if id == Some(SUBSCRIBE_ID) => {
                if value["success"].as_bool() != Some(true) {
                    bail!("HA rejected the state_changed subscription");
                }
                phase = ConnectionPhase::Subscribed;
                let now = Instant::now();
                deadline = now + timing.ping_interval;
                snapshot = Some(SnapshotRequest::RetryAt(now));
            }
            (Some("result"), ConnectionPhase::Subscribed) => {
                let Some(SnapshotRequest::Awaiting {
                    id: active_id,
                    deadline,
                }) = snapshot
                else {
                    continue;
                };
                if id != Some(active_id) || Instant::now() >= deadline {
                    continue;
                }
                match read_snapshot(&value) {
                    Ok(mut by_entity) => {
                        for (id, change) in std::mem::take(&mut changes_during_sync) {
                            change.apply(&mut by_entity, &id);
                        }
                        *states.view.write().await = StateView {
                            fresh: true,
                            last_snapshot_at: Some(received_at),
                            by_entity,
                        };
                        snapshot = None;
                        info!("HA WebSocket subscription confirmed and states synchronized");
                    }
                    Err(error) => {
                        warn!("HA states snapshot unavailable: {error:#}");
                        snapshot = Some(SnapshotRequest::retry_after(&mut snapshot_backoff));
                    }
                }
            }
            (Some("event"), ConnectionPhase::Subscribed) if id == Some(SUBSCRIBE_ID) => {
                let Some((event, change)) = read_state_change(&value["event"], received_at) else {
                    continue;
                };
                let attributes_only =
                    change.current.is_some() && event.old_state == event.new_state;
                let previous = changes_during_sync.get(&event.entity_id);
                if !change.is_older_than(previous.and_then(|delta| delta.updated_at)) {
                    change.apply(&mut states.view.write().await.by_entity, &event.entity_id);
                    if snapshot.is_some() {
                        changes_during_sync.insert(event.entity_id.clone(), change);
                    }
                }
                // The notification processor skips unchanged states. Keep their live
                // metadata here without consuming capacity needed for real transitions.
                if attributes_only {
                    continue;
                }
                let forwarding_at = Instant::now();
                if !forward_event(tx, event, cancel).await {
                    return Ok(());
                }
                // Subscriber backpressure is local. Reconnecting on a deadline
                // spent inside this queue would discard unread real events.
                let forwarded_in = forwarding_at.elapsed();
                deadline += forwarded_in;
                if let Some(SnapshotRequest::Awaiting { deadline, .. }) = &mut snapshot {
                    *deadline += forwarded_in;
                }
            }
            (Some("pong"), ConnectionPhase::Subscribed)
                if awaiting_pong.is_some() && id == awaiting_pong =>
            {
                awaiting_pong = None;
                deadline = Instant::now() + timing.ping_interval;
            }
            _ => {}
        }
    }
}

async fn send_json(
    socket: &mut HaSocket,
    value: Value,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("HA listener cancelled"),
        result = timeout_at(deadline, socket.send(Message::Text(value.to_string().into()))) => {
            result.context("Sending a HA WebSocket request timed out")??;
            Ok(())
        }
    }
}

fn read_current(value: &Value) -> Option<CurrentState> {
    Some(CurrentState {
        state: value["state"].as_str()?.to_owned(),
        device_class: value["attributes"]["device_class"]
            .as_str()
            .map(str::to_owned),
        updated_at: read_timestamp(&value["last_updated"]),
    })
}

fn read_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

fn read_snapshot(value: &Value) -> Result<HashMap<String, CurrentState>> {
    if value["success"].as_bool() != Some(true) {
        bail!("HA rejected get_states");
    }
    let entries = value["result"]
        .as_array()
        .context("Invalid HA states snapshot")?;
    entries
        .iter()
        .map(|row| {
            let id = row["entity_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("Missing entity ID in HA snapshot")?;
            let state = read_current(row).context("Missing entity state in HA snapshot")?;
            Ok((id.to_owned(), state))
        })
        .collect()
}

fn read_state_change(
    value: &Value,
    received_at: DateTime<Utc>,
) -> Option<(NotifyEvent, StateDelta)> {
    if value["event_type"].as_str()? != "state_changed" {
        return None;
    }
    let data = &value["data"];
    let entity_id = data["entity_id"].as_str().filter(|id| !id.is_empty())?;
    let new_state = data.get("new_state")?;
    let mut current = if new_state.is_null() {
        None
    } else {
        Some(read_current(new_state)?)
    };
    let updated_at = current
        .as_ref()
        .and_then(|state| state.updated_at)
        .or_else(|| read_timestamp(&value["time_fired"]));
    if let Some(state) = &mut current {
        state.updated_at = updated_at;
    }
    let event = NotifyEvent {
        received_at,
        entity_id: entity_id.to_owned(),
        old_state: data["old_state"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        new_state: current
            .as_ref()
            .map(|state| state.state.clone())
            .unwrap_or_default(),
        friendly_name: new_state["attributes"]["friendly_name"]
            .as_str()
            .unwrap_or("Устройство")
            .to_owned(),
        device_class: current
            .as_ref()
            .and_then(|state| state.device_class.clone()),
    };
    Some((
        event,
        StateDelta {
            current,
            updated_at,
        },
    ))
}

pub(crate) async fn forward_event(
    tx: &mpsc::Sender<super::models::NotifyEvent>,
    event: super::models::NotifyEvent,
    cancel: &CancellationToken,
) -> bool {
    if tx.capacity() == 0 {
        warn!(
            "operation=ha_event stage=enqueue result=backpressure capacity={}",
            tx.max_capacity()
        );
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        result = tx.send(event) => result.is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const SNAPSHOT_ID: u64 = SUBSCRIBE_ID + 1;
    type TestSocket = WebSocketStream<TcpStream>;

    async fn send(socket: &mut TestSocket, value: Value) -> Result<()> {
        socket.send(Message::Text(value.to_string().into())).await?;
        Ok(())
    }

    async fn receive(socket: &mut TestSocket) -> Result<Value> {
        let frame = socket.next().await.context("Missing client frame")??;
        Ok(serde_json::from_str(frame.to_text()?)?)
    }

    async fn subscribe(listener: &TcpListener) -> Result<TestSocket> {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        send(&mut socket, json!({"type": "auth_required"})).await?;
        assert_eq!(receive(&mut socket).await?["type"], "auth");
        send(&mut socket, json!({"type": "auth_ok"})).await?;
        let request = receive(&mut socket).await?;
        assert_eq!(request["id"], SUBSCRIBE_ID);
        assert_eq!(request["type"], "subscribe_events");
        assert_eq!(request["event_type"], "state_changed");
        Ok(socket)
    }

    async fn allow_subscription(socket: &mut TestSocket) -> Result<()> {
        send(
            socket,
            json!({"type": "result", "id": SUBSCRIBE_ID, "success": true}),
        )
        .await?;
        assert_eq!(
            receive(socket).await?,
            json!({"id": SNAPSHOT_ID, "type": "get_states"}),
        );
        Ok(())
    }

    async fn send_snapshot(socket: &mut TestSocket, rows: Value) -> Result<()> {
        send(
            socket,
            json!({"type": "result", "id": SNAPSHOT_ID, "success": true, "result": rows}),
        )
        .await
    }

    async fn wait_until_fresh(states: &CurrentStates, fresh: bool) {
        while states.read().await.fresh != fresh {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn rejected_subscription_does_not_request_states() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let cancel = CancellationToken::new();
        let _cancel_on_return = cancel.clone().drop_guard();
        let states = Arc::new(CurrentStates::default());
        let (tx, mut rx) = mpsc::channel(10);
        let worker = spawn_event_listener(
            format!("http://{}", listener.local_addr()?),
            "test-token".into(),
            cancel.clone(),
            tx,
            states.clone(),
        );
        timeout(Duration::from_secs(5), async {
            let mut socket = subscribe(&listener).await?;
            send(
                &mut socket,
                json!({"type": "result", "id": SUBSCRIBE_ID, "success": false}),
            )
            .await?;
            assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            assert!(!states.read().await.fresh);
            assert!(rx.try_recv().is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        cancel.cancel();
        worker.await?;
        Ok(())
    }

    #[tokio::test]
    async fn rejected_snapshot_leaves_real_events_on_the_subscription() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let cancel = CancellationToken::new();
        let _cancel_on_return = cancel.clone().drop_guard();
        let states = Arc::new(CurrentStates::default());
        let (tx, mut rx) = mpsc::channel(10);
        let worker = spawn_event_listener(
            format!("http://{}", listener.local_addr()?),
            "test-token".into(),
            cancel.clone(),
            tx,
            states.clone(),
        );
        timeout(Duration::from_secs(5), async {
            let mut socket = subscribe(&listener).await?;
            allow_subscription(&mut socket).await?;
            send(
                &mut socket,
                json!({"type": "result", "id": SNAPSHOT_ID, "success": false}),
            )
            .await?;
            send(
                &mut socket,
                json!({
                    "type": "event", "id": SUBSCRIBE_ID, "event": {
                        "event_type": "state_changed",
                        "data": {"entity_id": "light.hall", "old_state": {"state": "off"},
                            "new_state": {"state": "on"}}
                    }
                }),
            )
            .await?;
            let event = rx.recv().await.context("Missing live event")?;
            assert_eq!(event.new_state, "on");
            let view = states.read().await;
            assert!(!view.fresh);
            assert_eq!(view.by_entity["light.hall"].state, "on");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        cancel.cancel();
        worker.await?;
        Ok(())
    }

    #[tokio::test]
    async fn timed_out_snapshot_recovers_on_a_live_subscription() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/api/websocket", listener.local_addr()?);
        let cancel = CancellationToken::new();
        let _cancel_on_return = cancel.clone().drop_guard();
        let states = Arc::new(CurrentStates::default());
        let (tx, mut rx) = mpsc::channel(10);
        let request_timeout = Duration::from_secs(1);
        let worker = tokio::spawn({
            let cancel = cancel.clone();
            let states = states.clone();
            async move {
                let (mut socket, _) = connect_async(url).await?;
                run_connection(
                    &mut socket,
                    "test-token",
                    &cancel,
                    &tx,
                    &states,
                    ConnectionTiming {
                        request_timeout,
                        ping_interval: Duration::from_millis(100),
                    },
                )
                .await
            }
        });

        timeout(Duration::from_secs(8), async {
            let mut socket = subscribe(&listener).await?;
            allow_subscription(&mut socket).await?;
            let first_expiry = Instant::now() + request_timeout;
            send(&mut socket, json!({
                "type": "event", "id": SUBSCRIBE_ID, "event": {
                    "event_type": "state_changed",
                    "data": {"entity_id": "light.hall",
                        "new_state": {"state": "on", "last_updated": "2026-12-10T02:05:01+00:00"}}
                }
            })).await?;
            assert_eq!(rx.recv().await.context("Missing light event")?.new_state, "on");
            let mut saw_ping_in_backoff = false;
            let mut last_id = SNAPSHOT_ID;
            let mut retried = false;
            loop {
                let request = receive(&mut socket).await?;
                let id = request["id"].as_u64().context("Missing request ID")?;
                assert!(id > last_id);
                last_id = id;
                match request["type"].as_str() {
                    Some("ping") => {
                        saw_ping_in_backoff |= !retried && Instant::now() >= first_expiry;
                        send(&mut socket, json!({"id": id, "type": "pong"})).await?;
                    }
                    Some("get_states") if !retried => {
                        retried = true;
                        send_snapshot(&mut socket, json!([{"entity_id": "light.late", "state": "off"}]))
                            .await?;
                        send(&mut socket, json!({
                            "type": "result", "id": id, "success": true, "result": {}
                        })).await?;
                        send(&mut socket, json!({
                            "type": "event", "id": SUBSCRIBE_ID, "event": {
                                "event_type": "state_changed", "time_fired": "2026-12-10T02:05:01+00:00",
                                "data": {"entity_id": "sensor.removed", "new_state": null}
                            }
                        })).await?;
                        assert_eq!(rx.recv().await.context("Missing removal event")?.entity_id, "sensor.removed");
                        assert!(!states.read().await.fresh);
                    }
                    Some("get_states") => {
                        send(&mut socket, json!({
                            "type": "result", "id": id, "success": true, "result": [
                                {"entity_id": "light.hall", "state": "off", "last_updated": "2026-12-10T02:05:01+00:00"},
                                {"entity_id": "sensor.removed", "state": "ok", "last_updated": "2026-12-10T02:05:00+00:00"},
                                {"entity_id": "binary_sensor.door", "state": "on"}
                            ]
                        })).await?;
                        break;
                    }
                    _ => bail!("Unexpected HA request {request}"),
                }
            }
            assert!(saw_ping_in_backoff);
            wait_until_fresh(&states, true).await;
            {
                let view = states.read().await;
                assert_eq!(view.by_entity["light.hall"].state, "on");
                assert_eq!(view.by_entity["binary_sensor.door"].state, "on");
                assert!(!view.by_entity.contains_key("sensor.removed"));
                assert!(!view.by_entity.contains_key("light.late"));
            }
            assert_eq!(rx.try_recv().unwrap_err(), mpsc::error::TryRecvError::Empty);
            cancel.cancel();
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        worker.await??;
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_merges_snapshot_and_live_events_without_replaying_the_snapshot() -> Result<()>
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let cancel = CancellationToken::new();
        let _cancel_on_return = cancel.clone().drop_guard();
        let states = Arc::new(CurrentStates::default());
        let (tx, mut rx) = mpsc::channel(10);
        let worker = spawn_event_listener(
            format!("http://{}", listener.local_addr()?),
            "test-token".into(),
            cancel.clone(),
            tx,
            states.clone(),
        );
        timeout(Duration::from_secs(8), async {
            let mut socket = subscribe(&listener).await?;
            allow_subscription(&mut socket).await?;
            send(&mut socket, json!({
                "type": "event", "id": SUBSCRIBE_ID, "event": {
                    "event_type": "state_changed",
                    "data": {"entity_id": "light.hall", "old_state": {"state": "off"},
                        "new_state": {"state": "on", "last_updated": "2026-12-10T02:05:01+00:00"}}
                }
            })).await?;
            send(&mut socket, json!({
                "type": "event", "id": SUBSCRIBE_ID, "event": {
                    "event_type": "state_changed", "time_fired": "2026-12-10T02:05:01+00:00",
                    "data": {"entity_id": "sensor.removed", "old_state": {"state": "ok"}, "new_state": null}
                }
            })).await?;
            send_snapshot(&mut socket, json!([
                {"entity_id": "light.hall", "state": "off", "last_updated": "2026-12-10T02:05:00+00:00"},
                {"entity_id": "sensor.removed", "state": "ok", "last_updated": "2026-12-10T02:05:00+00:00"},
                {"entity_id": "binary_sensor.door", "state": "off", "last_updated": "2026-12-10T02:05:00+00:00"}
            ])).await?;
            wait_until_fresh(&states, true).await;
            {
                let view = states.read().await;
                assert_eq!(view.by_entity["light.hall"].state, "on");
                assert_eq!(view.by_entity["binary_sensor.door"].state, "off");
                assert!(!view.by_entity.contains_key("sensor.removed"));
            }
            assert_eq!(rx.recv().await.context("Missing light event")?.entity_id, "light.hall");
            assert_eq!(rx.recv().await.context("Missing removal event")?.entity_id, "sensor.removed");
            assert_eq!(rx.try_recv().unwrap_err(), mpsc::error::TryRecvError::Empty);

            socket.close(None).await?;
            wait_until_fresh(&states, false).await;
            assert!(states.read().await.last_snapshot_at.is_some());
            let mut socket = subscribe(&listener).await?;
            allow_subscription(&mut socket).await?;
            send_snapshot(&mut socket, json!([
                {"entity_id": "binary_sensor.door", "state": "on", "last_updated": "2026-12-10T02:06:00+00:00"}
            ])).await?;
            wait_until_fresh(&states, true).await;
            let view = states.read().await;
            assert_eq!(view.by_entity["binary_sensor.door"].state, "on");
            assert_eq!(rx.try_recv().unwrap_err(), mpsc::error::TryRecvError::Empty);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        cancel.cancel();
        worker.await?;
        assert!(!states.read().await.fresh);
        Ok(())
    }

    #[tokio::test]
    async fn full_input_preserves_all_transitions_in_order() {
        let (tx, mut rx) = mpsc::channel(100);
        let cancel = CancellationToken::new();
        let sender = tokio::spawn(async move {
            for index in 0..1000 {
                assert!(
                    forward_event(
                        &tx,
                        super::super::models::NotifyEvent {
                            new_state: index.to_string(),
                            ..Default::default()
                        },
                        &cancel
                    )
                    .await
                );
            }
        });
        for index in 0..1000 {
            assert_eq!(rx.recv().await.unwrap().new_state, index.to_string());
        }
        sender.await.unwrap();
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn attributes_do_not_delay_the_next_visible_state_behind_a_full_queue() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let cancel = CancellationToken::new();
        let _cancel_on_return = cancel.clone().drop_guard();
        let states = Arc::new(CurrentStates::default());
        let (tx, mut rx) = mpsc::channel(1);
        let worker = spawn_event_listener(
            format!("http://{}", listener.local_addr()?),
            "test-token".into(),
            cancel.clone(),
            tx,
            states.clone(),
        );

        timeout(Duration::from_secs(5), async {
            let mut socket = subscribe(&listener).await?;
            allow_subscription(&mut socket).await?;
            send_snapshot(
                &mut socket,
                json!([{"entity_id":"binary_sensor.door","state":"off"}]),
            )
            .await?;
            wait_until_fresh(&states, true).await;
            let change = |old, new, class| {
                json!({
                    "type": "event", "id": SUBSCRIBE_ID, "event": {
                        "event_type": "state_changed",
                        "data": {"entity_id": "binary_sensor.door", "old_state": {"state": old},
                            "new_state": {"state": new, "attributes": {"device_class": class}}}
                    }
                })
            };
            send(&mut socket, change("off", "on", "door")).await?;
            while rx.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            send(&mut socket, change("on", "on", "garage_door")).await?;
            send(&mut socket, change("on", "on", "window")).await?;
            timeout(Duration::from_secs(1), async {
                while states.read().await.by_entity["binary_sensor.door"]
                    .device_class
                    .as_deref()
                    != Some("window")
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("The full event queue blocked attribute updates in the live cache")?;
            send(&mut socket, change("on", "off", "window")).await?;
            timeout(Duration::from_secs(1), async {
                while states.read().await.by_entity["binary_sensor.door"].state != "off" {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("The next transition did not reach the live cache")?;

            assert_eq!(rx.len(), 1);
            assert_eq!(
                rx.recv()
                    .await
                    .context("Missing first transition")?
                    .new_state,
                "on"
            );
            assert_eq!(
                rx.recv()
                    .await
                    .context("Missing second transition")?
                    .new_state,
                "off"
            );
            assert!(rx.try_recv().is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        cancel.cancel();
        worker.await?;
        Ok(())
    }

    #[tokio::test]
    async fn backpressure_send_can_be_cancelled_and_closed() {
        let (tx, rx) = mpsc::channel(1);
        tx.send(Default::default()).await.unwrap();
        let cancel = CancellationToken::new();
        let pending = forward_event(&tx, Default::default(), &cancel);
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        cancel.cancel();
        assert!(!pending.await);
        drop(rx);
        assert!(!forward_event(&tx, Default::default(), &CancellationToken::new()).await);
    }

    #[tokio::test]
    async fn backpressure_preserves_original_received_time() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Default::default()).await.unwrap();
        let cancel = CancellationToken::new();
        let received_at = chrono::Utc::now() - chrono::Duration::seconds(30);
        let event = crate::ha::NotifyEvent {
            entity_id: "binary_sensor.door".into(),
            old_state: "off".into(),
            new_state: "on".into(),
            received_at,
            ..Default::default()
        };
        let pending = forward_event(&tx, event, &cancel);
        tokio::pin!(pending);
        assert!(futures_util::poll!(pending.as_mut()).is_pending());
        rx.recv().await.unwrap();
        assert!(pending.await);
        let forwarded = rx.recv().await.unwrap();
        assert_eq!(forwarded.received_at, received_at);
        assert_eq!(forwarded.entity_id, "binary_sensor.door");
        assert_eq!(forwarded.new_state, "on");
    }
}
