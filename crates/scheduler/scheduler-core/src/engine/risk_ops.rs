use super::SchedulerEngine;
use crate::risk_guards::{
    AuthDeadTiming, COLD_NODE_CANARY_DURATION_MS, COLD_NODE_IDLE_THRESHOLD_MS,
    DEFAULT_MIN_ACTIVE_NODES_THRESHOLD, DEFAULT_SAFE_CONCURRENCY_PER_ACCOUNT,
    SUBNET_CASCADE_MIN_BANS_24H, SUBNET_CASCADE_PAUSE_COOLDOWN_MS, classify_auth_dead_idle,
    compute_dynamic_key_concurrency_cap,
};
use compact_str::CompactString;
use credential_health::Platform;
use scheduler_proto::{NodeKey, NodeType, SchedulerEventKind};
use std::collections::HashSet;

/// Runtime policy for same-`/24` subnet cascade protection on Claude A-class bans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubnetCascadeConfig {
    pub enabled: bool,
    pub dry_run: bool,
    pub min_bans_in_24h: usize,
    pub cooldown_ms: u64,
}

impl Default for SubnetCascadeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dry_run: true,
            min_bans_in_24h: SUBNET_CASCADE_MIN_BANS_24H,
            cooldown_ms: SUBNET_CASCADE_PAUSE_COOLDOWN_MS,
        }
    }
}

impl SubnetCascadeConfig {
    /// Load policy from environment variables:
    /// - `KIN_SUBNET_CASCADE_MODE`: `off` | `dry_run` | `enforce` (default `dry_run`)
    /// - `KIN_SUBNET_CASCADE_MIN_BANS`: minimum distinct A-class bans in 24h on the same `/24` (default 2)
    /// - `KIN_SUBNET_CASCADE_COOLDOWN_SEC`: protective pause duration in seconds (default 1800)
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("KIN_SUBNET_CASCADE_MODE") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "off" | "disabled" | "0" | "false" => cfg.enabled = false,
                "dry_run" | "dry-run" | "shadow" | "alert" => {
                    cfg.enabled = true;
                    cfg.dry_run = true;
                }
                "enforce" | "on" | "1" | "true" => {
                    cfg.enabled = true;
                    cfg.dry_run = false;
                }
                _ => {}
            }
        }
        if let Ok(raw) = std::env::var("KIN_SUBNET_CASCADE_MIN_BANS") {
            if let Ok(n) = raw.trim().parse::<usize>() {
                if n >= 1 {
                    cfg.min_bans_in_24h = n;
                }
            }
        }
        if let Ok(raw) = std::env::var("KIN_SUBNET_CASCADE_COOLDOWN_SEC") {
            if let Ok(sec) = raw.trim().parse::<u64>() {
                if sec >= 60 {
                    cfg.cooldown_ms = sec.saturating_mul(1_000);
                }
            }
        }
        cfg
    }
}

/// Outcome of evaluating a same-`/24` Claude ban cascade event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubnetCascadeOutcome {
    pub ban_count_24h: usize,
    pub fleet_breaker_tripped: bool,
    pub dry_run: bool,
    pub paused_node_keys: Vec<String>,
}

