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
    CODEX_KERNEL_RESPONSES_PACKED_PATH, CODEX_KERNEL_RESPONSES_PATH, CodexKernelEnvelope,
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
        let payload_bytes = Bytes::from(
            serde_json::to_vec(envelope)
                .map_err(|e| GatewayError::Upstream(format!("serialize codex envelope: {e}")))?,
        );
        self.send_uds_post_bytes(
            vm,
            path,
            payload_bytes,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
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
        let path = format!("/internal/v1/accounts/{acct_clean}/ops/{op_clean}");
        let mut env_obj = serde_json::Map::new();
        env_obj.insert(
            "env_generation".to_owned(),
            serde_json::Value::from(env_generation.max(1)),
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
            serde_json::to_vec(&serde_json::Value::Object(env_obj)).map_err(|e| {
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

        self.send_uds_post_bytes(
            vm,
            &path,
            envelope_bytes,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    async fn send_uds_post_bytes(
        &self,
        vm: &VmRuntimeRecord,
        path: &str,
        payload_bytes: Bytes,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CodexUpstreamResponse, GatewayError> {
        let sock_path = self.resolve_socket_path(vm);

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

        let (mut sender, via_direct_gate) = self.checkout_or_dial_vm(vm, &sock_path).await?;
        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload_bytes.len().to_string());
        if via_direct_gate {
            req_builder = req_builder.header(CONNECTION, "close");
        }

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
        if !via_direct_gate && sender.is_ready() {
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
}
