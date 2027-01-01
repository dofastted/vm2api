//! Native Rust HTTP routes for Google AI Plan (`pi` protocol / Google Interactions):
//!
//! 1. **Standalone Public Access Point** (API-key authenticated):
//!    - `GET  /v1/google-ai-plan/{models,v1/models,v1beta/models}` (+ single-model `GET`)
//!    - `POST /v1/google-ai-plan/{v1beta/,}interactions:createPerUserQuota`
//!    - `POST /v1beta/interactions:createPerUserQuota`
//!
//!    Anthropic/OpenAI Chat/OpenAI Responses/Gemini inference routes under `/v1/google-ai-plan/*`
//!    dispatch directly through `handle_unified_http` in `proxy.rs` with `GoogleAiPlanOnly`.
//!
//! 2. **Native Rust Panel Management APIs** (Admin Panel Session / Master Key authenticated):
//!    - `GET  /api/panel/gemini/google-ai-plan/status`
//!    - `GET|PUT /api/panel/gemini/google-ai-plan/config`
//!    - `GET|POST /api/panel/gemini/google-ai-plan/environments`
//!    - `DELETE /api/panel/gemini/google-ai-plan/environments/:id`
//!    - `PATCH /api/panel/gemini/google-ai-plan/environments/:id/transport`
//!    - `POST /api/panel/gemini/google-ai-plan/environments/:id/oauth/{start,complete,refresh}`
//!    - `GET|DELETE /api/panel/gemini/google-ai-plan/environments/:id/oauth{/status,}`
//!    - `POST /api/panel/gemini/google-ai-plan/environments/:id/{probe,test-chat}`

mod prompt_mask;

use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, IngressIdentity, acquire_key_and_user_conc_or_429,
    authenticate_and_gate_quota_bounded, authenticate_and_peek_quota, current_time_ms,
    extract_client_ip, extract_device_id, is_internal_token_authorized, is_model_allowed_by_key,
    localized_error_response, rollback_rpm_bounded,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::stream;
use gateway_ir::WireProtocol;
use gateway_platform::google_interactions::{
    GOOGLE_AI_PLAN_MODELS, GoogleAiPlanConfig, GoogleAiPlanTransportMode,
    GoogleInteractionsErrorKind, NativeInteractionsRequest, classify_google_interactions_error,
    prepare_native_interactions_request, resolve_google_ai_plan_model,
};
use gateway_store::{ApiKeyAuthRecord, BillingDelta, NO_ELIGIBLE_NODE_SENTINEL, UsageLogRow};
use gateway_upstream::{
    GOOGLE_AI_PLAN_UNCERTAIN, GOOGLE_AI_PLAN_UNCERTAIN_MESSAGE, GeminiTransportOverride,
    GoogleAiPlanClient, GoogleAiPlanOAuthError, GoogleAiPlanSubmission, LeaseGuard,
    PricingChannelContext, StandaloneGoogleAiPlanEnv, UnifiedPricingInput, api_key_kind_for_log,
    emit_sideband_observability, format_utc_rfc3339_ms, group_id_for_log,
    resolve_gemini_transport_override, should_force_sync_flush, summarize_schedule_error,
};
use scheduler_core::snapshot::IndexedSnapshot;
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, ErrorClass, FailureReport, ModelFamily,
    NodeKey, NodeType, PoolBindingMode, PoolConfig, ProviderScope, ReleaseOutcome,
};
use serde_json::{Map, Value, json};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use vm2_panel::routing::config::{ROUTING_FILE_WRITE_LOCK, read_routing_for_update};

const MAX_PANEL_BODY_BYTES: usize = 2 * 1024 * 1024;

/// True when `path` belongs to the standalone `/v1/google-ai-plan/*` (or `/google-ai-plan/*`) prefix.
pub fn is_standalone_google_ai_plan_path(path: &str) -> bool {
    path == "/v1/google-ai-plan"
        || path.starts_with("/v1/google-ai-plan/")
        || path == "/google-ai-plan"
        || path.starts_with("/google-ai-plan/")
}

/// True when a request explicitly targets Google AI Plan via standalone path prefix OR
/// `x-vm2api-gemini-transport: google_ai_plan` header.
pub fn is_explicit_google_ai_plan_request(path: &str, headers: &HeaderMap) -> bool {
    is_standalone_google_ai_plan_path(path)
        || resolve_gemini_transport_override(path, headers)
            == Some(GeminiTransportOverride::GoogleAiPlanOnly)
}

/// Strips `/v1/google-ai-plan` or `/google-ai-plan` prefix if present, returning the inner route path.
pub fn strip_standalone_google_ai_plan_prefix(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/google-ai-plan")
        .or_else(|| path.strip_prefix("/google-ai-plan"))
}

/// True when `path` is a direct `pi` / Google Interactions `:createPerUserQuota` endpoint.
pub fn is_native_interactions_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/google-ai-plan/v1beta/interactions:createPerUserQuota"
            | "/v1/google-ai-plan/interactions:createPerUserQuota"
            | "/google-ai-plan/v1beta/interactions:createPerUserQuota"
            | "/google-ai-plan/interactions:createPerUserQuota"
            | "/v1beta/interactions:createPerUserQuota"
    )
}

/// Parses standalone Google AI Plan model catalog `GET` routes.
pub fn parse_standalone_models_route(path: &str) -> Option<(bool, Option<String>)> {
    let inner = strip_standalone_google_ai_plan_prefix(path)?;
    match inner {
        "/models" | "/v1/models" => Some((false, None)),
        "/v1beta/models" => Some((true, None)),
        _ => {
            if let Some(rest) = inner.strip_prefix("/v1beta/models/") {
                let id = rest.trim_matches('/');
                if !id.is_empty() && !id.contains(':') {
                    return Some((true, Some(id.to_owned())));
                }
            }
            if let Some(rest) = inner
                .strip_prefix("/v1/models/")
                .or_else(|| inner.strip_prefix("/models/"))
            {
                let id = rest.trim_matches('/');
                if !id.is_empty() && !id.contains(':') {
                    return Some((false, Some(id.to_owned())));
                }
            }
            None
        }
    }
}

struct GoogleAiPlanKeyAccess {
    resource_routes: Vec<scheduler_proto::ResourceRoute>,
    origin_pool_id: CompactString,
    pool_binding_mode: PoolBindingMode,
    default_pool_id: Option<CompactString>,
    allowed_pool_ids: Vec<CompactString>,
    allowed_node_keys: Vec<NodeKey>,
    bound_pool_id: Option<CompactString>,
}

fn is_builtin_google_ai_plan_virtual_pool(pool_id: &str) -> bool {
    matches!(pool_id, "__virtual_gemini__" | "__virtual_all__")
}

/// Builds an actionable 503 explanation when a `strict_pool` API key hits `PoolExhausted` on an
/// explicit Google AI Plan route (`/v1/google-ai-plan/*` or `x-vm2api-gemini-transport: google_ai_plan`)
/// while none of the evaluated custom pools has a ready enabled CRAGGemini Google AI Plan member
/// and ready standalone Google AI Plan accounts exist in the built-in virtual pools.
///
/// Returns `None` outside this exact condition so status codes, error codes, and all other
/// `pool_exhausted` / non-`strict_pool` / non-`google-ai-plan` messages remain unchanged.
pub(crate) fn strict_pool_google_ai_plan_exhausted_hint(
    dp: &GatewayDataPlane,
    pool_binding_mode: PoolBindingMode,
    sched_err: &scheduler_proto::ScheduleError,
) -> Option<String> {
    if pool_binding_mode != PoolBindingMode::StrictPool {
        return None;
    }
    let scheduler_proto::ScheduleError::PoolExhausted { explain, .. } = sched_err else {
        return None;
    };
    if explain.concurrency_only_exhausted {
        return None;
    }

    let mut evaluated_pools: Vec<&str> = Vec::new();
    for pid in std::iter::once(explain.origin_pool_id.as_str())
        .chain(std::iter::once(explain.resolved_pool_id.as_str()))
        .chain(explain.fallback_chain.iter().map(|p| p.as_str()))
    {
        if !pid.is_empty() && !evaluated_pools.contains(&pid) {
            evaluated_pools.push(pid);
        }
    }
    let primary_pool_id = *evaluated_pools.first()?;
    if evaluated_pools
        .iter()
        .any(|pid| is_builtin_google_ai_plan_virtual_pool(pid))
    {
        return None;
    }

    let gap_store = dp.failover.google_ai_plan_client()?.store();
    let ready_standalone_count = gap_store
        .list_standalone_envs()
        .into_iter()
        .filter(|env| env.schedulable && gap_store.is_account_ready(&env.id))
        .count();
    if ready_standalone_count == 0 {
        return None;
    }

    let snap = dp.engine.config_snapshot();
    let any_pool_has_ready_gap_member = evaluated_pools.iter().any(|pid| {
        snap.get_pool(pid).is_some_and(|pool| {
            pool.members.iter().any(|m| {
                m.enabled
                    && m.node_type == NodeType::GeminiEnv
                    && gap_store.is_account_ready(m.node_id.as_str())
                    && snap
                        .get_node(m.node_key.as_str())
                        .is_some_and(|n| n.enabled)
            })
        })
    });
    if any_pool_has_ready_gap_member {
        return None;
    }

    Some(format!(
        "no eligible available node in pool '{primary_pool_id}': no enabled CRAGGemini member has ready Google AI Plan OAuth. Standalone Google AI Plan accounts ({ready_standalone_count} ready) are currently scheduled only in built-in virtual pools (__virtual_gemini__ / __virtual_all__) and cannot join custom pools under strict_pool; switch this API key to legacy_scope or bind Google AI Plan OAuth on a CRAGGemini account in pool '{primary_pool_id}'."
    ))
}

fn pool_allows_gemini(pool: &PoolConfig) -> bool {
    matches!(
        pool.provider_scope,
        ProviderScope::Google | ProviderScope::Mixed
    ) || pool
        .members
        .iter()
        .any(|m| m.enabled && m.node_type == NodeType::GeminiEnv)
}

