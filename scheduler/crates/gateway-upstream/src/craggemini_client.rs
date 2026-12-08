//! `CragGeminiClient` — UDS and HTTP client for `CRAGGemini` (`/internal/v1/messages` &
//! `/internal/v1/accounts/<id>/messages`), plus optional raw Gemini HTTP mock bridge.

use crate::api_direct::{ApiDirectClient, UpstreamTlsMode};
use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use gateway_platform::OutboundRequest;
use gateway_platform::gemini_native::GeminiNativePayload;
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use http_body_util::Full;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;

pub struct CragGeminiResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: CodexBodyStream,
}

pub struct CragGeminiClient {
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    http_bridge: Arc<ApiDirectClient>,
    connect_timeout: Duration,
    direct_dialer: Option<Arc<ClusterDirectDialer>>,
}

impl CragGeminiClient {
    pub fn new(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        http_bridge: Arc<ApiDirectClient>,
    ) -> Self {
        Self {
            project_root,
            fleet_store,
            http_bridge,
            connect_timeout: Duration::from_secs(10),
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

    pub async fn dispatch_gemini(
        &self,
        vm: Option<&VmRuntimeRecord>,
        outbound: &OutboundRequest<GeminiNativePayload>,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let model = outbound
            .payload
            .model
            .clone()
            .unwrap_or_else(|| "gemini-2.5-pro".to_owned());

        // 1. Optional raw Gemini HTTP mock URL (`KIN_GEMINI_MOCK_HTTP_URL`), e.g. `cli-replay serve`
        //    capturing sanitized `GeminiNativePayload` on `/v1beta/models/<model>:streamGenerateContent?alt=sse`.
        if let Ok(raw_mock) = std::env::var("KIN_GEMINI_MOCK_HTTP_URL") {
            let trimmed = raw_mock.trim();
            if !trimmed.is_empty() {
                let body_bytes =
                    Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                        GatewayError::Upstream(format!("serialize gemini payload: {e}"))
                    })?);
                let ep = ApiEndpointRecord {
                    id: vm
                        .map(|v| v.vm_id.clone())
                        .unwrap_or_else(|| "gemini_mock".into()),
                    node_key: vm
                        .map(|v| v.node_key.clone())
                        .unwrap_or_else(|| "gemini_env:mock".into()),
                    base_url: trimmed.to_owned(),
                    api_key: String::new(),
                    protocol: "gemini".into(),
                    proxy_url: None,
                    headers: BTreeMap::new(),
                    body_policy: None,
                    model_map: BTreeMap::new(),
                    enabled: true,
                    ..Default::default()
                };
                let path = format!("/v1beta/models/{model}:streamGenerateContent?alt=sse");
                let resp = self
                    .http_bridge
                    .dispatch_typed_http(
                        &ep,
                        &path,
                        model,
                        body_bytes,
                        HeaderMap::new(),
                        UpstreamTlsMode::Default,
                        first_byte_timeout,
                        stream_idle_timeout,
                    )
                    .await?;
                return Ok(CragGeminiResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: CodexBodyStream::Http(resp.body),
                });
            }
        }

        let envelope_bytes =
            match &outbound.transport_envelope {
                Some(env) => Bytes::from(serde_json::to_vec(env).map_err(|e| {
                    GatewayError::Upstream(format!("serialize craggemini envelope: {e}"))
                })?),
                None => Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                    GatewayError::Upstream(format!("serialize gemini payload: {e}"))
                })?),
            };

        self.dispatch_raw_json(
            vm,
            outbound.endpoint_path.as_str(),
            &model,
            envelope_bytes,
            &outbound.headers,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    /// Dispatch Gemini / Antigravity Images (`POST /internal/v1/accounts/<id>/images/{generations,edits}`)
    /// matching `CragGemini` & `src/lib/gemini/handle-images.mjs`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_images(
        &self,
        vm: Option<&VmRuntimeRecord>,
        kind: &str,
        payload: &serde_json::Value,
        headers: &HeaderMap,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let op = if kind == "edits" {
            "edits"
        } else {
            "generations"
        };
        let acct = vm
            .and_then(|v| v.account_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let endpoint_path = match acct {
            Some(id) => format!("/internal/v1/accounts/{id}/images/{op}"),
            None => format!("/internal/v1/images/{op}"),
        };
        let model = payload
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("gemini-3.1-flash-image");
        let body_bytes = Bytes::from(serde_json::to_vec(payload).map_err(|e| {
            GatewayError::Upstream(format!("serialize gemini images payload: {e}"))
        })?);
        self.dispatch_raw_json(
            vm,
            &endpoint_path,
            model,
            body_bytes,
            headers,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_raw_json(
        &self,
        vm: Option<&VmRuntimeRecord>,
        endpoint_path: &str,
        model: &str,
        envelope_bytes: Bytes,
        extra_headers: &HeaderMap,
        first_byte_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Result<CragGeminiResponse, GatewayError> {
        let internal_token = vm
            .and_then(|v| v.worker_token_file.as_deref())
            .and_then(|p| self.fleet_store.read_token_cached(p).ok())
            .or_else(|| {
                std::env::var("KIN_CRAGGEMINI_INTERNAL_TOKEN")
                    .or_else(|_| std::env::var("KIN_INTERNAL_TOKEN"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| Arc::from(s.trim()))
            });

        // 2. Check if `CRAGGemini` (or `cli-replay acp-mock`) is configured over HTTP URL.
        let http_env_url = std::env::var("KIN_CRAGGEMINI_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                vm.and_then(|v| v.proxy_url.clone())
                    .filter(|u| v_is_http_dataplane(vm, u))
            });

        if let Some(base_url) = http_env_url {
            let mut hdrs = extra_headers.clone();
            if let Some(tok) = internal_token.as_deref() {
                if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                    hdrs.insert(HEADER_KIN_INTERNAL_TOKEN, hv.clone());
                    hdrs.insert(HEADER_INTERNAL_TOKEN, hv);
                }
            }
            let ep = ApiEndpointRecord {
                id: vm
                    .map(|v| v.vm_id.clone())
                    .unwrap_or_else(|| "craggemini".into()),
                node_key: vm
                    .map(|v| v.node_key.clone())
                    .unwrap_or_else(|| "gemini_env:http".into()),
                base_url,
                api_key: String::new(),
                protocol: "craggemini_internal".into(),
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
                    endpoint_path,
                    model.to_owned(),
                    envelope_bytes,
                    hdrs,
                    UpstreamTlsMode::Default,
                    first_byte_timeout,
                    stream_idle_timeout,
                )
                .await?;
            return Ok(CragGeminiResponse {
                status: resp.status,
                headers: resp.headers,
                body: CodexBodyStream::Http(resp.body),
            });
        }

        // 3. Default UDS dispatch to `CRAGGemini` socket.
        let sock_path = vm
            .and_then(|v| v.kernel_socket.clone())
            .or_else(|| {
                std::env::var("KIN_CRAGGEMINI_SOCKET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| {
                self.project_root
                    .join("data")
                    .join("run")
                    .join("craggemini.sock")
            });

        let (mut sender, via_direct_gate) = self.dial_gemini_http1_sender(vm, &sock_path).await?;

        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(endpoint_path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, envelope_bytes.len().to_string());
        if via_direct_gate {
            req_builder = req_builder.header(CONNECTION, "close");
        }

        for (k, v) in extra_headers {
            req_builder = req_builder.header(k, v);
        }
        if let Some(tok) = internal_token.as_deref() {
            if let Ok(hv) = HeaderValue::from_str(tok.trim()) {
                req_builder = req_builder
                    .header(HEADER_KIN_INTERNAL_TOKEN, hv.clone())
                    .header(HEADER_INTERNAL_TOKEN, hv);
            }
        }

        let http_req = req_builder
            .body(Full::new(envelope_bytes))
            .map_err(|e| GatewayError::Upstream(format!("build craggemini UDS request: {e}")))?;

        let send_fut = sender.send_request(http_req);
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("craggemini UDS send failed: {e}"),
                ))
            })?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Connect,
                        format!("craggemini UDS send failed: {e}"),
                    )));
                }
                Err(_) => {
                    return Err(GatewayError::from(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "craggemini UDS first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    )));
                }
            }
        };

        let (parts, incoming) = resp.into_parts();
        Ok(CragGeminiResponse {
            status: parts.status,
            headers: parts.headers,
            body: CodexBodyStream::Uds {
                incoming,
                idle_timeout: stream_idle_timeout,
                finished: false,
            },
        })
    }

    async fn dial_gemini_http1_sender(
        &self,
        vm: Option<&VmRuntimeRecord>,
        sock_path: &std::path::Path,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), GatewayError> {
        if let (Some(vm_rec), Some(dialer)) = (vm, &self.direct_dialer) {
            let gate_timeout = self
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(
                    &self.project_root,
                    vm_rec,
                    GateSocketKind::Kernel,
                    gate_timeout,
                )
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
                                "craggemini gate handshake failed: {e}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                        }
                    }
                }
                DirectSlotDialOutcome::FallbackLocalUds { .. } => {}
            }
        }

        let stream = match tokio::time::timeout(
            self.connect_timeout,
            UnixStream::connect(sock_path),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("connect craggemini UDS {} failed: {e}", sock_path.display()),
                )));
            }
            Err(_) => {
                return Err(GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!("connect craggemini UDS {} timed out", sock_path.display()),
                )));
            }
        };

        let (sender, conn) = http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                GatewayError::from(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("craggemini UDS handshake failed: {e}"),
                ))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok((sender, false))
    }
}

