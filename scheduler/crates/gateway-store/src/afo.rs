//! AFO Runway runtime configuration & buyer resource scope SSOT.
//!
//! Reads the exact same PostgreSQL `settings` keys and environment variables as Node
//! (`src/lib/afo/backend-mode.mjs`, `src/lib/afo/key-meta.mjs`, `src/lib/afo/supplier-tags.mjs`):
//! - `settings['afo_backend_mode']` + env `VM2API_BACKEND_MODE` / `VM2API_AFO_GEMINI_MOCK`
//! - `settings['afo_key_meta']`
//! - `settings['afo_supplier_tags']`
//!
//! When `backend_mode == "afo"` and a managed API key carries `afo_key_meta[id].role == "buyer"`,
//! `resolve_buyer_scope` computes the exact fail-closed allowlist of AFO supplier-tagged VMs,
//! Gemini environments, and API endpoints, allowing explicitly AFO-tagged shared platform VMs
//! while mathematically excluding untagged platform resources and non-AFO tenant resources.

use crate::models::{
    ApiEndpointRecord, ApiKeyAuthRecord, NO_ELIGIBLE_NODE_SENTINEL, UNOWNED_DENY_SENTINEL,
    VmRuntimeRecord,
};
use compact_str::CompactString;
use scheduler_proto::{ModelFamily, NodeKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

pub const AFO_BACKEND_MODE_SETTING_KEY: &str = "afo_backend_mode";
pub const AFO_KEY_META_SETTING_KEY: &str = "afo_key_meta";
pub const AFO_SUPPLIER_TAGS_SETTING_KEY: &str = "afo_supplier_tags";

const AFO_EXTERNAL_SOURCE: &str = "afo";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfoKeyMetaRecord {
    pub role: CompactString,
    #[serde(default)]
    pub afo_user_id: Option<CompactString>,
    #[serde(default)]
    pub format: Option<CompactString>,
    #[serde(default)]
    pub exclude_from_consumption: bool,
    #[serde(default)]
    pub dynamic_afo_pool: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfoSupplierTagRecord {
    pub supplier_id: CompactString,
    pub external_source: CompactString,
}

/// Lock-free in-memory snapshot of AFO Runway runtime state loaded from PG `settings` + env.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AfoRuntimeSnapshot {
    pub enabled: bool,
    pub gemini_mock: bool,
    pub key_meta: BTreeMap<CompactString, AfoKeyMetaRecord>,
    pub vm_tags: BTreeMap<CompactString, AfoSupplierTagRecord>,
    pub gemini_tags: BTreeMap<CompactString, AfoSupplierTagRecord>,
    pub endpoint_tags: BTreeMap<CompactString, AfoSupplierTagRecord>,
}

/// Computed fail-closed routing scope for an AFO buyer inference key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AfoBuyerScope {
    pub category: &'static str,
    pub group_type: &'static str,
    pub afo_user_id: Option<CompactString>,
    pub allowed_vms: Vec<CompactString>,
    pub allowed_vm_node_keys: Vec<NodeKey>,
    pub allowed_gemini_envs: Vec<CompactString>,
    pub allowed_gemini_node_keys: Vec<NodeKey>,
    pub allowed_endpoints: Vec<CompactString>,
    pub allowed_endpoint_node_keys: Vec<NodeKey>,
}

fn parse_env_bool(raw: Option<&str>) -> Option<bool> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        return Some(true);
    }
    if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return Some(false);
    }
    None
}

fn parse_backend_mode(raw: Option<&str>) -> Option<&'static str> {
    let trimmed = raw?.trim();
    if trimmed.eq_ignore_ascii_case("afo") {
        Some("afo")
    } else if trimmed.eq_ignore_ascii_case("standalone") {
        Some("standalone")
    } else {
        None
    }
}

fn clean_opt_str(val: Option<&Value>, max_len: usize) -> Option<CompactString> {
    let owned_num;
    let raw = match val? {
        Value::String(s) => s.as_str(),
        Value::Number(n) => {
            owned_num = n.to_string();
            owned_num.as_str()
        }
        _ => return None,
    };
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        return None;
    }
    let truncated: String = cleaned.chars().take(max_len).collect();
    Some(CompactString::from(truncated))
}

