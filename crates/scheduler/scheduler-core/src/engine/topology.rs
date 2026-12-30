use super::{
    ExistingNodeAugment, RESET_WATERMARK_TTL_MS, SchedulerEngine, UnbindScope,
    format_node_key_for_platform, infer_node_type_from_key, node_type_mask, platform_for_node_type,
};
use crate::admission;
use crate::affinity::MachineStick;
use crate::daily_gate::DailySessionLedger;
use crate::health;
use crate::node_state::ModelCooldownEntry;
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, BootstrapResponse, ConfigSnapshot, ConfigSyncRequest,
    ConfigSyncResponse, CredentialHealthMode, LeaseId, MemberRole, NodeKey, NodePenaltyDto,
    NodeTelemetryUpdate, NodeType, PoolConfig, PoolId, PoolMemberConfig, Provider, ReleaseOutcome,
    ScheduleError, SchedulerEventKind, ScopedMachineKey, ScopedSessionKey, StickyBindingDto,
    StickyResetWatermarkDto, StickyScopeKind, TelemetryBatchRequest, TelemetryBatchResponse,
    TelemetrySource,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// A zero window revokes the idle start, even when a racing release sampled a
// later timestamp than config sync. Widening must never extend an existing seat.
fn bounded_idle_deadline(
    pool: Option<&PoolConfig>,
    sticky: bool,
    start: u64,
    current: u64,
) -> Option<u64> {
    let pool = pool.filter(|pool| !sticky || pool.session_sticky_enabled)?;
    let window = pool.idle_window_ms();
    (window > 0 && current > start).then(|| current.min(start.saturating_add(window)))
}

#[derive(Clone, Debug, Default)]
struct ExternalNodeOverlay {
    nodes: Vec<BackendNodeConfig>,
    augments: Vec<ExistingNodeAugment>,
    pool_ids: Vec<CompactString>,
}

#[derive(Default)]
pub(super) struct TopologyOverlayState {
    base_snapshot: ConfigSnapshot,
    overlays: BTreeMap<String, ExternalNodeOverlay>,
}

struct MergedTopology {
    snapshot: ConfigSnapshot,
    overlay_reenabled_nodes: HashSet<NodeKey>,
    overlay_added_models: HashMap<NodeKey, Vec<CompactString>>,
    bypass_crag_license_nodes: HashSet<NodeKey>,
}

impl TopologyOverlayState {
    fn build_merged(&self) -> MergedTopology {
        let mut snap = self.base_snapshot.clone();
        let mut overlay_reenabled_nodes: HashSet<NodeKey> = HashSet::new();
        let mut overlay_added_models: HashMap<NodeKey, Vec<CompactString>> = HashMap::new();
        let mut bypass_crag_license_nodes: HashSet<NodeKey> = HashSet::new();

        for overlay in self.overlays.values() {
            if overlay.nodes.is_empty() && overlay.augments.is_empty() {
                continue;
            }
            if !overlay.nodes.is_empty() {
                for pool_id in &overlay.pool_ids {
                    if !snap.pools.iter().any(|p| p.id == *pool_id) {
                        snap.pools.push(PoolConfig {
                            id: pool_id.clone(),
                            ..Default::default()
                        });
                    }
                }
            }
            for aug in &overlay.augments {
                let Some(existing) = snap.nodes.iter_mut().find(|n| n.node_key == aug.node_key)
                else {
                    continue;
                };
                if !existing.supported_models.is_empty() && !aug.extra_supported_models.is_empty() {
                    let added_entry = overlay_added_models
                        .entry(existing.node_key.clone())
                        .or_default();
                    for model in &aug.extra_supported_models {
                        if !existing
                            .supported_models
                            .iter()
                            .any(|m| m.eq_ignore_ascii_case(model.as_str()))
                        {
                            existing.supported_models.push(model.clone());
                            if !added_entry
                                .iter()
                                .any(|m| m.eq_ignore_ascii_case(model.as_str()))
                            {
                                added_entry.push(model.clone());
                            }
                        }
                    }
                }
                let node_type = existing.node_type;
                let node_id = existing.node_id.clone();
                if aug.force_enable_if_disabled {
                    if !existing.enabled {
                        existing.enabled = true;
                        overlay_reenabled_nodes.insert(aug.node_key.clone());
                    }
                    for pool_id in &overlay.pool_ids {
                        if let Some(pool) = snap.pools.iter_mut().find(|p| p.id == *pool_id) {
                            if let Some(member) =
                                pool.members.iter_mut().find(|m| m.node_key == aug.node_key)
                            {
                                if !member.enabled {
                                    member.enabled = true;
                                    overlay_reenabled_nodes.insert(aug.node_key.clone());
                                }
                            } else {
                                let next_order = (pool.members.len() as i32) + 1;
                                pool.members.push(PoolMemberConfig {
                                    node_key: aug.node_key.clone(),
                                    node_type,
                                    node_id: node_id.clone(),
                                    enabled: true,
                                    member_role: MemberRole::Active,
                                    weight_tier_override: None,
                                    sub_weight_override: None,
                                    prompt_mask_override: None,
                                    member_order: next_order,
                                });
                                overlay_reenabled_nodes.insert(aug.node_key.clone());
                            }
                        }
                    }
                }
                if aug.bypass_crag_license_gate {
                    bypass_crag_license_nodes.insert(aug.node_key.clone());
                }
            }
            for node in &overlay.nodes {
                if snap.nodes.iter().any(|n| n.node_key == node.node_key) {
                    continue;
                }
                let node_key = node.node_key.clone();
                let node_type = node.node_type;
                let node_id = node.node_id.clone();
                let node_enabled = node.enabled;
                snap.nodes.push(node.clone());
                for pool_id in &overlay.pool_ids {
                    if let Some(pool) = snap.pools.iter_mut().find(|p| p.id == *pool_id) {
                        if !pool.members.iter().any(|m| m.node_key == node_key) {
                            let next_order = (pool.members.len() as i32) + 1;
                            pool.members.push(PoolMemberConfig {
                                node_key: node_key.clone(),
                                node_type,
                                node_id: node_id.clone(),
                                enabled: node_enabled,
                                member_role: MemberRole::Active,
                                weight_tier_override: None,
                                sub_weight_override: None,
                                prompt_mask_override: None,
                                member_order: next_order,
                            });
                        }
                    }
                }
            }
        }
        MergedTopology {
            snapshot: snap,
            overlay_reenabled_nodes,
            overlay_added_models,
            bypass_crag_license_nodes,
        }
    }
}

type SnapshotEvictions = (SmallVec<[NodeKey; 8]>, SmallVec<[(PoolId, NodeKey); 8]>);

