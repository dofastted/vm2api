use crate::config::{DataplaneMode, DataplanePlatforms, GatewayConfig};
use crate::control_plane::ControlPlaneRuntime;
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::{GatewayRole, HandoverCoordinator, InflightGuard};
use crate::route_manifest::RouteOwnership;
use crate::telemetry::{is_telemetry_path, telemetry_intercept_response};
use crate::wiring::{GatewayStatsCollector, SpecReloadCoordinator, parse_spec_reload_request_body};
use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::{SinkExt, stream};
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::InboundParser;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_proto::wire::openai_responses::{OpenAiResponsesWireParser, render_ws_warmup_events};
use gateway_proto::{StrictOfficialUserId, is_count_tokens_enabled};
use gateway_risk::PreDispatchGate;
use gateway_store::{
    ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, FleetSnapshotStore, LogSink,
    MASTER_API_KEY_ID, PANEL_SESSION_KEY_PREFIX, QuotaCheckVerdict, RpmCheckResult, RpmReservation,
    SidebandObservabilitySink, StoreError, UsageLogRow, check_api_key_quota,
};
use gateway_upstream::{
    AGENT_SESSION_DEFAULT_TIMEOUT_MS, AgentSessionClient, AgentSessionDispatchRequest,
    AgentSessionDispatchResult, AgentSessionStreamEvent, AgentSessionTerminalUsage,
    ClusterDirectDialer, DebugOutboundCapture, DebugRecordInput, DebugResponseCapture,
    EnabledTargetPlatforms, FailoverRunner, GatewayError, InboundEndpointKind, LeaseGuard,
    PriceCatalog, PricingChannelContext, ResolvedRequestLog, UnifiedExecutionOutcome,
    UnifiedPricingInput, UnifiedRequestContext, api_key_kind_for_log, build_request_debug_row,
    compute_model_mismatch, derive_scoped_kernel_session_id, emit_sideband_observability,
    extract_upstream_error_type, format_utc_rfc3339_ms, group_id_for_log, has_valid_agent_prompt,
    resolve_agent_tenant_principal, resolve_request_log, should_force_sync_flush,
    summarize_schedule_error,
};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use scheduler_core::SchedulerEngine;
use scheduler_daemon::auth::{INTERNAL_TOKEN_HEADER, constant_time_token_eq};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, ErrorClass, FailureReport, ModelFamily, NodeKey, PoolBindingMode,
    ReleaseOutcome,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tracing::{debug, warn};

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
    pub engine: Arc<SchedulerEngine>,
    pub auth_store: Arc<dyn AuthStore>,
    pub fleet_store: Arc<dyn FleetSnapshotStore>,
    pub pre_dispatch: Arc<dyn PreDispatchGate>,
    pub failover: Arc<FailoverRunner>,
    pub log_sink: Arc<dyn LogSink>,
    pub agent_sessions: Arc<AgentSessionClient>,
    pub price_catalog: Arc<PriceCatalog>,
    pub direct_dialer: Arc<ClusterDirectDialer>,
    pub observability: Option<Arc<dyn SidebandObservabilitySink>>,
}

#[derive(Clone, Debug, Default)]
pub struct GatewayRuntimeMeta {
    pub project_root: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub base_url: Option<String>,
    pub rewrite_enabled: bool,
}

impl GatewayRuntimeMeta {
    pub fn from_config(cfg: &GatewayConfig) -> Self {
        let base_url = std::env::var("PUBLIC_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let host = std::env::var("PUBLIC_HOST").ok()?;
                let trimmed = host.trim();
                let lower = trimmed.to_ascii_lowercase();
                if trimmed.is_empty() || matches!(lower.as_str(), "0.0.0.0" | "::" | "::0" | "[::]")
                {
                    return None;
                }
                let scheme = std::env::var("PUBLIC_SCHEME")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "http".to_owned());
                if scheme == "https" {
                    Some(format!("{scheme}://{trimmed}"))
                } else {
                    Some(format!("{scheme}://{trimmed}:{}", cfg.listen_port))
                }
            });
        let rewrite_enabled = std::env::var("KIN_REWRITE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Self {
            project_root: Some(cfg.project_root.clone()),
            data_dir: Some(cfg.data_dir.clone()),
            base_url,
            rewrite_enabled,
        }
    }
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
    pub self_rate_limiter: GatewayRateLimiter,
    pub max_body_bytes: usize,
    pub restoring: Arc<AtomicBool>,
    pub runtime_meta: Arc<GatewayRuntimeMeta>,
    /// Route ownership manifest: classifies every request forwarded to Node (observe only).
    pub route_ownership: Arc<RouteOwnership>,
    /// Optional in-process Rust control plane (mounted only when at least one control-plane
    /// route group is assigned to `rust` via `KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_*`).
    pub control_plane: Option<Arc<ControlPlaneRuntime>>,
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
        let restoring_env = std::env::var("KIN_GATEWAY_RESTORING")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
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
            self_rate_limiter: GatewayRateLimiter::new(60.0, 1.0, true),
            max_body_bytes: crate::config::DEFAULT_MAX_BODY_CEILING_BYTES,
            restoring: Arc::new(AtomicBool::new(restoring_env)),
            runtime_meta: Arc::new(GatewayRuntimeMeta::default()),
            route_ownership: Arc::new(RouteOwnership::embedded_default()),
            control_plane: None,
        }
    }

    pub fn with_route_ownership(mut self, route_ownership: Arc<RouteOwnership>) -> Self {
        self.route_ownership = route_ownership;
        self
    }

    pub fn with_control_plane(mut self, control_plane: Arc<ControlPlaneRuntime>) -> Self {
        self.control_plane = Some(control_plane);
        self
    }

    pub fn with_internal_token(mut self, internal_token: impl Into<String>) -> Self {
        self.internal_token = Some(Arc::new(internal_token.into()));
        self
    }

    pub fn with_restoring(mut self, restoring: Arc<AtomicBool>) -> Self {
        self.restoring = restoring;
        self
    }

    pub fn with_runtime_meta(mut self, meta: GatewayRuntimeMeta) -> Self {
        self.runtime_meta = Arc::new(meta);
        self
    }

    pub fn with_rate_limiter(mut self, rate_limiter: GatewayRateLimiter) -> Self {
        self.rate_limiter = Some(rate_limiter);
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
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

    // 1b'. Internal route-ownership counters (token-protected): what was forwarded to Node and
    //      whether the route manifest knows it.
    if method == Method::GET && path == "/internal/v1/gateway/routes" {
        return handle_internal_gateway_routes(&state, req.headers());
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

    // 1d. Internal restore-in-progress state toggle (token-protected, synced from backupService.isRestoring)
    if path == "/internal/v1/gateway/restoring" {
        if method != Method::POST {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "method_not_allowed",
                        "message": "POST required for /internal/v1/gateway/restoring",
                    }
                })),
            )
                .into_response();
        }
        return handle_internal_gateway_restoring(&state, req).await;
    }

    // 1e. CORS preflight `OPTIONS *` (`src/server.mjs:2759`, before Standby/Draining guards)
    if method == Method::OPTIONS && state.route_ownership.other_owned_by_rust() {
        return crate::cp_routes::other_routes::handle_options_preflight(
            req.headers(),
            state.runtime_meta.base_url.as_deref(),
        );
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

    // 3b. Restore-in-progress 429 guard (`src/server.mjs:2669` `backupService.isRestoring`)
    let is_agent_sessions = is_agent_sessions_request(&method, req.uri());
    if state.restoring.load(Ordering::Acquire)
        && (is_agent_sessions
            || path.starts_with("/v1/")
            || path.starts_with("/v1beta/")
            || path == "/messages"
            || path == "/chat/completions"
            || path == "/completions"
            || path == "/responses"
            || path == "/files"
            || path == "/realtime"
            || path.starts_with("/realtime/"))
    {
        return restore_in_progress_429_response();
    }

    // 3c. Native Leader `GET /health`, `GET /` (when `other` is rust-owned), & `GET /v1/meta`
    //     (`src/server.mjs:2870-2911`)
    if method == Method::GET && path == "/health" {
        return handle_leader_health(&state);
    }
    if method == Method::GET && path == "/" && state.route_ownership.other_owned_by_rust() {
        return handle_leader_health(&state);
    }
    if method == Method::GET && path == "/v1/meta" {
        return handle_v1_meta(&state);
    }

    // 4. WebSocket Upgrade: native Rust `/v1/responses` when Codex/API dataplane is enabled,
    //    native Rust control-plane terminal/desktop/shell WS when its route group is `rust`,
    //    otherwise transparent tunnel to hosted Node.
    if is_websocket_upgrade(req.headers()) {
        if (path == "/v1/responses" || path == "/responses")
            && state.dataplane.is_some()
            && (state.dataplane_platforms.codex || state.dataplane_platforms.api)
        {
            return handle_responses_websocket(&state, req, inflight).await;
        }
        if let Some(sb_path) =
            crate::cp_routes::inference_extra::parse_codex_realtime_sideband_path(&path)
        {
            return crate::cp_routes::inference_extra::handle_codex_realtime_sideband_ws(
                &state, sb_path, req, inflight,
            )
            .await;
        }
        if let Some(cp) = state.control_plane.as_ref() {
            if state
                .route_ownership
                .should_serve_control_plane_ws_in_rust(&path)
            {
                let _inflight = inflight;
                return cp.dispatch_ws(req).await;
            }
        }
        return proxy_websocket_upgrade(&state, req, inflight).await;
    }

    // 4b. Plain HTTP GET on `/v1/responses` | `/responses` (`src/server.mjs:3046`) or
    //     `/v1/realtime` | `/v1/realtime/calls/:call_id` -> 426
    if method == Method::GET
        && (path == "/v1/responses"
            || path == "/responses"
            || crate::cp_routes::inference_extra::parse_codex_realtime_sideband_path(&path)
                .is_some())
    {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "websocket_upgrade_required",
                    "message": "WebSocket upgrade required",
                }
            })),
        )
            .into_response();
    }

    // 4b. Native Rust Google AI Plan Panel APIs (`/api/panel/gemini/google-ai-plan/*`)
    if crate::google_ai_plan_routes::is_google_ai_plan_panel_path(&path) {
        if let Some(dp) = state.dataplane.as_ref() {
            return crate::google_ai_plan_routes::handle_panel_google_ai_plan(&state, dp, req)
                .await;
        }
    }

    // 4b'. Native Rust Control Plane (`/api/integration/*`, `/api/panel/*`, `/admin/*`, static
    //      `web/dist`) dispatched strictly according to `RouteOwnership`
    //      (`KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_<GROUP>`).
    if let Some(cp) = state.control_plane.as_ref() {
        if (path == "/api/integration" || path.starts_with("/api/integration/"))
            && state.route_ownership.owner_of("integration") == crate::route_manifest::Owner::Rust
        {
            let _inflight = inflight;
            return cp.dispatch_integration(req).await;
        }
        if state
            .route_ownership
            .should_serve_control_plane_http_in_rust(method.as_str(), &path)
            || state
                .route_ownership
                .should_serve_other_admin_in_rust(method.as_str(), &path)
        {
            let _inflight = inflight;
            return cp.dispatch_http(req).await;
        }
        if state
            .route_ownership
            .should_serve_static_console_in_rust(method.as_str(), &path)
        {
            let req_headers = req.headers().clone();
            if let Some(resp) = cp.try_serve_web_dist(&method, &path, &req_headers).await {
                let _inflight = inflight;
                return resp;
            }
        }
    }

    // 4c. P2 Native Read-Only Public Routes (`GET /v1/me/{quota,usage}`, `GET /v1/usage`,
    //     `GET /v1/models`, `/models`, `/v1beta/models`, standalone `/v1/google-ai-plan/*models`,
    //     and single-model `GET`)
    if method == Method::GET {
        if let Some(dp) = state.dataplane.as_ref() {
            if let Some((is_v1beta, single_model)) =
                crate::google_ai_plan_routes::parse_standalone_models_route(&path)
            {
                let req_id = resolve_request_id(req.headers());
                let wire_proto = if is_v1beta {
                    WireProtocol::Gemini
                } else {
                    WireProtocol::OpenAiChat
                };
                let resp = crate::google_ai_plan_routes::handle_standalone_models(
                    &state,
                    dp,
                    is_v1beta,
                    single_model,
                    req.headers(),
                    req.uri(),
                )
                .await;
                return stamp_dataplane_response(resp, Some(wire_proto), req_id.as_str()).await;
            }
            if path == "/v1/me/quota" {
                let req_id = resolve_request_id(req.headers());
                let resp =
                    crate::p2_routes::handle_me_quota(&state, dp, req.headers(), req.uri()).await;
                return stamp_dataplane_response(
                    resp,
                    Some(WireProtocol::OpenAiChat),
                    req_id.as_str(),
                )
                .await;
            }
            if path == "/v1/me/usage" {
                let req_id = resolve_request_id(req.headers());
                let resp =
                    crate::p2_routes::handle_me_usage(&state, dp, req.headers(), req.uri()).await;
                return stamp_dataplane_response(
                    resp,
                    Some(WireProtocol::OpenAiChat),
                    req_id.as_str(),
                )
                .await;
            }
            if state.dataplane_platforms.any_enabled() {
                if path == "/v1/usage" {
                    let req_id = resolve_request_id(req.headers());
                    let resp =
                        crate::p2_routes::handle_user_usage(&state, dp, req.headers(), req.uri())
                            .await;
                    return stamp_dataplane_response(
                        resp,
                        Some(WireProtocol::OpenAiChat),
                        req_id.as_str(),
                    )
                    .await;
                }
                if let Some((models_route, single_model)) =
                    crate::p2_routes::parse_models_route(&path)
                {
                    let req_id = resolve_request_id(req.headers());
                    let wire_proto = match &models_route {
                        crate::p2_routes::ModelsEndpointRoute::ListGeminiV1Beta
                        | crate::p2_routes::ModelsEndpointRoute::Single { v1beta: true } => {
                            WireProtocol::Gemini
                        }
                        _ => WireProtocol::OpenAiChat,
                    };
                    let resp = crate::p2_routes::handle_models_route(
                        &state,
                        dp,
                        models_route,
                        single_model,
                        req.headers(),
                        req.uri(),
                    )
                    .await;
                    return stamp_dataplane_response(resp, Some(wire_proto), req_id.as_str()).await;
                }
            }
        }
    }

    // 5b. CRAG V5.1 `POST /v1/agent/sessions` (native Rust multisession streaming when Anthropic
    //     dataplane is enabled; falls back to hosted Node `:8788` otherwise).
    //     Uses WHATWG URL path normalization matching Node so dot-segments cannot bypass Rust.
    if is_agent_sessions {
        if state.dataplane_platforms.anthropic && state.dataplane.is_some() {
            return handle_agent_sessions_http(&state, req, inflight).await;
        }
        return proxy_http_streaming(&state, req, inflight).await;
    }

    // 5c. P2 Native Action Routes:
    //     - `POST /v1/alpha/search` | `/alpha/search` (Codex search; falls back to Node when codex=false)
    //     - `POST /v1/images/generations` | `/images/generations` & `edits` (Gemini & Codex images)
    if method == Method::POST && (path == "/v1/alpha/search" || path == "/alpha/search") {
        if state.dataplane_platforms.codex {
            if let Some(dp) = state.dataplane.as_ref() {
                return crate::p2_routes::handle_alpha_search(&state, dp, req, inflight).await;
            }
        }
        return proxy_http_streaming(&state, req, inflight).await;
    }
    if method == Method::POST {
        if let Some(kind) = match path.as_str() {
            "/v1/images/generations" | "/images/generations" => Some("generations"),
            "/v1/images/edits" | "/images/edits" => Some("edits"),
            _ => None,
        } {
            if state.dataplane_platforms.codex || state.dataplane_platforms.gemini {
                if let Some(dp) = state.dataplane.as_ref() {
                    return crate::p2_routes::handle_images(&state, dp, kind, req, inflight).await;
                }
            }
            return proxy_http_streaming(&state, req, inflight).await;
        }
    }

    // 5d. Standalone Google AI Plan direct `pi` / Interactions `:createPerUserQuota` access point
    //     (strictly Rust-native; never falls back to Node `.mjs`).
    if method == Method::POST && crate::google_ai_plan_routes::is_native_interactions_path(&path) {
        if let Some(dp) = state.dataplane.as_ref() {
            return crate::google_ai_plan_routes::handle_native_interactions(
                &state, dp, req, inflight,
            )
            .await;
        }
    }

    // 5d2. OpenAI `POST /v1/audio/transcriptions` | `/audio/transcriptions` (Rust-only; Gemini
    //      transcription through the unified dataplane, explicit 503 when it is unavailable).
    if method == Method::POST
        && crate::cp_routes::inference_extra::is_audio_transcriptions_path(&path)
    {
        return crate::cp_routes::inference_extra::handle_audio_transcriptions(
            &state, req, inflight,
        )
        .await;
    }

    // 5d3. Codex Kernel ABI 2 native `/v1/files` & `/v1/realtime/calls*` (Rust-only).
    if method == Method::POST {
        if crate::cp_routes::inference_extra::is_codex_files_path(&path) {
            return crate::cp_routes::inference_extra::handle_codex_files_upload(
                &state, req, inflight,
            )
            .await;
        }
        if crate::cp_routes::inference_extra::is_codex_realtime_create_path(&path) {
            return crate::cp_routes::inference_extra::handle_codex_realtime_create(
                &state, req, inflight,
            )
            .await;
        }
        if let Some(call_id) =
            crate::cp_routes::inference_extra::parse_codex_realtime_hangup_path(&path)
        {
            return crate::cp_routes::inference_extra::handle_codex_realtime_hangup(
                &state, call_id, req, inflight,
            )
            .await;
        }
    }

    // 5e. Wave 4.2 native Rust inference routes:
    //     - `POST /v1/completions` | `/completions` (OpenAI legacy text completions bridge)
    //     - `POST /v1/gemini/sessions/:sessionId` (Gemini sticky session turn)
    if state.dataplane_platforms.any_enabled() && method == Method::POST {
        if path == "/v1/completions" || path == "/completions" {
            return crate::cp_routes::inference_extra::handle_openai_completions_http(
                &state, req, inflight,
            )
            .await;
        }
        if let Some(session_id) =
            crate::cp_routes::inference_extra::parse_gemini_session_path(&path)
        {
            return crate::cp_routes::inference_extra::handle_gemini_session_post(
                &state, session_id, req, inflight,
            )
            .await;
        }
    }

    // 6. Full-protocol unified Rust dataplane dispatch across Anthropic, OpenAI Chat,
    //    OpenAI Responses (+ count_tokens / input_tokens), Gemini `/v1beta/models/*` & `/v1/models/*`,
    //    AND standalone `/v1/google-ai-plan/*` (or explicit `x-vm2api-gemini-transport: google_ai_plan`).
    let is_explicit_gap =
        crate::google_ai_plan_routes::is_explicit_google_ai_plan_request(&path, req.headers());
    if is_explicit_gap || state.dataplane_platforms.any_enabled() {
        if let Some(endpoint_kind) = classify_inbound_http_route(&method, req.uri()) {
            return handle_unified_http(&state, endpoint_kind, req, inflight).await;
        }
    }

    // 7. Catch-all `GET /**` 404 when `other` is owned by Rust (after static disk lookup and
    //    every API/panel/inference route had its turn), otherwise transparently stream-proxy to
    //    hosted Node `127.0.0.1:8788` (a JSON 404 in zero-Node mode, see `proxy_http_streaming`).
    if state
        .route_ownership
        .should_serve_catchall_in_rust(method.as_str(), &path)
    {
        return crate::cp_routes::other_routes::server_not_found_response(
            &path,
            req.headers(),
            state.runtime_meta.base_url.as_deref(),
        );
    }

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

pub(crate) fn is_internal_token_authorized(
    state: &GatewayHttpState,
    headers: &http::HeaderMap,
) -> bool {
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

fn handle_internal_gateway_routes(state: &GatewayHttpState, headers: &http::HeaderMap) -> Response {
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
    (StatusCode::OK, Json(state.route_ownership.snapshot())).into_response()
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

async fn handle_internal_gateway_restoring(state: &GatewayHttpState, req: Request) -> Response {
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
    let raw = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_json",
                        "message": format!("failed to read restoring body: {e}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_json",
                    "message": "Invalid JSON body",
                }
            })),
        )
            .into_response();
    };
    let Some(next) = val.get("restoring").and_then(serde_json::Value::as_bool) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_field",
                    "message": "restoring boolean required",
                }
            })),
        )
            .into_response();
    };
    state.restoring.store(next, Ordering::Release);
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "restoring": next })),
    )
        .into_response()
}

fn restore_in_progress_429_response() -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": {
                "type": "overloaded_error",
                "code": "restore_in_progress",
                "message": "负载过高稍后重试",
                "request_id": serde_json::Value::Null,
            }
        })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

fn gateway_features_list(count_tokens_enabled: bool) -> Vec<&'static str> {
    let mut out = vec![
        "passthrough",
        "stream",
        "verified-stream",
        "protocol-convert",
        "go-slot-worker",
        "account-pool-failover",
        "tools",
        "client-workspace",
        "api-direct-kernel",
        "account_usage",
    ];
    if count_tokens_enabled {
        out.push("count_tokens");
    }
    out
}

fn gateway_capabilities_json() -> serde_json::Value {
    json!({
        "runtime": "docker-container",
        "kernel": "mixed-os-docker",
        "worker": "go-slot-worker",
        "client_tools": true,
        "images": true,
        "multi_turn_native": true,
        "sticky": "vm-account",
        "claude_session": false,
        "workspace_default": "client",
        "tool_execution": "client",
        "forward_default": "relay",
        "stream_delivery_default": "realtime",
        "stream_delivery_optional": "verified",
    })
}

fn gateway_limitations_json() -> serde_json::Value {
    json!({
        "client_tools": "kept in native Messages and executed by the caller",
        "images": "all native Messages image blocks are forwarded by the Go slot worker",
        "multi_turn_native": "full Messages history is preserved for every account attempt",
        "claude_session": "sticky commits only after a terminally verified response",
        "kernel": "one Docker container and one long-lived Go worker per slot; not a KVM guest",
        "workspace": "client only; VM/Claude-CLI inference has been removed",
        "forward": "Rust kernel uses slot egress (SOCKS5 or local) with no Go hop",
        "oauth": "the Go slot worker Refresher.Ensure is the sole refresh manager and uses the same slot SOCKS5",
        "realtime_stream": "account failover stops after the first downstream business event; verified mode buffers to message_stop",
    })
}

fn read_active_vm_info(project_root: Option<&PathBuf>) -> (Option<String>, Option<String>) {
    let Some(root) = project_root else {
        return (None, None);
    };
    let active_path = root.join("vms").join("active.json");
    let Ok(active_raw) = std::fs::read_to_string(&active_path) else {
        return (None, None);
    };
    let Ok(active_json) = serde_json::from_str::<serde_json::Value>(&active_raw) else {
        return (None, None);
    };
    let Some(vm_id) = active_json
        .get("active_vm")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return (None, None);
    };
    let vm_path = root.join("vms").join(format!("{vm_id}.json"));
    let email = std::fs::read_to_string(&vm_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("email")
                .and_then(|e| e.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    (Some(vm_id), email)
}

fn read_intercept_rules_count(project_root: Option<&PathBuf>) -> usize {
    let Some(root) = project_root else {
        return 0;
    };
    let rules_path = crate::config::resolve_project_config_file(root, "intercept-rules.json");
    let Ok(raw) = std::fs::read_to_string(rules_path) else {
        return 0;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return 0;
    };
    val.get("rules")
        .and_then(|v| v.as_array())
        .map_or_else(|| val.as_array().map_or(0, Vec::len), Vec::len)
}

fn handle_leader_health(state: &GatewayHttpState) -> Response {
    let count_tokens = state
        .dataplane
        .as_ref()
        .is_none_or(|dp| is_count_tokens_enabled(&dp.fleet_store.routing().raw));
    let (active_vm, _) = read_active_vm_info(state.runtime_meta.project_root.as_ref());
    let intercept_rules = read_intercept_rules_count(state.runtime_meta.project_root.as_ref());
    let stats_json = state
        .stats
        .as_ref()
        .and_then(|s| serde_json::to_value(s.snapshot()).ok())
        .unwrap_or_else(|| json!({}));

    let api_kernel_bin = state
        .runtime_meta
        .project_root
        .as_ref()
        .is_some_and(|r| r.join("bin").join("kin-api-kernel").exists());
    let api_kernel_socket = state
        .runtime_meta
        .data_dir
        .as_ref()
        .is_some_and(|d| d.join("run").join("api-kernel.sock").exists());
    let endpoints_count = state.dataplane.as_ref().map_or(0, |dp| {
        dp.fleet_store
            .list_api_endpoints()
            .iter()
            .filter(|ep| ep.enabled)
            .count()
    });

    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "vm2api",
            "base_url": state.runtime_meta.base_url,
            "rewrite": if state.runtime_meta.rewrite_enabled { "on" } else { "off" },
            "intercept_rules": intercept_rules,
            "active_vm": active_vm,
            "features": gateway_features_list(count_tokens),
            "capabilities": gateway_capabilities_json(),
            "limitations": gateway_limitations_json(),
            "stats": stats_json,
            "health_probe": state.dataplane.as_ref().map_or(serde_json::Value::Null, |dp| {
                let hp = gateway_proto::health_probe::HealthProbeConfig::from_routing_json(
                    &dp.fleet_store.routing().raw,
                );
                json!({
                    "enabled": hp.enabled,
                    "realtime_probe": hp.realtime_probe,
                    "cache_default_enabled": hp.cache_default.enabled,
                })
            }),
            "api_kernel": {
                "bin": api_kernel_bin,
                "socket": api_kernel_socket,
                "endpoints": endpoints_count,
            },
        })),
    )
        .into_response()
}

