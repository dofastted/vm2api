//! Account quota peek endpoint (`GET /v1/usage`).

use super::{parse_iso_timestamp, parse_query_params, resolve_pool_for_models_or_usage};
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, authenticate_and_peek_quota, current_time_ms,
    localized_error_response,
};
use axum::Json;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::WireProtocol;
use gateway_store::{ApiKeyAuthRecord, FleetSnapshotStore, NO_ELIGIBLE_NODE_SENTINEL};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, ModelFamily, NodeKey, NodeType,
    PoolBindingMode, PoolConfig, Provider, ScheduleError, SelectedNodeInfo,
};
use serde_json::{Value, json};
use std::collections::HashSet;

// ============================================================================
// Account Usage Peek (`GET /v1/usage`, `src/lib/protocol/user-count-tokens.mjs`)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UsagePlatformParam {
    Any,
    Anthropic,
    OpenAi,
}

fn parse_usage_platform_param(query: Option<&str>) -> Result<UsagePlatformParam, ()> {
    let q = parse_query_params(query);
    let raw = q
        .get("platform")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if raw.is_empty() {
        return Ok(UsagePlatformParam::Any);
    }
    match raw.as_str() {
        "claude" | "anthropic" | "cc" => Ok(UsagePlatformParam::Anthropic),
        "openai" | "codex" | "gpt" | "cx" => Ok(UsagePlatformParam::OpenAi),
        _ => Err(()),
    }
}

fn parse_reset_ms(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    if let Some(n) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        return Some(if n < 10_000_000_000.0 {
            (n * 1_000.0) as u64
        } else {
            n as u64
        });
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<f64>() {
        if n.is_finite() && n > 0.0 {
            return Some(if n < 10_000_000_000.0 {
                (n * 1_000.0) as u64
            } else {
                n as u64
            });
        }
    }
    parse_iso_timestamp(s).map(|(_, ms)| ms)
}

fn to_percent_used(val: Option<&Value>) -> Option<f64> {
    let n = val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })?;
    if !n.is_finite() {
        return None;
    }
    if n < 0.0 {
        return Some(0.0);
    }
    if n <= 1.0 {
        return Some((n * 10_000.0).round() / 100.0);
    }
    Some(n.min(100.0))
}

fn build_public_usage_window(win: Option<&Value>, now_ms: u64) -> Value {
    let Some(obj) = win.and_then(Value::as_object) else {
        return Value::Null;
    };
    let reset_val = obj.get("reset").or_else(|| obj.get("resets_at"));
    let elapsed = parse_reset_ms(reset_val).is_some_and(|r| r <= now_ms);
    let utilization = if elapsed {
        Some(0.0)
    } else {
        to_percent_used(obj.get("utilization"))
    };
    let status = if elapsed {
        Some("active")
    } else {
        obj.get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let resets_at = reset_val.and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(Value::String(s.clone())),
        Value::Number(n) => Some(Value::Number(n.clone())),
        _ => None,
    });
    if utilization.is_none() && status.is_none() && resets_at.is_none() {
        return Value::Null;
    }
    json!({
        "utilization": utilization,
        "status": status,
        "resets_at": resets_at,
    })
}

fn extract_claude_windows_from_extra(extra: &Value, now_ms: u64) -> (Value, Value) {
    let headers = extra
        .get("unified")
        .and_then(|u| u.get("headers"))
        .or_else(|| extra.get("headers"));
    let w5 = build_public_usage_window(headers.and_then(|h| h.get("5h")), now_ms);
    let w7 = build_public_usage_window(headers.and_then(|h| h.get("7d")), now_ms);
    (w5, w7)
}

fn extract_codex_windows_from_vm_or_extra(
    extra: Option<&Value>,
    vm_json: Option<&Value>,
    now_ms: u64,
) -> (Value, Value) {
    let quota_obj = vm_json
        .and_then(|v| v.get("codex"))
        .and_then(|c| c.get("usage"))
        .and_then(|u| u.get("quota"))
        .or_else(|| {
            vm_json
                .and_then(|v| v.get("codex"))
                .and_then(|c| c.get("extra"))
        })
        .or(extra);
    let w5 = build_public_usage_window(
        quota_obj.and_then(|q| q.get("5h").or_else(|| q.get("primary_window"))),
        now_ms,
    );
    let w7 = build_public_usage_window(
        quota_obj.and_then(|q| q.get("7d").or_else(|| q.get("secondary_window"))),
        now_ms,
    );
    (w5, w7)
}

