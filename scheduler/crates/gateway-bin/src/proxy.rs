use crate::config::{DataplaneMode, DataplanePlatforms};
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::{GatewayRole, HandoverCoordinator, InflightGuard};
use crate::telemetry::{is_telemetry_path, telemetry_intercept_response};
use crate::wiring::{GatewayStatsCollector, SpecReloadCoordinator, parse_spec_reload_request_body};
use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::InboundParser;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_proto::wire::openai_responses::{OpenAiResponsesWireParser, render_ws_warmup_events};
use gateway_proto::{
    InboundGateOutcome, RawSseGateInput, StrictOfficialUserId, evaluate_inbound_gates,
    evaluate_raw_sse_gate, parse_anthropic_inbound,
};
use gateway_risk::{PreDispatchDecision, PreDispatchGate, PreDispatchInput};
use gateway_store::{
    ApiKeyAuthRecord, AuthStore, FleetSnapshotStore, LogSink, MASTER_API_KEY_ID,
    PANEL_SESSION_KEY_PREFIX, QuotaCheckVerdict, StoreError, check_api_key_quota,
};
use gateway_upstream::{
    EnabledTargetPlatforms, FailoverRunner, GatewayError, InboundEndpointKind,
    UnifiedExecutionOutcome, UnifiedRequestContext,
};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use scheduler_daemon::auth::{INTERNAL_TOKEN_HEADER, constant_time_token_eq};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tracing::{debug, warn};

const MAX_ANTHROPIC_BODY_BYTES: usize = 64 * 1024 * 1024;
const RATE_LIMITER_MAX_BUCKETS: usize = 10_000;

#[derive(Clone, Debug)]
struct RateBucket {
    tokens: f64,
    last: Instant,
}

/// Global token-bucket rate limiter matching `src/lib/core/security.mjs:61-94` (`createRateLimiter`)
/// and `src/server.mjs` (`requireAuthAsync`):
/// - `capacity <= 0 || refill_per_sec <= 0` disables limiting.
/// - Bounded to `10_000` buckets (sweeps refilled buckets first, then evicts oldest).
/// - Panel sessions (`__panel:<user>__`) are always bucketed under `panel:<user>`.
/// - Master Key (`__master__`) is unlimited unless `rate_capacity_explicit == true` (`KIN_RATE_CAP` set).
/// - Managed API keys follow their own panel limits (quota/window/concurrency).
#[derive(Clone, Debug)]
pub struct GatewayRateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    rate_capacity_explicit: bool,
    buckets: Arc<Mutex<HashMap<String, RateBucket>>>,
}

impl GatewayRateLimiter {
    pub fn new(capacity: f64, refill_per_sec: f64, rate_capacity_explicit: bool) -> Self {
        Self {
            capacity,
            refill_per_sec,
            rate_capacity_explicit,
            buckets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.capacity.is_finite()
            && self.refill_per_sec.is_finite()
            && self.capacity > 0.0
            && self.refill_per_sec > 0.0
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.lock().map(|m| m.len()).unwrap_or(0)
    }

    /// Consume 1 token for `bucket_key`; returns `Err(retry_after_sec)` when rate-limited.
    pub fn allow(&self, bucket_key: &str) -> Result<(), u64> {
        if !self.is_enabled() {
            return Ok(());
        }
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = guard.get_mut(bucket_key) {
            let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
            bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            bucket.last = now;
            if bucket.tokens < 1.0 {
                let deficit = (1.0 - bucket.tokens).max(0.0);
                let retry_after = (deficit / self.refill_per_sec).ceil().max(1.0) as u64;
                return Err(retry_after);
            }
            bucket.tokens -= 1.0;
            return Ok(());
        }

        if guard.len() >= RATE_LIMITER_MAX_BUCKETS {
            let cap = self.capacity;
            let refill = self.refill_per_sec;
            guard.retain(|_, b| {
                let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
                b.tokens + elapsed * refill < cap
            });
            if guard.len() >= RATE_LIMITER_MAX_BUCKETS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, b)| b.last)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }

        if self.capacity < 1.0 {
            let deficit = (1.0 - self.capacity).max(0.0);
            let retry_after = (deficit / self.refill_per_sec).ceil().max(1.0) as u64;
            return Err(retry_after);
        }
        guard.insert(
            bucket_key.to_owned(),
            RateBucket {
                tokens: self.capacity - 1.0,
                last: now,
            },
        );
        Ok(())
    }

    /// Apply Node `requireAuthAsync` rate-limit semantics to an authenticated key record.
    pub fn check_authenticated(&self, api_key: &ApiKeyAuthRecord) -> Result<(), u64> {
        if !self.is_enabled() {
            return Ok(());
        }
        if api_key.id == MASTER_API_KEY_ID {
            if self.rate_capacity_explicit {
                let key = format!("master:{}", api_key.key_hash);
                return self.allow(&key);
            }
            return Ok(());
        }
        if let Some(user) = api_key
            .id
            .strip_prefix(PANEL_SESSION_KEY_PREFIX)
            .and_then(|s| s.strip_suffix("__"))
        {
            let key = format!("panel:{user}");
            return self.allow(&key);
        }
        Ok(())
    }
}

/// Trait-wired Rust dataplane handles injected into `GatewayHttpState`.
/// Wave 3 binds the concrete constructors from `gateway-{store,risk,proto,upstream}`.
#[derive(Clone)]
pub struct GatewayDataPlane {
    pub auth_store: Arc<dyn AuthStore>,
    pub fleet_store: Arc<dyn FleetSnapshotStore>,
    pub pre_dispatch: Arc<dyn PreDispatchGate>,
    pub failover: Arc<FailoverRunner>,
    pub log_sink: Arc<dyn LogSink>,
}

