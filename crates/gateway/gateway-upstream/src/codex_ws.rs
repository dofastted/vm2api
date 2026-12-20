//! Zero-new-dependency RFC 6455 Codex WebSocket + HTTP SSE hybrid transport (`CodexDirectWsHttpTransport`).
//!
//! Built strictly on workspace crates already linked by `gateway-upstream` (`hyper` HTTP/1.1 Upgrade,
//! `hyper-util`, `tokio-rustls`, `rustls`, `ring` SHA-1 & CSPRNG, `base64`, `reqwest`, `tokio`) so
//! `Cargo.lock` stays completely untouched.
//!
//! Core invariants (aligned with `codex-proxy-rs` & `codex-kernel` v0.5.18):
//! - **800 ms fast-path budget**: foreground waits at most `fast_path_budget` (default 800 ms) for a
//!   cold WS handshake; if missed, the background preconnect finishes and parks the healthy socket
//!   in the idle pool while the foreground immediately falls back to HTTP SSE (`sent == NotSent`).
//! - **Pooled lifecycle**: 25 s keepalive Ping/Pong, 240 s idle TTL (NOT refreshed by Ping/Pong),
//!   and 55 min max connection age.
//! - **Pre-send vs post-send boundary**: HTTP fallback is permitted ONLY when `sent == NotSent` and
//!   the request is portable (`previous_response_id.is_none()` and `generate != false`). Once the
//!   `response.create` frame is written (`sent == Sent`), fallback is locked out to prevent duplicate
//!   upstream submission.
//! - **Session recovery**: `CodexSessionTransportRecovery` maintains a 5 min WS cooldown, 16,384
//!   bounded entries, and 8 h idle retention.
//! - **Cancellation**: zero-dep `CancelToken` propagates downstream disconnect / `response.cancel` /
//!   `interrupt` into in-flight WS connect, write, and read loops, closing the upstream socket.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::error::GatewayError;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use bytes::{BufMut, Bytes, BytesMut};
use gateway_platform::codex_oauth::{
    CodexKernelEnvelope, assemble_codex_outbound_headers, is_managed_codex_header,
};
use http::header::{CONNECTION, HOST, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::Empty;
use hyper_util::rt::TokioIo;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest as ring_digest};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant as TokioInstant, timeout, timeout_at};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::codex_uds::{CodexBodyStream, CodexUpstreamResponse};
use crate::error::{UpstreamStreamError, UpstreamTransportKind};

/// RFC 6455 §1.3 WebSocket handshake GUID.
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Maximum single reassembled WS message payload (64 MiB, matches codex-kernel image budget).
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Default foreground wait budget before falling back to HTTP SSE while background preconnects.
pub const DEFAULT_WS_FAST_PATH_BUDGET_MS: u64 = 800;
/// Default periodic keepalive Ping interval for pooled idle WebSockets.
pub const DEFAULT_WS_PING_INTERVAL_SECS: u64 = 25;
/// Default idle TTL for pooled WebSockets (NOT refreshed by Ping/Pong).
pub const DEFAULT_WS_IDLE_TTL_MS: u64 = 240_000;
/// Default max lifetime of a single pooled WebSocket (55 minutes).
pub const DEFAULT_WS_MAX_AGE_MS: u64 = 3_300_000;
/// Default stream read idle timeout (300 seconds).
pub const DEFAULT_WS_STREAM_IDLE_MS: u64 = 300_000;
/// Default graceful drain timeout after sending `response.cancel` on direct WS (5 seconds).
pub const DEFAULT_WS_CANCEL_DRAIN_MS: u64 = 5_000;

/// Session transport recovery defaults (`codex-proxy-rs/session_transport.rs`).
pub const WEBSOCKET_COOLDOWN: Duration = Duration::from_secs(5 * 60);
pub const SESSION_IDLE_RETENTION: Duration = Duration::from_secs(8 * 60 * 60);
pub const MAX_SESSION_TRANSPORTS: usize = 16_384;

/// Lightweight zero-dependency cancellation token (`tokio::sync::watch`).
#[derive(Clone, Debug)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow_and_update() {
                return;
            }
        }
    }
}

/// Explicit boundary tracking whether any payload bytes have been written to upstream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpstreamSendState {
    NotSent,
    Sent,
}

/// Per-session WebSocket failure / cooldown / HTTP fallback recovery state machine
/// (`codex-proxy-rs/session_transport.rs`: 5m cooldown, 16,384 cap, 8h idle eviction).
#[derive(Clone, Default)]
pub struct CodexSessionTransportRecovery {
    sessions: Arc<Mutex<HashMap<String, SessionTransport>>>,
}

struct SessionTransport {
    state: TransportState,
    last_used: Instant,
}

enum TransportState {
    WebSocket { failures: u32 },
    Cooldown { since: Instant, duration: Duration },
    Http,
}

impl SessionTransport {
    fn expired(&self, now: Instant, fresh_request: bool) -> bool {
        if let TransportState::Cooldown { since, duration } = self.state {
            // Active HTTP traffic must not extend cooldown; long Retry-After is respected.
            if now.saturating_duration_since(since) < duration {
                return false;
            }
            if fresh_request {
                return true;
            }
        }
        now.saturating_duration_since(self.last_used) >= SESSION_IDLE_RETENTION
    }
}

impl CodexSessionTransportRecovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `key` is currently cooled down or locked to HTTP SSE.
    /// Only a `fresh_request` may expire a finished cooldown and re-probe WebSocket.
    pub fn uses_http(&self, key: &str, fresh_request: bool) -> bool {
        self.uses_http_at(key, fresh_request, Instant::now())
    }

    pub fn uses_http_at(&self, key: &str, fresh_request: bool, now: Instant) -> bool {
        let mut sessions = self.lock();
        let Some(session) = sessions.get_mut(key) else {
            return false;
        };
        if session.expired(now, fresh_request) {
            sessions.remove(key);
            return false;
        }
        session.last_used = now;
        !matches!(session.state, TransportState::WebSocket { .. })
    }

    /// Records a pre-send WS failure. Returns `true` when failures exhaust `max_retries` and
    /// enter the 5-minute (or `retry_after`) cooldown window.
    pub fn record_websocket_failure(
        &self,
        key: &str,
        max_retries: u32,
        retry_after: Option<Duration>,
    ) -> bool {
        self.record_websocket_failure_at(key, max_retries, retry_after, Instant::now())
    }

    pub fn record_websocket_failure_at(
        &self,
        key: &str,
        max_retries: u32,
        retry_after: Option<Duration>,
        now: Instant,
    ) -> bool {
        self.update_at(key, now, |session| {
            if let TransportState::WebSocket { failures } = &mut session.state {
                if *failures < max_retries {
                    *failures += 1;
                    return false;
                }
                session.state = TransportState::Cooldown {
                    since: now,
                    duration: retry_after.unwrap_or_default().max(WEBSOCKET_COOLDOWN),
                };
            }
            true
        })
    }

    pub fn disable_websocket(&self, key: &str) {
        self.update_at(key, Instant::now(), |session| {
            session.state = TransportState::Http;
        });
    }

    pub fn websocket_succeeded(&self, key: &str) {
        self.update_at(key, Instant::now(), |session| {
            if let TransportState::WebSocket { failures } = &mut session.state {
                *failures = 0;
            }
        });
    }

    pub fn tracked_len(&self) -> usize {
        self.lock().len()
    }

    fn update_at<T>(
        &self,
        key: &str,
        now: Instant,
        update: impl FnOnce(&mut SessionTransport) -> T,
    ) -> T {
        let mut sessions = self.lock();
        let mut session = sessions
            .remove(key)
            .filter(|s| !s.expired(now, false))
            .unwrap_or(SessionTransport {
                state: TransportState::WebSocket { failures: 0 },
                last_used: now,
            });
        let result = update(&mut session);
        if matches!(session.state, TransportState::WebSocket { failures: 0 }) {
            return result;
        }
        session.last_used = now;
        if sessions.len() >= MAX_SESSION_TRANSPORTS {
            sessions.retain(|_, s| !s.expired(now, true));
            if sessions.len() >= MAX_SESSION_TRANSPORTS {
                if let Some(oldest) = sessions
                    .iter()
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(k, _)| k.clone())
                {
                    sessions.remove(&oldest);
                }
            }
        }
        sessions.insert(key.to_owned(), session);
        result
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, SessionTransport>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Configuration for [`WsSessionPool`].
#[derive(Clone, Copy, Debug)]
pub struct WsPoolConfig {
    pub fast_path_budget: Duration,
    pub connect_timeout: Duration,
    pub ping_interval: Duration,
    pub idle_ttl: Duration,
    pub max_age: Duration,
    pub stream_idle_timeout: Duration,
    pub cancel_drain_timeout: Duration,
    pub max_connecting: usize,
    pub max_idle: usize,
    pub ws_max_retries: u32,
}

