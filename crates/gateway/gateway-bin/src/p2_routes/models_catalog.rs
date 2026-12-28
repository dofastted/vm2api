//! Model catalog endpoints (`GET /v1/models`, `/models`, `/v1beta/models`, and single-model `GET`).

use super::percent_decode;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, authenticate_and_peek_quota, localized_error_response,
};
use axum::Json;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::WireProtocol;
use gateway_proto::is_claude_56_model_id;
use gateway_store::ApiKeyAuthRecord;
use scheduler_proto::{BackendNodeConfig, NodeKey, NodeType, PoolBindingMode, PoolConfig};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_sched_helpers::dataplane::catalog::build_parity_entry;

// ============================================================================
// Models Catalog (`GET /v1/models`, `/models`, `/v1beta/models`, single-model)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelsEndpointRoute {
    ListOpenAi { v1: bool },
    ListGeminiV1Beta,
    ListGeminiSessions,
    Single { v1beta: bool },
}

pub fn parse_models_route(path: &str) -> Option<(ModelsEndpointRoute, Option<String>)> {
    match path {
        "/v1/models" => Some((ModelsEndpointRoute::ListOpenAi { v1: true }, None)),
        "/models" => Some((ModelsEndpointRoute::ListOpenAi { v1: false }, None)),
        "/v1beta/models" => Some((ModelsEndpointRoute::ListGeminiV1Beta, None)),
        "/v1/gemini/sessions" => Some((ModelsEndpointRoute::ListGeminiSessions, None)),
        _ => {
            if let Some(rest) = path.strip_prefix("/v1beta/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: true },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            if let Some(rest) = path.strip_prefix("/v1/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: false },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            if let Some(rest) = path.strip_prefix("/models/") {
                if !rest.is_empty() && !rest.contains('/') && !rest.contains(':') {
                    return Some((
                        ModelsEndpointRoute::Single { v1beta: false },
                        Some(percent_decode(rest)),
                    ));
                }
            }
            None
        }
    }
}

pub(super) fn default_claude_seed_models() -> Vec<Value> {
    type ClaudeSeedEntry<'a> = (
        &'a str,
        &'a str,
        &'a str,
        u64,
        u64,
        bool,
        bool,
        &'a [&'a str],
    );
    let entries: &[ClaudeSeedEntry<'_>] = &[
        (
            "auto",
            "Auto",
            "auto",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-haiku-4-5-20251001",
            "Haiku 4.5",
            "haiku",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-haiku-4-5",
            "Haiku 4.5 (alias id)",
            "haiku",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-haiku-5-5",
            "Haiku 5.5",
            "haiku",
            200000,
            128000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-sonnet-4-5-20250929",
            "Sonnet 4.5",
            "sonnet",
            200000,
            64000,
            true,
            false,
            &[],
        ),
        (
            "claude-sonnet-4-6",
            "Sonnet 4.6",
            "sonnet",
            1000000,
            64000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-opus-4-6",
            "Opus 4.6",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high"],
        ),
        (
            "claude-opus-4-7",
            "Opus 4.7",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-4-8",
            "Opus 4.8",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-sonnet-5",
            "Sonnet 5",
            "sonnet",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-sonnet-5-5",
            "Sonnet 5.5",
            "sonnet",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-sonnet-5-6",
            "Sonnet 5.6",
            "sonnet",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-5",
            "Opus 5",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-5-5",
            "Opus 5.5",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-opus-5-6",
            "Opus 5.6",
            "opus",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5",
            "Fable 5",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5-1",
            "Fable 5.1",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-fable-5-2",
            "Fable 5.2",
            "fable",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "claude-mythos-5-2",
            "Mythos 5.2",
            "mythos",
            1000000,
            128000,
            true,
            true,
            &["low", "medium", "high", "xhigh"],
        ),
    ];

    entries
        .iter()
        .map(
            |(id, display_name, family, max_in, max_out, thinking, effort, efforts)| {
                let has_effort = *effort && !efforts.is_empty();
                let has = |k: &str| has_effort && efforts.contains(&k);
                let xhigh = has("xhigh") || has("max");
                let supports_ctx_mgmt =
                    !matches!(*id, "claude-haiku-4-5-20251001" | "claude-haiku-4-5");
                json!({
                    "id": id,
                    "object": "model",
                    "type": "model",
                    "display_name": display_name,
                    "owned_by": "anthropic",
                    "family": family,
                    "enabled": true,
                    "source": "model-policy",
                    "max_input_tokens": max_in,
                    "max_tokens": max_out,
                    "capabilities": {
                        "context_window": max_in,
                        "supports_1m": *max_in >= 1_000_000,
                        "image_input": { "supported": true },
                        "pdf_input": { "supported": true },
                        "structured_outputs": { "supported": true },
                        "context_management": { "supported": supports_ctx_mgmt },
                        "thinking": {
                            "supported": thinking,
                            "types": {
                                "adaptive": { "supported": effort },
                                "enabled": { "supported": *thinking && !is_claude_56_model_id(id) },
                            }
                        },
                        "effort": {
                            "supported": has_effort,
                            "low": { "supported": has("low") },
                            "medium": { "supported": has("medium") },
                            "high": { "supported": has("high") },
                            "xhigh": { "supported": xhigh },
                            "max": { "supported": xhigh },
                        }
                    }
                })
            },
        )
        .collect()
}

#[cfg(test)]
pub(super) fn default_gpt_seed_models() -> Vec<Value> {
    let seed = crate::cp_routes::codex_catalog::seed_gpt_policy();
    let (mut public_models, image_models) = build_gpt_public_and_image_models(&seed, &[]);
    public_models.extend(image_models);
    public_models
}