fn usage_protocol_str_to_family(raw: &str) -> Option<ModelFamily> {
    let p = raw.trim().to_ascii_lowercase();
    if p.is_empty() {
        return None;
    }
    if p == "anthropic" || p == "claude" || p.contains("anthropic") || p.contains("claude") {
        Some(ModelFamily::Claude)
    } else if p == "openai"
        || p == "openai_auto"
        || p == "responses"
        || p == "chat"
        || p == "codex"
        || p.contains("openai")
        || p.contains("responses")
    {
        Some(ModelFamily::Openai)
    } else if p == "google" || p == "gemini" || p.contains("google") || p.contains("gemini") {
        Some(ModelFamily::Gemini)
    } else {
        None
    }
}

fn usage_node_family(node: &BackendNodeConfig) -> Option<ModelFamily> {
    match node.node_type {
        NodeType::ClaudeVm => Some(ModelFamily::Claude),
        NodeType::CodexVm => Some(ModelFamily::Openai),
        NodeType::GeminiEnv => Some(ModelFamily::Gemini),
        NodeType::ApiEndpoint => node
            .protocol
            .as_deref()
            .and_then(usage_protocol_str_to_family)
            .or(match node.provider {
                Provider::Anthropic => Some(ModelFamily::Claude),
                Provider::Openai => Some(ModelFamily::Openai),
                Provider::Google => Some(ModelFamily::Gemini),
                Provider::ApiCustom => None,
            }),
    }
}

pub(super) fn usage_candidate_families(
    wanted: UsagePlatformParam,
    group_type: &str,
    bound_pool: Option<&PoolConfig>,
    snap_nodes: &[BackendNodeConfig],
) -> Vec<(ModelFamily, &'static str, &'static str)> {
    const CLAUDE: (ModelFamily, &str, &str) = (
        ModelFamily::Claude,
        "__virtual_claude__",
        "anthropic.messages",
    );
    const OPENAI: (ModelFamily, &str, &str) =
        (ModelFamily::Openai, "__virtual_codex__", "openai.responses");
    const GEMINI: (ModelFamily, &str, &str) =
        (ModelFamily::Gemini, "__virtual_gemini__", "google.gemini");

    match wanted {
        UsagePlatformParam::Anthropic => return vec![CLAUDE],
        UsagePlatformParam::OpenAi => return vec![OPENAI],
        UsagePlatformParam::Any => {}
    }

    let mut families = match group_type {
        "anthropic" => vec![CLAUDE],
        "openai" => vec![OPENAI],
        "gemini" => vec![GEMINI],
        _ => vec![CLAUDE, OPENAI, GEMINI],
    };

    if let Some(pool) = bound_pool {
        let mut pool_families: HashSet<ModelFamily> = HashSet::new();
        for member in pool.members.iter().filter(|m| m.enabled) {
            if let Some(node) = snap_nodes
                .iter()
                .find(|n| n.enabled && n.node_key == member.node_key)
            {
                if let Some(fam) = usage_node_family(node) {
                    pool_families.insert(fam);
                }
            }
        }
        if !pool_families.is_empty() {
            families.retain(|(fam, _, _)| pool_families.contains(fam));
        }
    }

    families
}

fn push_unique_usage_node_key(keys: &mut Vec<NodeKey>, nk: NodeKey) {
    if !keys.contains(&nk) {
        keys.push(nk);
    }
}

fn endpoint_node_key_for_usage(
    ep_id: &str,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) -> Option<NodeKey> {
    let bare_id = ep_id
        .split_once(':')
        .map(|(_, id)| id)
        .unwrap_or(ep_id)
        .trim();
    if bare_id.is_empty() {
        return None;
    }
    if let Some(ep) = fleet_store.get_api_endpoint(bare_id) {
        if !ep.enabled || usage_protocol_str_to_family(&ep.protocol) != Some(family) {
            return None;
        }
        return Some(if !ep.node_key.is_empty() {
            ep.node_key.clone()
        } else {
            CompactString::from(format!("api_endpoint:{}", ep.id))
        });
    }
    if let Some(node) = snap_nodes.iter().find(|n| {
        n.node_type == NodeType::ApiEndpoint && (n.node_id == bare_id || n.node_key == ep_id)
    }) {
        if !node.enabled || usage_node_family(node) != Some(family) {
            return None;
        }
        return Some(node.node_key.clone());
    }
    Some(if ep_id.contains(':') {
        CompactString::from(ep_id)
    } else {
        CompactString::from(format!("api_endpoint:{bare_id}"))
    })
}