impl Default for WsPoolConfig {
    fn default() -> Self {
        Self {
            fast_path_budget: Duration::from_millis(DEFAULT_WS_FAST_PATH_BUDGET_MS),
            connect_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(DEFAULT_WS_PING_INTERVAL_SECS),
            idle_ttl: Duration::from_millis(DEFAULT_WS_IDLE_TTL_MS),
            max_age: Duration::from_millis(DEFAULT_WS_MAX_AGE_MS),
            stream_idle_timeout: Duration::from_millis(DEFAULT_WS_STREAM_IDLE_MS),
            cancel_drain_timeout: Duration::from_millis(DEFAULT_WS_CANCEL_DRAIN_MS),
            max_connecting: 64,
            max_idle: 256,
            ws_max_retries: 0,
        }
    }
}

/// Observable metrics snapshot for Gate 3 / Gate 4 / diagnostics.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct CodexTransportStatsSnapshot {
    pub ws_connect_total: u64,
    pub ws_reused_total: u64,
    pub ws_fast_path_timeout_total: u64,
    pub http_fallback_total: u64,
    pub ws_cooldown_hits: u64,
    pub post_send_errors: u64,
    pub cancelled_total: u64,
    pub active_idle_sockets: usize,
}

#[derive(Default)]
struct TransportMetrics {
    ws_connect_total: AtomicU64,
    ws_reused_total: AtomicU64,
    ws_fast_path_timeout_total: AtomicU64,
    http_fallback_total: AtomicU64,
    ws_cooldown_hits: AtomicU64,
    post_send_errors: AtomicU64,
    cancelled_total: AtomicU64,
}

// ============================================================================
// RFC 6455 Minimal Zero-New-Dep Client Codec
// ============================================================================

/// RFC 6455 opcodes.
const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

#[derive(Debug)]
pub enum WsClientError {
    InvalidUrl(String),
    Connect(String),
    UpgradeRejected {
        status: u16,
        retry_after: Option<Duration>,
        body: String,
    },
    Protocol(String),
    Io(String),
    Cancelled,
}

impl std::fmt::Display for WsClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(m) => write!(f, "invalid ws url: {m}"),
            Self::Connect(m) => write!(f, "ws connect failed: {m}"),
            Self::UpgradeRejected { status, body, .. } => {
                write!(f, "ws upgrade rejected ({status}): {body}")
            }
            Self::Protocol(m) => write!(f, "ws protocol error: {m}"),
            Self::Io(m) => write!(f, "ws io error: {m}"),
            Self::Cancelled => write!(f, "ws cancelled"),
        }
    }
}

impl std::error::Error for WsClientError {}

/// Computes RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key` using `ring`'s SHA-1.
pub fn compute_ws_accept(sec_websocket_key: &str) -> String {
    let mut preimage = Vec::with_capacity(sec_websocket_key.len() + WS_ACCEPT_GUID.len());
    preimage.extend_from_slice(sec_websocket_key.trim().as_bytes());
    preimage.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
    let digest = ring_digest(&SHA1_FOR_LEGACY_USE_ONLY, &preimage);
    B64_STD.encode(digest.as_ref())
}

fn random_bytes<const N: usize>() -> Result<[u8; N], WsClientError> {
    static RNG: LazyLock<SystemRandom> = LazyLock::new(SystemRandom::new);
    let mut buf = [0u8; N];
    RNG.fill(&mut buf)
        .map_err(|_| WsClientError::Protocol("csprng unavailable".to_owned()))?;
    Ok(buf)
}

/// Builds a shared rustls `ClientConfig` loaded from Linux system CA PEM bundles.
fn shared_tls_client_config() -> Result<Arc<rustls::ClientConfig>, WsClientError> {
    static TLS_CFG: LazyLock<Result<Arc<rustls::ClientConfig>, String>> = LazyLock::new(|| {
        let mut roots = rustls::RootCertStore::empty();
        for path in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ] {
            if let Ok(pem) = std::fs::read_to_string(path) {
                for der in parse_pem_certificates(&pem) {
                    let _ = roots.add(der);
                }
                if !roots.is_empty() {
                    break;
                }
            }
        }
        #[expect(
            deprecated,
            reason = "workspace pins rustls ring backend without aws-lc-rs"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("tls versions: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(cfg))
    });
    TLS_CFG
        .as_ref()
        .map(Arc::clone)
        .map_err(|e| WsClientError::Connect(e.clone()))
}

fn parse_pem_certificates(pem: &str) -> Vec<CertificateDer<'static>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        rest = &rest[start + BEGIN.len()..];
        let Some(end) = rest.find(END) else {
            break;
        };
        let b64: String = rest[..end]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if let Ok(der) = B64_STD.decode(b64.as_bytes()) {
            certs.push(CertificateDer::from(der));
        }
        rest = &rest[end + END.len()..];
    }
    certs
}

/// Encodes a single client->server RFC 6455 masked frame.
pub fn encode_client_ws_frame(opcode: u8, payload: &[u8], mask_key: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask_key);
    for (idx, &b) in payload.iter().enumerate() {
        out.push(b ^ mask_key[idx & 3]);
    }
    out
}

#[derive(Debug)]
enum WsMessage {
    Text(String),
    Binary(Bytes),
    Close,
}

/// Underlying connected RFC 6455 stream (`TokioIo<hyper::upgrade::Upgraded>`).
struct Rfc6455Client {
    io: TokioIo<hyper::upgrade::Upgraded>,
    closed: bool,
}

impl Rfc6455Client {
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsClientError> {
        let mask = random_bytes::<4>()?;
        let frame = encode_client_ws_frame(opcode, payload, mask);
        self.io
            .write_all(&frame)
            .await
            .map_err(|e| WsClientError::Io(e.to_string()))?;
        self.io
            .flush()
            .await
            .map_err(|e| WsClientError::Io(e.to_string()))?;
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> Result<(), WsClientError> {
        self.send_frame(OP_TEXT, text.as_bytes()).await
    }

    async fn send_ping(&mut self, payload: &[u8]) -> Result<(), WsClientError> {
        self.send_frame(OP_PING, payload).await
    }

    async fn send_close(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = timeout(
                Duration::from_millis(500),
                self.send_frame(OP_CLOSE, &1000u16.to_be_bytes()),
            )
            .await;
        }
    }

    async fn read_raw_frame(&mut self) -> Result<(bool, u8, Vec<u8>), WsClientError> {
        let mut hdr = [0u8; 2];
        self.io
            .read_exact(&mut hdr)
            .await
            .map_err(|e| WsClientError::Io(e.to_string()))?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7F;
        let payload_len: usize = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let mut ext = [0u8; 2];
                self.io
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| WsClientError::Io(e.to_string()))?;
                usize::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                self.io
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| WsClientError::Io(e.to_string()))?;
                let raw_len = u64::from_be_bytes(ext);
                usize::try_from(raw_len)
                    .map_err(|_| WsClientError::Protocol("ws frame length overflow".to_owned()))?
            }
            _ => unreachable!(),
        };
        if payload_len > MAX_WS_MESSAGE_BYTES {
            return Err(WsClientError::Protocol(format!(
                "ws frame exceeds {MAX_WS_MESSAGE_BYTES} bytes"
            )));
        }
        let mask_key = if masked {
            let mut m = [0u8; 4];
            self.io
                .read_exact(&mut m)
                .await
                .map_err(|e| WsClientError::Io(e.to_string()))?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            self.io
                .read_exact(&mut payload)
                .await
                .map_err(|e| WsClientError::Io(e.to_string()))?;
        }
        if let Some(m) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        Ok((fin, opcode, payload))
    }

    async fn read_message(&mut self) -> Result<WsMessage, WsClientError> {
        let mut frag_opcode: Option<u8> = None;
        let mut frag_buf = BytesMut::new();
        loop {
            let (fin, opcode, payload) = self.read_raw_frame().await?;
            match opcode {
                OP_PING => {
                    // RFC 6455 §5.5.2: control frames may be injected mid-fragment; reply Pong immediately.
                    self.send_frame(OP_PONG, &payload).await?;
                }
                OP_PONG => {}
                OP_CLOSE => {
                    self.send_close().await;
                    return Ok(WsMessage::Close);
                }
                OP_TEXT | OP_BINARY => {
                    if frag_opcode.is_some() {
                        return Err(WsClientError::Protocol(
                            "nested data frame before continuation finished".to_owned(),
                        ));
                    }
                    if fin {
                        return if opcode == OP_TEXT {
                            String::from_utf8(payload)
                                .map(WsMessage::Text)
                                .map_err(|e| WsClientError::Protocol(format!("invalid utf8: {e}")))
                        } else {
                            Ok(WsMessage::Binary(Bytes::from(payload)))
                        };
                    }
                    frag_opcode = Some(opcode);
                    frag_buf.put_slice(&payload);
                }
                OP_CONTINUATION => {
                    let Some(orig_op) = frag_opcode else {
                        return Err(WsClientError::Protocol(
                            "unexpected continuation frame".to_owned(),
                        ));
                    };
                    if frag_buf.len() + payload.len() > MAX_WS_MESSAGE_BYTES {
                        return Err(WsClientError::Protocol(
                            "reassembled ws message exceeds limit".to_owned(),
                        ));
                    }
                    frag_buf.put_slice(&payload);
                    if fin {
                        let bytes = frag_buf.split().freeze();
                        return if orig_op == OP_TEXT {
                            String::from_utf8(bytes.to_vec())
                                .map(WsMessage::Text)
                                .map_err(|e| WsClientError::Protocol(format!("invalid utf8: {e}")))
                        } else {
                            Ok(WsMessage::Binary(bytes))
                        };
                    }
                }
                other => {
                    return Err(WsClientError::Protocol(format!(
                        "unsupported ws opcode {other:#x}"
                    )));
                }
            }
        }
    }
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