fn handle_v1_meta(state: &GatewayHttpState) -> Response {
    let count_tokens = state
        .dataplane
        .as_ref()
        .is_none_or(|dp| is_count_tokens_enabled(&dp.fleet_store.routing().raw));
    let (vm_id, vm_email) = read_active_vm_info(state.runtime_meta.project_root.as_ref());
    let mut endpoints = serde_json::Map::from_iter([
        ("chat_completions".to_owned(), json!("/v1/chat/completions")),
        ("responses".to_owned(), json!("/v1/responses")),
        ("messages".to_owned(), json!("/v1/messages")),
        ("usage".to_owned(), json!("/v1/usage")),
        ("me_quota".to_owned(), json!("/v1/me/quota")),
        ("me_usage".to_owned(), json!("/v1/me/usage")),
        ("models".to_owned(), json!("/v1/models")),
        (
            "intercept_rules".to_owned(),
            json!("/admin/intercept/rules"),
        ),
    ]);
    if count_tokens {
        endpoints.insert(
            "count_tokens".to_owned(),
            json!("/v1/messages/count_tokens"),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "base_url": state.runtime_meta.base_url,
            "rewrite_default": state.runtime_meta.rewrite_enabled,
            "features": gateway_features_list(count_tokens),
            "capabilities": gateway_capabilities_json(),
            "limitations": gateway_limitations_json(),
            "endpoints": endpoints,
            "vm": {
                "id": vm_id,
                "email": vm_email,
            },
        })),
    )
        .into_response()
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

pub(crate) fn extract_api_key_token_with_uri(
    headers: &http::HeaderMap,
    uri: Option<&Uri>,
) -> Option<String> {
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
    let raw_path = uri.path();
    let path = crate::google_ai_plan_routes::strip_standalone_google_ai_plan_prefix(raw_path)
        .unwrap_or(raw_path);
    match path {
        "/v1/messages" | "/messages" => Some(InboundEndpointKind::AnthropicMessages),
        "/v1/messages/count_tokens" | "/messages/count_tokens" => {
            Some(InboundEndpointKind::AnthropicCountTokens)
        }
        "/v1/chat/completions" | "/chat/completions" => {
            Some(InboundEndpointKind::OpenAiChatCompletions)
        }
        "/v1/responses" | "/responses" => Some(InboundEndpointKind::OpenAiResponsesHttp),
        "/v1/responses/compact" | "/responses/compact" => {
            Some(InboundEndpointKind::OpenAiResponsesCompact)
        }
        "/v1/responses/input_tokens" | "/responses/input_tokens" => {
            Some(InboundEndpointKind::OpenAiResponsesInputTokens)
        }
        _ if path.starts_with("/v1beta/models/")
            || path.starts_with("/v1/models/")
            || path.starts_with("/models/") =>
        {
            if path.ends_with(":generateContent")
                || path.ends_with(":streamGenerateContent")
                || path.ends_with(":countTokens")
            {
                let pq = match uri.query() {
                    Some(q) if !q.is_empty() => format!("{path}?{q}"),
                    _ => path.to_owned(),
                };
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

pub(crate) fn rendered_to_axum_response(
    rendered: gateway_proto::wire::RenderedClientResponse,
) -> Response {
    let mut builder = Response::builder().status(rendered.status);
    for (k, v) in &rendered.headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from(rendered.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn localized_error_response(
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

/// Response extension set on anything streamed back from hosted Node: Node already owns that
/// response's `x-request-id` header and `error.request_id`, so [`stamp_dataplane_response`] leaves
/// it untouched (a Rust-generated id would disagree with Node's header).
#[derive(Clone, Copy)]
struct NodeProxiedResponse;

pub(crate) fn mark_node_proxied(mut resp: Response) -> Response {
    resp.extensions_mut().insert(NodeProxiedResponse);
    resp
}

/// Resolve per-request correlation ID matching Node `newRequestId` SSOT (`src/lib/admin/request-log.mjs`):
/// adopt trimmed inbound `x-request-id` when non-empty, visible ASCII and `<= 128` bytes (Node counts
/// UTF-16 units, identical for ASCII); otherwise generate a canonical lowercase RFC 4122 UUID v4.
pub fn resolve_request_id(headers: &http::HeaderMap) -> CompactString {
    if let Some(incoming) = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        return CompactString::from(incoming);
    }
    CompactString::from(uuid::Uuid::new_v4().to_string())
}

/// Largest error body [`stamp_dataplane_response`] will buffer to backfill `error.request_id`.
const STAMP_MAX_ERROR_BODY_BYTES: u64 = 65_536;

/// Stamp `x-request-id` on Rust dataplane HTTP responses (`src/lib/http/respond.mjs` SSOT),
/// and backfill `error.request_id` on non-Gemini 4xx/5xx JSON error envelopes (`src/lib/core/errors.mjs` SSOT).
///
/// This is the single place the id is attached: handlers render errors without knowing the
/// request id, and the entry wrappers call this once on the way out. Responses proxied from hosted
/// Node ([`mark_node_proxied`]) are left as Node produced them. Only bodies whose size is known up
/// front and `<= 64 KiB` are buffered; streamed or larger bodies keep the header but are never read.
pub(crate) async fn stamp_dataplane_response(
    mut resp: Response,
    proto: Option<WireProtocol>,
    req_id: &str,
) -> Response {
    use axum::body::HttpBody;

    if resp.extensions().get::<NodeProxiedResponse>().is_some() {
        return resp;
    }
    let rid = req_id.trim();
    if rid.is_empty() {
        return resp;
    }
    if !resp.headers().contains_key("x-request-id") {
        if let Ok(hv) = HeaderValue::from_str(rid) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-request-id"), hv);
        }
    }
    if resp.status().as_u16() < 400 || matches!(proto, Some(WireProtocol::Gemini)) {
        return resp;
    }
    if resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let is_json = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
    if !is_json {
        return resp;
    }

    if resp
        .body()
        .size_hint()
        .exact()
        .is_none_or(|n| n > STAMP_MAX_ERROR_BODY_BYTES)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let Ok(collected) = body.collect().await else {
        // The body is already consumed and cannot be restored; do not leave a stale length behind.
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::empty());
    };
    let bytes = collected.to_bytes();
    let rewritten = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|mut val| {
            let err_obj = val
                .get_mut("error")
                .and_then(serde_json::Value::as_object_mut)?;
            if err_obj.contains_key("request_id") {
                return None;
            }
            err_obj.insert(
                "request_id".to_owned(),
                serde_json::Value::String(rid.to_owned()),
            );
            serde_json::to_vec(&val).ok()
        });
    let Some(rewritten) = rewritten else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if parts.headers.contains_key(header::CONTENT_LENGTH) {
        if let Ok(cl) = HeaderValue::from_str(&rewritten.len().to_string()) {
            parts.headers.insert(header::CONTENT_LENGTH, cl);
        }
    }
    Response::from_parts(parts, Body::from(rewritten))
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn extract_client_ip(headers: &http::HeaderMap) -> Option<CompactString> {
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

pub(crate) fn extract_device_id(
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

/// Resolve `origin_pool_id` for `/v1/agent/sessions`:
/// Only master/admin-panel sessions (`api_key.is_master_session()`) may pick an arbitrary pool via
/// `x-vm2api-pool` when unbound; managed keys may ONLY select pools explicitly authorized in
/// `allowed_pool_ids` / `default_pool_id`, falling back to their bound default or `__virtual_claude__`.
pub fn resolve_origin_pool_id(
    headers: &http::HeaderMap,
    api_key: &ApiKeyAuthRecord,
) -> CompactString {
    let requested = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    api_key
        .resolve_requested_pool_id(requested)
        .unwrap_or_else(|| CompactString::const_new("__virtual_claude__"))
}

pub(crate) fn flatten_headers_lowercase(headers: &http::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    out
}

pub(crate) async fn authenticate_and_check_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
) -> Result<ApiKeyAuthRecord, Response> {
    authenticate_and_gate_quota(dp, rate_limiter, headers, uri, proto, true)
        .await
        .map(|(rec, _)| rec)
}

pub(crate) async fn authenticate_and_peek_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
) -> Result<ApiKeyAuthRecord, Response> {
    authenticate_and_gate_quota(dp, rate_limiter, headers, uri, proto, false)
        .await
        .map(|(rec, _)| rec)
}

pub(crate) async fn rollback_rpm_bounded(
    dp: &GatewayDataPlane,
    handover: &Arc<HandoverCoordinator>,
    key_id: &str,
    reservation: RpmReservation,
    deadline: tokio::time::Instant,
) {
    let auth_store = Arc::clone(&dp.auth_store);
    let key_id = key_id.to_owned();
    let inflight_rb = handover.track_request();
    let mut rb_task = tokio::spawn(async move {
        let _inflight = inflight_rb;
        auth_store
            .rollback_rpm_reservation(key_id.as_str(), reservation)
            .await;
    });
    let wait_until = std::cmp::min(
        deadline,
        tokio::time::Instant::now() + std::time::Duration::from_millis(500),
    );
    if tokio::time::Instant::now() < wait_until {
        let _ = tokio::time::timeout_at(wait_until, &mut rb_task).await;
    }
}

struct PendingRpmChargeGuard {
    handover: Arc<HandoverCoordinator>,
    auth_store: Arc<dyn AuthStore>,
    key_id: CompactString,
    task: Option<tokio::task::JoinHandle<Result<RpmCheckResult, StoreError>>>,
}

impl PendingRpmChargeGuard {
    fn disarm(&mut self) {
        self.task = None;
    }
}

impl Drop for PendingRpmChargeGuard {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let inflight = self.handover.track_request();
        let auth_store = Arc::clone(&self.auth_store);
        let key_id = self.key_id.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _inflight = inflight;
                if let Ok(Ok(res)) = task.await {
                    if let Some(reservation) = res.reservation_for_rollback() {
                        auth_store
                            .rollback_rpm_reservation(key_id.as_str(), reservation)
                            .await;
                    }
                }
            });
        } else {
            drop(task);
        }
    }
}

pub(crate) async fn authenticate_and_gate_quota(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
) -> Result<(ApiKeyAuthRecord, Option<RpmReservation>), Response> {
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        consume_rpm,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn authenticate_and_gate_quota_bounded(
    dp: &GatewayDataPlane,
    handover: &Arc<HandoverCoordinator>,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
    deadline: tokio::time::Instant,
    timeout_msg: String,
) -> Result<(ApiKeyAuthRecord, Option<RpmReservation>), Response> {
    authenticate_and_gate_quota_inner(
        dp,
        rate_limiter,
        headers,
        uri,
        proto,
        consume_rpm,
        Some((handover, deadline, timeout_msg)),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn authenticate_and_gate_quota_inner(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    headers: &http::HeaderMap,
    uri: &Uri,
    proto: WireProtocol,
    consume_rpm: bool,
    bound: Option<(&Arc<HandoverCoordinator>, tokio::time::Instant, String)>,
    pre_verified_api_key: Option<ApiKeyAuthRecord>,
) -> Result<(ApiKeyAuthRecord, Option<RpmReservation>), Response> {
    if let Some((_, deadline, timeout_msg)) = &bound {
        if tokio::time::Instant::now() >= *deadline {
            return Err(localized_error_response(
                proto,
                504,
                "gateway_timeout",
                timeout_msg.clone(),
            ));
        }
    }
    let api_key = if let Some(rec) = pre_verified_api_key {
        rec
    } else {
        let Some(raw_key) = extract_api_key_token_with_uri(headers, Some(uri)) else {
            return Err(localized_error_response(
                proto,
                401,
                "authentication_error",
                "Missing API key",
            ));
        };

        let auth_res = match &bound {
            Some((_, deadline, timeout_msg)) => {
                if tokio::time::Instant::now() >= *deadline {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg.clone(),
                    ));
                }
                match tokio::time::timeout_at(
                    *deadline,
                    dp.auth_store.authenticate_api_key(&raw_key),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        return Err(localized_error_response(
                            proto,
                            504,
                            "gateway_timeout",
                            timeout_msg.clone(),
                        ));
                    }
                }
            }
            None => dp.auth_store.authenticate_api_key(&raw_key).await,
        };

        match auth_res {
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
        QuotaCheckVerdict::Allowed => {}
        QuotaCheckVerdict::StatusDisabled { status } => {
            return Err(localized_error_response(
                proto,
                403,
                "api_key_disabled",
                format!("API key status is {status}"),
            ));
        }
        QuotaCheckVerdict::Expired { expires_at } => {
            return Err(localized_error_response(
                proto,
                403,
                "api_key_expired",
                format!("API key expired at {expires_at}"),
            ));
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            return Err(localized_error_response(
                proto,
                429,
                "api_key_quota_exhausted",
                format!("API key request quota exhausted ({used}/{limit})"),
            ));
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            return Err(localized_error_response(
                proto,
                429,
                "quota_exhausted",
                "API key quota exhausted",
            ));
        }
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
            return Err(resp);
        }
    }

    let rpm_limit = api_key.effective_rpm();
    let mut rpm_reservation = None;
    if rpm_limit > 0 {
        let rpm_check = if consume_rpm {
            if let Some((handover, deadline, timeout_msg)) = bound {
                if tokio::time::Instant::now() >= deadline {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg,
                    ));
                }
                let auth_store = Arc::clone(&dp.auth_store);
                let key_id = api_key.id.clone();
                let rpm_task = tokio::spawn(async move {
                    auth_store
                        .check_and_incr_rpm(key_id.as_str(), rpm_limit, now_ms)
                        .await
                });
                let mut rpm_guard = PendingRpmChargeGuard {
                    handover: Arc::clone(handover),
                    auth_store: Arc::clone(&dp.auth_store),
                    key_id: api_key.id.clone(),
                    task: Some(rpm_task),
                };
                match tokio::time::timeout_at(
                    deadline,
                    rpm_guard.task.as_mut().expect("rpm_task set"),
                )
                .await
                {
                    Ok(Ok(res)) => {
                        rpm_guard.disarm();
                        res
                    }
                    Ok(Err(join_err)) => {
                        rpm_guard.disarm();
                        warn!(error = %join_err, "AuthStore RPM check task failed");
                        return Err(localized_error_response(
                            proto,
                            503,
                            "rate_limiter_unavailable",
                            "Rate limiter unavailable",
                        ));
                    }
                    Err(_) => {
                        drop(rpm_guard);
                        return Err(localized_error_response(
                            proto,
                            504,
                            "gateway_timeout",
                            timeout_msg,
                        ));
                    }
                }
            } else {
                dp.auth_store
                    .check_and_incr_rpm(api_key.id.as_str(), rpm_limit, now_ms)
                    .await
            }
        } else if let Some((_, deadline, timeout_msg)) = bound {
            if tokio::time::Instant::now() >= deadline {
                return Err(localized_error_response(
                    proto,
                    504,
                    "gateway_timeout",
                    timeout_msg,
                ));
            }
            match tokio::time::timeout_at(
                deadline,
                dp.auth_store
                    .check_rpm_peek(api_key.id.as_str(), rpm_limit, now_ms),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    return Err(localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        timeout_msg,
                    ));
                }
            }
        } else {
            dp.auth_store
                .check_rpm_peek(api_key.id.as_str(), rpm_limit, now_ms)
                .await
        };
        match rpm_check {
            Ok(res) if res.allowed => {
                if consume_rpm {
                    rpm_reservation = res.reservation_for_rollback();
                }
            }
            Ok(res) => {
                let retry_after = res.retry_after_sec.max(1);
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "api_key_rate_limit",
                    format!("API key rate limit exceeded ({}/min)", res.limit),
                );
                if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
                return Err(resp);
            }
            Err(e) => {
                warn!(error = %e, "AuthStore RPM check error");
                return Err(localized_error_response(
                    proto,
                    503,
                    "rate_limiter_unavailable",
                    "Rate limiter unavailable",
                ));
            }
        }
    }

    Ok((api_key, rpm_reservation))
}

pub(crate) async fn acquire_key_and_user_conc_or_429(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    proto: WireProtocol,
) -> Result<ConcurrencyPermit, Response> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(3_000);
    loop {
        match dp
            .auth_store
            .acquire_key_and_user_concurrency(
                api_key.id.as_str(),
                api_key.max_concurrency.unwrap_or(0),
                api_key.owner_id.as_deref(),
                api_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(permit) => return Ok(permit),
            Err(StoreError::ConcurrencyLimitExceeded { max, .. }) => {
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "concurrency_limit_exceeded",
                    format!("API key max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(StoreError::UserConcurrencyLimitExceeded { max, .. }) => {
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    continue;
                }
                let mut resp = localized_error_response(
                    proto,
                    429,
                    "user_concurrency_limit",
                    format!("User max concurrency ({max}) exceeded"),
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return Err(resp);
            }
            Err(e) => {
                warn!(error = %e, "AuthStore concurrency check error");
                return Err(localized_error_response(
                    proto,
                    503,
                    "concurrency_limiter_unavailable",
                    "Concurrency limiter unavailable",
                ));
            }
        }
    }
}

pub(crate) async fn handle_unified_http(
    state: &GatewayHttpState,
    endpoint_kind: InboundEndpointKind,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let proto = endpoint_kind.wire_protocol();
    let req_id = resolve_request_id(req.headers());
    let resp =
        handle_unified_http_inner(state, endpoint_kind, proto, req_id.clone(), req, inflight).await;
    stamp_dataplane_response(resp, Some(proto), req_id.as_str()).await
}

async fn handle_unified_http_inner(
    state: &GatewayHttpState,
    endpoint_kind: InboundEndpointKind,
    proto: WireProtocol,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let is_explicit_gap = crate::google_ai_plan_routes::is_explicit_google_ai_plan_request(
        req.uri().path(),
        req.headers(),
    );

    // Fast pre-body check: if a Gemini wire endpoint arrives and none of `gemini`, `api`, or the
    // URL model's target family (`#70 B2`, e.g. `/v1beta/models/claude-sonnet-4-6:generateContent`)
    // is enabled in `KIN_RUST_DATAPLANE_PLATFORMS`, stream-proxy straight to hosted Node!
    // Standalone / explicitly Google AI Plan requests are strictly Rust-native and never fall back to Node.
    if !is_explicit_gap {
        if let InboundEndpointKind::Gemini { ref path_and_query } = endpoint_kind {
            let (parser, _, _) =
                gateway_proto::wire::gemini::parse_gemini_endpoint_path(path_and_query);
            let url_model = parser.default_model.unwrap_or_default();
            let enabled = to_enabled_target_platforms(state.dataplane_platforms);
            let can_handle = state.dataplane_platforms.gemini
                || state.dataplane_platforms.api
                || gateway_upstream::classify_model_family_and_virtual_pool(
                    &endpoint_kind,
                    &url_model,
                )
                .is_some_and(|(fam, _)| enabled.allows_family_or_api(fam, enabled.api));
            if !can_handle {
                return mark_node_proxied(proxy_http_streaming(state, req, inflight).await);
            }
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

    let routing_snap = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing_snap.raw);
    let ordinary_deadline_ms =
        gateway_upstream::effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, false);
    let diag_deadline_ms =
        gateway_upstream::effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, true);
    let ingress_started_at = std::time::Instant::now();
    let ingress_started_tokio = tokio::time::Instant::now();
    let ordinary_deadline =
        ingress_started_tokio + std::time::Duration::from_millis(ordinary_deadline_ms);

    let body_ceiling = if is_explicit_gap {
        state.max_body_bytes.max(100 * 1024 * 1024)
    } else {
        state.max_body_bytes
    };
    let body_limit = if is_explicit_gap {
        body_ceiling
    } else {
        crate::config::resolve_inbound_body_limit_bytes(&routing_snap.raw, body_ceiling)
    };
    let (mut parts, body) = req.into_parts();

    // Authenticate pin-header requests before body read so verified master diagnostics requests
    // preserve the configured diagnostics budget (>55s) across body read and quota/conc gates,
    // while unauthenticated or non-master pin requests remain strictly capped at 55s.
    let mut pre_auth_deadline_ms = ordinary_deadline_ms;
    let mut pre_auth_deadline = ordinary_deadline;
    let mut pre_verified_api_key: Option<ApiKeyAuthRecord> = None;
    if diag_deadline_ms > ordinary_deadline_ms
        && gateway_upstream::extract_pinned_vm_id(&parts.headers).is_some()
    {
        if let Some(raw_key) = extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri)) {
            match tokio::time::timeout_at(
                ordinary_deadline,
                dp.auth_store.authenticate_api_key(&raw_key),
            )
            .await
            {
                Ok(Ok(Some(rec))) => {
                    if gateway_upstream::is_panel_diagnostics_request(&rec, &parts.headers) {
                        pre_auth_deadline_ms = diag_deadline_ms;
                        pre_auth_deadline = ingress_started_tokio
                            + std::time::Duration::from_millis(diag_deadline_ms);
                    }
                    pre_verified_api_key = Some(rec);
                }
                Ok(_) => {}
                Err(_) => {
                    return localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        format!(
                            "pre-commit deadline ({ordinary_deadline_ms}ms) exceeded during authentication"
                        ),
                    );
                }
            }
        }
    }

    let raw_bytes = match tokio::time::timeout_at(
        pre_auth_deadline,
        axum::body::to_bytes(body, body_limit),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            return localized_error_response(
                proto,
                413,
                "payload_too_large",
                format!("request body error: {e}"),
            );
        }
        Err(_) => {
            return localized_error_response(
                proto,
                504,
                "gateway_timeout",
                format!(
                    "pre-commit deadline ({pre_auth_deadline_ms}ms) exceeded while reading request body"
                ),
            );
        }
    };

    let plain_bytes =
        match decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit) {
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
                return localized_error_response(
                    proto,
                    400,
                    "invalid_compressed_body",
                    e.to_string(),
                );
            }
        };

    // Quick pre-auth platform fallback check so disabled platforms cleanly proxy to hosted Node
    // even before API-key/inbound-gate evaluation on non-owned families.
    if !is_explicit_gap && !state.dataplane_platforms.all_enabled() {
        let model_probe = gateway_proto::convert::extract_inbound_facts(
            &endpoint_kind,
            &plain_bytes,
            &parts.headers,
        )
        .map(|f| f.requested_model)
        .unwrap_or_default();
        if let Some((fam, _)) =
            gateway_upstream::classify_model_family_and_virtual_pool(&endpoint_kind, &model_probe)
        {
            let enabled = to_enabled_target_platforms(state.dataplane_platforms);
            if !enabled.allows_family_or_api(fam, enabled.api) {
                let mut gemini_key_override = false;
                if enabled.gemini {
                    if let Some(ref rec) = pre_verified_api_key {
                        gemini_key_override = gateway_upstream::classify_model_family_for_request(
                            &endpoint_kind,
                            &model_probe,
                            rec,
                            None,
                            &routing_snap.raw,
                        )
                        .is_some_and(|(resolved_fam, _)| {
                            enabled.allows_family_or_api(resolved_fam, enabled.api)
                        });
                    } else if let Some(raw_tok) =
                        extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri))
                    {
                        match tokio::time::timeout_at(
                            pre_auth_deadline,
                            dp.auth_store.authenticate_api_key(&raw_tok),
                        )
                        .await
                        {
                            Ok(Ok(Some(rec))) => {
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
                            Ok(_) => {}
                            Err(_) => {
                                return localized_error_response(
                                    proto,
                                    504,
                                    "gateway_timeout",
                                    format!(
                                        "pre-commit deadline ({pre_auth_deadline_ms}ms) exceeded during pre-auth platform check"
                                    ),
                                );
                            }
                        }
                    }
                }
                if !gemini_key_override {
                    let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
                    return mark_node_proxied(proxy_http_streaming(state, rebuilt, inflight).await);
                }
            }
        }
    }

    let consume_rpm = !endpoint_kind.is_count_tokens();
    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_inner(
        dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        proto,
        consume_rpm,
        Some((
            &state.handover,
            pre_auth_deadline,
            format!(
                "pre-commit deadline ({pre_auth_deadline_ms}ms) exceeded during authentication"
            ),
        )),
        pre_verified_api_key,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let panel_diagnostics =
        gateway_upstream::is_panel_diagnostics_request(&api_key, &parts.headers);
    let keepalive_plan = gateway_upstream::plan_pre_commit_keepalive(
        &endpoint_kind,
        &parts.headers,
        &plain_bytes,
        &routing_snap.raw,
        panel_diagnostics,
    );
    // With pre-first-byte keepalive the client is never silent, so the 55s silent cap does not
    // apply; the runner narrows this outer bound per model family (Gemini first-byte budget).
    let ingress_deadline_ms = if keepalive_plan.is_some() {
        gateway_upstream::keepalive_pre_commit_deadline_ms(
            &eff_cfg,
            &routing_snap.raw,
            true,
            &plain_bytes,
        )
    } else {
        gateway_upstream::effective_pre_commit_deadline_ms(
            eff_cfg.total_retry_deadline_ms,
            panel_diagnostics,
        )
    };
    let req_deadline =
        ingress_started_tokio + std::time::Duration::from_millis(ingress_deadline_ms);
    let req_deadline_std =
        ingress_started_at + std::time::Duration::from_millis(ingress_deadline_ms);

    // `req_id` is resolved once at `handle_unified_http` entry (RFC 4122 UUID v4 fallback).

    // Inbound dual-gates (`BlockedClient`, `ClaudeDesktopProbe`, `claude_code_only`, and `#3141`
    // `panelDiagnostics` bypass across `/v1/messages` AND `/v1/messages/count_tokens`) are enforced
    // in `FailoverRunner::execute_unified` (SSOT).
    let resolved_device_id = extract_device_id(&parts.headers, None);

    // Enforce API key & user concurrency limit; hold RAII permit until streaming response completes.
    let inflight = Arc::new(inflight);
    let conc_permit = if tokio::time::Instant::now() >= req_deadline {
        if let Some(reservation) = rpm_reservation {
            rollback_rpm_bounded(
                dp,
                &state.handover,
                api_key.id.as_str(),
                reservation,
                req_deadline,
            )
            .await;
        }
        return localized_error_response(
            proto,
            504,
            "gateway_timeout",
            format!(
                "pre-commit deadline ({ingress_deadline_ms}ms) exceeded waiting for concurrency slot"
            ),
        );
    } else {
        match tokio::time::timeout_at(
            req_deadline,
            acquire_key_and_user_conc_or_429(dp, &api_key, proto),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(resp)) => {
                if let Some(reservation) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        reservation,
                        req_deadline,
                    )
                    .await;
                }
                return resp;
            }
            Err(_) => {
                if let Some(reservation) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        reservation,
                        req_deadline,
                    )
                    .await;
                }
                return localized_error_response(
                    proto,
                    504,
                    "gateway_timeout",
                    format!(
                        "pre-commit deadline ({ingress_deadline_ms}ms) exceeded waiting for concurrency slot"
                    ),
                );
            }
        }
    };

    // P0-12: `image-model-bridge` — when Chat Completions or Responses requests a known
    // `gpt-image-*` model on a non-API key, serve through the unified `/v1/images/*` pipeline
    // and render the result back in the caller's protocol (non-streaming JSON or SSE).
    if matches!(
        endpoint_kind,
        InboundEndpointKind::OpenAiChatCompletions | InboundEndpointKind::OpenAiResponsesHttp
    ) && api_key.effective_category() != "api"
    {
        if let Ok(inbound_val) = serde_json::from_slice::<serde_json::Value>(&plain_bytes) {
            let req_model = inbound_val
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|m| {
                    crate::cp_routes::codex_catalog::canonical_image_tool_model(m).is_some()
                })
                .map(str::to_owned);
            if let Some(req_model) = req_model {
                let inflight_owned =
                    Arc::try_unwrap(inflight).unwrap_or_else(|_| state.handover.track_request());
                return crate::p2_routes::handle_image_model_bridge(
                    dp,
                    proto,
                    req_id,
                    parts,
                    inbound_val,
                    req_model,
                    api_key,
                    conc_permit,
                    inflight_owned,
                    ingress_started_at,
                    req_deadline,
                )
                .await;
            }
        }
    }

    let api_key_id = api_key.id.clone();
    let (pool_binding_mode, _, _) =
        api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_gemini__"));
    let client_ip = extract_client_ip(&parts.headers);
    let keepalive_endpoint_kind = endpoint_kind.clone();
    let keepalive_user_agent = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let u_ctx = UnifiedRequestContext {
        request_id: req_id.clone(),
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

    let inflight_token: Arc<dyn std::any::Any + Send + Sync> =
        Arc::clone(&inflight) as Arc<dyn std::any::Any + Send + Sync>;
    let failover = Arc::clone(&dp.failover);
    let pre_commit_keepalive = keepalive_plan.is_some();
    let exec = async move {
        failover
            .execute_unified_with_options(
                u_ctx,
                Some(ingress_started_at),
                Some(req_deadline_std),
                Some(inflight_token),
                pre_commit_keepalive,
            )
            .await
    };
    let result = match keepalive_plan {
        None => exec.await,
        Some(plan) => {
            let err_ctx = PreCommitErrorCtx {
                dp: dp.clone(),
                proto,
                endpoint_kind: keepalive_endpoint_kind,
                user_agent: keepalive_user_agent,
                pool_binding_mode,
                is_explicit_gap,
            };
            let finish = move |res: Result<
                Result<UnifiedExecutionOutcome, GatewayError>,
                tokio::task::JoinError,
            >| err_ctx.committed_tail(res);
            match race_pre_commit_keepalive(tokio::spawn(exec), plan, finish).await {
                PreCommitRace::Early(Ok(res)) => res,
                PreCommitRace::Early(Err(join_err)) => {
                    warn!(error = %join_err, "unified dataplane task failed before first byte");
                    return localized_error_response(
                        proto,
                        502,
                        "upstream_error",
                        "unified dataplane task failed",
                    );
                }
                PreCommitRace::Committed(rx) => {
                    // A committed 200 stream keeps its RPM reservation, like any streamed reply.
                    return committed_sse_response(rx, inflight, conc_permit);
                }
            }
        }
    };
    match result {
        Ok(UnifiedExecutionOutcome::FallbackToNode) => {
            drop(conc_permit);
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    api_key_id.as_str(),
                    reservation,
                    req_deadline,
                )
                .await;
            }
            let inflight_owned =
                Arc::try_unwrap(inflight).unwrap_or_else(|_| state.handover.track_request());
            let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
            mark_node_proxied(proxy_http_streaming(state, rebuilt, inflight_owned).await)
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
        Err(e) => {
            let (canonical, retry_after) =
                unified_error_canonical(dp, pool_binding_mode, is_explicit_gap, e);
            let mut resp = rendered_to_axum_response(write_error_as(proto, &canonical));
            if let Some(sec) = retry_after {
                if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
            }
            resp
        }
    }
}