fn parse_key_meta_entry(val: &Value) -> Option<AfoKeyMetaRecord> {
    let obj = val.as_object()?;
    let role_raw = clean_opt_str(obj.get("role").or_else(|| obj.get("afo_key_role")), 32)?;
    let role_lower = role_raw.to_ascii_lowercase();
    if role_lower != "buyer" && role_lower != "supplier_self" {
        return None;
    }
    let afo_user_id = clean_opt_str(obj.get("afo_user_id").or_else(|| obj.get("user_id")), 128);
    let format = clean_opt_str(obj.get("format"), 32).and_then(|f| {
        let lower = f.to_ascii_lowercase();
        match lower.as_str() {
            "anthropic" | "openai" | "gemini" | "api" | "all" => Some(lower),
            _ => None,
        }
    });
    let exclude_from_consumption = obj
        .get("exclude_from_consumption")
        .and_then(Value::as_bool)
        .unwrap_or(role_lower == "supplier_self");
    let dynamic_afo_pool = obj
        .get("dynamic_afo_pool")
        .and_then(Value::as_bool)
        .unwrap_or(role_lower == "buyer");
    Some(AfoKeyMetaRecord {
        role: role_lower,
        afo_user_id,
        format,
        exclude_from_consumption,
        dynamic_afo_pool,
    })
}

fn parse_supplier_tag_entry(val: &Value) -> Option<AfoSupplierTagRecord> {
    let obj = val.as_object()?;
    let supplier_id = clean_opt_str(obj.get("supplier_id").or_else(|| obj.get("id")), 128)?;
    let external_source =
        clean_opt_str(obj.get("external_source").or_else(|| obj.get("source")), 64)
            .unwrap_or_else(|| CompactString::const_new("manual"));
    Some(AfoSupplierTagRecord {
        supplier_id,
        external_source,
    })
}

fn vm_record_group_type(vm: &VmRuntimeRecord) -> &'static str {
    if vm.node_key.starts_with("codex_vm:") {
        "openai"
    } else if vm.node_key.starts_with("gemini_env:") {
        "gemini"
    } else {
        "anthropic"
    }
}

fn endpoint_matches_group_type(protocol: &str, group_type: &str) -> bool {
    if group_type.is_empty() || group_type == "all" {
        return true;
    }
    let proto = protocol.trim().to_ascii_lowercase();
    match group_type {
        "anthropic" => proto.is_empty() || proto == "anthropic" || proto == "claude",
        "openai" => proto == "openai" || proto == "codex",
        "gemini" => proto == "gemini" || proto == "google",
        _ => true,
    }
}

fn push_unique_node_key(out: &mut Vec<NodeKey>, nk: NodeKey) {
    if !out.contains(&nk) {
        out.push(nk);
    }
}

impl AfoRuntimeSnapshot {
    /// Construct a snapshot from raw PG `settings` JSON values + explicit env values
    /// (matching `AfoBackendModeStore::getConfig`, `AfoKeyMetaStore`, and `SupplierTagStore`).
    pub fn from_settings_values(
        backend_mode_val: Option<&Value>,
        key_meta_val: Option<&Value>,
        supplier_tags_val: Option<&Value>,
        env_backend_mode: Option<&str>,
        env_gemini_mock: Option<&str>,
    ) -> Self {
        let stored_mode = backend_mode_val
            .and_then(Value::as_object)
            .and_then(|o| o.get("mode"))
            .and_then(Value::as_str);
        let mode = parse_backend_mode(env_backend_mode)
            .or_else(|| parse_backend_mode(stored_mode))
            .unwrap_or("standalone");
        let enabled = mode == "afo";

        let stored_gemini_mock = backend_mode_val
            .and_then(Value::as_object)
            .and_then(|o| o.get("gemini_mock"))
            .and_then(Value::as_bool);
        let gemini_mock_configured = parse_env_bool(env_gemini_mock)
            .or(stored_gemini_mock)
            .unwrap_or(false);
        let gemini_mock = enabled && gemini_mock_configured;

        let mut key_meta = BTreeMap::new();
        if let Some(obj) = key_meta_val.and_then(Value::as_object) {
            for (k, v) in obj {
                let id = k.trim();
                if id.is_empty() {
                    continue;
                }
                if let Some(parsed) = parse_key_meta_entry(v) {
                    key_meta.insert(CompactString::from(id), parsed);
                }
            }
        }

        let mut vm_tags = BTreeMap::new();
        let mut gemini_tags = BTreeMap::new();
        let mut endpoint_tags = BTreeMap::new();
        if let Some(obj) = supplier_tags_val.and_then(Value::as_object) {
            for (k, v) in obj {
                let Some((kind, res_id)) = k.split_once(':') else {
                    continue;
                };
                let rid = res_id.trim();
                if rid.is_empty() {
                    continue;
                }
                let Some(tag) = parse_supplier_tag_entry(v) else {
                    continue;
                };
                if kind.eq_ignore_ascii_case("vm") {
                    vm_tags.insert(CompactString::from(rid), tag);
                } else if kind.eq_ignore_ascii_case("gemini") {
                    gemini_tags.insert(CompactString::from(rid), tag);
                } else if kind.eq_ignore_ascii_case("endpoint") {
                    endpoint_tags.insert(CompactString::from(rid), tag);
                }
            }
        }

        Self {
            enabled,
            gemini_mock,
            key_meta,
            vm_tags,
            gemini_tags,
            endpoint_tags,
        }
    }

