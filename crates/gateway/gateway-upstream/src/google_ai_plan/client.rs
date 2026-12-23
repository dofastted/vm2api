//! Pooled HTTP client for official Google AI Plan Interactions API (`:createPerUserQuota`).
//!
//! Features:
//! - Pooled `reqwest::Client` per normalized proxy (`direct`, `socks5h://`, `http://`, `https://`).
//! - Injects plain `Authorization: Bearer <access_token>` (NO `DPoP` header on model API calls),
//!   configured `User-Agent`, `Accept: text/event-stream`, `Content-Type: application/json`, and
//!   validated `custom_headers`.
//! - Header-only timeout (`header_timeout_ms`) + body stream idle timeout (`stream_idle_timeout_ms`).
//! - Single 401 force-refresh retry; marks account `reauth_required` if still 401 after refresh.
//! - Supports both canonical `GoogleInteractionsPayload` (from `unified.rs`) and native `pi`
//!   Interactions JSON pass-through/rewritten requests, plus proxy probe and test chat helpers.

use crate::api_direct::ApiDirectBodyStream;
use crate::codex_uds::CodexBodyStream;
use crate::error::GatewayError;
use crate::google_ai_plan::oauth::GoogleAiPlanOAuthError;
use crate::google_ai_plan::store::{GoogleAiPlanStore, normalize_proxy_url};
use bytes::Bytes;
use dashmap::DashMap;
use gateway_platform::google_interactions::{
    ClassifiedGoogleInteractionsError, GoogleAiPlanConfig, GoogleAiPlanModelSpec,
    GoogleInteractionsPayload, GoogleInteractionsUpstreamEventDecoder,
    clamp_google_ai_plan_thinking_level, classify_google_interactions_error,
    resolve_google_ai_plan_model, rewrite_native_interactions_request,
};
use gateway_platform::{OutboundRequest, UpstreamEventDecoder};
use gateway_store::FleetSnapshotStore;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, USER_AGENT};
use http::{HeaderMap, StatusCode};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_POOLED_CLIENTS: usize = 256;