/// Maps a unified-dataplane error to the client error (and optional `Retry-After` seconds).
fn unified_error_canonical(
    dp: &GatewayDataPlane,
    pool_binding_mode: PoolBindingMode,
    is_explicit_gap: bool,
    err: GatewayError,
) -> (CanonicalStreamError, Option<u64>) {
    match err {
        GatewayError::Blocked {
            http_status,
            code,
            message,
        } => (
            CanonicalStreamError {
                code,
                message,
                status: http_status,
                retryable: false,
                is_context_length_exceeded: false,
            },
            None,
        ),
        GatewayError::Schedule(sched_err) => {
            let is_model_unsupported = matches!(
                &sched_err,
                scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                    if !explain.excluded.is_empty()
                        && explain.order.is_empty()
                        && explain
                            .excluded
                            .iter()
                            .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
            );
            let is_queue_full = matches!(
                &sched_err,
                scheduler_proto::ScheduleError::PoolQueueFull { .. }
            );
            let (status, code_str, retryable) = if is_model_unsupported {
                (404, "model_not_found", false)
            } else if is_queue_full {
                (503, "pool_capacity_exhausted", true)
            } else {
                let st = sched_err.http_status_code();
                (st, sched_err.code().as_str(), st == 429 || st >= 500)
            };
            let message = if !is_model_unsupported && !is_queue_full && is_explicit_gap {
                crate::google_ai_plan_routes::strict_pool_google_ai_plan_exhausted_hint(
                    dp,
                    pool_binding_mode,
                    &sched_err,
                )
                .unwrap_or_else(|| sched_err.to_string())
            } else {
                sched_err.to_string()
            };
            let retry_after = sched_err
                .retry_after_sec()
                .or_else(|| is_queue_full.then_some(1));
            (
                CanonicalStreamError {
                    code: CompactString::from(code_str),
                    message,
                    status,
                    retryable,
                    is_context_length_exceeded: false,
                },
                retry_after,
            )
        }
        GatewayError::Proto(proto_err) => (
            CanonicalStreamError {
                code: CompactString::const_new("invalid_request"),
                message: proto_err.to_string(),
                status: 400,
                retryable: false,
                is_context_length_exceeded: false,
            },
            None,
        ),
        e => {
            warn!(error = %e, "unified dataplane execution error");
            (
                CanonicalStreamError {
                    code: CompactString::const_new("upstream_error"),
                    message: e.to_string(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                },
                None,
            )
        }
    }
}

/// Everything needed to turn a late unified outcome into SSE once keepalive committed `200`.
struct PreCommitErrorCtx {
    dp: GatewayDataPlane,
    proto: WireProtocol,
    endpoint_kind: InboundEndpointKind,
    user_agent: String,
    pool_binding_mode: PoolBindingMode,
    is_explicit_gap: bool,
}

impl PreCommitErrorCtx {
    fn sse_error(&self, err: CanonicalStreamError) -> PreCommitTail {
        PreCommitTail::Bytes(gateway_upstream::encode_pre_commit_stream_error(
            &self.endpoint_kind,
            &self.user_agent,
            err,
        ))
    }

    fn committed_tail(
        self,
        res: Result<Result<UnifiedExecutionOutcome, GatewayError>, tokio::task::JoinError>,
    ) -> PreCommitTail {
        match res {
            Ok(Ok(UnifiedExecutionOutcome::Stream(stream_resp))) => {
                PreCommitTail::Stream(stream_resp.body_rx)
            }
            Ok(Ok(UnifiedExecutionOutcome::Immediate(rendered))) => {
                let is_sse = rendered
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
                if rendered.status.is_success() && is_sse {
                    PreCommitTail::Bytes(rendered.body)
                } else {
                    self.sse_error(canonical_from_rendered(self.proto, &rendered))
                }
            }
            Ok(Ok(UnifiedExecutionOutcome::FallbackToNode)) => {
                self.sse_error(CanonicalStreamError {
                    code: CompactString::const_new("upstream_error"),
                    message: "request cannot be served by the Rust dataplane".to_owned(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                })
            }
            Ok(Err(e)) => {
                let (canonical, _) = unified_error_canonical(
                    &self.dp,
                    self.pool_binding_mode,
                    self.is_explicit_gap,
                    e,
                );
                self.sse_error(canonical)
            }
            Err(join_err) => {
                warn!(error = %join_err, "unified dataplane task failed after keepalive commit");
                self.sse_error(CanonicalStreamError {
                    code: CompactString::const_new("upstream_error"),
                    message: "unified dataplane task failed".to_owned(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                })
            }
        }
    }
}

/// Recovers the canonical error from a rendered JSON error response so it can be re-encoded as
/// the inbound protocol's SSE error event with the same status and code.
fn canonical_from_rendered(
    proto: WireProtocol,
    rendered: &gateway_proto::wire::RenderedClientResponse,
) -> CanonicalStreamError {
    let body: Option<serde_json::Value> = serde_json::from_slice(&rendered.body).ok();
    let err_obj = body.as_ref().and_then(|v| v.get("error"));
    let field = |k: &str| {
        err_obj
            .and_then(|e| e.get(k))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let message = field("message")
        .unwrap_or_else(|| String::from_utf8_lossy(&rendered.body).trim().to_owned());
    let code = match proto {
        WireProtocol::Gemini => field("status"),
        _ => field("code").or_else(|| field("type")),
    }
    .unwrap_or_else(|| "upstream_error".to_owned());
    let status = rendered.status.as_u16();
    CanonicalStreamError {
        code: CompactString::from(code),
        message,
        status,
        retryable: matches!(status, 429 | 502 | 503 | 504 | 529),
        is_context_length_exceeded: false,
    }
}

/// Rest of a pre-first-byte keepalive stream once the unified task finished.
pub(crate) enum PreCommitTail {
    Stream(tokio::sync::mpsc::Receiver<Bytes>),
    Bytes(Bytes),
}

pub(crate) enum PreCommitRace<T> {
    /// The task finished before the keepalive delay: answer with its real HTTP status.
    Early(Result<T, tokio::task::JoinError>),
    /// `200 text/event-stream` committed; heartbeats then the tail flow through this channel.
    Committed(tokio::sync::mpsc::Receiver<Bytes>),
}

/// Aborts the spawned unified task when dropped, so a client disconnect drops the
/// `execute_unified` future (its `ClientCancelDropGuard` releases the scheduler lease).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Node `createDownstreamKeepalive().armAfter(delay)` for the Rust unified path: wait up to
/// `plan.delay` for the task (early failures keep their HTTP status), then commit SSE and send
/// `plan.frame` every `plan.interval` until the task yields its tail. Dropping the returned
/// receiver aborts the task.
pub(crate) async fn race_pre_commit_keepalive<T, F>(
    task: tokio::task::JoinHandle<T>,
    plan: gateway_upstream::PreCommitKeepalivePlan,
    finish: F,
) -> PreCommitRace<T>
where
    T: Send + 'static,
    F: FnOnce(Result<T, tokio::task::JoinError>) -> PreCommitTail + Send + 'static,
{
    let mut task = AbortOnDrop(task);
    tokio::select! {
        res = &mut task.0 => return PreCommitRace::Early(res),
        _ = tokio::time::sleep(plan.delay) => {}
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(32);
    let _ = tx.try_send(plan.frame.clone());
    tokio::spawn(async move {
        let interval = plan.interval.max(std::time::Duration::from_millis(1));
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let res = loop {
            tokio::select! {
                _ = tx.closed() => return,
                res = &mut task.0 => break res,
                _ = ticker.tick() => {
                    if tx.send(plan.frame.clone()).await.is_err() {
                        return;
                    }
                }
            }
        };
        match finish(res) {
            PreCommitTail::Bytes(bytes) => {
                if !bytes.is_empty() {
                    let _ = tx.send(bytes).await;
                }
            }
            PreCommitTail::Stream(mut body_rx) => loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    chunk = body_rx.recv() => match chunk {
                        Some(chunk) => {
                            if tx.send(chunk).await.is_err() {
                                return;
                            }
                        }
                        None => break,
                    }
                }
            },
        }
    });
    PreCommitRace::Committed(rx)
}

fn committed_sse_response<A: Send + 'static, B: Send + 'static>(
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    inflight: A,
    conc_permit: B,
) -> Response {
    let body_stream = stream::unfold(
        (rx, inflight, conc_permit),
        |(mut rx, inflight, conc_permit)| async move {
            rx.recv()
                .await
                .map(|chunk| (Ok::<Bytes, Infallible>(chunk), (rx, inflight, conc_permit)))
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AgentSessionExtraBilling {
    cache_creation_5m_tokens: u64,
    cache_creation_1h_tokens: u64,
    cache_ttl: Option<gateway_proto::CacheTtl>,
    speed: Option<String>,
    service_tier: Option<String>,
    upstream_service_tier: Option<String>,
    web_search_requests: u32,
}

fn parse_agent_cache_ttl(raw: &str) -> Option<gateway_proto::CacheTtl> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1h" => Some(gateway_proto::CacheTtl::OneHour),
        "5m" => Some(gateway_proto::CacheTtl::FiveMin),
        _ => None,
    }
}

fn json_u64_either(obj: &serde_json::Map<String, serde_json::Value>, k1: &str, k2: &str) -> u64 {
    obj.get(k1)
        .or_else(|| obj.get(k2))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

impl AgentSessionExtraBilling {
    fn from_inbound_json(body: &serde_json::Value) -> Self {
        let mut out = Self::default();
        out.merge_from_inbound_json(body);
        out
    }

    fn from_response_json(val: &serde_json::Value) -> Self {
        let mut out = Self::default();
        out.merge_from_response_json(val);
        out
    }

    fn merge_from_inbound_json(&mut self, body: &serde_json::Value) {
        if let Some(ttl) = body
            .get("cache_ttl")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_agent_cache_ttl)
        {
            self.cache_ttl = Some(ttl);
        }
        if let Some(sp) = body
            .get("speed")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.speed = Some(sp.to_owned());
        }
        if let Some(st) = body
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.service_tier = Some(st.to_owned());
        }
    }

    fn merge_from_response_json(&mut self, val: &serde_json::Value) {
        let Some(obj) = val.as_object() else {
            return;
        };
        if let Some(st) = obj
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.service_tier = Some(st.to_owned());
            self.upstream_service_tier = Some(st.to_owned());
        }
        if let Some(sp) = obj
            .get("speed")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.speed = Some(sp.to_owned());
        }
        if let Some(ttl) = obj
            .get("cache_ttl")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_agent_cache_ttl)
        {
            self.cache_ttl = Some(ttl);
        }

        let raw_usage = obj
            .get("usage")
            .or_else(|| obj.get("message").and_then(|m| m.get("usage")))
            .and_then(serde_json::Value::as_object);
        let mut saw_top_cache_split = false;
        if let Some(u) = raw_usage {
            if let Some(cc) = u
                .get("cache_creation")
                .or_else(|| u.get("cacheCreation"))
                .and_then(serde_json::Value::as_object)
            {
                let c5 = json_u64_either(cc, "ephemeral_5m_input_tokens", "ephemeral5mInputTokens");
                let c1 = json_u64_either(cc, "ephemeral_1h_input_tokens", "ephemeral1hInputTokens");
                if c5 > 0 {
                    self.cache_creation_5m_tokens = c5;
                    saw_top_cache_split = true;
                }
                if c1 > 0 {
                    self.cache_creation_1h_tokens = c1;
                    saw_top_cache_split = true;
                }
            }
            let direct_5m = json_u64_either(u, "cache_creation_5m_tokens", "cacheCreation5mTokens");
            let direct_1h = json_u64_either(u, "cache_creation_1h_tokens", "cacheCreation1hTokens");
            if direct_5m > 0 {
                self.cache_creation_5m_tokens = direct_5m;
                saw_top_cache_split = true;
            }
            if direct_1h > 0 {
                self.cache_creation_1h_tokens = direct_1h;
                saw_top_cache_split = true;
            }
            if let Some(ttl) = u
                .get("cache_ttl")
                .or_else(|| u.get("cacheTtl"))
                .and_then(serde_json::Value::as_str)
                .and_then(parse_agent_cache_ttl)
            {
                self.cache_ttl = Some(ttl);
            }
            if let Some(st) = u
                .get("service_tier")
                .or_else(|| u.get("serviceTier"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.service_tier = Some(st.to_owned());
                self.upstream_service_tier = Some(st.to_owned());
            }
            if let Some(sp) = u
                .get("speed")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.speed = Some(sp.to_owned());
            }
            let ws = u
                .get("server_tool_use")
                .or_else(|| u.get("serverToolUse"))
                .and_then(serde_json::Value::as_object)
                .map(|s| json_u64_either(s, "web_search_requests", "webSearchRequests"))
                .unwrap_or(0)
                .max(json_u64_either(
                    u,
                    "web_search_requests",
                    "webSearchRequests",
                ));
            if ws > 0 {
                self.web_search_requests =
                    self.web_search_requests.max(ws.min(u32::MAX as u64) as u32);
            }
        }

        if let Some(mu_map) = obj.get("modelUsage").and_then(serde_json::Value::as_object) {
            let mut sum_5m = 0u64;
            let mut sum_1h = 0u64;
            let mut sum_ws = 0u64;
            for row_val in mu_map.values() {
                let Some(row) = row_val.as_object() else {
                    continue;
                };
                if let Some(cc) = row
                    .get("cache_creation")
                    .or_else(|| row.get("cacheCreation"))
                    .and_then(serde_json::Value::as_object)
                {
                    sum_5m = sum_5m.saturating_add(json_u64_either(
                        cc,
                        "ephemeral_5m_input_tokens",
                        "ephemeral5mInputTokens",
                    ));
                    sum_1h = sum_1h.saturating_add(json_u64_either(
                        cc,
                        "ephemeral_1h_input_tokens",
                        "ephemeral1hInputTokens",
                    ));
                }
                sum_5m = sum_5m.saturating_add(json_u64_either(
                    row,
                    "cache_creation_5m_tokens",
                    "cacheCreation5mTokens",
                ));
                sum_1h = sum_1h.saturating_add(json_u64_either(
                    row,
                    "cache_creation_1h_tokens",
                    "cacheCreation1hTokens",
                ));
                let row_ws = row
                    .get("server_tool_use")
                    .or_else(|| row.get("serverToolUse"))
                    .and_then(serde_json::Value::as_object)
                    .map(|s| json_u64_either(s, "web_search_requests", "webSearchRequests"))
                    .unwrap_or(0)
                    .max(json_u64_either(
                        row,
                        "web_search_requests",
                        "webSearchRequests",
                    ));
                sum_ws = sum_ws.saturating_add(row_ws);
            }
            if !saw_top_cache_split {
                if sum_5m > 0 {
                    self.cache_creation_5m_tokens = sum_5m;
                }
                if sum_1h > 0 {
                    self.cache_creation_1h_tokens = sum_1h;
                }
            }
            if sum_ws > 0 {
                self.web_search_requests = self
                    .web_search_requests
                    .max(sum_ws.min(u32::MAX as u64) as u32);
            }
        }
    }

    fn merge_override(&mut self, other: &Self) {
        if other.cache_creation_5m_tokens > 0 {
            self.cache_creation_5m_tokens = other.cache_creation_5m_tokens;
        }
        if other.cache_creation_1h_tokens > 0 {
            self.cache_creation_1h_tokens = other.cache_creation_1h_tokens;
        }
        if other.cache_ttl.is_some() {
            self.cache_ttl = other.cache_ttl;
        }
        if other.speed.is_some() {
            self.speed = other.speed.clone();
        }
        if other.service_tier.is_some() {
            self.service_tier = other.service_tier.clone();
        }
        if other.upstream_service_tier.is_some() {
            self.upstream_service_tier = other.upstream_service_tier.clone();
        }
        self.web_search_requests = self.web_search_requests.max(other.web_search_requests);
    }
}

#[derive(Default)]
struct AgentSessionExtraBillingObserver {
    line_buf: Vec<u8>,
    oversized: bool,
    extra: AgentSessionExtraBilling,
}

impl AgentSessionExtraBillingObserver {
    fn observe_bytes(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.oversized |= self.line_buf.len() + part.len() > 64 * 1024;
            if !self.oversized {
                self.line_buf.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                self.flush_line();
            }
        }
    }

    fn finish(&mut self) {
        if !self.line_buf.is_empty() {
            self.flush_line();
        }
    }

    fn flush_line(&mut self) {
        if !self.oversized {
            if let Ok(line) = std::str::from_utf8(&self.line_buf) {
                let trimmed = line.trim();
                let payload = trimmed
                    .strip_prefix("data:")
                    .map(str::trim)
                    .unwrap_or(trimmed);
                if payload.starts_with('{')
                    && (payload.contains("\"usage\"")
                        || payload.contains("\"modelUsage\"")
                        || payload.contains("cache_creation")
                        || payload.contains("cacheCreation")
                        || payload.contains("web_search_requests")
                        || payload.contains("webSearchRequests")
                        || payload.contains("service_tier")
                        || payload.contains("serviceTier")
                        || payload.contains("\"speed\"")
                        || payload.contains("cache_ttl")
                        || payload.contains("cacheTtl"))
                {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) {
                        self.extra.merge_from_response_json(&val);
                    }
                }
            }
        }
        self.line_buf.clear();
        self.oversized = false;
    }
}

struct AgentSessionBillingCtx {
    dp: GatewayDataPlane,
    request_id: CompactString,
    api_key: ApiKeyAuthRecord,
    requested_model: String,
    public_session_id: String,
    kernel_session_id: String,
    vm_id: String,
    account_id: Option<String>,
    stream: bool,
    client_ip: Option<String>,
    user_agent: Option<String>,
    inbound_body: serde_json::Value,
    inbound_headers: http::HeaderMap,
    outbound_body: Option<serde_json::Value>,
    log_cfg: ResolvedRequestLog,
    started_at: Instant,
}