fn push_matching_usage_endpoints(
    keys: &mut Vec<NodeKey>,
    pins: Option<&[CompactString]>,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) {
    match pins {
        Some(ep_ids) => {
            for ep_id in ep_ids {
                if let Some(nk) =
                    endpoint_node_key_for_usage(ep_id.as_str(), family, fleet_store, snap_nodes)
                {
                    push_unique_usage_node_key(keys, nk);
                }
            }
        }
        None => {
            for ep in fleet_store.list_api_endpoints() {
                if !ep.enabled || usage_protocol_str_to_family(&ep.protocol) != Some(family) {
                    continue;
                }
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_usage_node_key(keys, nk);
            }
            for node in snap_nodes {
                if node.node_type == NodeType::ApiEndpoint
                    && node.enabled
                    && usage_node_family(node) == Some(family)
                {
                    push_unique_usage_node_key(keys, node.node_key.clone());
                }
            }
        }
    }
}

pub(super) fn resolve_usage_allowed_node_keys(
    api_key: &ApiKeyAuthRecord,
    family: ModelFamily,
    fleet_store: &dyn FleetSnapshotStore,
    snap_nodes: &[BackendNodeConfig],
) -> Vec<NodeKey> {
    let cat = api_key.effective_category();
    if cat == "api" {
        let mut keys = Vec::new();
        push_matching_usage_endpoints(
            &mut keys,
            api_key.constrained_endpoint_pins().as_deref(),
            family,
            fleet_store,
            snap_nodes,
        );
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    if family == ModelFamily::Gemini {
        let Some(gem_envs) = api_key.constrained_gemini_env_pins() else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        for env_id in gem_envs {
            let nk = if env_id.contains(':') {
                env_id
            } else {
                CompactString::from(format!("gemini_env:{env_id}"))
            };
            push_unique_usage_node_key(&mut keys, nk);
        }
        if cat == "all" {
            push_matching_usage_endpoints(
                &mut keys,
                api_key.constrained_endpoint_pins().as_deref(),
                family,
                fleet_store,
                snap_nodes,
            );
        }
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    let Some(vm_ids) = api_key.constrained_vm_pins() else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let default_prefix = if family == ModelFamily::Openai {
        "codex_vm"
    } else {
        "claude_vm"
    };
    for vm in vm_ids {
        if vm.contains(':') {
            push_unique_usage_node_key(&mut keys, vm);
            continue;
        }
        if let Some(rec) = fleet_store.get_vm(vm.as_str()) {
            if !rec.node_key.is_empty() {
                push_unique_usage_node_key(&mut keys, rec.node_key.clone());
                continue;
            }
        }
        if let Some(ep) = fleet_store.get_api_endpoint(vm.as_str()) {
            if ep.enabled && usage_protocol_str_to_family(&ep.protocol) == Some(family) {
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_usage_node_key(&mut keys, nk);
            }
            continue;
        }
        push_unique_usage_node_key(
            &mut keys,
            CompactString::from(format!("{default_prefix}:{vm}")),
        );
    }
    if cat == "all" {
        push_matching_usage_endpoints(
            &mut keys,
            api_key.constrained_endpoint_pins().as_deref(),
            family,
            fleet_store,
            snap_nodes,
        );
    }
    if keys.is_empty() {
        keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
    }
    keys
}

pub(super) fn resolve_api_endpoint_usage_platform(
    ep: Option<&gateway_store::ApiEndpointRecord>,
    provider: Provider,
) -> &'static str {
    let ep_family = ep
        .and_then(|e| usage_protocol_str_to_family(&e.protocol))
        .or(match provider {
            Provider::Anthropic => Some(ModelFamily::Claude),
            Provider::Openai => Some(ModelFamily::Openai),
            Provider::Google => Some(ModelFamily::Gemini),
            Provider::ApiCustom => None,
        });
    match ep_family {
        Some(ModelFamily::Claude) => "anthropic",
        Some(ModelFamily::Openai) => "openai",
        Some(ModelFamily::Gemini) => "gemini",
        _ => "api",
    }
}

async fn build_usage_response_for_selected_node(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    sel: &SelectedNodeInfo,
    now_ms: u64,
) -> Response {
    match sel.node_type {
        NodeType::ClaudeVm => {
            let vm_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(vm_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(vm_id))
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            let (w5, w7) = extract_claude_windows_from_extra(&extra, now_ms);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "extra",
                    "platform": "anthropic",
                })),
            )
                .into_response()
        }
        NodeType::CodexVm => {
            let vm_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(vm_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(vm_id))
                .await
                .ok()
                .flatten();
            let vm_file_json = state
                .runtime_meta
                .project_root
                .as_ref()
                .and_then(|root| {
                    std::fs::read_to_string(root.join("vms").join(format!("{vm_id}.json"))).ok()
                })
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let (w5, w7) = extract_codex_windows_from_vm_or_extra(
                extra.as_ref(),
                vm_file_json.as_ref(),
                now_ms,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "codex",
                    "platform": "openai",
                })),
            )
                .into_response()
        }
        NodeType::GeminiEnv => {
            let env_id = sel.node_id.as_str();
            let vm_rec = dp.fleet_store.get_vm(env_id);
            let acct_id = vm_rec.as_ref().and_then(|v| v.account_id.as_deref());
            let extra = dp
                .auth_store
                .load_account_extra_json(acct_id, Some(env_id))
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null);
            let (w5, w7) = extract_claude_windows_from_extra(&extra, now_ms);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": w5,
                    "seven_day": w7,
                    "source": "gemini",
                    "platform": "gemini",
                })),
            )
                .into_response()
        }
        NodeType::ApiEndpoint => {
            let ep = dp.fleet_store.get_api_endpoint(sel.node_id.as_str());
            let platform = resolve_api_endpoint_usage_platform(ep.as_deref(), sel.provider);
            (
                StatusCode::OK,
                Json(json!({
                    "unit": "percent_used",
                    "five_hour": Value::Null,
                    "seven_day": Value::Null,
                    "source": "api_endpoint",
                    "platform": platform,
                })),
            )
                .into_response()
        }
    }
}

