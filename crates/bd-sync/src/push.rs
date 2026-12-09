//! Direct Microsoft Graph Socket.IO push-notification watcher with fallback polling.
//!
//! Notifications are treated strictly as wake-up hints: the engine always runs
//! `observe_remote` delta pagination as the sole source of truth so missed frames
//! never corrupt local state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bd_graph::PushSubscriptionSource;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;
use url::Url;

use crate::ws::{WsFrame, WsStream};

/// Safety poll interval while the Socket.IO stream is connected and healthy.
pub const SAFETY_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Fallback poll interval whenever the Socket.IO stream is disconnected.
pub const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Returns the appropriate background poll interval for the current push stream state.
pub fn poll_interval(push_connected: bool) -> Duration {
    if push_connected {
        SAFETY_POLL_INTERVAL
    } else {
        FALLBACK_POLL_INTERVAL
    }
}

/// Configuration for [`PushWatcher`].
#[derive(Debug, Clone)]
pub struct PushConfig {
    /// Debounce window coalescing rapid bursts of Socket.IO notification frames.
    pub debounce: Duration,
    /// Upper bound on coalescing delay during continuous notification bursts.
    pub max_debounce: Duration,
    /// Initial reconnect backoff on disconnect/error.
    pub initial_backoff: Duration,
    /// Maximum reconnect backoff cap.
    pub max_backoff: Duration,
    /// Proactive renewal lead time before `expirationDateTime`.
    pub renew_before_expiry: Duration,
    /// TCP + TLS + WebSocket upgrade connect timeout.
    pub connect_timeout: Duration,
    /// Extra liveness grace added to `pingInterval + pingTimeout`.
    pub liveness_grace: Duration,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(300),
            max_debounce: Duration::from_millis(1_000),
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
            renew_before_expiry: Duration::from_secs(5 * 60),
            connect_timeout: Duration::from_secs(20),
            liveness_grace: Duration::from_secs(15),
        }
    }
}

/// Outcome of [`PushHandle::wait_for_sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// A debounced Socket.IO push notification (or reconnect catch-up) arrived.
    Push,
    /// The adaptive safety/fallback poll timer elapsed.
    Poll,
    /// The watcher was stopped.
    Stopped,
}

/// Parsed Engine.IO v4 / Socket.IO v4 packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineIoPacket {
    Open {
        ping_interval_ms: u64,
        ping_timeout_ms: u64,
    },
    Close,
    Ping(String),
    Pong(String),
    Message(SocketIoPacket),
    Noop,
    Other(String),
}

/// Parsed Socket.IO packet inside an Engine.IO Message (`4...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketIoPacket {
    Connect { namespace: String },
    Disconnect { namespace: String },
    Event { namespace: String, name: String },
    ConnectError { namespace: String, detail: String },
    Other(String),
}

/// Target WebSocket URL and optional Socket.IO namespace derived from Graph's `notificationUrl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketIoTarget {
    pub ws_url: String,
    pub namespace: Option<String>,
}

/// Converts a Microsoft Graph `notificationUrl` into an Engine.IO v4 WebSocket URL
/// and optional Socket.IO namespace.
pub fn build_socket_io_ws_url(notification_url: &str) -> Result<SocketIoTarget, String> {
    let mut url = Url::parse(notification_url).map_err(|e| format!("invalid notificationUrl: {e}"))?;
    let ws_scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => return Err(format!("unsupported scheme: {other}")),
    };
    url.set_scheme(ws_scheme)
        .map_err(|_| "failed to set websocket scheme".to_owned())?;

    let orig_path = url.path().to_owned();
    let namespace = if orig_path.contains("/socket.io") {
        None
    } else {
        url.set_path("/socket.io/");
        let trimmed = orig_path.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "/" {
            None
        } else {
            Some(trimmed.to_owned())
        }
    };

    let has_eio = url.query_pairs().any(|(k, _)| k.eq_ignore_ascii_case("EIO"));
    let has_transport = url
        .query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("transport"));
    {
        let mut pairs = url.query_pairs_mut();
        if !has_eio {
            pairs.append_pair("EIO", "4");
        }
        if !has_transport {
            pairs.append_pair("transport", "websocket");
        }
    }

    Ok(SocketIoTarget {
        ws_url: url.to_string(),
        namespace,
    })
}