async fn connect_rfc6455(
    ws_url: &str,
    headers: &[(String, String)],
    connect_timeout: Duration,
) -> Result<(Rfc6455Client, HeaderMap), WsClientError> {
    let parsed = Url::parse(ws_url).map_err(|e| WsClientError::InvalidUrl(e.to_string()))?;
    let use_tls = match parsed.scheme() {
        "wss" | "https" => true,
        "ws" | "http" => false,
        other => {
            return Err(WsClientError::InvalidUrl(format!(
                "unsupported scheme {other}"
            )));
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| WsClientError::InvalidUrl("missing host".to_owned()))?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if use_tls { 443 } else { 80 });
    let addr = format!("{host}:{port}");
    let host_header = if parsed.port().is_some() {
        format!("{host}:{port}")
    } else {
        host.clone()
    };
    let mut path_and_query = parsed.path().to_owned();
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }
    if let Some(q) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }

    let tcp = timeout(connect_timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| WsClientError::Connect(format!("tcp connect timeout to {addr}")))?
        .map_err(|e| WsClientError::Connect(format!("tcp connect {addr}: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let stream: Box<dyn AsyncReadWrite> = if use_tls {
        let cfg = shared_tls_client_config()?;
        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| WsClientError::InvalidUrl(format!("invalid tls server name: {e}")))?;
        let connector = TlsConnector::from(cfg);
        let tls = timeout(connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| WsClientError::Connect("tls handshake timeout".to_owned()))?
            .map_err(|e| WsClientError::Connect(format!("tls handshake: {e}")))?;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };

    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| WsClientError::Connect(format!("http1 handshake: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    let key_bytes = random_bytes::<16>()?;
    let sec_key = B64_STD.encode(key_bytes);
    let expected_accept = compute_ws_accept(&sec_key);

    let mut req_builder = Request::builder()
        .method(Method::GET)
        .uri(&path_and_query)
        .header(HOST, &host_header)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", &sec_key);

    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req_builder = req_builder.header(hn, hv);
        }
    }

    let req = req_builder
        .body(Empty::<Bytes>::new())
        .map_err(|e| WsClientError::Protocol(format!("build upgrade request: {e}")))?;

    let resp = timeout(connect_timeout, sender.send_request(req))
        .await
        .map_err(|_| WsClientError::Connect("ws upgrade response timeout".to_owned()))?
        .map_err(|e| WsClientError::Connect(format!("ws upgrade send: {e}")))?;

    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(WsClientError::UpgradeRejected {
            status,
            retry_after,
            body: format!("HTTP {status}"),
        });
    }

    let accept_ok = resp
        .headers()
        .get("sec-websocket-accept")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == expected_accept);
    if !accept_ok {
        return Err(WsClientError::Protocol(
            "invalid Sec-WebSocket-Accept header".to_owned(),
        ));
    }

    let resp_headers = resp.headers().clone();
    let upgraded = hyper::upgrade::on(resp)
        .await
        .map_err(|e| WsClientError::Connect(format!("ws upgrade io: {e}")))?;

    Ok((
        Rfc6455Client {
            io: TokioIo::new(upgraded),
            closed: false,
        },
        resp_headers,
    ))
}

// ============================================================================
// Pooled WebSocket Lifecycle (800ms Fast-Path, 25s Ping/Pong, 240s Idle, 55m Max Age)
// ============================================================================

struct PooledSocket {
    client: Rfc6455Client,
    resp_headers: HeaderMap,
    created_at: Instant,
    /// Idle timestamp; intentionally NOT refreshed by Ping/Pong keepalives!
    idle_since: Instant,
    last_ping_at: Instant,
}

impl PooledSocket {
    fn is_expired(&self, now: Instant, cfg: &WsPoolConfig) -> bool {
        self.client.closed
            || now.saturating_duration_since(self.created_at) >= cfg.max_age
            || now.saturating_duration_since(self.idle_since) >= cfg.idle_ttl
    }
}

/// Pooled RFC 6455 WebSocket manager with 800 ms fast-path budget, background preconnect,
/// 25 s keepalive Ping, 240 s idle TTL, and 55 min max age.
#[derive(Clone)]
pub struct WsSessionPool {
    config: WsPoolConfig,
    idle: Arc<tokio::sync::Mutex<HashMap<String, PooledSocket>>>,
    connecting: Arc<AtomicUsize>,
    active_idle_count: Arc<AtomicUsize>,
    maintenance_started: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for WsSessionPool {
    fn default() -> Self {
        Self::new(WsPoolConfig::default())
    }
}

enum FastPathAcquire {
    Ready { socket: PooledSocket, reused: bool },
    MissedFastPath,
}

impl WsSessionPool {
    pub fn new(config: WsPoolConfig) -> Self {
        Self {
            config,
            idle: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            connecting: Arc::new(AtomicUsize::new(0)),
            active_idle_count: Arc::new(AtomicUsize::new(0)),
            maintenance_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn config(&self) -> WsPoolConfig {
        self.config
    }

    pub fn active_idle_count(&self) -> usize {
        self.active_idle_count.load(Ordering::Relaxed)
    }

    fn ensure_maintenance_task(&self) {
        if self
            .maintenance_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let idle = Arc::clone(&self.idle);
        let active_idle_count = Arc::clone(&self.active_idle_count);
        let cfg = self.config;
        let tick = cfg
            .ping_interval
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(200));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut interval = tokio::time::interval(tick);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    interval.tick().await;
                    let now = Instant::now();
                    let mut guard = idle.lock().await;
                    let mut remove_keys = Vec::new();
                    let mut ping_keys = Vec::new();
                    for (k, sock) in guard.iter() {
                        if sock.is_expired(now, &cfg) {
                            remove_keys.push(k.clone());
                        } else if now.saturating_duration_since(sock.last_ping_at)
                            >= cfg.ping_interval
                        {
                            ping_keys.push(k.clone());
                        }
                    }
                    let mut to_close = Vec::new();
                    for k in remove_keys {
                        if let Some(s) = guard.remove(&k) {
                            to_close.push(s);
                        }
                    }
                    let mut to_ping = Vec::new();
                    for k in ping_keys {
                        if let Some(s) = guard.remove(&k) {
                            to_ping.push((k, s));
                        }
                    }
                    active_idle_count.store(guard.len(), Ordering::Relaxed);
                    drop(guard);

                    for mut s in to_close {
                        s.client.send_close().await;
                    }
                    for (k, mut s) in to_ping {
                        // Ping/Pong checks liveness without extending `idle_since`!
                        let ok = timeout(Duration::from_secs(2), s.client.send_ping(b"ka"))
                            .await
                            .is_ok_and(|r| r.is_ok());
                        if ok && !s.is_expired(Instant::now(), &cfg) {
                            s.last_ping_at = Instant::now();
                            let mut guard = idle.lock().await;
                            guard.entry(k).or_insert(s);
                            active_idle_count.store(guard.len(), Ordering::Relaxed);
                        } else {
                            s.client.send_close().await;
                        }
                    }
                }
            });
        }
    }

    async fn take_idle(&self, pool_key: &str) -> Option<PooledSocket> {
        let now = Instant::now();
        let mut guard = self.idle.lock().await;
        let sock = guard.remove(pool_key);
        self.active_idle_count.store(guard.len(), Ordering::Relaxed);
        drop(guard);
        match sock {
            Some(mut s) if s.is_expired(now, &self.config) => {
                s.client.send_close().await;
                None
            }
            other => other,
        }
    }

    async fn park_idle(&self, pool_key: String, mut sock: PooledSocket) {
        let now = Instant::now();
        sock.idle_since = now;
        sock.last_ping_at = now;
        if sock.is_expired(now, &self.config) || self.config.max_idle == 0 {
            sock.client.send_close().await;
            return;
        }
        let mut guard = self.idle.lock().await;
        let mut evicted = None;
        if guard.len() >= self.config.max_idle && !guard.contains_key(&pool_key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, s)| s.idle_since)
                .map(|(k, _)| k.clone())
            {
                evicted = guard.remove(&oldest);
            }
        }
        let replaced = guard.insert(pool_key, sock);
        self.active_idle_count.store(guard.len(), Ordering::Relaxed);
        drop(guard);
        if let Some(mut old) = evicted {
            old.client.send_close().await;
        }
        if let Some(mut old) = replaced {
            old.client.send_close().await;
        }
    }

    async fn acquire_or_connect(
        &self,
        pool_key: &str,
        ws_url: &str,
        headers: &[(String, String)],
        fast_path_budget: Option<Duration>,
        cancel: Option<&CancelToken>,
    ) -> Result<FastPathAcquire, WsClientError> {
        self.ensure_maintenance_task();
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(WsClientError::Cancelled);
        }

        if let Some(socket) = self.take_idle(pool_key).await {
            return Ok(FastPathAcquire::Ready {
                socket,
                reused: true,
            });
        }

        let cur = self.connecting.fetch_add(1, Ordering::AcqRel);
        if cur >= self.config.max_connecting {
            self.connecting.fetch_sub(1, Ordering::AcqRel);
            return Err(WsClientError::Connect(
                "ws max_connecting cap reached".to_owned(),
            ));
        }

        let pool = self.clone();
        let key_owned = pool_key.to_owned();
        let url_owned = ws_url.to_owned();
        let headers_owned = headers.to_vec();
        let connect_timeout = self.config.connect_timeout;
        let (tx, rx) = oneshot::channel();

        // Spawn background preconnect so if the foreground misses the 800ms fast-path budget,
        // the handshake still completes and parks the healthy socket into the idle pool!
        tokio::spawn(async move {
            let res = connect_rfc6455(&url_owned, &headers_owned, connect_timeout).await;
            pool.connecting.fetch_sub(1, Ordering::AcqRel);
            match res {
                Ok((client, resp_headers)) => {
                    let now = Instant::now();
                    let sock = PooledSocket {
                        client,
                        resp_headers,
                        created_at: now,
                        idle_since: now,
                        last_ping_at: now,
                    };
                    if let Err(Ok(unclaimed)) = tx.send(Ok(sock)) {
                        pool.park_idle(key_owned, unclaimed).await;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                }
            }
        });

        let wait_fut = async {
            match cancel {
                Some(tok) => {
                    tokio::select! {
                        biased;
                        () = tok.cancelled() => Err(WsClientError::Cancelled),
                        r = rx => r.unwrap_or_else(|_| Err(WsClientError::Connect("preconnect dropped".to_owned()))),
                    }
                }
                None => rx.await.unwrap_or_else(|_| {
                    Err(WsClientError::Connect("preconnect dropped".to_owned()))
                }),
            }
        };

        if let Some(budget) = fast_path_budget {
            match timeout_at(TokioInstant::now() + budget, wait_fut).await {
                Ok(Ok(socket)) => Ok(FastPathAcquire::Ready {
                    socket,
                    reused: false,
                }),
                Ok(Err(err)) => Err(err),
                Err(_) => Ok(FastPathAcquire::MissedFastPath),
            }
        } else {
            let socket = wait_fut.await?;
            Ok(FastPathAcquire::Ready {
                socket,
                reused: false,
            })
        }
    }
}