    /// Construct a snapshot reading `VM2API_BACKEND_MODE` and `VM2API_AFO_GEMINI_MOCK`
    /// from the current process environment.
    pub fn from_settings_with_process_env(
        backend_mode_val: Option<&Value>,
        key_meta_val: Option<&Value>,
        supplier_tags_val: Option<&Value>,
    ) -> Self {
        let env_mode = std::env::var("VM2API_BACKEND_MODE").ok();
        let env_gemini_mock = std::env::var("VM2API_AFO_GEMINI_MOCK").ok();
        Self::from_settings_values(
            backend_mode_val,
            key_meta_val,
            supplier_tags_val,
            env_mode.as_deref(),
            env_gemini_mock.as_deref(),
        )
    }

    pub fn is_afo_tagged_vm(&self, vm_id: &str) -> bool {
        self.vm_tags
            .get(vm_id.trim())
            .is_some_and(|t| t.external_source.as_str() == AFO_EXTERNAL_SOURCE)
    }

    pub fn is_afo_tagged_gemini(&self, env_id: &str) -> bool {
        self.gemini_tags
            .get(env_id.trim())
            .is_some_and(|t| t.external_source.as_str() == AFO_EXTERNAL_SOURCE)
    }

    pub fn is_afo_tagged_endpoint(&self, endpoint_id: &str) -> bool {
        self.endpoint_tags
            .get(endpoint_id.trim())
            .is_some_and(|t| t.external_source.as_str() == AFO_EXTERNAL_SOURCE)
    }

