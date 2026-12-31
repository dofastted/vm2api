use crate::endpoint_proxy::ProxyUnavailable;
use compact_str::CompactString;
use scheduler_proto::{NodeKey, PoolBindingMode, PoolId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Default maximum UTF-8 byte length persisted in `request_log_debug.record_json` (4 MiB, aligned with `#3233`).
pub const MAX_DEBUG_RECORD_BYTES: usize = 4 * 1024 * 1024;

/// Sentinel `owner_id` placed on platform-owned nodes by Node `SchedulerRuntime` (`__platform__`).
pub const PLATFORM_OWNER_SENTINEL: &str = "__platform__";
/// Fail-closed sentinel `owner_id` for `permission_tier = "tenant"` keys lacking a valid tenant owner.
pub const UNOWNED_DENY_SENTINEL: &str = "__unowned_deny__";
/// Non-matching sentinel `node_key` placed in `ApiKeyScope::allowed_node_keys` when an unbound
/// scoped key resolves to zero eligible backend nodes (`src/lib/scheduler/scheduler-runtime.mjs:4350`),
/// preventing `allowed_node_keys = []` from widening to "allow all nodes in pool".
pub const NO_ELIGIBLE_NODE_SENTINEL: &str = "__no_eligible_node__";

/// JS trim misses NEXT LINE and Rust trim misses BOM. Historical key owners can contain both.
pub fn canonical_key_owner(owner: &str) -> &str {
    owner.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

pub fn is_reserved_key_owner(owner: &str) -> bool {
    matches!(
        canonical_key_owner(owner),
        "" | PLATFORM_OWNER_SENTINEL | UNOWNED_DENY_SENTINEL | NO_ELIGIBLE_NODE_SENTINEL
    )
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WindowQuotaState {
    pub limit: Option<f64>,
    pub used: f64,
    pub window_start: Option<String>,
}

/// Image-only binding mode that routes over every image-capable pool of the live snapshot,
/// built-in virtual pools included, instead of a fixed set of bound pools.
pub const IMAGE_ALL_RESOURCES: &str = "all_resources";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyMode {
    #[default]
    Standard,
    ImageOnly,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageBilling {
    Actual,
    PerRequest {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_price"
        )]
        unit_price_usd: Option<f64>,
        #[serde(default)]
        model_prices_usd: BTreeMap<String, f64>,
    },
    PerImage {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_price"
        )]
        unit_price_usd: Option<f64>,
        #[serde(default)]
        model_prices_usd: BTreeMap<String, f64>,
    },
}

// Missing selects catalog pricing. An explicit null is a malformed override.
fn present_price<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}

impl ImageBilling {
    fn valid_for(&self, models: &[CompactString]) -> bool {
        let (unit, prices) = match self {
            Self::Actual => return true,
            Self::PerRequest {
                unit_price_usd,
                model_prices_usd,
            }
            | Self::PerImage {
                unit_price_usd,
                model_prices_usd,
            } => (unit_price_usd, model_prices_usd),
        };
        let valid_price = |price: &f64| {
            let scaled = (price * 1e8).round();
            scaled >= 1.0 && scaled <= i64::MAX as f64 && scaled / 1e8 == *price
        };
        unit.iter().chain(prices.values()).all(valid_price)
            && prices
                .keys()
                .all(|id| models.iter().any(|model| model.as_str() == id))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApiKeyAuthRecord {
    // Required on the wire. A legacy cache entry cannot establish standard privileges.
    pub key_mode: KeyMode,
    pub image_billing: Option<ImageBilling>,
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
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub quota_requests: i64,
    #[serde(default)]
    pub quota_requests_used: i64,
    #[serde(default)]
    pub rpm: u32,
    #[serde(default)]
    pub owner_max_concurrency: Option<u32>,
    #[serde(default)]
    pub key_name: Option<CompactString>,
    #[serde(default)]
    pub key_prefix: Option<CompactString>,
    #[serde(default)]
    pub key_suffix: Option<CompactString>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

fn strip_cc_1m_suffix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 4 && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b"[1m]") {
        trimmed[..trimmed.len() - 4].trim()
    } else {
        trimmed
    }
}

impl ApiKeyAuthRecord {
    pub fn valid_key_policy(&self) -> bool {
        match self.key_mode {
            KeyMode::Standard => {
                if self.image_billing.is_some() {
                    return false;
                }
                match self.policy_str("access_mode") {
                    None => true,
                    Some("all" | "scoped") => self
                        .policy_str("default_pool_id")
                        .is_none_or(|id| self.allowed_pool_ids.iter().any(|p| p.as_str() == id)),
                    Some(_) => false,
                }
            }
            KeyMode::ImageOnly => {
                let bound = match self.policy_str("pool_binding_mode") {
                    Some("strict_pool") => self
                        .policy_str("default_pool_id")
                        .is_some_and(|id| self.allowed_pool_ids.iter().any(|p| p.as_str() == id)),
                    Some(IMAGE_ALL_RESOURCES) => {
                        self.policy_str("default_pool_id").is_none()
                            && self.allowed_pool_ids.is_empty()
                    }
                    _ => false,
                };
                bound
                    && (1..=200).contains(&self.allowed_models.len())
                    && self.allowed_models.iter().all(|id| {
                        gateway_ir::resolve_image_model(id)
                            .is_some_and(|spec| spec.id == id.as_str())
                    })
                    && self
                        .image_billing
                        .as_ref()
                        .is_some_and(|billing| billing.valid_for(&self.allowed_models))
            }
        }
    }

    pub fn is_master_or_admin_role(&self) -> bool {
        self.id.as_str() == "__master__"
            || self.role.eq_ignore_ascii_case("master")
            || self.role.eq_ignore_ascii_case("admin")
            || self.role.eq_ignore_ascii_case("super")
    }

