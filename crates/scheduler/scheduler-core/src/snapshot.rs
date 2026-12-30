use crate::node_state::NodeRuntimeState;
use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_proto::{
    ApiKeyScope, BackendNodeConfig, ConfigSnapshot, NodeKey, PoolBindingMode, PoolConfig, PoolId,
    PoolRole, PromptMaskMode, PromptPolicySource, ProviderScope, ResolvedPromptPolicy,
    ScheduleError, SystemPromptMode, ThinkingSignatureReplaceMode,
};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Compiled read-optimized view of `ConfigSnapshot` stored inside `ArcSwap`.
/// Pre-resolves `NodeRuntimeState` pointers and reverse `node_pools`
/// so the acquire & release hot paths never touch `DashMap::entry()`.
#[derive(Debug, Default)]
pub struct IndexedSnapshot {
    vendor_pools: HashMap<PoolId, HashMap<scheduler_proto::ModelFamily, PoolConfig>>,
    pub raw: ConfigSnapshot,
    pools_by_id: HashMap<PoolId, usize>,
    nodes_by_key: HashMap<NodeKey, usize>,
    node_generations: Vec<u64>,
    node_rts: Vec<Option<Arc<NodeRuntimeState>>>,
    node_pools: HashMap<NodeKey, SmallVec<[PoolId; 4]>>,
    exclusive_pool_nodes: HashMap<NodeKey, PoolId>,
    trusted_downgrade_pools: HashSet<PoolId>,
    overlay_reenabled_nodes: HashSet<NodeKey>,
    overlay_added_models: HashMap<NodeKey, Vec<CompactString>>,
    overlay_bypass_crag_license: HashSet<NodeKey>,
}

impl IndexedSnapshot {
    /// Time zone whose midnight resets the daily gates.
    pub(crate) fn daily_reset_timezone(&self) -> &str {
        self.raw.anthropic_quota.as_ref().map_or("UTC", |q| {
            q.quota.daily_session_gate.reset_timezone.as_str()
        })
    }

    pub fn from_config(raw: ConfigSnapshot) -> Self {
        let empty = DashMap::new();
        Self::from_config_with_nodes(raw, &empty)
    }

    pub fn from_config_with_nodes(
        raw: ConfigSnapshot,
        nodes_map: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    ) -> Self {
        Self::from_config_with_nodes_and_overlay(
            raw,
            nodes_map,
            HashSet::new(),
            HashMap::new(),
            HashSet::new(),
        )
    }