impl AgentSessionBillingCtx {
    async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    ) {
        let now_ms = current_time_ms();
        let duration_ms = self.started_at.elapsed().as_millis() as i64;
        let resolved_model = usage
            .and_then(|u| u.model.as_deref())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(if self.requested_model.trim().is_empty() {
                "claude-sonnet-4-6"
            } else {
                self.requested_model.as_str()
            });

        let (in_tok, out_tok, cr_tok, cc_tok, official_cost, is_err, stop_reason) = match usage {
            Some(u) => (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.official_cost_usd,
                u.is_error,
                u.subtype.clone(),
            ),
            None => (
                0,
                0,
                0,
                0,
                None,
                status >= 400 || error_code.is_some(),
                None,
            ),
        };

        let mut eff_extra = AgentSessionExtraBilling::from_inbound_json(&self.inbound_body);
        if let Some(ex) = extra {
            eff_extra.merge_override(ex);
        }
        let eff_speed = eff_extra.speed.clone().or_else(|| {
            eff_extra
                .service_tier
                .as_deref()
                .is_some_and(|st| {
                    let lower = st.trim().to_ascii_lowercase();
                    lower == "priority" || lower == "fast"
                })
                .then(|| "fast".to_owned())
        });

        let pricing_in = UnifiedPricingInput {
            input_tokens: in_tok,
            output_tokens: out_tok,
            cache_read_tokens: cr_tok,
            cache_creation_tokens: cc_tok,
            cache_creation_5m_tokens: eff_extra.cache_creation_5m_tokens,
            cache_creation_1h_tokens: eff_extra.cache_creation_1h_tokens,
            cache_ttl: eff_extra.cache_ttl,
            web_search_requests: eff_extra.web_search_requests,
            speed: eff_speed,
            service_tier: eff_extra.service_tier.clone(),
            channel: PricingChannelContext {
                via: Some("crag-agent-sessions".to_owned()),
                auth_method: None,
            },
            ..UnifiedPricingInput::default()
        };
        let mut cost = self.dp.price_catalog.calculate_cost(
            resolved_model,
            &pricing_in,
            self.api_key.rate_multiplier,
            now_ms as i64,
        );
        if !cost.known && !self.requested_model.is_empty() && self.requested_model != resolved_model
        {
            let fallback_cost = self.dp.price_catalog.calculate_cost(
                self.requested_model.as_str(),
                &pricing_in,
                self.api_key.rate_multiplier,
                now_ms as i64,
            );
            if fallback_cost.known {
                cost = fallback_cost;
            }
        }
        let has_official_cost = official_cost.is_some_and(|c| c.is_finite() && c > 0.0);
        if let Some(off) = official_cost.filter(|c| c.is_finite() && *c > 0.0) {
            let mult = if self.api_key.rate_multiplier.is_finite()
                && self.api_key.rate_multiplier >= 0.0
            {
                self.api_key.rate_multiplier
            } else {
                1.0
            };
            cost.total_cost = off;
            cost.actual_cost = (off * mult * 1_000_000.0).round() / 1_000_000.0;
        }

        let has_billable = in_tok > 0
            || out_tok > 0
            || cr_tok > 0
            || cc_tok > 0
            || eff_extra.web_search_requests > 0
            || cost.actual_cost > 0.0;
        if has_billable {
            let force_sync_flush = should_force_sync_flush(&self.api_key, cost.actual_cost, now_ms);
            let _ = self
                .dp
                .auth_store
                .record_billing_delta(BillingDelta {
                    api_key_id: self.api_key.id.clone(),
                    requests: 1,
                    tokens_in: in_tok,
                    tokens_out: out_tok,
                    cache_read: cr_tok,
                    cache_write: cc_tok,
                    cost_usd: cost.actual_cost,
                    now_ms,
                    force_sync_flush,
                })
                .await;
        }

        if self.log_cfg.is_off() {
            return;
        }
        let final_state = if is_err || status >= 400 {
            "error"
        } else {
            "verified"
        };
        let upstream_type = if is_err || status >= 400 {
            error_message.and_then(extract_upstream_error_type)
        } else {
            None
        };
        // Agent sessions expose no final transformed payload; preserve caller intent only.
        let reasoning_effort =
            gateway_upstream::reasoning_effort_of_inbound(&self.inbound_body).map(str::to_owned);
        let row = UsageLogRow {
            id: self.request_id.to_string(),
            request_id: self.request_id.to_string(),
            created_at: format_utc_rfc3339_ms(now_ms),
            log_mode: Some(self.log_cfg.as_str().to_owned()),
            method: Some("POST".to_owned()),
            path: Some("/v1/agent/sessions".to_owned()),
            protocol: Some("anthropic.agent_sessions".to_owned()),
            model: Some(resolved_model.to_owned()),
            stream: Some(i32::from(self.stream)),
            status: Some(status as i32),
            duration_ms: Some(duration_ms),
            api_key_kind: Some(api_key_kind_for_log(&self.api_key).to_owned()),
            api_key_id: Some(self.api_key.id.to_string()),
            vm_id: Some(self.vm_id.clone()),
            account_id: self.account_id.clone(),
            input_tokens: in_tok as i64,
            output_tokens: out_tok as i64,
            error_code: error_code.map(str::to_owned),
            error_message: error_message.map(str::to_owned),
            user_agent: self.user_agent.clone(),
            ip_address: self.client_ip.clone(),
            via: Some("crag-agent-sessions".to_owned()),
            cache_read_tokens: cr_tok as i64,
            cache_creation_tokens: Some(cc_tok as i64),
            cache_creation_5m_tokens: cost.cache_creation_5m_tokens as i64,
            cache_creation_1h_tokens: cost.cache_creation_1h_tokens as i64,
            requested_model: (!self.requested_model.is_empty())
                .then(|| self.requested_model.clone()),
            upstream_model: Some(resolved_model.to_owned()),
            model_mismatch: (!self.requested_model.is_empty())
                .then(|| compute_model_mismatch(self.requested_model.as_str(), resolved_model))
                .flatten(),
            stop_reason,
            attempt_count: Some(1),
            final_state: Some(final_state.to_owned()),
            final_account_id: self.account_id.clone(),
            usage_account_id: self.account_id.clone(),
            input_cost: cost.known.then_some(cost.input_cost),
            output_cost: cost.known.then_some(cost.output_cost),
            cache_read_cost: cost.known.then_some(cost.cache_read_cost),
            cache_creation_cost: cost.known.then_some(cost.cache_creation_cost),
            web_search_requests: cost.web_search_requests as i32,
            web_search_cost: cost.known.then_some(cost.web_search_cost),
            total_cost: (cost.known || has_official_cost).then_some(cost.total_cost),
            pricing_model: {
                let pm = cost.db_pricing_model();
                (!pm.is_empty()).then(|| pm.to_owned())
            },
            price_source: cost.known.then_some(cost.price_source).flatten(),
            price_version: cost.known.then_some(cost.price_version).flatten(),
            user_id: self.api_key.owner_id.as_ref().map(|s| s.to_string()),
            actual_cost: (cost.known || has_official_cost).then_some(cost.actual_cost),
            rate_multiplier: Some(cost.effective_rate_multiplier),
            service_tier: cost.service_tier.clone(),
            upstream_service_tier: eff_extra.upstream_service_tier.clone(),
            speed: Some(cost.speed.clone()),
            long_context: Some(i32::from(cost.long_context)),
            session_id: Some(self.public_session_id.clone()),
            outbound_session_id: Some(self.kernel_session_id.clone()),
            scheduler_session_id: Some(self.kernel_session_id.clone()),
            reasoning_effort,
            vm_owner_user_id: self
                .dp
                .engine
                .resolve_vm_owner_user_id(Some(self.vm_id.as_str())),
            group_id: group_id_for_log(&self.api_key),
            upstream_status: Some(status as i32),
            upstream_type,
            ..UsageLogRow::default()
        };

        if self.log_cfg.is_debug() {
            let outbound = self.log_cfg.capture_outbound.then(|| DebugOutboundCapture {
                body: self.outbound_body.clone(),
                body_source: Some("gateway"),
                headers: None,
                cli_final_headers: None,
            });
            self.dp.log_sink.enqueue_debug(build_request_debug_row(
                &row,
                DebugRecordInput {
                    log_cfg: self.log_cfg,
                    inbound_headers: &self.inbound_headers,
                    inbound_body: Some(&self.inbound_body),
                    outbound,
                    response: response_capture,
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.dp.observability.as_ref() {
            emit_sideband_observability(obs, &row, now_ms, Some(&self.inbound_body));
        }
        self.dp.log_sink.enqueue_usage(row);
    }
}

#[async_trait::async_trait]
trait AgentSessionOutcomeRecorder: Send {
    async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    );
}

#[async_trait::async_trait]
impl AgentSessionOutcomeRecorder for AgentSessionBillingCtx {
    async fn record_outcome(
        &self,
        status: u16,
        usage: Option<&AgentSessionTerminalUsage>,
        extra: Option<&AgentSessionExtraBilling>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        response_capture: Option<DebugResponseCapture>,
    ) {
        AgentSessionBillingCtx::record_outcome(
            self,
            status,
            usage,
            extra,
            error_code,
            error_message,
            response_capture,
        )
        .await;
    }
}

struct AgentStreamState<B: AgentSessionOutcomeRecorder> {
    rx: tokio::sync::mpsc::Receiver<AgentSessionStreamEvent>,
    pending_first_event: Option<AgentSessionStreamEvent>,
    first_chunk_ms: Option<u64>,
    guard: Option<LeaseGuard>,
    exit_id: Option<String>,
    _inflight: InflightGuard,
    _conc_permit: gateway_store::ConcurrencyPermit,
    billing: B,
    started_at: Instant,
    debug_resp_tap: Option<DebugResponseCapture>,
    extra_observer: AgentSessionExtraBillingObserver,
    status: u16,
    billed: bool,
    finished: bool,
}

#[inline]
fn agent_stream_initial_first_chunk_ms(
    first_event: Option<&AgentSessionStreamEvent>,
    started_at: Instant,
) -> Option<u64> {
    matches!(first_event, Some(AgentSessionStreamEvent::Chunk(_)))
        .then(|| started_at.elapsed().as_millis() as u64)
}

#[allow(clippy::too_many_arguments)]
fn build_agent_session_body_stream<B: AgentSessionOutcomeRecorder + 'static>(
    rx: tokio::sync::mpsc::Receiver<AgentSessionStreamEvent>,
    pending_first_event: Option<AgentSessionStreamEvent>,
    first_chunk_ms: Option<u64>,
    guard: LeaseGuard,
    exit_id: Option<String>,
    inflight: InflightGuard,
    conc_permit: gateway_store::ConcurrencyPermit,
    billing: B,
    started_at: Instant,
    debug_resp_tap: Option<DebugResponseCapture>,
    status: u16,
) -> Body {
    let init_state = AgentStreamState {
        rx,
        pending_first_event,
        first_chunk_ms,
        guard: Some(guard),
        exit_id,
        _inflight: inflight,
        _conc_permit: conc_permit,
        billing,
        started_at,
        debug_resp_tap,
        extra_observer: AgentSessionExtraBillingObserver::default(),
        status,
        billed: false,
        finished: false,
    };

    let body_stream = stream::unfold(init_state, |mut st| async move {
        if st.finished {
            return None;
        }
        loop {
            let next_ev = if let Some(ev) = st.pending_first_event.take() {
                Some(ev)
            } else {
                st.rx.recv().await
            };
            match next_ev {
                Some(AgentSessionStreamEvent::Chunk(bytes)) => {
                    if st.first_chunk_ms.is_none() {
                        st.first_chunk_ms = Some(st.started_at.elapsed().as_millis() as u64);
                    }
                    st.extra_observer.observe_bytes(&bytes);
                    if let Some(tap) = st.debug_resp_tap.as_mut() {
                        tap.push_bytes(&bytes);
                    }
                    return Some((Ok::<Bytes, Infallible>(bytes), st));
                }
                Some(AgentSessionStreamEvent::TerminalUsage(usage)) => {
                    if !st.billed {
                        st.billed = true;
                        let ttft_ms = st.first_chunk_ms;
                        if let Some(g) = st.guard.take() {
                            if usage.is_error || st.status >= 400 {
                                let _ = g.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: st.status,
                                        error_class: ErrorClass::Server5xx,
                                        error_signature: Some(
                                            "agent_session_terminal_error".to_owned(),
                                        ),
                                        error_message: usage.subtype.clone(),
                                        retry_after_sec: None,
                                        quota_headers: None,
                                        cooldown_scope: None,
                                        exit_id: st.exit_id.clone(),
                                        ..Default::default()
                                    },
                                    ttft_ms,
                                );
                            } else {
                                let total_tok = usage.input_tokens
                                    + usage.output_tokens
                                    + usage.cache_read_tokens
                                    + usage.cache_creation_tokens;
                                let _ = g.release_ok(ttft_ms, Some(total_tok), None);
                            }
                        }
                        st.extra_observer.finish();
                        st.billing
                            .record_outcome(
                                st.status,
                                Some(&usage),
                                Some(&st.extra_observer.extra),
                                usage.is_error.then_some("agent_session_error"),
                                None,
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                }
                Some(AgentSessionStreamEvent::Error {
                    status: err_status,
                    code,
                    message,
                }) => {
                    st.finished = true;
                    let frame = format!(
                        "{}\n",
                        json!({
                            "type": "error",
                            "error": { "code": code, "message": message }
                        })
                    );
                    if let Some(tap) = st.debug_resp_tap.as_mut() {
                        tap.status = err_status;
                        tap.push_bytes(frame.as_bytes());
                    }
                    if !st.billed {
                        st.billed = true;
                        if let Some(g) = st.guard.take() {
                            let _ = g.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: err_status,
                                    error_class: ErrorClass::Server5xx,
                                    error_signature: Some(code.to_string()),
                                    error_message: Some(message.clone()),
                                    retry_after_sec: None,
                                    quota_headers: None,
                                    cooldown_scope: None,
                                    exit_id: st.exit_id.clone(),
                                    ..Default::default()
                                },
                                None,
                            );
                        }
                        st.billing
                            .record_outcome(
                                err_status,
                                None,
                                None,
                                Some(code.as_str()),
                                Some(message.as_str()),
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                    return Some((Ok::<Bytes, Infallible>(Bytes::from(frame)), st));
                }
                None => {
                    st.finished = true;
                    if let Some(g) = st.guard.take() {
                        if (200..300).contains(&st.status) {
                            let _ = g.release_ok(st.first_chunk_ms, None, None);
                        } else {
                            let _ = g.release_aborted(Some("agent stream eof".to_owned()));
                        }
                    }
                    if !st.billed {
                        st.billed = true;
                        st.billing
                            .record_outcome(
                                st.status,
                                None,
                                None,
                                None,
                                None,
                                st.debug_resp_tap.take(),
                            )
                            .await;
                    }
                    return None;
                }
            }
        }
    });

    Body::from_stream(body_stream)
}

pub(crate) fn is_model_allowed_by_key(allowed_models: &[CompactString], requested: &str) -> bool {
    if allowed_models.is_empty() || requested.trim().is_empty() {
        return true;
    }
    let req_lower = requested.trim().to_ascii_lowercase();
    allowed_models.iter().any(|pattern| {
        let pat = pattern.trim().to_ascii_lowercase();
        if pat == "*" || pat == req_lower {
            true
        } else if let Some(prefix) = pat.strip_suffix('*') {
            req_lower.starts_with(prefix)
        } else {
            false
        }
    })
}

async fn handle_agent_sessions_http(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let resp = handle_agent_sessions_http_inner(state, req_id.clone(), req, inflight).await;
    stamp_dataplane_response(resp, Some(WireProtocol::Anthropic), req_id.as_str()).await
}

async fn handle_agent_sessions_http_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let proto = WireProtocol::Anthropic;
    let Some(dp) = state.dataplane.clone() else {
        return localized_error_response(
            proto,
            503,
            "dataplane_unwired",
            "Rust agent sessions dataplane is not initialized",
        );
    };

    let started_at = Instant::now();
    let routing = dp.fleet_store.routing();
    let body_limit =
        crate::config::resolve_inbound_body_limit_bytes(&routing.raw, state.max_body_bytes);
    let (mut parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, body_limit).await {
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
    let plain_bytes =
        match decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit) {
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
                return localized_error_response(
                    proto,
                    400,
                    "invalid_compressed_body",
                    e.to_string(),
                );
            }
        };

    // Routing opt-out check (`routing.agent_sessions.enabled === false`).
    if routing
        .raw
        .get("agent_sessions")
        .and_then(|v| v.get("enabled"))
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return localized_error_response(
            proto,
            403,
            "agent_sessions_disabled",
            "Agent sessions endpoint is disabled by routing policy",
        );
    }

    let api_key = match authenticate_and_check_quota(
        &dp,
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
    if let Err((err_code, err_msg)) = api_key.check_agent_sessions_access(&routing.raw) {
        return localized_error_response(proto, 403, err_code, err_msg);
    }

    let body_json: serde_json::Value =
        match serde_json::from_slice::<serde_json::Value>(&plain_bytes) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                return localized_error_response(
                    proto,
                    400,
                    "invalid_request_error",
                    "Request body must be a JSON object",
                );
            }
            Err(e) => {
                return localized_error_response(
                    proto,
                    400,
                    "invalid_request_error",
                    format!("Invalid JSON body: {e}"),
                );
            }
        };

    if !has_valid_agent_prompt(&body_json) {
        return localized_error_response(
            proto,
            400,
            "invalid_request_error",
            "Missing non-empty prompt, message.content, or user message in messages",
        );
    }

    let requested_model = body_json
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    if !is_model_allowed_by_key(&api_key.allowed_models, &requested_model) {
        return localized_error_response(
            proto,
            403,
            "model_not_allowed",
            format!("Model '{requested_model}' is not allowed for this API key"),
        );
    }

    let conc_permit = match acquire_key_and_user_conc_or_429(&dp, &api_key, proto).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // `req_id` is resolved once at `handle_agent_sessions_http` entry (RFC 4122 UUID v4 fallback).

    let public_session_id = body_json
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            parts
                .headers
                .get("x-claude-code-session-id")
                .or_else(|| parts.headers.get("x-session-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("sess_{now_ns:x}"));

    let tenant_principal = resolve_agent_tenant_principal(
        Some(api_key.id.as_str()),
        Some("managed"),
        None,
        api_key.owner_id.as_deref(),
    );
    let kernel_session_id = derive_scoped_kernel_session_id(&tenant_principal, &public_session_id);
    let stream_flag = body_json.get("stream").and_then(|v| v.as_bool()) != Some(false);
    let timeout_ms = body_json
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .filter(|&v| v > 0)
        .unwrap_or(AGENT_SESSION_DEFAULT_TIMEOUT_MS);
    let accept_header = parts
        .headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Filter eligible CRAG v2 slots (respecting api_key.allowed_vms when set).
    let eligible_crag_nodes: Vec<NodeKey> = dp
        .fleet_store
        .list_vms()
        .into_iter()
        .filter(|vm| {
            let is_crag = vm.dataplane.eq_ignore_ascii_case("crag")
                || vm.crag_kernel_version.is_some()
                || vm.kernel_socket.is_some();
            if !is_crag {
                return false;
            }
            if api_key.has_pool_binding() {
                true
            } else {
                match api_key.constrained_vm_pins() {
                    None => true,
                    Some(pins) => pins.iter().any(|id| *id == vm.vm_id || *id == vm.node_key),
                }
            }
        })
        .map(|vm| vm.node_key.clone())
        .collect();

    if eligible_crag_nodes.is_empty() {
        return localized_error_response(
            proto,
            503,
            "no_crag_agent_slot",
            "No eligible CRAG agent session slot available",
        );
    }

    let origin_pool_id = resolve_origin_pool_id(&parts.headers, &api_key);
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&origin_pool_id);
    let (sched_owner_id, strict_tenant_only) = api_key.resolve_scheduler_owner_scope(false);
    let sched_model = if requested_model.is_empty() {
        CompactString::const_new("claude-sonnet-4-6")
    } else {
        CompactString::from(requested_model.as_str())
    };
    let lower_sched_model = sched_model.to_ascii_lowercase();
    let allowed_models = api_key.effective_scheduler_allowed_models(sched_model.as_str());
    let parent_session_id = body_json
        .get("parent_session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parts
                .headers
                .get("x-claude-code-parent-session-id")
                .or_else(|| parts.headers.get("x-parent-session-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|parent_pub| {
            CompactString::from(derive_scoped_kernel_session_id(
                &tenant_principal,
                parent_pub,
            ))
        });
    let eff_failover_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let max_attempts = eff_failover_cfg
        .max_account_switches
        .saturating_add(1)
        .min(eff_failover_cfg.max_total_attempts.max(1))
        .min(eff_failover_cfg.effective_account_cap())
        .clamp(1, 16);
    let client_ip = extract_client_ip(&parts.headers).map(|s| s.to_string());
    let user_agent = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let log_cfg = resolve_request_log(&routing, &parts.headers);
    let mut outbound_body = body_json.clone();
    if let (Some(scoped_parent), Some(obj)) =
        (parent_session_id.as_ref(), outbound_body.as_object_mut())
    {
        obj.insert(
            "parent_session_id".to_owned(),
            serde_json::Value::String(scoped_parent.to_string()),
        );
    }

    let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut active_lease: Option<LeaseGuard> = None;
    let mut pending_switch_fail: Option<(
        scheduler_proto::FailureReport,
        Option<u64>,
        CompactString,
        String,
    )> = None;
    let mut conc_permit_opt = Some(conc_permit);
    let mut inflight_opt = Some(inflight);

    let agent_error_class_for_status = |st: u16| match st {
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        401 | 403 => ErrorClass::AuthError,
        402 => ErrorClass::QuotaExhausted,
        400..=499 => ErrorClass::Client4xx,
        0 => ErrorClass::Transport,
        _ => ErrorClass::Server5xx,
    };
    let agent_capacity_503 = |retry_sec: Option<u64>| {
        let sec = retry_sec.unwrap_or(5).max(1);
        let mut resp = localized_error_response(
            proto,
            503,
            "pool_capacity_exhausted",
            "All candidate upstream capacity is currently saturated; please retry shortly.",
        );
        if let Ok(hv) = HeaderValue::from_str(&sec.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
        resp
    };
    let record_failed_agent_node =
        |node_key: &NodeKey,
         err_status: u16,
         recovered: bool,
         counts: &std::collections::HashMap<NodeKey, usize>,
         hard: &mut Vec<NodeKey>,
         transient: &mut Vec<NodeKey>| {
            let is_hard = matches!(err_status, 401 | 403 | 404);
            let repeat_exhausted = recovered || counts.get(node_key).copied().unwrap_or(0) >= 2;
            if is_hard || repeat_exhausted {
                if !hard.contains(node_key) {
                    hard.push(node_key.clone());
                }
            } else if !transient.contains(node_key) {
                transient.push(node_key.clone());
            }
        };

    for attempt_idx in 1..=max_attempts {
        let acq_req = AcquireRequest {
            request_id: req_id.clone(),
            attempt_no: attempt_idx as u32,
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            origin_pool_id: origin_pool_id.clone(),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                api_key_id: api_key.id.clone(),
                pool_binding_mode,
                default_pool_id: default_pool_id.clone(),
                allowed_pool_ids: allowed_pool_ids.clone(),
                allowed_models: allowed_models.clone(),
                owner_id: sched_owner_id.clone(),
                strict_tenant_only,
                allowed_node_keys: eligible_crag_nodes.clone(),
            },
            model: sched_model.clone(),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic.agent_sessions"),
            machine_id: extract_device_id(&parts.headers, None),
            session_id: CompactString::from(kernel_session_id.as_str()),
            legacy_session_id: None,
            session_id_source: Some(CompactString::const_new("agent_sessions")),
            parent_session_id: parent_session_id.clone(),
            is_ephemeral_probe: false,
            no_queue: queue_recovered,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: hard_exclude_nodes.clone(),
            transient_tried_nodes: transient_tried_nodes.clone(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: lower_sched_model.contains("fable")
                || lower_sched_model.contains("mythos"),
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        };

        let acquired = if let Some(prev_guard) = active_lease.take() {
            let (fail_report, retry_after_opt, fail_code, fail_msg) =
                pending_switch_fail.take().unwrap_or_else(|| {
                    (
                        FailureReport {
                            http_status: 502,
                            error_class: ErrorClass::Server5xx,
                            ..FailureReport::default()
                        },
                        None,
                        CompactString::const_new("upstream_error"),
                        "Agent session upstream error".to_owned(),
                    )
                });
            match prev_guard.switch_to(fail_report.clone(), acq_req).await {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => {
                    let is_cap = matches!(
                        fail_report.error_class,
                        ErrorClass::RateLimit429
                            | ErrorClass::QuotaExhausted
                            | ErrorClass::Overloaded529
                    ) || matches!(fail_report.http_status, 429 | 529)
                        || matches!(
                            sched_err,
                            scheduler_proto::ScheduleError::PoolQueueFull { .. }
                        );
                    if is_cap {
                        return agent_capacity_503(
                            retry_after_opt.or_else(|| sched_err.retry_after_sec()),
                        );
                    }
                    let term_status = if fail_report.http_status >= 400 {
                        fail_report.http_status
                    } else {
                        sched_err.http_status_code()
                    };
                    let canonical = CanonicalStreamError {
                        code: fail_code,
                        message: fail_msg,
                        status: term_status,
                        retryable: term_status == 429 || term_status >= 500,
                        is_context_length_exceeded: false,
                    };
                    return rendered_to_axum_response(write_error_as(proto, &canonical));
                }
            }
        } else {
            match dp.engine.acquire(acq_req).await {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => {
                    let is_model_unsupported = matches!(
                        &sched_err,
                        scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                            if !explain.excluded.is_empty()
                                && explain.order.is_empty()
                                && explain
                                    .excluded
                                    .iter()
                                    .all(|e| {
                                        e.reason == scheduler_proto::ExcludeReason::ModelUnsupported
                                    })
                    );
                    let is_queue_full = matches!(
                        &sched_err,
                        scheduler_proto::ScheduleError::PoolQueueFull { .. }
                    );
                    let (status, code_str) = if is_model_unsupported {
                        (404, "model_not_found")
                    } else if is_queue_full {
                        (503, "pool_capacity_exhausted")
                    } else {
                        (sched_err.http_status_code(), sched_err.code().as_str())
                    };
                    let (excluded_summary, details_json) = summarize_schedule_error(&sched_err);
                    warn!(
                        request_id = %req_id,
                        path = "/v1/agent/sessions",
                        model = %sched_model,
                        api_key_id = %api_key.id,
                        origin_pool_id = %origin_pool_id,
                        status = status,
                        error_code = code_str,
                        excluded_summary = %excluded_summary,
                        "scheduler rejected agent session request"
                    );
                    if !log_cfg.is_off() {
                        let now_ms = current_time_ms();
                        let row = UsageLogRow {
                            id: req_id.to_string(),
                            request_id: req_id.to_string(),
                            created_at: format_utc_rfc3339_ms(now_ms),
                            log_mode: Some(log_cfg.as_str().to_owned()),
                            method: Some("POST".to_owned()),
                            path: Some("/v1/agent/sessions".to_owned()),
                            protocol: Some("anthropic.agent_sessions".to_owned()),
                            model: Some(sched_model.to_string()),
                            requested_model: (!requested_model.is_empty())
                                .then(|| requested_model.clone()),
                            stream: Some(i32::from(stream_flag)),
                            status: Some(status as i32),
                            duration_ms: Some(started_at.elapsed().as_millis() as i64),
                            api_key_kind: Some(api_key_kind_for_log(&api_key).to_owned()),
                            api_key_id: Some(api_key.id.to_string()),
                            user_id: api_key.owner_id.as_ref().map(|s| s.to_string()),
                            rate_multiplier: Some(api_key.rate_multiplier),
                            group_id: group_id_for_log(&api_key),
                            via: Some("rust-scheduler".to_owned()),
                            upstream_type: None,
                            attempt_count: Some(0),
                            final_state: Some("rejected".to_owned()),
                            error_code: Some(code_str.to_owned()),
                            error_message: Some(sched_err.to_string()),
                            error_details: details_json,
                            session_id: Some(public_session_id.clone()),
                            scheduler_session_id: Some(kernel_session_id.clone()),
                            ip_address: client_ip.clone(),
                            user_agent: user_agent.clone(),
                            ..UsageLogRow::default()
                        };
                        if log_cfg.is_debug() {
                            let rendered = write_error_as(
                                proto,
                                &CanonicalStreamError {
                                    code: CompactString::from(code_str),
                                    message: sched_err.to_string(),
                                    status,
                                    retryable: matches!(status, 429 | 502 | 503 | 504),
                                    is_context_length_exceeded: false,
                                },
                            );
                            let resp_cap = DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                log_cfg.max_debug_body_chars,
                            );
                            dp.log_sink.enqueue_debug(build_request_debug_row(
                                &row,
                                DebugRecordInput {
                                    log_cfg,
                                    inbound_headers: &parts.headers,
                                    inbound_body: Some(&body_json),
                                    outbound: None,
                                    response: Some(resp_cap),
                                    hop_meta: None,
                                },
                            ));
                        }
                        if let Some(obs) = dp.observability.as_ref() {
                            emit_sideband_observability(obs, &row, now_ms, None);
                        }
                        dp.log_sink.enqueue_usage(row);
                    }

                    let mut resp =
                        localized_error_response(proto, status, code_str, sched_err.to_string());
                    let retry_after = sched_err
                        .retry_after_sec()
                        .or_else(|| is_queue_full.then_some(1));
                    if let Some(sec) = retry_after {
                        if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                            resp.headers_mut().insert(header::RETRY_AFTER, val);
                        }
                    }
                    return resp;
                }
            }
        };

        let sel_node_key = acquired.selected_node.node_key.clone();
        *node_attempt_counts.entry(sel_node_key.clone()).or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let attempt_kernel_session_id = if acquired.reset_generation > 0 {
            format!("{kernel_session_id}:rg{}", acquired.reset_generation)
        } else {
            kernel_session_id.clone()
        };

        let Some(vm) = dp
            .fleet_store
            .get_vm(acquired.selected_node.node_id.as_str())
        else {
            if attempt_idx < max_attempts {
                if !hard_exclude_nodes.contains(&sel_node_key) {
                    hard_exclude_nodes.push(sel_node_key);
                }
                pending_switch_fail = Some((
                    FailureReport {
                        http_status: 503,
                        error_class: ErrorClass::Server5xx,
                        error_signature: Some("slot_not_found".to_owned()),
                        error_message: Some(
                            "Selected CRAG slot runtime record not found".to_owned(),
                        ),
                        ..FailureReport::default()
                    },
                    None,
                    CompactString::const_new("slot_not_found"),
                    "Selected CRAG slot runtime record not found".to_owned(),
                ));
                continue;
            }
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("selected VM record missing".to_owned()));
            }
            return localized_error_response(
                proto,
                503,
                "slot_not_found",
                "Selected CRAG slot runtime record not found",
            );
        };

        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }

        let billing_ctx = AgentSessionBillingCtx {
            dp: dp.clone(),
            request_id: req_id.clone(),
            api_key: api_key.clone(),
            requested_model: requested_model.clone(),
            public_session_id: public_session_id.clone(),
            kernel_session_id: attempt_kernel_session_id.clone(),
            vm_id: vm.vm_id.to_string(),
            account_id: vm.account_id.as_ref().map(|a| a.to_string()),
            stream: stream_flag,
            client_ip: client_ip.clone(),
            user_agent: user_agent.clone(),
            inbound_body: body_json.clone(),
            inbound_headers: parts.headers.clone(),
            outbound_body: log_cfg.capture_outbound.then(|| outbound_body.clone()),
            log_cfg,
            started_at,
        };

        let dispatch_req = AgentSessionDispatchRequest {
            request_id: req_id.clone(),
            public_session_id: public_session_id.clone(),
            kernel_session_id: attempt_kernel_session_id,
            tenant_principal: tenant_principal.clone(),
            model: (!requested_model.is_empty()).then(|| requested_model.clone()),
            stream: stream_flag,
            accept_header: accept_header.clone(),
            body: outbound_body.clone(),
            timeout_ms,
            max_request_bytes: body_limit,
        };

        match dp
            .agent_sessions
            .dispatch_classified(&vm, dispatch_req)
            .await
        {
            Ok(AgentSessionDispatchResult::Json(non_stream)) => {
                let fail_status = non_stream.status;
                let err_code_opt = non_stream
                    .body
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                // Only responses carrying an explicit `x-crag-execution-phase: pre_execution`
                // kernel header AND a strict pre-execution error envelope on retryable statuses may
                // fail over across slots (or map 429/529 to 503 `pool_capacity_exhausted`);
                // generic non-2xx errors without that marker, responses carrying terminal usage,
                // execution artifacts, non-JSON bodies, `license_*` denials, or 500/502/504 must
                // never be replayed.
                let retryable_err = non_stream.pre_execution_rejection
                    && non_stream.terminal_usage.is_none()
                    && matches!(fail_status, 401 | 402 | 403 | 429 | 503 | 529);
                if retryable_err && attempt_idx < max_attempts {
                    let retry_after = non_stream
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    let err_msg = non_stream
                        .body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("Agent session upstream error")
                        .to_owned();
                    let err_code = err_code_opt.unwrap_or_else(|| "agent_session_error".to_owned());
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: fail_status,
                            error_class: agent_error_class_for_status(fail_status),
                            error_signature: Some(err_code.clone()),
                            error_message: Some(err_msg.clone()),
                            retry_after_sec: retry_after,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id.clone(),
                            ..Default::default()
                        },
                        retry_after,
                        CompactString::from(err_code.as_str()),
                        err_msg,
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        fail_status,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                let guard = active_lease.take().expect("agent lease present");
                let ok_2xx = (200..300).contains(&non_stream.status);
                if ok_2xx {
                    let _ = guard.commit();
                }
                let is_err = !ok_2xx
                    || non_stream
                        .terminal_usage
                        .as_ref()
                        .is_some_and(|u| u.is_error);
                let ttft_ms = started_at.elapsed().as_millis() as u64;
                if is_err {
                    let retry_after = non_stream
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    if let Some(lic_code) =
                        gateway_upstream::extract_crag_license_code(&non_stream.body)
                    {
                        let _ = guard.release_aborted(Some(lic_code.to_string()));
                    } else {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: non_stream.status,
                                error_class: agent_error_class_for_status(non_stream.status),
                                error_signature: Some(
                                    err_code_opt
                                        .clone()
                                        .unwrap_or_else(|| "agent_session_error".to_owned()),
                                ),
                                error_message: None,
                                retry_after_sec: retry_after,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            Some(ttft_ms),
                        );
                    }
                    if non_stream.pre_execution_rejection
                        && non_stream.terminal_usage.is_none()
                        && matches!(non_stream.status, 429 | 529)
                    {
                        billing_ctx
                            .record_outcome(
                                503,
                                non_stream.terminal_usage.as_ref(),
                                None,
                                Some("pool_capacity_exhausted"),
                                Some("All candidate upstream capacity is currently saturated; please retry shortly."),
                                None,
                            )
                            .await;
                        return agent_capacity_503(retry_after);
                    }
                } else {
                    let total_tok = non_stream.terminal_usage.as_ref().map(|u| {
                        u.input_tokens
                            + u.output_tokens
                            + u.cache_read_tokens
                            + u.cache_creation_tokens
                    });
                    let _ = guard.release_ok(Some(ttft_ms), total_tok, None);
                }
                let body_bytes =
                    serde_json::to_vec(&non_stream.body).unwrap_or_else(|_| b"{}".to_vec());
                let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                    DebugResponseCapture::from_bytes(
                        non_stream.status,
                        &non_stream.headers,
                        &body_bytes,
                        billing_ctx.log_cfg.max_debug_body_chars,
                    )
                });
                let extra_billing = AgentSessionExtraBilling::from_response_json(&non_stream.body);
                billing_ctx
                    .record_outcome(
                        non_stream.status,
                        non_stream.terminal_usage.as_ref(),
                        Some(&extra_billing),
                        is_err.then_some("agent_session_error"),
                        None,
                        resp_cap,
                    )
                    .await;

                let mut builder = Response::builder()
                    .status(non_stream.status)
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8");
                for (k, v) in &non_stream.headers {
                    if k == header::CONTENT_LENGTH
                        || k == header::TRANSFER_ENCODING
                        || k == header::CONTENT_TYPE
                    {
                        continue;
                    }
                    builder = builder.header(k, v);
                }
                if let Ok(hv) = HeaderValue::from_str(&public_session_id) {
                    builder = builder.header("x-claude-code-session-id", hv);
                }
                return builder
                    .body(Body::from(body_bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Ok(AgentSessionDispatchResult::Streaming(mut stream_resp)) => {
                let status = stream_resp.status;
                if matches!(status, 401 | 402 | 403 | 429 | 500..=599) && attempt_idx < max_attempts
                {
                    let retry_after = stream_resp
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: status,
                            error_class: agent_error_class_for_status(status),
                            error_signature: Some("agent_session_error".to_owned()),
                            error_message: Some(format!("Agent session upstream status {status}")),
                            retry_after_sec: retry_after,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id.clone(),
                            ..Default::default()
                        },
                        retry_after,
                        CompactString::const_new("agent_session_error"),
                        format!("Agent session upstream status {status}"),
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        status,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                let first_event = if (200..300).contains(&status) {
                    stream_resp.rx.recv().await
                } else {
                    None
                };
                if let Some(AgentSessionStreamEvent::Error {
                    status: err_status,
                    code,
                    message,
                }) = &first_event
                {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: *err_status,
                                error_class: agent_error_class_for_status(*err_status),
                                error_signature: Some(code.to_string()),
                                error_message: Some(message.clone()),
                                retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    if matches!(*err_status, 429 | 529) {
                        billing_ctx
                            .record_outcome(
                                503,
                                None,
                                None,
                                Some("pool_capacity_exhausted"),
                                Some(message.as_str()),
                                None,
                            )
                            .await;
                        return agent_capacity_503(None);
                    }
                    let canonical = CanonicalStreamError {
                        code: code.clone(),
                        message: message.clone(),
                        status: *err_status,
                        retryable: matches!(*err_status, 408 | 429 | 500..=599),
                        is_context_length_exceeded: false,
                    };
                    let rendered = write_error_as(proto, &canonical);
                    let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                        DebugResponseCapture::from_bytes(
                            rendered.status.as_u16(),
                            &rendered.headers,
                            &rendered.body,
                            billing_ctx.log_cfg.max_debug_body_chars,
                        )
                    });
                    billing_ctx
                        .record_outcome(
                            *err_status,
                            None,
                            None,
                            Some(code.as_str()),
                            Some(message.as_str()),
                            resp_cap,
                        )
                        .await;
                    return rendered_to_axum_response(rendered);
                }
                if matches!(status, 429 | 529) {
                    let retry_after = stream_resp
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: status,
                                error_class: agent_error_class_for_status(status),
                                error_signature: Some("agent_session_error".to_owned()),
                                error_message: None,
                                retry_after_sec: retry_after,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    billing_ctx
                        .record_outcome(
                            503,
                            None,
                            None,
                            Some("pool_capacity_exhausted"),
                            Some("All candidate upstream capacity is currently saturated; please retry shortly."),
                            None,
                        )
                        .await;
                    return agent_capacity_503(retry_after);
                }

                let guard = active_lease.take().expect("agent lease present");
                if (200..300).contains(&status) {
                    let _ = guard.commit();
                }
                let content_type = stream_resp.content_type.clone();
                let resp_headers = stream_resp.headers.clone();

                let debug_resp_tap = billing_ctx.log_cfg.is_debug().then(|| {
                    DebugResponseCapture::new(
                        status,
                        &resp_headers,
                        billing_ctx.log_cfg.max_debug_body_chars,
                    )
                });
                let started_at = billing_ctx.started_at;
                let initial_first_chunk_ms =
                    agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
                let stream_body = build_agent_session_body_stream(
                    stream_resp.rx,
                    first_event,
                    initial_first_chunk_ms,
                    guard,
                    vm_exit_id.clone(),
                    inflight_opt.take().expect("inflight guard present"),
                    conc_permit_opt.take().expect("conc permit present"),
                    billing_ctx,
                    started_at,
                    debug_resp_tap,
                    status,
                );

                let mut builder = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-cache")
                    .header("x-accel-buffering", "no");
                for (k, v) in &resp_headers {
                    if k == header::CONTENT_LENGTH
                        || k == header::TRANSFER_ENCODING
                        || k == header::CONTENT_TYPE
                        || k == header::CACHE_CONTROL
                        || k.as_str().eq_ignore_ascii_case("x-accel-buffering")
                    {
                        continue;
                    }
                    builder = builder.header(k, v);
                }
                if let Ok(hv) = HeaderValue::from_str(&public_session_id) {
                    builder = builder.header("x-claude-code-session-id", hv);
                }
                return builder
                    .body(stream_body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Err(dispatch_err) => {
                if dispatch_err.pre_send_slot_failure && attempt_idx < max_attempts {
                    let msg = dispatch_err.error.to_string();
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: 502,
                            error_class: ErrorClass::Transport,
                            error_signature: Some("agent_session_dispatch_failed".to_owned()),
                            error_message: Some(msg.clone()),
                            retry_after_sec: None,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id,
                            ..Default::default()
                        },
                        None,
                        CompactString::const_new("upstream_error"),
                        msg,
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        502,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                match dispatch_err.error {
                    GatewayError::Blocked {
                        http_status,
                        code,
                        message,
                    } => {
                        let is_non_slot_blocked = code.starts_with("license_")
                            || code == "body_too_large"
                            || http_status < 500;
                        if let Some(guard) = active_lease.take() {
                            if is_non_slot_blocked {
                                // Local validation (e.g. 413 body_too_large) and license/client 4xx
                                // must never penalize or cool down slot health.
                                let _ = guard.release_aborted(Some(code.to_string()));
                            } else {
                                let blocked_error_class = if http_status == 504 {
                                    ErrorClass::Timeout
                                } else {
                                    ErrorClass::Server5xx
                                };
                                let _ = guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status,
                                        error_class: blocked_error_class,
                                        error_signature: Some(code.to_string()),
                                        error_message: Some(message.clone()),
                                        retry_after_sec: None,
                                        quota_headers: None,
                                        cooldown_scope: None,
                                        exit_id: vm_exit_id.clone(),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                        }
                        let canonical = CanonicalStreamError {
                            code: code.clone(),
                            message: message.clone(),
                            status: http_status,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        let rendered = write_error_as(proto, &canonical);
                        let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                            DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                billing_ctx.log_cfg.max_debug_body_chars,
                            )
                        });
                        billing_ctx
                            .record_outcome(
                                http_status,
                                None,
                                None,
                                Some(code.as_str()),
                                Some(message.as_str()),
                                resp_cap,
                            )
                            .await;
                        return rendered_to_axum_response(rendered);
                    }
                    e => {
                        let msg = e.to_string();
                        if let Some(guard) = active_lease.take() {
                            let _ = guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Transport,
                                    error_signature: Some(
                                        "agent_session_dispatch_failed".to_owned(),
                                    ),
                                    error_message: Some(msg.clone()),
                                    retry_after_sec: None,
                                    quota_headers: None,
                                    cooldown_scope: None,
                                    exit_id: vm_exit_id,
                                    ..Default::default()
                                },
                                None,
                            );
                        }
                        let canonical = CanonicalStreamError {
                            code: CompactString::const_new("upstream_error"),
                            message: msg.clone(),
                            status: 502,
                            retryable: true,
                            is_context_length_exceeded: false,
                        };
                        let rendered = write_error_as(proto, &canonical);
                        let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                            DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                billing_ctx.log_cfg.max_debug_body_chars,
                            )
                        });
                        billing_ctx
                            .record_outcome(
                                502,
                                None,
                                None,
                                Some("upstream_error"),
                                Some(msg.as_str()),
                                resp_cap,
                            )
                            .await;
                        warn!(error = %msg, "agent session dispatch error");
                        return rendered_to_axum_response(rendered);
                    }
                }
            }
        }
    }

    agent_capacity_503(None)
}