impl SchedulerEngine {
    /// Record a confirmed real upstream refusal on `node_key`.
    /// When >= 2 refusals land within 10 minutes, automatically applies a 20~30 min
    /// protective cooldown (`refusal_protective_cooldown`) and emits `NodeCooldown`.
    pub fn record_node_upstream_refusal(&self, node_key: &str, now_ms: u64) -> Option<u64> {
        let triggered = self
            .refusal_cooldowns
            .lock()
            .record_refusal(node_key, now_ms)?;
        let (until_ms, cooldown_ms, hit_count) = triggered;
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if st.node_cooldown_until_ms < until_ms {
                st.node_cooldown_until_ms = until_ms;
                st.node_cooldown_reason =
                    Some(CompactString::const_new("refusal_protective_cooldown"));
                st.sync_fast(&rt.fast);
            }
        }
        self.events.emit(
            SchedulerEventKind::NodeCooldown,
            None,
            Some(NodeKey::from(node_key)),
            None,
            Some(format!(
                "refusal_protective_cooldown hits={hit_count} duration_sec={} until_ms={until_ms}",
                cooldown_ms / 1_000
            )),
        );
        Some(until_ms)
    }

    /// Compute `idle_since_last_200_sec` and `discovery_kind` for an `auth_dead` observation.
    pub fn classify_node_auth_dead(&self, node_key: &str, now_ms: u64) -> AuthDeadTiming {
        let last_ok = self
            .nodes
            .get(node_key)
            .map(|rt| {
                rt.fast
                    .last_success_at_ms
                    .load(std::sync::atomic::Ordering::Acquire)
            })
            .unwrap_or(0);
        classify_auth_dead_idle(last_ok, now_ms)
    }

    /// Seed a node's last HTTP 200 timestamp (e.g. from persisted DB state on bootstrap).
    pub fn seed_node_last_success_ms(&self, node_key: &str, last_success_at_ms: u64) {
        if last_success_at_ms == 0 {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if st.last_success_at_ms < last_success_at_ms {
                st.last_success_at_ms = last_success_at_ms;
                st.sync_fast(&rt.fast);
            }
        }
    }

    /// Arm canary wakeup (`concurrency = 1` for `canary_duration_ms`, default 3 min) on every
    /// Anthropic node that has been idle longer than `idle_threshold_ms` (default 2 h).
    /// Call after gateway restart/bootstrap or whenever `reset_priority` changes.
    pub fn arm_cold_node_canaries(
        &self,
        now_ms: u64,
        idle_threshold_ms: u64,
        canary_duration_ms: u64,
    ) -> usize {
        let threshold = if idle_threshold_ms == 0 {
            COLD_NODE_IDLE_THRESHOLD_MS
        } else {
            idle_threshold_ms
        };
        let duration = if canary_duration_ms == 0 {
            COLD_NODE_CANARY_DURATION_MS
        } else {
            canary_duration_ms
        };
        let snap = self.config.load();
        let mut armed = 0usize;
        for node_cfg in &snap.raw.nodes {
            if node_cfg.node_type != NodeType::ClaudeVm {
                continue;
            }
            if let Some(rt) = self.nodes.get(&node_cfg.node_key) {
                let mut st = rt.inner.lock();
                let idle_too_long = st.last_success_at_ms > 0
                    && now_ms.saturating_sub(st.last_success_at_ms) > threshold;
                if idle_too_long && st.schedulable && !st.permanent_unschedulable {
                    let until = now_ms.saturating_add(duration);
                    if st.canary_until_ms < until {
                        st.canary_until_ms = until;
                        st.sync_fast(&rt.fast);
                        armed += 1;
                    }
                }
            }
        }
        armed
    }

    /// Arm multi-stage cold-start warmup on newly hot-added Anthropic (`claude_vm`) nodes that
    /// have never completed a request (`last_success_at_ms == 0`), protecting fresh accounts from
    /// initial concurrency bursts:
    /// - Stage 1 (0..30m and <25 ok reqs): concurrency = 1
    /// - Stage 2 (30m..120m and <80 ok reqs): concurrency = min(base, 2)
    /// - Stage 3 (>=120m or >=80 ok reqs): full tier concurrency
    ///
    /// When `canary_duration_ms > 0`, it also enforces a hard initial concurrency=1 canary window.
    pub fn arm_new_claude_node_canaries(
        &self,
        new_node_keys: &[NodeKey],
        now_ms: u64,
        canary_duration_ms: u64,
    ) -> usize {
        if new_node_keys.is_empty() {
            return 0;
        }
        let duration = if canary_duration_ms == 0 {
            COLD_NODE_CANARY_DURATION_MS
        } else {
            canary_duration_ms
        };
        let until = now_ms.saturating_add(duration);
        let mut armed = 0usize;
        for nk in new_node_keys {
            if let Some(rt) = self.nodes.get(nk) {
                let mut st = rt.inner.lock();
                if st.last_success_at_ms == 0 && st.schedulable && !st.permanent_unschedulable {
                    let mut changed = false;
                    if st.canary_until_ms < until {
                        st.canary_until_ms = until;
                        changed = true;
                    }
                    if st.new_account_warmup_started_ms == 0 {
                        st.new_account_warmup_started_ms = now_ms;
                        st.warmup_completed_requests = 0;
                        changed = true;
                    }
                    if changed {
                        st.sync_fast(&rt.fast);
                        armed += 1;
                    }
                }
            }
        }
        armed
    }

    /// Arm canary wakeup (`concurrency = 1` for 15 min) on newly hot-added Codex nodes.
    pub fn arm_new_codex_node_canaries(&self, new_node_keys: &[NodeKey], now_ms: u64) -> usize {
        if new_node_keys.is_empty() {
            return 0;
        }
        let until = now_ms.saturating_add(crate::risk_guards::NEW_CODEX_WARMUP_DURATION_MS);
        let mut armed = 0usize;
        for nk in new_node_keys {
            if let Some(rt) = self.nodes.get(nk) {
                let mut st = rt.inner.lock();
                if st.last_success_at_ms == 0
                    && st.schedulable
                    && !st.permanent_unschedulable
                    && st.canary_until_ms < until
                {
                    st.canary_until_ms = until;
                    st.sync_fast(&rt.fast);
                    armed += 1;
                }
            }
        }
        armed
    }

    /// Returns `true` when the platform's 1h `FleetBreaker` is currently tripped.
    pub fn is_fleet_breaker_tripped(&self, platform: Platform) -> bool {
        self.health_tracker
            .is_breaker_tripped(platform, self.now_ms())
    }

    /// Convenience helper for callers without a direct `credential-health` dependency.
    pub fn is_claude_fleet_breaker_tripped(&self) -> bool {
        self.is_fleet_breaker_tripped(Platform::Claude)
    }

    /// Pause scheduling on surviving peer nodes (e.g. same `/24` subnet cascade protection).
    /// Returns the list of node keys actually paused.
    pub fn pause_nodes_for_subnet_cascade(
        &self,
        peer_node_keys: &[String],
        reason: &str,
        cooldown_until_ms: u64,
    ) -> Vec<String> {
        let mut paused = Vec::new();
        for nk in peer_node_keys {
            if let Some(rt) = self.nodes.get(nk.as_str()) {
                let mut st = rt.inner.lock();
                if st.schedulable && !st.permanent_unschedulable {
                    if st.node_cooldown_until_ms < cooldown_until_ms {
                        st.node_cooldown_until_ms = cooldown_until_ms;
                        st.node_cooldown_reason = Some(CompactString::from(reason));
                        st.sync_fast(&rt.fast);
                        paused.push(nk.clone());
                    }
                }
            }
        }
        paused
    }

    /// Evaluate and optionally pause surviving Claude peer nodes sharing the dead node's `/24`.
    ///
    /// Safeguards:
    /// - Disabled when `!cfg.enabled`.
    /// - Suppressed whenever the Claude `FleetBreaker` is tripped (avoiding mass cascading pauses
    ///   during an upstream outage or false-ban wave).
    /// - Only triggers `pause_nodes_for_subnet_cascade` when `!cfg.dry_run` and at least
    ///   `cfg.min_bans_in_24h` (default 2) distinct Claude accounts on the same `/24` hit A-class
    ///   ban/auth_dead within 24h; otherwise logs a structured alert only.
    pub fn handle_claude_subnet_cascade(
        &self,
        dead_node_key: &str,
        dead_subnet: &str,
        peer_node_keys: &[String],
        now_ms: u64,
        cfg: &SubnetCascadeConfig,
    ) -> SubnetCascadeOutcome {
        if !cfg.enabled || dead_subnet.trim().is_empty() {
            return SubnetCascadeOutcome {
                ban_count_24h: 0,
                fleet_breaker_tripped: false,
                dry_run: cfg.dry_run,
                paused_node_keys: Vec::new(),
            };
        }
        let ban_count_24h =
            self.subnet_cascade_tracker
                .lock()
                .record_ban(dead_subnet, dead_node_key, now_ms);
        let fleet_breaker_tripped = self
            .health_tracker
            .is_breaker_tripped(Platform::Claude, now_ms);
        let threshold = cfg.min_bans_in_24h.max(1);

        if fleet_breaker_tripped {
            tracing::warn!(
                target: "subnet_cascade",
                dead_node_key,
                subnet = dead_subnet,
                ban_count_24h,
                threshold,
                peer_count = peer_node_keys.len(),
                fleet_breaker_tripped = true,
                "claude fleet breaker tripped; suppressing same-/24 cascade pause"
            );
            return SubnetCascadeOutcome {
                ban_count_24h,
                fleet_breaker_tripped: true,
                dry_run: cfg.dry_run,
                paused_node_keys: Vec::new(),
            };
        }

        if cfg.dry_run || ban_count_24h < threshold || peer_node_keys.is_empty() {
            tracing::warn!(
                target: "subnet_cascade",
                dead_node_key,
                subnet = dead_subnet,
                ban_count_24h,
                threshold,
                dry_run = cfg.dry_run,
                peer_count = peer_node_keys.len(),
                auto_paused = false,
                "same-/24 subnet cascade alert recorded without pausing peers"
            );
            return SubnetCascadeOutcome {
                ban_count_24h,
                fleet_breaker_tripped: false,
                dry_run: cfg.dry_run,
                paused_node_keys: Vec::new(),
            };
        }

        let until_ms = now_ms.saturating_add(cfg.cooldown_ms);
        let paused =
            self.pause_nodes_for_subnet_cascade(peer_node_keys, "subnet_cascade_risk", until_ms);
        for nk in &paused {
            self.events.emit(
                SchedulerEventKind::NodeCooldown,
                None,
                Some(NodeKey::from(nk.as_str())),
                None,
                Some(format!(
                    "subnet_cascade_risk subnet={dead_subnet} dead={dead_node_key} bans_24h={ban_count_24h} until_ms={until_ms}"
                )),
            );
        }
        tracing::warn!(
            target: "subnet_cascade",
            dead_node_key,
            subnet = dead_subnet,
            ban_count_24h,
            threshold,
            paused_count = paused.len(),
            paused_nodes = ?paused,
            until_ms,
            auto_paused = !paused.is_empty(),
            "same-/24 subnet cascade triggered; paused surviving peer nodes"
        );
        SubnetCascadeOutcome {
            ban_count_24h,
            fleet_breaker_tripped: false,
            dry_run: false,
            paused_node_keys: paused,
        }
    }

    /// Dynamic watermark key concurrency cap across the Anthropic (`claude_vm`) nodes visible
    /// to `pool_ids`. A key bound to no pool has no pool to protect, so it gets no cap.
    pub fn dynamic_key_concurrency_cap(
        &self,
        pool_ids: &[String],
        base_max: i64,
        safe_per_account: Option<usize>,
        min_active_threshold: Option<usize>,
        now_ms: u64,
    ) -> Option<i64> {
        let snap = self.config.load();
        let mut seen: HashSet<CompactString> = HashSet::new();
        let mut total_members = 0usize;
        let mut active_nodes = 0usize;
        let mut total_inflight = 0usize;

        let mut visit = |node_key: &str, node_type: NodeType| {
            if node_type != NodeType::ClaudeVm || !seen.insert(CompactString::from(node_key)) {
                return;
            }
            total_members += 1;
            if let Some(rt) = self.nodes.get(node_key) {
                let st = rt.inner.lock();
                let is_active = st.effective_schedulable()
                    && st.proxy_ready
                    && st.effective_crag_license_ok()
                    && !st.permanent_unschedulable
                    && !st.has_transient_ban()
                    && st.node_cooldown_until_ms <= now_ms;
                if is_active {
                    active_nodes += 1;
                }
                total_inflight = total_inflight.saturating_add(st.effective_in_flight() as usize);
            }
        };

        for pid in pool_ids {
            if let Some(pool) = snap
                .raw
                .pools
                .iter()
                .find(|p| p.id.as_str() == pid.as_str())
            {
                for m in &pool.members {
                    if m.enabled {
                        visit(m.node_key.as_str(), m.node_type);
                    }
                }
            }
        }

        compute_dynamic_key_concurrency_cap(
            base_max,
            total_members,
            active_nodes,
            total_inflight,
            safe_per_account.unwrap_or(DEFAULT_SAFE_CONCURRENCY_PER_ACCOUNT),
            min_active_threshold.unwrap_or(DEFAULT_MIN_ACTIVE_NODES_THRESHOLD),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, ManualClock};
    use crate::engine::EngineOptions;
    use crate::risk_guards::{
        AuthDeadDiscoveryKind, COLD_NODE_CANARY_DURATION_MS, COLD_NODE_IDLE_THRESHOLD_MS,
    };
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::Arc;

    fn make_engine_with_claude_nodes(ids: &[&str], now_ms: u64) -> SchedulerEngine {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(now_ms));
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock);
        let mut nodes = Vec::new();
        let mut members = Vec::new();
        for (idx, &id) in ids.iter().enumerate() {
            let nk = NodeKey::from(format!("claude_vm:{id}"));
            nodes.push(BackendNodeConfig {
                node_key: nk.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(id),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 100,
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
            });
            members.push(PoolMemberConfig {
                node_key: nk,
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(id),
                enabled: true,
                member_role: MemberRole::default(),
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: idx as i32,
            });
        }
        let pool = scheduler_proto::PoolConfig {
            id: CompactString::const_new("pool_zero"),
            members,
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            role: Role::Leader,
            controller_epoch: CompactString::const_new("ep-1"),
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                pools: vec![pool],
                nodes,
                ..Default::default()
            },
            ..Default::default()
        });
        engine
    }

    #[test]
    fn refusal_cooldown_canary_auth_dead_watermark_and_subnet_pause_work() {
        let now = 10_000_000_000_u64;
        let engine = make_engine_with_claude_nodes(&["vm1", "vm2", "vm3"], now);

        // 1) Refusal protective cooldown: 2 hits in 10m -> 20m cooldown.
        assert!(
            engine
                .record_node_upstream_refusal("claude_vm:vm1", now)
                .is_none()
        );
        let until = engine
            .record_node_upstream_refusal("claude_vm:vm1", now + 30_000)
            .expect("second refusal must trigger protective cooldown");
        assert_eq!(until, now + 30_000 + 20 * 60 * 1_000);
        {
            let rt = engine.nodes.get("claude_vm:vm1").unwrap();
            let st = rt.inner.lock();
            assert_eq!(st.node_cooldown_until_ms, until);
            assert_eq!(
                st.node_cooldown_reason.as_deref(),
                Some("refusal_protective_cooldown")
            );
        }

        // 2) Auth-dead discovery timing classification.
        engine.seed_node_last_success_ms("claude_vm:vm2", now - 30_000);
        let rt_dead = engine.classify_node_auth_dead("claude_vm:vm2", now);
        assert_eq!(rt_dead.discovery_kind, AuthDeadDiscoveryKind::Realtime);
        assert_eq!(rt_dead.idle_since_last_200_sec, Some(30));

        engine.seed_node_last_success_ms("claude_vm:vm3", 1);
        let delayed_dead = engine.classify_node_auth_dead("claude_vm:vm3", now);
        assert_eq!(
            delayed_dead.discovery_kind,
            AuthDeadDiscoveryKind::DelayedDiscovery
        );

        // 3) Cold-node canary wakeup caps concurrency to 1 for 3 minutes when idle > 2h.
        // Force vm3's last_success_at_ms to >2h ago, then arm canaries.
        {
            let rt = engine.nodes.get("claude_vm:vm3").unwrap();
            let mut st = rt.inner.lock();
            st.last_success_at_ms = now - COLD_NODE_IDLE_THRESHOLD_MS - 60_000;
            st.sync_fast(&rt.fast);
        }
        let armed = engine.arm_cold_node_canaries(now, 0, 0);
        assert_eq!(armed, 1);
        {
            let rt = engine.nodes.get("claude_vm:vm3").unwrap();
            let st = rt.inner.lock();
            let cap = NodeCapacityConfig {
                max_concurrency: 4,
                ..Default::default()
            };
            assert_eq!(st.effective_max_concurrency_at(&cap, now + 1_000), 1);
            assert_eq!(
                st.effective_max_concurrency_at(&cap, now + COLD_NODE_CANARY_DURATION_MS + 1),
                4
            );
        }

        // 4) Dynamic watermark shrinks high-concurrency key (vm1 is in cooldown, 2 active < 4 threshold).
        let shrunk = engine.dynamic_key_concurrency_cap(
            &["pool_zero".to_owned()],
            128,
            Some(3),
            Some(4),
            now,
        );
        assert_eq!(shrunk, Some(6));
        // A key with no bound pool is not measured against every account of the site.
        assert_eq!(
            engine.dynamic_key_concurrency_cap(&[], 128, Some(3), Some(4), now),
            None
        );

        // 5) Same-/24 cascade protection pauses surviving peers.
        let paused = engine.pause_nodes_for_subnet_cascade(
            &["claude_vm:vm2".to_owned()],
            "subnet_cascade_risk",
            now + 600_000,
        );
        assert_eq!(paused, vec!["claude_vm:vm2".to_owned()]);
    }

    #[test]
    fn hot_added_claude_node_via_sync_config_arms_canary_concurrency_one() {
        let now = 20_000_000_000_u64;
        let engine = make_engine_with_claude_nodes(&["vm1", "vm2"], now);
        let cap = NodeCapacityConfig {
            max_concurrency: 4,
            ..Default::default()
        };

        // Initial bootstrap nodes should keep full concurrency when not idle-cold.
        for id in ["vm1", "vm2"] {
            let rt = engine
                .nodes
                .get(format!("claude_vm:{id}").as_str())
                .unwrap();
            let st = rt.inner.lock();
            assert_eq!(st.effective_max_concurrency_at(&cap, now + 1_000), 4);
        }

        // Hot-add fresh Claude node `vm3` via sync_config.
        let cur = engine.config.load();
        let mut nodes = cur.raw.nodes.clone();
        let mut pools = cur.raw.pools.clone();
        let mut vm3 = nodes[0].clone();
        vm3.node_key = NodeKey::from("claude_vm:vm3");
        vm3.node_id = CompactString::const_new("vm3");
        nodes.push(vm3);
        pools[0].members.push(PoolMemberConfig {
            node_key: NodeKey::from("claude_vm:vm3"),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm3"),
            enabled: true,
            member_role: MemberRole::default(),
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 2,
        });
        let resp = engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: 2,
            config_snapshot: ConfigSnapshot {
                config_version: 2,
                pools,
                nodes,
                ..Default::default()
            },
        });
        assert!(resp.applied);

        // Freshly hot-added `vm3` ramps across 3 cold-start stages:
        // Stage 1 (0..30m and <25 ok reqs) => 1
        // Stage 2 (30..120m and <80 ok reqs) => min(4, 2) = 2
        // Stage 3 (>=120m or >=80 ok reqs) => full 4
        // Existing nodes remain unaffected.
        {
            let rt = engine.nodes.get("claude_vm:vm3").unwrap();
            let st = rt.inner.lock();
            assert_eq!(st.effective_max_concurrency_at(&cap, now + 1_000), 1);
            assert_eq!(
                st.effective_max_concurrency_at(&cap, now + COLD_NODE_CANARY_DURATION_MS + 1),
                1
            );
            assert_eq!(
                st.effective_max_concurrency_at(
                    &cap,
                    now + crate::risk_guards::NEW_CLAUDE_WARMUP_STAGE1_MS + 60_000
                ),
                2
            );
            assert_eq!(
                st.effective_max_concurrency_at(
                    &cap,
                    now + crate::risk_guards::NEW_CLAUDE_WARMUP_STAGE2_MS + 60_000
                ),
                4
            );
        }
        {
            let rt = engine.nodes.get("claude_vm:vm3").unwrap();
            let mut st = rt.inner.lock();
            st.warmup_completed_requests = crate::risk_guards::NEW_CLAUDE_WARMUP_STAGE2_OK_REQS;
            assert_eq!(
                st.effective_max_concurrency_at(&cap, now + COLD_NODE_CANARY_DURATION_MS + 1),
                4
            );
        }
        for id in ["vm1", "vm2"] {
            let rt = engine
                .nodes
                .get(format!("claude_vm:{id}").as_str())
                .unwrap();
            let st = rt.inner.lock();
            assert_eq!(st.effective_max_concurrency_at(&cap, now + 1_000), 4);
        }
    }

    #[test]
    fn claude_subnet_cascade_requires_two_bans_respects_dry_run_and_fleet_breaker() {
        let now = 30_000_000_000_u64;
        let ids = ["vm1", "vm2", "vm3", "vm4", "vm5", "vm6", "vm7", "vm8"];
        let engine = make_engine_with_claude_nodes(&ids, now);
        let peers = vec!["claude_vm:vm3".to_owned(), "claude_vm:vm4".to_owned()];

        // 1. Default config is dry_run=true; first ban on /24 stays below threshold (2) -> alert only.
        let default_cfg = SubnetCascadeConfig::default();
        assert!(
            default_cfg.dry_run,
            "subnet cascade must default to dry_run"
        );
        let cfg = SubnetCascadeConfig {
            dry_run: false,
            ..SubnetCascadeConfig::default()
        };
        let out1 =
            engine.handle_claude_subnet_cascade("claude_vm:vm1", "192.0.2.0/24", &peers, now, &cfg);
        assert_eq!(out1.ban_count_24h, 1);
        assert!(out1.paused_node_keys.is_empty());

        // 2. Second ban on same /24 in default dry_run mode -> reaches 2, still no pause.
        let out_dry = engine.handle_claude_subnet_cascade(
            "claude_vm:vm2",
            "192.0.2.0/24",
            &peers,
            now + 60_000,
            &default_cfg,
        );
        assert_eq!(out_dry.ban_count_24h, 2);
        assert!(out_dry.dry_run);
        assert!(out_dry.paused_node_keys.is_empty());

        // 3. Enforced mode on same /24 (count already >= 2) -> pauses surviving peers.
        let out_enforced = engine.handle_claude_subnet_cascade(
            "claude_vm:vm2",
            "192.0.2.0/24",
            &peers,
            now + 61_000,
            &cfg,
        );
        assert_eq!(out_enforced.ban_count_24h, 2);
        assert_eq!(out_enforced.paused_node_keys, peers);

        // 4. Trip Claude FleetBreaker (>5 distinct quarantined incidents) -> suppresses cascade on a new /24.
        let mut snap = engine.config.load().raw.clone();
        snap.credential_health.claude = scheduler_proto::CredentialHealthMode::Enforce;
        engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: 2,
            config_snapshot: snap,
        });
        for (i, id) in ids.iter().take(6).enumerate() {
            let _ = engine.observe_health(scheduler_proto::HealthObserveRequest {
                node_key: NodeKey::from(format!("claude_vm:{id}")),
                source: CompactString::const_new("inference"),
                http_status: Some(403),
                error_code: Some(CompactString::const_new("account_banned")),
                observed_at_ms: Some(now + 100_000 + i as u64),
                ..Default::default()
            });
        }
        assert!(engine.is_fleet_breaker_tripped(Platform::Claude));

        let other_peers = vec!["claude_vm:vm8".to_owned()];
        let _ = engine.handle_claude_subnet_cascade(
            "claude_vm:vm6",
            "198.51.100.0/24",
            &other_peers,
            now + 120_000,
            &cfg,
        );
        let out_suppressed = engine.handle_claude_subnet_cascade(
            "claude_vm:vm7",
            "198.51.100.0/24",
            &other_peers,
            now + 121_000,
            &cfg,
        );
        assert_eq!(out_suppressed.ban_count_24h, 2);
        assert!(out_suppressed.fleet_breaker_tripped);
        assert!(
            out_suppressed.paused_node_keys.is_empty(),
            "FleetBreaker must suppress same-/24 cascade pause"
        );
    }
}