    /// 1:1 port of `resolveAfoBuyerResourceScope` (`src/lib/afo/key-meta.mjs:477-582`).
    ///
    /// Returns `None` when `backend_mode != "afo"`, for synthetic master/panel keys,
    /// or when `afo_key_meta[key_id]?.role != "buyer"`.
    pub fn resolve_buyer_scope(
        &self,
        api_key: &ApiKeyAuthRecord,
        vms: &[Arc<VmRuntimeRecord>],
        api_endpoints: &[Arc<ApiEndpointRecord>],
    ) -> Option<AfoBuyerScope> {
        if !self.enabled || api_key.id.is_empty() || api_key.is_master_session() {
            return None;
        }
        let meta = self.key_meta.get(api_key.id.as_str())?;
        if meta.role.as_str() != "buyer" {
            return None;
        }

        let raw_cat = api_key.effective_category();
        let category = if raw_cat == "api" || meta.format.as_deref() == Some("api") {
            "api"
        } else if raw_cat == "oauth" {
            "oauth"
        } else {
            "all"
        };
        let group_type = api_key.effective_group_type();

        let pinned_vms: Vec<&str> = api_key
            .allowed_vms
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let pinned_gemini_owned = api_key.policy_string_list("allowed_gemini_envs");
        let pinned_gemini: Vec<&str> = pinned_gemini_owned
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let pinned_ep_list = api_key.policy_string_list("allowed_endpoints");
        let pinned_ep_single = api_key.policy_str("api_endpoint_id");
        let pinned_endpoints: Vec<CompactString> = match pinned_ep_single {
            Some(single) => {
                if pinned_ep_list.is_empty() {
                    vec![CompactString::from(single)]
                } else {
                    pinned_ep_list
                        .into_iter()
                        .filter(|id| id.as_str() == single)
                        .collect()
                }
            }
            None => pinned_ep_list,
        };
        let has_endpoint_pin_constraint = pinned_ep_single.is_some()
            || !api_key.policy_string_list("allowed_endpoints").is_empty();

        let mut allowed_vms = Vec::new();
        let mut allowed_vm_node_keys = Vec::new();
        if category != "api" && group_type != "gemini" {
            for vm in vms {
                if vm.vm_id.is_empty() || vm.node_key.starts_with("gemini_env:") {
                    continue;
                }
                if !self.is_afo_tagged_vm(vm.vm_id.as_str()) {
                    continue;
                }
                let vm_gt = vm_record_group_type(vm);
                if group_type != "all" && vm_gt != group_type {
                    continue;
                }
                if !pinned_vms.is_empty()
                    && !pinned_vms
                        .iter()
                        .any(|p| *p == vm.vm_id.as_str() || *p == vm.node_key.as_str())
                {
                    continue;
                }
                if !allowed_vms.contains(&vm.vm_id) {
                    allowed_vms.push(vm.vm_id.clone());
                }
                let nk = if !vm.node_key.is_empty() {
                    vm.node_key.clone()
                } else {
                    let prefix = if vm_gt == "openai" {
                        "codex_vm"
                    } else {
                        "claude_vm"
                    };
                    CompactString::from(format!("{prefix}:{}", vm.vm_id))
                };
                push_unique_node_key(&mut allowed_vm_node_keys, nk);
            }
        }

        let mut allowed_gemini_envs = Vec::new();
        let mut allowed_gemini_node_keys = Vec::new();
        if category != "api" && (group_type == "all" || group_type == "gemini") {
            for (env_id, tag) in &self.gemini_tags {
                if tag.external_source.as_str() != AFO_EXTERNAL_SOURCE {
                    continue;
                }
                if !pinned_gemini.is_empty()
                    && !pinned_gemini.iter().any(|p| {
                        *p == env_id.as_str()
                            || p.strip_prefix("gemini_env:") == Some(env_id.as_str())
                    })
                {
                    continue;
                }
                allowed_gemini_envs.push(env_id.clone());
                let nk = if env_id.contains(':') {
                    env_id.clone()
                } else {
                    CompactString::from(format!("gemini_env:{env_id}"))
                };
                push_unique_node_key(&mut allowed_gemini_node_keys, nk);
            }
        }

        let mut allowed_endpoints = Vec::new();
        let mut allowed_endpoint_node_keys = Vec::new();
        if category != "oauth" {
            for ep in api_endpoints {
                if ep.id.is_empty() || !self.is_afo_tagged_endpoint(ep.id.as_str()) {
                    continue;
                }
                if !endpoint_matches_group_type(ep.protocol.as_str(), group_type) {
                    continue;
                }
                if has_endpoint_pin_constraint
                    && !pinned_endpoints
                        .iter()
                        .any(|p| p.as_str() == ep.id.as_str() || p.as_str() == ep.node_key.as_str())
                {
                    continue;
                }
                if !allowed_endpoints.contains(&ep.id) {
                    allowed_endpoints.push(ep.id.clone());
                }
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_node_key(&mut allowed_endpoint_node_keys, nk);
            }
        }

        Some(AfoBuyerScope {
            category,
            group_type,
            afo_user_id: meta.afo_user_id.clone(),
            allowed_vms,
            allowed_vm_node_keys,
            allowed_gemini_envs,
            allowed_gemini_node_keys,
            allowed_endpoints,
            allowed_endpoint_node_keys,
        })
    }
}

impl AfoBuyerScope {
    /// Resolve fail-closed `ApiKeyScope::allowed_node_keys` for `model_family`.
    /// Never returns an empty `Vec` (returns `[NO_ELIGIBLE_NODE_SENTINEL]` when zero nodes match)
    /// so `scheduler-core` never widens to unconstrained pool access.
    pub fn resolve_allowed_node_keys(&self, model_family: ModelFamily) -> Vec<NodeKey> {
        let mut keys = Vec::new();
        if self.category == "api" {
            for nk in &self.allowed_endpoint_node_keys {
                push_unique_node_key(&mut keys, nk.clone());
            }
        } else if model_family == ModelFamily::Gemini {
            for nk in &self.allowed_gemini_node_keys {
                push_unique_node_key(&mut keys, nk.clone());
            }
            if self.category == "all" {
                for nk in &self.allowed_endpoint_node_keys {
                    push_unique_node_key(&mut keys, nk.clone());
                }
            }
        } else {
            for nk in &self.allowed_vm_node_keys {
                push_unique_node_key(&mut keys, nk.clone());
            }
            if self.category == "all" {
                for nk in &self.allowed_endpoint_node_keys {
                    push_unique_node_key(&mut keys, nk.clone());
                }
            }
        }

        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        keys
    }

