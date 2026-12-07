use compact_str::CompactString;
use scheduler_proto::{NodeKey, PoolBindingMode, PoolId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Maximum UTF-8 byte length persisted in `request_log_debug.record_json` (512 KiB).
pub const MAX_DEBUG_RECORD_BYTES: usize = 512 * 1024;

/// Sentinel `owner_id` placed on platform-owned nodes by Node `SchedulerRuntime` (`__platform__`).
pub const PLATFORM_OWNER_SENTINEL: &str = "__platform__";
/// Fail-closed sentinel `owner_id` for `permission_tier = "tenant"` keys lacking a valid tenant owner.
pub const UNOWNED_DENY_SENTINEL: &str = "__unowned_deny__";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WindowQuotaState {
    pub limit: Option<f64>,
    pub used: f64,
    pub window_start: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApiKeyAuthRecord {
    pub id: CompactString,
    pub key_hash: CompactString,
    /// Creator/account `api_keys.user_id` (used for `usage_logs.user_id`, billing, and non-admin tenant fallback).
    pub owner_id: Option<CompactString>,
    pub role: CompactString,
    pub status: CompactString,
    pub allowed_vms: Vec<CompactString>,
    pub allowed_pool_ids: Vec<PoolId>,
    pub allowed_models: Vec<CompactString>,
    /// Multi-tier & Scheduler Center policy attributes (`category`, `group_type`, `permission_tier`,
    /// `owner_id`, `pool_binding_mode`, `default_pool_id`, `allowed_endpoints`, `allowed_gemini_envs`).
    pub tier_policy: Option<serde_json::Value>,
    pub rate_multiplier: f64,
    pub quota_limit: Option<f64>,
    pub quota_used: f64,
    pub window_5h: WindowQuotaState,
    pub window_1d: WindowQuotaState,
    pub window_7d: WindowQuotaState,
    pub max_concurrency: Option<u32>,
}

fn strip_cc_1m_suffix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case("[1m]") {
        trimmed[..trimmed.len() - 4].trim()
    } else {
        trimmed
    }
}

impl ApiKeyAuthRecord {
    pub fn is_master_or_admin_role(&self) -> bool {
        self.id.as_str() == "__master__"
            || self.role.eq_ignore_ascii_case("master")
            || self.role.eq_ignore_ascii_case("admin")
            || self.role.eq_ignore_ascii_case("super")
    }

    pub fn policy_str(&self, key: &str) -> Option<&str> {
        self.tier_policy
            .as_ref()
            .and_then(|v| v.as_object())
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn policy_string_list(&self, key: &str) -> Vec<CompactString> {
        self.tier_policy
            .as_ref()
            .and_then(|v| v.as_object())
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(CompactString::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 1:1 port of `ownerScopeFromRequest` + `ownerScopeFromApiKey` + `ownerIdForRustScope`
    /// (`src/lib/admin/resource-owner.mjs:122-160` & `src/lib/scheduler/scheduler-runtime.mjs:1000-1032`).
    pub fn resolve_scheduler_owner_scope(
        &self,
        panel_diagnostics: bool,
    ) -> (Option<CompactString>, bool) {
        if panel_diagnostics {
            return (None, false);
        }
        if self.id.as_str() == "__master__" || self.role.eq_ignore_ascii_case("master") {
            return (
                Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                true,
            );
        }
        if self.id.starts_with("__panel:") {
            if self.is_master_or_admin_role() {
                return (
                    Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                    true,
                );
            }
            if let Some(uid) = self
                .owner_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return (Some(CompactString::from(uid)), true);
            }
            return (Some(CompactString::const_new(UNOWNED_DENY_SENTINEL)), true);
        }

        let strict_override = self
            .tier_policy
            .as_ref()
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("strict_tenant_only"))
            .and_then(|b| b.as_bool());

        let default_strict = self.tier_policy.is_some();
        if let Some(owner) = self.policy_str("owner_id") {
            return (
                Some(CompactString::from(owner)),
                strict_override.unwrap_or(default_strict),
            );
        }

        let tier = self.policy_str("permission_tier").unwrap_or("");
        let is_tenant_tier =
            tier.eq_ignore_ascii_case("tenant") || tier.eq_ignore_ascii_case("own");

        let user_id = self
            .owner_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(uid) = user_id else {
            if is_tenant_tier {
                return (Some(CompactString::const_new(UNOWNED_DENY_SENTINEL)), true);
            }
            return (
                Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                true,
            );
        };

        if self.is_master_or_admin_role() {
            if is_tenant_tier {
                return (Some(CompactString::const_new(UNOWNED_DENY_SENTINEL)), true);
            }
            return (
                Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                true,
            );
        }

        (
            Some(CompactString::from(uid)),
            strict_override.unwrap_or(default_strict),
        )
    }

    /// 1:1 port of `buildApiKeyScope` pool binding resolution (`src/lib/scheduler/scheduler-runtime.mjs:1033-1067`),
    /// preserving Fail-Closed `StrictPool` semantics (never widening to forged `origin_pool_id`).
    pub fn resolve_scheduler_pool_scope(
        &self,
        _origin_pool_id: &PoolId,
    ) -> (PoolBindingMode, Option<PoolId>, Vec<PoolId>) {
        let is_master =
            self.id.as_str() == "__master__" || self.role.eq_ignore_ascii_case("master");
        let explicit_default = self
            .policy_str("default_pool_id")
            .map(CompactString::from)
            .or_else(|| self.allowed_pool_ids.first().cloned());

        let mode = if is_master {
            PoolBindingMode::LegacyScope
        } else if let Some(raw_mode) = self.policy_str("pool_binding_mode") {
            if raw_mode.eq_ignore_ascii_case("strict_pool") || !self.allowed_pool_ids.is_empty() {
                PoolBindingMode::StrictPool
            } else {
                PoolBindingMode::LegacyScope
            }
        } else if !self.allowed_pool_ids.is_empty() {
            PoolBindingMode::StrictPool
        } else {
            PoolBindingMode::LegacyScope
        };

        let mut allowed = self.allowed_pool_ids.clone();
        if let Some(ref dp) = explicit_default {
            if !allowed.contains(dp) {
                allowed.push(dp.clone());
            }
        }
        (mode, explicit_default, allowed)
    }

    /// 1:1 port of `keyAllowsModel` (`[1m]` suffix normalization) + wildcard prefix expansion
    /// (`src/lib/admin/key-models.mjs:68-74` & `src/lib/scheduler/scheduler-runtime.mjs:1079-1084`).
    pub fn effective_scheduler_allowed_models(&self, requested_model: &str) -> Vec<CompactString> {
        if self.allowed_models.is_empty() {
            return Vec::new();
        }
        let req_trimmed = requested_model.trim();
        if req_trimmed.is_empty() {
            return self.allowed_models.clone();
        }
        let exact_hit = self
            .allowed_models
            .iter()
            .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(req_trimmed));
        if exact_hit {
            return self.allowed_models.clone();
        }
        let req_base = strip_cc_1m_suffix(req_trimmed);
        let req_lower = req_trimmed.to_ascii_lowercase();
        let matched = self.allowed_models.iter().any(|entry| {
            let entry_trimmed = entry.trim();
            if strip_cc_1m_suffix(entry_trimmed).eq_ignore_ascii_case(req_base) {
                return true;
            }
            let pat_lower = entry_trimmed.to_ascii_lowercase();
            pat_lower
                .strip_suffix('*')
                .is_some_and(|prefix| req_lower.starts_with(prefix))
        });
        let mut out = self.allowed_models.clone();
        if matched {
            out.push(CompactString::from(req_trimmed));
        }
        out
    }
}

pub struct ConcurrencyPermit {
    pub key_id: CompactString,
    pub slot_token: CompactString,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl ConcurrencyPermit {
    pub fn new(
        key_id: impl Into<CompactString>,
        slot_token: impl Into<CompactString>,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            slot_token: slot_token.into(),
            on_drop,
        }
    }
}

impl fmt::Debug for ConcurrencyPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConcurrencyPermit")
            .field("key_id", &self.key_id)
            .field("slot_token", &self.slot_token)
            .finish()
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        if let Some(cb) = self.on_drop.take() {
            cb();
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VmRuntimeRecord {
    pub vm_id: CompactString,
    pub node_key: NodeKey,
    pub status: CompactString,
    pub dataplane: CompactString,
    pub crag_kernel_version: Option<CompactString>,
    pub kernel_socket: Option<PathBuf>,
    pub worker_token_file: Option<PathBuf>,
    pub credentials_file: Option<PathBuf>,
    pub account_id: Option<CompactString>,
    pub plan_tier: Option<CompactString>,
    pub proxy_url: Option<String>,
    pub proxy_ready: bool,
    pub owner_id: Option<CompactString>,
    pub schedulable: bool,
    pub fingerprint_machine_id: Option<CompactString>,
    #[serde(default)]
    pub virtual_cwd: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApiEndpointRecord {
    pub id: CompactString,
    pub node_key: NodeKey,
    pub base_url: String,
    pub api_key: String,
    pub protocol: CompactString,
    pub proxy_url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub body_policy: Option<serde_json::Value>,
    pub model_map: BTreeMap<String, String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoutingSnapshot {
    pub version: u64,
    pub loaded_at_ms: u64,
    pub raw: serde_json::Value,
}

/// 77-column `usage_logs` row aligned 1:1 with `src/lib/db/pg/pg-log-writer.mjs` (`USAGE_LOG_COLUMN_SPECS`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageLogRow {
    pub id: String,
    pub request_id: String,
    pub created_at: String,
    pub log_mode: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub protocol: Option<String>,
    pub model: Option<String>,
    pub stream: Option<i32>,
    pub status: Option<i32>,
    pub duration_ms: Option<i64>,
    pub api_key_kind: Option<String>,
    pub api_key_id: Option<String>,
    pub vm_id: Option<String>,
    pub account_id: Option<String>,
    pub workspace: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub api_key_presented: Option<String>,
    pub has_tools: Option<i32>,
    pub via: Option<String>,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: i64,
    pub cache_creation_1h_tokens: i64,
    pub requested_model: Option<String>,
    pub upstream_model: Option<String>,
    pub model_mismatch: Option<i32>,
    pub first_token_ms: Option<i64>,
    pub first_byte_ms: Option<i64>,
    pub generation_ms: Option<i64>,
    pub stop_reason: Option<String>,
    pub attempt_count: Option<i32>,
    pub final_state: Option<String>,
    pub final_account_id: Option<String>,
    pub usage_account_id: Option<String>,
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub cache_read_cost: Option<f64>,
    pub cache_creation_cost: Option<f64>,
    pub web_search_requests: i32,
    pub web_search_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub pricing_model: Option<String>,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
    pub user_id: Option<String>,
    pub group_id: Option<i64>,
    pub actual_cost: Option<f64>,
    pub rate_multiplier: Option<f64>,
    pub service_tier: Option<String>,
    pub upstream_service_tier: Option<String>,
    pub speed: Option<String>,
    pub long_context: Option<i32>,
    pub session_id: Option<String>,
    pub outbound_session_id: Option<String>,
    pub scheduler_session_id: Option<String>,
    pub reasoning_effort: Option<String>,
    pub inbound_device_id: Option<String>,
    pub upstream_status: Option<i32>,
    pub upstream_400_message: Option<String>,
    pub intercept: Option<String>,
    pub jev_state: Option<String>,
    pub vm_owner_user_id: Option<String>,
    pub image_model: Option<String>,
    pub image_usage: Option<String>,
    pub image_input_tokens: i64,
    pub image_output_tokens: i64,
    pub image_cost: Option<f64>,
    pub advisor_usage: Option<String>,
    pub advisor_cost: Option<f64>,
    pub upstream_type: Option<String>,
    pub error_details: Option<String>,
}

/// 29-column `request_attempts` row aligned 1:1 with `src/lib/db/pg/pg-log-writer.mjs` (`REQUEST_ATTEMPT_COLUMN_SPECS`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestAttemptRow {
    pub request_id: String,
    pub attempt_no: i32,
    pub vm_id: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub selection_reason: Option<String>,
    pub selection_notes_json: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub upstream_status: Option<i32>,
    pub error_scope: Option<String>,
    pub action: Option<String>,
    pub cooldown_until: Option<i64>,
    pub downstream_committed: Option<i32>,
    pub terminal_state: Option<String>,
    pub usage_json: Option<String>,
    pub wait_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub latency_ms: Option<i64>,
    pub queue_wait_ms: Option<i64>,
    pub scheduling_ms: Option<i64>,
    pub error_code: Option<String>,
    pub upstream_type: Option<String>,
    pub error_details_json: Option<String>,
    pub hop_request_id: Option<String>,
    pub provider_run_id: Option<String>,
    pub provider_turn_id: Option<String>,
    pub provider_attempt_id: Option<i64>,
    pub provider_request_id: Option<String>,
}

/// 3-column `request_log_debug` row (`request_id`, `ts`, `record_json` UTF-8 truncated to 512 KiB).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestDebugRow {
    pub request_id: String,
    pub ts: String,
    pub record_json: String,
}

impl RequestDebugRow {
    pub fn with_truncated_json(request_id: String, ts: String, record_json: &str) -> Self {
        Self {
            request_id,
            ts,
            record_json: crate::log_sink::truncate_debug_record_json(
                record_json,
                MAX_DEBUG_RECORD_BYTES,
            ),
        }
    }
}

/// Truncate a UTF-8 string to at most `max_bytes` bytes without splitting a multi-byte scalar.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InflightMeta {
    pub request_id: CompactString,
    pub api_key_id: Option<CompactString>,
    pub owner_id: Option<CompactString>,
    pub protocol: CompactString,
    pub model: CompactString,
    pub session_id: Option<CompactString>,
    pub vm_id: Option<CompactString>,
    pub started_at_ms: u64,
    pub phase: CompactString,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DrainStats {
    pub usage_flushed: usize,
    pub attempts_flushed: usize,
    pub debug_flushed: usize,
    pub errors: usize,
    pub timed_out: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BillingDelta {
    pub api_key_id: CompactString,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: f64,
    pub now_ms: u64,
    pub force_sync_flush: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RefusalPolicySnapshot {
    pub settings: BTreeMap<String, serde_json::Value>,
    pub refusal_guards: Vec<serde_json::Value>,
    pub distill_rules: Vec<serde_json::Value>,
    pub jev_config: serde_json::Value,
    pub loaded_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RiskPrincipal {
    pub api_key_id: Option<CompactString>,
    pub owner_id: Option<CompactString>,
    pub session_id: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub client_ip: Option<CompactString>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BanRecord {
    pub scope: CompactString,
    pub key: CompactString,
    pub reason: String,
    pub http_status: u16,
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ViolationEvent {
    pub request_id: CompactString,
    pub principal: RiskPrincipal,
    pub kind: CompactString,
    pub rule_id: Option<CompactString>,
    pub detail: Option<String>,
    pub occurred_at_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scheduler_owner_scope_matches_node_resource_owner_ssot() {
        // 1. Master key -> __platform__
        let master = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        };
        assert_eq!(
            master.resolve_scheduler_owner_scope(false),
            (Some(CompactString::const_new("__platform__")), true)
        );
        assert_eq!(master.resolve_scheduler_owner_scope(true), (None, false));

        // 2. Admin-created panel API key (user_id = admin, permission_tier = platform) -> __platform__
        let admin_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_admin"),
            owner_id: Some(CompactString::const_new("usr_admin_1")),
            role: CompactString::const_new("admin"),
            tier_policy: Some(json!({ "permission_tier": "platform" })),
            ..Default::default()
        };
        assert_eq!(
            admin_key.resolve_scheduler_owner_scope(false),
            (Some(CompactString::const_new("__platform__")), true)
        );

        // 3. Admin key with tenant tier but no explicit owner_id -> __unowned_deny__ (fail-closed)
        let unowned_tenant = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_tenant_unowned"),
            owner_id: Some(CompactString::const_new("usr_admin_1")),
            role: CompactString::const_new("super"),
            tier_policy: Some(json!({ "permission_tier": "tenant" })),
            ..Default::default()
        };
        assert_eq!(
            unowned_tenant.resolve_scheduler_owner_scope(false),
            (Some(CompactString::const_new("__unowned_deny__")), true)
        );

        // 4. Explicit resource owner_id overrides admin creator -> tenant user scope
        let explicit_owner = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_explicit"),
            owner_id: Some(CompactString::const_new("usr_admin_1")),
            role: CompactString::const_new("admin"),
            tier_policy: Some(json!({ "owner_id": "usr_tenant_42", "permission_tier": "tenant" })),
            ..Default::default()
        };
        assert_eq!(
            explicit_owner.resolve_scheduler_owner_scope(false),
            (Some(CompactString::const_new("usr_tenant_42")), true)
        );

        // 5. Regular user key -> user's own tenant scope
        let user_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_user"),
            owner_id: Some(CompactString::const_new("usr_customer_7")),
            role: CompactString::const_new("user"),
            tier_policy: Some(json!({ "permission_tier": "platform" })),
            ..Default::default()
        };
        assert_eq!(
            user_key.resolve_scheduler_owner_scope(false),
            (Some(CompactString::const_new("usr_customer_7")), true)
        );
    }

    #[test]
    fn scheduler_pool_and_model_scope_fail_closed_and_normalize_1m_suffix() {
        let origin = CompactString::const_new("__virtual_claude__");

        // Unbound strict_pool key must stay StrictPool with empty allowed list (Fail-Closed)
        let strict_unbound = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict"),
            role: CompactString::const_new("admin"),
            tier_policy: Some(json!({ "pool_binding_mode": "strict_pool" })),
            ..Default::default()
        };
        let (mode, def_pool, allowed) = strict_unbound.resolve_scheduler_pool_scope(&origin);
        assert_eq!(mode, PoolBindingMode::StrictPool);
        assert!(def_pool.is_none());
        assert!(allowed.is_empty());

        // [1m] context suffix and wildcard prefix matching
        let model_scoped = ApiKeyAuthRecord {
            allowed_models: vec![
                CompactString::const_new("claude-opus-5-5"),
                CompactString::const_new("gpt-5.4-*"),
            ],
            ..Default::default()
        };
        assert!(
            model_scoped
                .effective_scheduler_allowed_models("claude-opus-5-5[1m]")
                .contains(&CompactString::const_new("claude-opus-5-5[1m]"))
        );
        assert!(
            model_scoped
                .effective_scheduler_allowed_models("gpt-5.4-mini")
                .contains(&CompactString::const_new("gpt-5.4-mini"))
        );
        assert!(
            !model_scoped
                .effective_scheduler_allowed_models("claude-sonnet-4-6")
                .contains(&CompactString::const_new("claude-sonnet-4-6"))
        );
    }
}