/// Formats the Socket.IO CONNECT packet (`40` or `40/namespace,`).
pub fn socket_io_connect_packet(namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) if !ns.is_empty() && ns != "/" => format!("40{ns},"),
        _ => "40".to_owned(),
    }
}

/// Parses an Engine.IO v4 / Socket.IO v4 text frame.
pub fn parse_engine_io_packet(frame: &str) -> Option<EngineIoPacket> {
    let mut chars = frame.chars();
    let kind = chars.next()?;
    let rest = chars.as_str();
    match kind {
        '0' => {
            let v: serde_json::Value = serde_json::from_str(rest).ok()?;
            let ping_interval_ms = v["pingInterval"].as_u64().unwrap_or(25_000).max(1_000);
            let ping_timeout_ms = v["pingTimeout"].as_u64().unwrap_or(20_000).max(1_000);
            Some(EngineIoPacket::Open {
                ping_interval_ms,
                ping_timeout_ms,
            })
        }
        '1' => Some(EngineIoPacket::Close),
        '2' => Some(EngineIoPacket::Ping(rest.to_owned())),
        '3' => Some(EngineIoPacket::Pong(rest.to_owned())),
        '4' => Some(EngineIoPacket::Message(parse_socket_io_packet(rest))),
        '6' => Some(EngineIoPacket::Noop),
        _ => Some(EngineIoPacket::Other(frame.to_owned())),
    }
}

fn parse_socket_io_packet(payload: &str) -> SocketIoPacket {
    let mut chars = payload.chars();
    let Some(kind) = chars.next() else {
        return SocketIoPacket::Other(String::new());
    };
    let rest = chars.as_str();
    let (namespace, body) = split_namespace(rest);
    match kind {
        '0' => SocketIoPacket::Connect { namespace },
        '1' => SocketIoPacket::Disconnect { namespace },
        '2' => {
            // Optional numeric ack id before '['.
            let json_start = body.find('[');
            if let Some(idx) = json_start {
                if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str(&body[idx..]) {
                    if let Some(name) = arr.first().and_then(|v| v.as_str()) {
                        return SocketIoPacket::Event {
                            namespace,
                            name: name.to_owned(),
                        };
                    }
                }
            }
            SocketIoPacket::Other(payload.to_owned())
        }
        '4' => SocketIoPacket::ConnectError {
            namespace,
            detail: body.to_owned(),
        },
        _ => SocketIoPacket::Other(payload.to_owned()),
    }
}

fn split_namespace(rest: &str) -> (String, &str) {
    if rest.starts_with('/') {
        if let Some((ns, after)) = rest.split_once(',') {
            return (ns.to_owned(), after);
        }
        return (rest.to_owned(), "");
    }
    ("/".to_owned(), rest)
}

/// Returns `true` if a Socket.IO event name represents a remote change notification.
pub fn is_change_notification_event(event_name: &str) -> bool {
    event_name.eq_ignore_ascii_case("notification")
        || event_name.eq_ignore_ascii_case("change")
        || event_name.eq_ignore_ascii_case("update")
}

/// Parses an RFC 3339 UTC timestamp (e.g. `2026-12-09T12:34:56.789Z` or `+00:00`)
/// into Unix epoch seconds.
pub fn parse_rfc3339_utc(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (date_part, rest) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time_with_frac, tz_offset_secs): (&str, i64) = if let Some(t) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (t, 0)
    } else {
        let pos = rest.rfind(['+', '-'])?;
        let (t, tz) = rest.split_at(pos);
        let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
        let (hh, mm) = tz[1..].split_once(':')?;
        let offset = sign * (hh.parse::<i64>().ok()? * 3600 + mm.parse::<i64>().ok()? * 60);
        (t, offset)
    };

    let time_part = time_with_frac.split('.').next()?;
    let mut t = time_part.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }

    // Howard Hinnant's civil-to-days algorithm.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let epoch = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    u64::try_from(epoch).ok()
}