fn compute_snapshot_evictions(
    cur: &IndexedSnapshot,
    indexed: &IndexedSnapshot,
) -> SnapshotEvictions {
    let mut evict_nodes: SmallVec<[NodeKey; 8]> = SmallVec::new();
    for old_node in &cur.raw.nodes {
        let removed_or_disabled = indexed
            .get_node(&old_node.node_key)
            .is_none_or(|n| !n.enabled);
        if removed_or_disabled && !evict_nodes.contains(&old_node.node_key) {
            evict_nodes.push(old_node.node_key.clone());
        }
    }
    for new_node in &indexed.raw.nodes {
        if !new_node.enabled
            && cur
                .get_node(&new_node.node_key)
                .is_none_or(|old| old.enabled)
            && !evict_nodes.contains(&new_node.node_key)
        {
            evict_nodes.push(new_node.node_key.clone());
        }
    }
    let mut evict_pool_nodes: SmallVec<[(PoolId, NodeKey); 8]> = SmallVec::new();
    for old_pool in &cur.raw.pools {
        let new_pool = indexed.get_pool(&old_pool.id);
        for old_member in &old_pool.members {
            let removed_or_disabled = new_pool.is_none_or(|np| {
                np.members
                    .iter()
                    .find(|m| m.node_key == old_member.node_key)
                    .is_none_or(|nm| !nm.enabled)
            });
            if removed_or_disabled {
                evict_pool_nodes.push((old_pool.id.clone(), old_member.node_key.clone()));
            }
        }
    }
    for new_pool in &indexed.raw.pools {
        for new_member in &new_pool.members {
            if !new_member.enabled {
                let pair = (new_pool.id.clone(), new_member.node_key.clone());
                if !evict_pool_nodes.contains(&pair) {
                    evict_pool_nodes.push(pair);
                }
            }
        }
    }
    (evict_nodes, evict_pool_nodes)
}

enum TelemetryIngress<'a> {
    Batch,
    Codex(&'a scheduler_proto::CodexGrant),
}