fn is_responses_websocket_enabled(routing_raw: &serde_json::Value) -> bool {
    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    let ws_ok = root
        .get("websocket")
        .and_then(|w| w.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        != Some(false);
    let codex_ws_ok = root
        .get("codex")
        .and_then(|c| c.get("websocket"))
        .and_then(|w| w.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        != Some(false);
    ws_ok && codex_ws_ok
}

fn codex_upstream_transport_is_http(routing_raw: &serde_json::Value) -> bool {
    if !is_responses_websocket_enabled(routing_raw) {
        return true;
    }
    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    root.get("codex")
        .and_then(|c| c.get("upstream_transport"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("http"))
}

pub(crate) const RESPONSES_WS_QUEUE_LIMIT: usize = 32;
pub(crate) const RESPONSES_WS_REPLAY_MAX_ITEMS: usize = 32;
pub(crate) const RESPONSES_WS_REPLAY_MAX_BYTES: usize = 8 * 1024 * 1024;

const WS_CALLER_SESSION_BODY_KEYS: &[&str] = &[
    "session_id",
    "conversation_id",
    "prompt_cache_key",
    "conversation",
];
const WS_CLIENT_METADATA_SESSION_KEYS: &[&str] =
    &["session_id", "conversation_id", "thread_id", "turn_id"];
const WS_INHERITED_RESPONSE_CONFIG_KEYS: &[&str] = &[
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
];
const WS_UPGRADE_SCOPED_SESSION_HEADERS: &[&str] = &[
    "session_id",
    "x-session-id",
    "x-conversation-id",
    "conversation_id",
    "x-codex-window-id",
    "x-codex-turn-state",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
];

pub(crate) fn ws_error_frame_value(
    status: u16,
    err_type: &str,
    code: &str,
    message: impl Into<String>,
    param: Option<&str>,
    details: Option<serde_json::Value>,
    request_id: Option<&str>,
) -> serde_json::Value {
    let mut err = serde_json::Map::new();
    err.insert("type".to_owned(), json!(err_type));
    err.insert("code".to_owned(), json!(code));
    err.insert("message".to_owned(), json!(message.into()));
    if let Some(p) = param.filter(|s| !s.is_empty()) {
        err.insert("param".to_owned(), json!(p));
    }
    if let Some(serde_json::Value::Object(d)) = details {
        if !d.is_empty() {
            err.insert("details".to_owned(), serde_json::Value::Object(d));
        }
    }
    let mut event = serde_json::Map::new();
    event.insert("type".to_owned(), json!("error"));
    event.insert("status".to_owned(), json!(status));
    event.insert("error".to_owned(), serde_json::Value::Object(err));
    if let Some(rid) = request_id.filter(|s| !s.is_empty()) {
        event.insert("request_id".to_owned(), json!(rid));
        event.insert(
            "headers".to_owned(),
            json!({
                "x-request-id": rid,
                "x-gateway-request-id": rid,
            }),
        );
    }
    serde_json::Value::Object(event)
}

pub(crate) fn ws_error_frame(
    status: u16,
    err_type: &str,
    code: &str,
    message: impl Into<String>,
    param: Option<&str>,
    details: Option<serde_json::Value>,
    request_id: Option<&str>,
) -> String {
    ws_error_frame_value(status, err_type, code, message, param, details, request_id).to_string()
}

pub(crate) fn ws_http_error_to_frame(status: u16, raw_body: &[u8]) -> serde_json::Value {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(raw_body).ok();
    let err = parsed
        .as_ref()
        .and_then(|v| v.get("error").or(Some(v)))
        .and_then(serde_json::Value::as_object);
    if let Some(err_obj) = err {
        let code = err_obj
            .get("code")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        let message = err_obj
            .get("message")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        let err_type = err_obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        if code.is_some() || message.is_some() || err_type.is_some() {
            let eff_status = if status >= 400 { status } else { 400 };
            let param = err_obj
                .get("param")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty());
            let details = err_obj.get("details").filter(|v| v.is_object()).cloned();
            return ws_error_frame_value(
                eff_status,
                err_type.unwrap_or("invalid_request_error"),
                code.unwrap_or("invalid_request_error"),
                message.unwrap_or("request failed"),
                param,
                details,
                None,
            );
        }
    }
    let eff_status = if status >= 400 { status } else { 502 };
    ws_error_frame_value(
        eff_status,
        "api_error",
        "upstream_error",
        "Upstream request failed",
        None,
        None,
        None,
    )
}

pub(crate) fn is_ws_protocol_warmup(body: &serde_json::Map<String, serde_json::Value>) -> bool {
    body.get("generate") == Some(&serde_json::Value::Bool(false))
        && body.get("store") != Some(&serde_json::Value::Bool(true))
}

pub(crate) fn decode_ws_response_create_frame(
    frame_bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, serde_json::Value> {
    let root: serde_json::Value = serde_json::from_slice(frame_bytes).map_err(|_| {
        ws_error_frame_value(
            400,
            "invalid_request_error",
            "invalid_json",
            "response.create frame must be valid JSON",
            None,
            None,
            None,
        )
    })?;
    let mut outer = match root {
        serde_json::Value::Object(m) => m,
        _ => {
            return Err(ws_error_frame_value(
                400,
                "invalid_request_error",
                "invalid_value",
                "response.create frame must be a JSON object",
                Some("type"),
                None,
                None,
            ));
        }
    };
    if outer.get("type").and_then(serde_json::Value::as_str) != Some("response.create") {
        return Err(ws_error_frame_value(
            400,
            "invalid_request_error",
            "invalid_value",
            "unsupported Responses WebSocket message type",
            Some("type"),
            None,
            None,
        ));
    }
    if let Some(stream_val) = outer.get("stream") {
        if stream_val != &serde_json::Value::Bool(true) {
            return Err(ws_error_frame_value(
                400,
                "invalid_request_error",
                "websocket_stream_false",
                "Responses WebSocket requests require stream=true",
                Some("stream"),
                None,
                None,
            ));
        }
    }

    let outer_generate = outer.get("generate").cloned();
    let outer_store = outer.get("store").cloned();
    let outer_prev_id = outer
        .get("previous_response_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(inner_val) = outer.remove("response") {
        let mut merged = match inner_val {
            serde_json::Value::Object(m) => m,
            _ => {
                return Err(ws_error_frame_value(
                    400,
                    "invalid_request_error",
                    "invalid_value",
                    "`response.create` inner `response` must be an object",
                    Some("response"),
                    None,
                    None,
                ));
            }
        };
        if let Some(stream_val) = merged.get("stream") {
            if stream_val != &serde_json::Value::Bool(true) {
                return Err(ws_error_frame_value(
                    400,
                    "invalid_request_error",
                    "websocket_stream_false",
                    "Responses WebSocket requests require stream=true",
                    Some("stream"),
                    None,
                    None,
                ));
            }
        }
        if !merged.contains_key("generate") {
            if let Some(g) = outer_generate {
                merged.insert("generate".to_owned(), g);
            }
        }
        if !merged.contains_key("store") {
            if let Some(s) = outer_store {
                merged.insert("store".to_owned(), s);
            }
        }
        if !merged.contains_key("previous_response_id") {
            if let Some(pid) = outer_prev_id {
                merged.insert(
                    "previous_response_id".to_owned(),
                    serde_json::Value::String(pid),
                );
            }
        }
        merged.insert("stream".to_owned(), serde_json::Value::Bool(true));
        return Ok(merged);
    }

    outer.remove("type");
    outer.insert("stream".to_owned(), serde_json::Value::Bool(true));
    Ok(outer)
}

#[derive(serde::Deserialize)]
struct WsInterruptFramePeek<'a> {
    #[serde(default, borrow)]
    previous_response_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    response_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    mode: Option<std::borrow::Cow<'a, str>>,
}

pub(crate) fn interrupt_target_response_id(frame_bytes: &[u8]) -> Option<String> {
    let peek: WsInterruptFramePeek<'_> = serde_json::from_slice(frame_bytes).ok()?;
    peek.previous_response_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            peek.response_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

pub(crate) fn response_interrupt_accepted_frame(frame_bytes: &[u8]) -> serde_json::Value {
    let mut frame = serde_json::Map::new();
    frame.insert("type".to_owned(), json!("response.interrupt.accepted"));
    if let Ok(peek) = serde_json::from_slice::<WsInterruptFramePeek<'_>>(frame_bytes) {
        let prev = peek
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resp = peek
            .response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = prev {
            frame.insert("previous_response_id".to_owned(), json!(p));
        } else if let Some(r) = resp {
            frame.insert("response_id".to_owned(), json!(r));
        }
        if let Some(m) = peek.mode.as_deref().filter(|s| !s.is_empty()) {
            frame.insert("mode".to_owned(), json!(m));
        }
    }
    serde_json::Value::Object(frame)
}

fn ws_frame_body_session_fields(
    body: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut out = serde_json::Map::new();
    for &key in WS_CALLER_SESSION_BODY_KEYS {
        if let Some(s) = body
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(key.to_owned(), json!(s));
        }
    }
    if let Some(meta) = body
        .get("client_metadata")
        .and_then(serde_json::Value::as_object)
    {
        let mut meta_out = serde_json::Map::new();
        for &key in WS_CLIENT_METADATA_SESSION_KEYS {
            if let Some(s) = meta
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_out.insert(key.to_owned(), json!(s));
            }
        }
        if !meta_out.is_empty() {
            out.insert(
                "client_metadata".to_owned(),
                serde_json::Value::Object(meta_out),
            );
        }
    }
    (!out.is_empty()).then_some(out)
}