/// Computes when to proactively renew a subscription before `expirationDateTime`.
pub fn renewal_delay(expiration_date_time: Option<&str>, lead_time: Duration) -> Option<Duration> {
    let expiry_epoch = parse_rfc3339_utc(expiration_date_time?)?;
    let now_epoch = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let remaining = expiry_epoch.saturating_sub(now_epoch);
    if remaining == 0 {
        return Some(Duration::from_secs(1));
    }
    let remaining_dur = Duration::from_secs(remaining);
    if remaining_dur > lead_time {
        Some(remaining_dur - lead_time)
    } else {
        // Short-lived subscription (e.g. in tests): renew at 80% of remaining lifetime.
        Some(Duration::from_millis((remaining_dur.as_millis() as u64 * 4 / 5).max(50)))
    }
}

/// Adds ±20% jitter so reconnect storms never synchronize.
fn jittered(base: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let pct = 80 + (nanos % 41) as u64;
    Duration::from_millis((base.as_millis() as u64).saturating_mul(pct) / 100)
        .max(Duration::from_millis(50))
}

/// Handle to a running [`PushWatcher`].
#[derive(Clone)]
pub struct PushHandle {
    connected: Arc<AtomicBool>,
    connected_rx: watch::Receiver<bool>,
    wake: Arc<Notify>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
}

impl PushHandle {
    /// Returns `true` when the Socket.IO stream is currently connected and healthy.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Returns a `watch::Receiver<bool>` that notifies on connected/disconnected transitions.
    pub fn subscribe_health(&self) -> watch::Receiver<bool> {
        self.connected_rx.clone()
    }

    /// Waits for the next debounced push notification wake-up.
    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// Manually wakes any waiter (e.g. when sync is resumed from pause).
    pub fn nudge(&self) {
        self.wake.notify_one();
    }

    /// Waits until either:
    /// - a debounced push notification arrives (`WaitOutcome::Push`),
    /// - the adaptive poll interval elapses (`WaitOutcome::Poll`, 60s connected / 10s disconnected),
    ///   switching immediately to `poll_when_disconnected` if the stream drops mid-wait, or
    /// - the watcher is stopped (`WaitOutcome::Stopped`).
    pub async fn wait_for_sync(
        &self,
        poll_when_connected: Duration,
        poll_when_disconnected: Duration,
    ) -> WaitOutcome {
        if self.stopped.load(Ordering::Relaxed) {
            return WaitOutcome::Stopped;
        }
        let start = Instant::now();
        let mut health_rx = self.connected_rx.clone();
        let mut deadline = start
            + if *health_rx.borrow_and_update() {
                poll_when_connected
            } else {
                poll_when_disconnected
            };
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);

        loop {
            tokio::select! {
                _ = self.stop.notified() => return WaitOutcome::Stopped,
                _ = self.wake.notified() => return WaitOutcome::Push,
                _ = &mut sleep => return WaitOutcome::Poll,
                res = health_rx.changed() => {
                    if res.is_err() {
                        return WaitOutcome::Stopped;
                    }
                    let connected = *health_rx.borrow();
                    let next_deadline = if connected {
                        start + poll_when_connected
                    } else {
                        // Drop immediately to the shorter fallback interval if disconnected mid-wait.
                        let fallback_at = Instant::now() + poll_when_disconnected;
                        deadline.min(fallback_at)
                    };
                    if next_deadline != deadline {
                        deadline = next_deadline;
                        sleep.as_mut().reset(deadline);
                    }
                }
            }
        }
    }

    /// Signals the background watcher task to stop cleanly.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.connected.store(false, Ordering::Relaxed);
        self.stop.notify_waiters();
    }
}

/// Async Microsoft Graph Socket.IO push-notification watcher.
pub struct PushWatcher;

impl PushWatcher {
    /// Spawns a background push-notification watcher on the current Tokio runtime.
    pub fn spawn(
        source: Arc<dyn PushSubscriptionSource>,
        is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
        config: PushConfig,
    ) -> PushHandle {
        let connected = Arc::new(AtomicBool::new(false));
        let (connected_tx, connected_rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));

        let handle = PushHandle {
            connected: connected.clone(),
            connected_rx,
            wake: wake.clone(),
            stop: stop.clone(),
            stopped: stopped.clone(),
        };