#[derive(Clone)]
pub struct GatewayHttpState {
    pub handover: Arc<HandoverCoordinator>,
    pub dataplane_mode: DataplaneMode,
    pub dataplane_platforms: DataplanePlatforms,
    /// Loopback host:port of the hosted Node control-plane child (e.g. `"127.0.0.1:8788"`).
    pub node_addr: Arc<String>,
    pub http_client: Client<HttpConnector, Body>,
    pub dataplane: Option<GatewayDataPlane>,
    pub internal_token: Option<Arc<String>>,
    pub stats: Option<GatewayStatsCollector>,
    pub spec_reload: Option<SpecReloadCoordinator>,
    pub rate_limiter: Option<GatewayRateLimiter>,
}

impl GatewayHttpState {
    pub fn new(
        handover: Arc<HandoverCoordinator>,
        dataplane_mode: DataplaneMode,
        node_addr: impl Into<String>,
        dataplane: Option<GatewayDataPlane>,
    ) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let http_client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(128)
            .build(connector);
        Self {
            handover,
            dataplane_mode,
            dataplane_platforms: DataplanePlatforms::from_mode(dataplane_mode),
            node_addr: Arc::new(node_addr.into()),
            http_client,
            dataplane,
            internal_token: None,
            stats: None,
            spec_reload: None,
            rate_limiter: None,
        }
    }

    pub fn with_rate_limiter(mut self, rate_limiter: GatewayRateLimiter) -> Self {
        self.rate_limiter = Some(rate_limiter);
        self
    }

    pub fn with_dataplane_platforms(mut self, platforms: DataplanePlatforms) -> Self {
        self.dataplane_platforms = platforms;
        self
    }

    pub fn with_internal_stats(
        mut self,
        internal_token: impl Into<String>,
        stats: GatewayStatsCollector,
    ) -> Self {
        self.internal_token = Some(Arc::new(internal_token.into()));
        self.stats = Some(stats);
        self
    }

    pub fn with_spec_reload(
        mut self,
        internal_token: impl Into<String>,
        spec_reload: SpecReloadCoordinator,
    ) -> Self {
        if self.internal_token.is_none() {
            self.internal_token = Some(Arc::new(internal_token.into()));
        }
        self.spec_reload = Some(spec_reload);
        self
    }
}

pub fn build_gateway_router(state: GatewayHttpState) -> Router {
    Router::new()
        .fallback(handle_gateway_request)
        .with_state(state)
}

async fn handle_gateway_request(State(state): State<GatewayHttpState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    // 1. Liveness `/healthz` (always local, zero Node dependency, exact blue-green role contract)
    if (method == Method::GET || method == Method::HEAD) && path == "/healthz" {
        return handle_healthz(&state, method == Method::HEAD);
    }

    // 1b. Internal operational stats endpoint (token-protected, available in all roles)
    if method == Method::GET && path == "/internal/v1/gateway/stats" {
        return handle_internal_gateway_stats(&state, req.headers());
    }

    // 1c. Internal protocol spec hot-reload endpoint (token-protected, available in all roles)
    if path == "/internal/v1/spec/reload" {
        if method != Method::POST {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "method_not_allowed",
                        "message": "POST required for /internal/v1/spec/reload",
                    }
                })),
            )
                .into_response();
        }
        return handle_internal_spec_reload(&state, req).await;
    }

    // 2. Blue-green Standby / Draining / Shutting-down guards matching `src/server.mjs:2575-2633`
    let role = state.handover.role();
    if role != GatewayRole::Leader
        && path == "/health"
        && !(role == GatewayRole::Draining && state.handover.is_shutting_down())
    {
        return handle_healthz(&state, method == Method::HEAD);
    }

    let is_admin_or_control = path == "/health"
        || path == "/healthz"
        || path.starts_with("/admin")
        || path.starts_with("/api/panel")
        || path.starts_with("/api/integration");

    if role == GatewayRole::Standby || (role == GatewayRole::Draining && is_admin_or_control) {
        let code = if role == GatewayRole::Standby {
            "controller_standby"
        } else {
            "controller_draining"
        };
        return reject_overloaded(
            is_admin_or_control,
            code,
            "Gateway is switching versions; retry shortly",
        );
    }

    if state.handover.is_shutting_down() {
        if path == "/health" || path == "/healthz" {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "shutting_down" })),
            )
                .into_response();
        }
        return reject_overloaded(
            is_admin_or_control,
            "server_shutting_down",
            "Gateway is shutting down; retry shortly",
        );
    }

    // Track in-flight request via RAII guard for graceful SIGTERM drain.
    // Moved into streaming response bodies / WS tunnels so drain waits until EOF/close.
    let inflight = state.handover.track_request();

    // 3. Telemetry short-circuit (exact 1:1 parity with `isTelemetryPath` / `telemetryInterceptResponse`)
    if is_telemetry_path(&path) {
        return (StatusCode::OK, Json(telemetry_intercept_response(&path))).into_response();
    }

    // 4. WebSocket Upgrade: native Rust `/v1/responses` when Codex/API dataplane is enabled,
    //    otherwise transparent tunnel to hosted Node (covering all control-plane WS endpoints).
    if is_websocket_upgrade(req.headers()) {
        if (path == "/v1/responses" || path == "/responses")
            && state.dataplane.is_some()
            && (state.dataplane_platforms.codex || state.dataplane_platforms.api)
        {
            return handle_responses_websocket(&state, req, inflight).await;
        }
        return proxy_websocket_upgrade(&state, req, inflight).await;
    }

    // 5. Shadow parity mode on `/v1/messages` & `/messages`
    if state.dataplane_mode == DataplaneMode::Shadow
        && method == Method::POST
        && (path == "/v1/messages" || path == "/messages")
    {
        return handle_anthropic_shadow(&state, req, inflight).await;
    }

    // 6. Full-protocol unified Rust dataplane dispatch across Anthropic, OpenAI Chat,
    //    OpenAI Responses (+ count_tokens / input_tokens), and Gemini `/v1beta/models/*`,
    //    with smooth per-platform fallback to hosted Node `:8788`.
    if state.dataplane_platforms.any_enabled() {
        if let Some(endpoint_kind) = classify_inbound_http_route(&method, req.uri()) {
            return handle_unified_http(&state, endpoint_kind, req, inflight).await;
        }
    }

    // 7. All remaining routes (`/api/panel/*`, `/api/integration/*`, `/health`, `/v1/meta`, etc.)
    //    transparently stream-proxy to hosted Node `127.0.0.1:8788`.
    proxy_http_streaming(&state, req, inflight).await
}