fn default_gemini_seed_models() -> Vec<Value> {
    let entries: &[(&str, &str, bool, &[&str])] = &[
        (
            "gemini-4-neon",
            "Gemini 4 Neon",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "gemini-4-argon",
            "Gemini 4 Argon",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-helium",
            "Gemini Helium",
            true,
            &["minimal", "low", "medium", "high", "xhigh"],
        ),
        (
            "gemini-4-hydrogen",
            "Gemini 4 Hydrogen",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "gemini-4-carbon",
            "Gemini 4 Carbon",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.5-flash-lite",
            "Gemini 3.5 Flash-Lite",
            true,
            &["minimal", "low", "medium", "high"],
        ),
        (
            "gemini-3.8-flash",
            "Gemini 3.8 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.7-flash",
            "Gemini 3.7 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.6-flash",
            "Gemini 3.6 Flash",
            true,
            &["low", "medium", "high"],
        ),
        (
            "gemini-3.1-pro",
            "Gemini 3.1 Pro",
            true,
            &["low", "medium", "high"],
        ),
        ("gemini-3.1-flash-image", "Nano Banana 2", false, &[]),
        (
            "anti-claude-opus-4-6",
            "Claude Opus 4.6",
            true,
            &["low", "medium", "high", "xhigh"],
        ),
        (
            "anti-claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            true,
            &["low", "medium", "high"],
        ),
        ("anti-claude-haiku-4-5", "Claude Haiku 4.5", true, &[]),
        (
            "ag-gpt-oss-120b-medium",
            "GPT-OSS 120B (Medium)",
            true,
            &["low", "medium", "high"],
        ),
    ];
    entries
        .iter()
        .map(|(id, display_name, thinking, efforts)| {
            let owned_by = if id.starts_with("anti-claude-") {
                "anthropic"
            } else if id.starts_with("ag-gpt-") {
                "openai"
            } else {
                "google"
            };
            let has_effort = *thinking && !efforts.is_empty();
            let has = |k: &str| has_effort && efforts.contains(&k);
            let xhigh = has("xhigh") || has("max");
            let mut effort_caps = serde_json::Map::new();
            effort_caps.insert("supported".to_owned(), json!(has_effort));
            if has("minimal") {
                effort_caps.insert("minimal".to_owned(), json!({ "supported": true }));
            }
            effort_caps.insert("low".to_owned(), json!({ "supported": has("low") }));
            effort_caps.insert("medium".to_owned(), json!({ "supported": has("medium") }));
            effort_caps.insert("high".to_owned(), json!({ "supported": has("high") }));
            effort_caps.insert("xhigh".to_owned(), json!({ "supported": xhigh }));
            effort_caps.insert("max".to_owned(), json!({ "supported": xhigh }));
            json!({
                "id": id,
                "object": "model",
                "type": "model",
                "display_name": display_name,
                "owned_by": owned_by,
                "family": if id.starts_with("anti-") || id.starts_with("ag-") { "antigravity" } else { "gemini" },
                "enabled": true,
                "source": "gemini-model-policy",
                "capabilities": {
                    "supports_thinking": thinking,
                    "supports_effort": has_effort,
                    "supported_efforts": efforts,
                    "thinking": {
                        "supported": thinking,
                        "types": {
                            "adaptive": { "supported": thinking },
                            "enabled": { "supported": thinking },
                        }
                    },
                    "effort": Value::Object(effort_caps)
                }
            })
        })
        .collect()
}

fn models_from_policy_setting(
    setting: &Value,
    default_owned_by: &str,
    default_family: &str,
    source_name: &str,
) -> Vec<Value> {
    let Some(models_obj) = setting.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<(i64, Value)> = Vec::new();
    for (id, cfg) in models_obj {
        let Some(cfg_obj) = cfg.as_object() else {
            continue;
        };
        if cfg_obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let eff_id_owned: Option<String> = if source_name == "gemini-model-policy" {
            if let Some(suffix) = id.strip_prefix("ag-claude-") {
                let migrated = format!("anti-claude-{suffix}");
                if models_obj.contains_key(&migrated) {
                    continue;
                }
                Some(migrated)
            } else {
                None
            }
        } else {
            None
        };
        let eff_id = eff_id_owned.as_deref().unwrap_or(id.as_str());
        let family = cfg_obj
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or(default_family);
        let owned_by = if eff_id.starts_with("anti-claude-") || family == "claude" {
            "anthropic"
        } else if family == "codex" || eff_id.starts_with("ag-gpt-") || family == "openai" {
            "openai"
        } else if family == "gemini" || eff_id.starts_with("gemini-") {
            "google"
        } else {
            default_owned_by
        };
        let display_name = cfg_obj
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(eff_id);
        let sort = cfg_obj.get("sort").and_then(Value::as_i64).unwrap_or(100);
        let mut item = json!({
            "id": eff_id,
            "object": "model",
            "type": "model",
            "display_name": display_name,
            "owned_by": owned_by,
            "family": family,
            "enabled": true,
            "source": source_name,
        });
        if let Some(caps) = cfg_obj.get("capabilities").filter(|v| v.is_object()) {
            item.as_object_mut()
                .unwrap()
                .insert("capabilities".to_owned(), caps.clone());
        }
        if source_name == "model-policy" {
            let mut meta = cfg_obj.clone();
            meta.extend(item.as_object().unwrap().clone());
            item = build_parity_entry(&meta);
        }
        rows.push((sort, item));
    }
    rows.sort_by_key(|(s, _)| *s);
    rows.into_iter().map(|(_, v)| v).collect()
}

fn google_model_entry(item: &Value) -> Value {
    let id = item.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let caps = item
        .get("capabilities")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let thinking_supported = caps
        .get("thinking")
        .and_then(|t| t.get("supported"))
        .and_then(Value::as_bool)
        .or_else(|| caps.get("supports_thinking").and_then(Value::as_bool))
        .unwrap_or(!id.contains("image"));
    let supported_levels: Vec<String> = if thinking_supported {
        caps.get("supported_efforts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()])
    } else {
        Vec::new()
    };
    let default_level = if !thinking_supported {
        "off".to_owned()
    } else if supported_levels.iter().any(|s| s == "medium") {
        "medium".to_owned()
    } else {
        supported_levels
            .first()
            .cloned()
            .unwrap_or_else(|| "medium".to_owned())
    };
    let mut obj = json!({
        "name": format!("models/{id}"),
        "baseModelId": id,
        "displayName": item.get("display_name").and_then(Value::as_str).unwrap_or(id),
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
        "thinking": thinking_supported,
        "supportedThinkingLevels": supported_levels,
        "defaultThinkingLevel": default_level,
        "capabilities": caps,
    });
    if let Some(m) = obj.as_object_mut() {
        if let Some(in_tok) = item
            .get("max_input_tokens")
            .or_else(|| {
                item.get("capabilities")
                    .and_then(|c| c.get("context_window"))
            })
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            m.insert("inputTokenLimit".to_owned(), Value::from(in_tok));
        }
        if let Some(out_tok) = item
            .get("max_tokens")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            m.insert("outputTokenLimit".to_owned(), Value::from(out_tok));
        }
    }
    obj
}

