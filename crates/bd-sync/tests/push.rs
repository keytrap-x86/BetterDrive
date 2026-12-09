//! Integration tests for the Microsoft Graph Socket.IO push-notification watcher
//! using a local loopback WebSocket + Engine.IO v4 / Socket.IO v4 test server.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use bd_graph::{PushSubscriptionSource, Result as GraphResult, SocketIoSubscription};
use bd_sync::push::{PushConfig, PushWatcher, WaitOutcome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Computes `Sec-WebSocket-Accept` for the test server.
fn test_ws_accept(key: &str) -> String {
    // Minimal SHA-1 using the same RFC 6455 GUID.
    const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = Vec::with_capacity(key.len() + GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(GUID);

    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    input.push(0x80);
    while (input.len() % 64) != 56 {
        input.push(0);
    }
    input.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in input.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut digest = [0u8; 20];
    digest[0..4].copy_from_slice(&h0.to_be_bytes());
    digest[4..8].copy_from_slice(&h1.to_be_bytes());
    digest[8..12].copy_from_slice(&h2.to_be_bytes());
    digest[12..16].copy_from_slice(&h3.to_be_bytes());
    digest[16..20].copy_from_slice(&h4.to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

async fn write_server_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push(0x81); // FIN + text
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    let _ = stream.write_all(&frame).await;
    let _ = stream.flush().await;
}

async fn read_client_text(stream: &mut TcpStream) -> Option<String> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.ok()?;
    let opcode = head[0] & 0x0F;
    if opcode == 0x8 {
        return None;
    }
    let masked = (head[1] & 0x80) != 0;
    let len7 = head[1] & 0x7F;
    let len = match len7 {
        0..=125 => len7 as usize,
        126 => {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).await.ok()?;
            u16::from_be_bytes(b) as usize
        }
        _ => return None,
    };
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).await.ok()?;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    String::from_utf8(payload).ok()
}