/// Fail-closed authorization for standalone Google AI Plan routes (`/v1/google-ai-plan/*`,
/// `/v1beta/interactions:createPerUserQuota`), matching `unified.rs` / `p2_routes.rs`:
/// - Enforces pool binding + Gemini pool compatibility when pool-bound or `x-vm2api-pool` is set.
/// - Rejects unbound non-master keys whose `group_type` disallows Gemini (`anthropic`/`openai`)
///   or whose `category == "api"`.
/// - Populates `allowed_node_keys` from `api_key.constrained_gemini_env_pins()`, inserting
///   `NO_ELIGIBLE_NODE_SENTINEL` when constrained to an empty set so it never widens to all nodes.
fn authorize_google_ai_plan_key(
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    snap: &IndexedSnapshot,
) -> Result<GoogleAiPlanKeyAccess, (u16, &'static str, String)> {
    if !api_key.is_master_session() && api_key.effective_category() == "api" {
        return Err((
            403,
            "gemini_key_required",
            "API-only key is not authorized for Google AI Plan OAuth access point".to_owned(),
        ));
    }

    let default_virtual = CompactString::const_new("__virtual_gemini__");
    let requested_pool_hdr = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if api_key.has_resource_scope() {
        let routes = api_key.resource_routes(
            &snap.raw,
            requested_pool_hdr,
            Some(ModelFamily::Gemini),
            true,
        );
        if routes.is_empty() {
            return Err((
                403,
                "pool_forbidden",
                "No authorized Gemini accounts".into(),
            ));
        }
        let (origin_pool_id, scope) =
            api_key.resource_scheduler_scope(routes, ApiKeyScope::default());
        return Ok(GoogleAiPlanKeyAccess {
            resource_routes: scope.resource_routes,
            origin_pool_id,
            pool_binding_mode: scope.pool_binding_mode,
            default_pool_id: scope.default_pool_id,
            allowed_pool_ids: scope.allowed_pool_ids,
            allowed_node_keys: scope.allowed_node_keys,
            bound_pool_id: None,
        });
    }
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&default_virtual);
    let is_pool_bound = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
        || !allowed_pool_ids.is_empty()
        || api_key.has_pool_binding();

    if let Some(req_pid) = requested_pool_hdr {
        if is_pool_bound
            && !allowed_pool_ids.iter().any(|p| p.as_str() == req_pid)
            && default_pool_id.as_deref() != Some(req_pid)
        {
            return Err((
                403,
                "pool_forbidden",
                format!("API key cannot access pool '{req_pid}'"),
            ));
        }
    }

    let explicit_pool = api_key.resolve_requested_pool_id(requested_pool_hdr);
    if is_pool_bound || explicit_pool.is_some() {
        let Some(pid) = explicit_pool.or_else(|| default_pool_id.clone()) else {
            return Err((
                403,
                "pool_unavailable",
                "API key has strict pool binding with no allowed Gemini pool".to_owned(),
            ));
        };
        let Some(pool) = snap.get_pool(pid.as_str()) else {
            return Err((
                403,
                "pool_unavailable",
                format!("Pool '{pid}' is not configured"),
            ));
        };
        if !pool.enabled {
            return Err((403, "pool_disabled", format!("Pool '{pid}' is disabled")));
        }
        if !pool_allows_gemini(pool) {
            return Err((
                403,
                "gemini_key_required",
                format!("Pool '{pid}' does not provide Gemini / Google AI Plan access"),
            ));
        }
        return Ok(GoogleAiPlanKeyAccess {
            resource_routes: Vec::new(),
            origin_pool_id: pid.clone(),
            pool_binding_mode,
            default_pool_id,
            allowed_pool_ids,
            allowed_node_keys: Vec::new(),
            bound_pool_id: Some(pid),
        });
    }

    if !api_key.is_master_session() && !matches!(api_key.effective_group_type(), "gemini" | "all") {
        return Err((
            403,
            "gemini_key_required",
            "This endpoint requires a Gemini or all-access API key.".to_owned(),
        ));
    }

    let allowed_node_keys = match api_key.constrained_gemini_env_pins() {
        None => Vec::new(),
        Some(envs) => {
            let mut keys: Vec<NodeKey> = envs
                .into_iter()
                .map(|env_id| {
                    if env_id.contains(':') {
                        env_id
                    } else {
                        CompactString::from(format!("gemini_env:{env_id}"))
                    }
                })
                .collect();
            if keys.is_empty() {
                keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
            }
            keys
        }
    };

    Ok(GoogleAiPlanKeyAccess {
        resource_routes: Vec::new(),
        origin_pool_id: default_virtual,
        pool_binding_mode,
        default_pool_id,
        allowed_pool_ids,
        allowed_node_keys,
        bound_pool_id: None,
    })
}

fn node_owner_matches(
    req_owner: Option<&str>,
    strict_tenant_only: bool,
    node_owner: Option<&str>,
) -> bool {
    let Some(req_owner) = req_owner.filter(|s| !s.is_empty()) else {
        return true;
    };
    match node_owner.filter(|s| !s.is_empty()) {
        Some(no) => no == req_owner,
        None => req_owner == gateway_store::PLATFORM_OWNER_SENTINEL || !strict_tenant_only,
    }
}

fn node_serves_google_ai_plan_model(node: &BackendNodeConfig, model_id: &str) -> bool {
    if !node.supported_models.is_empty()
        && !node
            .supported_models
            .iter()
            .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(model_id))
    {
        return false;
    }
    if !node.model_allowlist.is_empty() && !is_model_allowed_by_key(&node.model_allowlist, model_id)
    {
        return false;
    }
    true
}