fn v_is_http_dataplane(vm: Option<&VmRuntimeRecord>, url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && vm.is_some_and(|v| {
            v.dataplane.eq_ignore_ascii_case("http")
                || v.dataplane.eq_ignore_ascii_case("http_mock")
                || v.dataplane.eq_ignore_ascii_case("acp_http")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_direct::ClusterDirectLinkConfig;
    use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
    use compact_str::CompactString;
    use gateway_store::{RoutingSnapshot, StoreError};
    use http::Response;
    use hyper::body::Incoming;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
            Ok(Arc::from("gemini-slot-tok"))
        }
    }

    #[tokio::test]
    async fn craggemini_client_dispatches_remote_slot_via_tls13_direct_gate() {
        let (cert, key, pin) = make_mock_gate_tls_identity(9001);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_addr = tcp_listener.local_addr().unwrap();
        let gate_hits = Arc::new(AtomicUsize::new(0));

        let gate_tok = "m".repeat(64);
        let srv_tok = gate_tok.clone();
        let srv_hits = Arc::clone(&gate_hits);
        let gate_task = tokio::spawn(async move {
            if let Ok((tcp, _)) = tcp_listener.accept().await {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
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
                if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != srv_tok {
                    let _ = tls.write_all(b"ERR auth\n").await;
                    return;
                }
                srv_hits.fetch_add(1, Ordering::SeqCst);
                let _ = tls.write_all(b"OK\n").await;
                let _ = tls.flush().await;
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-gemini-via", "gate")
                            .body(Full::new(Bytes::from_static(
                                b"data: {\"candidates\":[]}\n\n",
                            )))
                            .unwrap(),
                    )
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            }
        });

        let dialer = Arc::new(ClusterDirectDialer::new());
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-gem-1"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: gate_tok,
            cert_sha256: pin,
        });

        // Relay socket path `<socket_dir>/<node_id>/slots/<vm_id>/kernel.sock` resolves `node-gem-1`!
        let relay_sock_path =
            PathBuf::from("/virtual/cluster/node-gem-1/slots/gem-vm-1/kernel.sock");
        let vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-vm-1"),
            node_key: CompactString::const_new("claude_vm:gem-vm-1"),
            kernel_socket: Some(relay_sock_path),
            ..Default::default()
        };

        let client = CragGeminiClient::new(
            std::env::temp_dir(),
            Arc::new(DummyFleet),
            Arc::new(ApiDirectClient::default()),
        )
        .with_direct_dialer(dialer);

        let outbound = OutboundRequest {
            endpoint_path: CompactString::const_new("/internal/v1/messages"),
            headers: HeaderMap::new(),
            payload: GeminiNativePayload {
                model: Some("gemini-2.5-pro".to_owned()),
                contents: vec![serde_json::json!({"role":"user","parts":[{"text":"hi"}]})],
                ..Default::default()
            },
            transport_envelope: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
        };

        let mut resp = client
            .dispatch_gemini(
                Some(&vm),
                &outbound,
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
            .expect("gemini direct gate dispatch should succeed");
        assert_eq!(resp.headers.get("x-gemini-via").unwrap(), "gate");
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("candidates"));
        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);

        gate_task.abort();
    }
}