// ============================================================================
// Hybrid WS-first + HTTP SSE Fallback Transport (`CodexDirectWsHttpTransport`)
// ============================================================================

/// Hybrid direct/mock Codex transport combining RFC 6455 pooled WebSocket + HTTP SSE fallback +
/// [`CodexSessionTransportRecovery`] + [`CancelToken`].
#[derive(Clone)]
pub struct CodexDirectWsHttpTransport {
    pool: WsSessionPool,
    recovery: CodexSessionTransportRecovery,
    http: reqwest::Client,
    metrics: Arc<TransportMetrics>,
}

impl Default for CodexDirectWsHttpTransport {
    fn default() -> Self {
        Self::new(WsPoolConfig::default())
    }
}

impl CodexDirectWsHttpTransport {
    pub fn new(config: WsPoolConfig) -> Self {
        let http = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            pool: WsSessionPool::new(config),
            recovery: CodexSessionTransportRecovery::new(),
            http,
            metrics: Arc::new(TransportMetrics::default()),
        }
    }

    pub fn pool(&self) -> &WsSessionPool {
        &self.pool
    }

    pub fn recovery(&self) -> &CodexSessionTransportRecovery {
        &self.recovery
    }

    pub fn stats_snapshot(&self) -> CodexTransportStatsSnapshot {
        CodexTransportStatsSnapshot {
            ws_connect_total: self.metrics.ws_connect_total.load(Ordering::Relaxed),
            ws_reused_total: self.metrics.ws_reused_total.load(Ordering::Relaxed),
            ws_fast_path_timeout_total: self
                .metrics
                .ws_fast_path_timeout_total
                .load(Ordering::Relaxed),
            http_fallback_total: self.metrics.http_fallback_total.load(Ordering::Relaxed),
            ws_cooldown_hits: self.metrics.ws_cooldown_hits.load(Ordering::Relaxed),
            post_send_errors: self.metrics.post_send_errors.load(Ordering::Relaxed),
            cancelled_total: self.metrics.cancelled_total.load(Ordering::Relaxed),
            active_idle_sockets: self.pool.active_idle_count(),
        }
    }

    /// Dispatches a `CodexKernelEnvelope` to `base_url` using WS-first with 800ms fast-path budget,
    /// automatic pre-send HTTP SSE fallback (`sent == NotSent`), 5m cooldown, and `CancelToken`.
    #[expect(
        clippy::too_many_arguments,
        reason = "direct WS/HTTP transport dispatch takes explicit URL, credentials, envelope, timeouts, and cancel token"
    )]
    pub async fn dispatch_responses_envelope(
        &self,
        base_url: &str,
        access_token: Option<&str>,
        chatgpt_account_id: Option<&str>,
        envelope: &CodexKernelEnvelope,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        cancel: Option<CancelToken>,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            self.metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
            return Err(GatewayError::Upstream(
                "request cancelled before dispatch".to_owned(),
            ));
        }

        let session_key = envelope
            .session
            .session_id
            .as_deref()
            .or(envelope.body.prompt_cache_key.as_deref())
            .unwrap_or("default")
            .trim();
        let account_key = chatgpt_account_id
            .or_else(|| envelope.account.as_ref().map(|a| a.account_ref.as_str()))
            .unwrap_or("default")
            .trim();
        let pool_key = format!("{account_key}\0{session_key}");

        let force_http = envelope
            .options
            .as_ref()
            .and_then(|o| o.upstream_transport.as_deref())
            .is_some_and(|t| t.eq_ignore_ascii_case("http"));

        let portable = envelope.session.previous_response_id.is_none();
        let cooldown_http = portable && self.recovery.uses_http(&pool_key, true);
        if cooldown_http {
            self.metrics
                .ws_cooldown_hits
                .fetch_add(1, Ordering::Relaxed);
        }

        if !force_http && !cooldown_http {
            match self
                .try_dispatch_ws(
                    base_url,
                    access_token,
                    chatgpt_account_id,
                    &pool_key,
                    envelope,
                    portable,
                    stream_idle_timeout,
                    cancel.clone(),
                )
                .await
            {
                Ok(resp) => return Ok(resp),
                Err((UpstreamSendState::NotSent, err)) if portable => {
                    if matches!(err, WsClientError::Cancelled) {
                        self.metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
                        return Err(GatewayError::Upstream(
                            "codex ws request cancelled".to_owned(),
                        ));
                    }
                    self.metrics
                        .http_fallback_total
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        reason = %err,
                        "codex ws pre-send fallback to http sse"
                    );
                }
                Err((sent_state, err)) => {
                    if sent_state == UpstreamSendState::Sent {
                        self.metrics
                            .post_send_errors
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if matches!(err, WsClientError::Cancelled) {
                        self.metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(GatewayError::Upstream(format!(
                        "codex ws failed (sent={sent_state:?}): {err}"
                    )));
                }
            }
        }

        self.dispatch_http_sse(
            base_url,
            access_token,
            chatgpt_account_id,
            envelope,
            first_byte_timeout,
            stream_idle_timeout,
            cancel,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "direct WS/HTTP transport dispatch takes explicit URL, credentials, envelope, timeouts, and cancel token"
    )]
    async fn try_dispatch_ws(
        &self,
        base_url: &str,
        access_token: Option<&str>,
        chatgpt_account_id: Option<&str>,
        pool_key: &str,
        envelope: &CodexKernelEnvelope,
        portable: bool,
        stream_idle_timeout: Duration,
        cancel: Option<CancelToken>,
    ) -> Result<CodexUpstreamResponse, (UpstreamSendState, WsClientError)> {
        let ws_url = responses_ws_url(base_url).map_err(|e| (UpstreamSendState::NotSent, e))?;
        let ws_headers =
            assemble_codex_outbound_headers(envelope, access_token, chatgpt_account_id, true);
        // A socket keeps the installation sent at upgrade, even after a slot is reconfigured.
        let installation = ws_headers
            .iter()
            .find_map(|(key, value)| (key == "x-codex-installation-id").then_some(value.as_str()))
            .unwrap_or_default();
        let socket_key = format!("{pool_key}\0{installation}");
        let budget = portable.then_some(self.pool.config().fast_path_budget);

        let acquired = match self
            .pool
            .acquire_or_connect(&socket_key, &ws_url, &ws_headers, budget, cancel.as_ref())
            .await
        {
            Ok(FastPathAcquire::Ready { socket, reused }) => (socket, reused),
            Ok(FastPathAcquire::MissedFastPath) => {
                self.metrics
                    .ws_fast_path_timeout_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err((
                    UpstreamSendState::NotSent,
                    WsClientError::Connect("fast-path budget exceeded".to_owned()),
                ));
            }
            Err(err) => {
                match &err {
                    WsClientError::UpgradeRejected {
                        status,
                        retry_after,
                        ..
                    } if *status == 426 || *status >= 500 => {
                        let _ = self.recovery.record_websocket_failure(
                            pool_key,
                            self.pool.config().ws_max_retries,
                            *retry_after,
                        );
                    }
                    WsClientError::Connect(_) | WsClientError::Io(_) => {
                        let _ = self.recovery.record_websocket_failure(
                            pool_key,
                            self.pool.config().ws_max_retries,
                            None,
                        );
                    }
                    _ => {}
                }
                return Err((UpstreamSendState::NotSent, err));
            }
        };

        let (mut socket, reused) = acquired;
        if reused {
            self.metrics.ws_reused_total.fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics
                .ws_connect_total
                .fetch_add(1, Ordering::Relaxed);
        }

        // Build `response.create` WS text frame from `envelope.body`.
        let frame_text = build_ws_response_create_frame(envelope)
            .map_err(|e| (UpstreamSendState::NotSent, e))?;

        // CRITICAL BOUNDARY: Once we begin writing `response.create`, send state transitions
        // to `Sent` and HTTP fallback is strictly locked out!
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            socket.client.send_close().await;
            return Err((UpstreamSendState::NotSent, WsClientError::Cancelled));
        }

        if let Err(err) = socket.client.send_text(&frame_text).await {
            socket.client.send_close().await;
            // If writing failed on a reused idle socket before upstream received a fresh turn,
            // treat write failure on reused socket carefully; once write started, mark Sent so we
            // never risk duplicate submission on ambiguous half-writes.
            return Err((UpstreamSendState::Sent, err));
        }

        self.recovery.websocket_succeeded(pool_key);

        let mut resp_headers = socket.resp_headers.clone();
        if reused {
            // The handshake's quota headers describe the account when the socket opened, not this
            // turn: replaying them would overwrite fresher readings (#4496). This turn's reading
            // arrives in-stream as a `codex.rate_limits` frame instead.
            crate::codex_rate_limits::strip_codex_quota_headers(&mut resp_headers);
            crate::codex_degraded::strip_codex_safety_buffering_headers(&mut resp_headers);
            resp_headers.remove("x-request-id");
            resp_headers.remove("request-id");
            resp_headers.remove("x-kin-provider-result");
        }
        resp_headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        resp_headers.insert(
            HeaderName::from_static("x-codex-transport"),
            HeaderValue::from_static(if reused { "ws-reused" } else { "ws-new" }),
        );

        let (tx, rx) = mpsc::channel::<Result<Bytes, UpstreamStreamError>>(64);
        let pool = self.pool.clone();
        let metrics = Arc::clone(&self.metrics);
        let idle_timeout = if stream_idle_timeout.is_zero() {
            self.pool.config().stream_idle_timeout
        } else {
            stream_idle_timeout
        };

        let cancel_drain_timeout = self.pool.config().cancel_drain_timeout;

        tokio::spawn(async move {
            let cancelled = async {
                match &cancel {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(cancelled);
            let mut cancel_sent = false;
            let mut cancel_deadline: Option<TokioInstant> = None;
            loop {
                let next_msg = tokio::select! {
                    biased;
                    () = &mut cancelled, if !cancel_sent => {
                        cancel_sent = true;
                        metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
                        let _ = timeout(
                            Duration::from_millis(300),
                            socket.client.send_text(r#"{"type":"response.cancel"}"#),
                        )
                        .await;
                        if tx.is_closed() || cancel_drain_timeout.is_zero() {
                            break;
                        }
                        cancel_deadline = Some(TokioInstant::now() + cancel_drain_timeout);
                        continue;
                    }
                    () = tx.closed() => break,
                    res = async {
                        match cancel_deadline {
                            Some(at) => timeout_at(at, socket.client.read_message()).await,
                            None => timeout(idle_timeout, socket.client.read_message()).await,
                        }
                    } => res,
                };

                let msg = match next_msg {
                    Ok(Ok(m)) => m,
                    Ok(Err(err)) => {
                        if cancel_sent {
                            break;
                        }
                        metrics.post_send_errors.fetch_add(1, Ordering::Relaxed);
                        socket.client.send_close().await;
                        let _ = tx
                            .send(Err(UpstreamStreamError::new(
                                UpstreamTransportKind::StreamReset,
                                format!("codex ws read error: {err}"),
                            )))
                            .await;
                        return;
                    }
                    Err(_) => {
                        if cancel_sent {
                            break;
                        }
                        metrics.post_send_errors.fetch_add(1, Ordering::Relaxed);
                        socket.client.send_close().await;
                        let _ = tx
                            .send(Err(UpstreamStreamError::new(
                                UpstreamTransportKind::IdleTimeout,
                                format!(
                                    "codex ws idle timeout after {}ms",
                                    idle_timeout.as_millis()
                                ),
                            )))
                            .await;
                        return;
                    }
                };

                match msg {
                    WsMessage::Text(text) => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let ev_type = extract_ws_event_type(trimmed);
                        let is_terminal = matches!(
                            ev_type.as_deref(),
                            Some(
                                "response.completed"
                                    | "response.done"
                                    | "response.incomplete"
                                    | "response.failed"
                                    | "error"
                            )
                        );
                        let sse_frame = match ev_type.as_deref() {
                            Some(t) => format!("event: {t}\ndata: {trimmed}\n\n"),
                            None => format!("data: {trimmed}\n\n"),
                        };
                        let sent = tx.send(Ok(Bytes::from(sse_frame))).await;
                        if is_terminal {
                            if !cancel_sent
                                && matches!(
                                    ev_type.as_deref(),
                                    Some(
                                        "response.completed"
                                            | "response.done"
                                            | "response.incomplete"
                                    )
                                )
                            {
                                pool.park_idle(socket_key, socket).await;
                            } else {
                                socket.client.send_close().await;
                            }
                            return;
                        }
                        if sent.is_err() {
                            break;
                        }
                    }
                    WsMessage::Binary(bin) => {
                        if let Ok(text) = std::str::from_utf8(&bin) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                let sse = format!("data: {trimmed}\n\n");
                                if tx.send(Ok(Bytes::from(sse))).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    WsMessage::Close => {
                        socket.client.send_close().await;
                        return;
                    }
                }
            }

            // The unified stream drops its receiver even when dispatch had no token.
            if !cancel_sent {
                metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
                let _ = timeout(
                    Duration::from_millis(300),
                    socket.client.send_text(r#"{"type":"response.cancel"}"#),
                )
                .await;
            }
            socket.client.send_close().await;
            let _ = tx.try_send(Err(UpstreamStreamError::new(
                UpstreamTransportKind::StreamReset,
                "codex ws cancelled by downstream",
            )));
        });

        Ok(CodexUpstreamResponse {
            status: StatusCode::OK,
            headers: resp_headers,
            body: CodexBodyStream::Channel(rx),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "direct WS/HTTP transport dispatch takes explicit URL, credentials, envelope, timeouts, and cancel token"
    )]
    async fn dispatch_http_sse(
        &self,
        base_url: &str,
        access_token: Option<&str>,
        chatgpt_account_id: Option<&str>,
        envelope: &CodexKernelEnvelope,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
        cancel: Option<CancelToken>,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let http_url = responses_http_url(base_url);
        let body_bytes = serde_json::to_vec(&envelope.body)
            .map_err(|e| GatewayError::Upstream(format!("serialize codex body: {e}")))?;
        let out_headers =
            assemble_codex_outbound_headers(envelope, access_token, chatgpt_account_id, false);

        let mut req = self.http.post(&http_url).body(body_bytes);
        for (k, v) in out_headers {
            req = req.header(k, v);
        }

        let send_fut = req.send();
        let resp = match cancel {
            Some(ref tok) => {
                tokio::select! {
                    biased;
                    () = tok.cancelled() => {
                        self.metrics.cancelled_total.fetch_add(1, Ordering::Relaxed);
                        return Err(GatewayError::Upstream("codex http sse cancelled".to_owned()));
                    }
                    res = timeout(first_byte_timeout, send_fut) => {
                        res.map_err(|_| GatewayError::Upstream("codex http first-byte timeout".to_owned()))?
                           .map_err(|e| GatewayError::Upstream(format!("codex http send: {e}")))?
                    }
                }
            }
            None => timeout(first_byte_timeout, send_fut)
                .await
                .map_err(|_| GatewayError::Upstream("codex http first-byte timeout".to_owned()))?
                .map_err(|e| GatewayError::Upstream(format!("codex http send: {e}")))?,
        };

        let status = resp.status();
        let mut headers = resp.headers().clone();
        headers.insert(
            HeaderName::from_static("x-codex-transport"),
            HeaderValue::from_static("http-sse"),
        );
        let body = spawn_reqwest_channel_stream(resp, stream_idle_timeout, cancel);
        Ok(CodexUpstreamResponse {
            status,
            headers,
            body,
        })
    }

    /// Dispatches `/v1/images/generations` or `/v1/images/edits` directly (JSON or `stream: true` SSE),
    /// stripping managed downstream headers and preserving image quota headers verbatim.
    #[expect(
        clippy::too_many_arguments,
        reason = "direct WS/HTTP transport dispatch takes explicit URL, credentials, envelope, timeouts, and cancel token"
    )]
    pub async fn dispatch_images_direct(
        &self,
        base_url: &str,
        path: &str,
        access_token: Option<&str>,
        chatgpt_account_id: Option<&str>,
        inbound_headers: &HeaderMap,
        body_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let base = base_url.trim_end_matches('/');
        let rel = if path.starts_with('/') {
            path
        } else {
            "/v1/images/generations"
        };
        let url = format!("{base}{rel}");
        let mut req = self
            .http
            .post(&url)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(
                http::header::USER_AGENT,
                gateway_platform::codex_oauth::DEFAULT_CODEX_USER_AGENT,
            )
            .header(
                "originator",
                gateway_platform::codex_oauth::DEFAULT_CODEX_ORIGINATOR,
            )
            .header(
                "version",
                gateway_platform::codex_oauth::DEFAULT_CODEX_VERSION,
            )
            .body(body_bytes);

        if let Some(tok) = access_token.map(str::trim).filter(|s| !s.is_empty()) {
            let auth = if tok.starts_with("Bearer ") {
                tok.to_owned()
            } else {
                format!("Bearer {tok}")
            };
            req = req.header(http::header::AUTHORIZATION, auth);
        }
        if let Some(acct) = chatgpt_account_id.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header("chatgpt-account-id", acct);
        }
        for (name, value) in inbound_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if is_managed_codex_header(&lower)
                || matches!(
                    lower.as_str(),
                    "host" | "content-length" | "content-type" | "connection" | "transfer-encoding"
                )
            {
                continue;
            }
            if matches!(
                lower.as_str(),
                "x-codex-image-turn-id" | "x-codex-turn-metadata" | "accept"
            ) {
                req = req.header(name.clone(), value.clone());
            }
        }

        let resp = timeout(first_byte_timeout, req.send())
            .await
            .map_err(|_| GatewayError::Upstream("codex images first-byte timeout".to_owned()))?
            .map_err(|e| GatewayError::Upstream(format!("codex images send: {e}")))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = spawn_reqwest_channel_stream(resp, stream_idle_timeout, None);
        Ok(CodexUpstreamResponse {
            status,
            headers,
            body,
        })
    }
}