/// Handles `GET /v1/google-ai-plan/{models,v1/models,v1beta/models}` (+ single-model `GET`).
pub async fn handle_standalone_models(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    is_v1beta: bool,
    single_model: Option<String>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let wire_proto = if is_v1beta {
        WireProtocol::Gemini
    } else {
        WireProtocol::OpenAiChat
    };
    let api_key = match authenticate_and_peek_quota(
        dp,
        state.rate_limiter.as_ref(),
        headers,
        uri,
        wire_proto,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };

    let snap = dp.engine.config_snapshot();
    let access = match authorize_google_ai_plan_key(&api_key, headers, &snap) {
        Ok(a) => a,
        Err((status, code, msg)) => return localized_error_response(wire_proto, status, code, msg),
    };

    // When the key is pinned via `allowed_gemini_envs` (or resource-tier empty pin), bound to
    // a specific pool, or strict-tenant-scoped, restrict visible models strictly to those served
    // by eligible, live-schedulable, ready nodes.
    let (sched_owner_id, strict_tenant_only) = api_key.resolve_scheduler_owner_scope(false);
    let gap_client = dp.failover.google_ai_plan_client();
    let node_eligible = |n: &BackendNodeConfig| -> bool {
        n.node_type == NodeType::GeminiEnv
            && n.enabled
            && dp
                .engine
                .is_node_effectively_schedulable(n.node_key.as_str())
            && node_owner_matches(
                sched_owner_id.as_deref(),
                strict_tenant_only,
                n.owner_id.as_deref(),
            )
            && gap_client.is_some_and(|c| c.store().is_account_ready(n.node_id.as_str()))
    };
    let constrained_nodes: Option<Vec<&BackendNodeConfig>> =
        if let Some(ref pid) = access.bound_pool_id {
            let nodes = snap
                .get_pool(pid.as_str())
                .map(|pool| {
                    pool.members
                        .iter()
                        .filter(|m| m.enabled && m.node_type == NodeType::GeminiEnv)
                        .filter_map(|m| snap.get_node(m.node_key.as_str()))
                        .filter(|n| node_eligible(n))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Some(nodes)
        } else if !access.allowed_node_keys.is_empty() {
            let nodes = snap
                .raw
                .nodes
                .iter()
                .filter(|n| access.allowed_node_keys.contains(&n.node_key) && node_eligible(n))
                .collect::<Vec<_>>();
            Some(nodes)
        } else if sched_owner_id.is_some() && strict_tenant_only {
            let nodes = snap
                .raw
                .nodes
                .iter()
                .filter(|n| node_eligible(n))
                .collect::<Vec<_>>();
            Some(nodes)
        } else {
            None
        };

    let model_available_for_scope = |model_id: &str| -> bool {
        if dp.failover.gemini_model_disabled_error(model_id).is_some() {
            return false;
        }
        match &constrained_nodes {
            None => true,
            Some(nodes) => nodes.iter().any(|node| {
                node_serves_google_ai_plan_model(node, model_id)
                    && (access.resource_routes.is_empty()
                        || access.resource_routes.iter().any(|route| {
                            route.node_keys.contains(&node.node_key)
                                && snap.get_pool(&route.pool_id).is_some_and(|p| {
                                    p.allowed_models.is_empty()
                                        || scheduler_core::admission::model_matches_pool_allowlist(
                                            &p.allowed_models,
                                            model_id,
                                        )
                                })
                        }))
            }),
        }
    };

    if let Some(raw_id) = single_model {
        let Some((spec, _)) = resolve_google_ai_plan_model(&raw_id) else {
            return localized_error_response(
                wire_proto,
                404,
                "model_not_found",
                format!("Model '{raw_id}' is not available on the Google AI Plan access point"),
            );
        };
        if !api_key.allows_model(spec.id) {
            return localized_error_response(
                wire_proto,
                403,
                "model_not_allowed",
                format!("API key does not have access to model '{}'", spec.id),
            );
        }
        if !model_available_for_scope(spec.id) {
            return localized_error_response(
                wire_proto,
                404,
                "model_not_found",
                format!(
                    "Model '{}' is not available for this API key's allowed Gemini environments",
                    spec.id
                ),
            );
        }
        let body = if is_v1beta {
            render_gemini_model_entry(spec)
        } else {
            render_openai_model_entry(spec)
        };
        return (StatusCode::OK, Json(body)).into_response();
    }

    let allowed_specs: Vec<_> = GOOGLE_AI_PLAN_MODELS
        .iter()
        .filter(|spec| api_key.allows_model(spec.id) && model_available_for_scope(spec.id))
        .collect();

    if is_v1beta {
        let models: Vec<Value> = allowed_specs
            .into_iter()
            .map(render_gemini_model_entry)
            .collect();
        (StatusCode::OK, Json(json!({ "models": models }))).into_response()
    } else {
        let data: Vec<Value> = allowed_specs
            .into_iter()
            .map(render_openai_model_entry)
            .collect();
        (
            StatusCode::OK,
            Json(json!({ "object": "list", "data": data })),
        )
            .into_response()
    }
}

fn render_openai_model_entry(
    spec: &gateway_platform::google_interactions::GoogleAiPlanModelSpec,
) -> Value {
    json!({
        "id": spec.id,
        "object": "model",
        "created": 1_760_000_000u64,
        "owned_by": "google-ai-plan",
        "display_name": spec.display_name,
        "context_window": spec.context_window,
        "max_tokens": spec.max_tokens,
        "thinking_levels": spec.thinking_levels,
        "input_modalities": spec.input_modalities,
    })
}

fn render_gemini_model_entry(
    spec: &gateway_platform::google_interactions::GoogleAiPlanModelSpec,
) -> Value {
    json!({
        "name": format!("models/{}", spec.id),
        "baseModelId": spec.id,
        "displayName": spec.display_name,
        "description": format!("Google AI Ultra plan ({}) via Interactions API", spec.display_name),
        "inputTokenLimit": spec.context_window,
        "outputTokenLimit": spec.max_tokens,
        "supportedGenerationMethods": ["createPerUserQuota", "generateContent", "streamGenerateContent"],
        "thinking": true,
        "thinkingLevels": spec.thinking_levels,
    })
}

/// First-byte timeout and dispatch deadline of one Interactions attempt. Streaming attempts get the
/// whole `header_timeout_ms`, not cut short by `total_retry_deadline_ms`; non-streaming attempts
/// keep `min(header_timeout, remaining request budget)`.
pub(crate) fn streaming_first_byte_window(
    client_stream: bool,
    header_timeout_ms: u64,
    req_deadline: tokio::time::Instant,
    now: tokio::time::Instant,
) -> (std::time::Duration, tokio::time::Instant) {
    let header = std::time::Duration::from_millis(header_timeout_ms);
    if client_stream {
        let deadline = req_deadline.max(now + header);
        (header, deadline)
    } else {
        (
            header.min(req_deadline.saturating_duration_since(now)),
            req_deadline,
        )
    }
}

/// Handles `POST /v1/google-ai-plan/v1beta/interactions:createPerUserQuota` (and aliases):
/// direct `pi` / Google Interactions pass-through with configured UA, custom headers,
/// system prompt rewriting, OAuth Bearer injection, scheduler failover, and usage billing/logging.
pub async fn handle_native_interactions(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let ingress = IngressIdentity::new(req.headers_mut());
    let resp = handle_native_interactions_inner(state, dp, ingress.id.clone(), req, inflight).await;
    let mut resp = ingress.finish(resp, WireProtocol::Gemini).await;
    // Both public response headers historically echoed the caller's correlation ID.
    if resp.headers().contains_key("x-vm2api-request-id")
        && let Some(public_id) = resp.headers().get("x-request-id").cloned()
    {
        resp.headers_mut().insert("x-vm2api-request-id", public_id);
    }
    resp
}

fn uncertain_interaction_response(status: u16) -> Response {
    let mut response = localized_error_response(
        WireProtocol::Gemini,
        status,
        GOOGLE_AI_PLAN_UNCERTAIN,
        GOOGLE_AI_PLAN_UNCERTAIN_MESSAGE,
    );
    response
        .headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    response
}

async fn handle_native_interactions_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let Some(gap_client) = dp.failover.google_ai_plan_client().cloned() else {
        return localized_error_response(
            WireProtocol::Gemini,
            503,
            "google_ai_plan_unavailable",
            "Google AI Plan client is not initialized on this gateway",
        );
    };

    let routing_snap = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "google");
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing_snap.raw);
    let eff_deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let req_deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(eff_deadline_ms);
    let body_limit = crate::config::resolve_inbound_body_limit_bytes(
        &routing_snap.raw,
        state.max_body_bytes.max(100 * 1024 * 1024),
    );
    let (mut parts, body) = req.into_parts();
    let raw_bytes =
        match tokio::time::timeout_at(req_deadline, axum::body::to_bytes(body, body_limit)).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                return crate::proxy::body_read_error_response(WireProtocol::Gemini, e, body_limit);
            }
            Err(_) => {
                return localized_error_response(
                    WireProtocol::Gemini,
                    504,
                    "gateway_timeout",
                    format!(
                        "Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                    ),
                );
            }
        };
    let plain_bytes =
        match decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit) {
            Ok(b) => b,
            Err(DecompressError::PayloadTooLarge(max_bytes)) => {
                return localized_error_response(
                    WireProtocol::Gemini,
                    413,
                    "payload_too_large",
                    format!("decompressed body exceeds {max_bytes} bytes"),
                );
            }
            Err(DecompressError::UnsupportedEncoding(enc)) => {
                return localized_error_response(
                    WireProtocol::Gemini,
                    415,
                    "unsupported_content_encoding",
                    format!("unsupported Content-Encoding `{enc}`"),
                );
            }
            Err(e) => {
                return localized_error_response(
                    WireProtocol::Gemini,
                    400,
                    "invalid_compressed_body",
                    e.to_string(),
                );
            }
        };

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::Gemini,
        true,
        req_deadline,
        format!("Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let snap = dp.engine.config_snapshot();
    let access = match authorize_google_ai_plan_key(&api_key, &parts.headers, &snap) {
        Ok(a) => a,
        Err((status, code, msg)) => {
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
            return localized_error_response(WireProtocol::Gemini, status, code, msg);
        }
    };

    let cfg = gap_client.current_config();
    let NativeInteractionsRequest {
        body: rewritten_bytes,
        spec,
        stream: client_stream,
        caller_system,
    } = match prepare_native_interactions_request(&plain_bytes, &cfg) {
        Ok(v) => v,
        Err(msg) => {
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
            return localized_error_response(WireProtocol::Gemini, 400, "invalid_request", msg);
        }
    };
    let (mut redaction, rewritten_body) =
        match crate::native_redaction::NativeRedaction::prepare_bytes(
            &routing_snap.raw,
            rewritten_bytes,
        ) {
            Ok(prepared) => prepared,
            Err(()) => {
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
                    WireProtocol::Gemini,
                    503,
                    "redaction_failed_closed",
                    "Google Interactions redaction failed",
                );
            }
        };

    if !api_key.allows_model(spec.id) {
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
            WireProtocol::Gemini,
            403,
            "model_not_allowed",
            format!("API key does not have access to model '{}'", spec.id),
        );
    }
    if let Some(err) = dp.failover.gemini_model_disabled_error(spec.id) {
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
            WireProtocol::Gemini,
            err.status,
            "model_disabled",
            err.message,
        );
    }

    let conc_permit = match tokio::time::timeout_at(
        req_deadline,
        acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::Gemini),
    )
    .await
    {
        Ok(Ok(p)) => p,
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
                WireProtocol::Gemini,
                504,
                "gateway_timeout",
                format!("Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };

    let dp = &match dp
        .for_billable_dispatch(&api_key, &req_id, WireProtocol::Gemini, req_deadline)
        .await
    {
        Ok(scoped) => scoped,
        Err(resp) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(dp, &state.handover, &api_key.id, reservation, req_deadline)
                    .await;
            }
            return resp;
        }
    };

    // Build excluded node list: keep ONLY GeminiEnv nodes with ready Google AI Plan OAuth credentials.
    let mut exclude_nodes: Vec<NodeKey> = Vec::new();
    {
        let gap_store = gap_client.store();
        for node in &snap.raw.nodes {
            if node.node_type != NodeType::GeminiEnv
                || !gap_store.is_account_ready(node.node_id.as_str())
            {
                exclude_nodes.push(node.node_key.clone());
            }
        }
    }

    let device_id = extract_device_id(&parts.headers, None);
    let client_ip = extract_client_ip(&parts.headers);
    let req_path = parts.uri.path().to_owned();
    let origin_pool_id = access.origin_pool_id;
    let pool_binding_mode = access.pool_binding_mode;
    let default_pool_id = access.default_pool_id;
    let allowed_pool_ids = access.allowed_pool_ids;
    let allowed_node_keys = access.allowed_node_keys;
    let (sched_owner_id, strict_tenant_only) = api_key.resolve_scheduler_owner_scope(false);

    let max_attempts = eff_cfg
        .resolve_gemini_max_switches(&routing_snap.raw)
        .saturating_add(1)
        .min(eff_cfg.max_total_attempts.max(1))
        .min(eff_cfg.effective_account_cap())
        .clamp(1, 3) as u32;

    let mut active_lease: Option<(LeaseGuard, scheduler_proto::AcquireResponse)> = None;
    let mut last_err_status = StatusCode::SERVICE_UNAVAILABLE;
    let mut last_err_msg = "No eligible Google AI Plan account available".to_owned();
    let mut last_raw_err: Option<(StatusCode, HeaderMap, Vec<u8>)> = None;
    let mut last_failure_report = FailureReport::default();

    for attempt_no in 1..=max_attempts {
        let acq_rem = req_deadline.saturating_duration_since(tokio::time::Instant::now());
        if acq_rem.is_zero() {
            if let Some((guard, _)) = active_lease.take() {
                if attempt_no > 1 {
                    let _ = guard.release_failure(
                        ReleaseOutcome::Error,
                        std::mem::take(&mut last_failure_report),
                        None,
                    );
                } else {
                    let _ = guard.release_aborted(Some("pre_commit_deadline_exceeded".into()));
                }
            }
            if last_raw_err.is_none() {
                last_err_status = StatusCode::GATEWAY_TIMEOUT;
                last_err_msg = format!(
                    "Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                );
            }
            break;
        }
        let max_wait_ms = Some(acq_rem.as_millis().min(u64::MAX as u128) as u64);
        let acq_req = AcquireRequest {
            request_id: req_id.clone(),
            attempt_no,
            controller_epoch: dp.failover.config().controller_epoch.clone(),
            min_config_version: dp.failover.config().min_config_version,
            origin_pool_id: origin_pool_id.clone(),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                resource_routes: access.resource_routes.clone(),
                image_model_ids: None,
                api_key_id: api_key.id.clone(),
                pool_binding_mode,
                default_pool_id: default_pool_id.clone(),
                allowed_pool_ids: allowed_pool_ids.clone(),
                allowed_models: api_key.effective_scheduler_allowed_models(spec.id),
                owner_id: sched_owner_id.clone(),
                strict_tenant_only,
                allowed_node_keys: allowed_node_keys.clone(),
            },
            model: CompactString::from(spec.id),
            input_audio: false,
            model_family: ModelFamily::Gemini,
            protocol: CompactString::const_new("gemini"),
            machine_id: if attempt_no > 1 {
                None
            } else {
                device_id.clone()
            },
            session_id: CompactString::from(uuid::Uuid::new_v4().to_string()),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: Some(CompactString::const_new("generated_random")),
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: false,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: exclude_nodes.clone(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: true,
            session_affinity_first: false,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            verified_quota_read: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            transient_tried_nodes: Vec::new(),
            is_tool_continuation: false,
            has_trailing_tool_results: false,
            codex_response_node: None,
            self_contained_responses: false,
            max_wait_ms,
            requested_image_count: 0,
        };

        let acquired = if let Some((prev_guard, _)) = active_lease.take() {
            let fail_rep = std::mem::take(&mut last_failure_report);
            match prev_guard
                .switch_to_before(fail_rep, acq_req, req_deadline)
                .await
            {
                Ok((next, guard)) => {
                    active_lease = Some((guard, next.clone()));
                    next
                }
                Err(_) => break,
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(acq_req, Some(req_deadline))
                .await
            {
                Ok(acq) => {
                    let guard = LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    );
                    active_lease = Some((guard, acq.clone()));
                    acq
                }
                Err(sched_err) => {
                    if attempt_no == 1 {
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
                    }
                    let (summary, _) = summarize_schedule_error(&sched_err);
                    let hint = strict_pool_google_ai_plan_exhausted_hint(
                        dp,
                        pool_binding_mode,
                        &sched_err,
                    );
                    if hint.is_none()
                        && let Some(sec) = gateway_upstream::schedule_busy_retry_after(&sched_err)
                    {
                        tracing::warn!(error_code = sched_err.code().as_str(), excluded_summary = %summary, "scheduler rejected request");
                        return crate::proxy::pool_busy_response(WireProtocol::Gemini, sec);
                    }
                    let msg = hint
                        .map(|hint| format!("{hint} ({summary})"))
                        .unwrap_or(summary);
                    return localized_error_response(
                        WireProtocol::Gemini,
                        sched_err.http_status_code(),
                        "schedule_unavailable",
                        msg,
                    );
                }
            }
        };

        let env_id = acquired.selected_node.node_id.to_string();
        let mask_enabled = gateway_upstream::native_interactions_mask_enabled(
            &acquired.prompt_policy,
            dp.fleet_store.get_vm(&env_id).as_deref(),
            &routing_snap.raw,
        );
        if !exclude_nodes.contains(&acquired.selected_node.node_key) {
            exclude_nodes.push(acquired.selected_node.node_key.clone());
        }

        let dispatch_rem = req_deadline.saturating_duration_since(tokio::time::Instant::now());
        if dispatch_rem.is_zero() {
            if let Some((guard, _)) = active_lease.take() {
                let _ = guard.release_aborted(Some("pre_commit_deadline_exceeded".into()));
            }
            if last_raw_err.is_none() {
                last_err_status = StatusCode::GATEWAY_TIMEOUT;
                last_err_msg = format!(
                    "Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                );
            }
            break;
        }
        // A streaming turn may wait the full effective `header_timeout_ms` (explicit override, or
        // inherited from `gemini.pool.first_byte_timeout_ms`, default 180s) for its first byte
        // even past the 120s retry budget; non-streaming requests keep the request deadline.
        let (eff_fb_timeout, dispatch_deadline) = streaming_first_byte_window(
            client_stream,
            cfg.effective_header_timeout_ms(&routing_snap.raw),
            req_deadline,
            tokio::time::Instant::now(),
        );
        let eff_idle_timeout = std::time::Duration::from_millis(
            cfg.effective_stream_idle_timeout_ms(&routing_snap.raw),
        );
        let mut submission = GoogleAiPlanSubmission::default();
        let dispatched = match tokio::time::timeout_at(
            dispatch_deadline,
            gap_client.dispatch_prewritten_native_interactions_with_timeouts(
                &env_id,
                spec.id,
                rewritten_body.clone(),
                Some(&cfg),
                None,
                Some(eff_fb_timeout),
                Some(eff_idle_timeout),
                &mut submission,
            ),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(gateway_upstream::GatewayError::UpstreamTimeout(format!(
                "Google Interactions pre-commit deadline ({eff_deadline_ms}ms) exceeded"
            ))),
        };

        match dispatched {
            Ok(mut up_resp) => {
                let mut prompt_mask = prompt_mask::NativePromptMask::new(
                    mask_enabled,
                    &cfg,
                    caller_system.as_deref(),
                );
                if !up_resp.status.is_success() {
                    let mut err_buf = Vec::new();
                    while let Ok(Some(Ok(chunk))) =
                        tokio::time::timeout_at(req_deadline, up_resp.body.next_chunk()).await
                    {
                        err_buf.extend_from_slice(&chunk);
                        if err_buf.len() > 64 * 1024 {
                            break;
                        }
                    }
                    let err_text = String::from_utf8_lossy(&err_buf).to_string();
                    let classified = up_resp.classified_error.take().unwrap_or_else(|| {
                        classify_google_interactions_error(
                            up_resp.status.as_u16(),
                            &up_resp.headers,
                            &err_text,
                            spec.id,
                        )
                    });
                    last_err_status = up_resp.status;
                    last_err_msg = prompt_mask.error_message(&classified.message);
                    prompt_mask.error_body(&mut err_buf);
                    last_raw_err = Some((up_resp.status, up_resp.headers.clone(), err_buf.clone()));

                    let (error_class, cooldown_scope, retry_next_account) = match classified.kind {
                        GoogleInteractionsErrorKind::RateLimitPerMinute => {
                            (ErrorClass::RateLimit429, None, true)
                        }
                        GoogleInteractionsErrorKind::DailyLimitReached => (
                            ErrorClass::QuotaExhausted,
                            Some(CompactString::from(spec.id)),
                            true,
                        ),
                        GoogleInteractionsErrorKind::ModelNotOnPlan
                        | GoogleInteractionsErrorKind::ServiceDisabled => {
                            (ErrorClass::RequestProtocol, None, false)
                        }
                        GoogleInteractionsErrorKind::ReauthRequired
                        | GoogleInteractionsErrorKind::PlanIneligible => {
                            (ErrorClass::AuthError, None, true)
                        }
                        GoogleInteractionsErrorKind::Other => {
                            let is_5xx = up_resp.status.is_server_error();
                            let cls = if is_5xx {
                                ErrorClass::Server5xx
                            } else {
                                ErrorClass::RequestProtocol
                            };
                            (cls, None, is_5xx)
                        }
                    };
                    let fail_report = FailureReport {
                        http_status: up_resp.status.as_u16(),
                        error_class,
                        error_message: Some(last_err_msg.clone()),
                        retry_after_sec: classified.retry_after_secs,
                        cooldown_scope,
                        ..FailureReport::default()
                    };

                    if retry_next_account
                        && attempt_no < max_attempts
                        && tokio::time::Instant::now() < req_deadline
                    {
                        last_failure_report = fail_report;
                        continue;
                    }
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_failure(ReleaseOutcome::Error, fail_report, None);
                    }
                    let ct = up_resp
                        .headers
                        .get(header::CONTENT_TYPE)
                        .cloned()
                        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                    let mut resp_builder = Response::builder()
                        .status(up_resp.status)
                        .header(header::CONTENT_TYPE, ct)
                        .header("x-vm2api-via", "google-ai-plan")
                        .header("x-vm2api-request-id", req_id.as_str());
                    if let Some(ra) = up_resp.headers.get(header::RETRY_AFTER) {
                        resp_builder = resp_builder.header(header::RETRY_AFTER, ra.clone());
                    }
                    return resp_builder
                        .body(Body::from(err_buf))
                        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
                }

                // Success! If caller asked for non-streaming JSON (`stream: false`), aggregate cleanly
                // under the request-level pre-commit deadline and 32 MiB size limit; otherwise stream
                // SSE frames with an independent `stream_idle_timeout_ms`.
                let lease_guard = active_lease.take().map(|(g, _)| g);
                let dp_clone = dp.clone();
                let api_key_clone = api_key.clone();
                let req_id_clone = req_id.clone();
                let env_id_clone = env_id.clone();
                let model_id = spec.id.to_owned();
                let req_path_clone = req_path.clone();
                let client_ip_clone = client_ip.clone();
                let device_id_clone = device_id.clone();

                if !client_stream {
                    const MAX_NATIVE_GAP_NON_STREAM_BYTES: usize = 32 * 1024 * 1024;
                    let mut frames =
                        gateway_proto::Utf8SseFrameDecoder::new(MAX_NATIVE_GAP_NON_STREAM_BYTES);
                    let mut usage_tuple = (0u64, 0u64, 0u64);
                    let mut final_interaction: Option<Value> = None;
                    let mut stream_err: Option<(u16, String)> = None;
                    let mut transport_failed = false;
                    let mut total_bytes: usize = 0;

                    let process_frame =
                        |frame: &Bytes,
                         usage_tuple: &mut (u64, u64, u64),
                         final_interaction: &mut Option<Value>,
                         stream_err: &mut Option<(u16, String)>| {
                            let Some((_, data)) = gateway_proto::parse_sse_frame_event(frame)
                            else {
                                return;
                            };
                            let trimmed = data.trim();
                            if trimmed.is_empty() || trimmed == "[DONE]" {
                                return;
                            }
                            if let Ok(mut ev) = serde_json::from_str::<Value>(trimmed) {
                                match ev.get("event_type").and_then(Value::as_str) {
                                    Some("interaction.completed") => {
                                        if let Some(inter) = ev.get_mut("interaction") {
                                            // Prompt masking must also see injected text that
                                            // matched a vendor redaction rule on the way out.
                                            redaction.restore(inter);
                                            prompt_mask.interaction(inter);
                                            *usage_tuple = extract_interactions_usage(inter);
                                            *final_interaction = Some(inter.clone());
                                        }
                                    }
                                    Some("error") => {
                                        let msg = ev
                                            .get("error")
                                            .and_then(|e| e.get("message"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("Google Interactions stream error")
                                            .to_owned();
                                        let code = ev
                                            .get("error")
                                            .and_then(|e| e.get("code"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("");
                                        let st = match code {
                                            "invalid_request" => 400,
                                            "too_many_requests" => 429,
                                            _ => 502,
                                        };
                                        *stream_err = Some((st, prompt_mask.error_message(&msg)));
                                    }
                                    _ => {}
                                }
                            }
                        };

                    loop {
                        match tokio::time::timeout_at(req_deadline, up_resp.body.next_chunk()).await
                        {
                            Ok(Some(Ok(chunk))) => {
                                total_bytes = total_bytes.saturating_add(chunk.len());
                                if total_bytes > MAX_NATIVE_GAP_NON_STREAM_BYTES {
                                    stream_err = Some((
                                        502,
                                        format!(
                                            "Google Interactions response exceeded {MAX_NATIVE_GAP_NON_STREAM_BYTES} bytes"
                                        ),
                                    ));
                                    break;
                                }
                                let Ok(batch) = frames.push(&chunk) else {
                                    stream_err = Some((
                                        502,
                                        "Interactions frame exceeds response limit".into(),
                                    ));
                                    break;
                                };
                                for frame in batch {
                                    process_frame(
                                        &frame,
                                        &mut usage_tuple,
                                        &mut final_interaction,
                                        &mut stream_err,
                                    );
                                }
                            }
                            Ok(Some(Err(e))) => {
                                transport_failed = true;
                                let st = if matches!(
                                    e.kind,
                                    gateway_upstream::UpstreamTransportKind::Timeout
                                        | gateway_upstream::UpstreamTransportKind::IdleTimeout
                                ) {
                                    504
                                } else {
                                    502
                                };
                                stream_err = Some((st, e.to_string()));
                                break;
                            }
                            Ok(None) => break,
                            Err(_) => {
                                transport_failed = true;
                                stream_err = Some((
                                    504,
                                    format!(
                                        "Google Interactions non-streaming deadline ({eff_deadline_ms}ms) exceeded"
                                    ),
                                ));
                                break;
                            }
                        }
                    }
                    if stream_err.is_none()
                        && let Some(frame) = frames.finish()
                    {
                        process_frame(
                            &frame,
                            &mut usage_tuple,
                            &mut final_interaction,
                            &mut stream_err,
                        );
                    }

                    let interaction_ok = final_interaction.as_ref().is_some_and(|inter| {
                        matches!(
                            inter.get("status").and_then(Value::as_str),
                            Some("completed" | "requires_action" | "incomplete")
                        )
                    });
                    if stream_err.is_some() || !interaction_ok {
                        let (err_status, err_msg, final_state) = if let Some((st, msg)) = stream_err
                        {
                            (st, msg, if st == 504 { "timeout" } else { "error" })
                        } else if let Some(ref inter) = final_interaction {
                            let st_str = inter
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            (
                                502,
                                format!("Interaction ended with status {st_str}"),
                                "error",
                            )
                        } else {
                            (
                                502,
                                "Google stream ended before interaction.completed".to_owned(),
                                "truncated",
                            )
                        };
                        if let Some(guard) = lease_guard {
                            if err_status == 504 {
                                let _ = guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: 504,
                                        error_class: ErrorClass::Timeout,
                                        error_message: Some(err_msg.clone()),
                                        ..FailureReport::default()
                                    },
                                    None,
                                );
                            } else {
                                let _ = guard.release_aborted(Some(final_state.to_owned()));
                            }
                        }
                        let billing_handoff = enqueue_and_stage_native_interactions_usage(
                            &dp_clone,
                            &api_key_clone,
                            &req_id_clone,
                            &req_path_clone,
                            &env_id_clone,
                            &model_id,
                            false,
                            err_status,
                            final_state,
                            started_at,
                            usage_tuple,
                            client_ip_clone.as_deref(),
                            device_id_clone.as_deref(),
                        );
                        drop(conc_permit);
                        if let Some((delta, staged)) = billing_handoff {
                            persist_native_interactions_billing_bounded(
                                &dp_clone,
                                delta,
                                staged,
                                inflight,
                                req_deadline,
                            )
                            .await;
                        } else {
                            drop(inflight);
                        }
                        if transport_failed || final_state == "truncated" {
                            return uncertain_interaction_response(err_status);
                        }
                        return localized_error_response(
                            WireProtocol::Gemini,
                            err_status,
                            if err_status == 504 {
                                "upstream_timeout"
                            } else {
                                "google_interactions_stream_error"
                            },
                            err_msg,
                        );
                    }

                    if let Some(guard) = lease_guard {
                        let _ = guard.release_ok(None, None, None);
                    }
                    let billing_handoff = enqueue_and_stage_native_interactions_usage(
                        &dp_clone,
                        &api_key_clone,
                        &req_id_clone,
                        &req_path_clone,
                        &env_id_clone,
                        &model_id,
                        false,
                        200,
                        "verified",
                        started_at,
                        usage_tuple,
                        client_ip_clone.as_deref(),
                        device_id_clone.as_deref(),
                    );
                    drop(conc_permit);
                    if let Some((delta, staged)) = billing_handoff {
                        persist_native_interactions_billing_bounded(
                            &dp_clone,
                            delta,
                            staged,
                            inflight,
                            req_deadline,
                        )
                        .await;
                    } else {
                        drop(inflight);
                    }
                    let mut resp = (
                        StatusCode::OK,
                        [
                            (
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            ),
                            (
                                header::HeaderName::from_static("x-vm2api-via"),
                                HeaderValue::from_static("google-ai-plan"),
                            ),
                        ],
                        Json(final_interaction.unwrap_or(Value::Null)),
                    )
                        .into_response();
                    if let Ok(hdr_val) = HeaderValue::from_str(&env_id) {
                        resp.headers_mut().insert("x-vm2api-gemini-env", hdr_val);
                    }
                    return resp;
                }

                // Tap the same transformed completion sent to the client, exactly once.
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                tokio::spawn(async move {
                    let _conc_permit = conc_permit;
                    let _inflight = inflight;
                    let mut frames =
                        gateway_proto::Utf8SseFrameDecoder::new(gateway_proto::MAX_BUFFER_BYTES);
                    let mut usage_tuple = (0u64, 0u64, 0u64);
                    let mut saw_completed_ok = false;
                    let mut saw_stream_error = false;
                    let mut upstream_chunk_err = false;
                    let mut downstream_closed = false;

                    'stream: loop {
                        // A silent upstream must not keep the lease of a client that left.
                        let chunk = tokio::select! {
                            biased;
                            () = tx.closed() => {
                                downstream_closed = true;
                                break;
                            }
                            chunk = up_resp.body.next_chunk() => chunk,
                        };
                        let eof = chunk.is_none();
                        let batch = match chunk {
                            Some(Ok(bytes)) => frames.push(&bytes),
                            None => Ok(frames.finish().into_iter().collect()),
                            Some(Err(_)) => {
                                upstream_chunk_err = true;
                                break;
                            }
                        };
                        let Ok(batch) = batch else {
                            upstream_chunk_err = true;
                            break;
                        };
                        for frame in batch.into_iter().flat_map(|frame| redaction.frames(frame)) {
                            let Ok(bytes) = prompt_mask.frame(frame, |ev| {
                                match ev.get("event_type").and_then(Value::as_str) {
                                    Some("interaction.completed") => {
                                        if let Some(inter) = ev.get("interaction") {
                                            usage_tuple = extract_interactions_usage(inter);
                                            if matches!(
                                                inter.get("status").and_then(Value::as_str),
                                                Some(
                                                    "completed" | "requires_action" | "incomplete"
                                                )
                                            ) {
                                                saw_completed_ok = true;
                                            } else {
                                                saw_stream_error = true;
                                            }
                                        }
                                    }
                                    Some("error") => saw_stream_error = true,
                                    _ => {}
                                }
                            }) else {
                                upstream_chunk_err = true;
                                break 'stream;
                            };
                            if tx.send(bytes).await.is_err() {
                                downstream_closed = true;
                                break 'stream;
                            }
                        }
                        if eof {
                            break;
                        }
                    }

                    let stream_verified = saw_completed_ok
                        && !saw_stream_error
                        && !upstream_chunk_err
                        && !downstream_closed;
                    let (logged_status, final_state) = if stream_verified {
                        (200u16, "verified")
                    } else if downstream_closed {
                        (499u16, "aborted")
                    } else if saw_stream_error {
                        (502u16, "error")
                    } else {
                        (502u16, "truncated")
                    };

                    if let Some(guard) = lease_guard {
                        if stream_verified {
                            let _ = guard.release_ok(None, None, None);
                        } else {
                            let _ = guard.release_aborted(Some(final_state.to_owned()));
                        }
                    }
                    let billing_handoff = enqueue_and_stage_native_interactions_usage(
                        &dp_clone,
                        &api_key_clone,
                        &req_id_clone,
                        &req_path_clone,
                        &env_id_clone,
                        &model_id,
                        true,
                        logged_status,
                        final_state,
                        started_at,
                        usage_tuple,
                        client_ip_clone.as_deref(),
                        device_id_clone.as_deref(),
                    );
                    drop(tx);
                    drop(_conc_permit);
                    if let Some((delta, staged)) = billing_handoff {
                        let _ = dp_clone
                            .auth_store
                            .record_billing_delta_with_stage(delta, staged)
                            .await;
                    }
                    drop(_inflight);
                });

                let body_stream = stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|b| (Ok::<Bytes, Infallible>(b), rx))
                });
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-cache")
                    .header("x-vm2api-via", "google-ai-plan")
                    .header("x-vm2api-request-id", req_id.as_str());
                if let Ok(hdr_val) = HeaderValue::from_str(&env_id) {
                    builder = builder.header("x-vm2api-gemini-env", hdr_val);
                }
                return builder
                    .body(Body::from_stream(body_stream))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Err(err) => {
                last_err_status =
                    StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::BAD_GATEWAY);
                if submission == GoogleAiPlanSubmission::InFlight {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: last_err_status.as_u16(),
                                error_class: if err.is_timeout() {
                                    ErrorClass::Timeout
                                } else {
                                    ErrorClass::Transport
                                },
                                error_signature: Some(GOOGLE_AI_PLAN_UNCERTAIN.to_owned()),
                                error_message: Some(GOOGLE_AI_PLAN_UNCERTAIN_MESSAGE.to_owned()),
                                ..FailureReport::default()
                            },
                            None,
                        );
                    }
                    return uncertain_interaction_response(last_err_status.as_u16());
                }
                last_err_msg = err.to_string();
                last_failure_report = FailureReport {
                    http_status: last_err_status.as_u16(),
                    error_class: if err.is_timeout() {
                        ErrorClass::Timeout
                    } else if last_err_status == StatusCode::UNAUTHORIZED
                        || last_err_status == StatusCode::FORBIDDEN
                    {
                        ErrorClass::AuthError
                    } else {
                        ErrorClass::Server5xx
                    },
                    error_message: Some(last_err_msg.clone()),
                    ..FailureReport::default()
                };
                if attempt_no < max_attempts && tokio::time::Instant::now() < req_deadline {
                    continue;
                }
            }
        }
    }

    if let Some((guard, _)) = active_lease.take() {
        if last_failure_report.http_status != 0 {
            let _ = guard.release_failure(ReleaseOutcome::Error, last_failure_report, None);
        } else {
            let _ = guard.release_aborted(Some("google_ai_plan_exhausted".into()));
        }
    }
    if let Some((st, hdrs, raw_body)) = last_raw_err {
        let ct = hdrs
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/json"));
        let mut resp_builder = Response::builder()
            .status(st)
            .header(header::CONTENT_TYPE, ct)
            .header("x-vm2api-via", "google-ai-plan")
            .header("x-vm2api-request-id", req_id.as_str());
        if let Some(ra) = hdrs.get(header::RETRY_AFTER) {
            resp_builder = resp_builder.header(header::RETRY_AFTER, ra.clone());
        }
        return resp_builder
            .body(Body::from(raw_body))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
    }
    localized_error_response(
        WireProtocol::Gemini,
        last_err_status.as_u16(),
        "google_ai_plan_upstream_error",
        last_err_msg,
    )
}

