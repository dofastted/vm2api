use crate::config::DataplaneMode;
use crate::handover::{GatewayRole, HandoverCoordinator, InflightGuard};
use crate::telemetry::{is_telemetry_path, telemetry_intercept_response};
use crate::wiring::{GatewayStatsCollector, SpecReloadCoordinator, parse_spec_reload_request_body};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_proto::{
    InboundGateOutcome, RawSseGateInput, StrictOfficialUserId, evaluate_inbound_gates,
    evaluate_raw_sse_gate, parse_anthropic_inbound,
};
use gateway_risk::{PreDispatchDecision, PreDispatchGate, PreDispatchInput};
use gateway_store::{
    AuthStore, FleetSnapshotStore, LogSink, QuotaCheckVerdict, StoreError, check_api_key_quota,
};
use gateway_upstream::{AnthropicRequestContext, FailoverRunner, GatewayError};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use scheduler_daemon::auth::{INTERNAL_TOKEN_HEADER, constant_time_token_eq};
use serde_json::json;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tracing::{debug, warn};

const MAX_ANTHROPIC_BODY_BYTES: usize = 64 * 1024 * 1024;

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
    /// Loopback host:port of the hosted Node control-plane child (e.g. `"127.0.0.1:8788"`).
    pub node_addr: Arc<String>,
    pub http_client: Client<HttpConnector, Body>,
    pub dataplane: Option<GatewayDataPlane>,
    pub internal_token: Option<Arc<String>>,
    pub stats: Option<GatewayStatsCollector>,
    pub spec_reload: Option<SpecReloadCoordinator>,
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
            node_addr: Arc::new(node_addr.into()),
            http_client,
            dataplane,
            internal_token: None,
            stats: None,
            spec_reload: None,
        }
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

    // 4. WebSocket Upgrade transparent tunnel (covers all 4 control-plane WS endpoints)
    if is_websocket_upgrade(req.headers()) {
        return proxy_websocket_upgrade(&state, req, inflight).await;
    }

    // 5. `/v1/messages` & `/messages` dataplane dispatch according to `KIN_RUST_DATAPLANE_MODE`
    if method == Method::POST && (path == "/v1/messages" || path == "/messages") {
        match state.dataplane_mode {
            DataplaneMode::Off => return proxy_http_streaming(&state, req, inflight).await,
            DataplaneMode::Shadow => return handle_anthropic_shadow(&state, req, inflight).await,
            DataplaneMode::Anthropic => {
                return handle_anthropic_native(&state, req, inflight).await;
            }
        }
    }

    // 6. All remaining routes (`/api/panel/*`, `/api/integration/*`, `/health`, `/v1/meta`,
    //    OpenAI/Gemini/Codex, etc.) transparently stream-proxy to hosted Node `127.0.0.1:8788`.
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