pub(super) fn resolve_usage_explain_pool_id(
    api_key: &ApiKeyAuthRecord,
    bound_pool: Option<&PoolConfig>,
    requested_pool_hdr: Option<&str>,
    family: ModelFamily,
    default_pool: &'static str,
    has_virtual_api_pool: bool,
) -> scheduler_proto::PoolId {
    if let Some(pool) = bound_pool {
        return pool.id.clone();
    }
    if let Some(req_pool) = api_key.resolve_requested_pool_id(requested_pool_hdr) {
        return req_pool;
    }
    let key_cat = api_key.effective_category();
    let prefer_virtual_api = key_cat == "api"
        || (has_virtual_api_pool
            && key_cat == "all"
            && api_key.is_resource_tier()
            && api_key
                .constrained_endpoint_pins()
                .as_ref()
                .is_some_and(|eps| !eps.is_empty())
            && if family == ModelFamily::Gemini {
                api_key
                    .constrained_gemini_env_pins()
                    .as_ref()
                    .is_some_and(Vec::is_empty)
            } else {
                api_key
                    .constrained_vm_pins()
                    .as_ref()
                    .is_some_and(Vec::is_empty)
            });
    if prefer_virtual_api {
        CompactString::const_new("__virtual_api__")
    } else {
        CompactString::from(default_pool)
    }
}