fn extract_interactions_usage(interaction: &Value) -> (u64, u64, u64) {
    let Some(u) = interaction.get("usage").and_then(Value::as_object) else {
        return (0, 0, 0);
    };
    let total_in = u
        .get("total_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = u
        .get("total_cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_out = u
        .get("total_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thought = u
        .get("total_thought_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (
        total_in.saturating_sub(cached),
        total_out.saturating_add(thought),
        cached,
    )
}

#[allow(clippy::too_many_arguments)]
fn enqueue_and_stage_native_interactions_usage(
    dp: &GatewayDataPlane,
    api_key: &gateway_store::ApiKeyAuthRecord,
    request_id: &str,
    path: &str,
    env_id: &str,
    model: &str,
    stream: bool,
    status: u16,
    final_state: &str,
    started_at: Instant,
    (input_tokens, output_tokens, cache_read_tokens): (u64, u64, u64),
    client_ip: Option<&str>,
    device_id: Option<&str>,
) -> Option<(BillingDelta, bool)> {
    let now_ms = current_time_ms();
    let pricing_in = UnifiedPricingInput {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens: 0,
        cache_creation_5m_tokens: 0,
        cache_creation_1h_tokens: 0,
        channel: PricingChannelContext {
            via: Some("google-ai-plan".to_owned()),
            auth_method: Some("oauth".to_owned()),
        },
        ..Default::default()
    };
    let cost =
        dp.price_catalog
            .calculate_cost(model, &pricing_in, api_key.rate_multiplier, now_ms as i64);
    let logged_vm = gateway_store::canonical_gemini_vm_id(env_id);
    let logged_acct = gateway_store::canonical_gemini_usage_account_id(env_id, env_id);
    let vm_owner_user_id = dp
        .engine
        .resolve_vm_owner_user_id(Some(logged_vm.as_str()))
        .or_else(|| dp.engine.resolve_vm_owner_user_id(Some(env_id)));
    let row = UsageLogRow {
        id: uuid::Uuid::new_v4().to_string(),
        request_id: request_id.to_owned(),
        created_at: format_utc_rfc3339_ms(now_ms),
        log_mode: Some("standard".to_owned()),
        method: Some("POST".to_owned()),
        path: Some(path.to_owned()),
        protocol: Some("google.interactions".to_owned()),
        model: Some(model.to_owned()),
        requested_model: Some(model.to_owned()),
        upstream_model: Some(model.to_owned()),
        stream: Some(i32::from(stream)),
        status: Some(i32::from(status)),
        upstream_status: Some(i32::from(status)),
        duration_ms: Some(started_at.elapsed().as_millis() as i64),
        input_tokens: input_tokens as i64,
        output_tokens: output_tokens as i64,
        cache_read_tokens: cache_read_tokens as i64,
        input_cost: cost.known.then_some(cost.input_cost),
        output_cost: cost.known.then_some(cost.output_cost),
        cache_read_cost: cost.known.then_some(cost.cache_read_cost),
        cache_creation_cost: cost.known.then_some(cost.cache_creation_cost),
        web_search_requests: cost.web_search_requests as i32,
        web_search_cost: cost.known.then_some(cost.web_search_cost),
        total_cost: cost.known.then_some(cost.total_cost),
        actual_cost: cost.known.then_some(cost.actual_cost),
        pricing_model: Some(cost.db_pricing_model().to_owned()),
        price_source: cost.known.then_some(cost.price_source).flatten(),
        price_version: cost.known.then_some(cost.price_version).flatten(),
        rate_multiplier: Some(cost.effective_rate_multiplier),
        speed: Some(cost.speed.clone()),
        long_context: Some(i32::from(cost.long_context)),
        api_key_id: Some(api_key.id.to_string()),
        user_id: api_key.owner_id.as_ref().map(ToString::to_string),
        vm_owner_user_id,
        api_key_kind: Some(api_key_kind_for_log(api_key).to_owned()),
        group_id: group_id_for_log(api_key),
        vm_id: Some(logged_vm),
        account_id: Some(env_id.to_owned()),
        final_account_id: Some(env_id.to_owned()),
        usage_account_id: Some(logged_acct),
        via: Some("google-ai-plan".to_owned()),
        ip_address: client_ip.map(str::to_owned),
        inbound_device_id: device_id.map(str::to_owned),
        final_state: Some(final_state.to_owned()),
        ..UsageLogRow::default()
    };
    let has_billable_or_ok = status < 400
        || input_tokens > 0
        || output_tokens > 0
        || cache_read_tokens > 0
        || cost.actual_cost > 0.0;
    if let Some(obs) = dp.observability.as_ref() {
        if has_billable_or_ok {
            emit_sideband_observability(obs, &row, now_ms, None);
        }
    }
    dp.log_sink.enqueue_usage(row);

    if has_billable_or_ok {
        let delta = BillingDelta {
            api_key_id: api_key.id.clone(),
            requests: 1,
            tokens_in: input_tokens,
            tokens_out: output_tokens,
            cache_read: cache_read_tokens,
            cache_write: 0,
            cost_usd: cost.actual_cost,
            now_ms,
            force_sync_flush: should_force_sync_flush(api_key, cost.actual_cost, now_ms),
        };
        let staged = dp.auth_store.stage_billing_overlay(&delta);
        Some((delta, staged))
    } else {
        None
    }
}

async fn persist_native_interactions_billing_bounded(
    dp: &GatewayDataPlane,
    delta: BillingDelta,
    staged: bool,
    inflight: InflightGuard,
    req_deadline: tokio::time::Instant,
) {
    let auth_store = Arc::clone(&dp.auth_store);
    let mut billing_task = tokio::spawn(async move {
        // Hold `InflightGuard` until async persistence completes so SIGTERM and SIGUSR1
        // `HandoverCoordinator::wait_inflight_drain` ALWAYS wait for this task before
        // running `drain_billing_with_timeout` and exiting the runtime.
        let _inflight = inflight;
        let _ = auth_store
            .record_billing_delta_with_stage(delta, staged)
            .await;
    });
    // Cap pre-response wait to min(req_deadline, now + 500ms) so even a large
    // total_retry_deadline_ms cannot stall HTTP return on a slow billing store;
    // dropping JoinHandle detaches (does NOT cancel) the spawned task while `_inflight`
    // keeps graceful shutdown drain aware of the in-flight persistence.
    const MAX_PRE_RESPONSE_BILLING_WAIT_MS: u64 = 500;
    let billing_wait_until = std::cmp::min(
        req_deadline,
        tokio::time::Instant::now()
            + std::time::Duration::from_millis(MAX_PRE_RESPONSE_BILLING_WAIT_MS),
    );
    if tokio::time::Instant::now() < billing_wait_until {
        let _ = tokio::time::timeout_at(billing_wait_until, &mut billing_task).await;
    }
}

// ============================================================================
// Native Rust Panel Management APIs (`/api/panel/gemini/google-ai-plan/*`)
// ============================================================================

pub fn is_google_ai_plan_panel_path(path: &str) -> bool {
    path == "/api/panel/gemini/google-ai-plan"
        || path.starts_with("/api/panel/gemini/google-ai-plan/")
}

async fn require_panel_admin(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<(), Response> {
    if is_internal_token_authorized(state, headers) {
        return Ok(());
    }
    let raw_token = extract_panel_bearer_or_cookie(headers, uri);
    let Some(token) = raw_token else {
        return Err(panel_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Missing panel admin credentials",
        ));
    };
    match dp.auth_store.authenticate_api_key(&token).await {
        Ok(Some(rec))
            if !crate::proxy::authorize_key_operation(&rec, crate::proxy::KeyOperation::Other) =>
        {
            Err(crate::proxy::image_forbidden())
        }
        Ok(Some(rec)) if rec.is_master_session() => Ok(()),
        Ok(Some(_)) => Err(panel_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Admin privileges required",
        )),
        Ok(None) => Err(panel_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid or expired panel session",
        )),
        Err(e) => Err(panel_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "auth_error",
            format!("panel auth failed: {e}"),
        )),
    }
}