    pub fn from_config_with_nodes_and_overlay(
        raw: ConfigSnapshot,
        nodes_map: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
        overlay_reenabled_nodes: HashSet<NodeKey>,
        overlay_added_models: HashMap<NodeKey, Vec<CompactString>>,
        overlay_bypass_crag_license: HashSet<NodeKey>,
    ) -> Self {
        let mut pools_by_id = HashMap::with_capacity(raw.pools.len());
        let mut trusted_downgrade_pools: HashSet<PoolId> =
            raw.trusted_downgrade_pool_ids.iter().cloned().collect();

        for (idx, pool) in raw.pools.iter().enumerate() {
            pools_by_id.insert(pool.id.clone(), idx);
            if pool.pool_role == PoolRole::Downgrade {
                trusted_downgrade_pools.insert(pool.id.clone());
            }
        }

        let mut nodes_by_key = HashMap::with_capacity(raw.nodes.len());
        let mut node_rts = Vec::with_capacity(raw.nodes.len());
        for (idx, node) in raw.nodes.iter().enumerate() {
            nodes_by_key.insert(node.node_key.clone(), idx);
            let rt = nodes_map.get(&node.node_key).map(|r| Arc::clone(&r));
            if let Some(ref rt_arc) = rt {
                rt_arc.set_cfg_max_concurrency(node.capacity.max_concurrency);
            }
            node_rts.push(rt);
        }

        let mut node_pools: HashMap<NodeKey, SmallVec<[PoolId; 4]>> =
            HashMap::with_capacity(raw.nodes.len());
        let mut exclusive_pool_nodes: HashMap<NodeKey, PoolId> = HashMap::new();
        for pool in &raw.pools {
            let is_exclusive_custom = pool.enabled
                && pool.exclusive_members
                && !Self::is_builtin_virtual_pool_id(&pool.id);
            for member in &pool.members {
                if member.enabled {
                    let pools_list = node_pools.entry(member.node_key.clone()).or_default();
                    if !pools_list.contains(&pool.id) {
                        pools_list.push(pool.id.clone());
                    }
                    if is_exclusive_custom {
                        exclusive_pool_nodes
                            .entry(member.node_key.clone())
                            .or_insert_with(|| pool.id.clone());
                    }
                }
            }
        }

        // Preserve identity, authorization, membership and prompt policy of the
        // mixed pool. Only admission and scheduling depend on the request vendor.
        use scheduler_proto::ModelFamily;
        let mut vendor_pools = HashMap::new();
        for mixed in raw
            .pools
            .iter()
            .filter(|p| matches!(p.id.as_str(), "__virtual_api__" | "__virtual_all__"))
        {
            let mut variants = HashMap::new();
            for (family, id) in [
                (ModelFamily::Claude, "__virtual_claude__"),
                (ModelFamily::Openai, "__virtual_codex__"),
                (ModelFamily::Gemini, "__virtual_gemini__"),
            ] {
                let Some(policy) = raw.pools.iter().find(|p| p.id == id) else {
                    continue;
                };
                variants.insert(
                    family,
                    PoolConfig {
                        intra_tier_strategy: policy.intra_tier_strategy,
                        session_queue_max: policy.session_queue_max,
                        session_queue_timeout_ms: policy.session_queue_timeout_ms,
                        queue_wait_ms: policy.queue_wait_ms,
                        queue_max: policy.queue_max,
                        sticky_escape_enabled: policy.sticky_escape_enabled,
                        sticky_escape_ttft_ms: policy.sticky_escape_ttft_ms,
                        sticky_escape_error_rate: policy.sticky_escape_error_rate,
                        sticky_escape_cooldown_ms: policy.sticky_escape_cooldown_ms,
                        machine_sticky_enabled: policy.machine_sticky_enabled,
                        machine_ttl_seconds: policy.machine_ttl_seconds,
                        session_sticky_enabled: policy.session_sticky_enabled,
                        session_ttl_seconds: policy.session_ttl_seconds,
                        session_busy_wait_ms: policy.session_busy_wait_ms,
                        session_overflow_policy: policy.session_overflow_policy,
                        ..mixed.clone()
                    },
                );
            }
            vendor_pools.insert(mixed.id.clone(), variants);
        }
        Self {
            vendor_pools,
            node_generations: vec![raw.config_version; raw.nodes.len()],
            raw,
            pools_by_id,
            nodes_by_key,
            node_rts,
            node_pools,
            exclusive_pool_nodes,
            trusted_downgrade_pools,
            overlay_reenabled_nodes,
            overlay_added_models,
            overlay_bypass_crag_license,
        }
    }