async fn accept_ws(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.unwrap();
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let req = String::from_utf8_lossy(&buf);
    let key = req
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("sec-websocket-key").then(|| v.trim().to_owned())
        })
        .unwrap();
    let accept = test_ws_accept(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(resp.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

struct MockPushSource {
    url: String,
    expiration: Mutex<Option<String>>,
    calls: AtomicUsize,
    throttle: Mutex<Option<Duration>>,
}

impl MockPushSource {
    fn new(url: String, expiration: Option<String>) -> Self {
        Self {
            url,
            expiration: Mutex::new(expiration),
            calls: AtomicUsize::new(0),
            throttle: Mutex::new(None),
        }
    }
}

#[async_trait]
impl PushSubscriptionSource for MockPushSource {
    async fn socket_io_subscription(&self) -> GraphResult<Option<SocketIoSubscription>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let exp = self.expiration.lock().unwrap().clone();
        Ok(Some(SocketIoSubscription {
            id: Some("sub-test".into()),
            notification_url: self.url.clone(),
            expiration_date_time: exp,
        }))
    }

    fn throttle_remaining(&self) -> Option<Duration> {
        *self.throttle.lock().unwrap()
    }
}

fn fast_config() -> PushConfig {
    PushConfig {
        debounce: Duration::from_millis(80),
        max_debounce: Duration::from_millis(250),
        initial_backoff: Duration::from_millis(60),
        max_backoff: Duration::from_millis(200),
        renew_before_expiry: Duration::from_secs(300),
        connect_timeout: Duration::from_secs(5),
        liveness_grace: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn debounces_burst_notifications_into_single_wakeup_and_handles_ping_pong() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (pong_tx, mut pong_rx) = mpsc::channel::<String>(4);

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        write_server_text(&mut ws, r#"0{"sid":"s1","pingInterval":25000,"pingTimeout":20000}"#).await;
        let connect = read_client_text(&mut ws).await.unwrap();
        assert_eq!(connect, "40/cb,");
        write_server_text(&mut ws, r#"40/cb,{"sid":"s1"}"#).await;

        // Verify Engine.IO ping -> pong.
        write_server_text(&mut ws, "2probe").await;
        let pong = read_client_text(&mut ws).await.unwrap();
        let _ = pong_tx.send(pong).await;

        // Send a rapid burst of 8 notification frames within ~20 ms.
        for i in 0..8 {
            write_server_text(
                &mut ws,
                &format!(r#"42/cb,["notification",{{"seq":{i}}}]"#),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        // Keep connection open until test finishes.
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let source = Arc::new(MockPushSource::new(
        format!("http://{addr}/cb?snthgk=tok"),
        None,
    ));
    let handle = PushWatcher::spawn(source, Arc::new(|| false), fast_config());

    // Wait for Engine.IO pong verification.
    let pong = tokio::time::timeout(Duration::from_secs(2), pong_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pong, "3probe");
    assert!(handle.is_connected());

    // Burst should coalesce into a single Push wake-up.
    let first = tokio::time::timeout(
        Duration::from_secs(2),
        handle.wait_for_sync(Duration::from_secs(60), Duration::from_secs(10)),
    )
    .await
    .unwrap();
    assert_eq!(first, WaitOutcome::Push);

    // No second wake-up should fire for the same burst.
    let second = tokio::time::timeout(Duration::from_millis(200), handle.notified()).await;
    assert!(second.is_err(), "burst of 8 notifications must coalesce into 1 wake-up");

    handle.stop();
    server.abort();
}

#[tokio::test]
async fn disconnect_transitions_to_fallback_poll_and_reconnect_restores_push() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (drop_tx, mut drop_rx) = mpsc::channel::<()>(1);
    let (allow_reconnect_tx, mut allow_reconnect_rx) = mpsc::channel::<()>(1);

    let server = tokio::spawn(async move {
        // First connection: establish, then drop when signaled.
        let mut ws1 = accept_ws(&listener).await;
        write_server_text(&mut ws1, r#"0{"sid":"s1","pingInterval":25000,"pingTimeout":20000}"#).await;
        let _ = read_client_text(&mut ws1).await;
        write_server_text(&mut ws1, "40").await;
        let _ = drop_rx.recv().await;
        drop(ws1);

        // Hold off accepting the reconnect until the test verifies fallback polling.
        let _ = allow_reconnect_rx.recv().await;
        let mut ws2 = accept_ws(&listener).await;
        write_server_text(&mut ws2, r#"0{"sid":"s2","pingInterval":25000,"pingTimeout":20000}"#).await;
        let _ = read_client_text(&mut ws2).await;
        write_server_text(&mut ws2, "40").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let source = Arc::new(MockPushSource::new(
        format!("ws://{addr}/socket.io/?EIO=4&transport=websocket"),
        None,
    ));
    let handle = PushWatcher::spawn(source, Arc::new(|| false), fast_config());

    // Wait until connected.
    let mut health = handle.subscribe_health();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !*health.borrow_and_update() {
            health.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(handle.is_connected());

    // Start waiting with a long connected poll (10s) and short fallback poll (120ms),
    // then drop the connection mid-wait to verify immediate fallback transition.
    let wait_handle = handle.clone();
    let waiter = tokio::spawn(async move {
        wait_handle
            .wait_for_sync(Duration::from_secs(10), Duration::from_millis(120))
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = drop_tx.send(()).await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("mid-wait disconnect must switch to short fallback poll")
        .unwrap();
    assert_eq!(outcome, WaitOutcome::Poll);
    assert!(!handle.is_connected());

    // Now allow reconnect and verify health returns to connected + catch-up Push wake-up.
    let _ = allow_reconnect_tx.send(()).await;
    let catchup = tokio::time::timeout(
        Duration::from_secs(2),
        handle.wait_for_sync(Duration::from_secs(10), Duration::from_secs(5)),
    )
    .await
    .unwrap();
    assert_eq!(catchup, WaitOutcome::Push);
    assert!(handle.is_connected());

    handle.stop();
    server.abort();
}

#[tokio::test]
async fn renews_subscription_proactively_before_expiry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let mut ws = accept_ws(&listener).await;
            write_server_text(&mut ws, r#"0{"sid":"s","pingInterval":25000,"pingTimeout":20000}"#).await;
            let _ = read_client_text(&mut ws).await;
            write_server_text(&mut ws, "40").await;
            // Read until client closes for proactive renewal.
            let _ = read_client_text(&mut ws).await;
        }
    });

    // Format an expiration ~1 second in the future so renewal fires quickly.
    let exp_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 1;
    let exp_iso = format_unix_rfc3339(exp_secs);

    let source = Arc::new(MockPushSource::new(
        format!("ws://{addr}/socket.io/?EIO=4&transport=websocket"),
        Some(exp_iso),
    ));
    let handle = PushWatcher::spawn(source.clone(), Arc::new(|| false), fast_config());

    // Wait until a second subscription call has been made for renewal.
    tokio::time::timeout(Duration::from_secs(3), async {
        while source.calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("watcher should proactively renew before expirationDateTime");

    handle.stop();
    server.abort();
}

#[tokio::test]
async fn paused_sync_suppresses_push_wakeups() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let paused = Arc::new(AtomicBool::new(true));

    let source = Arc::new(MockPushSource::new(
        format!("ws://{addr}/socket.io/?EIO=4&transport=websocket"),
        None,
    ));
    let paused_check = paused.clone();
    let handle = PushWatcher::spawn(
        source.clone(),
        Arc::new(move || paused_check.load(Ordering::Relaxed)),
        fast_config(),
    );

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        source.calls.load(Ordering::SeqCst),
        0,
        "paused watcher must not request Graph push subscriptions"
    );
    assert!(!handle.is_connected());

    handle.stop();
}

/// Formats UTC epoch seconds as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`) for tests.
fn format_unix_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = y + i64::from(mo <= 2);
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}