fn extract_panel_bearer_or_cookie(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    if let Some(tok) = crate::proxy::extract_api_key_token_with_uri(headers, Some(uri)) {
        return Some(tok);
    }
    if let Some(tok) = headers
        .get("x-panel-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(tok.to_owned());
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                let key = k.trim();
                if matches!(key, "kin_panel_token" | "kin_console_token") {
                    let val = percent_decode_segment(v.trim());
                    if !val.trim().is_empty() {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn panel_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "error": {
                "code": code,
                "message": message.into(),
            }
        })),
    )
        .into_response()
}

pub async fn handle_panel_google_ai_plan(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let path = uri.path().to_owned();
    let headers = req.headers().clone();

    if let Err(resp) = require_panel_admin(state, dp, &headers, &uri).await {
        return resp;
    }

    let Some(gap_client) = dp.failover.google_ai_plan_client().cloned() else {
        return panel_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "google_ai_plan_unavailable",
            "Google AI Plan subsystem is not initialized",
        );
    };

    let sub = path
        .strip_prefix("/api/panel/gemini/google-ai-plan")
        .unwrap_or("");

    // 1. GET /status
    if method == Method::GET && (sub == "/status" || sub.is_empty()) {
        return handle_panel_status(state, dp, &gap_client).await;
    }

    // 2. GET /config & PUT /config
    if sub == "/config" {
        if method == Method::GET {
            let cfg = gap_client.current_config();
            return (
                StatusCode::OK,
                Json(json!({ "ok": true, "config": cfg.to_public_json() })),
            )
                .into_response();
        }
        if method == Method::PUT {
            return handle_panel_put_config(state, dp, req).await;
        }
        return panel_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Use GET or PUT",
        );
    }

    // 3. GET /environments & POST /environments (standalone accounts)
    if sub == "/environments" {
        if method == Method::GET {
            let cfg = gap_client.current_config();
            let list = build_standalone_env_views(&gap_client, &cfg, &dp.engine);
            return (
                StatusCode::OK,
                Json(json!({ "ok": true, "environments": list })),
            )
                .into_response();
        }
        if method == Method::POST {
            return handle_panel_create_standalone_env(dp, &gap_client, req).await;
        }
        return panel_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Use GET or POST",
        );
    }

    // 4. Per-environment routes: /environments/:id/...
    if let Some(rest) = sub.strip_prefix("/environments/") {
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        let Some(&raw_env_id) = segments.first() else {
            return panel_error(
                StatusCode::BAD_REQUEST,
                "invalid_env_id",
                "Missing environment id",
            );
        };
        let env_id = percent_decode_segment(raw_env_id);
        let tail = &segments[1..];

        return match (method, tail) {
            (Method::DELETE, &[]) => {
                match gap_client.store().delete_standalone_env(&env_id).await {
                    Ok(removed) => {
                        gap_client
                            .store()
                            .sync_standalone_envs_to_scheduler(&dp.engine);
                        (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "id": env_id, "removed": removed })),
                        )
                            .into_response()
                    }
                    Err(e) => panel_error(StatusCode::BAD_REQUEST, "delete_failed", e),
                }
            }
            (Method::PATCH, &["transport"]) | (Method::PUT, &["transport"]) => {
                handle_panel_set_transport(dp, &gap_client, &env_id, req).await
            }
            (Method::POST, &["oauth", "start"]) => {
                handle_panel_oauth_start(&gap_client, &env_id, req).await
            }
            (Method::GET, &["oauth", "status"]) | (Method::GET, &["oauth"]) => {
                let session = gap_client.store().get_oauth_session_status(&env_id).await;
                let cred = gap_client.store().get_credential_status(&env_id);
                if cred.ready {
                    gap_client
                        .store()
                        .sync_standalone_envs_to_scheduler(&dp.engine);
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "env_id": env_id,
                        "session": session,
                        "credential": cred,
                    })),
                )
                    .into_response()
            }
            (Method::POST, &["oauth", "complete"]) => {
                handle_panel_oauth_complete(dp, &gap_client, &env_id, req).await
            }
            (Method::POST, &["oauth", "refresh"]) => {
                handle_panel_oauth_refresh(dp, &gap_client, &env_id).await
            }
            (Method::DELETE, &["oauth"]) => {
                match gap_client.store().remove_credential(&env_id).await {
                    Ok(removed) => {
                        gap_client
                            .store()
                            .sync_standalone_envs_to_scheduler(&dp.engine);
                        (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "env_id": env_id, "removed": removed })),
                        )
                            .into_response()
                    }
                    Err(e) => panel_error(StatusCode::INTERNAL_SERVER_ERROR, "unbind_failed", e),
                }
            }
            (Method::POST, &["probe"]) => {
                let res = gap_client.probe_account_proxy(&env_id, None).await;
                (StatusCode::OK, Json(res)).into_response()
            }
            (Method::POST, &["test-chat"]) => {
                handle_panel_test_chat(&gap_client, &env_id, req).await
            }
            _ => panel_error(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("Unknown Google AI Plan panel endpoint: {path}"),
            ),
        };
    }

    panel_error(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("Unknown Google AI Plan panel endpoint: {path}"),
    )
}