    pub(crate) fn request_pool<'a>(
        &'a self,
        pool: &'a PoolConfig,
        req: &scheduler_proto::AcquireRequest,
    ) -> &'a PoolConfig {
        self.vendor_pool(pool, Self::settings_family(req))
    }

    /// The vendor whose settings a request follows inside a mixed pool.
    pub(crate) fn settings_family(
        req: &scheduler_proto::AcquireRequest,
    ) -> scheduler_proto::ModelFamily {
        use scheduler_proto::ModelFamily;
        match req.model_family {
            ModelFamily::Other if req.protocol.starts_with("openai") => ModelFamily::Openai,
            ModelFamily::Other if req.protocol.starts_with("google") => ModelFamily::Gemini,
            ModelFamily::Other => ModelFamily::Claude,
            family => family,
        }
    }

    fn vendor_pool<'a>(
        &'a self,
        pool: &'a PoolConfig,
        family: scheduler_proto::ModelFamily,
    ) -> &'a PoolConfig {
        self.vendor_pools
            .get(&pool.id)
            .and_then(|v| v.get(&family))
            .unwrap_or(pool)
    }

    /// `get_pool` with the settings of `family` when the pool is mixed.
    pub fn get_vendor_pool(
        &self,
        pool_id: &str,
        family: scheduler_proto::ModelFamily,
    ) -> Option<&PoolConfig> {
        self.get_pool(pool_id).map(|p| self.vendor_pool(p, family))
    }

    #[inline]
    pub fn is_overlay_reenabled(&self, node_key: &str) -> bool {
        self.overlay_reenabled_nodes.contains(node_key)
    }

    #[inline]
    pub fn has_overlay_bypass_crag_license(&self, node_key: &str) -> bool {
        self.overlay_bypass_crag_license.contains(node_key)
    }

    pub fn is_model_only_from_overlay(&self, node_key: &str, model: &str) -> bool {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.overlay_added_models
            .get(node_key)
            .is_some_and(|list| list.iter().any(|m| m.eq_ignore_ascii_case(trimmed)))
    }

    #[inline]
    pub fn config_version(&self) -> u64 {
        self.raw.config_version
    }

    pub fn get_pool(&self, pool_id: &str) -> Option<&PoolConfig> {
        self.pools_by_id
            .get(pool_id)
            .and_then(|&idx| self.raw.pools.get(idx))
    }

    // A replan may skip several snapshots. A name that disappeared and
    // returned must not inherit an unbound permit from the previous node.
    pub(crate) fn inherit_node_generations(&mut self, previous: &Self) {
        for (i, node) in self.raw.nodes.iter().enumerate() {
            let key = node.node_key.as_str();
            let binding = |snap: &Self| {
                snap.raw
                    .gemini_turn_bindings
                    .get(key)
                    .map(|b| (b.credential_generation.clone(), b.api_key))
            };
            if let Some(old) = previous.get_node(key)
                && old.node_id == node.node_id
                && old.node_type == node.node_type
                && old.owner_id == node.owner_id
                && old.provider == node.provider
                && old.protocol == node.protocol
                && old.account_session_key == node.account_session_key
                && binding(previous) == binding(self)
                && let Some(generation) = previous.node_generation(key)
            {
                self.node_generations[i] = generation;
            }
        }
    }

    pub(crate) fn node_generation(&self, key: &str) -> Option<u64> {
        self.nodes_by_key
            .get(key)
            .map(|&i| self.node_generations[i])
    }

    pub fn get_node(&self, node_key: &str) -> Option<&BackendNodeConfig> {
        self.nodes_by_key
            .get(node_key)
            .and_then(|&idx| self.raw.nodes.get(idx))
    }

    pub fn codex_grant(&self, key: &str) -> Option<scheduler_proto::CodexGrant> {
        let node = self.get_node(key)?;
        (node.node_type == scheduler_proto::NodeType::CodexVm).then(|| {
            scheduler_proto::CodexGrant {
                account_key: node.account_session_key.clone().unwrap_or_default(),
                version: self.raw.codex_grant_versions.get(key).copied(),
            }
        })
    }

    pub fn get_node_rt(&self, node_key: &str) -> Option<&Arc<NodeRuntimeState>> {
        self.nodes_by_key
            .get(node_key)
            .and_then(|&idx| self.node_rts.get(idx))
            .and_then(|o| o.as_ref())
    }

    pub(crate) fn is_enabled_member(&self, pool: &PoolId, node: &NodeKey) -> bool {
        self.get_node(node).is_some_and(|cfg| cfg.enabled)
            && self.pools_for_node(node).contains(pool)
    }

    pub fn pools_for_node(&self, node_key: &str) -> &[PoolId] {
        self.node_pools
            .get(node_key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Built-in default virtual pools synthesized by `SchedulerRuntime.buildConfigSnapshot`.
    /// Unlike explicit user-configured pools, these pools always exist in the snapshot even
    /// while a backend daemon (e.g. `vm2api-gemini`) is still warming up or temporarily has
    /// zero enabled members. Treating an empty built-in virtual pool as `PoolExhausted` (503)
    /// rather than `PoolUnavailable` (403) avoids emitting non-retryable 403s during cold
    /// startup / standby cutover / daemon restart windows.
    pub fn is_builtin_virtual_pool_id(pool_id: &str) -> bool {
        matches!(
            pool_id,
            "__virtual_claude__"
                | "__virtual_codex__"
                | "__virtual_gemini__"
                | "__virtual_api__"
                | "__virtual_all__"
        )
    }

    /// Nodes belonging to an enabled custom pool with `exclusive_members == true` must not be
    /// poached by unbound requests scheduling through built-in `__virtual_*` pools.
    /// Only explicit routing through that custom pool, admin diagnostic probes, and explicit
    /// `pin_node_key` probes may address those nodes.
    #[inline]
    pub fn excluded_from_virtual_by_exclusive_pool(
        &self,
        pool_id: &str,
        node_key: &NodeKey,
        req: &scheduler_proto::AcquireRequest,
    ) -> Option<&PoolId> {
        if !Self::is_builtin_virtual_pool_id(pool_id)
            || req.is_admin_diagnostic
            || req.pin_node_key.as_ref() == Some(node_key)
        {
            return None;
        }
        self.exclusive_pool_nodes.get(node_key)
    }

    /// Fail-Closed pool authorization and liveness validation.
    pub fn resolve_authorized_pool(
        &self,
        pool_id: &str,
        scope: &ApiKeyScope,
    ) -> Result<&PoolConfig, ScheduleError> {
        let pool = self
            .get_pool(pool_id)
            .ok_or_else(|| ScheduleError::PoolUnavailable(format!("pool '{pool_id}' not found")))?;

        if !pool.enabled {
            return Err(ScheduleError::PoolUnavailable(format!(
                "pool '{pool_id}' is disabled"
            )));
        }

        let authorized = match scope.pool_binding_mode {
            PoolBindingMode::StrictPool => {
                scope.allowed_pool_ids.iter().any(|id| id == pool_id)
                    || scope.default_pool_id.as_deref() == Some(pool_id)
            }
            PoolBindingMode::LegacyScope => {
                if scope.allowed_pool_ids.is_empty() {
                    match scope.default_pool_id.as_deref() {
                        Some(dp) if !dp.is_empty() => dp == pool_id,
                        _ => true,
                    }
                } else {
                    scope.allowed_pool_ids.iter().any(|id| id == pool_id)
                        || scope.default_pool_id.as_deref() == Some(pool_id)
                }
            }
        };

        if !authorized {
            return Err(ScheduleError::PoolForbidden(format!(
                "api key '{}' is not authorized for pool '{pool_id}'",
                scope.api_key_id
            )));
        }

        if !pool.members.iter().any(|m| m.enabled) && !Self::is_builtin_virtual_pool_id(pool_id) {
            return Err(ScheduleError::PoolUnavailable(format!(
                "pool '{pool_id}' has no enabled members"
            )));
        }

        Ok(pool)
    }

    /// Second-stage verification for server-side trusted `jev_downgrade_pool_id`.
    /// Exempts `allowed_pool_ids` whitelist while preserving pool enabled/trusted checks
    /// (tenant/model/health boundaries remain strictly enforced in Stage 0).
    pub fn resolve_trusted_downgrade_pool(
        &self,
        dp_id: &str,
        _scope: &ApiKeyScope,
    ) -> Result<&PoolConfig, ScheduleError> {
        let pool = self.get_pool(dp_id).ok_or_else(|| {
            ScheduleError::PoolUnavailable(format!("downgrade pool '{dp_id}' not found"))
        })?;

        if !pool.enabled {
            return Err(ScheduleError::PoolUnavailable(format!(
                "downgrade pool '{dp_id}' is disabled"
            )));
        }

        if !self.trusted_downgrade_pools.contains(dp_id) {
            return Err(ScheduleError::PoolForbidden(format!(
                "pool '{dp_id}' is not a trusted JEV downgrade pool"
            )));
        }

        if !pool.members.iter().any(|m| m.enabled) {
            return Err(ScheduleError::PoolUnavailable(format!(
                "downgrade pool '{dp_id}' has no enabled members"
            )));
        }

        Ok(pool)
    }

    /// Resolve effective SystemPromptPolicy for `(pool, node)`.
    /// Google accounts inherit their own response mask independently of prompt passthrough.
    pub fn resolve_prompt_policy(
        &self,
        pool: &PoolConfig,
        node: &BackendNodeConfig,
    ) -> ResolvedPromptPolicy {
        let member_mask = || {
            pool.members
                .iter()
                .find(|m| m.node_key == node.node_key)
                .and_then(|m| m.prompt_mask_override)
                .filter(|m| *m != PromptMaskMode::Inherit)
        };
        if !node.is_anthropic_prompt_eligible()
            || matches!(
                pool.provider_scope,
                ProviderScope::Openai | ProviderScope::Google
            )
        {
            let prompt_mask_mode = if node.node_type == scheduler_proto::NodeType::GeminiEnv
                && node.provider == scheduler_proto::Provider::Google
                && pool.provider_scope != ProviderScope::Openai
            {
                // Only mixed pools can opt Google accounts into explicit operator text.
                // Google-only pools lock template selection to passthrough in the panel.
                if pool.provider_scope == ProviderScope::Mixed
                    && matches!(
                        pool.system_prompt_mode,
                        SystemPromptMode::Override | SystemPromptMode::Append
                    )
                    && !pool.system_prompt_text.trim().is_empty()
                {
                    return build_prompt_policy(
                        pool.system_prompt_mode,
                        &pool.system_prompt_preset,
                        &pool.system_prompt_text,
                        pool.client_system_policy,
                        member_mask().unwrap_or(pool.prompt_mask_mode),
                        ThinkingSignatureReplaceMode::Inherit,
                        PromptPolicySource::Pool,
                    );
                }
                // Google-only pools have historically persisted a forced `off` alongside
                // passthrough. It conveys no operator choice. Mixed pools have a real switch.
                let pool_mask = match (
                    pool.provider_scope,
                    pool.system_prompt_mode,
                    pool.prompt_mask_mode,
                ) {
                    (ProviderScope::Google, SystemPromptMode::Passthrough, PromptMaskMode::Off) => {
                        PromptMaskMode::Inherit
                    }
                    (_, _, mode) => mode,
                };
                member_mask().unwrap_or(pool_mask)
            } else {
                PromptMaskMode::Off
            };
            return ResolvedPromptPolicy {
                mode: SystemPromptMode::Passthrough,
                preset: None,
                text: None,
                client_system_policy: None,
                prompt_mask_mode,
                thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
                source: PromptPolicySource::ProviderExempt,
            };
        }

        let resolved_mask = member_mask().unwrap_or(pool.prompt_mask_mode);

        if pool.system_prompt_mode == SystemPromptMode::InheritGlobal {
            let g = &self.raw.global_prompt_policy;
            return build_prompt_policy(
                g.mode,
                &g.preset,
                &g.text,
                g.client_system_policy,
                resolved_mask,
                ThinkingSignatureReplaceMode::Inherit,
                PromptPolicySource::Global,
            );
        }

        let resolved_thinking_sig = if pool.system_prompt_mode == SystemPromptMode::ZeroInject {
            pool.thinking_signature_replace_mode
        } else {
            ThinkingSignatureReplaceMode::Inherit
        };

        build_prompt_policy(
            pool.system_prompt_mode,
            &pool.system_prompt_preset,
            &pool.system_prompt_text,
            pool.client_system_policy,
            resolved_mask,
            resolved_thinking_sig,
            PromptPolicySource::Pool,
        )
    }

    /// Check Anthropic cross-prompt fallback guard between `from` and `to`.
    pub fn fallback_prompt_allowed(&self, from: &PoolConfig, to: &PoolConfig) -> bool {
        if from.allow_cross_prompt_fallback {
            return true;
        }
        if !matches!(
            from.provider_scope,
            ProviderScope::Anthropic | ProviderScope::Mixed | ProviderScope::Api
        ) {
            return true;
        }
        let m1 = effective_pool_prompt_mode(&self.raw, from);
        let m2 = effective_pool_prompt_mode(&self.raw, to);
        m1 == m2
    }
}

fn effective_pool_prompt_mode(raw: &ConfigSnapshot, pool: &PoolConfig) -> SystemPromptMode {
    if matches!(
        pool.provider_scope,
        ProviderScope::Openai | ProviderScope::Google
    ) {
        return SystemPromptMode::Passthrough;
    }
    let raw_mode = if pool.system_prompt_mode == SystemPromptMode::InheritGlobal {
        raw.global_prompt_policy.mode
    } else {
        pool.system_prompt_mode
    };
    if raw_mode == SystemPromptMode::InheritGlobal {
        SystemPromptMode::Official
    } else {
        raw_mode
    }
}

fn build_prompt_policy(
    mode: SystemPromptMode,
    preset: &compact_str::CompactString,
    text: &str,
    client_policy: scheduler_proto::ClientSystemPolicy,
    prompt_mask_mode: PromptMaskMode,
    thinking_signature_replace_mode: ThinkingSignatureReplaceMode,
    source: PromptPolicySource,
) -> ResolvedPromptPolicy {
    match mode {
        SystemPromptMode::Official | SystemPromptMode::InheritGlobal => ResolvedPromptPolicy {
            mode: SystemPromptMode::Official,
            preset: Some(if preset.is_empty() {
                compact_str::CompactString::const_new("official_full")
            } else {
                preset.clone()
            }),
            text: None,
            client_system_policy: None,
            prompt_mask_mode,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            source,
        },
        SystemPromptMode::ZeroInject | SystemPromptMode::Passthrough => ResolvedPromptPolicy {
            mode,
            preset: None,
            text: None,
            client_system_policy: None,
            prompt_mask_mode,
            thinking_signature_replace_mode: if mode == SystemPromptMode::ZeroInject {
                thinking_signature_replace_mode
            } else {
                ThinkingSignatureReplaceMode::Inherit
            },
            source,
        },
        SystemPromptMode::Custom => ResolvedPromptPolicy {
            mode: SystemPromptMode::Custom,
            preset: Some(if preset.is_empty() {
                compact_str::CompactString::const_new("custom")
            } else {
                preset.clone()
            }),
            text: None,
            client_system_policy: None,
            prompt_mask_mode,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            source,
        },
        SystemPromptMode::Override => ResolvedPromptPolicy {
            mode,
            preset: None,
            text: Some(text.to_owned()),
            client_system_policy: Some(client_policy),
            prompt_mask_mode,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            source,
        },
        SystemPromptMode::Append => ResolvedPromptPolicy {
            mode,
            preset: None,
            text: Some(text.to_owned()),
            // Append always appends at tail to preserve Prompt Cache prefix.
            client_system_policy: None,
            prompt_mask_mode,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            source,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_prompt_allowed_treats_openai_and_google_pools_as_passthrough() {
        let mut raw = ConfigSnapshot::default();
        raw.global_prompt_policy.mode = SystemPromptMode::Official;
        let snap = IndexedSnapshot::from_config(raw);

        let anthropic_passthrough = PoolConfig {
            id: compact_str::CompactString::const_new("p-anth-pass"),
            provider_scope: ProviderScope::Anthropic,
            system_prompt_mode: SystemPromptMode::Passthrough,
            allow_cross_prompt_fallback: false,
            ..Default::default()
        };
        let anthropic_official = PoolConfig {
            id: compact_str::CompactString::const_new("p-anth-off"),
            provider_scope: ProviderScope::Mixed,
            system_prompt_mode: SystemPromptMode::InheritGlobal,
            allow_cross_prompt_fallback: false,
            ..Default::default()
        };
        let openai_default = PoolConfig {
            id: compact_str::CompactString::const_new("p-openai"),
            provider_scope: ProviderScope::Openai,
            system_prompt_mode: SystemPromptMode::InheritGlobal,
            ..Default::default()
        };
        let google_default = PoolConfig {
            id: compact_str::CompactString::const_new("p-google"),
            provider_scope: ProviderScope::Google,
            system_prompt_mode: SystemPromptMode::InheritGlobal,
            ..Default::default()
        };

        assert!(snap.fallback_prompt_allowed(&anthropic_passthrough, &openai_default));
        assert!(snap.fallback_prompt_allowed(&anthropic_passthrough, &google_default));
        assert!(!snap.fallback_prompt_allowed(&anthropic_official, &openai_default));
        assert!(!snap.fallback_prompt_allowed(&anthropic_official, &google_default));
    }

    #[test]
    fn resolve_prompt_policy_precedence_and_provider_exempt() {
        use compact_str::CompactString;
        use scheduler_proto::{
            BackendNodeConfig, MemberRole, NodeCapacityConfig, NodeType, PoolMemberConfig,
            PromptMaskMode, PromptPolicySource, Provider, WeightTierMode,
        };

        let mut raw = ConfigSnapshot::default();
        raw.global_prompt_policy.mode = SystemPromptMode::Official;
        raw.global_prompt_policy.preset = CompactString::const_new("official_full");
        let snap = IndexedSnapshot::from_config(raw);

        let anth_node = BackendNodeConfig {
            node_key: CompactString::const_new("claude_vm:vm-1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-1"),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 1,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let codex_node = BackendNodeConfig {
            node_key: CompactString::const_new("codex_vm:cx-1"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("cx-1"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 1,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };

        // Pool mask On + member override None -> On.
        let pool_on = PoolConfig {
            id: CompactString::const_new("p-mask-on"),
            provider_scope: ProviderScope::Anthropic,
            system_prompt_mode: SystemPromptMode::Official,
            system_prompt_preset: CompactString::const_new("official"),
            prompt_mask_mode: PromptMaskMode::On,
            members: vec![PoolMemberConfig {
                node_key: CompactString::const_new("claude_vm:vm-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                member_order: 0,
                prompt_mask_override: None,
            }],
            ..Default::default()
        };
        let resolved_on = snap.resolve_prompt_policy(&pool_on, &anth_node);
        assert_eq!(resolved_on.source, PromptPolicySource::Pool);
        assert_eq!(resolved_on.prompt_mask_mode, PromptMaskMode::On);

        // Member override Off overrides pool On.
        let mut pool_member_off = pool_on.clone();
        pool_member_off.members[0].prompt_mask_override = Some(PromptMaskMode::Off);
        let resolved_member_off = snap.resolve_prompt_policy(&pool_member_off, &anth_node);
        assert_eq!(resolved_member_off.prompt_mask_mode, PromptMaskMode::Off);

        // InheritGlobal system prompt mode still inherits/carries resolved prompt_mask_mode.
        let pool_inherit_global = PoolConfig {
            id: CompactString::const_new("p-inherit"),
            provider_scope: ProviderScope::Anthropic,
            system_prompt_mode: SystemPromptMode::InheritGlobal,
            prompt_mask_mode: PromptMaskMode::On,
            members: vec![PoolMemberConfig {
                node_key: CompactString::const_new("claude_vm:vm-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-1"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                member_order: 0,
                prompt_mask_override: None,
            }],
            ..Default::default()
        };
        let resolved_global = snap.resolve_prompt_policy(&pool_inherit_global, &anth_node);
        assert_eq!(resolved_global.source, PromptPolicySource::Global);
        assert_eq!(resolved_global.prompt_mask_mode, PromptMaskMode::On);

        let google = BackendNodeConfig {
            node_type: NodeType::GeminiEnv,
            provider: Provider::Google,
            node_key: "gemini_env:google".into(),
            ..anth_node.clone()
        };
        let mut google_pool = PoolConfig {
            provider_scope: ProviderScope::Google,
            system_prompt_mode: SystemPromptMode::Passthrough,
            prompt_mask_mode: PromptMaskMode::Off,
            ..Default::default()
        };
        let inherited = snap.resolve_prompt_policy(&google_pool, &google);
        assert_eq!(inherited.prompt_mask_mode, PromptMaskMode::Inherit);
        assert_eq!(inherited.mode, SystemPromptMode::Passthrough);
        google_pool.prompt_mask_mode = PromptMaskMode::On;
        assert_eq!(
            snap.resolve_prompt_policy(&google_pool, &google)
                .prompt_mask_mode,
            PromptMaskMode::On
        );
        let mut member = pool_on.members[0].clone();
        member.node_key = google.node_key.clone();
        member.prompt_mask_override = Some(PromptMaskMode::Off);
        google_pool.members.push(member);
        assert_eq!(
            snap.resolve_prompt_policy(&google_pool, &google)
                .prompt_mask_mode,
            PromptMaskMode::Off
        );

        // OpenAI is always exempt.
        let pool_openai = PoolConfig {
            id: CompactString::const_new("p-openai"),
            provider_scope: ProviderScope::Openai,
            prompt_mask_mode: PromptMaskMode::On,
            ..Default::default()
        };
        let resolved_exempt_pool = snap.resolve_prompt_policy(&pool_openai, &anth_node);
        assert_eq!(
            resolved_exempt_pool.source,
            PromptPolicySource::ProviderExempt
        );
        assert_eq!(resolved_exempt_pool.prompt_mask_mode, PromptMaskMode::Off);

        let resolved_exempt_node = snap.resolve_prompt_policy(&pool_on, &codex_node);
        assert_eq!(
            resolved_exempt_node.source,
            PromptPolicySource::ProviderExempt
        );
        assert_eq!(resolved_exempt_node.prompt_mask_mode, PromptMaskMode::Off);
    }

    #[test]
    fn resolve_prompt_policy_carries_thinking_signature_replace_mode_only_for_zero_inject_pools() {
        use scheduler_proto::{NodeCapacityConfig, NodeType, Provider, WeightTierMode};

        let mut raw = ConfigSnapshot::default();
        raw.global_prompt_policy.mode = SystemPromptMode::ZeroInject;
        let snap = IndexedSnapshot::from_config(raw);
        let anth_node = BackendNodeConfig {
            node_key: CompactString::const_new("claude_vm:vm-1"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm-1"),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: Vec::new(),
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                ..Default::default()
            },
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };

        for mode in [
            ThinkingSignatureReplaceMode::Inherit,
            ThinkingSignatureReplaceMode::On,
            ThinkingSignatureReplaceMode::Off,
        ] {
            let zero_pool = PoolConfig {
                id: CompactString::const_new("p-zero"),
                provider_scope: ProviderScope::Anthropic,
                system_prompt_mode: SystemPromptMode::ZeroInject,
                thinking_signature_replace_mode: mode,
                ..Default::default()
            };
            let resolved = snap.resolve_prompt_policy(&zero_pool, &anth_node);
            assert_eq!(resolved.mode, SystemPromptMode::ZeroInject);
            assert_eq!(resolved.source, PromptPolicySource::Pool);
            assert_eq!(resolved.thinking_signature_replace_mode, mode);
        }

        // Non-zero_inject pools (including inherit_global even when global mode is zero_inject)
        // must always resolve thinking_signature_replace_mode to Inherit.
        for prompt_mode in [
            SystemPromptMode::Official,
            SystemPromptMode::Override,
            SystemPromptMode::Append,
            SystemPromptMode::Passthrough,
            SystemPromptMode::InheritGlobal,
        ] {
            let other_pool = PoolConfig {
                id: CompactString::const_new("p-other"),
                provider_scope: ProviderScope::Anthropic,
                system_prompt_mode: prompt_mode,
                thinking_signature_replace_mode: ThinkingSignatureReplaceMode::On,
                ..Default::default()
            };
            let resolved = snap.resolve_prompt_policy(&other_pool, &anth_node);
            assert_eq!(
                resolved.thinking_signature_replace_mode,
                ThinkingSignatureReplaceMode::Inherit,
                "non-zero_inject pool ({prompt_mode:?}) must not apply pool thinking_signature_replace_mode"
            );
        }

        // Prompt-locked providers (OpenAI / Google) always stay Inherit.
        let openai_pool = PoolConfig {
            id: CompactString::const_new("p-openai"),
            provider_scope: ProviderScope::Openai,
            system_prompt_mode: SystemPromptMode::ZeroInject,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::On,
            ..Default::default()
        };
        assert_eq!(
            snap.resolve_prompt_policy(&openai_pool, &anth_node)
                .thinking_signature_replace_mode,
            ThinkingSignatureReplaceMode::Inherit
        );
    }
}