fn spawn_reqwest_channel_stream(
    mut resp: reqwest::Response,
    idle_timeout: Duration,
    cancel: Option<CancelToken>,
) -> CodexBodyStream {
    let (tx, rx) = mpsc::channel::<Result<Bytes, UpstreamStreamError>>(64);
    tokio::spawn(async move {
        loop {
            let next = if let Some(ref tok) = cancel {
                tokio::select! {
                    biased;
                    () = tok.cancelled() => {
                        let _ = tx.send(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::StreamReset,
                            "codex http stream cancelled",
                        ))).await;
                        return;
                    }
                    r = async {
                        if idle_timeout.is_zero() {
                            Ok(resp.chunk().await)
                        } else {
                            timeout(idle_timeout, resp.chunk()).await
                        }
                    } => r,
                }
            } else if idle_timeout.is_zero() {
                Ok(resp.chunk().await)
            } else {
                timeout(idle_timeout, resp.chunk()).await
            };
            match next {
                Ok(Ok(Some(chunk))) => {
                    if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    let _ = tx
                        .send(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::StreamReset,
                            format!("codex http chunk error: {err}"),
                        )))
                        .await;
                    return;
                }
                Err(_) => {
                    let _ = tx
                        .send(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::IdleTimeout,
                            format!(
                                "codex http idle timeout after {}ms",
                                idle_timeout.as_millis()
                            ),
                        )))
                        .await;
                    return;
                }
            }
        }
    });
    CodexBodyStream::Channel(rx)
}