async fn handle_panel_status(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    gap_client: &Arc<GoogleAiPlanClient>,
) -> Response {
    let cfg = gap_client.current_config();
    let store = gap_client.store();
    let creds = store.list_credential_statuses();
    let modes = store.list_transport_modes();
    let standalone_list = build_standalone_env_views(gap_client, &cfg, &dp.engine);

    // Collect union of all known Gemini env IDs (scheduler nodes + bound credentials + transport prefs + standalone).
    let mut all_env_ids = std::collections::BTreeSet::<String>::new();
    for k in creds.keys() {
        all_env_ids.insert(k.clone());
    }
    for k in modes.keys() {
        all_env_ids.insert(k.clone());
    }
    for env in store.list_standalone_envs() {
        all_env_ids.insert(env.id);
    }
    for node in &dp.engine.config_snapshot().raw.nodes {
        if node.node_type == NodeType::GeminiEnv {
            all_env_ids.insert(node.node_id.to_string());
        }
    }

    let mut accounts = Map::new();
    for id in all_env_ids {
        let cred = creds.get(&id).cloned().unwrap_or_default();
        let mode = store.get_transport_mode(&id);
        let eff = store.resolve_effective_transport(&id, &cfg);
        let is_standalone = store.is_standalone_env(&id);
        accounts.insert(
            id,
            json!({
                "credential": cred,
                "transport_mode": mode.as_str(),
                "effective_transport": eff.as_str(),
                "standalone": is_standalone,
            }),
        );
    }

    let base_prefix = state
        .runtime_meta
        .base_url
        .as_deref()
        .unwrap_or("")
        .trim_end_matches('/');
    let ep = |p: &str| {
        if base_prefix.is_empty() {
            p.to_owned()
        } else {
            format!("{base_prefix}{p}")
        }
    };

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "runtime": "rust",
            "config": cfg.to_public_json(),
            "models": GOOGLE_AI_PLAN_MODELS,
            "ready_account_count": store.ready_account_ids().len(),
            "endpoints": {
                "base": ep("/v1/google-ai-plan"),
                "anthropic_messages": ep("/v1/google-ai-plan/v1/messages"),
                "openai_chat": ep("/v1/google-ai-plan/v1/chat/completions"),
                "openai_responses": ep("/v1/google-ai-plan/v1/responses"),
                "gemini_v1beta": ep("/v1/google-ai-plan/v1beta/models/{model}:streamGenerateContent"),
                "interactions": ep("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota"),
                "interactions_root": ep("/v1beta/interactions:createPerUserQuota"),
                "models": ep("/v1/google-ai-plan/v1/models"),
            },
            "accounts": accounts,
            "standalone_environments": standalone_list,
        })),
    )
        .into_response()
}