        tokio::spawn(run_watcher(
            source,
            is_paused,
            config,
            connected,
            connected_tx,
            wake,
            stop,
            stopped,
        ));

        handle
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_watcher(
    source: Arc<dyn PushSubscriptionSource>,
    is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    config: PushConfig,
    connected: Arc<AtomicBool>,
    connected_tx: watch::Sender<bool>,
    wake: Arc<Notify>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
) {
    let set_connected = |state: bool| {
        let prev = connected.swap(state, Ordering::Relaxed);
        if prev != state {
            let _ = connected_tx.send(state);
        }
    };

    let mut backoff = config.initial_backoff;
    let mut ever_connected = false;
    let mut needs_catchup = false;

    while !stopped.load(Ordering::Relaxed) {
        if is_paused() {
            set_connected(false);
            tokio::select! {
                _ = stop.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
            }
        }

        if let Some(wait) = source.throttle_remaining() {
            set_connected(false);
            tracing::debug!(wait_ms = wait.as_millis() as u64, "push watcher waiting for Graph Retry-After");
            tokio::select! {
                _ = stop.notified() => break,
                _ = tokio::time::sleep(wait) => continue,
            }
        }

        let sub = tokio::select! {
            _ = stop.notified() => break,
            res = source.socket_io_subscription() => res,
        };

        let sub = match sub {
            Ok(Some(s)) => s,
            Ok(None) => {
                // Push notifications unsupported by this source (e.g. FakeDrive / MemoryDrive).
                set_connected(false);
                break;
            }
            Err(e) => {
                set_connected(false);
                tracing::warn!(error = %e, backoff_ms = backoff.as_millis() as u64, "push subscription request failed; falling back to polling");
                let delay = jittered(backoff);
                backoff = (backoff * 2).min(config.max_backoff);
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };

        let target = match build_socket_io_ws_url(&sub.notification_url) {
            Ok(t) => t,
            Err(e) => {
                set_connected(false);
                tracing::warn!(error = %e, "invalid Graph Socket.IO notificationUrl; falling back to polling");
                let delay = jittered(backoff);
                backoff = (backoff * 2).min(config.max_backoff);
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };

        let ws = tokio::select! {
            _ = stop.notified() => break,
            res = WsStream::connect(&target.ws_url, config.connect_timeout) => res,
        };

        let mut ws = match ws {
            Ok(stream) => stream,
            Err(e) => {
                set_connected(false);
                tracing::warn!(error = %e, backoff_ms = backoff.as_millis() as u64, "Socket.IO WebSocket connect failed; falling back to polling");
                let delay = jittered(backoff);
                backoff = (backoff * 2).min(config.max_backoff);
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };

        let renew_at = renewal_delay(
            sub.expiration_date_time.as_deref(),
            config.renew_before_expiry,
        )
        .map(|d| Instant::now() + d);

        let session = run_session(
            &mut ws,
            target.namespace.as_deref(),
            &source,
            &is_paused,
            &config,
            renew_at,
            &wake,
            &stop,
            &|| {
                set_connected(true);
            },
            &mut ever_connected,
            &mut needs_catchup,
        )
        .await;

        match session {
            SessionEnd::Stopped => {
                set_connected(false);
                let _ = ws.send_close().await;
                break;
            }
            SessionEnd::Renew => {
                // Proactive renewal before expiry: reconnect immediately without backoff,
                // and trigger one catch-up wake-up after re-handshaking so nothing is dropped.
                tracing::info!("proactively renewing Graph Socket.IO push subscription");
                let _ = ws.send_close().await;
                backoff = config.initial_backoff;
                needs_catchup = true;
            }
            SessionEnd::Disconnected(reason) => {
                set_connected(false);
                needs_catchup = ever_connected;
                tracing::warn!(
                    reason = %reason,
                    backoff_ms = backoff.as_millis() as u64,
                    "Graph Socket.IO stream disconnected; falling back to polling"
                );
                let delay = jittered(backoff);
                backoff = (backoff * 2).min(config.max_backoff);
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }

    set_connected(false);
}

enum SessionEnd {
    Stopped,
    Renew,
    Disconnected(String),
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    ws: &mut WsStream,
    namespace: Option<&str>,
    source: &Arc<dyn PushSubscriptionSource>,
    is_paused: &Arc<dyn Fn() -> bool + Send + Sync>,
    config: &PushConfig,
    renew_at: Option<Instant>,
    wake: &Arc<Notify>,
    stop: &Arc<Notify>,
    on_connected: &(dyn Fn() + Sync),
    ever_connected: &mut bool,
    needs_catchup: &mut bool,
) -> SessionEnd {
    let mut liveness_timeout = Duration::from_secs(60);
    let mut debounce_deadline: Option<Instant> = None;
    let mut burst_started: Option<Instant> = None;
    let mut connected_ack = false;

    loop {
        if is_paused() {
            return SessionEnd::Disconnected("sync paused".into());
        }

        let now = Instant::now();
        let liveness_at = now + liveness_timeout;

        let debounce_fut = async {
            match debounce_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let renew_fut = async {
            match renew_at {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = stop.notified() => return SessionEnd::Stopped,
            _ = renew_fut => return SessionEnd::Renew,
            _ = debounce_fut => {
                debounce_deadline = None;
                burst_started = None;
                if !is_paused() {
                    if let Some(wait) = source.throttle_remaining() {
                        // Respect active Graph Retry-After before waking delta reader.
                        debounce_deadline = Some(Instant::now() + wait);
                    } else {
                        wake.notify_one();
                    }
                }
            }
            _ = tokio::time::sleep_until(liveness_at) => {
                return SessionEnd::Disconnected("liveness timeout (no ping/frame)".into());
            }
            frame = ws.next_frame() => {
                match frame {
                    Ok(WsFrame::Close) => {
                        return SessionEnd::Disconnected("server closed websocket".into());
                    }
                    Ok(WsFrame::Text(text)) => {
                        let Some(packet) = parse_engine_io_packet(&text) else {
                            continue;
                        };
                        match packet {
                            EngineIoPacket::Open { ping_interval_ms, ping_timeout_ms } => {
                                liveness_timeout = Duration::from_millis(
                                    ping_interval_ms.saturating_add(ping_timeout_ms)
                                ) + config.liveness_grace;
                                let connect_pkt = socket_io_connect_packet(namespace);
                                if let Err(e) = ws.send_text(&connect_pkt).await {
                                    return SessionEnd::Disconnected(format!("failed to send Socket.IO connect: {e}"));
                                }
                            }
                            EngineIoPacket::Close => {
                                return SessionEnd::Disconnected("Engine.IO close".into());
                            }
                            EngineIoPacket::Ping(payload) => {
                                let pong = format!("3{payload}");
                                if let Err(e) = ws.send_text(&pong).await {
                                    return SessionEnd::Disconnected(format!("failed to send Engine.IO pong: {e}"));
                                }
                            }
                            EngineIoPacket::Pong(_) | EngineIoPacket::Noop | EngineIoPacket::Other(_) => {}
                            EngineIoPacket::Message(sio) => match sio {
                                SocketIoPacket::Connect { .. } => {
                                    if !connected_ack {
                                        connected_ack = true;
                                        on_connected();
                                        let catchup = *needs_catchup;
                                        *ever_connected = true;
                                        *needs_catchup = false;
                                        if catchup && !is_paused() && source.throttle_remaining().is_none() {
                                            wake.notify_one();
                                        }
                                    }
                                }
                                SocketIoPacket::Disconnect { .. } => {
                                    return SessionEnd::Disconnected("Socket.IO disconnect".into());
                                }
                                SocketIoPacket::ConnectError { detail, .. } => {
                                    return SessionEnd::Disconnected(format!("Socket.IO connect error: {detail}"));
                                }
                                SocketIoPacket::Event { name, .. } => {
                                    if is_change_notification_event(&name) && !is_paused() {
                                        let now = Instant::now();
                                        let started = *burst_started.get_or_insert(now);
                                        let capped = started + config.max_debounce;
                                        let next = (now + config.debounce).min(capped);
                                        debounce_deadline = Some(next);
                                    }
                                }
                                SocketIoPacket::Other(_) => {}
                            },
                        }
                    }
                    Err(e) => {
                        return SessionEnd::Disconnected(e.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_socket_io_ws_url_for_graph_notification_urls() {
        let t = build_socket_io_ws_url("https://f3hb0mpua.svc.ms/zbaehwg/callback?snthgk=abc123").unwrap();
        assert_eq!(
            t.ws_url,
            "wss://f3hb0mpua.svc.ms/socket.io/?snthgk=abc123&EIO=4&transport=websocket"
        );
        assert_eq!(t.namespace.as_deref(), Some("/zbaehwg/callback"));
        assert_eq!(
            socket_io_connect_packet(t.namespace.as_deref()),
            "40/zbaehwg/callback,"
        );

        let direct = build_socket_io_ws_url("ws://127.0.0.1:9000/socket.io/?EIO=4&transport=websocket").unwrap();
        assert_eq!(
            direct.ws_url,
            "ws://127.0.0.1:9000/socket.io/?EIO=4&transport=websocket"
        );
        assert_eq!(direct.namespace, None);
        assert_eq!(socket_io_connect_packet(direct.namespace.as_deref()), "40");
    }

    #[test]
    fn parses_engine_io_and_socket_io_packets() {
        assert_eq!(
            parse_engine_io_packet(r#"0{"sid":"abc","pingInterval":25000,"pingTimeout":20000}"#),
            Some(EngineIoPacket::Open {
                ping_interval_ms: 25_000,
                ping_timeout_ms: 20_000,
            })
        );
        assert_eq!(parse_engine_io_packet("1"), Some(EngineIoPacket::Close));
        assert_eq!(
            parse_engine_io_packet("2probe"),
            Some(EngineIoPacket::Ping("probe".into()))
        );
        assert_eq!(
            parse_engine_io_packet("40"),
            Some(EngineIoPacket::Message(SocketIoPacket::Connect {
                namespace: "/".into()
            }))
        );
        assert_eq!(
            parse_engine_io_packet("40/zbaehwg/callback,{\"sid\":\"1\"}"),
            Some(EngineIoPacket::Message(SocketIoPacket::Connect {
                namespace: "/zbaehwg/callback".into()
            }))
        );
        assert_eq!(
            parse_engine_io_packet(r#"42["notification","{\"subscriptionId\":\"1\"}"]"#),
            Some(EngineIoPacket::Message(SocketIoPacket::Event {
                namespace: "/".into(),
                name: "notification".into(),
            }))
        );
        assert_eq!(
            parse_engine_io_packet(r#"42/zbaehwg/callback,["notification",{"resource":"root"}]"#),
            Some(EngineIoPacket::Message(SocketIoPacket::Event {
                namespace: "/zbaehwg/callback".into(),
                name: "notification".into(),
            }))
        );
        assert_eq!(
            parse_engine_io_packet("41/zbaehwg/callback,"),
            Some(EngineIoPacket::Message(SocketIoPacket::Disconnect {
                namespace: "/zbaehwg/callback".into()
            }))
        );
        assert_eq!(
            parse_engine_io_packet(r#"44{"message":"expired"}"#),
            Some(EngineIoPacket::Message(SocketIoPacket::ConnectError {
                namespace: "/".into(),
                detail: r#"{"message":"expired"}"#.into(),
            }))
        );
        assert!(is_change_notification_event("notification"));
        assert!(!is_change_notification_event("error"));
    }

    #[test]
    fn parses_rfc3339_utc_timestamps() {
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_utc("2026-12-09T12:34:56Z"), Some(1_796_819_696));
        assert_eq!(
            parse_rfc3339_utc("2026-12-09T12:34:56.1234567Z"),
            Some(1_796_819_696)
        );
        assert_eq!(
            parse_rfc3339_utc("2026-12-09T14:34:56+02:00"),
            Some(1_796_819_696)
        );
        assert_eq!(parse_rfc3339_utc("not-a-timestamp"), None);
    }

    #[test]
    fn poll_interval_switches_between_60s_and_10s() {
        assert_eq!(poll_interval(true), Duration::from_secs(60));
        assert_eq!(poll_interval(false), Duration::from_secs(10));
    }
}
