//! HTTP/1.1 over the slot kernel's Unix socket (`vms/<id>/run/kernel.sock`), lifted out of
//! vm2-dataplane `kernel::uds` so control-plane callers (credential sync, cancel, health) do not
//! need vm2-dataplane.
//!
//! Modeled on gateway-upstream `crag_uds.rs` (`CragUdsClient` / `CragBodyStream`): a small pool of
//! keep-alive HTTP/1.1 connections per socket, body frames handed out as `Bytes` (zero copy), an
//! idle timeout per frame, trailers kept (`x-usage`, `x-model`, `x-stop-reason`,
//! `x-kin-provider-result`), and a dirty connection dropped on timeout / cancel. No license check
//! (the slot control plane owns CRAG licensing) and no cluster direct dialer.
//! go-worker-client.mjs:126 `workerRequest` is the Node side: `content-type: application/json`,
//! `content-length`, both token headers, a first-byte timer for streams and an overall timer
//! otherwise, `/internal/v1/cancel` on abort (`cancelOnAbort`, 3 s).

use bytes::Bytes;
use dashmap::DashMap;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

/// Transport failure kinds (Node: `worker_timeout`, `ECONNREFUSED`, reset, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Connect,
    FirstByteTimeout,
    IdleTimeout,
    Reset,
    TooLarge,
}

#[derive(Debug, Clone)]
pub struct TransportError {
    pub kind: TransportKind,
    pub message: String,
}

impl TransportError {
    fn new(kind: TransportKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    /// The Node error `code` this maps to (`error.code || 'worker_transport_error'`). A kernel
    /// connection that drops is `ECONNRESET` in Node's http client (`socket hang up` before the
    /// response head, `aborted` mid-body).
    pub fn code(&self) -> &'static str {
        match self.kind {
            TransportKind::FirstByteTimeout | TransportKind::IdleTimeout => "worker_timeout",
            TransportKind::TooLarge => "body_too_large",
            TransportKind::Connect => "ECONNREFUSED",
            TransportKind::Reset => "ECONNRESET",
        }
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

struct Pooled {
    sender: http1::SendRequest<Full<Bytes>>,
    last_used: Instant,
}

type Pool = DashMap<PathBuf, VecDeque<Pooled>>;

/// Pooled kernel client.
#[derive(Clone)]
pub struct KernelClient {
    pool: Arc<Pool>,
    pub connect_timeout: Duration,
    pub max_idle_per_socket: usize,
    pub idle_ttl: Duration,
}

impl Default for KernelClient {
    fn default() -> Self {
        Self {
            pool: Arc::new(DashMap::new()),
            connect_timeout: Duration::from_secs(10),
            max_idle_per_socket: 8,
            idle_ttl: Duration::from_secs(60),
        }
    }
}

/// A response whose body is still on the wire.
pub struct KernelResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: BodyStream,
}

/// Streaming body reader with a per-frame idle timeout.
pub struct BodyStream {
    incoming: Incoming,
    idle: Option<Duration>,
    sender: Option<http1::SendRequest<Full<Bytes>>>,
    pool: Arc<Pool>,
    socket: PathBuf,
    max_idle: usize,
    trailers: Option<HeaderMap>,
    finished: bool,
}

impl BodyStream {
    /// Next data frame. `None` at the end of the body (trailers are then in [`Self::trailers`]).
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, TransportError>> {
        if self.finished {
            return None;
        }
        loop {
            let fut = self.incoming.frame();
            let frame = match self.idle {
                None => fut.await,
                Some(d) => match tokio::time::timeout(d, fut).await {
                    Ok(f) => f,
                    Err(_) => {
                        self.finished = true;
                        self.sender = None;
                        return Some(Err(TransportError::new(
                            TransportKind::IdleTimeout,
                            format!("slot worker idle timeout after {}ms", d.as_millis()),
                        )));
                    }
                },
            };
            match frame {
                Some(Ok(f)) => match f.into_data() {
                    Ok(d) if !d.is_empty() => return Some(Ok(d)),
                    Ok(_) => continue,
                    Err(f) => {
                        if let Ok(t) = f.into_trailers() {
                            self.trailers = Some(t);
                        }
                        continue;
                    }
                },
                Some(Err(_)) => {
                    self.finished = true;
                    self.sender = None;
                    // Node's IncomingMessage on a dropped connection: `aborted` / ECONNRESET.
                    return Some(Err(TransportError::new(TransportKind::Reset, "aborted")));
                }
                None => {
                    self.finished = true;
                    self.return_to_pool();
                    return None;
                }
            }
        }
    }

    /// Read the rest of the body (at most `limit` bytes; more → `TooLarge`).
    pub async fn collect(&mut self, limit: usize) -> Result<Bytes, TransportError> {
        let mut out: Vec<u8> = Vec::new();
        while let Some(c) = self.next_chunk().await {
            let c = c?;
            if out.len() + c.len() > limit {
                self.sender = None;
                return Err(TransportError::new(
                    TransportKind::TooLarge,
                    format!("worker response exceeds {limit} bytes"),
                ));
            }
            out.extend_from_slice(&c);
        }
        Ok(Bytes::from(out))
    }

    pub fn trailers(&self) -> Option<&HeaderMap> {
        self.trailers.as_ref()
    }

    pub fn set_idle_timeout(&mut self, idle: Option<Duration>) {
        self.idle = idle;
    }

