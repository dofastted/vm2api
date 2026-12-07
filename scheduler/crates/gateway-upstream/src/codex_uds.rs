//! `CodexUdsClient` — Persistent HTTP/1.1 Unix Domain Socket (and optional HTTP mock bridge)
//! client for `kin-codex-kernel` (`/internal/v1/codex/responses`).

use crate::api_direct::{ApiDirectBodyStream, ApiDirectClient, UpstreamTlsMode};
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use dashmap::DashMap;
use gateway_platform::codex_oauth::{
    CODEX_KERNEL_RESPONSES_PACKED_PATH, CODEX_KERNEL_RESPONSES_PATH, CodexKernelEnvelope,
};
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

pub struct CodexUpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: CodexBodyStream,
}

pub enum CodexBodyStream {
    Uds {
        incoming: Incoming,
        idle_timeout: Duration,
        finished: bool,
    },
    Http(ApiDirectBodyStream),
}

impl CodexBodyStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Http(s) => s.next_chunk().await,
            Self::Uds {
                incoming,
                idle_timeout,
                finished,
            } => {
                if *finished {
                    return None;
                }
                loop {
                    let fut = incoming.frame();
                    let next = if idle_timeout.is_zero() {
                        fut.await
                    } else {
                        match tokio::time::timeout(*idle_timeout, fut).await {
                            Ok(v) => v,
                            Err(_) => {
                                *finished = true;
                                return Some(Err(UpstreamStreamError::new(
                                    UpstreamTransportKind::IdleTimeout,
                                    format!(
                                        "codex-kernel UDS stream idle timeout after {}ms",
                                        idle_timeout.as_millis()
                                    ),
                                )));
                            }
                        }
                    };
                    match next {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                if !data.is_empty() {
                                    return Some(Ok(data));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            *finished = true;
                            return Some(Err(UpstreamStreamError::new(
                                UpstreamTransportKind::StreamReset,
                                format!("codex-kernel UDS frame error: {err}"),
                            )));
                        }
                        None => {
                            *finished = true;
                            return None;
                        }
                    }
                }
            }
        }
    }

    pub async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            let bytes = chunk?;
            let rem = max_bytes.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            let take = bytes.len().min(rem);
            out.extend_from_slice(&bytes[..take]);
            if out.len() >= max_bytes {
                break;
            }
        }
        Ok(Bytes::from(out))
    }
}

struct PooledUdsSender {
    sender: http1::SendRequest<Full<Bytes>>,
    returned_at: Instant,
}

pub struct CodexUdsClient {
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    http_bridge: Arc<ApiDirectClient>,
    pool: DashMap<PathBuf, VecDeque<PooledUdsSender>>,
    connect_timeout: Duration,
    idle_ttl: Duration,
}

impl CodexUdsClient {
    pub fn new(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        http_bridge: Arc<ApiDirectClient>,
    ) -> Self {
        Self {
            project_root,
            fleet_store,
            http_bridge,
            pool: DashMap::new(),
            connect_timeout: Duration::from_secs(10),
            idle_ttl: Duration::from_secs(60),
        }
    }