    /// True only for master API key (`__master__`) or admin panel sessions (`__panel:*` with
    /// master/admin/super role). Managed `sk-*` keys owned by an admin user have `role = "admin"`
    /// in SQLite/PG (`users.role`), so they remain managed keys and cannot forge `x-vm2api-pool`.
    pub fn is_master_session(&self) -> bool {
        self.id.as_str() == "__master__"
            || self.role.eq_ignore_ascii_case("master")
            || (self.id.starts_with("__panel:") && self.is_master_or_admin_role())
    }

    pub fn effective_category(&self) -> &'static str {
        match self.policy_str("category") {
            Some(c) if c.eq_ignore_ascii_case("api") => "api",
            Some(c) if c.eq_ignore_ascii_case("all") => "all",
            _ => "oauth",
        }
    }

    pub fn effective_group_type(&self) -> &'static str {
        match self.policy_str("group_type") {
            Some(g) if g.eq_ignore_ascii_case("anthropic") || g.eq_ignore_ascii_case("claude") => {
                "anthropic"
            }
            Some(g) if g.eq_ignore_ascii_case("openai") || g.eq_ignore_ascii_case("codex") => {
                "openai"
            }
            Some(g) if g.eq_ignore_ascii_case("gemini") || g.eq_ignore_ascii_case("google") => {
                "gemini"
            }
            _ => "all",
        }
    }

    pub fn is_resource_tier(&self) -> bool {
        !self.is_master_session()
            && self
                .policy_str("permission_tier")
                .is_some_and(|t| t.eq_ignore_ascii_case("resource"))
    }

    pub fn default_bound_pool_id(&self) -> Option<PoolId> {
        self.policy_str("default_pool_id")
            .map(CompactString::from)
            .or_else(|| self.allowed_pool_ids.first().cloned())
    }

    pub fn has_pool_binding(&self) -> bool {
        !self.allowed_pool_ids.is_empty()
            || self.policy_str("default_pool_id").is_some()
            || (!self.is_master_session()
                && self
                    .policy_str("pool_binding_mode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("strict_pool")))
    }

    /// Authorize an optional `x-vm2api-pool` header against this API key's pool scope.
    /// Unbound non-master managed keys never adopt caller-supplied `x-vm2api-pool` headers.
    pub fn resolve_requested_pool_id(&self, requested_header: Option<&str>) -> Option<PoolId> {
        let default_pool = self.default_bound_pool_id();
        let requested = requested_header.map(str::trim).filter(|s| !s.is_empty());
        match requested {
            Some(p)
                if (self.is_master_session() && !self.has_pool_binding())
                    || self.allowed_pool_ids.iter().any(|ap| ap.as_str() == p)
                    || default_pool.as_deref() == Some(p) =>
            {
                Some(CompactString::from(p))
            }
            _ => default_pool,
        }
    }

    /// Returns `None` when VM selection is unconstrained within the resolved pool/owner scope,
    /// or `Some(vm_ids)` when constrained (`Some(vec![])` = zero VMs allowed, Fail-Closed).
    pub fn constrained_vm_pins(&self) -> Option<Vec<CompactString>> {
        if self.effective_category() == "api" || self.effective_group_type() == "gemini" {
            return Some(Vec::new());
        }
        if self.is_resource_tier() || !self.allowed_vms.is_empty() {
            return Some(self.allowed_vms.clone());
        }
        None
    }

    /// 1:1 port of `keyAllowsGeminiEnv` (`src/lib/admin/key-scope.mjs:381-393`).
    /// Returns `None` when unconstrained, or `Some(env_ids)` (`Some(vec![])` = zero envs allowed).
    pub fn constrained_gemini_env_pins(&self) -> Option<Vec<CompactString>> {
        if self.effective_category() == "api"
            || !matches!(self.effective_group_type(), "gemini" | "all")
        {
            return Some(Vec::new());
        }
        let envs = self.policy_string_list("allowed_gemini_envs");
        if self.is_resource_tier() || !envs.is_empty() {
            return Some(envs);
        }
        None
    }

    /// 1:1 port of `keyAllowsEndpoint` (`src/lib/admin/key-scope.mjs:336-342,370-379`).
    /// Returns `None` when unconstrained across allowed API endpoints, or `Some(endpoint_ids)`.
    pub fn constrained_endpoint_pins(&self) -> Option<Vec<CompactString>> {
        let cat = self.effective_category();
        if cat != "api" && cat != "all" {
            return Some(Vec::new());
        }
        let list_pins = self.policy_string_list("allowed_endpoints");
        if let Some(pin) = self.policy_str("api_endpoint_id") {
            if list_pins.is_empty() {
                return Some(vec![CompactString::from(pin)]);
            }
            return Some(
                list_pins
                    .into_iter()
                    .filter(|id| id.as_str() == pin)
                    .collect(),
            );
        }
        if self.is_resource_tier() || !list_pins.is_empty() {
            return Some(list_pins);
        }
        None
    }

    /// 1:1 port of `keyAllowsAgentSessions` (`src/lib/admin/key-scope.mjs:1134-1216`).
    pub fn check_agent_sessions_access(
        &self,
        routing_raw: &serde_json::Value,
    ) -> Result<(), (&'static str, &'static str)> {
        let agent_cfg = routing_raw.get("agent_sessions");
        if self.id.as_str() == "__master__" {
            if agent_cfg
                .and_then(|v| v.get("allow_master"))
                .and_then(serde_json::Value::as_bool)
                == Some(false)
            {
                return Err((
                    "agent_sessions_forbidden",
                    "API key is not authorized for /v1/agent/sessions",
                ));
            }
            return Ok(());
        }
        if self.id.starts_with("__panel:") {
            if !self.is_master_or_admin_role()
                || agent_cfg
                    .and_then(|v| v.get("allow_panel_admin"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(false)
            {
                return Err((
                    "agent_sessions_forbidden",
                    "API key is not authorized for /v1/agent/sessions",
                ));
            }
            return Ok(());
        }
        if matches!(self.effective_group_type(), "gemini" | "openai") {
            return Err((
                "key_group_mismatch",
                "This key cannot access Claude agent sessions",
            ));
        }
        if self.effective_category() == "api" {
            return Err((
                "agent_sessions_forbidden",
                "API-only key is not authorized for CRAG agent sessions",
            ));
        }
        Ok(())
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

    pub fn policy_i64(&self, key: &str) -> Option<i64> {
        self.tier_policy
            .as_ref()
            .and_then(|v| v.as_object())
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
    }

    /// Whether the inbound client device id (body/metadata `device_id`, `x-kin-device-id`,
    /// machine-id headers) of requests on this key identifies the caller's own device.
    ///
    /// `api_keys.device_id_trust = 'untrusted'` marks a relay key: many end users are
    /// forwarded through it and share the relay's device id, so risk identity must not
    /// use it (no device-ban writes, no device-ban matches). Any other value, including a
    /// missing column/record, is trusted, which keeps the pre-existing behavior.
    /// Mirrors Node `src/lib/core/device-id-trust.mjs`.
    pub fn trusts_inbound_device_id(&self) -> bool {
        !self
            .policy_str("device_id_trust")
            .is_some_and(|v| v.eq_ignore_ascii_case("untrusted"))
    }

    pub fn effective_expires_at(&self) -> Option<&str> {
        self.expires_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.policy_str("expires_at"))
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        let Some(raw) = self.effective_expires_at() else {
            return false;
        };
        crate::auth::parse_iso_to_ms(raw).is_some_and(|exp_ms| exp_ms <= now_ms)
    }

    /// Shared by unified inference and the action routes that bill separately.
    pub fn needs_request_hold(&self) -> bool {
        self.key_mode == KeyMode::Standard
            && !crate::is_synthetic_auth_key_id(&self.id)
            && self.effective_quota_requests() > 0
    }

    pub fn effective_quota_requests(&self) -> i64 {
        if self.quota_requests > 0 {
            self.quota_requests
        } else {
            self.policy_i64("quota_requests").unwrap_or(0).max(0)
        }
    }

    pub fn effective_quota_requests_used(&self) -> i64 {
        if self.quota_requests_used > 0 {
            self.quota_requests_used
        } else {
            self.policy_i64("quota_requests_used").unwrap_or(0).max(0)
        }
    }

    pub fn effective_rpm(&self) -> u32 {
        if self.rpm > 0 {
            self.rpm
        } else {
            self.policy_i64("rpm")
                .map(|v| v.clamp(0, u32::MAX as i64) as u32)
                .unwrap_or(0)
        }
    }

    /// Owner user concurrency cap (`users.concurrency`, 0/None = unlimited; admin/master = None).
    pub fn effective_owner_max_concurrency(&self) -> u32 {
        if self.id.as_str() == "__master__"
            || self.id.starts_with("__panel:")
            || self.is_master_or_admin_role()
        {
            return 0;
        }
        self.owner_max_concurrency.unwrap_or(0)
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

    fn model_matches_allowlist(&self, req_trimmed: &str) -> bool {
        if self
            .allowed_models
            .iter()
            .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(req_trimmed))
        {
            return true;
        }
        let canon_helium = |raw: &str| -> String {
            let lower = strip_cc_1m_suffix(raw).to_ascii_lowercase();
            if lower == "gemini-4-helium" {
                "gemini-helium".to_owned()
            } else if let Some(rest) = lower.strip_prefix("gemini-4-helium-") {
                format!("gemini-helium-{rest}")
            } else {
                lower
            }
        };
        let req_base = strip_cc_1m_suffix(req_trimmed);
        let req_lower = req_trimmed.to_ascii_lowercase();
        let req_canon = canon_helium(req_trimmed);
        self.allowed_models.iter().any(|entry| {
            let entry_trimmed = entry.trim();
            if strip_cc_1m_suffix(entry_trimmed).eq_ignore_ascii_case(req_base)
                || canon_helium(entry_trimmed) == req_canon
            {
                return true;
            }
            let pat_lower = entry_trimmed.to_ascii_lowercase();
            pat_lower.strip_suffix('*').is_some_and(|prefix| {
                req_lower.starts_with(prefix) || req_canon.starts_with(prefix)
            })
        })
    }

    pub fn allows_model(&self, requested_model: &str) -> bool {
        if self.is_master_session() || self.allowed_models.is_empty() {
            return true;
        }
        let req_trimmed = requested_model.trim();
        !req_trimmed.is_empty() && self.model_matches_allowlist(req_trimmed)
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
        let matched = self.model_matches_allowlist(req_trimmed);
        let mut out = self.allowed_models.clone();
        if matched
            && !out
                .iter()
                .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(req_trimmed))
        {
            out.push(CompactString::from(req_trimmed));
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpmChargeBackend {
    #[default]
    None,
    Redis,
    Local,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RpmReservation {
    pub backend: RpmChargeBackend,
    pub bucket: u64,
    pub reset_at_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RpmCheckResult {
    pub allowed: bool,
    pub current: u32,
    pub limit: u32,
    pub retry_after_sec: u64,
    pub reset_at_ms: u64,
    #[serde(default)]
    pub reservation: Option<RpmReservation>,
}

impl RpmCheckResult {
    pub fn allowed_unlimited(now_ms: u64) -> Self {
        Self {
            allowed: true,
            current: 0,
            limit: 0,
            retry_after_sec: 0,
            reset_at_ms: now_ms,
            reservation: None,
        }
    }

    pub fn reservation_for_rollback(&self) -> Option<RpmReservation> {
        if !self.allowed || self.limit == 0 {
            return None;
        }
        if let Some(res) = self.reservation {
            return (res.backend != RpmChargeBackend::None).then_some(res);
        }
        if self.reset_at_ms >= 60_000 {
            Some(RpmReservation {
                backend: RpmChargeBackend::None,
                bucket: (self.reset_at_ms / 1_000 / 60).saturating_sub(1),
                reset_at_ms: self.reset_at_ms,
            })
        } else {
            None
        }
    }
}

pub struct ConcurrencyPermit {
    pub key_id: CompactString,
    pub slot_token: CompactString,
    pub(crate) quota_hint_clear: bool,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl ConcurrencyPermit {
    pub fn quota_hint_clear(&self) -> bool {
        self.quota_hint_clear
    }

    pub fn new(
        key_id: impl Into<CompactString>,
        slot_token: impl Into<CompactString>,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            slot_token: slot_token.into(),
            quota_hint_clear: false,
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStateRecord {
    pub status: CompactString,
    #[serde(default)]
    pub cooldown_until_ms: Option<u64>,
    #[serde(default)]
    pub reason: Option<CompactString>,
}

/// Runtime OS family and guest home/work paths reported by the Gemini host (`POST /list`)
/// for a `gemini_env:*` node (which has no `vms/*.json` record on disk).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GeminiEnvHostProfile {
    pub slot_os_family: Option<CompactString>,
    pub slot_guest_home: Option<String>,
    pub slot_work_root: Option<String>,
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
    /// SIWC metadata exists on the slot record. Tokens remain in the slot-local credential file.
    #[serde(default)]
    pub siwc_present: bool,
    /// Administrator-selected SIWC transport mode for this slot.
    #[serde(default)]
    pub siwc_enabled: bool,
    /// Fleet-wide SIWC switch from routing.json. `None` keeps compatibility with synthetic records
    /// that predate this field and follows the default-enabled routing behavior.
    #[serde(default)]
    pub siwc_global_enabled: Option<bool>,
    /// A normal Codex OAuth credential is present alongside the optional SIWC credential.
    /// This is kept separate from `account_id`, which is also populated for SIWC-only slots.
    #[serde(default)]
    pub codex_credential_present: bool,
    /// Whether the SIWC credential can currently be used. `None` preserves legacy records whose
    /// metadata did not carry an inference failure marker.
    #[serde(default)]
    pub siwc_available: Option<bool>,
    #[serde(default)]
    pub proxy_id: Option<CompactString>,
    pub proxy_url: Option<String>,
    pub proxy_ready: bool,
    pub owner_id: Option<CompactString>,
    pub schedulable: bool,
    pub fingerprint_machine_id: Option<CompactString>,
    /// Linux guest `/etc/machine-id` recorded in `fingerprint.guest_machine_id`
    /// (distinct from 64-hex CC telemetry `fingerprint.machine_id`).
    #[serde(default)]
    pub guest_machine_id: Option<CompactString>,
    /// Whether this slot runs on a KVM hypervisor (`runtime.type` / `runtime_type`
    /// in `kvm | qemu | libvirt`), matching `isKvmRuntime` in `src/lib/vm/runtime-kind.mjs`.
    #[serde(default)]
    pub is_kvm: bool,
    #[serde(default)]
    pub virtual_cwd: Option<String>,
    /// Effective slot OS family (`"linux" | "darwin" | "win32"`) derived from
    /// `computer_os` / `target_computer_os` / `machine_profile.os_family` (preserving configured
    /// non-Linux profiles on KVM slots, defaulting to `"linux"` for legacy KVM slots).
    #[serde(default)]
    pub slot_os_family: Option<CompactString>,
    /// Effective slot workspace root (`machine_profile.work_root` / `<machine_home>/work`),
    /// filtered to match `slot_os_family`.
    #[serde(default)]
    pub slot_work_root: Option<String>,
    /// Actual Linux guest/container `HOME` derived from `fingerprint.username` (`/home/<user>`,
    /// independent of `machine_profile` persona username), which CRAG `runtime.rs:671` prioritizes
    /// when deriving `# Memory` paths on Docker/KVM slots.
    #[serde(default)]
    pub slot_guest_home: Option<String>,
    #[serde(default)]
    pub slot_timezone: Option<String>,
    #[serde(default)]
    pub slot_locale: Option<String>,
    #[serde(default)]
    pub persona_preset: Option<String>,
    #[serde(default)]
    pub prompt_mask_override: Option<String>,
    /// Per-account canonical model entitlement denials (`accounts.extra.unified.model_denied_until`).
    #[serde(default)]
    pub model_denied_until: BTreeMap<String, u64>,
    /// Per-model runtime cooldown/health state (`account_runtime.model_states_json`).
    #[serde(default)]
    pub model_states: BTreeMap<String, ModelStateRecord>,
    /// Optional per-slot model allowlist (`allowed_models` / `policy.allowed_models`).
    #[serde(default)]
    pub allowed_models: Vec<CompactString>,
    /// Optional Gemini quota bucket (`"gemini"`, `"3p"`, `"gemini-argon-wtu"`).
    #[serde(default)]
    pub quota_group: Option<CompactString>,
    /// Optional Gemini per-model/effort quota key override.
    #[serde(default)]
    pub model_group: Option<CompactString>,
    /// Whether `GeminiEnv` bypasses per-model group quota gates.
    #[serde(default)]
    pub bypass_model_group_quota: bool,
    /// Optional per-slot 64-hex HMAC seed for account-isolated outbound session derivation
    /// (`machine_profile.session_id_seed`).
    #[serde(default)]
    pub session_id_seed: Option<CompactString>,
    /// Persisted per-slot session epoch (`vm.slot_epoch`, default 0).
    #[serde(default)]
    pub slot_epoch: u64,
    /// Kernel runtime capabilities reported by the slot record (`kernel_installation`,
    /// `workerStatus` / `worker_status`, `runtime`, top-level `capabilities`, plus
    /// `headless_claude_bridge_v1` implied by `transport == "headless_bridge"`), and for
    /// `gemini_env` records any `capabilities` / `protocol_capabilities` the host advertises.
    /// Empty means "unknown" and is treated fail-safe (no `body.crag_*` rolling-compat fields).
    #[serde(default)]
    pub kernel_capabilities: Vec<CompactString>,
}

/// CRAG V2 headless bridge capability (`isHeadlessBridgeCaps`).
pub const CAP_HEADLESS_CLAUDE_BRIDGE_V1: &str = "headless_claude_bridge_v1";
/// CRAG `prompt_spec` v1 capability (`isPromptSpecV1Caps`).
pub const CAP_PROMPT_SPEC_V1: &str = "prompt_spec_v1";
/// CRAG `caller_cwd` capability (legacy `"caller_cwd"` or V6 passthrough `"caller_cwd_env_passthrough_v1"`).
pub const CAP_CALLER_CWD: &str = "caller_cwd";
pub const CAP_CALLER_CWD_ENV_PASSTHROUGH_V1: &str = "caller_cwd_env_passthrough_v1";
pub use vm2_schedcfg::claude::{
    CAP_CALLER_CWD_MEMORY_ALIGN_V1, CAP_CALLER_PATHS_VERBATIM_V1, CAP_REQUEST_CACHE_TTL_NONE,
};
/// CRAG `/internal/v1/messages/count_tokens` `prompt_spec` + `builtin_task_kind` system-assembly capability.
pub const CAP_CRAG_COUNT_TOKENS_PROMPT_SPEC_V1: &str = "crag_count_tokens_prompt_spec_v1";

/// Which CRAG rolling-compat `body.crag_*` fields a Claude slot kernel accepts
/// (Rust parity of Node `gateCragBody` in `src/lib/transport/go-worker-client.mjs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CragBodyCaps {
    /// `headless_claude_bridge_v1`: `crag_persona_preset` / `crag_prompt_version` / `crag_env`.
    pub headless_bridge: bool,
    /// `prompt_spec_v1`: `crag_prompt_spec` and `official` / `custom` `crag_persona_preset`.
    pub prompt_spec_v1: bool,
}

impl CragBodyCaps {
    /// Current CRAG 6.0.x kernels (`headless_claude_bridge_v1` + `prompt_spec_v1`).
    pub const ALL: Self = Self {
        headless_bridge: true,
        prompt_spec_v1: true,
    };
}

impl VmRuntimeRecord {
    pub fn has_kernel_capability(&self, cap: &str) -> bool {
        self.kernel_capabilities.iter().any(|c| c.as_str() == cap)
    }

    /// Rolling-compat `body.crag_*` gating for this Claude slot. Only `dataplane == "crag"`
    /// kernels ever parse `body.crag_*`; `wrap` / `cc` / `shm` (`bin/kin-kernel`, `cli-node`)
    /// and CRAG kernels that do not advertise the capability get none (fail-safe).
    pub fn crag_body_caps(&self) -> CragBodyCaps {
        self.crag_body_caps_with_runtime(&BTreeMap::new())
    }

    /// [`Self::crag_body_caps`] also honoring the scheduler's live per-node
    /// `runtime_capabilities` (kernel `/health` cache, record lists and the installed CRAG
    /// manifest pushed by control-plane telemetry).
    pub fn crag_body_caps_with_runtime(&self, runtime: &BTreeMap<String, bool>) -> CragBodyCaps {
        if !self.dataplane.eq_ignore_ascii_case("crag") {
            return CragBodyCaps::default();
        }
        let has = |cap: &str| self.has_kernel_capability(cap) || runtime.get(cap) == Some(&true);
        CragBodyCaps {
            headless_bridge: has(CAP_HEADLESS_CLAUDE_BRIDGE_V1),
            prompt_spec_v1: has(CAP_PROMPT_SPEC_V1),
        }
    }

    /// True when this slot is a CRAG kernel advertising `caller_cwd` or
    /// `caller_cwd_env_passthrough_v1` (Rust parity of Node `acceptsCallerCwd`).
    /// Non-CRAG slots (`wrap` / `cc` / `shm` / `bin/kin-kernel`) always return `false`.
    pub fn accepts_caller_cwd(&self) -> bool {
        self.accepts_caller_cwd_with_runtime(&BTreeMap::new())
    }

    /// [`Self::accepts_caller_cwd`] also honoring the scheduler's live per-node
    /// `runtime_capabilities` (kernel `/health` cache and installed CRAG manifest).
    pub fn accepts_caller_cwd_with_runtime(&self, runtime: &BTreeMap<String, bool>) -> bool {
        if !self.dataplane.eq_ignore_ascii_case("crag") {
            return false;
        }
        let has = |cap: &str| self.has_kernel_capability(cap) || runtime.get(cap) == Some(&true);
        has(CAP_CALLER_CWD) || has(CAP_CALLER_CWD_ENV_PASSTHROUGH_V1)
    }

    /// True when this slot is a CRAG kernel advertising `crag_count_tokens_prompt_spec_v1`
    /// (allowing `vm2api` to omit hardcoded `system` on `/internal/v1/messages/count_tokens` and
    /// delegate system assembly via `prompt_spec` + `builtin_task_kind`).
    pub fn supports_count_tokens_prompt_spec(&self) -> bool {
        self.supports_count_tokens_prompt_spec_with_runtime(&BTreeMap::new())
    }

    /// [`Self::supports_count_tokens_prompt_spec`] also honoring live per-node `runtime_capabilities`.
    pub fn supports_count_tokens_prompt_spec_with_runtime(
        &self,
        runtime: &BTreeMap<String, bool>,
    ) -> bool {
        if !self.dataplane.eq_ignore_ascii_case("crag") {
            return false;
        }
        self.has_kernel_capability(CAP_CRAG_COUNT_TOKENS_PROMPT_SPEC_V1)
            || runtime.get(CAP_CRAG_COUNT_TOKENS_PROMPT_SPEC_V1) == Some(&true)
    }

    // A rolling install can be ahead of the running worker. Even an empty worker list
    // produces explicit false entries for these gates. Only an absent report falls back.
    fn crag_worker_supports(&self, runtime: &BTreeMap<String, bool>, cap: &str) -> bool {
        if !self.dataplane.eq_ignore_ascii_case("crag") {
            return false;
        }
        if runtime.is_empty() {
            return self.has_kernel_capability(cap);
        }
        runtime.get(cap) == Some(&true)
    }

    /// Older CRAG workers reject `cache_ttl: "none"` with HTTP 400.
    pub fn supports_request_cache_ttl_none_with_runtime(
        &self,
        runtime: &BTreeMap<String, bool>,
    ) -> bool {
        self.crag_worker_supports(runtime, CAP_REQUEST_CACHE_TTL_NONE)
    }

    /// True when same-OS under-home requests already receive the caller's
    /// exact `# Memory` path verbatim from CRAG and need no legacy memory reverse aliases.
    pub fn supports_caller_cwd_memory_align_with_runtime(
        &self,
        runtime: &BTreeMap<String, bool>,
    ) -> bool {
        self.crag_worker_supports(runtime, CAP_CALLER_CWD_MEMORY_ALIGN_V1)
    }

    /// True only when the running CRAG worker itself reported `caller_paths_verbatim_v1` in its
    /// live health (vm2api#4806). Unlike [`Self::crag_worker_supports`] there is no fallback to the
    /// installed `kernel_capabilities`: an install can be ahead of the worker (#4718), and an old
    /// worker still re-roots a cross-OS cwd itself, so an unknown worker is treated as old.
    /// `runtime` must be the worker's fresh report (`NodeMutable::fresh_worker_capabilities`).
    pub fn supports_caller_paths_verbatim_with_runtime(
        &self,
        runtime: &BTreeMap<String, bool>,
    ) -> bool {
        self.dataplane.eq_ignore_ascii_case("crag")
            && runtime.get(CAP_CALLER_PATHS_VERBATIM_V1) == Some(&true)
    }
    /// Returns true when `model` is currently denied by `model_denied_until` or cooling/denied
    /// in `model_states` at `now_ms`.
    pub fn is_model_denied_or_cooling(&self, model: &str, now_ms: u64) -> bool {
        let needle = model.trim();
        if needle.is_empty() {
            return false;
        }
        if self
            .model_denied_until
            .iter()
            .any(|(k, &until)| until > now_ms && k.eq_ignore_ascii_case(needle))
        {
            return true;
        }
        self.model_states.iter().any(|(k, st)| {
            if !k.eq_ignore_ascii_case(needle) {
                return false;
            }
            if st.cooldown_until_ms.is_some_and(|u| u > now_ms) {
                return true;
            }
            let s = st.status.as_str();
            s.eq_ignore_ascii_case("denied")
                || s.eq_ignore_ascii_case("model_denied")
                || s.eq_ignore_ascii_case("unsupported")
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEndpointKeyRecord {
    pub id: CompactString,
    pub api_key: String,
    /// Resolved exit address; `None` = direct unless `proxy_unavailable` is set.
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub cooldown_until_ms: Option<u64>,
    /// Set when the bound proxy cannot be used: the key is skipped, never sent directly.
    #[serde(default)]
    pub proxy_unavailable: Option<ProxyUnavailable>,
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
    /// All enabled sub-keys from `api_endpoint_keys` ordered by `(created_at, id)`.
    #[serde(default)]
    pub api_key_entries: Vec<ApiEndpointKeyRecord>,
    /// Whether upstream 401/403/429 key cooling is disabled for this endpoint.
    #[serde(default)]
    pub disable_cooling: bool,
    /// Optional model routing prefix (`<prefix>/<alias>`).
    #[serde(default)]
    pub prefix: Option<String>,
    /// Full alias -> ordered list of upstream target model names (`api_endpoint_models`).
    #[serde(default)]
    pub model_aliases: BTreeMap<String, Vec<String>>,
    /// Concurrent request and online session cap; `None` = the default.
    #[serde(default)]
    pub max_concurrency: Option<u32>,
}

/// Resolve a credential-free egress exit identity for shared-IP `poison_tracker`.
/// Prefers managed `proxy_id`; otherwise normalizes `proxy_url` to `scheme://host[:port]`
/// with any `userinfo@`, path, query, and fragment stripped so credentials never leak.
pub fn sanitize_exit_id(proxy_id: Option<&str>, proxy_url: Option<&str>) -> Option<String> {
    if let Some(id) = proxy_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_owned());
    }
    let raw = proxy_url.map(str::trim).filter(|s| !s.is_empty())?;
    let (scheme, rest) = if let Some((s, r)) = raw.split_once("://") {
        (s.trim().to_ascii_lowercase(), r)
    } else {
        ("socks5".to_owned(), raw)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority)
        .trim();
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

impl VmRuntimeRecord {
    /// Credential-free egress exit identity (`proxy_id` preferred over sanitized `proxy_url`).
    /// `http_mock` VMs overload `proxy_url` as their mock target URL, so only `proxy_id` applies there.
    pub fn exit_id(&self) -> Option<String> {
        let url = if self.dataplane.eq_ignore_ascii_case("http_mock") {
            None
        } else {
            self.proxy_url.as_deref()
        };
        sanitize_exit_id(self.proxy_id.as_deref(), url)
    }
}

impl ApiEndpointRecord {
    /// Credential-free egress exit identity derived from sanitized `proxy_url`.
    pub fn exit_id(&self) -> Option<String> {
        sanitize_exit_id(None, self.proxy_url.as_deref())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoutingSnapshot {
    pub version: u64,
    pub loaded_at_ms: u64,
    pub raw: serde_json::Value,
}

impl RoutingSnapshot {
    /// Ingress has bounded the caller's body. The authenticated hop also carries the
    /// gateway's serialized envelope, which can push an exact-limit body over the limit.
    /// Omit an unset policy so standalone kernels retain their own defaults.
    pub fn kernel_request_limit(&self, envelope_bytes: usize) -> Option<usize> {
        let bytes = vm2_core::config::max_request_bytes(Some(&self.raw), 0.0) as usize;
        (bytes > 0).then_some(bytes.max(envelope_bytes))
    }
}

/// `usage_logs` row, including the immutable image settlement when present.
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
    pub actual_reasoning_effort: Option<String>,
    pub inbound_device_id: Option<String>,
    pub upstream_status: Option<i32>,
    pub upstream_400_message: Option<String>,
    pub intercept: Option<String>,
    pub jev_state: Option<String>,
    pub vm_owner_user_id: Option<String>,
    pub image_model: Option<String>,
    pub image_usage: Option<String>,
    pub image_billing_snapshot: Option<serde_json::Value>,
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

/// 3-column `request_log_debug` row (`request_id`, `ts`, `record_json` UTF-8 truncated to configured debug cap).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestDebugRow {
    pub request_id: String,
    pub ts: String,
    pub record_json: String,
}

/// Compact Gemini local tool-continuation drain record appended onto
/// `request_log_debug.record_json.hop_meta.tool_continuations`, matching
/// `src/lib/admin/request-log.mjs` & `src/lib/db/repos/usage-logs-view.mjs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContinuationRecord {
    pub request_id: String,
    pub ts: String,
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
}

impl RequestDebugRow {
    pub fn with_truncated_json(request_id: String, ts: String, record_json: &str) -> Self {
        Self {
            request_id,
            ts,
            record_json: crate::log_sink::truncate_debug_record_json(
                record_json,
                crate::log_sink::resolve_max_debug_record_bytes(),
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
    #[serde(default)]
    pub group_id: Option<i64>,
    pub protocol: CompactString,
    pub model: CompactString,
    pub session_id: Option<CompactString>,
    pub vm_id: Option<CompactString>,
    pub started_at_ms: u64,
    pub phase: CompactString,
    #[serde(default)]
    pub attempt_count: u32,
    #[serde(default)]
    pub ttft_ms: Option<i64>,
    #[serde(default)]
    pub account_id: Option<CompactString>,
    #[serde(default)]
    pub outbound_session_id: Option<CompactString>,
    #[serde(default)]
    pub vm_owner_user_id: Option<CompactString>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub has_tools: Option<bool>,
    #[serde(default)]
    pub method: Option<CompactString>,
    #[serde(default)]
    pub path: Option<CompactString>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub client_ip: Option<CompactString>,
    #[serde(default)]
    pub log_mode: Option<CompactString>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DrainStats {
    pub usage_flushed: usize,
    pub attempts_flushed: usize,
    pub debug_flushed: usize,
    pub errors: usize,
    /// Queued and in-flight log entries (including merges) still unconfirmed at timeout.
    #[serde(default)]
    pub unconfirmed: usize,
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RiskDynamicRuleRecord {
    pub rule_id: String,
    pub category: String,
    pub source_kind: String,
    pub status: String,
    #[serde(default)]
    pub phrases: Vec<String>,
    #[serde(default)]
    pub phrases_json: String,
    pub confidence: f64,
    pub distinct_principals: i32,
    #[serde(default)]
    pub principal_hashes_json: String,
    pub source_request_id: Option<String>,
    pub upstream_error_preview: Option<String>,
    pub sample_preview: Option<String>,
    pub hit_count: i64,
    pub shadow_hit_count: i64,
    pub created_at: String,
    pub updated_at: String,
    pub promoted_at: Option<String>,
    pub expires_at: Option<String>,
}

impl RiskDynamicRuleRecord {
    pub fn parse_phrases_json(raw: &str) -> Vec<String> {
        serde_json::from_str::<Vec<String>>(raw)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsertDynamicRuleInput {
    pub rule_id: String,
    pub category: String,
    pub source_kind: String,
    pub status: String,
    #[serde(default)]
    pub phrases: Vec<String>,
    pub confidence: f64,
    #[serde(default)]
    pub principal_hash: Option<String>,
    #[serde(default)]
    pub source_request_id: Option<String>,
    #[serde(default)]
    pub upstream_error_preview: Option<String>,
    #[serde(default)]
    pub sample_preview: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub now_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RefusalPolicySnapshot {
    pub settings: BTreeMap<String, serde_json::Value>,
    pub refusal_guards: Vec<serde_json::Value>,
    pub distill_rules: Vec<serde_json::Value>,
    pub jev_config: serde_json::Value,
    #[serde(default)]
    pub dynamic_rules: Vec<RiskDynamicRuleRecord>,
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

impl RiskPrincipal {
    /// Risk principal of a request authenticated by `api_key`. This is the single place
    /// that applies the key's inbound device-id trust boundary: for a relay key
    /// (`device_id_trust = 'untrusted'`) the inbound device id is dropped, so device bans
    /// are neither written nor matched; the session id is kept.
    pub fn for_api_key(
        api_key: &ApiKeyAuthRecord,
        session_id: Option<CompactString>,
        device_id: Option<CompactString>,
        client_ip: Option<CompactString>,
    ) -> Self {
        Self {
            api_key_id: (!api_key.id.is_empty()).then(|| api_key.id.clone()),
            owner_id: api_key.owner_id.clone(),
            session_id,
            device_id: device_id.filter(|_| api_key.trusts_inbound_device_id()),
            client_ip,
        }
    }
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeyUsagePeriodSpec {
    pub name: String,
    pub since: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyUsagePeriodModel {
    pub model: Option<String>,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub cost: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyUsagePeriodBucket {
    pub since: String,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub cost: f64,
    pub models: Vec<KeyUsagePeriodModel>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct KeyRecentCursor {
    pub created_at: String,
    pub id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyRecentRequestRow {
    pub id: String,
    pub request_id: Option<String>,
    pub created_at: String,
    pub model: Option<String>,
    pub status: Option<i64>,
    pub error_code: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub actual_cost: Option<f64>,
    pub duration_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyRecentRequestsPage {
    pub items: Vec<KeyRecentRequestRow>,
    pub has_more: bool,
    pub next: Option<KeyRecentCursor>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kernel_request_limit_allows_framing_for_an_exact_limit_request() {
        let mut routing = RoutingSnapshot::default();
        assert_eq!(routing.kernel_request_limit(1024), None);
        for mib in [128usize, 8] {
            routing.raw = json!({"failover":{"max_request_mib":mib}});
            let bytes = mib << 20;
            assert_eq!(routing.kernel_request_limit(1024), Some(bytes));
            assert_eq!(routing.kernel_request_limit(bytes + 500), Some(bytes + 500));
        }
    }

    #[test]
    fn device_id_trust_defaults_to_trusted_and_relay_key_drops_device() {
        let legacy = ApiKeyAuthRecord {
            id: CompactString::const_new("k-legacy"),
            ..ApiKeyAuthRecord::default()
        };
        assert!(legacy.trusts_inbound_device_id());
        let trusted = ApiKeyAuthRecord {
            id: CompactString::const_new("k-trusted"),
            tier_policy: Some(json!({ "device_id_trust": "trusted" })),
            ..ApiKeyAuthRecord::default()
        };
        assert!(trusted.trusts_inbound_device_id());
        let relay = ApiKeyAuthRecord {
            id: CompactString::const_new("k-relay"),
            owner_id: Some(CompactString::const_new("usr_relay")),
            tier_policy: Some(json!({ "device_id_trust": "untrusted" })),
            ..ApiKeyAuthRecord::default()
        };
        assert!(!relay.trusts_inbound_device_id());

        let dev = Some(CompactString::const_new("shared-relay-device"));
        let sid = Some(CompactString::const_new("sess-12345678"));
        let p = RiskPrincipal::for_api_key(&trusted, sid.clone(), dev.clone(), None);
        assert_eq!(p.device_id, dev);
        assert_eq!(p.api_key_id.as_deref(), Some("k-trusted"));
        let p = RiskPrincipal::for_api_key(&relay, sid.clone(), dev, None);
        assert_eq!(p.device_id, None);
        assert_eq!(p.session_id, sid);
        assert_eq!(p.owner_id.as_deref(), Some("usr_relay"));
    }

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

    #[test]
    fn key_pool_header_and_resource_pin_constraints_are_fail_closed() {
        // 1) Unbound managed key (even owned by admin user role) cannot forge x-vm2api-pool
        let unbound_managed = ApiKeyAuthRecord {
            id: CompactString::const_new("key_managed_1"),
            role: CompactString::const_new("admin"),
            tier_policy: Some(serde_json::json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "platform",
                "pool_binding_mode": "legacy_scope",
            })),
            ..Default::default()
        };
        assert!(!unbound_managed.is_master_session());
        assert_eq!(
            unbound_managed.resolve_requested_pool_id(Some("pool_vip")),
            None
        );

        // 2) Master key and admin panel session CAN select arbitrary pool when unbound
        let master = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        };
        assert!(master.is_master_session());
        assert_eq!(
            master
                .resolve_requested_pool_id(Some("pool_vip"))
                .as_deref(),
            Some("pool_vip")
        );
        let panel_admin = ApiKeyAuthRecord {
            id: CompactString::const_new("__panel:alice__"),
            role: CompactString::const_new("admin"),
            ..Default::default()
        };
        assert!(panel_admin.is_master_session());
        let panel_user = ApiKeyAuthRecord {
            id: CompactString::const_new("__panel:bob__"),
            role: CompactString::const_new("panel_user"),
            ..Default::default()
        };
        assert!(!panel_user.is_master_session());
        assert!(
            panel_user
                .check_agent_sessions_access(&serde_json::json!({}))
                .is_err()
        );

        // 3) Resource-tier key with VM pins denies unpinned Gemini/API channels (`Some([])`)
        let vm_resource_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_res_vm"),
            role: CompactString::const_new("user"),
            allowed_vms: vec![CompactString::const_new("vm-1")],
            tier_policy: Some(serde_json::json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "resource",
                "allowed_gemini_envs": [],
                "allowed_endpoints": [],
            })),
            ..Default::default()
        };
        assert_eq!(
            vm_resource_key.constrained_vm_pins(),
            Some(vec![CompactString::const_new("vm-1")])
        );
        assert_eq!(vm_resource_key.constrained_gemini_env_pins(), Some(vec![]));
        assert_eq!(vm_resource_key.constrained_endpoint_pins(), Some(vec![]));

        // 4) Disjoint api_endpoint_id + allowed_endpoints fails closed (`Some([])`)
        let api_disjoint = ApiKeyAuthRecord {
            id: CompactString::const_new("key_api_disjoint"),
            role: CompactString::const_new("user"),
            tier_policy: Some(serde_json::json!({
                "category": "api",
                "group_type": "all",
                "permission_tier": "platform",
                "api_endpoint_id": "ep1",
                "allowed_endpoints": ["ep2"],
            })),
            ..Default::default()
        };
        assert_eq!(api_disjoint.constrained_endpoint_pins(), Some(vec![]));
        assert_eq!(
            api_disjoint.check_agent_sessions_access(&serde_json::json!({})),
            Err((
                "agent_sessions_forbidden",
                "API-only key is not authorized for CRAG agent sessions"
            ))
        );
    }

    #[test]
    fn strip_cc_1m_suffix_handles_multibyte_utf8_model_names_without_panicking() {
        assert_eq!(strip_cc_1m_suffix("claude-模型ab"), "claude-模型ab");
        assert_eq!(strip_cc_1m_suffix("claude-模型 [1M]"), "claude-模型");
    }
}
