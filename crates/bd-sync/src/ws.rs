//! Minimal RFC 6455 WebSocket client over pure-Rust TLS (`rustls` + `webpki-roots`).
//!
//! Designed for Microsoft Graph's Socket.IO push-notification endpoint with zero
//! heavy framing dependencies so binary size and idle RAM stay minimal.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

/// Maximum incoming WebSocket frame payload size (1 MiB).
const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum HTTP upgrade response header block (16 KiB).
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
/// WebSocket RFC 6455 GUID for `Sec-WebSocket-Accept`.
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("invalid websocket url: {0}")]
    InvalidUrl(String),
    #[error("tls configuration failed: {0}")]
    Tls(String),
    #[error("websocket handshake failed: {0}")]
    Handshake(String),
    #[error("websocket protocol error: {0}")]
    Protocol(String),
    #[error("websocket io error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Text(String),
    Close,
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_flush(cx),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Process-wide shared rustls client config using `webpki-roots` and `ring`.
fn shared_tls_config() -> Result<Arc<rustls::ClientConfig>, WsError> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(cfg) = CONFIG.get() {
        return Ok(cfg.clone());
    }
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| {
            #[allow(deprecated)]
            {
                Arc::new(rustls::crypto::ring::default_provider())
            }
        });
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| WsError::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(cfg)).clone())
}

pub struct WsStream {
    transport: Transport,
    /// Leftover bytes read past the HTTP upgrade header terminator.
    read_buf: Vec<u8>,
    read_pos: usize,
    mask_state: u64,
}

impl WsStream {
    pub async fn connect(raw_url: &str, connect_timeout: Duration) -> Result<Self, WsError> {
        let url = Url::parse(raw_url).map_err(|e| WsError::InvalidUrl(e.to_string()))?;
        let use_tls = match url.scheme() {
            "wss" | "https" => true,
            "ws" | "http" => false,
            other => return Err(WsError::InvalidUrl(format!("unsupported scheme: {other}"))),
        };
        let host = url
            .host_str()
            .ok_or_else(|| WsError::InvalidUrl("missing host".into()))?
            .to_owned();
        let port = url
            .port_or_known_default()
            .unwrap_or(if use_tls { 443 } else { 80 });
        let addr = format!("{host}:{port}");

        let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| WsError::Io(io::Error::new(io::ErrorKind::TimedOut, "connect timeout")))??;
        let _ = tcp.set_nodelay(true);

        let mut transport = if use_tls {
            let cfg = shared_tls_config()?;
            let server_name = ServerName::try_from(host.clone())
                .map_err(|e| WsError::InvalidUrl(e.to_string()))?;
            let connector = TlsConnector::from(cfg);
            let tls = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
                .await
                .map_err(|_| WsError::Io(io::Error::new(io::ErrorKind::TimedOut, "tls handshake timeout")))??;
            Transport::Tls(Box::new(tls))
        } else {
            Transport::Plain(tcp)
        };