    fn return_to_pool(&mut self) {
        let Some(sender) = self.sender.take() else {
            return;
        };
        if self.max_idle == 0 || !sender.is_ready() {
            return;
        }
        let mut e = self.pool.entry(self.socket.clone()).or_default();
        if e.len() < self.max_idle {
            e.push_back(Pooled {
                sender,
                last_used: Instant::now(),
            });
        }
    }
}

impl KernelClient {
    async fn sender(
        &self,
        socket: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, TransportError> {
        loop {
            let pooled = self.pool.get_mut(socket).and_then(|mut q| q.pop_front());
            let Some(p) = pooled else { break };
            if p.last_used.elapsed() <= self.idle_ttl
                && p.sender.is_ready()
                && !p.sender.is_closed()
            {
                return Ok(p.sender);
            }
        }
        let stream = tokio::time::timeout(self.connect_timeout, UnixStream::connect(socket))
            .await
            .map_err(|_| {
                TransportError::new(TransportKind::Connect, "slot worker connect timeout")
            })?
            .map_err(|e| {
                TransportError::new(
                    TransportKind::Connect,
                    format!("connect {}: {e}", socket.display()),
                )
            })?;
        let (sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| TransportError::new(TransportKind::Connect, format!("handshake: {e}")))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    /// `POST`/`GET` one request. `first_byte` bounds the wait for the response head (Node
    /// `timeoutMode: 'first-byte'` / `'overall'`); `idle` bounds the gap between body frames.
    #[allow(clippy::too_many_arguments)]
    pub async fn request(
        &self,
        socket: &Path,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Bytes,
        first_byte: Option<Duration>,
        idle: Option<Duration>,
    ) -> Result<KernelResponse, TransportError> {
        let mut sender = self.sender(socket).await?;
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "kernel");
        if !body.is_empty() {
            b = b
                .header("content-type", "application/json")
                .header("content-length", body.len().to_string());
        }
        for (k, v) in headers {
            b = b.header(*k, v.as_str());
        }
        let req = b
            .body(Full::new(body))
            .map_err(|e| TransportError::new(TransportKind::Reset, e.to_string()))?;
        let send = sender.send_request(req);
        let resp = match first_byte {
            None => send.await,
            Some(d) => tokio::time::timeout(d, send).await.map_err(|_| {
                TransportError::new(
                    TransportKind::FirstByteTimeout,
                    format!("slot worker timeout after {}ms", d.as_millis()),
                )
            })?,
        }
        // Node's ClientRequest when the socket closes before the response head.
        .map_err(|_| TransportError::new(TransportKind::Reset, "socket hang up"))?;
        let (parts, incoming) = resp.into_parts();
        Ok(KernelResponse {
            status: parts.status,
            headers: parts.headers,
            body: BodyStream {
                incoming,
                idle,
                sender: Some(sender),
                pool: Arc::clone(&self.pool),
                socket: socket.to_path_buf(),
                max_idle: self.max_idle_per_socket,
                trailers: None,
                finished: false,
            },
        })
    }

    /// `POST /internal/v1/cancel` (`cancelOnAbort`, 3 s, best effort; body `{request_id[,
    /// session_id]}`).
    pub async fn cancel(
        &self,
        socket: &Path,
        token: Option<&str>,
        request_id: &str,
        session_id: Option<&str>,
    ) -> Result<StatusCode, TransportError> {
        let mut body = String::with_capacity(96);
        body.push_str("{\"request_id\":");
        body.push_str(&vm2_core::jscompat_local::json::stringify(
            &serde_json::Value::String(request_id.to_owned()),
        ));
        if let Some(s) = session_id.filter(|s| !s.is_empty()) {
            body.push_str(",\"session_id\":");
            body.push_str(&vm2_core::jscompat_local::json::stringify(
                &serde_json::Value::String(s.to_owned()),
            ));
        }
        body.push('}');
        let headers = token_headers(token);
        let fut = async {
            let mut r = self
                .request(
                    socket,
                    Method::POST,
                    "/internal/v1/cancel",
                    &headers,
                    Bytes::from(body),
                    Some(Duration::from_secs(3)),
                    Some(Duration::from_secs(3)),
                )
                .await?;
            let _ = r.body.collect(64 * 1024).await;
            Ok(r.status)
        };
        tokio::time::timeout(Duration::from_secs(3), fut)
            .await
            .unwrap_or_else(|_| {
                Err(TransportError::new(
                    TransportKind::FirstByteTimeout,
                    "cancel timed out",
                ))
            })
    }

    /// `GET /internal/health` → parsed JSON.
    pub async fn health(
        &self,
        socket: &Path,
        token: Option<&str>,
        timeout: Duration,
    ) -> Result<serde_json::Value, TransportError> {
        let headers = token_headers(token);
        let mut r = self
            .request(
                socket,
                Method::GET,
                "/internal/health",
                &headers,
                Bytes::new(),
                Some(timeout),
                Some(timeout),
            )
            .await?;
        let body = r.body.collect(1024 * 1024).await?;
        let mut v: serde_json::Value =
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Object(m) = &mut v {
            m.entry("status")
                .or_insert_with(|| serde_json::Value::from(r.status.as_u16()));
        }
        Ok(v)
    }

    /// Idle pooled connections for `socket` (tests / metrics).
    pub fn pooled(&self, socket: &Path) -> usize {
        self.pool.get(socket).map(|q| q.len()).unwrap_or(0)
    }
}

/// `x-kin-internal-token` and the legacy `x-internal-token`.
pub fn token_headers(token: Option<&str>) -> Vec<(&'static str, String)> {
    match token.filter(|t| !t.is_empty()) {
        Some(t) => vec![
            ("x-kin-internal-token", t.to_owned()),
            ("x-internal-token", t.to_owned()),
        ],
        None => Vec::new(),
    }
}
