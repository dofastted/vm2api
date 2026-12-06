//! `CragGeminiClient` — UDS and HTTP client for `CRAGGemini` (`/internal/v1/messages` &
//! `/internal/v1/accounts/<id>/messages`), plus optional raw Gemini HTTP mock bridge.

use crate::api_direct::{ApiDirectClient, UpstreamTlsMode};
use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{HEADER_INTERNAL_TOKEN, HEADER_KIN_INTERNAL_TOKEN};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use gateway_platform::OutboundRequest;
use gateway_platform::gemini_native::GeminiNativePayload;
use gateway_store::{ApiEndpointRecord, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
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
        }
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
            let mut hdrs = outbound.headers.clone();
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
            };
            let resp = self
                .http_bridge
                .dispatch_typed_http(
                    &ep,
                    outbound.endpoint_path.as_str(),
                    model,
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

        let stream =
            match tokio::time::timeout(self.connect_timeout, UnixStream::connect(&sock_path)).await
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

        let (mut sender, conn) = http1::Builder::new()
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

        let mut req_builder = Request::builder()
            .method(Method::POST)
            .uri(outbound.endpoint_path.as_str())
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, envelope_bytes.len().to_string());

        for (k, v) in &outbound.headers {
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
}

fn v_is_http_dataplane(vm: Option<&VmRuntimeRecord>, url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && vm.is_some_and(|v| {
            v.dataplane.eq_ignore_ascii_case("http")
                || v.dataplane.eq_ignore_ascii_case("http_mock")
                || v.dataplane.eq_ignore_ascii_case("acp_http")
        })
}