pub struct GoogleInteractionsHttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: CodexBodyStream,
    pub model: String,
    /// Single-pass official `pi#12614` error classification populated on non-2xx responses
    /// while `body` preserves the exact upstream Google bytes (including `google.rpc.*` details).
    pub classified_error: Option<ClassifiedGoogleInteractionsError>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GoogleAiPlanProbeResult {
    pub ok: bool,
    pub env_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_configured: Option<bool>,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GoogleAiPlanTestChatResult {
    pub ok: bool,
    pub env_id: String,
    pub model: String,
    pub transport: &'static str,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct GoogleAiPlanClient {
    store: Arc<GoogleAiPlanStore>,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    clients: DashMap<String, reqwest::Client>,
}

impl GoogleAiPlanClient {
    pub fn new(
        store: Arc<GoogleAiPlanStore>,
        fleet_store: Arc<dyn FleetSnapshotStore>,
    ) -> Arc<Self> {
        store.set_fleet_store(Arc::clone(&fleet_store));
        Arc::new(Self {
            store,
            fleet_store,
            clients: DashMap::new(),
        })
    }

    pub fn store(&self) -> &Arc<GoogleAiPlanStore> {
        &self.store
    }

    /// Reads the live `GoogleAiPlanConfig` from `routing.json` (`FleetSnapshotStore::routing()`).
    pub fn current_config(&self) -> GoogleAiPlanConfig {
        let routing = self
            .fleet_store
            .routing_for_vendor(self.fleet_store.routing(), "google");
        GoogleAiPlanConfig::from_routing_json(&routing.raw)
    }

    /// Returns a pooled `reqwest::Client` for the given optional proxy URL (`None` = direct).
    pub fn http_client_for_proxy(
        &self,
        proxy_url: Option<&str>,
    ) -> Result<reqwest::Client, String> {
        let key = match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => normalize_proxy_url(raw)?,
            None => "direct".to_owned(),
        };

        if let Some(existing) = self.clients.get(&key) {
            return Ok(existing.clone());
        }

        let mut builder = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none());

        if key != "direct" {
            let proxy =
                reqwest::Proxy::all(&key).map_err(|e| format!("invalid proxy '{key}': {e}"))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|e| format!("build reqwest client: {e}"))?;

        if self.clients.len() >= MAX_POOLED_CLIENTS {
            if let Some(first_key) = self.clients.iter().next().map(|e| e.key().clone()) {
                self.clients.remove(&first_key);
            }
        }
        self.clients.insert(key, client.clone());
        Ok(client)
    }

    /// Dispatches a canonical [`GoogleInteractionsPayload`] built by `GoogleInteractionsBuilder`.
    pub async fn dispatch_interactions(
        &self,
        env_id: &str,
        outbound: &OutboundRequest<GoogleInteractionsPayload>,
        config_override: Option<&GoogleAiPlanConfig>,
        proxy_override: Option<&str>,
        first_byte_timeout: Option<Duration>,
        stream_idle_timeout: Option<Duration>,
    ) -> Result<GoogleInteractionsHttpResponse, GatewayError> {
        let cfg = config_override
            .cloned()
            .unwrap_or_else(|| self.current_config());
        let body_bytes = Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
            GatewayError::Upstream(format!("serialize google interactions payload: {e}"))
        })?);

        self.dispatch_raw_interactions_bytes(
            env_id,
            &outbound.payload.model,
            body_bytes,
            &outbound.headers,
            &cfg,
            proxy_override,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    /// Validates, rewrites (system prompt, UA, custom headers, thinking clamp, `store: false`),
    /// and dispatches a direct `pi` / Google Interactions API JSON request.
    pub async fn dispatch_native_interactions(
        &self,
        env_id: &str,
        raw_body: &[u8],
        config_override: Option<&GoogleAiPlanConfig>,
        proxy_override: Option<&str>,
    ) -> Result<
        (
            GoogleInteractionsHttpResponse,
            &'static GoogleAiPlanModelSpec,
            bool,
        ),
        GatewayError,
    > {
        let cfg = config_override
            .cloned()
            .unwrap_or_else(|| self.current_config());
        let (rewritten_bytes, spec, client_stream) =
            rewrite_native_interactions_request(raw_body, &cfg).map_err(|msg| {
                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(msg))
            })?;
        let resp = self
            .dispatch_prewritten_native_interactions(
                env_id,
                spec.id,
                Bytes::from(rewritten_bytes),
                Some(&cfg),
                proxy_override,
            )
            .await?;
        Ok((resp, spec, client_stream))
    }

    /// Dispatches an already-validated and rewritten native Google Interactions JSON payload
    /// without parsing or rewriting the request body a second time.
    pub async fn dispatch_prewritten_native_interactions(
        &self,
        env_id: &str,
        model_id: &str,
        rewritten_body: Bytes,
        config_override: Option<&GoogleAiPlanConfig>,
        proxy_override: Option<&str>,
    ) -> Result<GoogleInteractionsHttpResponse, GatewayError> {
        self.dispatch_prewritten_native_interactions_with_timeouts(
            env_id,
            model_id,
            rewritten_body,
            config_override,
            proxy_override,
            None,
            None,
        )
        .await
    }

    /// Dispatches an already-validated and rewritten native Google Interactions JSON payload
    /// with explicit first-byte/header deadline and body stream idle timeout overrides.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_prewritten_native_interactions_with_timeouts(
        &self,
        env_id: &str,
        model_id: &str,
        rewritten_body: Bytes,
        config_override: Option<&GoogleAiPlanConfig>,
        proxy_override: Option<&str>,
        first_byte_timeout: Option<Duration>,
        stream_idle_timeout: Option<Duration>,
    ) -> Result<GoogleInteractionsHttpResponse, GatewayError> {
        let cfg = config_override
            .cloned()
            .unwrap_or_else(|| self.current_config());
        let headers = cfg.build_request_headers().map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(e.to_string()))
        })?;
        self.dispatch_raw_interactions_bytes(
            env_id,
            model_id,
            rewritten_body,
            &headers,
            &cfg,
            proxy_override,
            first_byte_timeout,
            stream_idle_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_raw_interactions_bytes(
        &self,
        env_id: &str,
        model_id: &str,
        body_bytes: Bytes,
        base_headers: &HeaderMap,
        cfg: &GoogleAiPlanConfig,
        proxy_override: Option<&str>,
        first_byte_timeout: Option<Duration>,
        stream_idle_timeout: Option<Duration>,
    ) -> Result<GoogleInteractionsHttpResponse, GatewayError> {
        let header_timeout =
            first_byte_timeout.unwrap_or_else(|| Duration::from_millis(cfg.header_timeout_ms));
        let idle_timeout = stream_idle_timeout
            .unwrap_or_else(|| Duration::from_millis(cfg.stream_idle_timeout_ms));
        let call_deadline = tokio::time::Instant::now() + header_timeout;

        let proxy_url = tokio::time::timeout_at(
            call_deadline,
            self.store.resolve_proxy_url(env_id, proxy_override),
        )
        .await
        .map_err(|_| {
            GatewayError::UpstreamTimeout(format!(
                "Google proxy lookup timed out after {}ms",
                header_timeout.as_millis()
            ))
        })?
        .map_err(|e| GatewayError::Upstream(format!("resolve proxy for '{env_id}': {e}")))?;
        let http_client = self
            .http_client_for_proxy(proxy_url.as_deref())
            .map_err(|e| GatewayError::Upstream(format!("proxy client init failed: {e}")))?;

        let endpoint_url = cfg.interactions_endpoint_url();

        const MAX_GAP_ERROR_BODY_BYTES: usize = 256 * 1024;

        async fn read_bounded_error_text(
            mut resp: reqwest::Response,
            max_bytes: usize,
            deadline: tokio::time::Instant,
            total_timeout: Duration,
        ) -> Result<String, GatewayError> {
            tokio::time::timeout_at(deadline, async {
                let mut buf: Vec<u8> = Vec::new();
                while let Ok(Some(chunk)) = resp.chunk().await {
                    let rem = max_bytes.saturating_sub(buf.len());
                    if rem == 0 {
                        break;
                    }
                    let take = chunk.len().min(rem);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < chunk.len() || buf.len() >= max_bytes {
                        break;
                    }
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
            .await
            .map_err(|_| {
                GatewayError::UpstreamTimeout(format!(
                    "Google error response body timed out after {}ms",
                    total_timeout.as_millis()
                ))
            })
        }

        let mut force_refresh = false;
        for attempt in 0..2 {
            if call_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero()
            {
                return Err(GatewayError::UpstreamTimeout(format!(
                    "Google response headers timed out after {}ms",
                    header_timeout.as_millis()
                )));
            }
            let access_token = tokio::time::timeout_at(
                call_deadline,
                self.store
                    .get_valid_access_token(env_id, &http_client, cfg, force_refresh),
            )
            .await
            .map_err(|_| {
                GatewayError::UpstreamTimeout(format!(
                    "Google OAuth token refresh timed out after {}ms",
                    header_timeout.as_millis()
                ))
            })?
            .map_err(map_oauth_error_to_gateway)?;

            let mut req_headers = base_headers.clone();
            if !req_headers.contains_key(USER_AGENT) {
                if let Ok(ua) = HeaderValue::from_str(&cfg.user_agent) {
                    req_headers.insert(USER_AGENT, ua);
                }
            }
            req_headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
            req_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let bearer = HeaderValue::from_str(&format!("Bearer {access_token}"))
                .map_err(|e| GatewayError::Upstream(format!("invalid bearer token header: {e}")))?;
            req_headers.insert(AUTHORIZATION, bearer);

            // Header-only timeout: wait for response headers under shared `call_deadline`,
            // while body chunks use `idle_timeout` independently (matching pi#12614).
            let send_fut = http_client
                .post(&endpoint_url)
                .headers(req_headers)
                .body(body_bytes.clone())
                .send();
            let resp = match tokio::time::timeout_at(call_deadline, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(if e.is_timeout() {
                        GatewayError::UpstreamTimeout(format!(
                            "Google Interactions HTTP request timed out: {e}"
                        ))
                    } else {
                        GatewayError::Upstream(format!(
                            "Google Interactions HTTP request failed: {e}"
                        ))
                    });
                }
                Err(_) => {
                    return Err(GatewayError::UpstreamTimeout(format!(
                        "Google response headers timed out after {}ms",
                        header_timeout.as_millis()
                    )));
                }
            };

            let status = resp.status();
            let headers = copy_reqwest_headers(resp.headers());

            // Single 401 force-refresh retry.
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                force_refresh = true;
                continue;
            }

            if !status.is_success() {
                let raw_err = read_bounded_error_text(
                    resp,
                    MAX_GAP_ERROR_BODY_BYTES,
                    call_deadline,
                    header_timeout,
                )
                .await?;
                let classified = classify_google_interactions_error(
                    status.as_u16(),
                    &headers,
                    &raw_err,
                    model_id,
                );
                if matches!(
                    classified.kind,
                    gateway_platform::google_interactions::GoogleInteractionsErrorKind::ReauthRequired
                ) {
                    let _ = tokio::time::timeout_at(
                        call_deadline,
                        self.store
                            .mark_reauth_required(env_id, &classified.message),
                    )
                    .await;
                }
                // Preserve exact raw Google response body (including `google.rpc.*` details) so
                // downstream classifiers and native `pi` clients never suffer double-wrapping.
                return Ok(GoogleInteractionsHttpResponse {
                    status,
                    headers,
                    body: CodexBodyStream::Http(ApiDirectBodyStream::from_bytes(Bytes::from(
                        raw_err,
                    ))),
                    model: model_id.to_owned(),
                    classified_error: Some(classified),
                });
            }

            return Ok(GoogleInteractionsHttpResponse {
                status,
                headers,
                body: CodexBodyStream::Http(ApiDirectBodyStream::from_reqwest_response(
                    resp,
                    idle_timeout,
                )),
                model: model_id.to_owned(),
                classified_error: None,
            });
        }

        Err(GatewayError::Upstream(
            "Google Interactions request exhausted authentication retries".to_owned(),
        ))
    }

    /// Probes proxy connectivity & TLS reachability to the configured Google AI Plan base URL.
    pub async fn probe_account_proxy(
        &self,
        env_id: &str,
        config_override: Option<&GoogleAiPlanConfig>,
    ) -> GoogleAiPlanProbeResult {
        let started = Instant::now();
        let cfg = config_override
            .cloned()
            .unwrap_or_else(|| self.current_config());
        let proxy_url = match self.store.resolve_proxy_url_fresh(env_id, None).await {
            Ok(p) => p,
            Err(e) => {
                return GoogleAiPlanProbeResult {
                    ok: false,
                    env_id: env_id.to_owned(),
                    proxy_configured: None,
                    latency_ms: started.elapsed().as_millis() as u64,
                    status: None,
                    error: Some(e),
                };
            }
        };
        let proxy_configured = Some(proxy_url.is_some());
        let http_client = match self.http_client_for_proxy(proxy_url.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                return GoogleAiPlanProbeResult {
                    ok: false,
                    env_id: env_id.to_owned(),
                    proxy_configured,
                    latency_ms: started.elapsed().as_millis() as u64,
                    status: None,
                    error: Some(e),
                };
            }
        };

        let probe_url = format!("{}/models", cfg.base_url.trim_end_matches('/'));
        match tokio::time::timeout(
            Duration::from_secs(15),
            http_client
                .get(&probe_url)
                .header(USER_AGENT, &cfg.user_agent)
                .send(),
        )
        .await
        {
            Ok(Ok(resp)) => GoogleAiPlanProbeResult {
                ok: true,
                env_id: env_id.to_owned(),
                proxy_configured,
                latency_ms: started.elapsed().as_millis() as u64,
                status: Some(resp.status().as_u16()),
                error: None,
            },
            Ok(Err(e)) => GoogleAiPlanProbeResult {
                ok: false,
                env_id: env_id.to_owned(),
                proxy_configured,
                latency_ms: started.elapsed().as_millis() as u64,
                status: None,
                error: Some(e.to_string()),
            },
            Err(_) => GoogleAiPlanProbeResult {
                ok: false,
                env_id: env_id.to_owned(),
                proxy_configured,
                latency_ms: started.elapsed().as_millis() as u64,
                status: None,
                error: Some("proxy probe timed out after 15s".to_owned()),
            },
        }
    }

    /// Executes an end-to-end test chat directly over the official Google AI Plan Interactions API.
    pub async fn run_test_chat(
        &self,
        env_id: &str,
        raw_model: &str,
        prompt: &str,
        thinking_level: Option<&str>,
        config_override: Option<&GoogleAiPlanConfig>,
    ) -> GoogleAiPlanTestChatResult {
        let started = Instant::now();
        let cfg = config_override
            .cloned()
            .unwrap_or_else(|| self.current_config());
        let (spec, implied) = match resolve_google_ai_plan_model(raw_model) {
            Some(found) => found,
            None => {
                return GoogleAiPlanTestChatResult {
                    ok: false,
                    env_id: env_id.to_owned(),
                    model: raw_model.to_owned(),
                    transport: "google_ai_plan",
                    latency_ms: started.elapsed().as_millis() as u64,
                    text: None,
                    thinking: None,
                    usage: None,
                    status: Some(400),
                    error: Some(format!(
                        "{raw_model} is not available on the Google AI Ultra plan"
                    )),
                };
            }
        };
        let level = clamp_google_ai_plan_thinking_level(spec, thinking_level.or(implied));
        let payload = GoogleInteractionsPayload {
            model: spec.id.to_owned(),
            store: false,
            stream: true,
            system_instruction: cfg.apply_system_prompt_rewrite(None),
            tools: None,
            generation_config: Some(json!({
                "thinking_level": level,
                "thinking_summaries": "auto",
                "max_output_tokens": 1024,
            })),
            input: vec![json!({
                "type": "user_input",
                "content": [{ "type": "text", "text": prompt }],
            })],
        };
        let headers = match cfg.build_request_headers() {
            Ok(h) => h,
            Err(e) => {
                return GoogleAiPlanTestChatResult {
                    ok: false,
                    env_id: env_id.to_owned(),
                    model: spec.id.to_owned(),
                    transport: "google_ai_plan",
                    latency_ms: started.elapsed().as_millis() as u64,
                    text: None,
                    thinking: None,
                    usage: None,
                    status: Some(400),
                    error: Some(e.to_string()),
                };
            }
        };
        let outbound = OutboundRequest {
            payload,
            headers,
            endpoint_path: compact_str::CompactString::const_new(
                gateway_platform::google_interactions::INTERACTIONS_CREATE_PATH,
            ),
            transport_envelope: None,
        };

        let mut resp = match self
            .dispatch_interactions(env_id, &outbound, Some(&cfg), None, None, None)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return GoogleAiPlanTestChatResult {
                    ok: false,
                    env_id: env_id.to_owned(),
                    model: spec.id.to_owned(),
                    transport: "google_ai_plan",
                    latency_ms: started.elapsed().as_millis() as u64,
                    text: None,
                    thinking: None,
                    usage: None,
                    status: None,
                    error: Some(e.to_string()),
                };
            }
        };

        if !resp.status.is_success() {
            let err_msg = if let Some(classified) = resp.classified_error.take() {
                classified.message
            } else {
                let mut buf = Vec::new();
                while let Some(Ok(chunk)) = resp.body.next_chunk().await {
                    buf.extend_from_slice(&chunk);
                    if buf.len() > 64 * 1024 {
                        break;
                    }
                }
                String::from_utf8_lossy(&buf).to_string()
            };
            return GoogleAiPlanTestChatResult {
                ok: false,
                env_id: env_id.to_owned(),
                model: spec.id.to_owned(),
                transport: "google_ai_plan",
                latency_ms: started.elapsed().as_millis() as u64,
                text: None,
                thinking: None,
                usage: None,
                status: Some(resp.status.as_u16()),
                error: Some(err_msg),
            };
        }

        // Parse SSE stream into collected text + thinking + usage.
        let mut decoder = GoogleInteractionsUpstreamEventDecoder::new(spec.id);
        let mut collector = gateway_ir::FlatResultCollector::new();
        let mut sse_buf = String::new();
        let mut events = Vec::new();

        while let Some(chunk_res) = resp.body.next_chunk().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    return GoogleAiPlanTestChatResult {
                        ok: false,
                        env_id: env_id.to_owned(),
                        model: spec.id.to_owned(),
                        transport: "google_ai_plan",
                        latency_ms: started.elapsed().as_millis() as u64,
                        text: None,
                        thinking: None,
                        usage: None,
                        status: Some(502),
                        error: Some(e.to_string()),
                    };
                }
            };
            sse_buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = sse_buf.find('\n') {
                let line = sse_buf[..pos].trim_end_matches('\r').to_owned();
                sse_buf.drain(..=pos);
                if let Some(data) = line.strip_prefix("data:") {
                    events.clear();
                    if let Err(e) = decoder.decode_chunk(None, data.trim(), &mut events) {
                        return GoogleAiPlanTestChatResult {
                            ok: false,
                            env_id: env_id.to_owned(),
                            model: spec.id.to_owned(),
                            transport: "google_ai_plan",
                            latency_ms: started.elapsed().as_millis() as u64,
                            text: None,
                            thinking: None,
                            usage: None,
                            status: Some(502),
                            error: Some(e.to_string()),
                        };
                    }
                    collector.extend_events(events.drain(..));
                }
            }
        }
        events.clear();
        let _ = decoder.finish(&mut events);
        collector.extend_events(events);

        match collector.finish() {
            Ok(collected) => {
                let mut text_parts = Vec::new();
                let mut thinking_parts = Vec::new();
                for b in &collected.blocks {
                    match b {
                        gateway_ir::FlatBlock::Text { text, .. } => text_parts.push(text.as_str()),
                        gateway_ir::FlatBlock::Thinking { text: Some(t), .. } => {
                            thinking_parts.push(t.as_str())
                        }
                        _ => {}
                    }
                }
                let usage_val = json!({
                    "input_tokens": collected.usage.input_tokens.unwrap_or(0),
                    "output_tokens": collected.usage.output_tokens.unwrap_or(0),
                    "cache_read_input_tokens": collected.usage.cache_read_input_tokens.unwrap_or(0),
                    "reasoning_tokens": collected.usage.reasoning_tokens.unwrap_or(0),
                });
                GoogleAiPlanTestChatResult {
                    ok: true,
                    env_id: env_id.to_owned(),
                    model: spec.id.to_owned(),
                    transport: "google_ai_plan",
                    latency_ms: started.elapsed().as_millis() as u64,
                    text: Some(text_parts.join("")),
                    thinking: (!thinking_parts.is_empty()).then(|| thinking_parts.join("")),
                    usage: Some(usage_val),
                    status: Some(200),
                    error: None,
                }
            }
            Err(e) => GoogleAiPlanTestChatResult {
                ok: false,
                env_id: env_id.to_owned(),
                model: spec.id.to_owned(),
                transport: "google_ai_plan",
                latency_ms: started.elapsed().as_millis() as u64,
                text: None,
                thinking: None,
                usage: None,
                status: Some(502),
                error: Some(e.to_string()),
            },
        }
    }
}