fn ws_frame_body_session_id(body: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    for &key in WS_CALLER_SESSION_BODY_KEYS {
        if let Some(s) = body
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    if let Some(meta) = body
        .get("client_metadata")
        .and_then(serde_json::Value::as_object)
    {
        for &key in WS_CLIENT_METADATA_SESSION_KEYS {
            if let Some(s) = meta
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    None
}

fn ws_upgrade_header_session_id(headers: &http::HeaderMap) -> Option<String> {
    for &name in &[
        "session_id",
        "x-session-id",
        "x-conversation-id",
        "conversation_id",
        "x-codex-window-id",
    ] {
        if let Some(s) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn ws_extract_request_defaults(
    body: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut out = serde_json::Map::new();
    for &key in WS_INHERITED_RESPONSE_CONFIG_KEYS {
        if let Some(v) = body.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) fn normalize_ws_responses_input(
    input: Option<&serde_json::Value>,
) -> Vec<serde_json::Value> {
    match input {
        Some(serde_json::Value::String(s)) if !s.is_empty() => {
            vec![json!({ "type": "message", "role": "user", "content": s })]
        }
        Some(serde_json::Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WsReplaySnapshot {
    pub(crate) input: serde_json::Value,
    pub(crate) output: Vec<serde_json::Value>,
    pub(crate) session_fields: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) ws_chain_session_id: Option<String>,
    pub(crate) is_warmup: bool,
    bytes: usize,
}

pub(crate) fn expand_ws_previous_response(
    body: &mut serde_json::Map<String, serde_json::Value>,
    snapshot: &WsReplaySnapshot,
    inherit_instructions: bool,
) {
    body.remove("previous_response_id");
    if ws_frame_body_session_id(body).is_none() {
        if let Some(ref sf) = snapshot.session_fields {
            for &key in WS_CALLER_SESSION_BODY_KEYS {
                if !body.contains_key(key) {
                    if let Some(v) = sf.get(key) {
                        body.insert(key.to_owned(), v.clone());
                    }
                }
            }
            if ws_frame_body_session_id(body).is_none() {
                if let Some(snap_meta) = sf
                    .get("client_metadata")
                    .and_then(serde_json::Value::as_object)
                {
                    let mut merged_meta = snap_meta.clone();
                    if let Some(existing) = body
                        .get("client_metadata")
                        .and_then(serde_json::Value::as_object)
                    {
                        for (k, v) in existing {
                            merged_meta.insert(k.clone(), v.clone());
                        }
                    }
                    body.insert(
                        "client_metadata".to_owned(),
                        serde_json::Value::Object(merged_meta),
                    );
                }
            }
        }
    }
    if let Some(ref defaults) = snapshot.request_defaults {
        for &key in WS_INHERITED_RESPONSE_CONFIG_KEYS {
            if key == "instructions" && !inherit_instructions {
                continue;
            }
            if !body.contains_key(key) {
                if let Some(v) = defaults.get(key) {
                    body.insert(key.to_owned(), v.clone());
                }
            }
        }
    }
    let mut expanded = normalize_ws_responses_input(Some(&snapshot.input));
    expanded.extend(snapshot.output.iter().cloned());
    expanded.extend(normalize_ws_responses_input(body.get("input")));
    body.insert("input".to_owned(), serde_json::Value::Array(expanded));
}

pub(crate) struct WsConnectionReplay {
    max_items: usize,
    max_bytes: usize,
    items: HashMap<String, WsReplaySnapshot>,
    order: VecDeque<String>,
    last_id: Option<String>,
    total_bytes: usize,
}

impl WsConnectionReplay {
    pub(crate) fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            max_items,
            max_bytes,
            items: HashMap::new(),
            order: VecDeque::new(),
            last_id: None,
            total_bytes: 0,
        }
    }

    fn forget(&mut self, id: &str) {
        if let Some(prev) = self.items.remove(id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            if let Some(pos) = self.order.iter().position(|x| x == id) {
                self.order.remove(pos);
            }
            if self.last_id.as_deref() == Some(id) {
                self.last_id = self.order.back().cloned();
            }
        }
    }

    fn evict(&mut self) {
        while !self.order.is_empty()
            && (self.order.len() > self.max_items || self.total_bytes > self.max_bytes)
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(prev) = self.items.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
                }
                if self.last_id.as_deref() == Some(oldest.as_str()) {
                    self.last_id = self.order.back().cloned();
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "WS replay snapshot records turn id, input, output, session fields, defaults, chain id, and warmup flag"
    )]
    pub(crate) fn remember(
        &mut self,
        id: impl Into<String>,
        input: serde_json::Value,
        output: Vec<serde_json::Value>,
        session_fields: Option<serde_json::Map<String, serde_json::Value>>,
        request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
        ws_chain_session_id: Option<String>,
        is_warmup: bool,
    ) {
        let id = id.into();
        if id.is_empty() {
            return;
        }
        self.forget(&id);
        let size_probe = json!({
            "id": &id,
            "input": &input,
            "output": &output,
            "sessionFields": &session_fields,
            "requestDefaults": &request_defaults,
            "wsChainSessionId": &ws_chain_session_id,
            "isWarmup": is_warmup,
        });
        let entry_bytes = serde_json::to_vec(&size_probe)
            .map(|v| v.len())
            .unwrap_or(0);
        let snap = WsReplaySnapshot {
            input,
            output,
            session_fields,
            request_defaults,
            ws_chain_session_id,
            is_warmup,
            bytes: entry_bytes,
        };
        self.items.insert(id.clone(), snap);
        self.order.push_back(id.clone());
        self.last_id = Some(id);
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.evict();
    }

    pub(crate) fn resolve_explicit(
        &self,
        previous_id: &str,
    ) -> Result<WsReplaySnapshot, serde_json::Value> {
        self.items.get(previous_id).cloned().ok_or_else(|| {
            ws_error_frame_value(
                400,
                "invalid_request_error",
                "previous_response_not_found",
                "previous_response_id is not from this WebSocket connection; resend the full input history without it",
                None,
                None,
                None,
            )
        })
    }

    pub(crate) fn latest(&self) -> Option<WsReplaySnapshot> {
        let id = self.last_id.as_deref()?;
        self.items.get(id).cloned()
    }

    /// Expands `body` using either explicit `previous_response_id` (400 if unknown on this
    /// connection) or implicit connection-level chaining when omitted and `body.input` does not
    /// already contain the prior history prefix.
    pub(crate) fn apply_to_turn(
        &self,
        body: &mut serde_json::Map<String, serde_json::Value>,
        is_warmup: bool,
    ) -> Result<Option<String>, serde_json::Value> {
        let explicit_prev_key = body.contains_key("previous_response_id");
        let explicit_prev_id = body
            .get("previous_response_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(prev_id) = explicit_prev_id {
            let snap = self.resolve_explicit(&prev_id)?;
            let chain_sid = snap.ws_chain_session_id.clone();
            expand_ws_previous_response(body, &snap, snap.is_warmup);
            return Ok(chain_sid);
        }
        if !explicit_prev_key && !is_warmup {
            if let Some(last_snap) = self.latest() {
                let incoming_input = normalize_ws_responses_input(body.get("input"));
                // Codex resends a replacement history after remote compaction. Prepending
                // the prior snapshot would replay compaction_trigger and duplicate the summary.
                if last_snap.output.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(serde_json::Value::as_str),
                        Some("compaction" | "compaction_summary")
                    )
                }) && incoming_input.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(serde_json::Value::as_str),
                        Some("compaction" | "compaction_summary")
                    )
                }) {
                    return Ok(last_snap.ws_chain_session_id.clone());
                }
                let prev_input = normalize_ws_responses_input(Some(&last_snap.input));
                let already_full = !prev_input.is_empty()
                    && incoming_input.len()
                        >= prev_input.len().saturating_add(last_snap.output.len())
                    && incoming_input.starts_with(&prev_input);
                if !already_full {
                    let chain_sid = last_snap.ws_chain_session_id.clone();
                    expand_ws_previous_response(body, &last_snap, true);
                    return Ok(chain_sid);
                }
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
struct WsTurnObserver {
    response_id: Option<String>,
    done_items_by_index: BTreeMap<usize, serde_json::Value>,
    done_items_unindexed: Vec<serde_json::Value>,
    terminal_output: Option<Vec<serde_json::Value>>,
    fallback_output: Option<Vec<serde_json::Value>>,
    observed_usage: Option<serde_json::Value>,
    terminal: Option<&'static str>,
    incomplete_reason: Option<String>,
}

impl WsTurnObserver {
    fn observe_frame_str(&mut self, frame: &str) {
        // Fast path: skip high-frequency text/reasoning delta frames without full DOM parse.
        if !frame.contains("response.created")
            && !frame.contains("response.completed")
            && !frame.contains("response.incomplete")
            && !frame.contains("response.failed")
            && !frame.contains("response.output_item.done")
            && !frame.contains("\"usage\"")
            && !frame.contains("\"type\":\"error\"")
            && !frame.contains("\"type\": \"error\"")
        {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(frame) else {
            return;
        };
        let Some(obj) = parsed.as_object() else {
            return;
        };
        let ty = obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if let Some(id) = obj
            .get("response")
            .and_then(|r| r.get("id"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.response_id = Some(id.to_owned());
        }
        if let Some(usage) = obj
            .get("response")
            .and_then(|r| r.get("usage"))
            .or_else(|| obj.get("usage"))
            .filter(|u| u.is_object())
        {
            self.observed_usage = Some(usage.clone());
        }
        if ty == "response.output_item.done" {
            if let Some(item) = obj.get("item").filter(|v| v.is_object()) {
                if let Some(idx) = obj.get("output_index").and_then(serde_json::Value::as_u64) {
                    self.done_items_by_index.insert(idx as usize, item.clone());
                } else {
                    self.done_items_unindexed.push(item.clone());
                }
            }
        }
        if let Some(out) = obj
            .get("response")
            .and_then(|r| r.get("output"))
            .and_then(serde_json::Value::as_array)
        {
            if matches!(
                ty,
                "response.completed" | "response.incomplete" | "response.failed"
            ) {
                self.terminal_output = Some(out.clone());
            } else if !matches!(ty, "response.created" | "response.in_progress") && !out.is_empty()
            {
                self.fallback_output = Some(out.clone());
            }
        }
        match ty {
            "response.completed" => self.terminal = Some("completed"),
            "response.failed" => self.terminal = Some("failed"),
            "response.incomplete" => {
                self.terminal = Some("incomplete");
                self.incomplete_reason = obj
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
            }
            "error" => self.terminal = Some("error"),
            _ => {}
        }
    }

    fn resolved_output(&self) -> Vec<serde_json::Value> {
        let mut streamed: Vec<serde_json::Value> =
            self.done_items_by_index.values().cloned().collect();
        streamed.extend(self.done_items_unindexed.iter().cloned());
        if let Some(ref term) = self.terminal_output {
            if term.len() >= streamed.len() && !term.is_empty() {
                return term.clone();
            }
        }
        if !streamed.is_empty() {
            return streamed;
        }
        if let Some(ref fb) = self.fallback_output {
            if !fb.is_empty() {
                return fb.clone();
            }
        }
        Vec::new()
    }

    fn interrupt(&mut self) -> Option<String> {
        if self.terminal.is_some() {
            return None;
        }
        let id = self
            .response_id
            .get_or_insert_with(|| format!("resp_{}", uuid::Uuid::new_v4().simple()))
            .clone();
        self.terminal = Some("incomplete");
        self.incomplete_reason = Some("interrupted".to_owned());
        let mut response = json!({
            "object": "response",
            "id": id,
            "status": "incomplete",
            "incomplete_details": {"reason": "interrupted"},
            "output": self.resolved_output()
        });
        if let Some(usage) = &self.observed_usage {
            response["usage"] = usage.clone();
        }
        Some(
            json!({
                "type": "response.incomplete",
                "response": response
            })
            .to_string(),
        )
    }

    fn should_remember(&self) -> bool {
        self.terminal == Some("completed")
            || (self.terminal == Some("incomplete")
                && self.incomplete_reason.as_deref() == Some("interrupted"))
    }
}

async fn close_ws_with_code(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(WsMessage::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), socket.flush()).await;
}

enum WsIngressAction {
    Continue,
    InterruptActive,
    Closed,
}

#[expect(
    clippy::too_many_arguments,
    reason = "WS ingress handler coordinates socket, queue, limits, and active turn state"
)]
async fn handle_ws_incoming_message(
    socket: &mut WebSocket,
    dp: &GatewayDataPlane,
    msg: Option<Result<WsMessage, axum::Error>>,
    pending_queue: &mut VecDeque<Vec<u8>>,
    queued_bytes: &mut usize,
    max_body_bytes: usize,
    active_turn: bool,
    active_response_id: Option<&str>,
) -> WsIngressAction {
    match msg {
        Some(Ok(WsMessage::Ping(p))) => {
            if socket.send(WsMessage::Pong(p)).await.is_err() {
                return WsIngressAction::Closed;
            }
            WsIngressAction::Continue
        }
        Some(Ok(WsMessage::Pong(_))) => WsIngressAction::Continue,
        Some(Ok(WsMessage::Close(_))) => {
            // Tungstenite queued the reply while reading Close. Dropping the
            // socket here without driving the sink makes peers observe 1006.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), socket.flush()).await;
            WsIngressAction::Closed
        }
        Some(Ok(WsMessage::Binary(_))) => {
            close_ws_with_code(socket, 1003, "Responses WebSocket accepts text frames only").await;
            WsIngressAction::Closed
        }
        Some(Err(_)) | None => WsIngressAction::Closed,
        Some(Ok(WsMessage::Text(utf8))) => {
            let bytes = utf8.as_bytes();
            if bytes.iter().all(u8::is_ascii_whitespace) {
                return WsIngressAction::Continue;
            }
            if let Some(kind) = peek_ws_control_frame_kind(bytes) {
                if kind == "ping" {
                    if socket
                        .send(WsMessage::Text(r#"{"type":"pong"}"#.into()))
                        .await
                        .is_err()
                    {
                        return WsIngressAction::Closed;
                    }
                    return WsIngressAction::Continue;
                }
                if matches!(
                    kind.as_str(),
                    "response.interrupt" | "response.cancel" | "interrupt"
                ) {
                    if !is_responses_websocket_enabled(&dp.fleet_store.routing().raw) {
                        let err = ws_error_frame(
                            403,
                            "permission_error",
                            "websocket_disabled",
                            "Responses WebSocket is disabled",
                            None,
                            None,
                            None,
                        );
                        if socket.send(WsMessage::Text(err.into())).await.is_err() {
                            return WsIngressAction::Closed;
                        }
                        return WsIngressAction::Continue;
                    }
                    let target_id = interrupt_target_response_id(bytes);
                    let should_abort = active_turn
                        && match (&target_id, active_response_id) {
                            (None, _) => true,
                            (Some(tid), Some(aid)) => tid == aid,
                            (Some(_), None) => true,
                        };
                    let ack = response_interrupt_accepted_frame(bytes).to_string();
                    if socket.send(WsMessage::Text(ack.into())).await.is_err() {
                        return WsIngressAction::Closed;
                    }
                    return if should_abort {
                        WsIngressAction::InterruptActive
                    } else {
                        WsIngressAction::Continue
                    };
                }
            }
            let body_limit = crate::config::resolve_inbound_body_limit_bytes(
                &dp.fleet_store.routing().raw,
                max_body_bytes,
            );
            if queued_bytes.saturating_add(bytes.len()) > body_limit {
                close_ws_with_code(
                    socket,
                    1009,
                    "Responses WebSocket receive buffer exceeds request body limit",
                )
                .await;
                return WsIngressAction::Closed;
            }
            if pending_queue.len() >= RESPONSES_WS_QUEUE_LIMIT {
                let err = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "websocket_queue_full",
                    "Responses WebSocket receive queue is full",
                    None,
                    None,
                    None,
                );
                let _ = socket.send(WsMessage::Text(err.into())).await;
                close_ws_with_code(socket, 1008, "Responses WebSocket receive queue is full").await;
                return WsIngressAction::Closed;
            }
            *queued_bytes = queued_bytes.saturating_add(bytes.len());
            pending_queue.push_back(bytes.to_vec());
            WsIngressAction::Continue
        }
    }
}

async fn authenticate_ws_turn(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    raw_token: &str,
) -> Result<ApiKeyAuthRecord, (u16, &'static str, &'static str, String)> {
    if raw_token.is_empty() {
        return Err((
            401,
            "authentication_error",
            "authentication_error",
            "Missing API key".to_owned(),
        ));
    }
    let api_key = match dp.auth_store.authenticate_api_key(raw_token).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err((
                401,
                "authentication_error",
                "authentication_error",
                "Invalid API key".to_owned(),
            ));
        }
        Err(e) => {
            warn!(error = %e, "AuthStore error on Responses WebSocket turn");
            return Err((
                503,
                "api_error",
                "auth_store_unavailable",
                "Auth store unavailable".to_owned(),
            ));
        }
    };
    if let Some(limiter) = rate_limiter {
        if limiter.check_authenticated(&api_key).is_err() {
            return Err((
                429,
                "rate_limit_error",
                "gateway_rate_limit",
                "Gateway rate limit exceeded. Retry later.".to_owned(),
            ));
        }
    }
    let now_ms = current_time_ms();
    match check_api_key_quota(&api_key, now_ms) {
        QuotaCheckVerdict::Allowed => {}
        QuotaCheckVerdict::StatusDisabled { status } => {
            return Err((
                403,
                "permission_error",
                "api_key_disabled",
                format!("API key status is {status}"),
            ));
        }
        QuotaCheckVerdict::Expired { expires_at } => {
            return Err((
                403,
                "permission_error",
                "api_key_expired",
                format!("API key expired at {expires_at}"),
            ));
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            return Err((
                429,
                "rate_limit_error",
                "api_key_quota_exhausted",
                format!("API key request quota exhausted ({used}/{limit})"),
            ));
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            return Err((
                429,
                "rate_limit_error",
                "quota_exhausted",
                "API key quota exhausted".to_owned(),
            ));
        }
        QuotaCheckVerdict::WindowExceeded { window, .. } => {
            return Err((
                429,
                "rate_limit_error",
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            ));
        }
    }
    let rpm_limit = api_key.effective_rpm();
    if rpm_limit > 0 {
        match dp
            .auth_store
            .check_and_incr_rpm(api_key.id.as_str(), rpm_limit, now_ms)
            .await
        {
            Ok(res) if res.allowed => {}
            Ok(res) => {
                return Err((
                    429,
                    "rate_limit_error",
                    "api_key_rate_limit",
                    format!("API key rate limit exceeded ({}/min)", res.limit),
                ));
            }
            Err(e) => {
                warn!(error = %e, "AuthStore RPM check error on Responses WebSocket turn");
                return Err((
                    503,
                    "api_error",
                    "rate_limiter_unavailable",
                    "Rate limiter unavailable".to_owned(),
                ));
            }
        }
    }
    Ok(api_key)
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

    if !is_responses_websocket_enabled(&dp.fleet_store.routing().raw) {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "websocket_disabled",
            "Responses WebSocket is disabled",
        );
    }

    let (mut parts, _body) = req.into_parts();
    let raw_token =
        extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri)).unwrap_or_default();
    if let Err(resp) = authenticate_and_check_quota(
        &dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        return resp;
    }

    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(rej) => return rej.into_response(),
    };

    let headers = parts.headers;
    let path = parts.uri.path().to_owned();
    let platforms = to_enabled_target_platforms(state.dataplane_platforms);
    let rate_limiter = state.rate_limiter.clone();
    let max_body_bytes = state.max_body_bytes;

    ws.on_upgrade(move |socket| async move {
        run_responses_ws_session(
            socket,
            dp,
            headers,
            path,
            raw_token,
            rate_limiter,
            platforms,
            max_body_bytes,
            inflight,
        )
        .await;
    })
}

#[derive(serde::Deserialize)]
struct WsControlFramePeek<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