        let mut mask_state = initial_seed();
        let key_bytes = next_16_bytes(&mut mask_state);
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);

        let mut target = url.path().to_owned();
        if target.is_empty() {
            target.push('/');
        }
        if let Some(q) = url.query() {
            target.push('?');
            target.push_str(q);
        }
        let host_header = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host,
        };
        let request = format!(
            "GET {target} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             User-Agent: BetterDrive\r\n\r\n"
        );
        tokio::time::timeout(connect_timeout, transport.write_all(request.as_bytes()))
            .await
            .map_err(|_| WsError::Io(io::Error::new(io::ErrorKind::TimedOut, "handshake write timeout")))??;
        transport.flush().await?;

        // Read HTTP 101 response headers.
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = tokio::time::timeout(connect_timeout, transport.read(&mut tmp))
                .await
                .map_err(|_| WsError::Io(io::Error::new(io::ErrorKind::TimedOut, "handshake read timeout")))??;
            if n == 0 {
                return Err(WsError::Handshake("EOF during websocket upgrade".into()));
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            if buf.len() > MAX_HANDSHAKE_BYTES {
                return Err(WsError::Handshake("upgrade response headers too large".into()));
            }
        };

        let header_str = std::str::from_utf8(&buf[..header_end])
            .map_err(|_| WsError::Handshake("non-utf8 upgrade headers".into()))?;
        validate_upgrade_response(header_str, &ws_key)?;

        let leftover = buf[header_end + 4..].to_vec();
        Ok(Self {
            transport,
            read_buf: leftover,
            read_pos: 0,
            mask_state,
        })
    }

    pub async fn send_text(&mut self, text: &str) -> Result<(), WsError> {
        self.write_frame(0x1, text.as_bytes()).await
    }

    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        self.write_frame(0xA, payload).await
    }

    pub async fn send_close(&mut self) -> Result<(), WsError> {
        self.write_frame(0x8, &[]).await
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        let mask = next_mask(&mut self.mask_state);
        let mut header = Vec::with_capacity(14 + payload.len());
        header.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            header.push(b ^ mask[i & 3]);
        }
        self.transport.write_all(&header).await?;
        self.transport.flush().await?;
        Ok(())
    }

    /// Reads the next text or close frame, transparently replying to WebSocket pings
    /// and reassembling fragmented text frames.
    pub async fn next_frame(&mut self) -> Result<WsFrame, WsError> {
        let mut fragmented: Option<Vec<u8>> = None;
        loop {
            let mut head = [0u8; 2];
            self.read_exact(&mut head).await?;
            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0F;
            let masked = (head[1] & 0x80) != 0;
            let len7 = head[1] & 0x7F;
            let payload_len: usize = match len7 {
                0..=125 => len7 as usize,
                126 => {
                    let mut b = [0u8; 2];
                    self.read_exact(&mut b).await?;
                    u16::from_be_bytes(b) as usize
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.read_exact(&mut b).await?;
                    let n = u64::from_be_bytes(b);
                    usize::try_from(n)
                        .map_err(|_| WsError::Protocol("frame length overflow".into()))?
                }
                _ => unreachable!(),
            };
            if payload_len > MAX_FRAME_BYTES {
                return Err(WsError::Protocol(format!(
                    "frame payload {payload_len} exceeds cap {MAX_FRAME_BYTES}"
                )));
            }
            let mask_key = if masked {
                let mut m = [0u8; 4];
                self.read_exact(&mut m).await?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                self.read_exact(&mut payload).await?;
            }
            if let Some(mask) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }
            match opcode {
                0x8 => {
                    let _ = self.send_close().await;
                    return Ok(WsFrame::Close);
                }
                0x9 => {
                    // Ping control frame -> reply with Pong.
                    self.send_pong(&payload).await?;
                }
                0xA => {
                    // Pong -> ignore.
                }
                0x1 => {
                    // Text frame.
                    if fin {
                        let text = String::from_utf8(payload)
                            .map_err(|_| WsError::Protocol("invalid utf-8 in text frame".into()))?;
                        return Ok(WsFrame::Text(text));
                    }
                    fragmented = Some(payload);
                }
                0x0 => {
                    // Continuation frame.
                    let Some(buf) = fragmented.as_mut() else {
                        return Err(WsError::Protocol("unexpected continuation frame".into()));
                    };
                    if buf.len().saturating_add(payload.len()) > MAX_FRAME_BYTES {
                        return Err(WsError::Protocol("fragmented message exceeds cap".into()));
                    }
                    buf.extend_from_slice(&payload);
                    if fin {
                        let finished = fragmented.take().unwrap_or_default();
                        let text = String::from_utf8(finished)
                            .map_err(|_| WsError::Protocol("invalid utf-8 in fragmented text".into()))?;
                        return Ok(WsFrame::Text(text));
                    }
                }
                0x2 => {
                    // Binary frame: ignored by Socket.IO text notifications.
                }
                other => {
                    return Err(WsError::Protocol(format!("unknown opcode {other:#x}")));
                }
            }
        }
    }

    async fn read_exact(&mut self, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            if self.read_pos < self.read_buf.len() {
                let avail = &self.read_buf[self.read_pos..];
                let take = avail.len().min(out.len());
                out[..take].copy_from_slice(&avail[..take]);
                self.read_pos += take;
                if self.read_pos == self.read_buf.len() {
                    self.read_buf.clear();
                    self.read_pos = 0;
                }
                out = &mut out[take..];
            } else {
                let n = self.transport.read(out).await?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "websocket connection closed",
                    ));
                }
                out = &mut out[n..];
            }
        }
        Ok(())
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn validate_upgrade_response(headers: &str, ws_key: &str) -> Result<(), WsError> {
    let mut lines = headers.split("\r\n");
    let status = lines
        .next()
        .ok_or_else(|| WsError::Handshake("empty upgrade response".into()))?;
    if !status.contains(" 101 ") && !status.ends_with(" 101") {
        return Err(WsError::Handshake(format!("unexpected status: {status}")));
    }
    let expected = compute_ws_accept(ws_key);
    let mut accept_ok = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && value.trim() == expected
            {
                accept_ok = true;
            }
        }
    }
    if !accept_ok {
        return Err(WsError::Handshake("missing or mismatched Sec-WebSocket-Accept".into()));
    }
    Ok(())
}

/// Computes `base64(SHA1(key + WS_GUID))` per RFC 6455 section 4.2.2.
pub(crate) fn compute_ws_accept(ws_key: &str) -> String {
    let mut input = Vec::with_capacity(ws_key.len() + WS_GUID.len());
    input.extend_from_slice(ws_key.as_bytes());
    input.extend_from_slice(WS_GUID);
    let digest = sha1(&input);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Minimal pure-Rust SHA-1 (RFC 3174) used solely for WebSocket handshake validation.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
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

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn initial_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
    nanos ^ 0xA076_1D64_78BD_642F
}

fn next_u64(state: &mut u64) -> u64 {
    // SplitMix64 for lightweight non-cryptographic masking/nonce generation.
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn next_mask(state: &mut u64) -> [u8; 4] {
    (next_u64(state) as u32).to_be_bytes()
}

fn next_16_bytes(state: &mut u64) -> [u8; 16] {
    let a = next_u64(state).to_be_bytes();
    let b = next_u64(state).to_be_bytes();
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&a);
    out[8..].copy_from_slice(&b);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_websocket_accept_vector() {
        // RFC 6455 Section 1.3 test vector.
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