    fn resolve_socket_path(&self, vm: &VmRuntimeRecord) -> PathBuf {
        if let Some(ref sock) = vm.kernel_socket {
            return sock.clone();
        }
        if let Ok(env_sock) = std::env::var("KIN_CODEX_KERNEL_SOCK") {
            let trimmed = env_sock.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        self.project_root
            .join("data")
            .join("run")
            .join("codex-kernel.sock")
    }

    fn resolve_http_mock_url(&self, vm: &VmRuntimeRecord) -> Option<String> {
        if let Ok(url) = std::env::var("KIN_CODEX_MOCK_HTTP_URL") {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if vm.dataplane.eq_ignore_ascii_case("http_mock") {
            if let Some(ref url) = vm.proxy_url {
                if url.starts_with("http://") || url.starts_with("https://") {
                    return Some(url.clone());
                }
            }
        }
        None
    }

    pub async fn dispatch_responses(
        &self,
        vm: &VmRuntimeRecord,
        envelope: &CodexKernelEnvelope,
        use_packed: bool,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        // Optional HTTP mock bridge (e.g. `cli-replay serve` capturing raw Codex `/v1/responses` JSON).
        if let Some(mock_base) = self.resolve_http_mock_url(vm) {
            let body_bytes = Bytes::from(
                serde_json::to_vec(&envelope.body)
                    .map_err(|e| GatewayError::Upstream(format!("serialize codex body: {e}")))?,
            );
            let mut hdrs = HeaderMap::new();
            for (k, v) in &envelope.headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    hdrs.insert(hn, hv);
                }
            }
            let ep = ApiEndpointRecord {
                id: vm.vm_id.clone(),
                node_key: vm.node_key.clone(),
                base_url: mock_base,
                api_key: String::new(),
                protocol: "openai_responses".into(),
                proxy_url: None,
                headers: BTreeMap::new(),
                body_policy: None,
                model_map: BTreeMap::new(),
                enabled: true,
            };
            let resp = self
                .http_bridge
                .dispatch_typed_http(
                    &ep,
                    "/v1/responses",
                    envelope.body.model.clone(),
                    body_bytes,
                    hdrs,
                    UpstreamTlsMode::Default,
                    first_byte_timeout,
                    stream_idle_timeout,
                )
                .await?;
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Http(resp.body),
            });
        }

        let sock_path = self.resolve_socket_path(vm);
        let path = if use_packed {
            CODEX_KERNEL_RESPONSES_PACKED_PATH
        } else {
            CODEX_KERNEL_RESPONSES_PATH
        };
        let payload_bytes = Bytes::from(
            serde_json::to_vec(envelope)
                .map_err(|e| GatewayError::Upstream(format!("serialize codex envelope: {e}")))?,
        );

        let token_opt = vm
            .worker_token_file
            .as_deref()
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .or_else(|| {
                std::env::var("KIN_CODEX_INTERNAL_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        let mut sender = self.checkout_or_dial(&sock_path).await?;
        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload_bytes.len().to_string());

        if let Some(tok) = token_opt.as_deref() {
            if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }

        let http_req = req_builder
            .body(Full::new(payload_bytes))
            .map_err(|e| GatewayError::Upstream(format!("build codex UDS request: {e}")))?;

        let send_fut = sender.send_request(http_req);
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex UDS send failed ({}): {e}", sock_path.display()),
                ))
            })?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Connect,
                        format!("codex UDS send failed ({}): {e}", sock_path.display()),
                    )));
                }
                Err(_) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "codex UDS first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    )));
                }
            }
        };

        let (parts, incoming) = resp.into_parts();
        if sender.is_ready() {
            self.return_sender(&sock_path, sender);
        }

        Ok(CodexUpstreamResponse {
            status: parts.status,
            headers: parts.headers,
            body: CodexBodyStream::Uds {
                incoming,
                idle_timeout: stream_idle_timeout,
                finished: false,
            },
        })
    }

    async fn checkout_or_dial(
        &self,
        sock_path: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, GatewayError> {
        let now = Instant::now();
        if let Some(mut q) = self.pool.get_mut(sock_path) {
            while let Some(mut item) = q.pop_front() {
                if now.duration_since(item.returned_at) <= self.idle_ttl
                    && item.sender.ready().await.is_ok()
                {
                    return Ok(item.sender);
                }
            }
        }

        let connect_fut = UnixStream::connect(sock_path);
        let stream = match tokio::time::timeout(self.connect_timeout, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("connect codex UDS {} failed: {e}", sock_path.display()),
                )));
            }
            Err(_) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!("connect codex UDS {} timed out", sock_path.display()),
                )));
            }
        };

        let (sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("codex UDS handshake failed: {e}"),
                ))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    fn return_sender(&self, sock_path: &Path, sender: http1::SendRequest<Full<Bytes>>) {
        let mut entry = self.pool.entry(sock_path.to_path_buf()).or_default();
        if entry.len() < 8 {
            entry.push_back(PooledUdsSender {
                sender,
                returned_at: Instant::now(),
            });
        }
    }
}
