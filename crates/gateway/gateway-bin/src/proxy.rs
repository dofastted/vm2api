use crate::config::{DataplaneMode, DataplanePlatforms, GatewayConfig};
use crate::control_plane::ControlPlaneRuntime;
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::{GatewayRole, HandoverCoordinator, InflightGuard};
use crate::route_manifest::RouteOwnership;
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
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::error_localize::write_error_as;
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
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use scheduler_core::SchedulerEngine;
use scheduler_daemon::auth::{INTERNAL_TOKEN_HEADER, constant_time_token_eq};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, ErrorClass, FailureReport, ModelFamily, NodeKey, PoolBindingMode,
    ReleaseOutcome,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::warn;

mod agent_sessions;
mod agent_sessions_billing;
mod auth_quota;
mod node_proxy;
mod unified_http;
mod ws_codec;
mod ws_session;

use agent_sessions::handle_agent_sessions_http;
pub use auth_quota::{GatewayRateLimiter, resolve_origin_pool_id};
pub(crate) use auth_quota::{
    acquire_key_and_user_conc_or_429, authenticate_and_check_quota,
    authenticate_and_gate_quota_bounded, authenticate_and_peek_quota, current_time_ms,
    extract_api_key_token_with_uri, extract_client_ip, extract_device_id,
    flatten_headers_lowercase, is_model_allowed_by_key, rollback_rpm_bounded,
};
pub(crate) use node_proxy::{is_agent_sessions_request, proxy_http_streaming};
use node_proxy::{is_websocket_upgrade, proxy_websocket_upgrade};
pub use unified_http::resolve_request_id;
pub(crate) use unified_http::{
    handle_unified_http, localized_error_response, mark_node_proxied, rendered_to_axum_response,
    stamp_dataplane_response,
};
use ws_session::handle_responses_websocket;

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

#[cfg(test)]
mod tests;