fn model_allowed_by_pattern_list(patterns: &[CompactString], model_id: &str) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let clean = model_id
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model_id.trim());
    let bare = clean.strip_suffix("[1m]").unwrap_or(clean);
    let lower = canonicalize_gemini_catalog_lookup(bare);
    patterns.iter().any(|pat| {
        let p = canonicalize_gemini_catalog_lookup(pat);
        if p == "*" {
            return true;
        }
        if let Some(prefix) = p.strip_suffix('*') {
            return lower.starts_with(prefix);
        }
        lower == p
    })
}

fn canonicalize_gemini_catalog_lookup(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "gemini-4-helium" {
        "gemini-helium".to_owned()
    } else if let Some(rest) = lower.strip_prefix("gemini-4-helium-") {
        format!("gemini-helium-{rest}")
    } else {
        lower
    }
}

fn is_codex_image_model(model_id: &str) -> bool {
    gateway_ir::canonical_image_tool_model(model_id).is_some()
        || model_id
            .trim()
            .to_ascii_lowercase()
            .starts_with("gpt-image-")
}

fn is_gemini_catalog_model(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower.starts_with("gemini-")
        || lower.starts_with("anti-claude-")
        || (lower.starts_with("ag-") && !lower.starts_with("ag-claude-"))
        || lower.starts_with("nano-banana-")
}

fn is_claude_catalog_model(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower == "auto" || lower.starts_with("claude-")
}

fn is_openai_catalog_model(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower.starts_with("gpt-")
        || lower.starts_with("chatgpt-")
        || lower == "codex"
        || lower.starts_with("codex-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
}

/// The model policy laid over what a set of Google accounts was probed to offer.
pub(crate) struct ProbedGeminiAccounts {
    pub(crate) catalog: vm2_catalog::gemini::ProbedCatalog,
    nodes: Vec<NodeKey>,
}

impl ProbedGeminiAccounts {
    /// Lower-cased model ids by account.
    fn by_node(&self) -> HashMap<NodeKey, HashSet<String>> {
        let ids = |ids: &Vec<String>| ids.iter().map(|id| id.to_lowercase()).collect();
        self.nodes
            .iter()
            .cloned()
            .zip(self.catalog.accounts.iter().map(ids))
            .collect()
    }
}

/// Collect the probe results of the accounts among `nodes` that are switched on and pass the health
/// verdict. `None` = nothing usable was probed; callers then list the policy as it is.
pub(crate) fn probed_gemini_accounts<'a>(
    engine: &scheduler_core::SchedulerEngine,
    fleet: &dyn gateway_store::FleetSnapshotStore,
    policy: &Value,
    nodes: impl Iterator<Item = &'a BackendNodeConfig>,
) -> Option<ProbedGeminiAccounts> {
    let (nodes, raw): (Vec<NodeKey>, Vec<Vec<String>>) = nodes
        .filter(|n| {
            n.node_type == NodeType::GeminiEnv
                && n.enabled
                && engine.is_gemini_account_verified(&n.node_key)
        })
        .filter_map(|n| {
            // Google AI Plan accounts are not probed; their node carries the plan's fixed models.
            let raw = match fleet.gemini_models(&n.node_key) {
                Some(models) => models.as_ref().clone(),
                None => n.supported_models.iter().map(|m| m.to_string()).collect(),
            };
            (!raw.is_empty()).then(|| (n.node_key.clone(), raw))
        })
        .unzip();
    Some(ProbedGeminiAccounts {
        catalog: vm2_catalog::gemini::probed_catalog(policy, &raw)?,
        nodes,
    })
}

fn node_serves_model(node: &scheduler_proto::BackendNodeConfig, model_id: &str) -> bool {
    if !node.enabled {
        return false;
    }
    let has_explicit_models = !node.model_allowlist.is_empty() || !node.supported_models.is_empty();
    if !node.model_allowlist.is_empty()
        && !model_allowed_by_pattern_list(&node.model_allowlist, model_id)
    {
        return false;
    }
    if !node.supported_models.is_empty()
        && !model_allowed_by_pattern_list(&node.supported_models, model_id)
    {
        return false;
    }
    let lower = model_id.to_ascii_lowercase();
    match node.node_type {
        NodeType::ClaudeVm => is_claude_catalog_model(&lower),
        NodeType::CodexVm => {
            if is_codex_image_model(&lower)
                && node
                    .plan_tier
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("free"))
            {
                return false;
            }
            is_openai_catalog_model(&lower)
        }
        NodeType::GeminiEnv => is_gemini_catalog_model(&lower),
        NodeType::ApiEndpoint => {
            if has_explicit_models {
                return true;
            }
            let bare = lower
                .split('/')
                .rfind(|s| !s.is_empty())
                .unwrap_or(lower.as_str());
            let proto = node.protocol.as_deref().unwrap_or("anthropic");
            if proto.eq_ignore_ascii_case("anthropic") {
                is_claude_catalog_model(bare)
            } else if proto.eq_ignore_ascii_case("openai") {
                is_openai_catalog_model(bare)
            } else if proto.eq_ignore_ascii_case("gemini") {
                is_gemini_catalog_model(bare)
            } else {
                true
            }
        }
    }
}

fn resolve_pinned_vm_nodes<'a>(
    pins: &[CompactString],
    nodes: &'a [scheduler_proto::BackendNodeConfig],
) -> Option<Vec<&'a scheduler_proto::BackendNodeConfig>> {
    if pins.is_empty() {
        return None;
    }
    let mut resolved = Vec::with_capacity(pins.len());
    for pin in pins {
        let raw = pin.as_str().trim();
        let hit = nodes.iter().find(|n| {
            matches!(n.node_type, NodeType::ClaudeVm | NodeType::CodexVm)
                && (n.node_key.as_str() == raw || n.node_id.as_str() == raw)
        })?;
        resolved.push(hit);
    }
    Some(resolved)
}

