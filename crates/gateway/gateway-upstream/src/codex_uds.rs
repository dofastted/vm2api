//! `CodexUdsClient` — Persistent HTTP/1.1 Unix Domain Socket (and optional HTTP mock bridge)
//! client for `kin-codex-kernel` (`/internal/v1/codex/responses`).

use crate::api_direct::{ApiDirectBodyStream, ApiDirectClient, UpstreamTlsMode};
use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use dashmap::DashMap;
use gateway_platform::codex_oauth::{
    CODEX_KERNEL_RESPONSES_PACKED_PATH, CODEX_KERNEL_RESPONSES_PATH, CodexKernelAccount,
    CodexKernelEnvelope,
};
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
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
    Buffered(Option<Bytes>),
}

impl CodexBodyStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Http(s) => s.next_chunk().await,
            Self::Buffered(slot) => slot.take().filter(|b| !b.is_empty()).map(Ok),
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

const SHARED_ACCOUNT_GEN_TTL: Duration = Duration::from_secs(30);
const MAX_ACCOUNT_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_MISMATCH_BODY_BYTES: usize = 64 * 1024;

struct ResolvedCodexTarget {
    socket_path: PathBuf,
    token: Option<Arc<str>>,
    is_shared: bool,
}

pub fn is_codex_per_slot_mode() -> bool {
    std::env::var("KIN_CODEX_KERNEL_MODE")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "per-slot" | "perslot" | "single" | "abi1"
            )
        })
        .unwrap_or(false)
}

/// Response from an internal JSON control/admin call against `kin-codex-kernel` over UDS
/// (used by `CodexKernelSupervisor` for `/internal/health`, `/internal/v1/describe`,
/// `/internal/v1/accounts*`, credential push, and refresh ops).
#[derive(Clone, Debug)]
pub struct CodexUdsJsonResponse {
    pub status: u16,
    pub ok: bool,
    pub json: Option<serde_json::Value>,
    pub raw: String,
    pub error: Option<String>,
}

impl CodexUdsJsonResponse {
    pub fn transport_err(msg: impl Into<String>) -> Self {
        Self {
            status: 0,
            ok: false,
            json: None,
            raw: String::new(),
            error: Some(msg.into()),
        }
    }
}

/// Read an internal bearer/token file (`internal.token` / `codex-shared-kernel.token`),
/// returning the trimmed non-empty token string.
pub fn read_codex_token_file(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Perform a bounded JSON HTTP/1.1 request over a `kin-codex-kernel` Unix Domain Socket.
/// Reuses the exact header contract (`x-kin-internal-token` + `x-internal-token`) and
/// bounded body collection of `CodexUdsClient`.
pub async fn codex_uds_json_request(
    sock_path: &Path,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> CodexUdsJsonResponse {
    let connect_fut = UnixStream::connect(sock_path);
    let stream = match tokio::time::timeout(timeout, connect_fut).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds connect failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds connect timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };

    let (mut sender, conn) = match tokio::time::timeout(
        timeout,
        http1::Builder::new().handshake(TokioIo::new(stream)),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds handshake failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds handshake timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let payload_bytes = match body {
        Some(v) => match serde_json::to_vec(v) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                return CodexUdsJsonResponse::transport_err(format!("serialize json failed: {e}"));
            }
        },
        None => Bytes::new(),
    };

    let mut req_builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, "localhost")
        .header(CONNECTION, "close");
    if !payload_bytes.is_empty() {
        req_builder = req_builder
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload_bytes.len().to_string());
    }
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(hv) = HeaderValue::from_str(tok) {
            req_builder = req_builder
                .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                .header(HEADER_INTERNAL_TOKEN, hv);
        }
    }

    let req = match req_builder.body(Full::new(payload_bytes)) {
        Ok(r) => r,
        Err(e) => {
            return CodexUdsJsonResponse::transport_err(format!("build request failed: {e}"));
        }
    };

    let resp = match tokio::time::timeout(timeout, sender.send_request(req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return CodexUdsJsonResponse::transport_err(format!("uds request failed: {e}"));
        }
        Err(_) => {
            return CodexUdsJsonResponse::transport_err(format!(
                "uds request timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };

    let status = resp.status().as_u16();
    let mut body_stream = CodexBodyStream::Uds {
        incoming: resp.into_body(),
        idle_timeout: timeout,
        finished: false,
    };
    let bytes = match body_stream.collect_bounded(MAX_ACCOUNT_LIST_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return CodexUdsJsonResponse::transport_err(format!("uds read failed: {e}"));
        }
    };
    let raw = String::from_utf8_lossy(&bytes).into_owned();
    let json = if raw.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<serde_json::Value>(&raw).ok()
    };
    CodexUdsJsonResponse {
        status,
        ok: (200..300).contains(&status),
        json,
        raw,
        error: None,
    }
}

fn extract_token_from_text(raw: &str) -> Option<Arc<str>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return val
                .get("internal_token")
                .or_else(|| val.get("token"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Arc::from);
        }
    }
    Some(Arc::from(trimmed))
}

