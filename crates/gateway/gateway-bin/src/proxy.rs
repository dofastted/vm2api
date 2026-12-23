use crate::config::{DataplaneMode, DataplanePlatforms, GatewayConfig};
use crate::control_plane::ControlPlaneRuntime;
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::route_manifest::RouteOwnership;
use crate::telemetry::{is_telemetry_path, telemetry_intercept_response};
use crate::wiring::{GatewayStatsCollector, SpecReloadCoordinator};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use gateway_ir::WireProtocol;
use gateway_risk::PreDispatchGate;
use gateway_store::{AuthStore, FleetSnapshotStore, LogSink, SidebandObservabilitySink};
use gateway_upstream::{
    AgentSessionClient, ClusterDirectDialer, EnabledTargetPlatforms, FailoverRunner,
    InboundEndpointKind, PriceCatalog,
};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use scheduler_core::SchedulerEngine;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod agent_sessions;
mod agent_sessions_billing;
mod auth_quota;
mod image_key;
mod internal_meta;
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
pub(crate) use image_key::{
    KeyOperation, authorize_key_operation, contains_forbidden, image_forbidden,
};
pub(crate) use internal_meta::is_internal_token_authorized;
use internal_meta::{
    handle_healthz, handle_internal_gateway_restoring, handle_internal_gateway_routes,
    handle_internal_gateway_stats, handle_internal_spec_reload, handle_leader_health,
    handle_v1_meta, reject_overloaded, restore_in_progress_429_response,
};
pub(crate) use node_proxy::{is_agent_sessions_request, proxy_http_streaming};
use node_proxy::{is_websocket_upgrade, proxy_websocket_upgrade};
pub use unified_http::resolve_request_id;
pub(crate) use unified_http::{
    IngressIdentity, body_read_error_response, handle_unified_http, localized_error_response,
    mark_node_proxied, rendered_to_axum_response, stamp_dataplane_response,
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

#[derive(Clone, Copy)]
struct IngressStart(std::time::Instant, tokio::time::Instant);

#[derive(Clone, Copy, Default)]
struct CredentialTiming {
    checked_us: u64,
    lookup_us: u64,
    presented: usize,
    lookups: usize,
}

async fn handle_gateway_request(
    State(state): State<GatewayHttpState>,
    mut req: Request,
) -> Response {
    // Classify the original request before any rewrites, upgrades or forwarding decisions.
    if let Some(info) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<crate::image_transport::GatewayConnection>>()
    {
        let peer = info.0.peer;
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
    }
    req.extensions_mut().insert(IngressStart(
        std::time::Instant::now(),
        tokio::time::Instant::now(),
    ));
    let operation = KeyOperation::classify(&req);
    let clock = tracing::enabled!(target: "gateway_dispatch::http", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    let mut timing = CredentialTiming::default();
    let image_key = match image_key::check_credentials(
        &state,
        req.headers(),
        req.uri(),
        operation,
        clock.map(|_| &mut timing),
    )
    .await
    {
        Ok(Some(key)) if key.key_mode == gateway_store::KeyMode::ImageOnly => Some(key),
        Ok(Some(key)) => {
            req.extensions_mut().insert(key);
            None
        }
        Ok(None) => None,
        Err(resp) => return resp,
    };
    if let Some(start) = clock {
        timing.checked_us = start.elapsed().as_micros() as u64;
        req.extensions_mut().insert(timing);
    }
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

    if let Some(key) = image_key {
        return image_key::dispatch(&state, req, key, operation).await;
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
        if cp.owns_extension_path(&path)
            || state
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
                    if wire_proto == WireProtocol::Gemini
                        && dp.fleet_store.scope_overlay().is_some_and(|o| {
                            o.delegate_to_node(scheduler_proto::ModelFamily::Gemini)
                        })
                    {
                        return proxy_http_streaming(&state, req, inflight).await;
                    }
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

    // 5d3. Codex Kernel ABI 2 native `/v1/files`, `/v1/realtime/calls*` and
    //      `/v1/openai/backend-api/{files,ps/mcp}` video routes (Rust-only).
    if method == Method::POST {
        if crate::cp_routes::inference_extra::is_codex_files_path(&path) {
            return crate::cp_routes::inference_extra::handle_codex_files_upload(
                &state, req, inflight,
            )
            .await;
        }
        if let Some(route) = crate::cp_routes::codex_video::parse_codex_video_path(&path) {
            return crate::cp_routes::codex_video::handle_codex_video(&state, route, req, inflight)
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