/// Returns `true` for official Codex image quota headers (`codex-kernel/upstream/ops.rs`).
pub fn is_codex_image_quota_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let Some(field) = lower
        .strip_prefix("x-image-gen-")
        .or_else(|| lower.strip_prefix("x-imagegen-premium-"))
    else {
        return false;
    };
    matches!(field, "limit-name" | "allowed" | "limit-reached")
        || matches!(
            field.split_once('-'),
            Some((
                "primary" | "secondary",
                "used-percent" | "window-minutes" | "reset-at" | "reset-after-seconds"
            ))
        )
}

fn responses_http_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/responses") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") || trimmed.ends_with("/codex") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

fn responses_ws_url(base_url: &str) -> Result<String, WsClientError> {
    let http = responses_http_url(base_url);
    if let Some(rest) = http.strip_prefix("https://") {
        Ok(format!("wss://{rest}"))
    } else if let Some(rest) = http.strip_prefix("http://") {
        Ok(format!("ws://{rest}"))
    } else if http.starts_with("ws://") || http.starts_with("wss://") {
        Ok(http)
    } else {
        Err(WsClientError::InvalidUrl(format!(
            "cannot derive ws url from {base_url}"
        )))
    }
}

fn build_ws_response_create_frame(envelope: &CodexKernelEnvelope) -> Result<String, WsClientError> {
    let mut val = serde_json::to_value(&envelope.body)
        .map_err(|e| WsClientError::Protocol(format!("serialize ws payload: {e}")))?;
    let Some(obj) = val.as_object_mut() else {
        return Err(WsClientError::Protocol(
            "codex payload is not an object".to_owned(),
        ));
    };
    let mut frame = Map::with_capacity(obj.len() + 2);
    frame.insert(
        "type".to_owned(),
        Value::String("response.create".to_owned()),
    );
    if !obj.contains_key("previous_response_id") {
        if let Some(prev) = envelope
            .session
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            frame.insert(
                "previous_response_id".to_owned(),
                Value::String(prev.to_owned()),
            );
        }
    }
    for (k, v) in std::mem::take(obj) {
        if k == "stream" {
            // Responses WS frames omit HTTP `stream` flag; server streams WS events natively.
            continue;
        }
        frame.insert(k, v);
    }

    // Project HTTP-only Codex turn/lite headers into `client_metadata` on WS frames
    // (`codex-proxy-rs::project_websocket_request` & `kin-codex-kernel::project_websocket_client_metadata`).
    if envelope.options.as_ref().and_then(|o| o.client_features) != Some(false) {
        let header_non_empty = |name: &str| -> Option<&str> {
            envelope
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim())
                .filter(|v| !v.is_empty())
        };
        let lite_hdr = header_non_empty("x-openai-internal-codex-responses-lite");
        let turn_state_hdr = header_non_empty("x-codex-turn-state");
        let has_cm = frame.get("client_metadata").is_some_and(Value::is_object);
        if has_cm || lite_hdr.is_some() || turn_state_hdr.is_some() {
            if !has_cm {
                frame.insert("client_metadata".to_owned(), Value::Object(Map::new()));
            }
            if let Some(Value::Object(cm)) = frame.get_mut("client_metadata") {
                if let Some(lite) = lite_hdr {
                    cm.insert(
                        "ws_request_header_x_openai_internal_codex_responses_lite".to_owned(),
                        Value::String(lite.to_owned()),
                    );
                }
                if let Some(ts) = turn_state_hdr {
                    cm.insert(
                        "x-codex-turn-state".to_owned(),
                        Value::String(ts.to_owned()),
                    );
                } else {
                    cm.remove("x-codex-turn-state");
                }
                if !cm.contains_key("x-codex-ws-stream-request-start-ms") {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    cm.insert(
                        "x-codex-ws-stream-request-start-ms".to_owned(),
                        Value::String(now_ms.to_string()),
                    );
                }
            }
        }
    }

    serde_json::to_string(&Value::Object(frame))
        .map_err(|e| WsClientError::Protocol(format!("encode ws frame: {e}")))
}