pub async fn handle_user_usage(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let api_key = match authenticate_and_peek_quota(
        dp,
        state.rate_limiter.as_ref(),
        headers,
        uri,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };

    let wanted = match parse_usage_platform_param(uri.query()) {
        Ok(w) => w,
        Err(()) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_platform",
                        "message": "platform 只能是 claude 或 openai",
                        "param": "platform",
                    }
                })),
            )
                .into_response();
        }
    };

    let group_type = api_key.effective_group_type();
    if wanted == UsagePlatformParam::Anthropic && !matches!(group_type, "all" | "anthropic") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }
    if wanted == UsagePlatformParam::OpenAi && !matches!(group_type, "all" | "openai") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }

    let snap = dp.engine.config_snapshot();
    let (_, bound_pool) = match resolve_pool_for_models_or_usage(&api_key, headers, &snap.raw.pools)
    {
        Ok(v) => v,
        Err((status, code, message)) => {
            return localized_error_response(WireProtocol::OpenAiResponses, status, code, message);
        }
    };

    let afo_buyer_scope = dp.fleet_store.afo_runtime().resolve_buyer_scope(
        &api_key,
        &dp.fleet_store.list_vms(),
        &dp.fleet_store.list_api_endpoints(),
    );
    let (default_owner_id_opt, default_owner_strict) = api_key.resolve_scheduler_owner_scope(false);
    let has_virtual_api_pool = dp.engine.has_pool("__virtual_api__");
    let candidate_families =
        usage_candidate_families(wanted, group_type, bound_pool, &snap.raw.nodes);
    let initial_default_pool = if api_key.effective_category() == "api" {
        "__virtual_api__"
    } else {
        candidate_families
            .first()
            .map(|(_, p, _)| *p)
            .unwrap_or("__virtual_claude__")
    };
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&CompactString::from(initial_default_pool));
    let requested_pool_hdr = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let run_explain = |family: ModelFamily, default_pool: &'static str, protocol: &'static str| {
        let origin_pool_id = resolve_usage_explain_pool_id(
            &api_key,
            bound_pool,
            requested_pool_hdr,
            family,
            default_pool,
            has_virtual_api_pool,
        );
        let req_id = CompactString::from(format!("usage_{:x}", current_time_ms()));
        let session_id = headers
            .get("x-session-id")
            .or_else(|| headers.get("x-claude-code-session-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .unwrap_or_else(|| CompactString::from(format!("usage_sess_{:x}", current_time_ms())));
        let (allowed_node_keys, owner_id_opt, owner_strict) =
            if let Some(ref scope) = afo_buyer_scope {
                let (owner, strict) = scope.resolve_scheduler_owner_scope(family);
                (scope.resolve_allowed_node_keys(family), owner, strict)
            } else {
                let is_managed_pool = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
                    || !allowed_pool_ids.is_empty();
                let allowed: Vec<NodeKey> = if !is_managed_pool {
                    resolve_usage_allowed_node_keys(
                        &api_key,
                        family,
                        dp.fleet_store.as_ref(),
                        &snap.raw.nodes,
                    )
                } else {
                    Vec::new()
                };
                (allowed, default_owner_id_opt.clone(), default_owner_strict)
            };
        let scope = ApiKeyScope {
            resource_routes: Vec::new(),
            image_model_ids: None,
            api_key_id: api_key.id.clone(),
            pool_binding_mode,
            default_pool_id: default_pool_id.clone(),
            allowed_pool_ids: allowed_pool_ids.clone(),
            allowed_models: api_key.allowed_models.clone(),
            owner_id: owner_id_opt,
            strict_tenant_only: owner_strict,
            allowed_node_keys,
        };
        let (origin_pool_id, scope) = if api_key.has_resource_scope() {
            let routes =
                api_key.resource_routes(&snap.raw, requested_pool_hdr, Some(family), false);
            api_key.resource_scheduler_scope(routes, scope)
        } else {
            (origin_pool_id, scope)
        };
        AcquireRequest {
            request_id: req_id,
            attempt_no: 1,
            controller_epoch: dp.failover.config().controller_epoch.clone(),
            min_config_version: dp.failover.config().min_config_version,
            origin_pool_id,
            jev_downgrade_pool_id: None,
            api_key_scope: scope,
            model: CompactString::const_new(""),
            model_family: family,
            protocol: CompactString::from(protocol),
            machine_id: None,
            session_id,
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: true,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: true,
            session_affinity_first: true,
            continuing_node_keys: Vec::new(),
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        }
    };

    let now_ms = current_time_ms();
    let mut last_err: Option<ScheduleError> = None;

    for (family, default_pool, protocol) in candidate_families {
        let request = run_explain(family, default_pool, protocol);
        if api_key.has_resource_scope() && request.origin_pool_id.is_empty() {
            if wanted == UsagePlatformParam::Any {
                continue;
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                403,
                "pool_forbidden",
                "No authorized resources for this platform",
            );
        }
        match dp.engine.explain(request).await {
            Ok(exp) => {
                if let Some(sel) = exp.selected_node {
                    return build_usage_response_for_selected_node(state, dp, &sel, now_ms).await;
                }
            }
            Err(e) => {
                if last_err.is_none() || wanted != UsagePlatformParam::Any {
                    last_err = Some(e);
                }
            }
        }
    }

    if let Some(sched_err) = last_err {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            sched_err.http_status_code(),
            sched_err.code().as_str(),
            sched_err.to_string(),
        );
    }
    localized_error_response(
        WireProtocol::OpenAiResponses,
        503,
        "no_eligible_accounts",
        "No eligible accounts available",
    )
}