fn build_standalone_env_views(
    gap_client: &Arc<GoogleAiPlanClient>,
    cfg: &GoogleAiPlanConfig,
    engine: &scheduler_core::SchedulerEngine,
) -> Vec<Value> {
    let store = gap_client.store();
    let now_ms = engine.now_ms();
    store
        .list_standalone_envs()
        .into_iter()
        .map(|env| {
            let cred = store.get_credential_status(&env.id);
            let mode = store.get_transport_mode(&env.id);
            let eff = store.resolve_effective_transport(&env.id, cfg);
            let node_key = format!("gemini_env:{}", env.id);
            let live_reset = engine.node_live_quota_reset_7d_at_ms(&node_key);
            let (_, resolved_level, _) =
                store.resolve_standalone_schedule_tier(&env, live_reset, now_ms);
            let schedule_level_mode = if env.schedule_level.is_some() {
                "manual"
            } else {
                "auto"
            };
            json!({
                "id": env.id,
                "name": env.name,
                "proxy_id": env.proxy_id,
                "proxy_configured": env.proxy_url.is_some() || env.proxy_id.is_some(),
                "schedulable": env.schedulable,
                "schedule_level": resolved_level,
                "schedule_level_mode": schedule_level_mode,
                "weight": env.weight,
                "standalone": true,
                "transport_mode": mode.as_str(),
                "effective_transport": eff.as_str(),
                "credential": cred,
                "created_at_ms": env.created_at_ms,
                "updated_at_ms": env.updated_at_ms,
            })
        })
        .collect()
}

async fn read_json_body(req: Request) -> Result<Value, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), MAX_PANEL_BODY_BYTES)
        .await
        .map_err(|e| {
            panel_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                format!("read body: {e}"),
            )
        })?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        panel_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            format!("invalid JSON: {e}"),
        )
    })
}

async fn handle_panel_put_config(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let patch = body.get("config").unwrap_or(&body);

    // Serialize routing.json read-modify-write and target the authoritative `routing.json`
    // (`RuntimeViewStore::routing_file_path()` -> `KIN_ROUTING_FILE` -> `<project_root>/config/routing.json`,
    // falling back to legacy `<project_root>/src/config/routing.json` when only the legacy file exists).
    let _write_guard = ROUTING_FILE_WRITE_LOCK.lock();
    let routing_path = resolve_routing_file_path(state, dp);
    let mut root = match read_routing_for_update(&routing_path) {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            let mem_raw = dp.fleet_store.routing().raw.clone();
            if mem_raw.is_object() {
                mem_raw
            } else {
                json!({})
            }
        }
        Err(e) => {
            return panel_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("read routing.json failed: {e}"),
            );
        }
    };

    let current = GoogleAiPlanConfig::from_routing_json(&root);
    let updated = match current.apply_validated_patch(patch) {
        Ok(c) => c,
        Err(e) => return panel_error(StatusCode::BAD_REQUEST, "invalid_config", e),
    };

    if let Some(root_obj) = root.as_object_mut() {
        let gemini_entry = root_obj
            .entry("gemini".to_owned())
            .or_insert_with(|| json!({}));
        if !gemini_entry.is_object() {
            *gemini_entry = json!({});
        }
        if let Some(gemini_obj) = gemini_entry.as_object_mut() {
            match serde_json::to_value(&updated) {
                Ok(v) => {
                    gemini_obj.insert("official_forward".to_owned(), v);
                }
                Err(e) => {
                    return panel_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "serialize_failed",
                        e.to_string(),
                    );
                }
            }
        }
    }

    if let Some(parent) = routing_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return panel_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("create routing dir: {e}"),
            );
        }
    }
    let tmp_name = format!(
        ".routing.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp = routing_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);
    let serialized = match serde_json::to_vec_pretty(&root) {
        Ok(b) => b,
        Err(e) => {
            return panel_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialize_failed",
                e.to_string(),
            );
        }
    };
    if let Err(e) = std::fs::write(&tmp, &serialized) {
        return panel_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            format!("write temp routing.json failed: {e}"),
        );
    }
    set_routing_mode_0600_best_effort(&tmp);
    if let Err(e) = std::fs::rename(&tmp, &routing_path) {
        let _ = std::fs::remove_file(&tmp);
        return panel_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            format!("save routing.json failed: {e}"),
        );
    }
    set_routing_mode_0600_best_effort(&routing_path);

    dp.fleet_store.reload_routing_now();

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "config": updated.to_public_json(),
        })),
    )
        .into_response()
}

fn set_routing_mode_0600_best_effort(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn resolve_routing_file_path(state: &GatewayHttpState, dp: &GatewayDataPlane) -> PathBuf {
    if let Some(p) = dp.fleet_store.routing_file_path() {
        return p;
    }
    if let Ok(raw) = std::env::var("KIN_ROUTING_FILE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(root) = &state.runtime_meta.project_root {
        return crate::config::resolve_project_config_file(root, "routing.json");
    }
    crate::config::resolve_project_config_file(Path::new("."), "routing.json")
}

async fn handle_panel_create_standalone_env(
    dp: &GatewayDataPlane,
    gap_client: &Arc<GoogleAiPlanClient>,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw_id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("gap-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let existing = gap_client.store().get_standalone_env(&raw_id);
    if existing.is_none() {
        let collision_key = format!("gemini_env:{raw_id}");
        if dp
            .engine
            .config_snapshot()
            .get_node(collision_key.as_str())
            .is_some()
        {
            return panel_error(
                StatusCode::CONFLICT,
                "environment_id_conflict",
                format!(
                    "Account id '{raw_id}' already belongs to a CRAGGemini account; bind OAuth directly on that account instead"
                ),
            );
        }
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| existing.as_ref().map(|e| e.name.clone()))
        .unwrap_or_else(|| raw_id.clone());
    let proxy_id = if body.get("proxy_id").is_some() {
        body.get("proxy_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        existing.as_ref().and_then(|e| e.proxy_id.clone())
    };
    let proxy_url = if body.get("proxy_url").is_some() {
        body.get("proxy_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        existing.as_ref().and_then(|e| e.proxy_url.clone())
    };
    let schedulable = body
        .get("schedulable")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.schedulable));
    let schedule_level =
        resolve_upsert_schedule_level(&body, existing.as_ref().and_then(|e| e.schedule_level));
    let weight = body
        .get("weight")
        .and_then(Value::as_u64)
        .map(|v| v.clamp(1, 100) as u32)
        .unwrap_or_else(|| existing.as_ref().map_or(10, |e| e.weight));
    // Explicit custom group pool memberships (#4162 option 2). `null`/absent keeps the
    // stored value; an explicit array replaces it (empty array clears memberships).
    let pool_ids: Vec<String> = if let Some(arr) = body.get("pool_ids").and_then(Value::as_array) {
        arr.iter()
            .filter_map(|v| v.as_str())
            .map(str::to_owned)
            .collect()
    } else {
        existing
            .as_ref()
            .map_or_else(Vec::new, |e| e.pool_ids.clone())
    };

    let env = StandaloneGoogleAiPlanEnv {
        id: raw_id,
        name,
        proxy_id,
        proxy_url,
        schedulable,
        schedule_level,
        weight,
        pool_ids,
        created_at_ms: existing.as_ref().map_or(0, |e| e.created_at_ms),
        updated_at_ms: 0,
    };

    match gap_client.store().upsert_standalone_env(env).await {
        Ok(saved) => {
            gap_client
                .store()
                .sync_standalone_envs_to_scheduler(&dp.engine);
            let cred = gap_client.store().get_credential_status(&saved.id);
            let node_key = format!("gemini_env:{}", saved.id);
            let live_reset = dp.engine.node_live_quota_reset_7d_at_ms(&node_key);
            let (_, resolved_level, _) = gap_client.store().resolve_standalone_schedule_tier(
                &saved,
                live_reset,
                dp.engine.now_ms(),
            );
            let schedule_level_mode = if saved.schedule_level.is_some() {
                "manual"
            } else {
                "auto"
            };
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "environment": {
                        "id": saved.id,
                        "name": saved.name,
                        "proxy_id": saved.proxy_id,
                        "proxy_configured": saved.proxy_url.is_some() || saved.proxy_id.is_some(),
                        "schedulable": saved.schedulable,
                        "schedule_level": resolved_level,
                        "schedule_level_mode": schedule_level_mode,
                        "weight": saved.weight,
                        "standalone": true,
                        "transport_mode": gap_client.store().get_transport_mode(&saved.id).as_str(),
                        "credential": cred,
                    }
                })),
            )
                .into_response()
        }
        Err(e) => panel_error(StatusCode::BAD_REQUEST, "invalid_environment", e),
    }
}

fn resolve_upsert_schedule_level(body: &Value, existing: Option<u16>) -> Option<u16> {
    let requested_mode = body
        .get("schedule_level_mode")
        .and_then(Value::as_str)
        .map(str::trim);
    let parsed_level = body
        .get("schedule_level")
        .and_then(Value::as_u64)
        .map(|v| v.clamp(1, 10) as u16);
    if requested_mode.is_some_and(|m| m.eq_ignore_ascii_case("auto")) {
        return None;
    }
    if requested_mode.is_some_and(|m| m.eq_ignore_ascii_case("manual")) {
        return parsed_level.or(existing).or(Some(5));
    }
    if let Some(raw_level) = body.get("schedule_level") {
        if raw_level.is_null() {
            return None;
        }
        if let Some(v) = parsed_level {
            return Some(v);
        }
    }
    existing
}

async fn handle_panel_set_transport(
    dp: &GatewayDataPlane,
    gap_client: &Arc<GoogleAiPlanClient>,
    env_id: &str,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw_mode = body
        .get("transport_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(mode) = GoogleAiPlanTransportMode::parse_str(raw_mode) else {
        return panel_error(
            StatusCode::BAD_REQUEST,
            "invalid_transport_mode",
            "transport_mode must be inherit, craggemini, google_ai_plan, or auto_fallback",
        );
    };
    if let Err(e) = gap_client.store().set_transport_mode(env_id, mode).await {
        return panel_error(StatusCode::BAD_REQUEST, "set_transport_failed", e);
    }
    gap_client
        .store()
        .sync_standalone_envs_to_scheduler(&dp.engine);
    let cfg = gap_client.current_config();
    let eff = gap_client.store().resolve_effective_transport(env_id, &cfg);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "env_id": env_id,
            "transport_mode": mode.as_str(),
            "effective_transport": eff.as_str(),
        })),
    )
        .into_response()
}