pub(super) fn resolve_pool_for_models_or_usage<'a>(
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    pools: &'a [PoolConfig],
) -> Result<(bool, Option<&'a PoolConfig>), (u16, &'static str, String)> {
    let requested = headers
        .get("x-vm2api-pool")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if api_key.has_resource_scope() {
        return Ok((true, None));
    }
    let (binding_mode, default_pool, allowed_pools) =
        api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_claude__"));
    let strict = matches!(binding_mode, PoolBindingMode::StrictPool);
    let wanted_id = if let Some(req_id) = requested {
        if strict && !allowed_pools.iter().any(|p| p.as_str() == req_id) {
            return Err((
                403,
                "pool_forbidden",
                format!("API key cannot access pool '{req_id}'"),
            ));
        }
        Some(req_id)
    } else if strict {
        default_pool.as_deref()
    } else {
        None
    };

    let Some(pid) = wanted_id else {
        return Ok((false, None));
    };
    let Some(pool) = pools.iter().find(|p| p.id.as_str() == pid) else {
        return Err((
            403,
            "pool_unavailable",
            format!("Pool '{pid}' is not configured"),
        ));
    };
    if !pool.enabled {
        return Err((403, "pool_disabled", format!("Pool '{pid}' is disabled")));
    }
    Ok((true, Some(pool)))
}

fn trim_api_base_url(url: &str) -> String {
    let mut s = url.trim().trim_end_matches('/').to_owned();
    let lower = s.to_ascii_lowercase();
    if lower.ends_with("/v1beta") {
        s.truncate(s.len() - "/v1beta".len());
    } else if lower.ends_with("/v1") {
        s.truncate(s.len() - "/v1".len());
    }
    s
}

fn is_official_claude_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url).eq_ignore_ascii_case("https://api.anthropic.com")
}

fn is_official_openai_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url).eq_ignore_ascii_case("https://api.openai.com")
}

fn is_official_gemini_endpoint(ep: &gateway_store::ApiEndpointRecord) -> bool {
    trim_api_base_url(&ep.base_url)
        .eq_ignore_ascii_case("https://generativelanguage.googleapis.com")
}

/// Build `(gpt_public_models, gpt_image_models)` from a `gpt_model_policy` document:
/// - `gpt_public_models`: enabled GPT models + generated `<id>-fast` aliases (excluding collisions
///   with actual policy ids or `codex.model_mappings` keys);
/// - `gpt_image_models`: enabled `gpt-image-2*` tool models.
pub(super) fn build_gpt_public_and_image_models(
    gpt_doc: &Value,
    mapping_keys: &[String],
) -> (Vec<Value>, Vec<Value>) {
    let mut public_models =
        models_from_policy_setting(gpt_doc, "openai", "codex", "gpt-model-policy");
    if public_models.is_empty() {
        let seed = crate::cp_routes::codex_catalog::seed_gpt_policy();
        public_models = models_from_policy_setting(&seed, "openai", "codex", "gpt-model-policy");
    }
    public_models.extend(crate::cp_routes::codex_catalog::list_gpt_fast_aliases(
        gpt_doc,
        mapping_keys,
    ));
    let image_models: Vec<Value> = crate::cp_routes::codex_catalog::list_image_tool_models(gpt_doc)
        .into_iter()
        .filter(|img| img.get("enabled").and_then(Value::as_bool) == Some(true))
        .map(|img| {
            json!({
                "id": img.get("id").cloned().unwrap_or(Value::Null),
                "object": "model",
                "type": "model",
                "display_name": img.get("display_name").cloned().unwrap_or(Value::Null),
                "owned_by": "openai",
                "family": "gpt-image",
                "enabled": true,
                "source": "gpt-model-policy",
            })
        })
        .collect();
    (public_models, image_models)
}

/// Mirrors `modelIdsForEndpoint(ep, { forcePrefix })` (`legacy/node/src/lib/pool/api-scheduler.mjs:60-98`):
/// - Emits `<alias>` (unless `force_prefix && !prefix.is_empty()`) and `<prefix>/<alias>` (when `prefix` is non-empty);
/// - Expands full Claude / GPT / Gemini public model catalogs ONLY for official endpoints, never for
///   third-party endpoints sharing the same wire protocol.
pub(super) fn model_ids_for_api_endpoint(
    ep: &gateway_store::ApiEndpointRecord,
    claude_models: &[Value],
    gpt_public_models: &[Value],
    gemini_models: &[Value],
    force_prefix: bool,
) -> Vec<String> {
    let prefix = ep.prefix.as_deref().map(str::trim).unwrap_or("");
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |raw: &str| {
        let alias = raw.trim();
        if alias.is_empty() {
            return;
        }
        if !force_prefix || prefix.is_empty() {
            let k = alias.to_ascii_lowercase();
            if seen.insert(k) {
                ids.push(alias.to_owned());
            }
        }
        if !prefix.is_empty() {
            let pref = gateway_upstream::api_endpoint_model_id(prefix, alias);
            let k = pref.to_ascii_lowercase();
            if seen.insert(k) {
                ids.push(pref);
            }
        }
    };

    for alias in ep.model_aliases.keys() {
        add(alias);
    }
    for alias in ep.model_map.keys() {
        add(alias);
    }
    if is_official_claude_endpoint(ep) {
        for m in claude_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    } else if is_official_openai_endpoint(ep) {
        for m in gpt_public_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    } else if is_official_gemini_endpoint(ep) {
        for m in gemini_models {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                add(id);
            }
        }
    }
    ids
}

/// Mirrors `ApiScheduler.catalog(...)` (`legacy/node/src/lib/pool/api-scheduler.mjs:272-291`).
pub(super) fn build_api_endpoints_catalog(
    endpoints: &[Arc<gateway_store::ApiEndpointRecord>],
    group_type: &str,
    allowed_endpoint_ids: Option<&[CompactString]>,
    claude_models: &[Value],
    gpt_public_models: &[Value],
    gemini_models: &[Value],
    force_prefix: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for ep in endpoints {
        if !ep.enabled {
            continue;
        }
        if let Some(pins) = allowed_endpoint_ids {
            let matched = pins.iter().any(|p| {
                let raw = p.as_str().trim();
                let bare = raw.split_once(':').map(|(_, id)| id).unwrap_or(raw);
                ep.id.as_str() == bare || ep.node_key.as_str() == raw
            });
            if !matched {
                continue;
            }
        }
        let ep_proto = ep.protocol.to_ascii_lowercase();
        let proto_matches_group = match group_type {
            "anthropic" => ep_proto == "anthropic",
            "openai" => ep_proto == "openai",
            "gemini" => ep_proto == "gemini",
            _ => true,
        };
        if !proto_matches_group {
            continue;
        }
        let owned_by = if ep_proto == "openai" {
            "openai"
        } else if ep_proto == "gemini" {
            "google"
        } else {
            "anthropic"
        };
        for id in model_ids_for_api_endpoint(
            ep,
            claude_models,
            gpt_public_models,
            gemini_models,
            force_prefix,
        ) {
            let key = id.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(json!({
                    "id": id,
                    "object": "model",
                    "type": "model",
                    "display_name": id,
                    "owned_by": owned_by,
                    "family": ep_proto,
                    "enabled": true,
                    "source": "api-endpoint",
                }));
            }
        }
    }
    out
}