fn header_upstream_sent_is_zero(headers: &HeaderMap) -> bool {
    headers
        .get("x-kin-upstream-sent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

fn body_is_account_generation_mismatch(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = val
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    code == Some("account_generation_mismatch")
}

fn body_is_shared_account_unregistered(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = val
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim);
    matches!(code, Some("account_not_found" | "account_unknown"))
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
    shared_account_gens: DashMap<(PathBuf, String), (u64, Instant)>,
    connect_timeout: Duration,
    idle_ttl: Duration,
    direct_dialer: Option<Arc<ClusterDirectDialer>>,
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
            shared_account_gens: DashMap::new(),
            connect_timeout: Duration::from_secs(10),
            idle_ttl: Duration::from_secs(60),
            direct_dialer: None,
        }
    }

    pub fn with_direct_dialer(mut self, dialer: Arc<ClusterDirectDialer>) -> Self {
        self.direct_dialer = Some(dialer);
        self
    }

    pub fn direct_dialer(&self) -> Option<&Arc<ClusterDirectDialer>> {
        self.direct_dialer.as_ref()
    }

    fn read_token_file_if_present(&self, path: &Path) -> Option<Arc<str>> {
        if !path.exists() {
            return None;
        }
        let raw = self
            .fleet_store
            .read_token_cached(path)
            .ok()
            .or_else(|| std::fs::read_to_string(path).ok().map(Arc::from))?;
        extract_token_from_text(&raw)
    }

    fn resolve_per_slot_token(&self, vm: &VmRuntimeRecord) -> Option<Arc<str>> {
        vm.worker_token_file
            .as_deref()
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .and_then(|raw| extract_token_from_text(&raw))
            .or_else(|| {
                std::env::var("KIN_CODEX_INTERNAL_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            })
    }

    /// Resolve shared ABI 2 daemon paths (`<project_root>/vms/run/codex-shared-kernel.{json,sock,token}`)
    /// matching `sharedCodexKernelPaths` in `src/lib/transport/codex-kernel-supervisor.mjs`.
    fn resolve_shared_daemon_info(&self) -> (PathBuf, Option<Arc<str>>) {
        let run_dir = self.project_root.join("vms").join("run");
        let cfg_path = run_dir.join("codex-shared-kernel.json");
        let token_path = run_dir.join("codex-shared-kernel.token");

        let mut sock_path = run_dir.join("codex-shared-kernel.sock");
        let mut cfg_token: Option<Arc<str>> = None;

        if cfg_path.exists() {
            let raw_cfg = self
                .fleet_store
                .read_token_cached(&cfg_path)
                .ok()
                .or_else(|| std::fs::read_to_string(&cfg_path).ok().map(Arc::from));
            if let Some(raw) = raw_cfg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(sp) = val
                        .get("socket_path")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        sock_path = PathBuf::from(sp);
                    }
                    cfg_token = val
                        .get("internal_token")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(Arc::from);
                }
            }
        }

        let token = self
            .read_token_file_if_present(&token_path)
            .or(cfg_token)
            .or_else(|| {
                std::env::var("KIN_CODEX_INTERNAL_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        (sock_path, token)
    }

    fn resolve_codex_target(&self, vm: &VmRuntimeRecord) -> ResolvedCodexTarget {
        let per_slot_token = self.resolve_per_slot_token(vm);
        let fallback_sock = || {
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
        };

        // Remote cluster slots are dialed via TLS 1.3 direct gate (never via local shared daemon).
        if self
            .direct_dialer
            .as_ref()
            .is_some_and(|d| d.resolve_vm_node_id(&self.project_root, vm).is_some())
        {
            return ResolvedCodexTarget {
                socket_path: fallback_sock(),
                token: per_slot_token,
                is_shared: false,
            };
        }

        let allow_shared = !is_codex_per_slot_mode();
        let (shared_sock, shared_token) = if allow_shared {
            self.resolve_shared_daemon_info()
        } else {
            (PathBuf::new(), None)
        };

        if let Some(ref explicit_sock) = vm.kernel_socket {
            if allow_shared && !shared_sock.as_os_str().is_empty() && *explicit_sock == shared_sock
            {
                return ResolvedCodexTarget {
                    socket_path: shared_sock,
                    token: shared_token.or(per_slot_token),
                    is_shared: true,
                };
            }
            if explicit_sock.exists() {
                return ResolvedCodexTarget {
                    socket_path: explicit_sock.clone(),
                    token: per_slot_token,
                    is_shared: false,
                };
            }
        }

        if allow_shared && !shared_sock.as_os_str().is_empty() && shared_sock.exists() {
            return ResolvedCodexTarget {
                socket_path: shared_sock,
                token: shared_token.or(per_slot_token),
                is_shared: true,
            };
        }

        if !vm.vm_id.is_empty() {
            let per_slot_sock = self
                .project_root
                .join("vms")
                .join(vm.vm_id.as_str())
                .join("run")
                .join("codex-kernel.sock");
            if per_slot_sock.exists() {
                return ResolvedCodexTarget {
                    socket_path: per_slot_sock,
                    token: per_slot_token,
                    is_shared: false,
                };
            }
        }

        ResolvedCodexTarget {
            socket_path: fallback_sock(),
            token: per_slot_token,
            is_shared: false,
        }
    }

    async fn resolve_shared_account_generation(
        &self,
        sock_path: &Path,
        token: Option<&str>,
        account_ref: &str,
        force_refresh: bool,
    ) -> Option<u64> {
        let ref_clean = account_ref.trim();
        if ref_clean.is_empty() {
            return None;
        }
        let cache_key = (sock_path.to_path_buf(), ref_clean.to_owned());
        let now = Instant::now();
        if !force_refresh {
            if let Some(entry) = self.shared_account_gens.get(&cache_key) {
                let (env_gen, fetched_at) = *entry.value();
                if now.duration_since(fetched_at) <= SHARED_ACCOUNT_GEN_TTL && env_gen >= 1 {
                    return Some(env_gen);
                }
            }
        }

        let mut sender = self.checkout_or_dial(sock_path).await.ok()?;
        let mut req_builder = Request::builder()
            .method(Method::GET)
            .uri("/internal/v1/accounts")
            .header(HOST, "localhost");
        if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(hv) = HeaderValue::from_str(tok) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }
        let req = req_builder.body(Full::new(Bytes::new())).ok()?;
        let timeout = self.connect_timeout.min(Duration::from_secs(5));
        let resp = tokio::time::timeout(timeout, sender.send_request(req))
            .await
            .ok()?
            .ok()?;
        let (parts, incoming) = resp.into_parts();
        if !parts.status.is_success() {
            return None;
        }
        let mut body_stream = CodexBodyStream::Uds {
            incoming,
            idle_timeout: timeout,
            finished: false,
        };
        let bytes = body_stream
            .collect_bounded(MAX_ACCOUNT_LIST_BYTES)
            .await
            .ok()?;
        if sender.is_ready() {
            self.return_sender(sock_path, sender);
        }

        let parsed: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let accounts = parsed.get("accounts").and_then(|v| v.as_array())?;
        let fetched_at = Instant::now();
        let mut matched: Option<u64> = None;
        for item in accounts {
            let Some(item_ref) = item
                .get("ref")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(env_gen) = item
                .get("env_generation")
                .and_then(|v| v.as_u64())
                .filter(|&g| g >= 1)
            else {
                continue;
            };
            self.shared_account_gens.insert(
                (sock_path.to_path_buf(), item_ref.to_owned()),
                (env_gen, fetched_at),
            );
            if item_ref == ref_clean {
                matched = Some(env_gen);
            }
        }
        matched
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
                ..Default::default()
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

        let path = if use_packed {
            CODEX_KERNEL_RESPONSES_PACKED_PATH
        } else {
            CODEX_KERNEL_RESPONSES_PATH
        };
        let target = self.resolve_codex_target(vm);
        let account_ref = envelope
            .account
            .as_ref()
            .map(|a| a.account_ref.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| vm.vm_id.trim())
            .to_owned();

        let (payload_bytes, sent_gen) =
            if target.is_shared && envelope.account.is_none() && !account_ref.is_empty() {
                let env_gen = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        false,
                    )
                    .await
                    .unwrap_or(1);
                let mut patched = envelope.clone();
                patched.account = Some(CodexKernelAccount {
                    account_ref: account_ref.clone(),
                    env_generation: env_gen,
                });
                let bytes = Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                    GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                })?);
                (bytes, Some(env_gen))
            } else {
                let env_gen = envelope.account.as_ref().map(|a| a.env_generation);
                let bytes = Bytes::from(serde_json::to_vec(envelope).map_err(|e| {
                    GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                })?);
                (bytes, env_gen)
            };

        let mut resp = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                path,
                payload_bytes,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        // Parity with `src/lib/transport/codex-kernel-client.mjs` (`isSafeGenerationMismatch`):
        // strictly retry once ONLY when status == 409, `x-kin-upstream-sent: 0`, and error code is
        // `account_generation_mismatch` (guarantees zero upstream submission).
        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
            && !account_ref.is_empty()
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && Some(next_gen) != sent_gen {
                        let mut patched = envelope.clone();
                        patched.account = Some(CodexKernelAccount {
                            account_ref,
                            env_generation: next_gen,
                        });
                        let retry_bytes =
                            Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                                GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                            })?);
                        return self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await;
                    }
                }
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        // Shared ABI2 startup / partial-reconcile race: if the shared kernel has not registered
        // `account_ref` yet (`404 account_not_found` / `account_unknown` with `x-kin-upstream-sent: 0`,
        // guaranteeing zero upstream submission), re-probe `/internal/v1/accounts` once after a short
        // backoff and otherwise surface a pre-commit transport error (`Connect`) so `FailoverRunner`
        // switches to a registered slot instead of returning a fatal client 404.
        if target.is_shared
            && resp.status == StatusCode::NOT_FOUND
            && header_upstream_sent_is_zero(&resp.headers)
            && !account_ref.is_empty()
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_shared_account_unregistered(&err_bytes) {
                self.shared_account_gens
                    .remove(&(target.socket_path.clone(), account_ref.clone()));
                let wait_dur = Duration::from_millis(150).min(first_byte_timeout / 4);
                if !wait_dur.is_zero() {
                    tokio::time::sleep(wait_dur).await;
                }
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        &account_ref,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 {
                        let mut patched = envelope.clone();
                        patched.account = Some(CodexKernelAccount {
                            account_ref: account_ref.clone(),
                            env_generation: next_gen,
                        });
                        let retry_bytes =
                            Bytes::from(serde_json::to_vec(&patched).map_err(|e| {
                                GatewayError::Upstream(format!("serialize codex envelope: {e}"))
                            })?);
                        let mut retry_resp = self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        if retry_resp.status == StatusCode::NOT_FOUND
                            && header_upstream_sent_is_zero(&retry_resp.headers)
                        {
                            let retry_err_bytes = retry_resp
                                .body
                                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                                .await
                                .unwrap_or_default();
                            if !body_is_shared_account_unregistered(&retry_err_bytes) {
                                return Ok(CodexUpstreamResponse {
                                    status: retry_resp.status,
                                    headers: retry_resp.headers,
                                    body: CodexBodyStream::Buffered(Some(retry_err_bytes)),
                                });
                            }
                        } else {
                            return Ok(retry_resp);
                        }
                    }
                }
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!(
                        "shared codex kernel account '{account_ref}' not registered yet (pre-send)"
                    ),
                )));
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        Ok(resp)
    }

    /// Dispatch a Codex shared account operation (`POST /internal/v1/accounts/<ref>/ops/<op>`,
    /// e.g. `search`, `images_generate`, `images_edit`) matching `callCodexAccountOp` in
    /// `src/lib/transport/codex-kernel-client.mjs`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_account_op(
        &self,
        vm: &VmRuntimeRecord,
        account_ref: &str,
        op: &str,
        env_generation: u64,
        request_id: Option<&str>,
        body: Option<&serde_json::Value>,
        headers: &BTreeMap<String, String>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let acct_clean = account_ref.trim();
        let op_clean = op.trim();
        if acct_clean.is_empty() || op_clean.is_empty() {
            return Err(GatewayError::Upstream(
                "account_ref and op are required for codex account op".to_owned(),
            ));
        }
        let target = self.resolve_codex_target(vm);
        let effective_gen = if env_generation >= 1 {
            env_generation
        } else if target.is_shared {
            self.resolve_shared_account_generation(
                &target.socket_path,
                target.token.as_deref(),
                acct_clean,
                false,
            )
            .await
            .unwrap_or(1)
        } else {
            1
        };
        let sent_gen = Some(effective_gen.max(1));
        let path = format!("/internal/v1/accounts/{acct_clean}/ops/{op_clean}");
        let mut env_obj = serde_json::Map::new();
        env_obj.insert(
            "env_generation".to_owned(),
            serde_json::Value::from(effective_gen.max(1)),
        );
        if let Some(rid) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
            env_obj.insert(
                "request_id".to_owned(),
                serde_json::Value::String(rid.to_owned()),
            );
        }
        if let Some(b) = body {
            env_obj.insert("body".to_owned(), b.clone());
        }
        if !headers.is_empty() {
            env_obj.insert(
                "headers".to_owned(),
                serde_json::to_value(headers)
                    .unwrap_or(serde_json::Value::Object(Default::default())),
            );
        }
        let envelope_bytes = Bytes::from(
            serde_json::to_vec(&serde_json::Value::Object(env_obj.clone())).map_err(|e| {
                GatewayError::Upstream(format!("serialize codex account op envelope: {e}"))
            })?,
        );

        if let Some(mock_base) = self.resolve_http_mock_url(vm) {
            let mut hdrs = HeaderMap::new();
            for (k, v) in headers {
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
                ..Default::default()
            };
            let model = body
                .and_then(|v| v.get("model"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let resp = self
                .http_bridge
                .dispatch_typed_http(
                    &ep,
                    &path,
                    model,
                    envelope_bytes,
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

        let mut resp = self
            .send_uds_post_bytes_resolved(
                vm,
                &target,
                &path,
                envelope_bytes,
                first_byte_timeout,
                stream_idle_timeout,
            )
            .await?;

        // Parity with `dispatch_responses`: strictly retry once when shared ABI2 returns
        // 409 `account_generation_mismatch` with `x-kin-upstream-sent: 0`.
        if target.is_shared
            && resp.status == StatusCode::CONFLICT
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_account_generation_mismatch(&err_bytes) {
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 && Some(next_gen) != sent_gen {
                        env_obj.insert(
                            "env_generation".to_owned(),
                            serde_json::Value::from(next_gen),
                        );
                        let retry_bytes = Bytes::from(
                            serde_json::to_vec(&serde_json::Value::Object(env_obj)).map_err(
                                |e| {
                                    GatewayError::Upstream(format!(
                                        "serialize codex account op envelope: {e}"
                                    ))
                                },
                            )?,
                        );
                        return self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                &path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await;
                    }
                }
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        // Parity with `dispatch_responses` for shared ABI2 startup / partial-reconcile race.
        if target.is_shared
            && resp.status == StatusCode::NOT_FOUND
            && header_upstream_sent_is_zero(&resp.headers)
        {
            let err_bytes = resp
                .body
                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                .await
                .unwrap_or_default();
            if body_is_shared_account_unregistered(&err_bytes) {
                self.shared_account_gens
                    .remove(&(target.socket_path.clone(), acct_clean.to_owned()));
                let wait_dur = Duration::from_millis(150).min(first_byte_timeout / 4);
                if !wait_dur.is_zero() {
                    tokio::time::sleep(wait_dur).await;
                }
                if let Some(next_gen) = self
                    .resolve_shared_account_generation(
                        &target.socket_path,
                        target.token.as_deref(),
                        acct_clean,
                        true,
                    )
                    .await
                {
                    if next_gen >= 1 {
                        env_obj.insert(
                            "env_generation".to_owned(),
                            serde_json::Value::from(next_gen),
                        );
                        let retry_bytes = Bytes::from(
                            serde_json::to_vec(&serde_json::Value::Object(env_obj)).map_err(
                                |e| {
                                    GatewayError::Upstream(format!(
                                        "serialize codex account op envelope: {e}"
                                    ))
                                },
                            )?,
                        );
                        let mut retry_resp = self
                            .send_uds_post_bytes_resolved(
                                vm,
                                &target,
                                &path,
                                retry_bytes,
                                first_byte_timeout,
                                stream_idle_timeout,
                            )
                            .await?;
                        if retry_resp.status == StatusCode::NOT_FOUND
                            && header_upstream_sent_is_zero(&retry_resp.headers)
                        {
                            let retry_err_bytes = retry_resp
                                .body
                                .collect_bounded(MAX_MISMATCH_BODY_BYTES)
                                .await
                                .unwrap_or_default();
                            if !body_is_shared_account_unregistered(&retry_err_bytes) {
                                return Ok(CodexUpstreamResponse {
                                    status: retry_resp.status,
                                    headers: retry_resp.headers,
                                    body: CodexBodyStream::Buffered(Some(retry_err_bytes)),
                                });
                            }
                        } else {
                            return Ok(retry_resp);
                        }
                    }
                }
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!(
                        "shared codex kernel account '{acct_clean}' not registered yet (pre-send)"
                    ),
                )));
            }
            return Ok(CodexUpstreamResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Buffered(Some(err_bytes)),
            });
        }

        Ok(resp)
    }

    async fn send_uds_post_bytes_resolved(
        &self,
        vm: &VmRuntimeRecord,
        target: &ResolvedCodexTarget,
        path: &str,
        payload_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let sock_path = &target.socket_path;
        let token_opt = target.token.as_deref();

        let (mut sender, via_direct_gate) = self.checkout_or_dial_vm(vm, sock_path).await?;
        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload_bytes.len().to_string());
        if via_direct_gate {
            req_builder = req_builder.header(CONNECTION, "close");
        }

        if let Some(tok) = token_opt {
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
        if !via_direct_gate && sender.is_ready() {
            self.return_sender(sock_path, sender);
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

    async fn checkout_or_dial_vm(
        &self,
        vm: &VmRuntimeRecord,
        sock_path: &Path,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), GatewayError> {
        if let Some(ref dialer) = self.direct_dialer {
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(&self.project_root, vm, GateSocketKind::Kernel, gate_timeout)
                .await
            {
                DirectSlotDialOutcome::LocalOnly => {}
                DirectSlotDialOutcome::Connected { node_id, stream } => {
                    match http1::Builder::new().handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                let _ = conn.await;
                            });
                            return Ok((sender, true));
                        }
                        Err(e) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "codex gate handshake failed: {e}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                            return self.checkout_or_dial(sock_path).await.map(|s| (s, false));
                        }
                    }
                }
                DirectSlotDialOutcome::FallbackLocalUds { .. } => {
                    return self.checkout_or_dial(sock_path).await.map(|s| (s, false));
                }
            }
        }
        self.checkout_or_dial(sock_path).await.map(|s| (s, false))
    }

    async fn checkout_or_dial(
        &self,
        sock_path: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, GatewayError> {
        let now = Instant::now();
        loop {
            let candidate = self.pool.get_mut(sock_path).and_then(|mut q| q.pop_front());
            let Some(mut item) = candidate else {
                break;
            };
            if now.duration_since(item.returned_at) <= self.idle_ttl
                && item.sender.ready().await.is_ok()
            {
                return Ok(item.sender);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_direct::ClusterDirectLinkConfig;
    use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
    use compact_str::CompactString;
    use gateway_platform::codex_oauth::{
        CodexKernelAccount, CodexKernelSession, CodexOAuthPayload,
    };
    use gateway_store::{RoutingSnapshot, StoreError};
    use http::Response;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixListener};

    struct DummyFleet;
    impl FleetSnapshotStore for DummyFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Ok(Arc::from("codex-slot-tok"))
        }
    }

    fn sample_codex_envelope() -> CodexKernelEnvelope {
        CodexKernelEnvelope {
            body: CodexOAuthPayload {
                model: "gpt-5.3-codex".to_owned(),
                instructions: None,
                input: vec![
                    serde_json::json!({"role":"user","content":[{"type":"input_text","text":"hi"}]}),
                ],
                tools: vec![],
                tool_choice: None,
                parallel_tool_calls: None,
                reasoning: None,
                text: None,
                service_tier: None,
                prompt_cache_key: None,
                include: vec![],
                store: false,
                stream: true,
            },
            headers: BTreeMap::new(),
            stream: true,
            session: CodexKernelSession::default(),
            account: Some(CodexKernelAccount {
                account_ref: "acct-1".to_owned(),
                env_generation: 1,
            }),
            options: None,
        }
    }

    #[tokio::test]
    async fn codex_uds_routes_remote_slot_via_tls13_gate_and_local_slot_via_uds() {
        let (cert, key, pin) = make_mock_gate_tls_identity(8001);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_addr = tcp_listener.local_addr().unwrap();
        let gate_hits = Arc::new(AtomicUsize::new(0));
        let uds_hits = Arc::new(AtomicUsize::new(0));

        let gate_tok = "c".repeat(64);
        let srv_gate_tok = gate_tok.clone();
        let srv_gate_hits = Arc::clone(&gate_hits);
        let gate_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = tcp_listener.accept().await {
                let acc = acceptor.clone();
                let tok = srv_gate_tok.clone();
                let hits = Arc::clone(&srv_gate_hits);
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while tls.read(&mut b).await.unwrap_or(0) == 1 {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                    let parts: Vec<&str> = std::str::from_utf8(&line)
                        .unwrap_or("")
                        .split_whitespace()
                        .collect();
                    if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != tok {
                        let _ = tls.write_all(b"ERR auth\n").await;
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = tls.write_all(b"OK\n").await;
                    let _ = tls.flush().await;
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "gate")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let mut local_sock = std::env::temp_dir().join(format!("cu-{short_id}.s"));
        if local_sock.as_os_str().len() >= 100 {
            local_sock = PathBuf::from("/tmp").join(format!("cu-{short_id}.s"));
        }
        let _ = std::fs::remove_file(&local_sock);
        let uds_listener = UnixListener::bind(&local_sock).unwrap();
        let srv_uds_hits = Arc::clone(&uds_hits);
        let uds_task = tokio::spawn(async move {
            while let Ok((stream, _)) = uds_listener.accept().await {
                let hits = Arc::clone(&srv_uds_hits);
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "uds")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let dialer = Arc::new(ClusterDirectDialer::new());
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-codex-1"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: gate_tok,
            cert_sha256: pin,
        });
        dialer.register_vm_node("codex-remote-1", "node-codex-1");

        let client = CodexUdsClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_direct_dialer(dialer);

        let env = sample_codex_envelope();

        // Remote slot -> TLS 1.3 direct gate
        let remote_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("codex-remote-1"),
            node_key: CompactString::const_new("codex_vm:codex-remote-1"),
            kernel_socket: Some(local_sock.clone()),
            ..Default::default()
        };
        let mut resp_remote = client
            .dispatch_responses(
                &remote_vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_remote.headers.get("x-codex-via").unwrap(), "gate");
        let _ = resp_remote.body.collect_bounded(4096).await.unwrap();
        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);
        assert_eq!(uds_hits.load(Ordering::SeqCst), 0);

        // Local slot (no `node_id`) -> local UnixStream
        let local_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("codex-local-1"),
            node_key: CompactString::const_new("codex_vm:codex-local-1"),
            kernel_socket: Some(local_sock.clone()),
            ..Default::default()
        };
        let mut resp_local = client
            .dispatch_responses(
                &local_vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_local.headers.get("x-codex-via").unwrap(), "uds");
        let _ = resp_local.body.collect_bounded(4096).await.unwrap();
        assert_eq!(uds_hits.load(Ordering::SeqCst), 1);

        gate_task.abort();
        uds_task.abort();
        let _ = std::fs::remove_file(&local_sock);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn checkout_or_dial_drops_dashmap_guard_before_awaiting_sender_ready() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let mut sock_path = std::env::temp_dir().join(format!("cl-{short_id}.s"));
        if sock_path.as_os_str().len() >= 100 {
            sock_path = PathBuf::from("/tmp").join(format!("cl-{short_id}.s"));
        }
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (body_release_tx, body_release_rx) = tokio::sync::oneshot::channel::<()>();
        let srv_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let rx_slot = std::sync::Mutex::new(Some(body_release_rx));
            let svc = service_fn(move |_req: Request<Incoming>| {
                let maybe_rx = rx_slot.lock().unwrap().take();
                async move {
                    let stream = futures_util::stream::once(async move {
                        if let Some(rx) = maybe_rx {
                            let _ = rx.await;
                        }
                        Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(
                            b"event: response.completed\ndata: {}\n\n",
                        )))
                    });
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(http_body_util::StreamBody::new(stream))
                            .unwrap(),
                    )
                }
            });
            let _ = srv_http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });

        let client = Arc::new(CodexUdsClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        ));

        let raw_stream = UnixStream::connect(&sock_path).await.unwrap();
        let (mut sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(raw_stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let first_req = Request::builder()
            .method(Method::POST)
            .uri("/internal/v1/codex/responses")
            .header(HOST, "localhost")
            .header(CONTENT_LENGTH, "2")
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap();
        let first_resp = sender.send_request(first_req).await.unwrap();
        // Put the in-flight HTTP/1.1 sender into the pool so `checkout_or_dial` suspends on `ready().await`.
        client.return_sender(&sock_path, sender);

        let client_checkout = Arc::clone(&client);
        let sock_checkout = sock_path.clone();
        let checkout_fut = async move {
            let mut checked_out = client_checkout
                .checkout_or_dial(&sock_checkout)
                .await
                .unwrap();
            assert!(checked_out.ready().await.is_ok());
        };

        let client_contend = Arc::clone(&client);
        let sock_contend = sock_path.clone();
        let contend_fut = async move {
            tokio::task::yield_now().await;
            // Must not deadlock on DashMap shard lock while `checkout_or_dial` awaits `sender.ready()`.
            assert!(client_contend.pool.get_mut(&sock_contend).is_some());
            let _ = body_release_tx.send(());
            let _ = first_resp.into_body().collect().await.unwrap();
        };

        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(checkout_fut, contend_fut);
        })
        .await
        .expect("pool access deadlocked while checkout_or_dial awaited sender.ready()");

        srv_task.abort();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn codex_uds_discovers_shared_abi2_daemon_and_injects_account_generation() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cxsh-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        let shared_token = "shared-secret-tok-1234";
        std::fs::write(
            run_dir.join("codex-shared-kernel.json"),
            serde_json::json!({
                "socket_path": shared_sock.to_string_lossy(),
                "internal_token": shared_token,
                "max_accounts": 1024
            })
            .to_string(),
        )
        .unwrap();

        let accounts_hits = Arc::new(AtomicUsize::new(0));
        let post_hits = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&shared_sock).unwrap();
        let srv_accounts_hits = Arc::clone(&accounts_hits);
        let srv_post_hits = Arc::clone(&post_hits);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acc_hits = Arc::clone(&srv_accounts_hits);
                let p_hits = Arc::clone(&srv_post_hits);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let acc_hits = Arc::clone(&acc_hits);
                        let p_hits = Arc::clone(&p_hits);
                        async move {
                            let tok = req
                                .headers()
                                .get("x-kin-internal-token")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            if tok != shared_token {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .body(Full::new(Bytes::from_static(b"unauthorized")))
                                        .unwrap(),
                                );
                            }
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                acc_hits.fetch_add(1, Ordering::SeqCst);
                                let body = serde_json::json!({
                                    "registry_state": "ready",
                                    "accounts": [
                                        {"ref": "vm-codex-01", "env_generation": 3, "state": "ready"}
                                    ]
                                })
                                .to_string();
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap());
                            }
                            p_hits.fetch_add(1, Ordering::SeqCst);
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let acct_ref = parsed["account"]["ref"].as_str().unwrap_or("");
                            let env_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                            assert_eq!(acct_ref, "vm-codex-01");
                            assert_eq!(env_gen, 3);
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("x-codex-via", "shared-abi2")
                                .body(Full::new(Bytes::from_static(
                                    b"event: response.completed\ndata: {}\n\n",
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct EmptyTokenFleet;
        impl FleetSnapshotStore for EmptyTokenFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(EmptyTokenFleet),
            Arc::new(ApiDirectClient::default()),
        );
        // Simulate real production state: `vm.kernel_socket` points to nonexistent per-slot path,
        // and `envelope.account` is `None`.
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-codex-01"),
            node_key: CompactString::const_new("codex_vm:vm-codex-01"),
            kernel_socket: Some(project_root.join("vms/vm-codex-01/run/kernel.sock")),
            ..Default::default()
        };
        let mut env = sample_codex_envelope();
        env.account = None;

        let mut resp1 = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("first shared dispatch should succeed");
        assert_eq!(resp1.status, StatusCode::OK);
        assert_eq!(resp1.headers.get("x-codex-via").unwrap(), "shared-abi2");
        let _ = resp1.body.collect_bounded(4096).await.unwrap();

        // Second call reuses cached generation (GET /internal/v1/accounts still called once).
        let mut resp2 = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("second shared dispatch should succeed");
        assert_eq!(resp2.status, StatusCode::OK);
        let _ = resp2.body.collect_bounded(4096).await.unwrap();
        assert_eq!(accounts_hits.load(Ordering::SeqCst), 1);
        assert_eq!(post_hits.load(Ordering::SeqCst), 2);

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn codex_uds_retries_safe_409_generation_mismatch_only_when_upstream_sent_zero() {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let project_root = PathBuf::from("/tmp").join(format!("cx409-{short_id}"));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let shared_sock = run_dir.join("codex-shared-kernel.sock");
        let _ = std::fs::remove_file(&shared_sock);
        std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-409\n").unwrap();

        let live_gen = Arc::new(AtomicUsize::new(1));
        let post_attempts = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&shared_sock).unwrap();
        let srv_gen = Arc::clone(&live_gen);
        let srv_posts = Arc::clone(&post_attempts);
        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lg = Arc::clone(&srv_gen);
                let pa = Arc::clone(&srv_posts);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let lg = Arc::clone(&lg);
                        let pa = Arc::clone(&pa);
                        async move {
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                let g = lg.load(Ordering::SeqCst);
                                let body = serde_json::json!({
                                    "accounts": [{"ref": "vm-01", "env_generation": g}]
                                })
                                .to_string();
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                );
                            }
                            let attempt = pa.fetch_add(1, Ordering::SeqCst) + 1;
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let got_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                            if attempt == 1 {
                                assert_eq!(got_gen, 1);
                                // Bump generation on the daemon and return safe 409 (x-kin-upstream-sent: 0).
                                lg.store(2, Ordering::SeqCst);
                                return Ok(Response::builder()
                                    .status(StatusCode::CONFLICT)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                    )))
                                    .unwrap());
                            }
                            if attempt == 2 {
                                assert_eq!(got_gen, 2);
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(b"ok-after-refresh")))
                                    .unwrap());
                            }
                            // Attempt 3: unsafe 409 (x-kin-upstream-sent: 1) -> must NOT retry!
                            lg.store(3, Ordering::SeqCst);
                            Ok(Response::builder()
                                .status(StatusCode::CONFLICT)
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct FsFleet;
        impl FleetSnapshotStore for FsFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(FsFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-01"),
            node_key: CompactString::const_new("codex_vm:vm-01"),
            ..Default::default()
        };
        let mut env = sample_codex_envelope();
        env.account = None;

        // Safe 409 (upstream_sent=0) -> auto-refreshes gen 1->2 and succeeds!
        let mut resp = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(
            resp.body.collect_bounded(1024).await.unwrap(),
            Bytes::from_static(b"ok-after-refresh")
        );
        assert_eq!(post_attempts.load(Ordering::SeqCst), 2);

        // Unsafe 409 (upstream_sent=1) -> strictly NO retry, returns 409 with preserved body!
        let mut resp_unsafe = client
            .dispatch_responses(
                &vm,
                &env,
                false,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
        assert_eq!(resp_unsafe.status, StatusCode::CONFLICT);
        assert_eq!(post_attempts.load(Ordering::SeqCst), 3);
        let body_unsafe = resp_unsafe.body.collect_bounded(1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body_unsafe)
                .unwrap()
                .contains("account_generation_mismatch")
        );

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[tokio::test]
    async fn shared_codex_unregistered_account_pre_send_404_recovers_or_triggers_transport_failover()
     {
        use http::Response;
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let project_root =
            std::env::temp_dir().join(format!("kin-codex-unreg-{}", uuid::Uuid::new_v4().simple()));
        let run_dir = project_root.join("vms").join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let sock_path = run_dir.join("codex-shared-kernel.sock");
        std::fs::write(
            run_dir.join("codex-shared-kernel.json"),
            r#"{"internal_token":"tok-shared-unreg"}"#,
        )
        .unwrap();

        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let stage = Arc::new(AtomicUsize::new(0));
        let stage_srv = Arc::clone(&stage);

        let srv_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&stage_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        async move {
                            if req.method() == Method::GET
                                && req.uri().path() == "/internal/v1/accounts"
                            {
                                let cur = st.load(Ordering::SeqCst);
                                // Stage 1: vm-transient has finished reconciling; vm-missing is still absent.
                                let body = if cur >= 1 {
                                    r#"{"accounts":[{"ref":"vm-transient","env_generation":3}]}"#
                                } else {
                                    r#"{"accounts":[]}"#
                                };
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::from_static(body.as_bytes())))
                                        .unwrap(),
                                );
                            }
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            let acct = val["account"]["ref"].as_str().unwrap_or("");
                            let env_gen = val["account"]["env_generation"].as_u64().unwrap_or(0);
                            if acct == "vm-transient" {
                                let cur = st.fetch_add(1, Ordering::SeqCst);
                                if cur == 0 {
                                    return Ok(Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .header("x-kin-upstream-sent", "0")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                        )))
                                        .unwrap());
                                }
                                assert_eq!(env_gen, 3);
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(b"ok-after-reconcile")))
                                    .unwrap());
                            }
                            if acct == "vm-missing" {
                                return Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                    )))
                                    .unwrap());
                            }
                            // Upstream-sent=1 404 (e.g. OpenAI model_not_found) -> must pass through verbatim!
                            Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"model_not_found","message":"upstream 404"}}"#,
                                )))
                                .unwrap())
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        struct SimpleFleet;
        impl FleetSnapshotStore for SimpleFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                std::fs::read_to_string(path)
                    .map(Arc::from)
                    .map_err(|e| StoreError::NotFound(e.to_string()))
            }
        }

        let client = CodexUdsClient::new(
            project_root.clone(),
            Arc::new(SimpleFleet),
            Arc::new(ApiDirectClient::default()),
        );
        let mut env = sample_codex_envelope();
        env.account = None;

        // 1) Transient startup reconcile race recovers transparently on single re-probe.
        let vm_transient = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-transient"),
            node_key: CompactString::const_new("codex_vm:vm-transient"),
            ..Default::default()
        };
        let mut resp_ok = client
            .dispatch_responses(
                &vm_transient,
                &env,
                false,
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("transient unregistered account should recover after reconcile");
        assert_eq!(resp_ok.status, StatusCode::OK);
        assert_eq!(
            resp_ok.body.collect_bounded(1024).await.unwrap(),
            Bytes::from_static(b"ok-after-reconcile")
        );

        // 2) Persistently unregistered account surfaces UpstreamTransportKind::Connect for slot failover.
        let vm_missing = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-missing"),
            node_key: CompactString::const_new("codex_vm:vm-missing"),
            ..Default::default()
        };
        let err = client
            .dispatch_responses(
                &vm_missing,
                &env,
                false,
                Duration::from_millis(200),
                Duration::from_secs(1),
            )
            .await
            .err()
            .expect("unregistered account must surface pre-send transport error for failover");
        assert!(
            matches!(
                err,
                GatewayError::Upstream(ref msg) if msg.contains("not registered yet")
            ),
            "expected GatewayError::Upstream(not registered yet), got: {err:?}"
        );

        // 3) Upstream 404 (`x-kin-upstream-sent: 1`) is preserved verbatim without retry or transport conversion.
        let vm_upstream_404 = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-upstream-404"),
            node_key: CompactString::const_new("codex_vm:vm-upstream-404"),
            ..Default::default()
        };
        let mut resp_404 = client
            .dispatch_responses(
                &vm_upstream_404,
                &env,
                false,
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .await
            .expect("upstream 404 must pass through");
        assert_eq!(resp_404.status, StatusCode::NOT_FOUND);
        let body_404 = resp_404.body.collect_bounded(1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body_404)
                .unwrap()
                .contains("model_not_found")
        );

        srv_task.abort();
        let _ = std::fs::remove_dir_all(&project_root);
    }
}