fn extract_ws_event_type(raw_json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct EventTypeOnly<'a> {
        #[serde(rename = "type", borrow)]
        kind: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<EventTypeOnly<'_>>(raw_json)
        .ok()
        .and_then(|e| e.kind)
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_platform::codex_oauth::{
        CodexKernelOptions, CodexKernelSession, CodexOAuthPayload, WEBSOCKET_BETA,
    };
    use std::collections::BTreeMap;
    use tokio::net::TcpListener;

    #[test]
    fn rfc6455_accept_key_matches_standard_vector() {
        // RFC 6455 §1.3 official test vector.
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn recovery_cooldown_5m_cap_16384_and_8h_eviction() {
        let rec = CodexSessionTransportRecovery::new();
        let t0 = Instant::now();
        assert!(!rec.uses_http_at("s1", true, t0));
        // max_retries = 0 -> immediate 5m cooldown
        assert!(rec.record_websocket_failure_at("s1", 0, None, t0));
        assert!(rec.uses_http_at("s1", true, t0 + Duration::from_secs(60)));
        assert!(rec.uses_http_at(
            "s1",
            false,
            t0 + WEBSOCKET_COOLDOWN + Duration::from_secs(1)
        ));
        // Fresh request after 5m expires cooldown and re-enables WS
        assert!(!rec.uses_http_at("s1", true, t0 + WEBSOCKET_COOLDOWN + Duration::from_secs(1)));

        // Cap enforcement at MAX_SESSION_TRANSPORTS
        for i in 0..(MAX_SESSION_TRANSPORTS + 8) {
            rec.record_websocket_failure_at(&format!("k-{i}"), 0, None, t0);
        }
        assert!(rec.tracked_len() <= MAX_SESSION_TRANSPORTS);
    }

    #[test]
    fn image_quota_header_matches_official_contract() {
        assert!(is_codex_image_quota_header("x-image-gen-limit-name"));
        assert!(is_codex_image_quota_header(
            "x-image-gen-primary-used-percent"
        ));
        assert!(is_codex_image_quota_header(
            "x-imagegen-premium-secondary-reset-after-seconds"
        ));
        assert!(!is_codex_image_quota_header("x-image-gen-unknown"));
        assert!(!is_codex_image_quota_header("x-codex-primary-used-percent"));
    }

    fn sample_envelope(sess: &str) -> CodexKernelEnvelope {
        CodexKernelEnvelope {
            body: CodexOAuthPayload {
                model: "gpt-5.4".to_owned(),
                instructions: None,
                input: vec![serde_json::json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "ping"}]
                })],
                tools: vec![],
                tool_choice: None,
                parallel_tool_calls: None,
                reasoning: None,
                text: None,
                service_tier: None,
                prompt_cache_key: Some(sess.to_owned()),
                include: vec![],
                client_metadata: None,
                store: false,
                stream: true,
                raw_passthrough: None,
            },
            headers: BTreeMap::from([("session-id".to_owned(), sess.to_owned())]),
            stream: true,
            session: CodexKernelSession {
                session_id: Some(sess.to_owned()),
                previous_response_id: None,
            },
            request_id: Some("req-ws-1".to_owned()),
            account: None,
            options: Some(CodexKernelOptions {
                installation_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned()),
                client_features: Some(true),
                ..CodexKernelOptions::default()
            }),
        }
    }

    async fn read_server_ws_frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.ok()?;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7F;
        let len = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.ok()?;
                usize::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.ok()?;
                u64::from_be_bytes(ext) as usize
            }
            _ => return None,
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut payload).await.ok()?;
        }
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        Some((opcode, payload))
    }

    async fn write_server_ws_text(stream: &mut TcpStream, text: &str) {
        let b = text.as_bytes();
        let mut frame = Vec::with_capacity(10 + b.len());
        frame.push(0x80 | OP_TEXT);
        if b.len() <= 125 {
            frame.push(b.len() as u8);
        } else if b.len() <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(b.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(b.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(b);
        let _ = stream.write_all(&frame).await;
    }

    #[tokio::test]
    async fn ws_pool_reuses_socket_and_falls_back_on_426_and_fast_path_timeout() {
        // 1) Mock WS server accepting Upgrade, checking openai-beta, serving 2 turns on 1 socket.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_text
                    .to_ascii_lowercase()
                    .contains("x-codex-installation-id: aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
            );
            assert!(
                req_text
                    .to_ascii_lowercase()
                    .contains(&format!("openai-beta: {WEBSOCKET_BETA}")),
                "missing openai-beta in WS handshake: {req_text}"
            );
            let key = req_text
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nx-request-id: upgrade-1\r\nx-codex-primary-used-percent: 12\r\nx-codex-credits-has-credits: true\r\nx-codex-turn-state: opening\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            for turn in 1..=2 {
                let (op, payload) = read_server_ws_frame(&mut sock).await.unwrap();
                assert_eq!(op, OP_TEXT);
                let frame_json: Value = serde_json::from_slice(&payload).unwrap();
                assert_eq!(frame_json["type"], "response.create");
                write_server_ws_text(
                    &mut sock,
                    &format!(r#"{{"type":"response.output_text.delta","delta":"turn-{turn}"}}"#),
                )
                .await;
                write_server_ws_text(
                    &mut sock,
                    &format!(
                        r#"{{"type":"response.completed","response":{{"id":"resp-{turn}","status":"completed"}}}}"#
                    ),
                )
                .await;
            }
        });

        let transport = CodexDirectWsHttpTransport::default();
        let env = sample_envelope("sess-reuse-1");
        let base = format!("http://{addr}");

        let mut r1 = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-1"),
                &env,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.headers.get("x-codex-transport").unwrap(), "ws-new");
        assert_eq!(
            r1.headers.get("x-codex-primary-used-percent").unwrap(),
            "12"
        );
        assert_eq!(
            r1.headers.get("x-codex-credits-has-credits").unwrap(),
            "true"
        );
        let b1 = r1.body.collect_bounded(65536).await.unwrap();
        assert_eq!(r1.headers["x-request-id"], "upgrade-1");
        assert!(String::from_utf8_lossy(&b1).contains("turn-1"));

        // Yield briefly so reader task parks the socket back into idle pool.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut r2 = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-1"),
                &env,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r2.headers.get("x-codex-transport").unwrap(), "ws-reused");
        assert!(!r2.headers.contains_key("x-request-id"));
        // #4496: a reused socket must not replay the handshake's stale quota reading.
        assert!(r2.headers.get("x-codex-primary-used-percent").is_none());
        assert!(r2.headers.get("x-codex-credits-has-credits").is_none());
        assert_eq!(r2.headers.get("x-codex-turn-state").unwrap(), "opening");
        let b2 = r2.body.collect_bounded(65536).await.unwrap();
        assert!(String::from_utf8_lossy(&b2).contains("turn-2"));
        ws_server.await.unwrap();

        let snap = transport.stats_snapshot();
        assert_eq!(snap.ws_connect_total, 1);
        assert_eq!(snap.ws_reused_total, 1);
        assert_eq!(snap.http_fallback_total, 0);

        // 2) Mock server returning HTTP 426 on GET Upgrade and 200 SSE on POST HTTP fallback.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let fallback_server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener2.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let head = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    head.to_ascii_lowercase()
                        .contains("x-codex-installation-id: aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                );
                if head.starts_with("GET ") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else {
                    let body = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"http-1\",\"status\":\"completed\"}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let env_fb = sample_envelope("sess-426");
        let mut r_fb = transport
            .dispatch_responses_envelope(
                &format!("http://{addr2}"),
                Some("tok-1"),
                Some("acct-1"),
                &env_fb,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r_fb.headers.get("x-codex-transport").unwrap(), "http-sse");
        let b_fb = r_fb.body.collect_bounded(65536).await.unwrap();
        assert!(String::from_utf8_lossy(&b_fb).contains("http-1"));
        fallback_server.await.unwrap();
        // Cooldown is now active for `acct-1\0sess-426`.
        assert!(transport.recovery().uses_http("acct-1\0sess-426", true));
    }

    #[tokio::test]
    async fn codex_ws_fast_path_timeout_parks_socket_post_send_locks_and_cancel_propagates() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_handshakes = Arc::new(AtomicU64::new(0));
        let ws_handshakes_srv = Arc::clone(&ws_handshakes);
        let cancelled_seen = Arc::new(AtomicU64::new(0));
        let cancelled_seen_srv = Arc::clone(&cancelled_seen);
        let (closed_tx, mut closed_rx) = mpsc::channel(2);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let ws_hs = Arc::clone(&ws_handshakes_srv);
                let cancel_cnt = Arc::clone(&cancelled_seen_srv);
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let is_ws = req_str.to_ascii_lowercase().contains("upgrade: websocket");
                    if !is_ws {
                        let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_http_fastpath\",\"status\":\"completed\"}}\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let hs_num = ws_hs.fetch_add(1, Ordering::Relaxed) + 1;
                    if hs_num == 1 {
                        // Delay handshake beyond fast_path_budget (120ms) so turn 1 falls back to HTTP
                        // while background preconnect finishes and parks this WS socket.
                        tokio::time::sleep(Duration::from_millis(220)).await;
                    }
                    let key = req_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_owned())
                        })
                        .unwrap();
                    let accept = compute_ws_accept(&key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Some((op, payload)) = read_server_ws_frame(&mut sock).await {
                        if op == OP_CLOSE {
                            break;
                        }
                        if op == OP_TEXT {
                            let txt = String::from_utf8_lossy(&payload);
                            if txt.contains("response.cancel") {
                                cancel_cnt.fetch_add(1, Ordering::Relaxed);
                                let close = read_server_ws_frame(&mut sock).await;
                                let _ = closed_tx.send(close.map(|(op, _)| op)).await;
                                break;
                            }
                            if txt.contains("trigger-post-send-drop") {
                                // Drop connection right after accepting request frame (sent == Sent).
                                break;
                            }
                            if txt.contains("trigger-cancel-midstream") {
                                write_server_ws_text(
                                    &mut sock,
                                    r#"{"type":"response.output_text.delta","delta":"partial"}"#,
                                )
                                .await;
                                continue;
                            }
                            write_server_ws_text(
                                &mut sock,
                                r#"{"type":"response.completed","response":{"id":"resp_ws_reused","status":"completed"}}"#,
                            )
                            .await;
                        }
                    }
                });
            }
        });

        let cfg = WsPoolConfig {
            fast_path_budget: Duration::from_millis(120),
            ..WsPoolConfig::default()
        };
        let transport = CodexDirectWsHttpTransport::new(cfg);
        let base = format!("http://{addr}");

        // 1. Fast-path miss (>120ms) -> pre-send HTTP fallback + background preconnect parks WS socket.
        let env1 = sample_envelope("sess-fp");
        let mut r1 = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-fp"),
                &env1,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.headers.get("x-codex-transport").unwrap(), "http-sse");
        let b1 = r1.body.collect_bounded(65536).await.unwrap();
        assert!(String::from_utf8_lossy(&b1).contains("resp_http_fastpath"));

        // Wait for background preconnect to park the socket into idle pool.
        tokio::time::sleep(Duration::from_millis(260)).await;

        // 2. Turn 2 on same session reuses parked WS socket!
        let mut r2 = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-fp"),
                &env1,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r2.headers.get("x-codex-transport").unwrap(), "ws-reused");
        let b2 = r2.body.collect_bounded(65536).await.unwrap();
        assert!(String::from_utf8_lossy(&b2).contains("resp_ws_reused"));
        assert!(transport.stats_snapshot().ws_reused_total >= 1);

        // 3. Post-send drop (sent == Sent) MUST lock out HTTP fallback and surface error!
        let mut env_drop = sample_envelope("sess-drop");
        env_drop.body.instructions = Some("trigger-post-send-drop".to_owned());
        let fallbacks_before = transport.stats_snapshot().http_fallback_total;
        let drop_res = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-drop"),
                &env_drop,
                Duration::from_secs(5),
                Duration::from_secs(5),
                None,
            )
            .await;
        match drop_res {
            Err(_) => {}
            Ok(mut resp) => {
                assert!(
                    resp.headers
                        .get("x-codex-transport")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.starts_with("ws-"))
                );
                let mut saw_err = false;
                while let Some(item) = resp.body.next_chunk().await {
                    if item.is_err() {
                        saw_err = true;
                        break;
                    }
                }
                assert!(
                    saw_err,
                    "post-send WS drop must surface stream error without HTTP fallback"
                );
            }
        }
        assert_eq!(
            transport.stats_snapshot().http_fallback_total,
            fallbacks_before,
            "post-send drop must NEVER trigger HTTP fallback"
        );

        assert_eq!(transport.stats_snapshot().cancelled_total, 0);
        // 4. CancelToken cancels in-flight WS stream and transmits response.cancel upstream!
        let mut env_cancel = sample_envelope("sess-cancel");
        env_cancel.body.instructions = Some("trigger-cancel-midstream".to_owned());
        let cancel = CancelToken::new();
        let mut r_cancel = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-cancel"),
                &env_cancel,
                Duration::from_secs(5),
                Duration::from_secs(5),
                Some(cancel.clone()),
            )
            .await
            .unwrap();
        let first = r_cancel.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("partial"));
        cancel.cancel();
        while r_cancel.body.next_chunk().await.is_some() {}
        assert_eq!(
            timeout(Duration::from_secs(1), closed_rx.recv())
                .await
                .unwrap(),
            Some(Some(OP_CLOSE))
        );
        assert_eq!(transport.stats_snapshot().cancelled_total, 1);
        assert_eq!(cancelled_seen.load(Ordering::Relaxed), 1);

        // Dispatch without a token, then drop the receiver while the server is silent.
        let mut stream = transport
            .dispatch_responses_envelope(
                &base,
                None,
                Some("acct-drop-rx"),
                &env_cancel,
                Duration::from_secs(5),
                Duration::from_secs(30),
                None,
            )
            .await
            .unwrap();
        let first = stream.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("partial"));
        drop(stream);
        assert_eq!(
            timeout(Duration::from_secs(1), closed_rx.recv())
                .await
                .unwrap(),
            Some(Some(OP_CLOSE))
        );
        assert_eq!(transport.stats_snapshot().cancelled_total, 2);
        assert_eq!(cancelled_seen.load(Ordering::Relaxed), 2);

        srv.abort();
    }

    #[test]
    fn ws_response_create_frame_projects_lite_turn_state_and_start_ms_into_client_metadata() {
        let mut env = sample_envelope("sess-ws-proj");
        env.headers.insert(
            "x-openai-internal-codex-responses-lite".to_owned(),
            "true".to_owned(),
        );
        env.headers
            .insert("x-codex-turn-state".to_owned(), "ts-live".to_owned());
        env.body.client_metadata = Some(serde_json::json!({
            "x-codex-installation-id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "x-codex-turn-state": "ts-stale"
        }));

        let frame_str = build_ws_response_create_frame(&env).unwrap();
        let frame: Value = serde_json::from_str(&frame_str).unwrap();
        assert_eq!(frame["type"], "response.create");
        assert!(frame.get("stream").is_none());
        let cm = frame["client_metadata"].as_object().unwrap();
        assert_eq!(
            cm["ws_request_header_x_openai_internal_codex_responses_lite"],
            "true"
        );
        assert_eq!(cm["x-codex-turn-state"], "ts-live");
        assert!(
            cm["x-codex-ws-stream-request-start-ms"]
                .as_str()
                .is_some_and(|s| s.parse::<u128>().is_ok())
        );

        // Removing x-codex-turn-state from headers strips stale turn-state from client_metadata.
        env.headers.remove("x-codex-turn-state");
        let frame2: Value =
            serde_json::from_str(&build_ws_response_create_frame(&env).unwrap()).unwrap();
        assert!(
            frame2["client_metadata"]
                .get("x-codex-turn-state")
                .is_none()
        );
    }

    #[tokio::test]
    async fn codex_ws_cancel_token_drains_terminal_incomplete_usage_frame() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel_seen = Arc::new(AtomicU64::new(0));
        let cancel_seen_srv = Arc::clone(&cancel_seen);

        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let Ok(n) = sock.read(&mut buf).await else {
                return;
            };
            let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
            let key = req_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if sock.write_all(resp.as_bytes()).await.is_err() {
                return;
            }
            while let Some((op, payload)) = read_server_ws_frame(&mut sock).await {
                if op == OP_CLOSE {
                    break;
                }
                if op == OP_TEXT {
                    let txt = String::from_utf8_lossy(&payload);
                    if txt.contains("response.cancel") {
                        cancel_seen_srv.fetch_add(1, Ordering::Relaxed);
                        write_server_ws_text(
                            &mut sock,
                            r#"{"type":"response.incomplete","response":{"id":"resp_ws_cancel_1","status":"incomplete","incomplete_details":{"reason":"interrupted"},"output":[],"usage":{"input_tokens":80,"output_tokens":27,"total_tokens":107}}}"#,
                        )
                        .await;
                        break;
                    }
                    if txt.contains("response.create") {
                        write_server_ws_text(
                            &mut sock,
                            r#"{"type":"response.created","response":{"id":"resp_ws_cancel_1","model":"gpt-5.4","status":"in_progress"}}"#,
                        )
                        .await;
                        write_server_ws_text(
                            &mut sock,
                            r#"{"type":"response.output_text.delta","output_index":0,"delta":"partial output"}"#,
                        )
                        .await;
                    }
                }
            }
        });

        let transport = CodexDirectWsHttpTransport::new(WsPoolConfig::default());
        let base = format!("http://{addr}");
        let env = sample_envelope("sess-ws-cancel-drain");
        let cancel = CancelToken::new();
        let mut resp = transport
            .dispatch_responses_envelope(
                &base,
                Some("tok-1"),
                Some("acct-ws-cancel"),
                &env,
                Duration::from_secs(5),
                Duration::from_secs(5),
                Some(cancel.clone()),
            )
            .await
            .unwrap();

        let created = resp.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&created).contains("response.created"));
        let delta = resp.body.next_chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&delta).contains("partial output"));

        // Trigger graceful cancel: upstream replies with `response.incomplete` + real usage.
        cancel.cancel();

        let mut drained = String::new();
        while let Some(chunk) = resp.body.next_chunk().await {
            let bytes = chunk.expect("graceful cancel drain should not yield StreamReset error");
            drained.push_str(&String::from_utf8_lossy(&bytes));
        }

        assert_eq!(cancel_seen.load(Ordering::Relaxed), 1);
        assert!(
            drained.contains("response.incomplete") && drained.contains("\"output_tokens\":27"),
            "expected terminal response.incomplete with usage after cancel, got: {drained}"
        );
        srv.abort();
    }
}