fn handle_healthz(state: &GatewayHttpState, is_head: bool) -> Response {
    let payload = state.handover.health_payload();
    let status = if payload.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if is_head {
        return status.into_response();
    }
    (status, Json(payload)).into_response()
}

fn is_internal_token_authorized(state: &GatewayHttpState, headers: &http::HeaderMap) -> bool {
    let provided = headers
        .get(INTERNAL_TOKEN_HEADER)
        .or_else(|| headers.get("x-internal-token"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    match (state.internal_token.as_deref(), provided) {
        (Some(expected), Some(actual)) if !expected.is_empty() && !actual.is_empty() => {
            constant_time_token_eq(expected, actual)
        }
        _ => false,
    }
}

fn handle_internal_gateway_stats(state: &GatewayHttpState, headers: &http::HeaderMap) -> Response {
    if !is_internal_token_authorized(state, headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    match state.stats.as_ref() {
        Some(collector) => (StatusCode::OK, Json(collector.snapshot())).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "stats_unavailable",
                    "message": "gateway stats collector not initialized",
                }
            })),
        )
            .into_response(),
    }
}

async fn handle_internal_spec_reload(state: &GatewayHttpState, req: Request) -> Response {
    if !is_internal_token_authorized(state, req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    let Some(coordinator) = state.spec_reload.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "spec_reload_unavailable",
                    "message": "gateway spec reload coordinator not initialized",
                }
            })),
        )
            .into_response();
    };
    let raw = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_spec_reload",
                        "message": format!("failed to read spec reload body: {e}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let path_override = match parse_spec_reload_request_body(&raw) {
        Ok(p) => p,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_spec_reload",
                        "message": msg,
                    }
                })),
            )
                .into_response();
        }
    };
    let resp = coordinator
        .reload_and_fanout(path_override.as_deref())
        .await;
    (StatusCode::OK, Json(resp)).into_response()
}