async fn handle_panel_oauth_start(
    gap_client: &Arc<GoogleAiPlanClient>,
    env_id: &str,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let explicit_proxy = body
        .get("proxy_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let proxy_url = match gap_client
        .store()
        .resolve_proxy_url_fresh(env_id, explicit_proxy)
        .await
    {
        Ok(p) => p,
        Err(e) => return panel_error(StatusCode::BAD_REQUEST, "invalid_proxy", e),
    };
    let cfg = gap_client.current_config();
    let client_for_cb = Arc::clone(gap_client);
    match gap_client
        .store()
        .start_oauth_login(
            env_id,
            &cfg,
            move |p| client_for_cb.http_client_for_proxy(p),
            proxy_url,
        )
        .await
    {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(e) => map_oauth_panel_error(e),
    }
}

async fn handle_panel_oauth_complete(
    dp: &GatewayDataPlane,
    gap_client: &Arc<GoogleAiPlanClient>,
    env_id: &str,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let callback_url = body
        .get("callback_url")
        .or_else(|| body.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let client_for_cb = Arc::clone(gap_client);
    match gap_client
        .store()
        .complete_oauth_login(env_id, session_id, callback_url, |p| {
            client_for_cb.http_client_for_proxy(p)
        })
        .await
    {
        Ok(session) => {
            gap_client
                .store()
                .sync_standalone_envs_to_scheduler(&dp.engine);
            let cred = gap_client.store().get_credential_status(env_id);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "session": session,
                    "credential": cred,
                })),
            )
                .into_response()
        }
        Err(e) => map_oauth_panel_error(e),
    }
}

async fn handle_panel_oauth_refresh(
    dp: &GatewayDataPlane,
    gap_client: &Arc<GoogleAiPlanClient>,
    env_id: &str,
) -> Response {
    let proxy_url = match gap_client
        .store()
        .resolve_proxy_url_fresh(env_id, None)
        .await
    {
        Ok(p) => p,
        Err(e) => return panel_error(StatusCode::BAD_REQUEST, "invalid_proxy", e),
    };
    let http_client = match gap_client.http_client_for_proxy(proxy_url.as_deref()) {
        Ok(c) => c,
        Err(e) => return panel_error(StatusCode::BAD_REQUEST, "proxy_client_failed", e),
    };
    let cfg = gap_client.current_config();
    match gap_client
        .store()
        .get_valid_access_token(env_id, &http_client, &cfg, true)
        .await
    {
        Ok(_) => {
            gap_client
                .store()
                .sync_standalone_envs_to_scheduler(&dp.engine);
            let cred = gap_client.store().get_credential_status(env_id);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "env_id": env_id,
                    "credential": cred,
                })),
            )
                .into_response()
        }
        Err(e) => map_oauth_panel_error(e),
    }
}

async fn handle_panel_test_chat(
    gap_client: &Arc<GoogleAiPlanClient>,
    env_id: &str,
    req: Request,
) -> Response {
    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gemini-4-hydrogen");
    let prompt = body
        .get("prompt")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Reply with a single word: OK");
    let thinking_level = body
        .get("thinking_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let res = gap_client
        .run_test_chat(env_id, model, prompt, thinking_level, None)
        .await;
    let status = if res.ok {
        StatusCode::OK
    } else {
        StatusCode::from_u16(res.status.unwrap_or(502)).unwrap_or(StatusCode::BAD_GATEWAY)
    };
    (status, Json(res)).into_response()
}

fn map_oauth_panel_error(err: GoogleAiPlanOAuthError) -> Response {
    match err {
        GoogleAiPlanOAuthError::StateMismatch => panel_error(
            StatusCode::BAD_REQUEST,
            "oauth_state_mismatch",
            "Sign-in state mismatch",
        ),
        GoogleAiPlanOAuthError::Canceled => panel_error(
            StatusCode::BAD_REQUEST,
            "oauth_canceled",
            "Sign-in was canceled",
        ),
        GoogleAiPlanOAuthError::InvalidInput(msg) => {
            panel_error(StatusCode::BAD_REQUEST, "invalid_input", msg)
        }
        GoogleAiPlanOAuthError::ReauthRequired(msg) => {
            panel_error(StatusCode::UNAUTHORIZED, "reauth_required", msg)
        }
        other => panel_error(StatusCode::BAD_GATEWAY, "oauth_error", other.to_string()),
    }
}

fn percent_decode_segment(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod first_byte_window_tests {
    use super::streaming_first_byte_window;
    use std::time::Duration;

    #[test]
    fn streaming_attempt_keeps_full_header_timeout_past_the_retry_budget() {
        let now = tokio::time::Instant::now();
        let req_deadline = now + Duration::from_millis(120_000);
        let (fb, deadline) = streaming_first_byte_window(true, 180_000, req_deadline, now);
        assert_eq!(fb, Duration::from_millis(180_000));
        assert_eq!(deadline, now + Duration::from_millis(180_000));

        // 100s already spent in retries: the next streaming attempt still gets 180s.
        let later = now + Duration::from_millis(100_000);
        let (fb, deadline) = streaming_first_byte_window(true, 180_000, req_deadline, later);
        assert_eq!(fb, Duration::from_millis(180_000));
        assert_eq!(deadline, later + Duration::from_millis(180_000));

        // Non-streaming keeps the request budget.
        let (fb, deadline) = streaming_first_byte_window(false, 180_000, req_deadline, later);
        assert_eq!(fb, Duration::from_millis(20_000));
        assert_eq!(deadline, req_deadline);
    }

    #[test]
    fn native_interactions_usage_populates_cost_breakdown_owner_and_observability() {
        use super::*;
        use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
        use gateway_store::{
            ApiEndpointRecord, AuthStore, ConcurrencyPermit, CredentialLifecycleDelta, DrainStats,
            EvidenceCaptureInput, FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow,
            RequestDebugRow, RoutingSnapshot, SidebandObservabilitySink, StoreError,
            VmRuntimeRecord,
        };
        use gateway_upstream::{
            AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient,
            FailoverRunner, PriceCatalog,
        };
        use scheduler_core::{EngineOptions, SchedulerEngine};
        use scheduler_proto::{
            BootstrapRequest, ConfigSnapshot, NodeCapacityConfig, Provider, Role, WeightTierMode,
        };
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

        struct StubAuth;
        #[async_trait::async_trait]
        impl AuthStore for StubAuth {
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
            async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct CaptureSink {
            rows: Mutex<Vec<UsageLogRow>>,
        }
        #[async_trait::async_trait]
        impl LogSink for CaptureSink {
            fn enqueue_usage(&self, row: UsageLogRow) {
                self.rows.lock().unwrap().push(row);
            }
            fn enqueue_attempt(&self, _: RequestAttemptRow) {}
            fn enqueue_debug(&self, _: RequestDebugRow) {}
            fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
            fn clear_inflight(&self, _: &str) {}
            async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
                Ok(DrainStats::default())
            }
        }

        #[derive(Default)]
        struct CaptureObs {
            deltas: Mutex<Vec<CredentialLifecycleDelta>>,
        }
        #[async_trait::async_trait]
        impl SidebandObservabilitySink for CaptureObs {
            fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta) {
                self.deltas.lock().unwrap().push(delta);
            }
            fn record_evidence_capture(&self, _: EvidenceCaptureInput) {}
            async fn flush(&self) -> Result<usize, StoreError> {
                Ok(0)
            }
        }

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-gap-test"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:env-test-1"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("env-test-1"),
                    provider: Provider::Google,
                    protocol: Some(CompactString::const_new("gemini")),
                    owner_id: Some(CompactString::const_new("tenant-owner-9")),
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig::default(),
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

        let auth: Arc<dyn AuthStore> = Arc::new(StubAuth);
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(StubFleet);
        let sink = Arc::new(CaptureSink::default());
        let sink_dyn: Arc<dyn LogSink> = sink.clone();
        let obs = Arc::new(CaptureObs::default());
        let obs_dyn: Arc<dyn SidebandObservabilitySink> = obs.clone();
        let crag = Arc::new(CragUdsClient::new(
            std::env::temp_dir(),
            fleet.clone(),
            Arc::new(AllowLicense),
        ));
        let failover = Arc::new(FailoverRunner::new(
            engine.clone(),
            auth.clone(),
            fleet.clone(),
            sink_dyn.clone(),
            Arc::new(NoopPreDispatchGate),
            crag.clone(),
            Arc::new(ApiDirectClient::default()),
        ));
        let dp = GatewayDataPlane {
            engine,
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink: sink_dyn,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: Some(obs_dyn),
        };
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key-gap-1"),
            owner_id: Some(CompactString::const_new("user-gap-1")),
            rate_multiplier: 1.0,
            ..Default::default()
        };

        let handoff = enqueue_and_stage_native_interactions_usage(
            &dp,
            &api_key,
            "req-gap-1",
            "/v1beta/interactions:createPerUserQuota",
            "env-test-1",
            "gemini-2.5-pro",
            false,
            200,
            "verified",
            Instant::now(),
            (10_000, 2_000, 4_000),
            Some("127.0.0.1"),
            None,
        );
        assert!(handoff.is_some());

        let rows = sink.rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row.input_cost.unwrap_or(0.0) > 0.0);
        assert!(row.output_cost.unwrap_or(0.0) > 0.0);
        assert!(row.cache_read_cost.unwrap_or(0.0) > 0.0);
        assert_eq!(row.cache_creation_cost, Some(0.0));
        assert_eq!(row.web_search_cost, Some(0.0));
        assert_eq!(row.long_context, Some(0));
        assert_eq!(row.speed.as_deref(), Some("standard"));
        assert_eq!(row.vm_owner_user_id.as_deref(), Some("tenant-owner-9"));

        let lc_deltas = obs.deltas.lock().unwrap();
        assert_eq!(lc_deltas.len(), 1);
        assert_eq!(lc_deltas[0].slot_id, "gemini:env-test-1");
        assert_eq!(
            lc_deltas[0].owner_user_id.as_deref(),
            Some("tenant-owner-9")
        );
        assert!(lc_deltas[0].total_cost > 0.0);
    }

    #[test]
    fn resolve_upsert_schedule_level_honors_explicit_mode_over_null_level() {
        use super::resolve_upsert_schedule_level;
        use serde_json::json;

        // Explicit manual mode with null or missing schedule_level must stay manual (not silently flip to auto).
        assert_eq!(
            resolve_upsert_schedule_level(
                &json!({ "schedule_level_mode": "manual", "schedule_level": null }),
                None,
            ),
            Some(5)
        );
        assert_eq!(
            resolve_upsert_schedule_level(
                &json!({ "schedule_level_mode": "MANUAL", "schedule_level": null }),
                Some(8),
            ),
            Some(8)
        );
        assert_eq!(
            resolve_upsert_schedule_level(
                &json!({ "schedule_level_mode": "manual", "schedule_level": 12 }),
                None,
            ),
            Some(10)
        );
        // Explicit auto mode always clears manual override even if numeric level is also sent.
        assert_eq!(
            resolve_upsert_schedule_level(
                &json!({ "schedule_level_mode": "auto", "schedule_level": 7 }),
                Some(7),
            ),
            None
        );
        assert_eq!(
            resolve_upsert_schedule_level(&json!({ "schedule_level_mode": "AUTO" }), Some(6)),
            None
        );
        // Without explicit mode: null clears to auto, number sets manual, absent preserves existing.
        assert_eq!(
            resolve_upsert_schedule_level(&json!({ "schedule_level": null }), Some(7)),
            None
        );
        assert_eq!(
            resolve_upsert_schedule_level(&json!({ "schedule_level": 3 }), None),
            Some(3)
        );
        assert_eq!(resolve_upsert_schedule_level(&json!({}), Some(7)), Some(7));
        assert_eq!(resolve_upsert_schedule_level(&json!({}), None), None);
    }
}