    /// Resolve scheduler `(owner_id, strict_tenant_only)` for `model_family`.
    ///
    /// Matches Node `resolveAfoBuyerResourceScope`:
    /// - Eligible AFO resources exist -> `(None, false)` (`{ type: 'any' }`), strictly gated by
    ///   `allowed_node_keys`.
    /// - Zero eligible AFO resources -> `(Some("__unowned_deny__"), true)` (`{ type: 'none' }`),
    ///   double fail-closed.
    pub fn resolve_scheduler_owner_scope(
        &self,
        model_family: ModelFamily,
    ) -> (Option<CompactString>, bool) {
        let has_eligible = if self.category == "api" {
            !self.allowed_endpoint_node_keys.is_empty()
        } else if model_family == ModelFamily::Gemini {
            !self.allowed_gemini_node_keys.is_empty()
                || (self.category == "all" && !self.allowed_endpoint_node_keys.is_empty())
        } else {
            !self.allowed_vm_node_keys.is_empty()
                || (self.category == "all" && !self.allowed_endpoint_node_keys.is_empty())
        };
        if has_eligible {
            (None, false)
        } else {
            (Some(CompactString::const_new(UNOWNED_DENY_SENTINEL)), true)
        }
    }

    /// True if the given VM (`vm_id` or `node_key`) is authorized by this buyer scope.
    pub fn allows_vm(&self, vm_id: &str, node_key: &str) -> bool {
        self.allowed_vms.iter().any(|id| id.as_str() == vm_id)
            || self
                .allowed_vm_node_keys
                .iter()
                .any(|nk| nk.as_str() == node_key)
    }

    /// True if the given API endpoint (`id` or `node_key`) is authorized by this buyer scope.
    pub fn allows_endpoint(&self, endpoint_id: &str, node_key: &str) -> bool {
        self.allowed_endpoints
            .iter()
            .any(|id| id.as_str() == endpoint_id)
            || self
                .allowed_endpoint_node_keys
                .iter()
                .any(|nk| nk.as_str() == node_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_vm(id: &str, node_key: &str, owner: Option<&str>) -> Arc<VmRuntimeRecord> {
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::from(id),
            node_key: CompactString::from(node_key),
            owner_id: owner.map(CompactString::from),
            schedulable: true,
            ..Default::default()
        })
    }

    fn make_ep(id: &str, protocol: &str) -> Arc<ApiEndpointRecord> {
        Arc::new(ApiEndpointRecord {
            id: CompactString::from(id),
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            protocol: CompactString::from(protocol),
            enabled: true,
            ..Default::default()
        })
    }