fn map_oauth_error_to_gateway(err: GoogleAiPlanOAuthError) -> GatewayError {
    match err {
        GoogleAiPlanOAuthError::ReauthRequired(msg) => GatewayError::Blocked {
            http_status: 401,
            code: compact_str::CompactString::const_new("google_ai_plan_reauth_required"),
            message: msg,
        },
        other => GatewayError::Upstream(other.to_string()),
    }
}

fn copy_reqwest_headers(src: &reqwest::header::HeaderMap) -> HeaderMap {
    let mut dst = HeaderMap::with_capacity(src.len());
    for (k, v) in src {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_str().as_bytes()),
            HeaderValue::from_bytes(v.as_bytes()),
        ) {
            dst.append(name, val);
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_ai_plan::oauth::{current_time_ms, generate_dpop_key};
    use crate::google_ai_plan::store::StoredGoogleAiPlanCredential;
    use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError, VmRuntimeRecord};
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    struct DummyFleet {
        routing: Value,
    }
    impl FleetSnapshotStore for DummyFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                raw: self.routing.clone(),
                ..RoutingSnapshot::default()
            })
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            vec![]
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("none".into()))
        }
    }

    #[tokio::test]
    async fn client_retries_401_once_with_dpop_refresh_and_streams_interactions() {
        let dir = std::env::temp_dir().join(format!(
            "vm2api-gap-client-{}-{}",
            std::process::id(),
            current_time_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);

        let api_calls = Arc::new(AtomicUsize::new(0));
        let api_calls_srv = Arc::clone(&api_calls);

        // Single mock server serving both `/token` and `/v1beta/interactions:createPerUserQuota`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let calls = Arc::clone(&api_calls_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let path = req.uri().path().to_owned();
                            let auth = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let dpop_hdr = req.headers().get("dpop").is_some();
                            let ua = req
                                .headers()
                                .get("user-agent")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let custom = req
                                .headers()
                                .get("x-custom-test")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let _ = req.into_body().collect().await;

                            if path == "/token" {
                                assert!(dpop_hdr, "token refresh MUST include DPoP header");
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("dpop-nonce", "n-fresh")
                                        .body(Full::new(Bytes::from(
                                            r#"{"access_token":"refreshed-tok","expires_in":3599}"#,
                                        )))
                                        .unwrap(),
                                );
                            }

                            assert!(!dpop_hdr, "model API call MUST NOT send DPoP header");
                            assert_eq!(ua, "custom-pi/2.0.0");
                            assert_eq!(custom, "yes");

                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                assert_eq!(auth, "Bearer stale-tok");
                                return Ok(Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .body(Full::new(Bytes::from(
                                        r#"[{"error":{"code":401,"message":"Invalid credentials"}}]"#,
                                    )))
                                    .unwrap());
                            }
                            assert_eq!(auth, "Bearer refreshed-tok");
                            let sse = concat!(
                                "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"Pong!\"}}\n\n",
                                "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i-ok\",\"status\":\"completed\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":5}}}\n\n",
                                "data: [DONE]\n\n"
                            );
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap())
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        store.set_token_url_override(Some(format!("http://127.0.0.1:{port}/token")));
        store
            .save_credential(
                "env-test",
                StoredGoogleAiPlanCredential {
                    access_token: "stale-tok".to_owned(),
                    refresh_token: "rt-test".to_owned(),
                    expires_at_ms: current_time_ms() + 3_600_000,
                    dpop_key: generate_dpop_key().unwrap(),
                    dpop_nonce: None,
                    granted_scopes: vec![],
                    email: Some("test@ultra.dev".to_owned()),
                    sub: None,
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();

        let routing = json!({
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "oauth_client_id": "test-client-cid",
                    "oauth_client_secret": "test-client-csec",
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "user_agent": "custom-pi/2.0.0",
                    "custom_headers": { "X-Custom-Test": "yes" }
                }
            }
        });
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(DummyFleet { routing });
        let client = GoogleAiPlanClient::new(Arc::clone(&store), fleet);

        let res = client
            .run_test_chat("env-test", "gemini-4-hydrogen", "ping", Some("low"), None)
            .await;
        assert!(res.ok, "expected ok, got error: {:?}", res.error);
        assert_eq!(res.text.as_deref(), Some("Pong!"));
        assert_eq!(api_calls.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dispatch_interactions_enforces_header_timeout_on_dripping_503_error_body() {
        use bytes::Bytes;
        use http_body_util::{BodyExt, StreamBody};
        use hyper::body::Frame;
        use hyper::{
            Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
        };
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!(
            "gap_drip_err_test_{}_{}",
            std::process::id(),
            current_time_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let chunks = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let chunks_srv = Arc::clone(&chunks);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits_c = Arc::clone(&hits_srv);
                let chunks_c = Arc::clone(&chunks_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits_c = Arc::clone(&hits_c);
                        let chunks_c = Arc::clone(&chunks_c);
                        async move {
                            let _ = req.into_body().collect().await;
                            hits_c.fetch_add(1, Ordering::SeqCst);
                            let stream = futures_util::stream::unfold((), move |_| {
                                let chunks_c = Arc::clone(&chunks_c);
                                async move {
                                    tokio::time::sleep(Duration::from_millis(25)).await;
                                    chunks_c.fetch_add(1, Ordering::SeqCst);
                                    Some((
                                        Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                            b"slow-gap-error-",
                                        ))),
                                        (),
                                    ))
                                }
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::SERVICE_UNAVAILABLE)
                                    .header("content-type", "text/plain")
                                    .body(BodyExt::boxed(StreamBody::new(stream)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        store
            .save_credential(
                "env-drip",
                StoredGoogleAiPlanCredential {
                    access_token: "valid-tok".to_owned(),
                    refresh_token: "rt-drip".to_owned(),
                    expires_at_ms: current_time_ms() + 3_600_000,
                    dpop_key: generate_dpop_key().unwrap(),
                    dpop_nonce: None,
                    granted_scopes: vec![],
                    email: Some("drip@ultra.dev".to_owned()),
                    sub: None,
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();
        let routing = json!({
            "gemini": {
                "official_forward": {
                    "enabled": true,
                    "base_url": format!("http://127.0.0.1:{port}/v1beta"),
                    "header_timeout_ms": 120000,
                    "stream_idle_timeout_ms": 10000
                }
            }
        });
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(DummyFleet {
            routing: routing.clone(),
        });
        let client = GoogleAiPlanClient::new(Arc::clone(&store), fleet);
        let cfg = GoogleAiPlanConfig::from_routing_json(&routing);
        let payload = GoogleInteractionsPayload {
            model: "gemini-4-hydrogen".to_owned(),
            store: false,
            stream: true,
            system_instruction: None,
            tools: None,
            generation_config: None,
            input: vec![json!({
                "type": "user_input",
                "content": [{ "type": "text", "text": "hi" }],
            })],
        };
        let outbound = OutboundRequest {
            payload,
            headers: HeaderMap::new(),
            endpoint_path: compact_str::CompactString::const_new(
                gateway_platform::google_interactions::INTERACTIONS_CREATE_PATH,
            ),
            transport_envelope: None,
        };

        let t0 = std::time::Instant::now();
        let err = match client
            .dispatch_interactions(
                "env-drip",
                &outbound,
                Some(&cfg),
                None,
                Some(Duration::from_millis(120)),
                Some(Duration::from_secs(10)),
            )
            .await
        {
            Err(err) => err,
            Ok(resp) => panic!(
                "dripping GAP 503 error body must respect tight first_byte_timeout, got status {}",
                resp.status
            ),
        };
        assert!(
            err.to_string().contains("timed out"),
            "unexpected err: {err}"
        );
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            chunks.load(Ordering::SeqCst) >= 2,
            "expected >= 2 dripped chunks before timeout, got {}",
            chunks.load(Ordering::SeqCst)
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