fn codex_model_info(item: &Value, policy: &Value, index: usize) -> Value {
    let id = &item["id"];
    // Only policy rows and their generated -fast aliases own this metadata. An API
    // endpoint can publish an unrelated model under the same public id.
    let meta = if item["source"] == "gpt-model-policy" {
        let base = item.get("alias_of").unwrap_or(id);
        base.as_str()
            .map(|key| &policy["models"][key]["catalog"])
            .unwrap_or(&Value::Null)
    } else {
        &Value::Null
    };
    // Sync stores just the effort names. Codex requires a description on every
    // reasoning preset and service tier, and rejects unknown input modalities.
    let levels: Vec<_> = meta["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|effort| json!({"effort": effort, "description": effort}))
        .collect();
    let tiers: Vec<_> = meta["service_tiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tier| {
            let id = tier["id"].as_str()?;
            let name = tier["name"].as_str()?;
            Some(json!({
                "id": id, "name": name,
                "description": tier["description"].as_str().unwrap_or(name),
            }))
        })
        .collect();
    let mut modalities: Vec<_> = meta["input_modalities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| matches!(*s, "text" | "image" | "audio"))
        .collect();
    if modalities.is_empty() {
        modalities.push("text");
        if item["capabilities"]["image_input"]["supported"] == true {
            modalities.push("image");
        }
    }
    let visibility = meta["visibility"]
        .as_str()
        .filter(|v| matches!(*v, "list" | "hide" | "none"));
    let context = meta["context_window"]
        .as_i64()
        .or_else(|| item["capabilities"]["context_window"].as_i64());
    let priority = meta["priority"]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or_else(|| i32::try_from(index).unwrap_or(i32::MAX));
    json!({
        "slug": id,
        "display_name": item.get("display_name").filter(|v| v.is_string()).unwrap_or(id),
        "description": meta["description"].as_str(),
        "visibility": visibility.unwrap_or("list"),
        "supported_in_api": meta["supported_in_api"].as_bool().unwrap_or(true),
        "priority": priority,
        "default_reasoning_level": meta["default_reasoning_level"].as_str().filter(|s| !s.is_empty()),
        "supported_reasoning_levels": levels,
        "service_tiers": tiers,
        "input_modalities": modalities,
        "context_window": context.filter(|n| *n > 0),
        "max_context_window": meta["max_context_window"].as_i64().filter(|n| *n > 0),
        "supports_search_tool": meta["supports_search_tool"].as_bool().unwrap_or(false),
        "supports_parallel_tool_calls": meta["supports_parallel_tool_calls"].as_bool().unwrap_or(false),
        "shell_type": "unified_exec",
        "support_verbosity": false,
        "truncation_policy": {"mode":"tokens", "limit":10000},
        "experimental_supported_tools": [],
        "base_instructions": "",
    })
}

fn openai_models_list(uri: &Uri, catalog: Vec<Value>, gpt_policy: Option<&Value>) -> Value {
    let mut body = json!({"object":"list"});
    if url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .any(|(name, value)| name == "client_version" && !value.is_empty())
    {
        // Derive both formats from the same authorized rows, including an empty list.
        let policy = gpt_policy.unwrap_or(&Value::Null);
        body["models"] = catalog
            .iter()
            .enumerate()
            .map(|(i, item)| codex_model_info(item, policy, i))
            .collect();
    }
    body["data"] = Value::Array(catalog);
    if gpt_policy.is_some() {
        body["source"] = json!("model-policy");
    }
    body
}

pub(crate) async fn image_models_response(
    dp: &GatewayDataPlane,
    key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    use gateway_ir::{ImageOperation, ImageProvider, resolve_image_model};
    let Some((route, single)) = parse_models_route(uri.path()) else {
        return crate::proxy::image_forbidden();
    };
    let google_only = matches!(
        route,
        ModelsEndpointRoute::ListGeminiV1Beta | ModelsEndpointRoute::Single { v1beta: true }
    );
    let snapshot = match super::image_routes::ImageSnapshot::load(dp, key, headers).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let mut response = err.into_response();
            response.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("private, no-store"),
            );
            return response;
        }
    };
    let now = vm2_jscompat::time::now_millis() as i64;
    let mut models = super::image_routes::visible_image_models(key, &snapshot)
        .into_iter()
        .filter(|spec| dp.price_catalog.image_quote(key, spec, 1, now).is_some())
        .filter(|spec| !google_only || spec.provider == ImageProvider::Google);
    let render = |spec: &gateway_ir::ImageModelSpec| {
        if google_only {
            let operations: Vec<_> = spec
                .operations
                .iter()
                .map(|op| match op {
                    ImageOperation::Generations => "/v1/images/generations",
                    ImageOperation::Edits => "/v1/images/edits",
                })
                .collect();
            json!({"name": format!("models/{}", spec.id), "displayName": spec.display_name, "supportedGenerationMethods": [], "imageOperations":operations})
        } else {
            let provider = match spec.provider {
                ImageProvider::Openai => "openai",
                ImageProvider::Google => "google",
            };
            json!({"id":spec.id, "object":"model", "owned_by":provider, "created":0})
        }
    };
    let (status, body) = if let Some(id) = single {
        let requested = resolve_image_model(&id);
        match models.find(|spec| Some(*spec) == requested) {
            Some(spec) => (StatusCode::OK, render(spec)),
            None => (
                StatusCode::NOT_FOUND,
                json!({"error":{"code":"model_not_found", "message":"Model not found"}}),
            ),
        }
    } else {
        let items: Vec<_> = models.map(render).collect();
        let body = if google_only {
            json!({"models":items})
        } else if matches!(route, ModelsEndpointRoute::ListOpenAi { .. }) {
            openai_models_list(uri, items, None)
        } else {
            json!({"object":"list", "data":items})
        };
        (StatusCode::OK, body)
    };
    (
        status,
        [(http::header::CACHE_CONTROL, "private, no-store")],
        Json(body),
    )
        .into_response()
}