    fn make_buyer_key(
        id: &str,
        category: &str,
        group_type: &str,
        allowed_vms: Vec<&str>,
        allowed_gemini_envs: Vec<&str>,
        allowed_endpoints: Vec<&str>,
        api_endpoint_id: Option<&str>,
    ) -> ApiKeyAuthRecord {
        let mut tp = json!({
            "category": category,
            "group_type": group_type,
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-buyer-1",
            "allowed_gemini_envs": allowed_gemini_envs,
            "allowed_endpoints": allowed_endpoints,
        });
        if let Some(ep) = api_endpoint_id {
            tp["api_endpoint_id"] = json!(ep);
        }
        ApiKeyAuthRecord {
            id: CompactString::from(id),
            owner_id: Some(CompactString::const_new("afo-buyer:u-buyer-1")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_vms: allowed_vms.into_iter().map(CompactString::from).collect(),
            tier_policy: Some(tp),
            ..Default::default()
        }
    }

    #[test]
    fn backend_mode_env_precedence_and_gemini_mock_gating() {
        let stored_standalone = json!({ "mode": "standalone", "gemini_mock": true });
        let snap_env_afo = AfoRuntimeSnapshot::from_settings_values(
            Some(&stored_standalone),
            None,
            None,
            Some("afo"),
            Some("0"),
        );
        assert!(snap_env_afo.enabled);
        assert!(!snap_env_afo.gemini_mock);

        let snap_standalone = AfoRuntimeSnapshot::from_settings_values(
            Some(&stored_standalone),
            None,
            None,
            None,
            None,
        );
        assert!(!snap_standalone.enabled);
        assert!(!snap_standalone.gemini_mock);

        let stored_afo_mock = json!({ "mode": "afo", "gemini_mock": true });
        let snap_mock = AfoRuntimeSnapshot::from_settings_values(
            Some(&stored_afo_mock),
            None,
            None,
            None,
            None,
        );
        assert!(snap_mock.enabled);
        assert!(snap_mock.gemini_mock);
    }

    #[test]
    fn buyer_scope_allows_only_afo_tagged_supplier_and_tagged_platform_resources() {
        let key_meta = json!({
            "key_buyer_1": {
                "role": "buyer",
                "afo_user_id": "u-buyer-1",
                "exclude_from_consumption": false,
                "format": "all",
                "dynamic_afo_pool": true
            },
            "key_self_1": {
                "role": "supplier_self",
                "afo_user_id": "sup-1",
                "exclude_from_consumption": true,
                "format": "all",
                "dynamic_afo_pool": false
            }
        });
        let tags = json!({
            "vm:cf-sup": { "supplier_id": "sup-1", "external_source": "afo" },
            "vm:cf-plat-afo": { "supplier_id": "platform-self", "external_source": "afo" },
            "vm:cf-manual": { "supplier_id": "sup-2", "external_source": "manual" },
            "vm:codex-sup": { "supplier_id": "sup-1", "external_source": "afo" },
            "gemini:gem-afo-1": { "supplier_id": "sup-1", "external_source": "afo" },
            "gemini:gem-manual": { "supplier_id": "sup-2", "external_source": "manual" },
            "endpoint:ep-afo-1": { "supplier_id": "sup-1", "external_source": "afo" },
            "endpoint:ep-manual": { "supplier_id": "sup-2", "external_source": "manual" }
        });
        let snap = AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({ "mode": "afo" })),
            Some(&key_meta),
            Some(&tags),
            None,
            None,
        );

        let vms = vec![
            make_vm("cf-sup", "claude_vm:cf-sup", Some("sup-1")),
            make_vm("cf-plat-afo", "claude_vm:cf-plat-afo", None),
            make_vm("cf-plat-untagged", "claude_vm:cf-plat-untagged", None),
            make_vm("cf-manual", "claude_vm:cf-manual", Some("sup-2")),
            make_vm("codex-sup", "codex_vm:codex-sup", Some("sup-1")),
        ];
        let eps = vec![
            make_ep("ep-afo-1", "anthropic"),
            make_ep("ep-manual", "anthropic"),
            make_ep("ep-untagged", "anthropic"),
        ];

        // 1. OAuth buyer key with group_type="all": sees AFO-tagged VMs + Gemini envs, NOT untagged/manual/endpoints.
        let buyer_oauth =
            make_buyer_key("key_buyer_1", "oauth", "all", vec![], vec![], vec![], None);
        let scope = snap
            .resolve_buyer_scope(&buyer_oauth, &vms, &eps)
            .expect("buyer scope active");
        assert_eq!(scope.category, "oauth");
        assert_eq!(
            scope.allowed_vm_node_keys,
            vec![
                CompactString::const_new("claude_vm:cf-sup"),
                CompactString::const_new("claude_vm:cf-plat-afo"),
                CompactString::const_new("codex_vm:codex-sup"),
            ]
        );
        assert_eq!(
            scope.allowed_gemini_node_keys,
            vec![CompactString::const_new("gemini_env:gem-afo-1")]
        );
        assert!(scope.allowed_endpoint_node_keys.is_empty());
        assert_eq!(
            scope.resolve_scheduler_owner_scope(ModelFamily::Claude),
            (None, false)
        );
        assert_eq!(
            scope.resolve_scheduler_owner_scope(ModelFamily::Gemini),
            (None, false)
        );
        assert!(scope.allows_vm("cf-plat-afo", "claude_vm:cf-plat-afo"));
        assert!(!scope.allows_vm("cf-plat-untagged", "claude_vm:cf-plat-untagged"));