fn reject_overloaded(is_admin: bool, code: &str, message: &str) -> Response {
    let status = if is_admin {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::TOO_MANY_REQUESTS
    };
    let mut resp = (
        status,
        Json(json!({
            "error": {
                "type": "overloaded_error",
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    if !is_admin {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

fn extract_panel_token(headers: &http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-panel-token").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix("kin_panel_token=") {
                let tok = val.trim();
                if !tok.is_empty() {
                    return Some(tok.to_owned());
                }
            }
        }
    }
    None
}

fn extract_api_key_token(headers: &http::HeaderMap) -> Option<String> {
    extract_api_key_token_with_uri(headers, None)
}

fn extract_api_key_token_with_uri(headers: &http::HeaderMap, uri: Option<&Uri>) -> Option<String> {
    if let Some(panel_tok) = extract_panel_token(headers) {
        return Some(panel_tok);
    }
    for hdr_name in ["x-api-key", "x-goog-api-key"] {
        if let Some(v) = headers.get(hdr_name).and_then(|v| v.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }
    }
    if let Some(q) = uri.and_then(|u| u.query()) {
        for pair in q.split('&') {
            if let Some(val) = pair.strip_prefix("key=") {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn classify_inbound_http_route(method: &Method, uri: &Uri) -> Option<InboundEndpointKind> {
    if *method != Method::POST {
        return None;
    }
    let path = uri.path();
    match path {
        "/v1/messages" | "/messages" => Some(InboundEndpointKind::AnthropicMessages),
        "/v1/messages/count_tokens" | "/messages/count_tokens" => {
            Some(InboundEndpointKind::AnthropicCountTokens)
        }
        "/v1/chat/completions" | "/chat/completions" | "/v1/completions" | "/completions" => {
            Some(InboundEndpointKind::OpenAiChatCompletions)
        }
        "/v1/responses" | "/responses" => Some(InboundEndpointKind::OpenAiResponsesHttp),
        "/v1/responses/compact" | "/responses/compact" => {
            Some(InboundEndpointKind::OpenAiResponsesCompact)
        }
        "/v1/responses/input_tokens" | "/responses/input_tokens" => {
            Some(InboundEndpointKind::OpenAiResponsesInputTokens)
        }
        _ if path.starts_with("/v1beta/models/") || path.starts_with("/models/") => {
            if path.ends_with(":generateContent")
                || path.ends_with(":streamGenerateContent")
                || path.ends_with(":countTokens")
            {
                let pq = uri
                    .path_and_query()
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_else(|| path.to_owned());
                Some(InboundEndpointKind::Gemini { path_and_query: pq })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn to_enabled_target_platforms(p: DataplanePlatforms) -> EnabledTargetPlatforms {
    EnabledTargetPlatforms {
        anthropic: p.anthropic,
        codex: p.codex,
        gemini: p.gemini,
        api: p.api,
    }
}

fn rendered_to_axum_response(rendered: gateway_proto::wire::RenderedClientResponse) -> Response {
    let mut builder = Response::builder().status(rendered.status);
    for (k, v) in &rendered.headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from(rendered.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn localized_error_response(
    proto: WireProtocol,
    status: u16,
    code: &'static str,
    message: impl Into<String>,
) -> Response {
    let canonical = CanonicalStreamError {
        code: CompactString::const_new(code),
        message: message.into(),
        status,
        retryable: matches!(status, 429 | 502 | 503 | 504),
        is_context_length_exceeded: false,
    };
    rendered_to_axum_response(write_error_as(proto, &canonical))
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn extract_client_ip(headers: &http::HeaderMap) -> Option<CompactString> {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(CompactString::from(first));
        }
    }
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
}

fn extract_device_id(
    headers: &http::HeaderMap,
    user_id: Option<&StrictOfficialUserId>,
) -> Option<CompactString> {
    if let Some(uid) = user_id {
        if !uid.device_id.is_empty() {
            return Some(CompactString::from(uid.device_id.as_str()));
        }
    }
    headers
        .get("x-device-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
}

/// Resolve `origin_pool_id` for `/v1/messages`:
/// Only trust `x-vm2api-pool` when the key has no pool restrictions (`allowed_pool_ids.is_empty()`)
/// or when the requested pool is explicitly listed in `api_key.allowed_pool_ids`.
/// Otherwise fall back to the key's first bound pool or `__virtual_claude__`.
pub fn resolve_origin_pool_id(
    headers: &http::HeaderMap,
    allowed_pool_ids: &[CompactString],
) -> CompactString {
    let requested = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match requested {
        Some(pool)
            if allowed_pool_ids.is_empty()
                || allowed_pool_ids.iter().any(|p| p.as_str() == pool) =>
        {
            CompactString::from(pool)
        }
        _ => allowed_pool_ids
            .first()
            .cloned()
            .unwrap_or_else(|| CompactString::const_new("__virtual_claude__")),
    }
}

fn flatten_headers_lowercase(headers: &http::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    out
}

async fn handle_anthropic_shadow(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let (parts, body) = req.into_parts();
    let raw_bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "invalid_request_error", "message": format!("failed to read body: {e}") } })),
            )
                .into_response();
        }
    };

    if let Some(dp) = state.dataplane.clone() {
        let headers = parts.headers.clone();
        let bytes_clone = raw_bytes.clone();
        tokio::spawn(async move {
            let routing = dp.fleet_store.routing();
            let inbound = match parse_anthropic_inbound(bytes_clone) {
                Ok(parsed) => parsed,
                Err(e) => {
                    debug!(error = %e, "shadow dataplane inbound parse failed");
                    return;
                }
            };
            let gate = evaluate_inbound_gates(&headers, &inbound, &routing.raw, false);
            let (gate_label, strict_passthrough, device_id) = match &gate {
                InboundGateOutcome::BlockedClient(m) => (m.id, false, None),
                InboundGateOutcome::ClaudeDesktopProbe => ("desktop_probe", false, None),
                InboundGateOutcome::ClaudeCodeOnlyRejected { .. } => {
                    ("claude_code_only_rejected", false, None)
                }
                InboundGateOutcome::Allowed {
                    verdict,
                    strict_passthrough,
                    ..
                } => (
                    "allowed",
                    *strict_passthrough,
                    extract_device_id(&headers, verdict.user_id.as_ref()),
                ),
            };
            let raw_sse = evaluate_raw_sse_gate(&RawSseGateInput {
                stream: inbound.stream,
                strict_passthrough,
                ..RawSseGateInput::default()
            });
            let auth_rec = match extract_api_key_token(&headers) {
                Some(raw) => dp
                    .auth_store
                    .authenticate_api_key(&raw)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let pre_dispatch_label = if let Some(ref api_key) = auth_rec {
                let input = PreDispatchInput {
                    request_id: CompactString::const_new("shadow"),
                    protocol: CompactString::const_new("anthropic.messages"),
                    model: inbound.model.clone(),
                    api_key,
                    session_id: if inbound.session_id.is_empty() {
                        None
                    } else {
                        Some(inbound.session_id.clone())
                    },
                    device_id,
                    client_ip: extract_client_ip(&headers),
                    headers: flatten_headers_lowercase(&headers),
                    messages_tail_text: String::new(),
                };
                match dp.pre_dispatch.evaluate(&input).await {
                    Ok(PreDispatchDecision::Allow) => "allow",
                    Ok(PreDispatchDecision::Downgrade { .. }) => "downgrade",
                    Ok(PreDispatchDecision::Block { .. }) => "block",
                    Err(_) => "error",
                }
            } else {
                "skipped_unauth"
            };
            debug!(
                model = %inbound.model,
                auth_ok = auth_rec.is_some(),
                inbound_gate = gate_label,
                raw_sse_eligible = raw_sse.eligible,
                pre_dispatch = pre_dispatch_label,
                "shadow dataplane parity evaluation"
            );
        });
    }

    let rebuilt = Request::from_parts(parts, Body::from(raw_bytes));
    proxy_http_streaming(state, rebuilt, inflight).await
}

async fn authenticate_and_check_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
) -> Result<ApiKeyAuthRecord, Response> {
    let Some(raw_key) = extract_api_key_token_with_uri(headers, Some(uri)) else {
        return Err(localized_error_response(
            proto,
            401,
            "authentication_error",
            "Missing API key",
        ));
    };

    let api_key = match dp.auth_store.authenticate_api_key(&raw_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(localized_error_response(
                proto,
                401,
                "authentication_error",
                "Invalid API key",
            ));
        }
        Err(e) => {
            warn!(error = %e, "AuthStore error on unified dataplane");
            return Err(localized_error_response(
                proto,
                503,
                "auth_store_unavailable",
                "Auth store unavailable",
            ));
        }
    };

    if let Some(limiter) = rate_limiter {
        if let Err(retry_after) = limiter.check_authenticated(&api_key) {
            let mut resp = localized_error_response(
                proto,
                429,
                "gateway_rate_limit",
                "Gateway rate limit exceeded. Retry later.",
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            return Err(resp);
        }
    }

    let now_ms = current_time_ms();
    match check_api_key_quota(&api_key, now_ms) {
        QuotaCheckVerdict::Allowed => Ok(api_key),
        QuotaCheckVerdict::StatusDisabled { status } => Err(localized_error_response(
            proto,
            403,
            "api_key_disabled",
            format!("API key status is {status}"),
        )),
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => Err(localized_error_response(
            proto,
            429,
            "quota_exhausted",
            "API key quota exhausted",
        )),
        QuotaCheckVerdict::WindowExceeded {
            window,
            reset_at_ms,
            ..
        } => {
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            let mut resp = localized_error_response(
                proto,
                429,
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            Err(resp)
        }
    }
}

async fn handle_unified_http(
    state: &GatewayHttpState,
    endpoint_kind: InboundEndpointKind,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let proto = endpoint_kind.wire_protocol();

    // Fast pre-body check: if a Gemini wire endpoint arrives and none of `gemini`, `api`, or the
    // URL model's target family (`#70 B2`, e.g. `/v1beta/models/claude-sonnet-4-6:generateContent`)
    // is enabled in `KIN_RUST_DATAPLANE_PLATFORMS`, stream-proxy straight to hosted Node!
    if let InboundEndpointKind::Gemini { ref path_and_query } = endpoint_kind {
        let (parser, _, _) =
            gateway_proto::wire::gemini::parse_gemini_endpoint_path(path_and_query);
        let url_model = parser.default_model.unwrap_or_default();
        let enabled = to_enabled_target_platforms(state.dataplane_platforms);
        let can_handle = state.dataplane_platforms.gemini
            || state.dataplane_platforms.api
            || gateway_upstream::classify_model_family_and_virtual_pool(&endpoint_kind, &url_model)
                .is_some_and(|(fam, _)| enabled.allows_family_or_api(fam, enabled.api));
        if !can_handle {
            return proxy_http_streaming(state, req, inflight).await;
        }
    }

    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            proto,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };

    let (mut parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, MAX_ANTHROPIC_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return localized_error_response(
                proto,
                413,
                "payload_too_large",
                format!("request body error: {e}"),
            );
        }
    };

    let plain_bytes = match decompress_request_body_if_encoded(
        &mut parts.headers,
        raw_bytes,
        MAX_ANTHROPIC_BODY_BYTES,
    ) {
        Ok(b) => b,
        Err(DecompressError::PayloadTooLarge(max_bytes)) => {
            return localized_error_response(
                proto,
                413,
                "payload_too_large",
                format!("decompressed request body exceeds {max_bytes} bytes"),
            );
        }
        Err(DecompressError::UnsupportedEncoding(enc)) => {
            return localized_error_response(
                proto,
                415,
                "unsupported_content_encoding",
                format!("unsupported Content-Encoding `{enc}`"),
            );
        }
        Err(e) => {
            return localized_error_response(proto, 400, "invalid_compressed_body", e.to_string());
        }
    };

    // Quick pre-auth platform fallback check so disabled platforms cleanly proxy to hosted Node
    // even before API-key/inbound-gate evaluation on non-owned families.
    if !state.dataplane_platforms.all_enabled() {
        let mut model_probe = serde_json::from_slice::<serde_json::Value>(&plain_bytes)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_owned))
            .unwrap_or_default();
        if model_probe.trim().is_empty() {
            if let InboundEndpointKind::Gemini { ref path_and_query } = endpoint_kind {
                let (parser, _, _) =
                    gateway_proto::wire::gemini::parse_gemini_endpoint_path(path_and_query);
                model_probe = parser.default_model.unwrap_or_default();
            }
        }
        if let Some((fam, _)) =
            gateway_upstream::classify_model_family_and_virtual_pool(&endpoint_kind, &model_probe)
        {
            let enabled = to_enabled_target_platforms(state.dataplane_platforms);
            if !enabled.allows_family_or_api(fam, enabled.api) {
                let mut gemini_key_override = false;
                if enabled.gemini {
                    if let Some(raw_tok) =
                        extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri))
                    {
                        if let Ok(Some(rec)) = dp.auth_store.authenticate_api_key(&raw_tok).await {
                            let routing_snap = dp.fleet_store.routing();
                            gemini_key_override =
                                gateway_upstream::classify_model_family_for_request(
                                    &endpoint_kind,
                                    &model_probe,
                                    &rec,
                                    None,
                                    &routing_snap.raw,
                                )
                                .is_some_and(
                                    |(resolved_fam, _)| {
                                        enabled.allows_family_or_api(resolved_fam, enabled.api)
                                    },
                                );
                        }
                    }
                }
                if !gemini_key_override {
                    let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
                    return proxy_http_streaming(state, rebuilt, inflight).await;
                }
            }
        }
    }

    let api_key = match authenticate_and_check_quota(
        dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        proto,
    )
    .await
    {
        Ok(rec) => rec,
        Err(resp) => return resp,
    };

    let req_id = parts
        .headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
        .unwrap_or_else(|| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            CompactString::from(format!("gw_{now:x}"))
        });

    // Inbound dual-gates (`BlockedClient`, `ClaudeDesktopProbe`, `claude_code_only`, and `#3141`
    // `panelDiagnostics` bypass across `/v1/messages` AND `/v1/messages/count_tokens`) are enforced
    // in `FailoverRunner::execute_unified` (SSOT).
    let resolved_device_id = extract_device_id(&parts.headers, None);

    // Enforce API key concurrency limit; hold RAII permit until streaming response completes.
    let conc_permit = match dp
        .auth_store
        .acquire_concurrency(api_key.id.as_str(), api_key.max_concurrency.unwrap_or(0))
        .await
    {
        Ok(permit) => permit,
        Err(StoreError::ConcurrencyLimitExceeded { max, .. }) => {
            let mut resp = localized_error_response(
                proto,
                429,
                "concurrency_limit_exceeded",
                format!("API key max concurrency ({max}) exceeded"),
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return resp;
        }
        Err(e) => {
            warn!(error = %e, "AuthStore concurrency check error");
            return localized_error_response(
                proto,
                503,
                "concurrency_limiter_unavailable",
                "Concurrency limiter unavailable",
            );
        }
    };

    let client_ip = extract_client_ip(&parts.headers);
    let u_ctx = UnifiedRequestContext {
        request_id: req_id,
        endpoint_kind,
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        headers: parts.headers.clone(),
        raw_body: plain_bytes.clone(),
        api_key,
        client_ip,
        device_id: resolved_device_id,
        enabled_platforms: to_enabled_target_platforms(state.dataplane_platforms),
    };

    match dp.failover.execute_unified(u_ctx).await {
        Ok(UnifiedExecutionOutcome::FallbackToNode) => {
            drop(conc_permit);
            let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
            proxy_http_streaming(state, rebuilt, inflight).await
        }
        Ok(UnifiedExecutionOutcome::Immediate(rendered)) => rendered_to_axum_response(rendered),
        Ok(UnifiedExecutionOutcome::Stream(stream_resp)) => {
            let body_stream = stream::unfold(
                (stream_resp.body_rx, inflight, conc_permit),
                |(mut rx, inflight, conc_permit)| async move {
                    rx.recv()
                        .await
                        .map(|chunk| (Ok::<Bytes, Infallible>(chunk), (rx, inflight, conc_permit)))
                },
            );
            let mut builder = Response::builder().status(stream_resp.status);
            for (k, v) in &stream_resp.headers {
                builder = builder.header(k, v);
            }
            builder
                .body(Body::from_stream(body_stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(GatewayError::Blocked {
            http_status,
            code,
            message,
        }) => {
            let canonical = CanonicalStreamError {
                code,
                message,
                status: http_status,
                retryable: false,
                is_context_length_exceeded: false,
            };
            rendered_to_axum_response(write_error_as(proto, &canonical))
        }
        Err(GatewayError::Schedule(sched_err)) => {
            let status = sched_err.http_status_code();
            let canonical = CanonicalStreamError {
                code: CompactString::from(format!("{:?}", sched_err.code()).to_ascii_lowercase()),
                message: sched_err.to_string(),
                status,
                retryable: status == 429 || status >= 500,
                is_context_length_exceeded: false,
            };
            let mut resp = rendered_to_axum_response(write_error_as(proto, &canonical));
            if let Some(sec) = sched_err.retry_after_sec() {
                if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
            }
            resp
        }
        Err(GatewayError::Proto(proto_err)) => {
            localized_error_response(proto, 400, "invalid_request", proto_err.to_string())
        }
        Err(e) => {
            warn!(error = %e, "unified dataplane execution error");
            localized_error_response(proto, 502, "upstream_error", e.to_string())
        }
    }
}

async fn handle_responses_websocket(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let Some(dp) = state.dataplane.clone() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust Responses WebSocket dataplane is not initialized",
        );
    };

    let (mut parts, _body) = req.into_parts();
    let api_key = match authenticate_and_check_quota(
        &dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        Ok(rec) => rec,
        Err(resp) => return resp,
    };

    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(rej) => return rej.into_response(),
    };

    let headers = parts.headers;
    let path = parts.uri.path().to_owned();
    let platforms = to_enabled_target_platforms(state.dataplane_platforms);

    ws.on_upgrade(move |socket| async move {
        run_responses_ws_session(socket, dp, headers, path, api_key, platforms, inflight).await;
    })
}

async fn run_responses_ws_session(
    mut socket: WebSocket,
    dp: GatewayDataPlane,
    headers: http::HeaderMap,
    path: String,
    api_key: ApiKeyAuthRecord,
    enabled_platforms: EnabledTargetPlatforms,
    _inflight: InflightGuard,
) {
    let client_ip = extract_client_ip(&headers);
    let device_id = extract_device_id(&headers, None);
    let mut turn_counter: u64 = 0;

    while let Some(Ok(msg)) = socket.recv().await {
        let frame_bytes: Vec<u8> = match msg {
            WsMessage::Text(utf8) => utf8.as_bytes().to_vec(),
            WsMessage::Binary(bin) => bin.to_vec(),
            WsMessage::Ping(p) => {
                let _ = socket.send(WsMessage::Pong(p)).await;
                continue;
            }
            WsMessage::Pong(_) => continue,
            WsMessage::Close(_) => break,
        };

        if frame_bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }

        // Ignore or acknowledge control frames (`ping`, `response.cancel`, `interrupt`).
        if let Ok(ctrl) = serde_json::from_slice::<serde_json::Value>(&frame_bytes) {
            if let Some(t) = ctrl.get("type").and_then(|v| v.as_str()) {
                if t == "ping" {
                    let _ = socket
                        .send(WsMessage::Text(r#"{"type":"pong"}"#.into()))
                        .await;
                    continue;
                }
                if t == "response.cancel" || t == "interrupt" {
                    let ack = json!({
                        "type": "response.cancelled",
                        "sequence_number": 0,
                    })
                    .to_string();
                    let _ = socket.send(WsMessage::Text(ack.into())).await;
                    continue;
                }
            }
        }

        turn_counter += 1;
        let parsed_res = OpenAiResponsesWireParser.parse_normalized(&frame_bytes, &headers);
        let mut parsed = match parsed_res {
            Ok(p) => p,
            Err(e) => {
                let fail_frame = json!({
                    "type": "response.failed",
                    "sequence_number": 0,
                    "response": {
                        "object": "response",
                        "status": "failed",
                        "error": {
                            "code": "invalid_request",
                            "message": e.to_string(),
                        }
                    }
                })
                .to_string();
                if socket
                    .send(WsMessage::Text(fail_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        // Handle `"generate": false` warmup frame (#22 Rule 6): synthesize bare JSON warmup events
        // and store warmup directives/items in `PreviousResponseStore` for Turn 2 continuation!
        if parsed.passthrough.extra_fields.get("generate") == Some(&serde_json::Value::Bool(false))
        {
            dp.failover
                .previous_responses()
                .expand_into_request(&mut parsed);
            let now_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let warmup_id = format!("resp_warmup_{now_ns:x}_{turn_counter}");
            let frames = render_ws_warmup_events(&parsed.facts.requested_model, Some(&warmup_id));
            dp.failover
                .previous_responses()
                .record(warmup_id, parsed.directives, parsed.items);
            let mut send_failed = false;
            for frame in frames {
                if socket.send(WsMessage::Text(frame.into())).await.is_err() {
                    send_failed = true;
                    break;
                }
            }
            if send_failed {
                break;
            }
            continue;
        }

        let conc_permit = match dp
            .auth_store
            .acquire_concurrency(api_key.id.as_str(), api_key.max_concurrency.unwrap_or(0))
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let fail_frame = json!({
                    "type": "response.failed",
                    "sequence_number": 0,
                    "response": {
                        "object": "response",
                        "status": "failed",
                        "error": {
                            "code": "rate_limit_exceeded",
                            "message": e.to_string(),
                        }
                    }
                })
                .to_string();
                if socket
                    .send(WsMessage::Text(fail_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let req_id = CompactString::from(format!("ws_{now_ns:x}_{turn_counter}"));
        let u_ctx = UnifiedRequestContext {
            request_id: req_id,
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            method: "WS".to_owned(),
            path: path.clone(),
            headers: headers.clone(),
            raw_body: Bytes::from(frame_bytes),
            api_key: api_key.clone(),
            client_ip: client_ip.clone(),
            device_id: device_id.clone(),
            enabled_platforms,
        };

        match dp.failover.execute_unified(u_ctx).await {
            Ok(UnifiedExecutionOutcome::Stream(mut stream_resp)) => {
                let mut line_buf = Vec::new();
                let mut client_closed = false;
                while let Some(chunk) = stream_resp.body_rx.recv().await {
                    line_buf.extend_from_slice(&chunk);
                    while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
                        let line = String::from_utf8_lossy(&line_bytes);
                        let trimmed = line.trim();
                        if !trimmed.is_empty()
                            && socket
                                .send(WsMessage::Text(trimmed.to_owned().into()))
                                .await
                                .is_err()
                        {
                            client_closed = true;
                            break;
                        }
                    }
                    if client_closed {
                        break;
                    }
                }
                if !client_closed && !line_buf.is_empty() {
                    let rem = String::from_utf8_lossy(&line_buf);
                    let trimmed = rem.trim();
                    if !trimmed.is_empty() {
                        let _ = socket
                            .send(WsMessage::Text(trimmed.to_owned().into()))
                            .await;
                    }
                }
                drop(conc_permit);
                if client_closed {
                    break;
                }
            }
            Ok(UnifiedExecutionOutcome::Immediate(rendered)) => {
                drop(conc_permit);
                let body_str = String::from_utf8_lossy(&rendered.body);
                let err_val: serde_json::Value = serde_json::from_str(&body_str)
                    .unwrap_or_else(|_| json!({ "message": body_str }));
                let fail_frame = json!({
                    "type": "response.failed",
                    "sequence_number": 0,
                    "response": {
                        "object": "response",
                        "status": "failed",
                        "error": err_val.get("error").cloned().unwrap_or(err_val),
                    }
                })
                .to_string();
                if socket
                    .send(WsMessage::Text(fail_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(UnifiedExecutionOutcome::FallbackToNode) | Err(_) => {
                drop(conc_permit);
                let fail_frame = json!({
                    "type": "response.failed",
                    "sequence_number": 0,
                    "response": {
                        "object": "response",
                        "status": "failed",
                        "error": {
                            "code": "upstream_unavailable",
                            "message": "Responses WebSocket upstream unavailable",
                        }
                    }
                })
                .to_string();
                if socket
                    .send(WsMessage::Text(fail_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn wrap_streaming_body<B>(body: B, inflight: InflightGuard) -> Body
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let s = stream::unfold((body, inflight), |(mut body, inflight)| async move {
        loop {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Some((Ok::<Bytes, std::io::Error>(data), (body, inflight)));
                    }
                }
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (body, inflight)));
                }
                None => return None,
            }
        }
    });
    Body::from_stream(s)
}

/// Zero-buffering streaming HTTP/1.1 reverse proxy to hosted Node `127.0.0.1:<node_port>`.
async fn proxy_http_streaming(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target_uri_str = format!("http://{}{}", state.node_addr, path_and_query);
    let target_uri: Uri = match target_uri_str.parse() {
        Ok(u) => u,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "invalid_request_error", "message": format!("invalid target uri: {e}") } })),
            )
                .into_response();
        }
    };

    *req.uri_mut() = target_uri;
    strip_hop_by_hop_headers(req.headers_mut(), false);
    if let Ok(host_val) = HeaderValue::from_str(&state.node_addr) {
        req.headers_mut().insert(header::HOST, host_val);
    }

    match state.http_client.request(req).await {
        Ok(upstream_resp) => {
            let (mut parts, body) = upstream_resp.into_parts();
            strip_hop_by_hop_headers(&mut parts.headers, false);
            Response::from_parts(parts, wrap_streaming_body(body, inflight))
        }
        Err(e) => {
            warn!(error = %e, node = %state.node_addr, "reverse proxy to hosted Node failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": {
                        "type": "upstream_error",
                        "code": "node_control_plane_unreachable",
                        "message": "Hosted Node control-plane unreachable",
                    }
                })),
            )
                .into_response()
        }
    }
}

/// Bidirectional WebSocket Upgrade reverse proxy (`101 Switching Protocols` + `copy_bidirectional`).
async fn proxy_websocket_upgrade(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    let client_upgrade = hyper::upgrade::on(&mut req);

    let tcp = match TcpStream::connect(state.node_addr.as_str()).await {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            s
        }
        Err(e) => {
            warn!(error = %e, node = %state.node_addr, "WS proxy TCP connect failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "type": "upstream_error", "message": "WS upstream unreachable" } })),
            )
                .into_response();
        }
    };

    let io = TokioIo::new(tcp);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(e) => {
            warn!(error = %e, "WS proxy upstream handshake failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    tokio::spawn(async move {
        if let Err(e) = conn.with_upgrades().await {
            debug!(error = %e, "WS upstream connection ended");
        }
    });

    let mut up_req_builder = http::Request::builder()
        .method(req.method().clone())
        .uri(path_and_query);
    for (k, v) in req.headers() {
        if k == header::HOST {
            continue;
        }
        up_req_builder = up_req_builder.header(k, v);
    }
    up_req_builder = up_req_builder.header(header::HOST, state.node_addr.as_str());

    let up_req = match up_req_builder.body(Body::empty()) {
        Ok(r) => r,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let mut up_resp = match sender.send_request(up_req).await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "WS proxy upgrade request failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    if up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        tokio::spawn(async move {
            let _ws_inflight = inflight;
            match tokio::try_join!(client_upgrade, upstream_upgrade) {
                Ok((client_upgraded, upstream_upgraded)) => {
                    let mut client_io = TokioIo::new(client_upgraded);
                    let mut upstream_io = TokioIo::new(upstream_upgraded);
                    let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await;
                }
                Err(e) => {
                    debug!(error = %e, "WS bidirectional upgrade failed");
                }
            }
        });
    }

    let (parts, body) = up_resp.into_parts();
    Response::from_parts(parts, Body::new(body))
}

fn is_websocket_upgrade(headers: &http::HeaderMap) -> bool {
    let has_upgrade_hdr = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let has_conn_upgrade = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    has_upgrade_hdr && has_conn_upgrade
}

fn strip_hop_by_hop_headers(headers: &mut http::HeaderMap, preserve_upgrade: bool) {
    let extra: Vec<HeaderName> = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|conn| {
            conn.split(',')
                .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
                .collect()
        })
        .unwrap_or_default();

    for name in extra {
        if preserve_upgrade && name == header::UPGRADE {
            continue;
        }
        headers.remove(&name);
    }

    const HOP_HEADERS: &[HeaderName] = &[
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
    ];
    for h in HOP_HEADERS {
        if preserve_upgrade && *h == header::CONNECTION {
            continue;
        }
        headers.remove(h);
    }
    if !preserve_upgrade {
        headers.remove(header::UPGRADE);
    }
}