pub async fn handle_models_route(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    route: ModelsEndpointRoute,
    single_model: Option<String>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let err_proto = match route {
        ModelsEndpointRoute::ListGeminiV1Beta | ModelsEndpointRoute::Single { v1beta: true } => {
            WireProtocol::Gemini
        }
        ModelsEndpointRoute::ListOpenAi { .. }
        | ModelsEndpointRoute::ListGeminiSessions
        | ModelsEndpointRoute::Single { v1beta: false } => WireProtocol::OpenAiChat,
    };
    let is_gemini_sessions = matches!(route, ModelsEndpointRoute::ListGeminiSessions);
    let api_key =
        match authenticate_and_peek_quota(dp, state.rate_limiter.as_ref(), headers, uri, err_proto)
            .await
        {
            Ok(k) => k,
            Err(resp) => return resp,
        };

    if api_key.key_mode == gateway_store::KeyMode::ImageOnly {
        return image_models_response(dp, &api_key, headers, uri).await;
    }
    let snap = dp.engine.config_snapshot();
    let is_v1beta = matches!(
        route,
        ModelsEndpointRoute::ListGeminiV1Beta | ModelsEndpointRoute::Single { v1beta: true }
    );
    let (pool_bound, bound_pool) =
        match resolve_pool_for_models_or_usage(&api_key, headers, &snap.raw.pools) {
            Ok(v) => v,
            Err((status, code, message)) => {
                if is_v1beta {
                    return (
                        StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
                        Json(json!({
                            "error": {
                                "code": status,
                                "status": "PERMISSION_DENIED",
                                "message": message,
                                "details": [{
                                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                    "reason": code,
                                }],
                            }
                        })),
                    )
                        .into_response();
                }
                return localized_error_response(err_proto, status, code, message);
            }
        };

    let overlay = dp.fleet_store.key_scope(&api_key, &snap.raw);
    let mut routes = api_key.resource_routes(
        &snap.raw,
        headers.get("x-vm2api-pool").and_then(|v| v.to_str().ok()),
        None,
        is_gemini_sessions,
    );
    if let Some(overlay) = &overlay {
        overlay.restrict_routes(&mut routes);
    }
    let has_kind = |kind| {
        routes
            .iter()
            .flat_map(|r| &r.node_keys)
            .any(|k| snap.get_node(k).is_some_and(|node| node.node_type == kind))
    };
    if is_gemini_sessions
        && ((api_key.has_resource_scope() && !has_kind(NodeType::GeminiEnv))
            || overlay.as_ref().is_some_and(|scope| {
                !scope.nodes.iter().any(|key| {
                    snap.get_node(key)
                        .is_some_and(|n| n.enabled && n.node_type == NodeType::GeminiEnv)
                })
            }))
    {
        return localized_error_response(
            err_proto,
            403,
            "gemini_key_required",
            "No authorized Gemini accounts",
        );
    }
    // `GET /v1/gemini/sessions` requires a Gemini or all-access key (or a bound pool with Gemini envs),
    // matching `src/lib/gemini/routes.mjs:8469-8496`.
    if is_gemini_sessions {
        let group = api_key.effective_group_type();
        let pool_grants_gemini = pool_bound
            && bound_pool.is_some_and(|p| {
                p.members
                    .iter()
                    .any(|m| m.enabled && m.node_key.as_str().starts_with("gemini_env:"))
            });
        if !api_key.is_master_session()
            && group != "gemini"
            && group != "all"
            && !pool_grants_gemini
        {
            let mut resp = (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "type": "permission_error",
                        "code": "gemini_key_required",
                        "message": "This endpoint requires a Gemini or all-access API key.",
                    }
                })),
            )
                .into_response();
            resp.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::header::HeaderValue::from_static("no-store"),
            );
            return resp;
        }
    }

    let (claude_setting, gpt_setting, gemini_setting) = tokio::join!(
        dp.auth_store.read_setting_json("model_policy"),
        dp.auth_store.read_setting_json("gpt_model_policy"),
        dp.auth_store.read_setting_json("gemini_model_policy"),
    );

    let routing_snap = dp.fleet_store.routing();
    let codex_mapping_keys =
        crate::cp_routes::codex_catalog::extract_codex_mapping_keys(&routing_snap.raw);
    let api_force_prefix = routing_snap
        .raw
        .pointer("/api/force_prefix")
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_snap
                .raw
                .pointer("/api_direct/force_prefix")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);

    let claude_models = claude_setting
        .ok()
        .flatten()
        .filter(|v| {
            v.get("models")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
        })
        .map(|mut v| {
            vm2_catalog::claude::include_claude_56_models(&mut v);
            models_from_policy_setting(&v, "anthropic", "claude", "model-policy")
        })
        .unwrap_or_else(default_claude_seed_models);
    let gpt_doc = gpt_setting
        .ok()
        .flatten()
        .filter(|v| v.get("models").is_some_and(Value::is_object))
        .unwrap_or_else(crate::cp_routes::codex_catalog::seed_gpt_policy);
    let (gpt_public_models, gpt_image_models) =
        build_gpt_public_and_image_models(&gpt_doc, &codex_mapping_keys);
    let gemini_setting = gemini_setting.ok().flatten();
    let gemini_models = gemini_setting
        .as_ref()
        .map(|v| models_from_policy_setting(v, "google", "gemini", "gemini-model-policy"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(default_gemini_seed_models);
    // What this key's Google accounts really offer. API endpoints keep the policy list above.
    let probed_gemini = {
        let nodes: Vec<&BackendNodeConfig> = if api_key.has_resource_scope() {
            routes
                .iter()
                .flat_map(|r| &r.node_keys)
                .filter_map(|k| snap.get_node(k))
                .collect()
        } else {
            let pool = if pool_bound {
                bound_pool
            } else {
                snap.get_pool("__virtual_gemini__")
            };
            let (owner, strict) = api_key.resolve_scheduler_owner_scope(false);
            let pins = api_key
                .constrained_gemini_env_pins()
                .filter(|_| !pool_bound);
            pool.into_iter()
                .flat_map(|p| p.members.iter().filter(|m| m.enabled))
                .filter_map(|m| snap.get_node(&m.node_key))
                .filter(|n| {
                    !scheduler_core::admission::tenant_owner_mismatch(
                        owner.as_deref(),
                        strict,
                        n.owner_id.as_deref(),
                    ) && pins
                        .as_ref()
                        .is_none_or(|pins| pins.iter().any(|p| *p == n.node_id || *p == n.node_key))
                })
                .collect()
        };
        let policy = vm2_catalog::gemini::load(gemini_setting.as_ref(), "").0;
        probed_gemini_accounts(
            &dp.engine,
            dp.fleet_store.as_ref(),
            &policy,
            nodes.into_iter().filter(|n| {
                overlay
                    .as_ref()
                    .is_none_or(|scope| scope.nodes.contains(&n.node_key))
            }),
        )
    };
    let account_gemini_models = match &probed_gemini {
        Some(probed) => {
            let rows: serde_json::Map<String, Value> = probed
                .catalog
                .list_models()
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| Some((m["id"].as_str()?.to_owned(), m.clone())))
                .collect();
            models_from_policy_setting(
                &json!({ "models": rows }),
                "google",
                "gemini",
                "gemini-model-policy",
            )
        }
        None => gemini_models.clone(),
    };
    let gemini_by_node = probed_gemini.as_ref().map(ProbedGeminiAccounts::by_node);
    let node_serves = |node: &BackendNodeConfig, id: &str| match &gemini_by_node {
        Some(by_node) if node.node_type == NodeType::GeminiEnv => {
            node.enabled
                && by_node
                    .get(&node.node_key)
                    .is_some_and(|ids| ids.contains(&id.to_lowercase()))
        }
        _ => node_serves_model(node, id),
    };

    let group_type = api_key.effective_group_type();
    let effective_category = api_key.effective_category();
    let backend_api = effective_category == "api";
    let backend_all = effective_category == "all";
    let endpoint_pins = api_key.constrained_endpoint_pins();

    let mut catalog: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut push_unique = |item: Value| {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            let key = id.to_ascii_lowercase();
            if !key.is_empty() && seen_ids.insert(key) {
                catalog.push(item);
            }
        }
    };

    let scoped_endpoints = api_key.has_resource_scope().then(|| {
        routes
            .iter()
            .flat_map(|route| &route.node_keys)
            .filter_map(|key| snap.get_node(key))
            .filter(|node| node.node_type == NodeType::ApiEndpoint)
            .map(|node| node.node_id.clone())
            .collect::<Vec<_>>()
    });
    let pool_has_api_endpoints = has_kind(NodeType::ApiEndpoint)
        || pool_bound
            && bound_pool.is_some_and(|p| {
                p.members
                    .iter()
                    .any(|m| m.enabled && m.node_type == NodeType::ApiEndpoint)
            });
    let pool_grants_gemini = routes.iter().flat_map(|route| &route.node_keys).any(|key| {
        snap.get_node(key).is_some_and(|node| {
            node.resolved_main_pool() == Some(scheduler_proto::MainPoolKind::Google)
        })
    }) || pool_bound
        && bound_pool.is_some_and(|p| {
            p.members.iter().any(|m| {
                m.enabled
                    && (m.node_type == NodeType::GeminiEnv
                        || (m.node_type == NodeType::ApiEndpoint
                            && snap
                                .raw
                                .nodes
                                .iter()
                                .find(|n| n.node_key == m.node_key)
                                .and_then(|n| n.protocol.as_deref())
                                .is_some_and(|pr| pr.eq_ignore_ascii_case("gemini"))))
            })
        });

    if is_gemini_sessions {
        for m in &account_gemini_models {
            push_unique(m.clone());
        }
    } else if backend_api && !pool_bound {
        let ep_group = if is_v1beta {
            if api_key.is_master_session() || group_type == "all" || group_type == "gemini" {
                "gemini"
            } else {
                "__none__"
            }
        } else {
            group_type
        };
        if ep_group != "__none__" {
            let api_items = build_api_endpoints_catalog(
                &dp.fleet_store.list_api_endpoints(),
                ep_group,
                endpoint_pins.as_deref(),
                &claude_models,
                &gpt_public_models,
                &gemini_models,
                api_force_prefix,
            );
            for m in api_items {
                push_unique(m);
            }
        }
    } else if is_v1beta {
        let can_use_gemini = api_key.is_master_session()
            || pool_grants_gemini
            || (!pool_bound && matches!(group_type, "all" | "gemini"));
        if can_use_gemini {
            for m in &account_gemini_models {
                push_unique(m.clone());
            }
            if backend_all || pool_has_api_endpoints {
                let api_items = build_api_endpoints_catalog(
                    &dp.fleet_store.list_api_endpoints(),
                    "gemini",
                    if pool_bound {
                        scoped_endpoints.as_deref()
                    } else {
                        endpoint_pins.as_deref()
                    },
                    &claude_models,
                    &gpt_public_models,
                    &gemini_models,
                    api_force_prefix,
                );
                for m in api_items {
                    push_unique(m);
                }
            }
        }
    } else if pool_bound {
        // Pool-bound keys authorize via resolved pool membership (aligned with pre_dispatch.rs);
        // start from the full candidate set so stale group_type never masks pool members, then
        // `filterModelsForPoolAccess` below retains only models served by enabled pool members.
        for m in &gpt_public_models {
            push_unique(m.clone());
        }
        for m in &gpt_image_models {
            push_unique(m.clone());
        }
        for m in &claude_models {
            push_unique(m.clone());
        }
        for m in &account_gemini_models {
            push_unique(m.clone());
        }
        if pool_has_api_endpoints || backend_api || backend_all {
            let api_items = build_api_endpoints_catalog(
                &dp.fleet_store.list_api_endpoints(),
                "all",
                scoped_endpoints.as_deref(),
                &claude_models,
                &gpt_public_models,
                &gemini_models,
                api_force_prefix,
            );
            for m in api_items {
                push_unique(m);
            }
        }
    } else if group_type == "gemini" {
        for m in &account_gemini_models {
            push_unique(m.clone());
        }
    } else {
        if group_type != "anthropic" {
            for m in &gpt_public_models {
                push_unique(m.clone());
            }
            for m in &gpt_image_models {
                push_unique(m.clone());
            }
        }
        if group_type != "openai" {
            for m in &claude_models {
                push_unique(m.clone());
            }
        }
        if group_type == "all" {
            for m in &account_gemini_models {
                push_unique(m.clone());
            }
        }
        if backend_all {
            let api_items = build_api_endpoints_catalog(
                &dp.fleet_store.list_api_endpoints(),
                group_type,
                endpoint_pins.as_deref(),
                &claude_models,
                &gpt_public_models,
                &gemini_models,
                api_force_prefix,
            );
            for m in api_items {
                push_unique(m);
            }
        }
    }

    // 1. Key `allowed_models` filter (`filterModelCatalogForKey`)
    if !api_key.is_master_session() && !api_key.allowed_models.is_empty() {
        catalog.retain(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| model_allowed_by_pattern_list(&api_key.allowed_models, id))
        });
    }

    // 1b. Unbound legacy-scope resource / VM pin filtering:
    // - For `permission_tier = "resource"`, restrict families to pinned VMs / Gemini envs / endpoints.
    // - For pinned OpenAI VMs, if every pinned VM resolves to a known Free-plan CodexVm, omit `gpt-image-*`.
    if !pool_bound && !api_key.is_master_session() && !backend_api && !is_gemini_sessions {
        let vm_pins = api_key.constrained_vm_pins();
        let gem_pins = api_key.constrained_gemini_env_pins();
        if api_key.is_resource_tier() {
            let resolved_vms = vm_pins
                .as_deref()
                .and_then(|pins| resolve_pinned_vm_nodes(pins, &snap.raw.nodes));
            let has_vm_pins = vm_pins.as_ref().is_none_or(|v| !v.is_empty());
            let has_gem_pins = gem_pins.as_ref().is_none_or(|v| !v.is_empty());
            let api_endpoint_ids: HashSet<String> = if backend_all {
                build_api_endpoints_catalog(
                    &dp.fleet_store.list_api_endpoints(),
                    group_type,
                    endpoint_pins.as_deref(),
                    &claude_models,
                    &gpt_public_models,
                    &gemini_models,
                    api_force_prefix,
                )
                .into_iter()
                .filter_map(|v| {
                    v.get("id")
                        .and_then(Value::as_str)
                        .map(|s| s.to_ascii_lowercase())
                })
                .collect()
            } else {
                HashSet::new()
            };
            catalog.retain(|item| {
                let Some(id) = item.get("id").and_then(Value::as_str) else {
                    return false;
                };
                if api_endpoint_ids.contains(&id.to_ascii_lowercase()) {
                    return true;
                }
                if is_gemini_catalog_model(id) {
                    return has_gem_pins;
                }
                if !has_vm_pins {
                    return false;
                }
                if let Some(ref nodes) = resolved_vms {
                    return nodes.iter().any(|node| node_serves_model(node, id));
                }
                true
            });
        } else if let Some(ref pins) = vm_pins {
            if let Some(resolved_vms) = resolve_pinned_vm_nodes(pins, &snap.raw.nodes) {
                let all_codex_free = !resolved_vms.is_empty()
                    && resolved_vms.iter().all(|n| {
                        n.node_type == NodeType::CodexVm
                            && n.plan_tier
                                .as_deref()
                                .is_some_and(|t| t.eq_ignore_ascii_case("free"))
                    });
                if all_codex_free {
                    catalog.retain(|item| {
                        item.get("id")
                            .and_then(Value::as_str)
                            .is_none_or(|id| !is_codex_image_model(id))
                    });
                }
            }
        }
    }

    if let Some(overlay) = &overlay {
        catalog.retain(|item| {
            item["id"].as_str().is_some_and(|id| {
                overlay
                    .nodes
                    .iter()
                    .filter_map(|k| snap.get_node(k))
                    .any(|node| node.enabled && node_serves(node, id))
            })
        });
    }
    // 2. Pool-bound member model filtering (`filterModelsForPoolAccess`)
    if api_key.has_resource_scope() {
        catalog.retain(|item| {
            item["id"].as_str().is_some_and(|id| {
                routes.iter().any(|route| {
                    snap.get_pool(&route.pool_id).is_some_and(|pool| {
                        pool.allowed_models.is_empty()
                            || scheduler_core::admission::model_matches_pool_allowlist(
                                &pool.allowed_models,
                                id,
                            )
                    }) && route
                        .node_keys
                        .iter()
                        .filter_map(|key| snap.get_node(key))
                        .any(|node| node_serves(node, id))
                })
            })
        });
    } else if pool_bound {
        if let Some(pool) = bound_pool {
            let member_nodes: Vec<&scheduler_proto::BackendNodeConfig> = pool
                .members
                .iter()
                .filter(|m| m.enabled)
                .filter_map(|m| snap.raw.nodes.iter().find(|n| n.node_key == m.node_key))
                .collect();
            if member_nodes.is_empty() {
                catalog.clear();
            } else {
                catalog.retain(|item| {
                    item.get("id").and_then(Value::as_str).is_some_and(|id| {
                        (pool.allowed_models.is_empty()
                            || scheduler_core::admission::model_matches_pool_allowlist(
                                &pool.allowed_models,
                                id,
                            ))
                            && member_nodes.iter().any(|node| node_serves(node, id))
                    })
                });
            }
        }
    }

    if let Some(target_id) = single_model {
        let want_raw = target_id
            .trim()
            .strip_prefix("models/")
            .unwrap_or(target_id.trim());
        let want = canonicalize_gemini_catalog_lookup(want_raw);
        let hit = catalog.into_iter().find(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.eq_ignore_ascii_case(&want))
        });
        let Some(model_obj) = hit else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": {
                        "type": "not_found_error",
                        "code": "model_not_found",
                        "message": format!("Model not found: {target_id}"),
                    }
                })),
            )
                .into_response();
        };
        let body = if is_v1beta {
            google_model_entry(&model_obj)
        } else {
            model_obj
        };
        return (StatusCode::OK, Json(body)).into_response();
    }

    if is_v1beta {
        let models: Vec<Value> = catalog.iter().map(google_model_entry).collect();
        return (StatusCode::OK, Json(json!({ "models": models }))).into_response();
    }

    let mut resp = (
        StatusCode::OK,
        Json(if is_gemini_sessions {
            json!({
                "object": "list",
                "data": catalog,
            })
        } else {
            openai_models_list(uri, catalog, Some(&gpt_doc))
        }),
    )
        .into_response();
    if is_gemini_sessions {
        resp.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::header::HeaderValue::from_static("no-store"),
        );
    }
    resp
}