        // 2. supplier_self key must NOT get buyer scope override (remains isolated to own resources).
        let self_key = make_buyer_key("key_self_1", "oauth", "all", vec![], vec![], vec![], None);
        assert!(snap.resolve_buyer_scope(&self_key, &vms, &eps).is_none());

        // 3. Master key must NEVER get buyer scope override.
        let master = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        };
        assert!(snap.resolve_buyer_scope(&master, &vms, &eps).is_none());
    }

    #[test]
    fn buyer_scope_respects_format_api_and_pins_and_fails_closed_when_empty() {
        let key_meta = json!({
            "key_api_fmt": { "role": "buyer", "afo_user_id": "u1", "format": "api" },
            "key_empty": { "role": "buyer", "afo_user_id": "u2", "format": "all" }
        });
        let tags = json!({
            "vm:cf-sup": { "supplier_id": "sup-1", "external_source": "afo" },
            "endpoint:ep-anth": { "supplier_id": "sup-1", "external_source": "afo" },
            "endpoint:ep-oai": { "supplier_id": "sup-1", "external_source": "afo" }
        });
        let snap = AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({ "mode": "afo" })),
            Some(&key_meta),
            Some(&tags),
            None,
            None,
        );
        let vms = vec![make_vm("cf-sup", "claude_vm:cf-sup", Some("sup-1"))];
        let eps = vec![make_ep("ep-anth", "anthropic"), make_ep("ep-oai", "openai")];

        // format="api" forces category="api" even if key.category="oauth", and filters by group_type.
        let api_key = make_buyer_key(
            "key_api_fmt",
            "oauth",
            "anthropic",
            vec![],
            vec![],
            vec![],
            None,
        );
        let scope = snap
            .resolve_buyer_scope(&api_key, &vms, &eps)
            .expect("api buyer scope");
        assert_eq!(scope.category, "api");
        assert!(scope.allowed_vm_node_keys.is_empty());
        assert_eq!(
            scope.resolve_allowed_node_keys(ModelFamily::Claude),
            vec![CompactString::const_new("api_endpoint:ep-anth")]
        );

        // Pinning an untagged VM results in zero eligible VMs -> fail-closed sentinel + UNOWNED_DENY.
        let pinned_miss = make_buyer_key(
            "key_empty",
            "oauth",
            "anthropic",
            vec!["cf-untagged"],
            vec![],
            vec![],
            None,
        );
        let empty_scope = snap
            .resolve_buyer_scope(&pinned_miss, &vms, &eps)
            .expect("empty buyer scope");
        assert_eq!(
            empty_scope.resolve_allowed_node_keys(ModelFamily::Claude),
            vec![CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL)]
        );
        assert_eq!(
            empty_scope.resolve_scheduler_owner_scope(ModelFamily::Claude),
            (Some(CompactString::const_new(UNOWNED_DENY_SENTINEL)), true)
        );
    }

    #[test]
    fn numeric_json_ids_in_key_meta_and_supplier_tags_match_node_clean_str() {
        let key_meta = json!({
            "key_num_buyer": {
                "role": "buyer",
                "afo_user_id": 42001,
                "format": "all"
            }
        });
        let tags = json!({
            "vm:cf-num": { "supplier_id": 99007, "external_source": "afo" },
            "endpoint:ep-num": { "supplier_id": 99007, "external_source": "afo" }
        });
        let snap = AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({ "mode": "afo" })),
            Some(&key_meta),
            Some(&tags),
            None,
            None,
        );
        assert_eq!(
            snap.key_meta
                .get("key_num_buyer")
                .and_then(|m| m.afo_user_id.as_deref()),
            Some("42001")
        );
        assert_eq!(
            snap.vm_tags.get("cf-num").map(|t| t.supplier_id.as_str()),
            Some("99007")
        );
        let vms = vec![make_vm("cf-num", "claude_vm:cf-num", Some("99007"))];
        let eps = vec![make_ep("ep-num", "anthropic")];
        let buyer = make_buyer_key("key_num_buyer", "all", "all", vec![], vec![], vec![], None);
        let scope = snap
            .resolve_buyer_scope(&buyer, &vms, &eps)
            .expect("numeric buyer scope active");
        assert_eq!(scope.afo_user_id.as_deref(), Some("42001"));
        assert!(scope.allows_vm("cf-num", "claude_vm:cf-num"));
        assert!(scope.allows_endpoint("ep-num", "api_endpoint:ep-num"));
    }
}