impl SchedulerEngine {
    /// Populate `SchedulerEngine` topology directly from PG18 (`scheduler_pools`,
    /// `scheduler_pool_members`, `proxies`, `RuntimeViewStore`) before hosted Node pushes
    /// `/internal/v1/bootstrap`.
    ///
    /// Keeps `config_version = 0` and `control_plane_bootstrapped = false` so hosted Node's first
    /// `/internal/v1/bootstrap` or `/internal/v1/config/sync` (`config_version >= 1`) takes over
    /// seamlessly, and refuses to overwrite once control-plane bootstrap has landed.
    pub fn hydrate_topology_from_db(&self, mut snapshot: ConfigSnapshot) -> bool {
        if self.control_plane_bootstrapped.load(Ordering::Acquire) {
            return false;
        }
        if snapshot.pools.is_empty() && snapshot.nodes.is_empty() {
            return false;
        }
        let now = self.now_ms();
        snapshot.config_version = 0;
        for node in &snapshot.nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }
        let (merged_nodes, bypass_crag_license_nodes) = {
            let mut topo = self.topology_overlay.lock();
            if self.control_plane_bootstrapped.load(Ordering::Acquire) {
                return false;
            }
            topo.base_snapshot = snapshot;
            let merged = topo.build_merged();
            let node_meta: Vec<(NodeKey, u32, Provider)> = merged
                .snapshot
                .nodes
                .iter()
                .map(|n| (n.node_key.clone(), n.capacity.max_concurrency, n.provider))
                .collect();
            let bypass_set = merged.bypass_crag_license_nodes;
            let indexed = IndexedSnapshot::from_config_with_nodes_and_overlay(
                merged.snapshot,
                &self.nodes,
                merged.overlay_reenabled_nodes,
                merged.overlay_added_models,
                bypass_set.clone(),
            );
            self.publish_and_reconcile(indexed, &[], false, now);
            self.bootstrapped.store(true, Ordering::Release);
            (node_meta, bypass_set)
        };
        for (nk, max_conc, provider) in merged_nodes {
            let rt = self.get_or_ensure_node_state(&nk);
            rt.apply_config_sync(max_conc);
            health::mark_provider_healthy(&self.provider_last_healthy, provider, now);
        }
        let _ = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);
        self.config_notify.notify_waiters();
        self.try_handoff_all_waiting_pools();
        true
    }

    /// Returns `true` when `node_key`'s CRAG side is disabled in `base_snapshot` or has
    /// `crag_license_ok == false` / `schedulable == false` (and was only admitted because an
    /// external overlay bypassed CRAG gates for non-CRAG transports like `google_ai_plan`).
    pub fn is_node_crag_unavailable(&self, node_key: &str) -> bool {
        let snap = self.config.load();
        if snap.is_overlay_reenabled(node_key) {
            return true;
        }
        if snap.has_overlay_bypass_crag_license(node_key) {
            return self.nodes.get(node_key).is_some_and(|rt| {
                let st = rt.inner.lock();
                !st.crag_license_ok || !st.schedulable
            });
        }
        false
    }

    /// Returns `false` when `node_key`'s live runtime state is hard-unavailable
    /// (permanent ban, `!effective_schedulable()`, `!proxy_ready`, or `!effective_crag_license_ok()`).
    pub fn is_node_effectively_schedulable(&self, node_key: &str) -> bool {
        let Some(rt) = self.nodes.get(node_key) else {
            return true;
        };
        let st = rt.inner.lock();
        !st.permanent_unschedulable
            && st.effective_schedulable()
            && st.proxy_ready
            && st.effective_crag_license_ok()
    }

    /// The health verdict has let this Google account in: its credential works, even while a
    /// quota or a cooldown holds it back right now. Unlike [`Self::is_node_effectively_schedulable`]
    /// it does not flip with short limits. Accounts without a verdict count as working.
    pub fn is_gemini_account_verified(&self, node_key: &str) -> bool {
        let Some(rt) = self.nodes.get(node_key) else {
            return true;
        };
        let st = rt.inner.lock();
        !st.permanent_unschedulable
            && st
                .gemini_health
                .as_ref()
                .is_none_or(|h| matches!(h.status, "available" | "restricted"))
    }

    fn sync_overlay_runtime_flags(
        &self,
        bypass_crag_license_nodes: &HashSet<NodeKey>,
    ) -> Vec<NodeKey> {
        for nk in bypass_crag_license_nodes {
            let rt = self.get_or_ensure_node_state(nk);
            rt.set_bypass_crag_license_gate(true);
        }
        let mut newly_unavail = Vec::new();
        for entry in self.nodes.iter() {
            let should_bypass = bypass_crag_license_nodes.contains(entry.key());
            entry.value().set_bypass_crag_license_gate(should_bypass);
            if !should_bypass {
                let st = entry.value().inner.lock();
                if !st.effective_crag_license_ok() || !st.effective_schedulable() {
                    newly_unavail.push(entry.key().clone());
                }
            }
        }
        newly_unavail
    }

    /// Overlay standalone Rust-owned nodes (e.g. Google AI Plan standalone accounts) on top of
    /// the current topology WITHOUT touching `config_version` or `control_plane_bootstrapped`.
    ///
    /// - Preserves Node control-plane `config_version` monotonicity (`bootstrap` & `sync_config`
    ///   automatically re-apply all registered external overlays atomically).
    /// - Removes deleted standalone nodes immediately and evicts their sticky bindings.
    /// - Marks `bootstrapped = true` when at least one overlay node exists so standalone-only
    ///   gateways can serve traffic without CRAGGemini or hosted Node.
    pub fn sync_external_nodes(
        &self,
        namespace: &str,
        nodes: Vec<BackendNodeConfig>,
        pool_ids: &[&str],
    ) -> bool {
        self.sync_external_nodes_with_augments(namespace, nodes, Vec::new(), pool_ids)
    }

    /// Version-neutral external topology overlay supporting both standalone nodes (`nodes`) and
    /// existing-node augmentations (`augments`, e.g. advertising Google AI Plan models and
    /// bypassing CRAG-side disable/license gates on explicitly `google_ai_plan`-routed shared
    /// accounts without mutating `config_version` or `control_plane_bootstrapped`).
    pub fn sync_external_nodes_with_augments(
        &self,
        namespace: &str,
        nodes: Vec<BackendNodeConfig>,
        augments: Vec<ExistingNodeAugment>,
        pool_ids: &[&str],
    ) -> bool {
        let now = self.now_ms();
        let overlay_node_keys: HashSet<NodeKey> =
            nodes.iter().map(|n| n.node_key.clone()).collect();
        for node in &nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }
        for aug in &augments {
            if aug.bypass_crag_license_gate {
                let _ = self.get_or_ensure_node_state(&aug.node_key);
            }
        }

        let (node_meta, evict_nodes, bypass_crag_license_nodes) = {
            let mut topo = self.topology_overlay.lock();
            let prev_overlay = topo.overlays.get(namespace);
            let empty_incoming = nodes.is_empty() && augments.is_empty();
            let same_overlay = match prev_overlay {
                None => empty_incoming,
                Some(prev) => {
                    prev.pool_ids.len() == pool_ids.len()
                        && prev
                            .pool_ids
                            .iter()
                            .zip(pool_ids.iter())
                            .all(|(a, b)| a.as_str() == *b)
                        && prev.augments == augments
                        && prev.nodes.len() == nodes.len()
                        && prev.nodes.iter().zip(nodes.iter()).all(|(a, b)| {
                            a.node_key == b.node_key
                                && a.enabled == b.enabled
                                && a.weight_tier_mode == b.weight_tier_mode
                                && a.weight_tier == b.weight_tier
                                && a.auto_weight_tier == b.auto_weight_tier
                                && a.sub_weight == b.sub_weight
                                && a.supported_models == b.supported_models
                                && a.capacity.max_concurrency == b.capacity.max_concurrency
                                && a.capacity.max_sessions == b.capacity.max_sessions
                                && a.capacity.max_primary_sessions
                                    == b.capacity.max_primary_sessions
                                && a.capacity.max_subagents_per_session
                                    == b.capacity.max_subagents_per_session
                                && a.capacity.sticky_overflow == b.capacity.sticky_overflow
                        })
                }
            };
            if same_overlay && (nodes.is_empty() || self.bootstrapped.load(Ordering::Acquire)) {
                return false;
            }

            if empty_incoming {
                topo.overlays.remove(namespace);
            } else {
                topo.overlays.insert(
                    namespace.to_owned(),
                    ExternalNodeOverlay {
                        nodes,
                        augments,
                        pool_ids: pool_ids.iter().map(|&p| CompactString::from(p)).collect(),
                    },
                );
            }

            let merged = topo.build_merged();
            let has_nodes = !merged.snapshot.nodes.is_empty();
            let node_meta: Vec<(NodeKey, u32, Provider)> = merged
                .snapshot
                .nodes
                .iter()
                .map(|n| (n.node_key.clone(), n.capacity.max_concurrency, n.provider))
                .collect();
            let bypass_set = merged.bypass_crag_license_nodes;
            let indexed = IndexedSnapshot::from_config_with_nodes_and_overlay(
                merged.snapshot,
                &self.nodes,
                merged.overlay_reenabled_nodes,
                merged.overlay_added_models,
                bypass_set.clone(),
            );
            let (_, evict_nodes) = self.publish_and_reconcile(indexed, &[], true, now);
            if has_nodes {
                self.bootstrapped.store(true, Ordering::Release);
            }
            (node_meta, evict_nodes, bypass_set)
        };

        for (nk, max_conc, provider) in node_meta {
            if overlay_node_keys.contains(&nk) {
                let rt = self.get_or_ensure_node_state(&nk);
                rt.apply_config_sync(max_conc);
                health::mark_provider_healthy(&self.provider_last_healthy, provider, now);
            }
        }
        let bypass_evict_nodes = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);
        for nk in &bypass_evict_nodes {
            if !evict_nodes.contains(nk) {
                self.unbind_sticks_for_unavailable_node(None, nk);
            }
        }
        self.config_notify.notify_waiters();
        self.try_handoff_all_waiting_pools();
        true
    }

    /// `/internal/v1/bootstrap`: Full warm-up, orphan epoch lease reaping (also releasing
    /// associated SessionGates!), sticky/penalty/telemetry hydration.
    pub fn bootstrap(&self, mut req: BootstrapRequest) -> BootstrapResponse {
        let now = self.now_ms();
        if let Some(ver) = req.config_version {
            req.config_snapshot.config_version = ver;
        }
        let config_version = req.config_snapshot.config_version;

        // 1. Reap ALL orphan leases belonging to any previous controller_epoch!
        let orphan_ids: Vec<LeaseId> = self
            .leases
            .iter()
            .filter(|entry| entry.value().controller_epoch != req.controller_epoch)
            .map(|entry| entry.key().clone())
            .collect();
        let mut orphans_reaped = 0usize;
        for lid in orphan_ids {
            if self.release_lease_internal(&lid, ReleaseOutcome::Aborted, None, None, None) {
                orphans_reaped += 1;
            }
        }

        // 2. Store role, epoch, node states, and compiled snapshot (preserving external overlays)
        *self.role.lock() = req.role;
        self.events.set_epoch(&req.controller_epoch);

        for node in &req.config_snapshot.nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }

        let (daily_tz, merged_nodes, bypass_crag_license_nodes, sticky_loaded) = {
            let mut topo = self.topology_overlay.lock();
            self.hydrate_reset_watermarks(&req.sticky_reset_watermarks, now);
            topo.base_snapshot = req.config_snapshot;
            let merged = topo.build_merged();
            let node_meta: Vec<(NodeKey, u32, Provider)> = merged
                .snapshot
                .nodes
                .iter()
                .map(|n| (n.node_key.clone(), n.capacity.max_concurrency, n.provider))
                .collect();
            let bypass_set = merged.bypass_crag_license_nodes;
            let indexed = IndexedSnapshot::from_config_with_nodes_and_overlay(
                merged.snapshot,
                &self.nodes,
                merged.overlay_reenabled_nodes,
                merged.overlay_added_models,
                bypass_set.clone(),
            );
            let daily_tz = indexed
                .raw
                .anthropic_quota
                .as_ref()
                .map(|q| q.quota.daily_session_gate.reset_timezone.clone())
                .unwrap_or_else(|| CompactString::const_new("UTC"));
            let (loaded, _) =
                self.publish_and_reconcile(indexed, &req.active_sticky_bindings, false, now);
            self.control_plane_bootstrapped
                .store(true, Ordering::Release);
            (daily_tz, node_meta, bypass_set, loaded)
        };

        for (nk, max_conc, provider) in merged_nodes {
            let rt = self.get_or_ensure_node_state(&nk);
            rt.apply_config_sync(max_conc);
            health::mark_provider_healthy(&self.provider_last_healthy, provider, now);
        }
        let _ = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);

        // 3-4. Session state was applied with the snapshot under the topology lock.
        let penalties_loaded = self.hydrate_penalties(&req.active_penalties, now);

        // 5. Hydrate initial telemetry
        let snap_ref = self.config.load();
        let mut telemetry_loaded = 0usize;
        for upd in &req.initial_telemetry {
            let rt = self.get_or_ensure_node_state(&upd.node_key);
            rt.apply_telemetry_scoped_synced_at(upd, false, TelemetrySource::Full, now, None);
            self.schedule_node_wakeup_if_needed(&upd.node_key, now);
            if let Some(used) = upd.daily_sessions_used {
                let acc_key = snap_ref
                    .get_node(&upd.node_key)
                    .map(DailySessionLedger::account_key)
                    .unwrap_or_else(|| upd.node_key.clone());
                self.daily_ledger
                    .sync_telemetry(&acc_key, used, &daily_tz, now);
            }
            if let Some(used) = upd.daily_images_used {
                let acc_key = snap_ref
                    .get_node(&upd.node_key)
                    .map(DailySessionLedger::account_key)
                    .unwrap_or_else(|| upd.node_key.clone());
                self.daily_image_ledger
                    .sync_telemetry(&acc_key, used, &daily_tz, now);
            }
            telemetry_loaded += 1;
        }

        // 6. Hydrate persisted daily session creations (cross-day session continuation)
        self.daily_ledger
            .hydrate_creations(&req.daily_session_creations, &daily_tz, now);

        // 6b. Hydrate long-lived credential health states (no delta emit, no breaker incident)
        //     and replay active Enforce verdicts onto every active node before Step 7 eviction.
        self.health_tracker
            .hydrate(&req.credential_health_states, now);
        for node in &snap_ref.raw.nodes {
            let _ = self.replay_enforced_health_verdict(
                &node.node_key,
                node.node_type,
                &snap_ref.raw.credential_health,
                now,
            );
        }

        // 7. Match the live release path. A transient 5xx blocks dispatch,
        // but cannot invalidate unrelated parents on a repeated bootstrap.
        let mut evict_nodes: SmallVec<[(NodeKey, UnbindScope); 8]> = SmallVec::new();
        self.route_hints.retain(|key, row| {
            snap_ref.get_pool(&key.pool_id).is_some_and(|pool| {
                !crate::affinity::is_pool_node_hard_unavailable(
                    &snap_ref,
                    pool,
                    &row.node_key,
                    &self.nodes,
                    now,
                )
            })
        });
        for entry in self.nodes.iter() {
            let nk = entry.key().clone();
            let node_cfg = snap_ref.get_node(&nk);
            let (is_hard_unavail, account_invalid) = {
                let st = entry.value().inner.lock();
                (
                    admission::is_node_state_permanently_or_auth_unavailable(&st, node_cfg, now),
                    admission::is_node_state_account_invalid(&st),
                )
            };
            if is_hard_unavail {
                let scope = if account_invalid {
                    UnbindScope::SessionAndDevice
                } else {
                    UnbindScope::SessionOnly
                };
                evict_nodes.push((nk, scope));
            }
        }
        for (nk, scope) in &evict_nodes {
            self.unbind_sticks_matching_with_watermark(None, nk, *scope, false, now);
        }

        let canary_armed = self.arm_cold_node_canaries(now, 0, 0);
        self.bootstrapped.store(true, Ordering::Release);
        self.config_notify.notify_waiters();
        self.try_handoff_all_waiting_pools();

        self.events.emit(
            SchedulerEventKind::Bootstrap,
            None,
            None,
            None,
            Some(format!(
                "config_version={config_version},orphans_reaped={orphans_reaped},canary_armed={canary_armed}"
            )),
        );

        BootstrapResponse {
            ok: true,
            bootstrapped: true,
            role: req.role,
            epoch: req.controller_epoch,
            config_version,
            orphans_reaped,
            sticky_loaded,
            penalties_loaded,
            telemetry_loaded,
        }
    }

    /// Load routing hints, penalties and outbound reset watermarks at startup or promotion.
    pub fn hydrate_persisted_state(
        &self,
        active_sticky_bindings: &[StickyBindingDto],
        active_penalties: &[NodePenaltyDto],
        sticky_reset_watermarks: &[StickyResetWatermarkDto],
    ) -> (usize, usize) {
        let now = self.now_ms();
        self.hydrate_reset_watermarks(sticky_reset_watermarks, now);
        let loaded = self.load_route_hints(active_sticky_bindings, now);
        (loaded, self.hydrate_penalties(active_penalties, now))
    }

    // 008 rows have no caller or lease identity. A replay must never publish
    // parents, seat indexes, recent activity, or overwrite live bindings.
    // `restore_session_sticks` hands each row to its session when it returns.
    fn load_route_hints(&self, bindings: &[StickyBindingDto], now: u64) -> usize {
        let mut loaded = 0;
        for row in bindings.iter().filter(|row| row.expires_at_ms > now) {
            match row.scope_kind {
                StickyScopeKind::Session => {
                    let key =
                        ScopedSessionKey::new(&row.pool_id, row.model_family, &row.identity_id);
                    self.route_hints.insert(key, row.clone());
                }
                StickyScopeKind::Machine => {
                    let key =
                        ScopedMachineKey::new(&row.pool_id, row.model_family, &row.identity_id);
                    self.machine_sticks
                        .entry(key)
                        .or_insert_with(|| MachineStick::from_dto(row));
                }
            }
            loaded += 1;
        }
        loaded
    }

    // Serialize topology writers through seat reconciliation.
    fn publish_and_reconcile(
        &self,
        mut indexed: IndexedSnapshot,
        bindings: &[StickyBindingDto],
        record_watermark: bool,
        now: u64,
    ) -> (usize, SmallVec<[NodeKey; 8]>) {
        // Bind under each node lock before publishing. Old snapshots must pass both
        // the node and snapshot checks during this interval.
        let mut reimports = Vec::new();
        let current = self.config.load();
        for node in &indexed.raw.nodes {
            if node.node_type == NodeType::CodexVm {
                self.codex_prefill.set_node_prior(
                    node.node_key.as_str(),
                    node.codex_trust_theta.unwrap_or(1.0),
                    node.codex_plan_kappa.unwrap_or(1.0),
                );
            }
            if node.node_type == NodeType::GeminiEnv {
                let _guard = self.health_tracker.lock_codex(&node.node_key);
                let rt = self.get_or_ensure_node_state(&node.node_key);
                let binding = indexed.raw.gemini_turn_bindings.get(&node.node_key);
                let (verdict, generation_changed) =
                    self.health_tracker
                        .bind_gemini(&node.node_key, binding, now);
                let mut st = rt.inner.lock();
                if generation_changed || st.gemini_health.is_some() != verdict.is_some() {
                    st.gemini_recheck = None;
                    st.permanent_unschedulable = false;
                    st.permanent_reason = None;
                    st.c_class_backoff_step = 0;
                    st.first_byte_timeout_streak = 0;
                    if st.dataplane_locked_unschedulable {
                        st.dataplane_locked_unschedulable = false;
                        st.unschedulable_reason = None;
                        st.schedulable = true;
                    }
                }
                st.gemini_health = verdict.and_then(|v| v.gemini).map(Arc::new);
                st.sync_fast(&rt.fast);
            }
            if let Some(grant) = indexed.codex_grant(&node.node_key) {
                let _guard = self.health_tracker.lock_codex(&node.node_key);
                // Re-reading an unmirrored file must not undo a PG binding.
                let grant = self
                    .health_tracker
                    .resolve(&node.node_key, &grant)
                    .unwrap_or(grant);
                self.health_tracker.bind_codex(&node.node_key, &grant);
                let member_changed = current
                    .raw
                    .codex_member_hashes
                    .get(&node.node_key)
                    .zip(indexed.raw.codex_member_hashes.get(&node.node_key))
                    .is_some_and(|(old, new)| old != new);
                if self
                    .get_or_ensure_node_state(&node.node_key)
                    .bind_codex_grant(&grant, now, member_changed)
                {
                    reimports.push((node.node_id.clone(), grant));
                }
            }
        }
        indexed.inherit_node_generations(&current);
        let previous = self.config.swap(Arc::new(indexed));
        // A probe must see the published grant or its answer will be rejected as stale.
        if let Some(refresh) = self.codex_reimport_refresh.get() {
            for (id, grant) in reimports {
                refresh(id, grant);
            }
        }
        self.reconcile_session_seats(&previous, bindings, record_watermark, now)
    }

    fn reconcile_session_seats(
        &self,
        previous: &IndexedSnapshot,
        bindings: &[StickyBindingDto],
        record_watermark: bool,
        now: u64,
    ) -> (usize, SmallVec<[NodeKey; 8]>) {
        let config = self.config.load();
        let (evict_nodes, evict_members) = compute_snapshot_evictions(previous, &config);
        let sticky_loaded = self.load_route_hints(bindings, now);

        for nk in &evict_nodes {
            self.unbind_sticks_matching_with_watermark(
                None,
                nk,
                UnbindScope::SessionAndDevice,
                record_watermark,
                now,
            );
        }
        for (pool, nk) in &evict_members {
            self.unbind_sticks_matching_with_watermark(
                Some(pool),
                nk,
                UnbindScope::SessionAndDevice,
                record_watermark,
                now,
            );
        }
        for node in &config.raw.nodes {
            let rt = self.get_or_ensure_node_state(&node.node_key);
            self.reconcile_idle_window(&node.node_key, &rt, now);
        }
        (sticky_loaded, evict_nodes)
    }

    fn hydrate_reset_watermarks(
        &self,
        sticky_reset_watermarks: &[StickyResetWatermarkDto],
        now: u64,
    ) {
        for wm in sticky_reset_watermarks {
            if wm.scope_key.is_empty()
                || wm.reset_generation == 0
                || now.saturating_sub(wm.updated_at_ms) > RESET_WATERMARK_TTL_MS
            {
                continue;
            }
            self.reset_watermarks
                .entry(wm.scope_key.clone())
                .and_modify(|cur| {
                    if wm.reset_generation > cur.reset_generation {
                        cur.reset_generation = wm.reset_generation;
                    }
                    cur.updated_at_ms = cur.updated_at_ms.max(wm.updated_at_ms);
                })
                .or_insert_with(|| wm.clone());
        }
        self.prune_reset_watermarks(now);
    }

    fn hydrate_penalties(&self, active_penalties: &[NodePenaltyDto], now: u64) -> usize {
        let mut penalties_loaded = 0usize;
        for p in active_penalties {
            if self.health_tracker.uses_gemini_model_test(&p.node_key) {
                continue;
            }
            if !p.permanent && p.cooldown_until_ms <= now {
                continue;
            }
            let rt = self.get_or_ensure_node_state(&p.node_key);
            let mut st = rt.inner.lock();
            if p.node_type == NodeType::CodexVm
                && st
                    .codex_grant
                    .as_ref()
                    .and_then(|owner| owner.resolve(&p.node_key, &p.codex_grant))
                    .is_none()
            {
                continue;
            }
            if p.permanent {
                st.permanent_unschedulable = true;
                st.permanent_reason = Some(p.reason.clone());
            } else if p.model_scope.as_str() == "*" {
                st.node_cooldown_until_ms = st.node_cooldown_until_ms.max(p.cooldown_until_ms);
                st.node_cooldown_reason = Some(p.reason.clone());
                st.node_cooldown_step = p.ladder_step;
            } else {
                st.model_cooldowns.insert(
                    p.model_scope.clone(),
                    ModelCooldownEntry {
                        until_ms: p.cooldown_until_ms,
                        reason: p.reason.clone(),
                        ladder_step: p.ladder_step,
                    },
                );
            }
            st.sync_fast(&rt.fast);
            drop(st);
            self.schedule_node_wakeup_if_needed(&p.node_key, now);
            penalties_loaded += 1;
        }
        penalties_loaded
    }

    /// Hydrate persisted `vm_daily_session_creations` rows directly from DB without marking dirty.
    pub fn hydrate_daily_session_creations(
        &self,
        creations: &[scheduler_proto::DailySessionCreationDto],
        now_ms: u64,
    ) -> usize {
        let now = if now_ms == 0 { self.now_ms() } else { now_ms };
        let snap = self.config.load();
        let tz = snap
            .raw
            .anthropic_quota
            .as_ref()
            .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
            .unwrap_or("UTC");
        self.daily_ledger.hydrate_creations(creations, tz, now)
    }

    /// Resolve all configured `NodeKey`s where `session_id` was committed within the 7-day
    /// daily-session retention window (server-verified cross-day continuation).
    pub fn continuing_node_keys_for_session(
        &self,
        session_id: &str,
        platform: Option<&str>,
    ) -> Vec<NodeKey> {
        let now = self.now_ms();
        let entries = self
            .daily_ledger
            .committed_entries_for_session(session_id, platform, now);
        if entries.is_empty() {
            return Vec::new();
        }
        let snap = self.config.load();
        let mut out: Vec<NodeKey> = Vec::new();
        for (plat, acc_key, vm_id) in entries {
            let mut matched_cfg = false;
            for node in &snap.raw.nodes {
                if platform_for_node_type(node.node_type).eq_ignore_ascii_case(plat.as_str())
                    && DailySessionLedger::account_key(node) == acc_key
                {
                    if !out.contains(&node.node_key) {
                        out.push(node.node_key.clone());
                    }
                    matched_cfg = true;
                }
            }
            if !matched_cfg && !vm_id.is_empty() {
                if let Some(nk) = format_node_key_for_platform(plat.as_str(), vm_id.as_str()) {
                    if !out.contains(&nk) {
                        out.push(nk);
                    }
                }
            }
        }
        out
    }

    // Bootstrap may reuse a live scheduler. Reconcile even when the controller
    // supplied no bindings, since a node may still own seats from the old epoch.
    fn reconcile_idle_window(
        &self,
        nk: &NodeKey,
        rt: &crate::node_state::NodeRuntimeState,
        now: u64,
    ) {
        {
            let mut st = rt.inner.lock();
            let config = self.config.load();
            // Shorter windows take effect on existing idle seats without extending expired ones.
            let trim = |key: &ScopedSessionKey,
                        seat: &mut crate::node_state::HeldSeatEntry,
                        sticky: bool| {
                let Some(deadline) = bounded_idle_deadline(
                    config.get_vendor_pool(&key.pool_id, key.model_family),
                    sticky,
                    seat.last_seen_ms,
                    seat.held_until_ms,
                ) else {
                    return false;
                };
                seat.held_until_ms = deadline;
                deadline > now
            };
            st.held_seats.retain(|key, seat| trim(key, seat, true));
            st.rebuild_held_indexes();
            st.codex_recent_sessions
                .retain(|key, seat| trim(key, seat, false));
            st.sync_fast(&rt.fast);
        }
        self.trim_idle_capacity(nk, now);
    }

    pub(super) fn trim_idle_capacity(&self, node: &NodeKey, now: u64) {
        let config = self.config.load();
        let Some(cfg) = config.get_node(node) else {
            return;
        };
        let cap = &cfg.capacity;
        let Some(rt) = self.nodes.get(node) else {
            return;
        };
        let mut st = rt.inner.lock();
        let mut evicted = false;
        while cap.max_sessions > 0 && st.occupied_seat_count_at(now) > cap.max_sessions {
            if st.evict_oldest_idle_held_seat(now).is_none() {
                break;
            }
            evicted = true;
        }
        if evicted {
            st.sync_fast(&rt.fast);
        }
    }

    /// `/internal/v1/config/sync`: Atomic higher-version snapshot replacement via `ArcSwap`.
    pub fn sync_config(&self, mut req: ConfigSyncRequest) -> ConfigSyncResponse {
        let now = self.now_ms();
        for node in &req.config_snapshot.nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }

        let (
            merged_nodes,
            evict_nodes,
            bypass_crag_license_nodes,
            cred_health_policy,
            hot_added_claude_nodes,
            hot_added_codex_nodes,
        ) = {
            let mut topo = self.topology_overlay.lock();
            let cur = self.config.load();
            let cur_ver = cur.config_version();
            if req.config_version <= cur_ver {
                return ConfigSyncResponse {
                    ok: true,
                    applied: false,
                    config_version: cur_ver,
                };
            }

            req.config_snapshot.config_version = req.config_version;
            topo.base_snapshot = req.config_snapshot;
            let merged = topo.build_merged();
            let had_existing_nodes = !cur.raw.nodes.is_empty();
            let hot_added_claude_nodes: Vec<NodeKey> = if had_existing_nodes {
                merged
                    .snapshot
                    .nodes
                    .iter()
                    .filter(|n| {
                        n.node_type == NodeType::ClaudeVm
                            && n.enabled
                            && cur.get_node(&n.node_key).is_none()
                    })
                    .map(|n| n.node_key.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let hot_added_codex_nodes: Vec<NodeKey> = if had_existing_nodes {
                merged
                    .snapshot
                    .nodes
                    .iter()
                    .filter(|n| {
                        n.node_type == NodeType::CodexVm
                            && n.enabled
                            && cur.get_node(&n.node_key).is_none()
                    })
                    .map(|n| n.node_key.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let node_meta: Vec<(NodeKey, NodeType, u32, Provider)> = merged
                .snapshot
                .nodes
                .iter()
                .map(|n| {
                    (
                        n.node_key.clone(),
                        n.node_type,
                        n.capacity.max_concurrency,
                        n.provider,
                    )
                })
                .collect();
            let bypass_set = merged.bypass_crag_license_nodes;
            let indexed = IndexedSnapshot::from_config_with_nodes_and_overlay(
                merged.snapshot,
                &self.nodes,
                merged.overlay_reenabled_nodes,
                merged.overlay_added_models,
                bypass_set.clone(),
            );
            let cred_health_policy = indexed.raw.credential_health;
            let (_, evict_nodes) = self.publish_and_reconcile(indexed, &[], false, now);
            self.bootstrapped.store(true, Ordering::Release);
            self.control_plane_bootstrapped
                .store(true, Ordering::Release);
            (
                node_meta,
                evict_nodes,
                bypass_set,
                cred_health_policy,
                hot_added_claude_nodes,
                hot_added_codex_nodes,
            )
        };

        let mut health_locked_evict_nodes: SmallVec<[NodeKey; 4]> = SmallVec::new();
        for (nk, node_type, max_conc, provider) in merged_nodes {
            let rt = self.get_or_ensure_node_state(&nk);
            let was_locked = rt.inner.lock().dataplane_locked_unschedulable;
            rt.apply_config_sync(max_conc);
            if self
                .replay_enforced_health_verdict(&nk, node_type, &cred_health_policy, now)
                .is_some()
                && !was_locked
                && !evict_nodes.contains(&nk)
            {
                health_locked_evict_nodes.push(nk.clone());
            }
            self.provider_last_healthy
                .entry(provider)
                .or_insert_with(|| AtomicU64::new(now));
        }
        let _ = self.arm_new_claude_node_canaries(&hot_added_claude_nodes, now, 0);
        let _ = self.arm_new_codex_node_canaries(&hot_added_codex_nodes, now);
        let bypass_evict_nodes = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);
        for nk in &bypass_evict_nodes {
            if !evict_nodes.contains(nk) {
                self.unbind_sticks_for_unavailable_node(None, nk);
            }
        }
        for nk in &health_locked_evict_nodes {
            if !bypass_evict_nodes.contains(nk) {
                self.unbind_sticks_for_unavailable_node(None, nk);
            }
        }
        self.config_notify.notify_waiters();
        self.try_handoff_all_waiting_pools();

        self.events.emit(
            SchedulerEventKind::ConfigSync,
            None,
            None,
            None,
            Some(format!("config_version={}", req.config_version)),
        );

        ConfigSyncResponse {
            ok: true,
            applied: true,
            config_version: req.config_version,
        }
    }

    /// Mark which `NodeType`s are owned by the in-process Rust dataplane.
    /// When a `NodeType` is dataplane-owned, non-`TelemetrySource::DataPlane` telemetry updates
    /// are strictly filtered to control-plane static/operational facts so Node's 2s telemetry loop
    /// can never clobber Rust-owned quota/daily_gate/busy/auth_dead runtime state.
    pub fn set_dataplane_owned_node_types(&self, types: &[NodeType]) {
        let mut mask = 0u8;
        for &nt in types {
            mask |= node_type_mask(nt);
        }
        self.dataplane_owned_node_types
            .store(mask, Ordering::Release);
    }

    /// Complete the runtime identity only. The file still owns configuration
    /// and billing, and may be mirrored after this engine has already started.
    pub fn restore_codex_binding(
        &self,
        key: &scheduler_proto::NodeKey,
        owner: &scheduler_proto::CodexGrant,
    ) {
        let _guard = self.health_tracker.lock_codex(key);
        let Some(current) = self.config.load().codex_grant(key) else {
            return;
        };
        if !owner.completes(&current)
            || owner.resolve(key, &current).is_none()
            || self.health_tracker.resolve(key, &current).as_ref() != Some(&current)
        {
            return;
        }
        self.health_tracker.bind_codex(key, owner);
        self.get_or_ensure_node_state(key)
            .bind_codex_grant(owner, self.now_ms(), false);
    }

    #[inline]
    pub fn is_dataplane_owned(&self, node_type: NodeType) -> bool {
        (self.dataplane_owned_node_types.load(Ordering::Acquire) & node_type_mask(node_type)) != 0
    }

    /// `/internal/v1/nodes/telemetry`: High-frequency in-place runtime state update.
    /// Zero `config_version` bump, zero `ArcSwap` rebuild; O(1) targeted queue wakeups.
    pub fn update_telemetry(&self, req: TelemetryBatchRequest) -> TelemetryBatchResponse {
        self.update_telemetry_from(req.source, req)
    }

    /// Scoped telemetry ingress distinguishing `Full`, `ControlPlane`, and `DataPlane` writers.
    pub fn update_telemetry_from(
        &self,
        source: TelemetrySource,
        req: TelemetryBatchRequest,
    ) -> TelemetryBatchResponse {
        self.apply_telemetry_batch(source, req, self.now_ms(), TelemetryIngress::Batch)
    }

    /// Passive Codex readings use the ingress clock for parsing, admission and persistence.
    pub fn update_telemetry_from_at(
        &self,
        source: TelemetrySource,
        req: TelemetryBatchRequest,
        now: u64,
        grant: &scheduler_proto::CodexGrant,
    ) -> TelemetryBatchResponse {
        self.apply_telemetry_batch(source, req, now, TelemetryIngress::Codex(grant))
    }

    /// Whether `upd` is a data-plane `auth_dead` lock for a Claude slot whose attempt began
    /// before the slot's latest OAuth rotation. Such a 401 reports the access token that
    /// rotation replaced, not the credential now in use (#4740), so it must not install the
    /// hard lock. The exemption only withholds a new lock; it never lifts one. Each 401 is
    /// judged by its own attempt's start time, so an attempt on the current credential still
    /// locks the node even while a stale attempt is in flight. A rotation time in the future
    /// is not trusted.
    fn is_stale_auth_dead_observation(
        &self,
        upd: &NodeTelemetryUpdate,
        source: TelemetrySource,
        now: u64,
    ) -> bool {
        if source != TelemetrySource::DataPlane
            || upd.schedulable != Some(false)
            || upd.unschedulable_reason.as_ref().and_then(|r| r.as_deref()) != Some("auth_dead")
            || !upd.node_key.starts_with("claude_vm:")
        {
            return false;
        }
        let Some(started_at_ms) = upd.attempt_started_at_ms else {
            return false;
        };
        // Never hold the `nodes` shard lock while taking `NodeMutable`.
        let Some(rt) = self.nodes.get(&upd.node_key).map(|rt| Arc::clone(&rt)) else {
            return false;
        };
        let rotated_at_ms = rt.inner.lock().credential_rotated_at_ms;
        rotated_at_ms.is_some_and(|rotated| started_at_ms < rotated && rotated <= now)
    }

    fn apply_telemetry_batch(
        &self,
        source: TelemetrySource,
        req: TelemetryBatchRequest,
        now: u64,
        ingress: TelemetryIngress<'_>,
    ) -> TelemetryBatchResponse {
        let snap = self.config.load();
        let daily_tz = snap
            .raw
            .anthropic_quota
            .as_ref()
            .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
            .unwrap_or("UTC");

        let mut updated = 0usize;
        let mut freer_nodes: SmallVec<[NodeKey; 8]> = SmallVec::new();
        let mut unschedulable_nodes: SmallVec<[NodeKey; 8]> = SmallVec::new();

        for upd in &req.nodes {
            let node_cfg = snap.get_node(&upd.node_key);
            let node_type = node_cfg
                .map(|n| n.node_type)
                .or_else(|| infer_node_type_from_key(&upd.node_key));
            let owned = node_type.is_some_and(|nt| self.is_dataplane_owned(nt));
            let control_plane_only = owned && source != TelemetrySource::DataPlane;
            let health_mode = node_type
                .map(|nt| snap.raw.credential_health.mode_for_node_type(nt))
                .unwrap_or(CredentialHealthMode::Off);
            let allow_enable = if health_mode != CredentialHealthMode::Off
                && !self.health_tracker.uses_gemini_model_test(&upd.node_key)
                && source == TelemetrySource::ControlPlane
                && upd.schedulable == Some(true)
            {
                self.health_tracker
                    .can_accept_control_plane_enable(&upd.node_key, now)
            } else {
                true
            };
            let guarded_upd;
            let effective_upd = if !allow_enable && health_mode == CredentialHealthMode::Enforce {
                let mut clone = upd.clone();
                // Strip re-enable without forcing `Some(false)`, so a `SuspectedBan` node
                // (which keeps `schedulable == true` and relies on 5m cooldown) can recheck after 5m.
                clone.schedulable = None;
                clone.unschedulable_reason = None;
                guarded_upd = clone;
                &guarded_upd
            } else {
                if !allow_enable && health_mode == CredentialHealthMode::Shadow {
                    if let Some(nt) = node_type {
                        self.health_tracker.record_control_plane_enable_shadow_diff(
                            nt,
                            &upd.node_key,
                            now,
                        );
                    }
                }
                upd
            };

            let stale_auth_dead;
            let effective_upd = if self.is_stale_auth_dead_observation(upd, source, now) {
                // Drop only the lock fields: quota readings in the same update still apply.
                let mut clone = upd.clone();
                clone.schedulable = None;
                clone.unschedulable_reason = None;
                stale_auth_dead = clone;
                &stale_auth_dead
            } else {
                effective_upd
            };

            let rt = self.get_or_ensure_node_state(&upd.node_key);
            let (was_hard_unavail, was_codex_degraded) = {
                let st = rt.inner.lock();
                (
                    admission::is_node_state_hard_unavailable(&st, node_cfg, now),
                    node_type == Some(NodeType::CodexVm) && st.openai_degraded_restricted,
                )
            };
            let Some(mut became_freer) = rt.apply_telemetry_checked(
                effective_upd,
                control_plane_only,
                source,
                now,
                node_cfg.and_then(|node| node.account_session_key.as_ref()),
                |state| match ingress {
                    TelemetryIngress::Codex(expected) => {
                        let current = snap.codex_grant(&upd.node_key);
                        self.config.load().codex_grant(&upd.node_key) == current
                            && state.codex_grant.as_ref().is_some_and(|owner| {
                                current
                                    .as_ref()
                                    .is_some_and(|g| owner.resolve(&upd.node_key, g).is_some())
                                    && owner.resolve(&upd.node_key, expected).is_some()
                            })
                    }
                    TelemetryIngress::Batch => {
                        source != TelemetrySource::DataPlane
                            || node_type != Some(NodeType::CodexVm)
                            || !owned
                    }
                },
            ) else {
                continue;
            };
            if health_mode == CredentialHealthMode::Enforce
                && source == TelemetrySource::ControlPlane
            {
                let _guard = self.health_tracker.lock_codex(&upd.node_key);
                if let Some(v) = self.health_tracker.verdict_for(&upd.node_key, now) {
                    if self
                        .apply_health_verdict_to_node(&upd.node_key, &v)
                        .is_some()
                    {
                        became_freer = false;
                    }
                }
            }
            let (now_hard_unavail, now_codex_degraded) = {
                let mut st = rt.inner.lock();
                if let Some(node) = node_cfg {
                    st.log_overflow_limit(node);
                }
                (
                    admission::is_node_state_hard_unavailable(&st, node_cfg, now),
                    node_type == Some(NodeType::CodexVm) && st.openai_degraded_restricted,
                )
            };
            if was_codex_degraded && !now_codex_degraded {
                self.codex_prefill
                    .mark_recovered(upd.node_key.as_str(), now);
            } else if !was_codex_degraded && now_codex_degraded {
                self.codex_prefill
                    .record_degradation_event(upd.node_key.as_str());
            }
            if now_hard_unavail
                && (!was_hard_unavail
                    || effective_upd.schedulable == Some(false)
                    || effective_upd.proxy_ready == Some(false)
                    || effective_upd.crag_license_ok == Some(false))
                && !unschedulable_nodes.contains(&upd.node_key)
            {
                unschedulable_nodes.push(upd.node_key.clone());
            }
            if !control_plane_only {
                if let Some(used) = effective_upd.daily_sessions_used {
                    let acc_key = node_cfg
                        .map(DailySessionLedger::account_key)
                        .unwrap_or_else(|| upd.node_key.clone());
                    self.daily_ledger
                        .sync_telemetry(&acc_key, used, daily_tz, now);
                }
            }
            if let Some(used) = effective_upd.daily_images_used {
                let acc_key = node_cfg
                    .map(DailySessionLedger::account_key)
                    .unwrap_or_else(|| upd.node_key.clone());
                self.daily_image_ledger
                    .sync_telemetry(&acc_key, used, daily_tz, now);
            }
            if became_freer {
                freer_nodes.push(upd.node_key.clone());
            }
            updated += 1;
        }

        for nk in &unschedulable_nodes {
            self.unbind_sticks_for_unavailable_node(None, nk);
        }

        for upd in &req.nodes {
            self.schedule_node_wakeup_if_needed(&upd.node_key, now);
        }

        for nk in &freer_nodes {
            self.try_handoff_for_node(nk);
        }

        TelemetryBatchResponse { ok: true, updated }
    }

    pub(super) async fn ensure_fresh_snapshot(
        &self,
        min_config_version: u64,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<Arc<IndexedSnapshot>, ScheduleError> {
        if !self.ready_for_admission() {
            return Err(ScheduleError::NotBootstrapped);
        }
        let snap = self.config.load_full();
        if snap.config_version() >= min_config_version {
            return Ok(snap);
        }

        let barrier_deadline = tokio::time::Instant::now()
            + Duration::from_millis(self.opts.config_barrier_timeout_ms);
        let deadline = match req_deadline {
            Some(rd) => barrier_deadline.min(rd),
            None => barrier_deadline,
        };
        loop {
            let notified = self.config_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let snap = self.config.load_full();
            if snap.config_version() >= min_config_version {
                return Ok(snap);
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let current = self.config.load().config_version();
                if current >= min_config_version {
                    return Ok(self.config.load_full());
                }
                return Err(ScheduleError::ConfigVersionTimeout {
                    requested: min_config_version,
                    current,
                });
            }
        }
    }
}