/// Inspect only the top-level `"type"` field of an incoming Responses WS frame without
/// materializing a `serde_json::Value` DOM for large request bodies.
pub(crate) fn peek_ws_control_frame_kind(frame_bytes: &[u8]) -> Option<String> {
    let peek: WsControlFramePeek<'_> = serde_json::from_slice(frame_bytes).ok()?;
    match peek.kind.as_deref() {
        Some(k @ ("ping" | "response.interrupt" | "response.cancel" | "interrupt")) => {
            Some(k.to_owned())
        }
        _ => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "WebSocket session task owns socket, dataplane, auth token, rate limiter, limits, and inflight guard"
)]
async fn run_responses_ws_session(
    mut socket: WebSocket,
    dp: GatewayDataPlane,
    headers: http::HeaderMap,
    path: String,
    raw_token: String,
    rate_limiter: Option<GatewayRateLimiter>,
    enabled_platforms: EnabledTargetPlatforms,
    max_body_bytes: usize,
    _inflight: InflightGuard,
) {
    let client_ip = extract_client_ip(&headers);
    let device_id = extract_device_id(&headers, None);
    let mut turn_counter: u64 = 0;
    let mut pending_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut queued_bytes: usize = 0;
    let mut replay =
        WsConnectionReplay::new(RESPONSES_WS_REPLAY_MAX_ITEMS, RESPONSES_WS_REPLAY_MAX_BYTES);
    let mut connection_session_id: Option<String> = None;

    loop {
        while pending_queue.is_empty() {
            let msg = socket.recv().await;
            match handle_ws_incoming_message(
                &mut socket,
                &dp,
                msg,
                &mut pending_queue,
                &mut queued_bytes,
                max_body_bytes,
                false,
                None,
            )
            .await
            {
                WsIngressAction::Continue | WsIngressAction::InterruptActive => {}
                WsIngressAction::Closed => return,
            }
        }

        let Some(frame_bytes) = pending_queue.pop_front() else {
            continue;
        };
        queued_bytes = queued_bytes.saturating_sub(frame_bytes.len());

        let mut body_map = match decode_ws_response_create_frame(&frame_bytes) {
            Ok(m) => m,
            Err(err_val) => {
                if socket
                    .send(WsMessage::Text(err_val.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        turn_counter += 1;
        let routing_snap = dp.fleet_store.routing();
        if !is_responses_websocket_enabled(&routing_snap.raw) {
            let err_frame = ws_error_frame(
                403,
                "permission_error",
                "websocket_disabled",
                "Responses WebSocket is disabled",
                None,
                None,
                None,
            );
            if socket
                .send(WsMessage::Text(err_frame.into()))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }

        let live_key = match authenticate_ws_turn(&dp, rate_limiter.as_ref(), &raw_token).await {
            Ok(rec) => rec,
            Err((status, err_type, code, msg)) => {
                let err_frame = ws_error_frame(status, err_type, code, msg, None, None, None);
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let is_warmup = is_ws_protocol_warmup(&body_map);
        if is_warmup && codex_upstream_transport_is_http(&routing_snap.raw) {
            let err_frame = ws_error_frame(
                400,
                "invalid_request_error",
                "unsupported_prewarm",
                "generate=false warmup requires upstream WebSocket",
                None,
                None,
                None,
            );
            if socket
                .send(WsMessage::Text(err_frame.into()))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }

        let mut ws_chain_session_id = match replay.apply_to_turn(&mut body_map, is_warmup) {
            Ok(sid) => sid,
            Err(err_val) => {
                if socket
                    .send(WsMessage::Text(err_val.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let mut turn_headers = headers.clone();
        turn_headers.remove("x-request-id");
        turn_headers.remove("x-client-request-id");
        let body_sid = ws_frame_body_session_id(&body_map);
        let upgrade_sid = ws_upgrade_header_session_id(&turn_headers);
        if let (Some(bsid), Some(usid)) = (body_sid.as_deref(), upgrade_sid.as_deref()) {
            if bsid != usid {
                for &hdr_name in WS_UPGRADE_SCOPED_SESSION_HEADERS {
                    turn_headers.remove(hdr_name);
                }
            }
        }
        if ws_chain_session_id.is_none() && body_sid.is_none() && upgrade_sid.is_none() {
            let sid = connection_session_id
                .get_or_insert_with(|| resolve_request_id(&http::HeaderMap::new()).to_string())
                .clone();
            ws_chain_session_id = Some(sid);
        }
        if let Some(ref chain_sid) = ws_chain_session_id {
            if body_sid.is_none() && upgrade_sid.is_none() {
                if let Ok(hv) = HeaderValue::from_str(chain_sid) {
                    turn_headers.insert(header::HeaderName::from_static("x-session-id"), hv);
                }
            }
        }

        let turn_input_snapshot = body_map
            .get("input")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        let turn_session_fields = ws_frame_body_session_fields(&body_map);
        let turn_request_defaults = ws_extract_request_defaults(&body_map);
        let normalized_bytes = match serde_json::to_vec(&serde_json::Value::Object(body_map)) {
            Ok(b) => b,
            Err(e) => {
                let err_frame = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    e.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        // Handle `"generate": false` warmup frame (`store !== true`): synthesize bare JSON warmup
        // events and store warmup directives/items in both `PreviousResponseStore` and connection
        // `WsConnectionReplay` for Turn 2 continuation.
        if is_warmup {
            let mut parsed = match OpenAiResponsesWireParser.parse(&normalized_bytes, &turn_headers)
            {
                Ok(p) => p,
                Err(e) => {
                    let err_frame = ws_error_frame(
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        e.to_string(),
                        None,
                        None,
                        None,
                    );
                    if socket
                        .send(WsMessage::Text(err_frame.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            dp.failover
                .previous_responses()
                .expand_and_finalize(&mut parsed);
            let now_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let warmup_id = format!("resp_warmup_{now_ns:x}_{turn_counter}");
            let frames = render_ws_warmup_events(&parsed.facts.requested_model, Some(&warmup_id));
            let custom_names = parsed.effective_custom_tool_names();
            let namespaced_tools = parsed.effective_namespaced_tools();
            dp.failover.previous_responses().record_turn(
                warmup_id.clone(),
                parsed.directives,
                parsed.items,
                parsed.tools,
                parsed.passthrough.custom_tool_call_ids,
                custom_names,
                namespaced_tools,
                None,
            );
            replay.remember(
                warmup_id,
                turn_input_snapshot,
                Vec::new(),
                turn_session_fields,
                turn_request_defaults,
                ws_chain_session_id,
                true,
            );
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
            .acquire_key_and_user_concurrency(
                live_key.id.as_str(),
                live_key.max_concurrency.unwrap_or(0),
                live_key.owner_id.as_deref(),
                live_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let err_frame = ws_error_frame(
                    429,
                    "rate_limit_error",
                    "rate_limit_exceeded",
                    e.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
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
            headers: turn_headers,
            raw_body: Bytes::from(normalized_bytes),
            api_key: live_key,
            client_ip: client_ip.clone(),
            device_id: device_id.clone(),
            enabled_platforms,
        };

        let mut exec_fut = Box::pin(dp.failover.execute_unified(u_ctx));
        let mut client_closed = false;
        let mut turn_cancelled = false;
        let exec_outcome = loop {
            tokio::select! {
                biased;
                maybe_in = socket.recv() => {
                    match handle_ws_incoming_message(
                        &mut socket,
                        &dp,
                        maybe_in,
                        &mut pending_queue,
                        &mut queued_bytes,
                        max_body_bytes,
                        true,
                        None,
                    ).await {
                        WsIngressAction::Continue => {}
                        WsIngressAction::InterruptActive => {
                            turn_cancelled = true;
                            break None;
                        }
                        WsIngressAction::Closed => {
                            client_closed = true;
                            break None;
                        }
                    }
                }
                res = &mut exec_fut => {
                    break Some(res);
                }
            }
        };
        drop(exec_fut);
        if client_closed {
            drop(conc_permit);
            break;
        }
        if turn_cancelled {
            drop(conc_permit);
            if let Some(end) = WsTurnObserver::default().interrupt() {
                if socket.send(WsMessage::Text(end.into())).await.is_err() {
                    break;
                }
            }
            continue;
        }
        let Some(exec_res) = exec_outcome else {
            drop(conc_permit);
            continue;
        };

        match exec_res {
            Ok(UnifiedExecutionOutcome::Stream(mut stream_resp)) => {
                let mut line_buf = Vec::new();
                let mut observer = WsTurnObserver::default();
                let mut stream_closed = false;
                let mut stream_cancelled = false;
                let mut cancel_deadline: Option<tokio::time::Instant> = None;
                let cancel_drain_ms = dp
                    .failover
                    .config()
                    .resolve_with_routing(&dp.fleet_store.routing().raw)
                    .cancel_drain_timeout_ms;
                loop {
                    tokio::select! {
                        biased;
                        maybe_in = socket.recv() => {
                            let active_id = observer.response_id.clone();
                            match handle_ws_incoming_message(
                                &mut socket,
                                &dp,
                                maybe_in,
                                &mut pending_queue,
                                &mut queued_bytes,
                                max_body_bytes,
                                observer.terminal.is_none(),
                                active_id.as_deref(),
                            ).await {
                                WsIngressAction::Continue => {}
                                WsIngressAction::InterruptActive => {
                                    if !stream_cancelled {
                                        stream_cancelled = true;
                                        if cancel_drain_ms > 0
                                            && let Some(tok) = stream_resp.cancel_token.as_ref()
                                        {
                                            tok.cancel();
                                            // Keep reading upstream terminal frame (with real usage)
                                            // until the pump finishes or our safety ceiling expires.
                                            cancel_deadline = Some(
                                                tokio::time::Instant::now()
                                                    + std::time::Duration::from_millis(
                                                        cancel_drain_ms.saturating_add(500),
                                                    ),
                                            );
                                        } else {
                                            break;
                                        }
                                    }
                                }
                                WsIngressAction::Closed => {
                                    stream_closed = true;
                                    break;
                                }
                            }
                        }
                        () = async {
                            match cancel_deadline {
                                Some(at) => tokio::time::sleep_until(at).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            break;
                        }
                        maybe_chunk = stream_resp.body_rx.recv() => {
                            let Some(chunk) = maybe_chunk else {
                                break;
                            };
                            line_buf.extend_from_slice(&chunk);
                            while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                                let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
                                let line = String::from_utf8_lossy(&line_bytes);
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    observer.observe_frame_str(trimmed);
                                    if socket
                                        .send(WsMessage::Text(trimmed.to_owned().into()))
                                        .await
                                        .is_err()
                                    {
                                        stream_closed = true;
                                        break;
                                    }
                                    if stream_cancelled && observer.terminal.is_some() {
                                        break;
                                    }
                                }
                            }
                            if stream_closed || (stream_cancelled && observer.terminal.is_some()) {
                                break;
                            }
                        }
                    }
                }
                // Drop `stream_resp` before any further await so `body_rx` closes immediately,
                // waking `tx.closed()` in the stream pump if it has not already exited.
                drop(stream_resp);
                if !stream_closed && observer.terminal.is_none() && !line_buf.is_empty() {
                    let rem = String::from_utf8_lossy(&line_buf);
                    let trimmed = rem.trim();
                    if !trimmed.is_empty() {
                        observer.observe_frame_str(trimmed);
                        let _ = socket
                            .send(WsMessage::Text(trimmed.to_owned().into()))
                            .await;
                    }
                }
                drop(conc_permit);
                if stream_closed {
                    break;
                }
                if stream_cancelled {
                    if let Some(end) = observer.interrupt() {
                        if socket.send(WsMessage::Text(end.into())).await.is_err() {
                            break;
                        }
                    }
                }
                if observer.should_remember() {
                    if let Some(resp_id) = observer.response_id.clone() {
                        replay.remember(
                            resp_id,
                            turn_input_snapshot,
                            observer.resolved_output(),
                            turn_session_fields,
                            turn_request_defaults,
                            ws_chain_session_id,
                            false,
                        );
                    }
                }
            }
            Ok(UnifiedExecutionOutcome::Immediate(rendered)) => {
                drop(conc_permit);
                let err_frame =
                    ws_http_error_to_frame(rendered.status.as_u16(), &rendered.body).to_string();
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(GatewayError::Schedule(sched_err)) => {
                drop(conc_permit);
                let is_model_unsupported = matches!(
                    &sched_err,
                    scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                        if !explain.excluded.is_empty()
                            && explain.order.is_empty()
                            && explain
                                .excluded
                                .iter()
                                .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
                );
                let is_queue_full = matches!(
                    &sched_err,
                    scheduler_proto::ScheduleError::PoolQueueFull { .. }
                );
                let (status, err_type, code_str) = if is_model_unsupported {
                    (404u16, "invalid_request_error", "model_not_found")
                } else if is_queue_full {
                    (429u16, "overloaded_error", "pool_capacity_exhausted")
                } else {
                    let st = sched_err.http_status_code();
                    let ty = match st {
                        429 => "rate_limit_error",
                        403 => "permission_error",
                        400 | 422 => "invalid_request_error",
                        _ => "api_error",
                    };
                    (st, ty, sched_err.code().as_str())
                };
                let details = sched_err
                    .retry_after_sec()
                    .or_else(|| is_queue_full.then_some(1))
                    .map(|sec| json!({ "retry_after_sec": sec }));
                let err_frame = ws_error_frame(
                    status,
                    err_type,
                    code_str,
                    sched_err.to_string(),
                    None,
                    details,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(GatewayError::Proto(proto_err)) => {
                drop(conc_permit);
                let err_frame = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    proto_err.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(UnifiedExecutionOutcome::FallbackToNode) | Err(_) => {
                drop(conc_permit);
                let err_frame = ws_error_frame(
                    502,
                    "api_error",
                    "upstream_unavailable",
                    "Responses WebSocket upstream unavailable",
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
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

/// Standard 404 for a request no Rust handler answered while no hosted Node child runs
/// (zero-Node mode): there is nothing to forward it to.
fn zero_node_route_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "type": "not_found_error",
                "code": "not_found",
                "message": "Route not found",
            }
        })),
    )
        .into_response()
}

/// Zero-buffering streaming HTTP/1.1 reverse proxy to hosted Node `127.0.0.1:<node_port>`.
/// In zero-Node mode (`!needs_node()`) the request is still counted, then answered 404 without
/// dialing the Node address.
pub(crate) async fn proxy_http_streaming(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    state
        .route_ownership
        .observe_forward(req.method().as_str(), req.uri().path());
    if !state.route_ownership.needs_node() {
        return zero_node_route_not_found();
    }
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

    let incoming_host = req.headers().get(header::HOST).cloned().or_else(|| {
        req.uri()
            .authority()
            .and_then(|a| HeaderValue::from_str(a.as_str()).ok())
    });

    *req.uri_mut() = target_uri;
    strip_hop_by_hop_headers(req.headers_mut(), false);
    if let Some(host_val) = incoming_host.or_else(|| HeaderValue::from_str(&state.node_addr).ok()) {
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
/// In zero-Node mode (`!needs_node()`) the upgrade is counted, then refused with a 404.
async fn proxy_websocket_upgrade(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    state
        .route_ownership
        .observe_forward("WS", req.uri().path());
    if !state.route_ownership.needs_node() {
        return zero_node_route_not_found();
    }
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
    let mut has_host = false;
    for (k, v) in req.headers() {
        if k == header::HOST {
            has_host = true;
        }
        up_req_builder = up_req_builder.header(k, v);
    }
    if !has_host {
        up_req_builder = up_req_builder.header(header::HOST, state.node_addr.as_str());
    }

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

pub(crate) fn is_agent_sessions_request(method: &Method, uri: &http::Uri) -> bool {
    if *method != Method::POST {
        return false;
    }
    let raw_target = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path());
    let normalized_path = reqwest::Url::parse("http://127.0.0.1")
        .ok()
        .and_then(|base| base.join(raw_target).ok())
        .map(|u| u.path().to_owned());
    matches!(
        normalized_path.as_deref().unwrap_or_else(|| uri.path()),
        "/v1/agent/sessions" | "/agent/sessions"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_agent_sessions_request_normalizes_dot_segments_and_rejects_non_canonical_shapes() {
        for raw in [
            "/v1/agent/sessions",
            "/agent/sessions",
            "/v1/agent/sessions?foo=bar",
            "/v1/./agent/sessions",
            "/v1/foo/../agent/sessions",
            "/%2e/agent/sessions",
            "/a/%2e%2e/agent/sessions",
            "/%2e/v1/./foo/../agent/sessions?x=1",
        ] {
            let uri: http::Uri = raw.parse().unwrap();
            assert!(
                is_agent_sessions_request(&Method::POST, &uri),
                "expected {raw} to match Agent Sessions"
            );
            assert!(
                !is_agent_sessions_request(&Method::GET, &uri),
                "expected GET {raw} not to match"
            );
        }
        for raw in [
            "/v1/agent/sessions/",
            "/agent/sessions/",
            "/v1/Agent/Sessions",
            "/v1/agent/sessions/extra",
            "/v1/messages",
        ] {
            let uri: http::Uri = raw.parse().unwrap();
            assert!(
                !is_agent_sessions_request(&Method::POST, &uri),
                "expected {raw} NOT to match Agent Sessions"
            );
        }
    }

    struct NoopAgentOutcomeRecorder;

    #[async_trait::async_trait]
    impl AgentSessionOutcomeRecorder for NoopAgentOutcomeRecorder {
        async fn record_outcome(
            &self,
            _status: u16,
            _usage: Option<&AgentSessionTerminalUsage>,
            _extra: Option<&AgentSessionExtraBilling>,
            _error_code: Option<&str>,
            _error_message: Option<&str>,
            _response_capture: Option<DebugResponseCapture>,
        ) {
        }
    }

    fn boot_single_vm_engine(node_key: &str) -> Arc<SchedulerEngine> {
        let eng = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        eng.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-proxy-test"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: scheduler_proto::ConfigSnapshot {
                config_version: 1,
                pools: vec![scheduler_proto::PoolConfig {
                    id: CompactString::const_new("pool_agent"),
                    members: vec![scheduler_proto::PoolMemberConfig {
                        node_key: CompactString::from(node_key),
                        node_type: scheduler_proto::NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm1"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                nodes: vec![scheduler_proto::BackendNodeConfig {
                    node_key: CompactString::from(node_key),
                    node_type: scheduler_proto::NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm1"),
                    provider: scheduler_proto::Provider::Anthropic,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                    weight_tier: 8,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: scheduler_proto::NodeCapacityConfig {
                        max_concurrency: 4,
                        max_rpm: Some(100),
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        eng
    }

    #[tokio::test]
    async fn agent_sessions_stream_ttft_records_first_chunk_not_total_duration() {
        let node_key = "claude_vm:vm1";
        let eng = boot_single_vm_engine(node_key);
        let acq = eng
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req-agent-ttft-1"),
                origin_pool_id: CompactString::const_new("pool_agent"),
                model: CompactString::const_new("claude-sonnet-4"),
                model_family: ModelFamily::Claude,
                session_id: CompactString::const_new("s-agent-ttft-1"),
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("key-1"),
                    allowed_pool_ids: vec![CompactString::const_new("pool_agent")],
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
        let guard = LeaseGuard::with_node(
            Arc::clone(&eng),
            acq.lease_id.clone(),
            acq.selected_node.node_key.clone(),
        );
        let _ = guard.commit();

        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let inflight = handover.track_request();
        let conc_permit = ConcurrencyPermit::new("key-1", "slot-1", None);
        let started_at = Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        let producer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            tx.send(AgentSessionStreamEvent::Chunk(Bytes::from_static(
                b"data: {\"type\":\"assistant\"}\n\n",
            )))
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(140)).await;
            tx.send(AgentSessionStreamEvent::TerminalUsage(
                AgentSessionTerminalUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
            tx.send(AgentSessionStreamEvent::Chunk(Bytes::from_static(
                b"data: {\"type\":\"result\"}\n\n",
            )))
            .await
            .unwrap();
        });

        let first_event = rx.recv().await;
        let initial_first_chunk_ms =
            agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
        let body = build_agent_session_body_stream(
            rx,
            first_event,
            initial_first_chunk_ms,
            guard,
            None,
            inflight,
            conc_permit,
            NoopAgentOutcomeRecorder,
            started_at,
            None,
            200,
        );
        let collected = body.collect().await.unwrap().to_bytes();
        assert!(!collected.is_empty());
        producer.await.unwrap();

        let q = eng
            .node_quality(node_key)
            .expect("terminal usage must report node quality");
        let ttft = q
            .ttft_ms
            .expect("first chunk arrival must record a positive TTFT sample");
        assert!(
            ttft < 90.0,
            "ttft_ms ({ttft}ms) must reflect first Chunk delay (~20ms), not total stream duration (~160ms)"
        );
    }

    #[tokio::test]
    async fn agent_sessions_stream_without_chunk_does_not_fabricate_ttft_from_total_duration() {
        let node_key = "claude_vm:vm1";
        let eng = boot_single_vm_engine(node_key);
        let acq = eng
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req-agent-ttft-2"),
                origin_pool_id: CompactString::const_new("pool_agent"),
                model: CompactString::const_new("claude-sonnet-4"),
                model_family: ModelFamily::Claude,
                session_id: CompactString::const_new("s-agent-ttft-2"),
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("key-2"),
                    allowed_pool_ids: vec![CompactString::const_new("pool_agent")],
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
        let guard = LeaseGuard::with_node(
            Arc::clone(&eng),
            acq.lease_id.clone(),
            acq.selected_node.node_key.clone(),
        );
        let _ = guard.commit();

        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let inflight = handover.track_request();
        let conc_permit = ConcurrencyPermit::new("key-2", "slot-1", None);
        let started_at = Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        let producer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            tx.send(AgentSessionStreamEvent::TerminalUsage(
                AgentSessionTerminalUsage {
                    input_tokens: 10,
                    output_tokens: 0,
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
        });

        let first_event = rx.recv().await;
        let initial_first_chunk_ms =
            agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
        let body = build_agent_session_body_stream(
            rx,
            first_event,
            initial_first_chunk_ms,
            guard,
            None,
            inflight,
            conc_permit,
            NoopAgentOutcomeRecorder,
            started_at,
            None,
            200,
        );
        let _ = body.collect().await.unwrap();
        producer.await.unwrap();

        let q = eng
            .node_quality(node_key)
            .expect("terminal usage must record sample");
        assert_eq!(q.samples, 1);
        assert_eq!(
            q.ttft_ms, None,
            "stream with TerminalUsage and no prior Chunk must not fabricate TTFT from total duration"
        );
    }

    fn test_plan(frame: &'static [u8]) -> gateway_upstream::PreCommitKeepalivePlan {
        gateway_upstream::PreCommitKeepalivePlan {
            delay: std::time::Duration::from_millis(50_000),
            interval: std::time::Duration::from_millis(10_000),
            frame: Bytes::from_static(frame),
        }
    }

    async fn drain(mut rx: tokio::sync::mpsc::Receiver<Bytes>) -> Vec<Bytes> {
        let mut out = Vec::new();
        while let Some(b) = rx.recv().await {
            out.push(b);
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn pre_commit_keepalive_keeps_real_status_for_failures_before_the_delay() {
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(45_000)).await;
            429u16
        });
        match race_pre_commit_keepalive(task, test_plan(b": keepalive\n\n"), |_| {
            PreCommitTail::Bytes(Bytes::new())
        })
        .await
        {
            PreCommitRace::Early(Ok(status)) => assert_eq!(status, 429),
            _ => panic!("a failure inside the delay must stay a real HTTP status"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pre_commit_keepalive_outlives_the_55s_cap_and_streams_the_tail() {
        // Upstream first byte at 170s (> 55s silent cap, < 180s first-byte budget).
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(170_000)).await;
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}]}\n\n"
        });
        let frame = gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME;
        let started = tokio::time::Instant::now();
        let PreCommitRace::Committed(rx) = race_pre_commit_keepalive(
            task,
            test_plan(frame),
            |res: Result<&'static str, tokio::task::JoinError>| {
                PreCommitTail::Bytes(Bytes::from_static(res.unwrap().as_bytes()))
            },
        )
        .await
        else {
            panic!("past the delay the stream must be committed");
        };
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(50_000));
        let chunks = drain(rx).await;
        let (beats, tail) = chunks.split_at(chunks.len() - 1);
        // t=50s first beat, then every 10s up to 170s: 50,60,...,170 -> 13 beats max.
        assert!(beats.len() >= 12, "beats={}", beats.len());
        assert!(beats.iter().all(|b| &b[..] == frame));
        assert!(
            !beats.iter().any(|b| b.starts_with(b":")),
            "Gemini never gets SSE comments"
        );
        assert!(tail[0].starts_with(b"data: {\"candidates\""));
        assert!(started.elapsed() >= std::time::Duration::from_millis(170_000));
    }

    #[tokio::test(start_paused = true)]
    async fn pre_commit_keepalive_client_disconnect_aborts_the_unified_task() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Flag(Arc::clone(&dropped));
        let task = tokio::spawn(async move {
            let _guard = guard;
            tokio::time::sleep(std::time::Duration::from_millis(600_000)).await;
        });
        let PreCommitRace::Committed(mut rx) =
            race_pre_commit_keepalive(task, test_plan(b"event: ping\ndata: {}\n\n"), |_| {
                PreCommitTail::Bytes(Bytes::new())
            })
            .await
        else {
            panic!("expected commit");
        };
        assert!(rx.recv().await.is_some());
        drop(rx);
        tokio::time::sleep(std::time::Duration::from_millis(11_000)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "dropping the client body must abort the unified task (lease release)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pre_commit_keepalive_stream_tail_propagates_client_disconnect_immediately() {
        let (body_tx, body_rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60_000)).await;
            body_rx
        });
        let PreCommitRace::Committed(mut rx) =
            race_pre_commit_keepalive(task, test_plan(b"event: ping\ndata: {}\n\n"), |res| {
                PreCommitTail::Stream(res.unwrap())
            })
            .await
        else {
            panic!("expected commit");
        };
        // Consume initial beat, then advance past task completion so bridge enters PreCommitTail::Stream.
        assert!(rx.recv().await.is_some());
        tokio::time::advance(std::time::Duration::from_millis(15_000)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // Client disconnects while upstream body_tx is idle (no chunks being sent).
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_millis(50), body_tx.closed())
            .await
            .expect("client disconnect must close upstream body_rx immediately without waiting for next chunk");
    }

    #[test]
    fn committed_failure_is_reencoded_as_protocol_sse_error_with_original_code() {
        let rendered = write_error_as(
            WireProtocol::Anthropic,
            &CanonicalStreamError {
                code: CompactString::const_new("first_byte_timeout"),
                message: "native first byte timed out".to_owned(),
                status: 504,
                retryable: true,
                is_context_length_exceeded: false,
            },
        );
        let canonical = canonical_from_rendered(WireProtocol::Anthropic, &rendered);
        assert_eq!(canonical.status, 504);
        assert_eq!(canonical.code.as_str(), "first_byte_timeout");
        let sse = gateway_upstream::encode_pre_commit_stream_error(
            &InboundEndpointKind::AnthropicMessages,
            "",
            canonical,
        );
        let text = String::from_utf8(sse.to_vec()).unwrap();
        assert!(text.starts_with("event: error\n"), "{text}");
        // Anthropic SSE `error` events carry `type` + `message` only.
        assert!(text.contains("\"type\":\"timeout_error\""), "{text}");
        assert!(text.contains("native first byte timed out"), "{text}");

        let gem = write_error_as(
            WireProtocol::Gemini,
            &CanonicalStreamError {
                code: CompactString::const_new("gemini_quota_exhausted"),
                message: "quota".to_owned(),
                status: 429,
                retryable: true,
                is_context_length_exceeded: false,
            },
        );
        let canonical = canonical_from_rendered(WireProtocol::Gemini, &gem);
        let sse = gateway_upstream::encode_pre_commit_stream_error(
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            "",
            canonical,
        );
        let text = String::from_utf8(sse.to_vec()).unwrap();
        assert!(text.starts_with("data: {\"error\""), "{text}");
        assert!(text.contains("\"code\":429"), "{text}");
        assert!(text.contains("RESOURCE_EXHAUSTED"), "{text}");

        for kind in [
            InboundEndpointKind::OpenAiChatCompletions,
            InboundEndpointKind::OpenAiResponsesHttp,
        ] {
            let sse = gateway_upstream::encode_pre_commit_stream_error(
                &kind,
                "",
                CanonicalStreamError {
                    code: CompactString::const_new("upstream_timeout"),
                    message: "t".to_owned(),
                    status: 504,
                    retryable: true,
                    is_context_length_exceeded: false,
                },
            );
            let text = String::from_utf8(sse.to_vec()).unwrap();
            assert!(text.contains("upstream_timeout"), "{kind:?}: {text}");
            assert!(
                !text.contains("[DONE]"),
                "{kind:?}: errored stream must not end with [DONE]"
            );
        }
    }

    #[test]
    fn pre_commit_keepalive_plan_covers_streams_only_and_never_gemini_json_arrays() {
        let routing = json!({});
        let headers = http::HeaderMap::new();
        let body = br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        let plan = gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::AnthropicMessages,
            &headers,
            body,
            &routing,
            false,
        )
        .expect("anthropic stream gets keepalive");
        assert_eq!(plan.delay, std::time::Duration::from_millis(50_000));
        assert_eq!(
            &plan.frame[..],
            b"event: ping\ndata: {\"type\":\"ping\"}\n\n"
        );
        assert!(
            gateway_upstream::plan_pre_commit_keepalive(
                &InboundEndpointKind::AnthropicMessages,
                &headers,
                body,
                &routing,
                true,
            )
            .is_none(),
            "panel diagnostics keep their own deadline contract"
        );
        let non_stream = br#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        assert!(
            gateway_upstream::plan_pre_commit_keepalive(
                &InboundEndpointKind::AnthropicMessages,
                &headers,
                non_stream,
                &routing,
                false,
            )
            .is_none()
        );
        let gem_body = br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
        let sse = gateway_upstream::plan_pre_commit_keepalive(
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            &headers,
            gem_body,
            &routing,
            false,
        )
        .expect("gemini alt=sse gets the empty-candidate frame");
        assert_eq!(&sse.frame[..], gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME);
        assert!(
            gateway_upstream::plan_pre_commit_keepalive(
                &InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent".to_owned(),
                },
                &headers,
                gem_body,
                &routing,
                false,
            )
            .is_none(),
            "JSON-array Gemini streams have no legal heartbeat"
        );
        let disabled = json!({"failover": {"stream_keepalive_ms": 0}});
        assert!(
            gateway_upstream::plan_pre_commit_keepalive(
                &InboundEndpointKind::AnthropicMessages,
                &headers,
                body,
                &disabled,
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn ws_control_frame_peek_detects_control_without_dom_parse() {
        assert_eq!(
            peek_ws_control_frame_kind(br#"{"type":"ping"}"#).as_deref(),
            Some("ping")
        );
        assert_eq!(
            peek_ws_control_frame_kind(br#"{"type":"response.cancel","response_id":"r1"}"#)
                .as_deref(),
            Some("response.cancel")
        );
        assert_eq!(
            peek_ws_control_frame_kind(br#"{"type":"interrupt"}"#).as_deref(),
            Some("interrupt")
        );
        assert_eq!(
            peek_ws_control_frame_kind(
                br#"{"type":"response.create","model":"gpt-5.4","input":[{"role":"user","content":"big payload"}]}"#
            ),
            None
        );
    }

    #[test]
    fn interrupt_finishes_once_and_preserves_only_done_items() {
        let mut observer = WsTurnObserver::default();
        observer.observe_frame_str(r#"{"type":"response.created","response":{"id":"resp_1"}}"#);
        observer.observe_frame_str(r#"{"type":"response.output_item.done","item":{"id":"done"}}"#);
        observer
            .observe_frame_str(r#"{"type":"response.output_item.added","item":{"id":"partial"}}"#);
        let frame: serde_json::Value =
            serde_json::from_str(&observer.interrupt().unwrap()).unwrap();
        assert_eq!(frame["type"], "response.incomplete");
        assert_eq!(frame["response"]["id"], "resp_1");
        assert_eq!(
            frame["response"]["incomplete_details"]["reason"],
            "interrupted"
        );
        assert_eq!(frame["response"]["output"], json!([{"id":"done"}]));
        assert!(observer.should_remember());
        assert!(observer.interrupt().is_none());
        let mut finished = WsTurnObserver::default();
        finished.observe_frame_str(r#"{"type":"response.completed"}"#);
        assert!(finished.interrupt().is_none());

        // Fallback interrupt frame omits `usage` when none was observed and includes observed
        // `usage` verbatim when an earlier frame reported it (never fabricates).
        assert!(frame["response"].get("usage").is_none());
        let mut with_usage = WsTurnObserver::default();
        with_usage.observe_frame_str(
            r#"{"type":"response.in_progress","response":{"id":"resp_u","usage":{"input_tokens":50,"output_tokens":12}}}"#,
        );
        let fallback_u: serde_json::Value =
            serde_json::from_str(&with_usage.interrupt().unwrap()).unwrap();
        assert_eq!(fallback_u["response"]["usage"]["input_tokens"], 50);
        assert_eq!(fallback_u["response"]["usage"]["output_tokens"], 12);
    }

    #[test]
    fn ws_control_frame_peek_also_detects_response_interrupt() {
        assert_eq!(
            peek_ws_control_frame_kind(
                br#"{"type":"response.interrupt","previous_response_id":"resp_1","mode":"immediate"}"#
            )
            .as_deref(),
            Some("response.interrupt")
        );
        let ack = response_interrupt_accepted_frame(
            br#"{"type":"response.interrupt","previous_response_id":"resp_1","mode":"immediate"}"#,
        );
        assert_eq!(ack["type"], "response.interrupt.accepted");
        assert_eq!(ack["previous_response_id"], "resp_1");
        assert_eq!(ack["mode"], "immediate");
        assert!(ack.get("response_id").is_none());

        let ack2 = response_interrupt_accepted_frame(
            br#"{"type":"response.cancel","response_id":"resp_2"}"#,
        );
        assert_eq!(ack2["type"], "response.interrupt.accepted");
        assert_eq!(ack2["response_id"], "resp_2");
        assert!(ack2.get("previous_response_id").is_none());
    }

    #[test]
    fn ws_decode_response_create_enforces_type_stream_and_error_frame_contract() {
        let bad_json = decode_ws_response_create_frame(b"{not-json").unwrap_err();
        assert_eq!(bad_json["type"], "error");
        assert_eq!(bad_json["status"], 400);
        assert_eq!(bad_json["error"]["code"], "invalid_json");

        let non_obj = decode_ws_response_create_frame(b"[1,2,3]").unwrap_err();
        assert_eq!(non_obj["type"], "error");
        assert_eq!(non_obj["status"], 400);
        assert_eq!(non_obj["error"]["code"], "invalid_value");
        assert_eq!(non_obj["error"]["param"], "type");

        let wrong_type =
            decode_ws_response_create_frame(br#"{"type":"response.other","model":"gpt-5.4"}"#)
                .unwrap_err();
        assert_eq!(wrong_type["type"], "error");
        assert_eq!(wrong_type["status"], 400);
        assert_eq!(wrong_type["error"]["code"], "invalid_value");
        assert_eq!(wrong_type["error"]["param"], "type");

        let missing_type =
            decode_ws_response_create_frame(br#"{"model":"gpt-5.4","input":"hi"}"#).unwrap_err();
        assert_eq!(missing_type["type"], "error");
        assert_eq!(missing_type["error"]["code"], "invalid_value");

        let stream_false_flat = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","stream":false,"input":"hi"}"#,
        )
        .unwrap_err();
        assert_eq!(stream_false_flat["type"], "error");
        assert_eq!(stream_false_flat["status"], 400);
        assert_eq!(stream_false_flat["error"]["code"], "websocket_stream_false");
        assert_eq!(stream_false_flat["error"]["param"], "stream");

        let stream_false_nested = decode_ws_response_create_frame(
            br#"{"type":"response.create","response":{"model":"gpt-5.4","stream":false,"input":"hi"}}"#,
        )
        .unwrap_err();
        assert_eq!(stream_false_nested["type"], "error");
        assert_eq!(stream_false_nested["status"], 400);
        assert_eq!(
            stream_false_nested["error"]["code"],
            "websocket_stream_false"
        );
        assert_eq!(stream_false_nested["error"]["param"], "stream");

        let ok = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","input":"hello"}"#,
        )
        .unwrap();
        assert_eq!(ok.get("stream"), Some(&serde_json::Value::Bool(true)));
        assert!(ok.get("type").is_none());
    }

    #[test]
    fn ws_protocol_warmup_checks_generate_false_and_store_not_true() {
        let warmup_default = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","generate":false,"input":"hi"}"#,
        )
        .unwrap();
        assert!(is_ws_protocol_warmup(&warmup_default));

        let warmup_store_false = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","generate":false,"store":false,"input":"hi"}"#,
        )
        .unwrap();
        assert!(is_ws_protocol_warmup(&warmup_store_false));

        let not_warmup_store_true = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","generate":false,"store":true,"input":"hi"}"#,
        )
        .unwrap();
        assert!(!is_ws_protocol_warmup(&not_warmup_store_true));

        let normal = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","input":"hi"}"#,
        )
        .unwrap();
        assert!(!is_ws_protocol_warmup(&normal));
    }

    #[test]
    fn ws_compacted_history_replaces_previous_snapshot() {
        let mut replay = WsConnectionReplay::new(4, 65536);
        for kind in ["compaction", "compaction_summary"] {
            let summary = json!({"type":kind,"encrypted_content":"opaque-test"});
            replay.remember(
                "resp_c",
                json!([{"type":"message"},{"type":"compaction_trigger"}]),
                vec![summary.clone()],
                None,
                None,
                Some("chain".to_string()),
                false,
            );
            let mut body = json!({"input":[{"type":"additional_tools"},summary,{"type":"message","role":"user"}]});
            let expected = body.clone();
            let chain = replay
                .apply_to_turn(body.as_object_mut().unwrap(), false)
                .unwrap();
            assert_eq!(chain.as_deref(), Some("chain"));
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn ws_connection_replay_handles_explicit_implicit_full_history_and_eviction() {
        let mut replay = WsConnectionReplay::new(2, 1024 * 1024);
        let mut defaults = serde_json::Map::new();
        defaults.insert("instructions".to_owned(), json!("Rule 1"));
        defaults.insert(
            "tools".to_owned(),
            json!([{"type":"function","name":"read_file","parameters":{"type":"object"}}]),
        );
        defaults.insert("tool_choice".to_owned(), json!("auto"));
        defaults.insert("parallel_tool_calls".to_owned(), json!(true));
        let mut sf = serde_json::Map::new();
        sf.insert("session_id".to_owned(), json!("sess_conn_1"));

        replay.remember(
            "resp_1",
            json!("Hello"),
            vec![json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hi!"}]})],
            Some(sf.clone()),
            Some(defaults.clone()),
            Some("chain_1".to_owned()),
            false,
        );

        // 1. Implicit multi-turn WITHOUT `previous_response_id` auto-chains Turn 1 + output + defaults
        let mut turn2_implicit = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","input":"Follow up"}"#,
        )
        .unwrap();
        let chain_sid = replay.apply_to_turn(&mut turn2_implicit, false).unwrap();
        assert_eq!(chain_sid.as_deref(), Some("chain_1"));
        assert_eq!(turn2_implicit["instructions"], "Rule 1");
        assert_eq!(turn2_implicit["tools"], defaults["tools"]);
        assert_eq!(turn2_implicit["tool_choice"], "auto");
        assert_eq!(turn2_implicit["parallel_tool_calls"], json!(true));
        assert_eq!(turn2_implicit["session_id"], "sess_conn_1");
        let items = turn2_implicit["input"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["content"], "Hello");
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[2]["content"], "Follow up");

        // 1b. Explicit `previous_response_id` to a completed turn keeps tools config, NOT instructions
        let mut turn2_explicit_completed = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_1","input":"Follow up"}"#,
        )
        .unwrap();
        let explicit_sid = replay
            .apply_to_turn(&mut turn2_explicit_completed, false)
            .unwrap();
        assert_eq!(explicit_sid.as_deref(), Some("chain_1"));
        assert!(turn2_explicit_completed.get("instructions").is_none());
        assert_eq!(turn2_explicit_completed["tools"], defaults["tools"]);
        assert_eq!(turn2_explicit_completed["tool_choice"], "auto");
        assert_eq!(turn2_explicit_completed["parallel_tool_calls"], json!(true));
        assert_eq!(
            turn2_explicit_completed["input"].as_array().unwrap().len(),
            3
        );

        // 2. Full-history resend WITHOUT `previous_response_id` is NOT duplicated
        let mut full_resend = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","input":[{"type":"message","role":"user","content":"Hello"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hi!"}]},{"type":"message","role":"user","content":"Next"}]}"#,
        )
        .unwrap();
        replay.apply_to_turn(&mut full_resend, false).unwrap();
        assert_eq!(full_resend["input"].as_array().unwrap().len(), 3);

        // 3. Explicit unknown `previous_response_id` returns 400 `previous_response_not_found`
        let mut bad_prev = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_other_conn","input":"x"}"#,
        )
        .unwrap();
        let err = replay.apply_to_turn(&mut bad_prev, false).unwrap_err();
        assert_eq!(err["type"], "error");
        assert_eq!(err["status"], 400);
        assert_eq!(err["error"]["code"], "previous_response_not_found");

        // 4. Warmup snapshot with explicit `previous_response_id` inherits instructions unless explicitly cleared/overridden
        replay.remember(
            "resp_warmup_1",
            json!([{"type":"message","role":"developer","content":"Dev rule"}]),
            Vec::new(),
            Some(sf),
            Some(defaults.clone()),
            Some("chain_w".to_owned()),
            true,
        );
        let mut after_warmup_omit = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_warmup_1","input":"Start"}"#,
        )
        .unwrap();
        replay.apply_to_turn(&mut after_warmup_omit, false).unwrap();
        assert_eq!(after_warmup_omit["instructions"], "Rule 1");
        assert_eq!(after_warmup_omit["tools"], defaults["tools"]);
        assert_eq!(after_warmup_omit["input"].as_array().unwrap().len(), 2);

        let mut after_warmup_cleared = decode_ws_response_create_frame(
            br#"{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_warmup_1","instructions":"","input":"Start"}"#,
        )
        .unwrap();
        replay
            .apply_to_turn(&mut after_warmup_cleared, false)
            .unwrap();
        assert_eq!(after_warmup_cleared["instructions"], "");
        assert_eq!(after_warmup_cleared["tools"], defaults["tools"]);

        // 5. FIFO eviction when exceeding max_items (2)
        replay.remember("resp_2", json!("Two"), vec![], None, None, None, false);
        replay.remember("resp_3", json!("Three"), vec![], None, None, None, false);
        assert!(replay.resolve_explicit("resp_1").is_err());
        assert!(replay.resolve_explicit("resp_warmup_1").is_err());
        assert!(replay.resolve_explicit("resp_2").is_ok());
        assert!(replay.resolve_explicit("resp_3").is_ok());
    }

    #[test]
    fn ws_http_error_to_frame_formats_node_error_envelope() {
        let frame = ws_http_error_to_frame(
            429,
            br#"{"error":{"type":"rate_limit_error","code":"quota_exhausted","message":"over quota","param":"key","details":{"retry_after_sec":5}}}"#,
        );
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["status"], 429);
        assert_eq!(frame["error"]["type"], "rate_limit_error");
        assert_eq!(frame["error"]["code"], "quota_exhausted");
        assert_eq!(frame["error"]["param"], "key");
        assert_eq!(frame["error"]["details"]["retry_after_sec"], 5);

        let fallback = ws_http_error_to_frame(502, b"plain upstream error");
        assert_eq!(fallback["type"], "error");
        assert_eq!(fallback["status"], 502);
        assert_eq!(fallback["error"]["code"], "upstream_error");
    }

    #[test]
    fn agent_session_extra_billing_extracts_cache_ttl_speed_tier_and_web_search() {
        let inbound = json!({
            "model": "claude-sonnet-4-6",
            "cache_ttl": "1h",
            "speed": "fast",
            "service_tier": "priority"
        });
        let from_in = AgentSessionExtraBilling::from_inbound_json(&inbound);
        assert_eq!(from_in.cache_ttl, Some(gateway_proto::CacheTtl::OneHour));
        assert_eq!(from_in.speed.as_deref(), Some("fast"));
        assert_eq!(from_in.service_tier.as_deref(), Some("priority"));
        assert_eq!(from_in.upstream_service_tier, None);

        let mut observer = AgentSessionExtraBillingObserver::default();
        let ndjson = concat!(
            "{\"type\":\"assistant\",\"message\":{\"usage\":{\"cache_creation\":{\"ephemeral_5m_input_tokens\":200,\"ephemeral_1h_input_tokens\":800},\"service_tier\":\"standard\"}}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"usage\":{\"cache_ttl\":\"1h\",\"server_tool_use\":{\"web_search_requests\":3}}}\n"
        );
        for chunk in ndjson.as_bytes().chunks(29) {
            observer.observe_bytes(chunk);
        }
        observer.finish();
        assert_eq!(observer.extra.cache_creation_5m_tokens, 200);
        assert_eq!(observer.extra.cache_creation_1h_tokens, 800);
        assert_eq!(
            observer.extra.cache_ttl,
            Some(gateway_proto::CacheTtl::OneHour)
        );
        assert_eq!(observer.extra.web_search_requests, 3);
        assert_eq!(
            observer.extra.upstream_service_tier.as_deref(),
            Some("standard")
        );
    }

    #[tokio::test]
    async fn agent_session_billing_ctx_passes_extra_fields_and_writes_none_when_unpriced() {
        use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
        use gateway_store::{
            ApiEndpointRecord, ConcurrencyPermit, DrainStats, FleetSnapshotStore, InflightMeta,
            RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError, VmRuntimeRecord,
        };
        use gateway_upstream::{ApiDirectClient, CragUdsClient, FailoverRunner};
        use std::path::Path;
        use std::sync::Mutex;

        struct StubFleet;
        impl FleetSnapshotStore for StubFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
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

        struct AllowLicense;
        impl CragLicenseVerifier for AllowLicense {
            fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
                CragLicenseVerdict::Allowed
            }
        }

        #[derive(Default)]
        struct TestAuth {
            deltas: Mutex<Vec<BillingDelta>>,
        }
        #[async_trait::async_trait]
        impl AuthStore for TestAuth {
            async fn authenticate_api_key(
                &self,
                _: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
                Ok(None)
            }
            async fn acquire_concurrency(
                &self,
                key_id: &str,
                _: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                Ok(ConcurrencyPermit::new(key_id, "slot", None))
            }
            async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
                self.deltas.lock().unwrap().push(delta);
                Ok(())
            }
        }

        #[derive(Default)]
        struct TestSink {
            rows: Mutex<Vec<UsageLogRow>>,
        }
        #[async_trait::async_trait]
        impl LogSink for TestSink {
            fn enqueue_usage(&self, row: UsageLogRow) {
                self.rows.lock().unwrap().push(row);
            }
            fn enqueue_attempt(&self, _: RequestAttemptRow) {}
            fn enqueue_debug(&self, _: RequestDebugRow) {}
            fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
            fn clear_inflight(&self, _: &str) {}
            async fn drain(&self, _: std::time::Duration) -> Result<DrainStats, StoreError> {
                Ok(DrainStats::default())
            }
        }

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let auth = Arc::new(TestAuth::default());
        let auth_dyn: Arc<dyn AuthStore> = auth.clone();
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet);
        let sink = Arc::new(TestSink::default());
        let sink_dyn: Arc<dyn LogSink> = sink.clone();
        let crag = Arc::new(CragUdsClient::new(
            std::env::temp_dir(),
            fleet.clone(),
            Arc::new(AllowLicense),
        ));
        let failover = Arc::new(FailoverRunner::new(
            engine.clone(),
            auth_dyn.clone(),
            fleet.clone(),
            sink_dyn.clone(),
            Arc::new(NoopPreDispatchGate),
            crag.clone(),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine,
            auth_store: auth_dyn,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink: sink_dyn,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };

        // 1. Known model with 1h cache creation + web_search_requests + upstream service_tier.
        let ctx_priced = AgentSessionBillingCtx {
            dp: dp.clone(),
            request_id: CompactString::const_new("req-agent-priced"),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("key-agent-1"),
                rate_multiplier: 1.0,
                ..Default::default()
            },
            requested_model: "claude-sonnet-4-6".to_owned(),
            public_session_id: "pub-1".to_owned(),
            kernel_session_id: "kern-1".to_owned(),
            vm_id: "vm-agent-1".to_owned(),
            account_id: Some("acct-1".to_owned()),
            stream: true,
            client_ip: None,
            user_agent: None,
            inbound_body: json!({ "model": "claude-sonnet-4-6", "cache_ttl": "1h" }),
            inbound_headers: http::HeaderMap::new(),
            outbound_body: None,
            log_cfg: ResolvedRequestLog::default(),
            started_at: Instant::now(),
        };
        let usage_priced = AgentSessionTerminalUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 2_000,
            cache_creation_tokens: 1_000_000,
            model: Some("claude-sonnet-4-6".to_owned()),
            official_cost_usd: None,
            is_error: false,
            session_id: None,
            subtype: Some("success".to_owned()),
        };
        let extra_priced = AgentSessionExtraBilling {
            cache_creation_5m_tokens: 0,
            cache_creation_1h_tokens: 1_000_000,
            cache_ttl: Some(gateway_proto::CacheTtl::OneHour),
            speed: None,
            service_tier: Some("standard".to_owned()),
            upstream_service_tier: Some("standard".to_owned()),
            web_search_requests: 2,
        };
        ctx_priced
            .record_outcome(
                200,
                Some(&usage_priced),
                Some(&extra_priced),
                None,
                None,
                None,
            )
            .await;

        // 2. Unknown/unpriced model without official_cost_usd -> cost columns must be None, NOT Some(0.0).
        let ctx_unpriced = AgentSessionBillingCtx {
            dp,
            request_id: CompactString::const_new("req-agent-unpriced"),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("key-agent-1"),
                rate_multiplier: 1.0,
                ..Default::default()
            },
            requested_model: "unknown-agent-model-999".to_owned(),
            public_session_id: "pub-2".to_owned(),
            kernel_session_id: "kern-2".to_owned(),
            vm_id: "vm-agent-1".to_owned(),
            account_id: Some("acct-1".to_owned()),
            stream: false,
            client_ip: None,
            user_agent: None,
            inbound_body: json!({ "model": "unknown-agent-model-999" }),
            inbound_headers: http::HeaderMap::new(),
            outbound_body: None,
            log_cfg: ResolvedRequestLog::default(),
            started_at: Instant::now(),
        };
        let usage_unpriced = AgentSessionTerminalUsage {
            input_tokens: 500,
            output_tokens: 100,
            model: Some("unknown-agent-model-999".to_owned()),
            ..Default::default()
        };
        ctx_unpriced
            .record_outcome(200, Some(&usage_unpriced), None, None, None, None)
            .await;

        let rows = sink.rows.lock().unwrap();
        assert_eq!(rows.len(), 2);

        let r0 = &rows[0];
        assert_eq!(r0.cache_creation_1h_tokens, 1_000_000);
        assert_eq!(r0.cache_creation_5m_tokens, 0);
        assert_eq!(r0.web_search_requests, 2);
        assert!(r0.web_search_cost.unwrap_or(0.0) > 0.0);
        // 1M tokens of 1h cache creation on claude-sonnet-4-6 ($3 base * 2.0 = $6.0, vs 5m $3.75).
        assert!(r0.cache_creation_cost.unwrap_or(0.0) > 5.5);
        assert!(r0.total_cost.is_some());
        assert!(r0.actual_cost.is_some());
        assert_eq!(r0.upstream_service_tier.as_deref(), Some("standard"));

        let r1 = &rows[1];
        assert_eq!(r1.input_cost, None);
        assert_eq!(r1.output_cost, None);
        assert_eq!(r1.cache_read_cost, None);
        assert_eq!(r1.cache_creation_cost, None);
        assert_eq!(r1.web_search_cost, None);
        assert_eq!(r1.total_cost, None);
        assert_eq!(r1.actual_cost, None);
        assert_eq!(r1.pricing_model.as_deref(), Some("unpriced"));
    }
}