fn extract_api_key_token(headers: &http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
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
    None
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

async fn handle_anthropic_native(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let Some(dp) = state.dataplane.as_ref() else {
        // Dataplane traits not wired yet (e.g. scaffold/standalone host) -> fail-safe 503.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "type": "api_error",
                    "code": "dataplane_unwired",
                    "message": "Rust Anthropic dataplane is not initialized",
                }
            })),
        )
            .into_response();
    };

    let (parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, MAX_ANTHROPIC_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": { "type": "invalid_request_error", "message": format!("request body error: {e}") } })),
            )
                .into_response();
        }
    };

    let Some(raw_key) = extract_api_key_token(&parts.headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "type": "authentication_error", "message": "Missing API key" } })),
        )
            .into_response();
    };

    let api_key = match dp.auth_store.authenticate_api_key(&raw_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "type": "authentication_error", "message": "Invalid API key" } })),
            )
                .into_response();
        }
        Err(e) => {
            warn!(error = %e, "AuthStore error on /v1/messages");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "type": "api_error", "message": "Auth store unavailable" } })),
            )
                .into_response();
        }
    };

    // Enforce API key status, total USD quota, and 5h/1d/7d rolling spend windows.
    let now_ms = current_time_ms();
    match check_api_key_quota(&api_key, now_ms) {
        QuotaCheckVerdict::Allowed => {}
        QuotaCheckVerdict::StatusDisabled { status } => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "type": "permission_error",
                        "code": "api_key_disabled",
                        "message": format!("API key status is {status}"),
                    }
                })),
            )
                .into_response();
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "quota_exhausted",
                        "message": "API key quota exhausted",
                    }
                })),
            )
                .into_response();
        }
        QuotaCheckVerdict::WindowExceeded {
            window,
            reset_at_ms,
            ..
        } => {
            let retry_after = reset_at_ms.saturating_sub(now_ms).div_ceil(1_000).max(1);
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "rate_limit_exceeded",
                        "message": format!("API key {window} spend limit exceeded"),
                    }
                })),
            )
                .into_response();
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            return resp;
        }
    }

    let inbound = match parse_anthropic_inbound(raw_bytes) {
        Ok(parsed) => parsed,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "invalid_request_error", "message": e.to_string() } })),
            )
                .into_response();
        }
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

    // Enforce inbound dual-gates (`blocked_client`, Claude Desktop probe, `claude_code_only`).
    let routing = dp.fleet_store.routing();
    let (device_id, official_verdict, official_passthrough, strict_passthrough) =
        match evaluate_inbound_gates(&parts.headers, &inbound, &routing.raw, false) {
            InboundGateOutcome::BlockedClient(blocked) => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": {
                            "type": "permission_error",
                            "code": "blocked_client",
                            "message": format!("Client {} is not allowed", blocked.label),
                        }
                    })),
                )
                    .into_response();
            }
            InboundGateOutcome::ClaudeDesktopProbe => {
                return (
                    StatusCode::OK,
                    Json(json!({
                        "id": format!("msg_probe_{req_id}"),
                        "type": "message",
                        "role": "assistant",
                        "model": inbound.model.as_str(),
                        "content": [{ "type": "text", "text": "OK" }],
                        "stop_reason": "end_turn",
                        "stop_sequence": null,
                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                    })),
                )
                    .into_response();
            }
            InboundGateOutcome::ClaudeCodeOnlyRejected { .. } => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": {
                            "type": "permission_error",
                            "code": "claude_code_only",
                            "message": "Only official Claude Code clients are allowed",
                        }
                    })),
                )
                    .into_response();
            }
            InboundGateOutcome::Allowed {
                verdict,
                official_passthrough,
                strict_passthrough,
            } => {
                let dev = extract_device_id(&parts.headers, verdict.user_id.as_ref());
                (dev, verdict, official_passthrough, strict_passthrough)
            }
        };

    // Enforce API key concurrency limit; hold RAII permit until streaming response completes.
    let conc_permit = match dp
        .auth_store
        .acquire_concurrency(api_key.id.as_str(), api_key.max_concurrency.unwrap_or(0))
        .await
    {
        Ok(permit) => permit,
        Err(StoreError::ConcurrencyLimitExceeded { max, .. }) => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "concurrency_limit_exceeded",
                        "message": format!("API key max concurrency ({max}) exceeded"),
                    }
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return resp;
        }
        Err(e) => {
            warn!(error = %e, "AuthStore concurrency check error on /v1/messages");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "type": "api_error", "message": "Concurrency limiter unavailable" } })),
            )
                .into_response();
        }
    };

    let origin_pool_id = resolve_origin_pool_id(&parts.headers, &api_key.allowed_pool_ids);

    let client_ip = extract_client_ip(&parts.headers);
    let ctx = AnthropicRequestContext {
        request_id: req_id,
        api_key,
        headers: parts.headers,
        client_ip,
        device_id,
        origin_pool_id,
        strict_passthrough,
        official_passthrough,
        official_verdict: Some(official_verdict),
        ..Default::default()
    };

    match dp.failover.execute_anthropic(ctx, inbound).await {
        Ok(stream_resp) => {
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
            let status = StatusCode::from_u16(http_status).unwrap_or(StatusCode::FORBIDDEN);
            (
                status,
                Json(json!({ "error": { "type": "permission_error", "code": code, "message": message } })),
            )
                .into_response()
        }
        Err(GatewayError::Schedule(sched_err)) => {
            let status = StatusCode::from_u16(sched_err.http_status_code())
                .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let mut resp = (status, Json(sched_err.to_envelope())).into_response();
            if let Some(sec) = sched_err.retry_after_sec() {
                if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
            }
            resp
        }
        Err(GatewayError::Proto(proto_err)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_request",
                    "message": proto_err.to_string(),
                }
            })),
        )
            .into_response(),
        Err(e) => {
            warn!(error = %e, "native Anthropic dataplane error");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "type": "api_error", "message": e.to_string() } })),
            )
                .into_response()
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
