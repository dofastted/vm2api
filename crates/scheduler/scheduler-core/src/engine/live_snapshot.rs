use super::SchedulerEngine;
use crate::admission::{self, AdmittedCandidate};
use crate::idle_first::Occupancy;
use crate::tier_rank;
use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_proto::{
    CredentialHealthMode, LiveModelCooldownEntry, LiveNodeSnapshot, LivePoolRankEntry,
    LivePoolSnapshot, LiveSessionEntry, LiveSnapshotResponse, MainPoolKind, MainPoolLiveSummary,
    MemberRole, NodeKey, NodeType, PoolAvailabilityState, PoolConfig, PoolMemberConfig,
};
use std::collections::BTreeMap;

impl SchedulerEngine {
    /// `GET /internal/v1/live`: Strictly read-only two-state SSOT snapshot of live node metrics,
    /// active sessions, queue depths, dry-run pool rankings (restricted sunk to bottom with valid
    /// 0-based `rank: Some(idx)`), and `main_pools` (`anthropic | openai | google`) summaries.
    pub fn live_snapshot(&self) -> LiveSnapshotResponse {
        let now = self.now_ms();
        let snap = self.config.load();
        let dummy_pool = PoolConfig::default();

        // Per-node session-gate waiter attribution: a busy gate pins its queue on the node
        // its session is sticky to (the panel used to project the pool-level depth onto
        // every member, so ten idle nodes all read "排队 10" while one node carried it).
        let node_gate_waiters: DashMap<NodeKey, u32> = DashMap::new();
        for (gate_key, busy, waiters) in self.session_gates.busy_gate_waiters() {
            if !busy || waiters == 0 {
                continue;
            }
            if let Some(stick) = self.session_sticks.get(&gate_key) {
                *node_gate_waiters
                    .entry(stick.pinned_node.clone())
                    .or_insert(0) += waiters as u32;
            }
        }
        // Read both queues before taking node locks. A joint ticket is scoped to its pool,
        // and already handed-off or cancelled tickets no longer count as waiting.
        // A root may have a row on several VMs. Consume each scoped count once,
        // in the snapshot's stable node order, even if its children spilled over.
        let mut queued = self.session_gates.queued_children();
        let mut seen_tickets = std::collections::HashSet::new();
        for pool_id in self.pool_queues.waiting_pool_ids() {
            if let Some(queue) = self.pool_queues.get(&pool_id) {
                let inner = queue.inner.lock();
                for ticket in inner.continuing.iter().chain(&inner.normal) {
                    if ticket.is_claimed()
                        || ticket.tx.is_closed()
                        || !seen_tickets.insert(ticket.ticket_id)
                    {
                        continue;
                    }
                    if let Some(parent) = ticket
                        .req
                        .parent_session_id
                        .as_ref()
                        .filter(|p| !p.is_empty() && **p != ticket.session_key.session_id)
                    {
                        let key = scheduler_proto::ScopedSessionKey {
                            session_id: parent.clone(),
                            ..ticket.session_key.clone()
                        };
                        *queued.entry(key).or_default() += 1;
                    }
                }
            }
        }
        let mut nodes: Vec<LiveNodeSnapshot> = snap
            .raw
            .nodes
            .iter()
            .map(|cfg| {
                let cap = &cfg.capacity;
                let max_primary = cap.max_primary_sessions.unwrap_or(0);
                let max_subagents = cap.max_subagents_per_session;
                let effective_sub_weight = cfg.sub_weight.clamp(1, 1000);
                let sub_weight = effective_sub_weight.min(u16::MAX as u32) as u16;
                let main_pool = cfg.resolved_main_pool();
                let member_stub = PoolMemberConfig {
                    node_key: cfg.node_key.clone(),
                    node_type: cfg.node_type,
                    node_id: cfg.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                };
                let health_mode = snap.raw.credential_health.mode_for_node_type(cfg.node_type);
                let health_verdict = (health_mode != CredentialHealthMode::Off)
                    .then(|| self.health_tracker.verdict_json_for(&cfg.node_key, now))
                    .flatten();
                if let Some(rt) = self.nodes.get(&cfg.node_key) {
                    let st = rt.inner.lock();
                    let weight_tier = cfg
                        .effective_base_weight_tier_at(st.quota_reset_7d_at_ms, now)
                        .clamp(1, 10);
                    let (cls, _) = admission::classify_node_with_state(
                        &snap,
                        &dummy_pool,
                        &member_stub,
                        cfg,
                        Some(&st),
                        None,
                        false,
                        false,
                        false,
                        Some(&self.daily_ledger),
                        Some(&self.account_caps),
                        now,
                    );
                    let mut sessions: Vec<LiveSessionEntry> = st
                        .active_sessions
                        .iter()
                        .filter(|&(_, &cnt)| cnt > 0)
                        .map(|(sk, &cnt)| LiveSessionEntry {
                            session_id: sk.session_id.clone(),
                            inflight: cnt,
                            is_primary: st.active_primary_sessions.contains_key(sk),
                            subagents_queued: queued.remove(sk).unwrap_or(0),
                            subagents_running: st.active_subagents.get(sk).copied().unwrap_or(0),
                            parent_session_id: st
                                .active_session_parents
                                .get(sk)
                                .map(|pk| pk.session_id.clone()),
                            recent_until_ms: None,
                            held_until_ms: st
                                .held_seats
                                .get(sk)
                                .filter(|h| h.held_until_ms > now)
                                .map(|h| h.held_until_ms),
                        })
                        .collect();
                    for (parent, &running) in &st.active_subagents {
                        if !st.active_sessions.contains_key(parent) {
                            sessions.push(LiveSessionEntry {
                                session_id: parent.session_id.clone(),
                                inflight: 0,
                                is_primary: true,
                                subagents_running: running,
                                subagents_queued: queued.remove(parent).unwrap_or(0),
                                parent_session_id: None,
                                recent_until_ms: None,
                                held_until_ms: None,
                            });
                        }
                    }
                    let mut codex_recent_count = 0u32;
                    for (sk, h) in &st.held_seats {
                        if h.held_until_ms > now && !st.has_online_root(sk) {
                            sessions.push(LiveSessionEntry {
                                session_id: sk.session_id.clone(),
                                inflight: 0,
                                is_primary: h.is_primary,
                                subagents_queued: queued.remove(sk).unwrap_or(0),
                                subagents_running: 0,
                                parent_session_id: None,
                                recent_until_ms: None,
                                held_until_ms: Some(h.held_until_ms),
                            });
                        }
                    }
                    if cfg.node_type == NodeType::CodexVm && !st.codex_recent_sessions.is_empty() {
                        for (key, recent) in &st.codex_recent_sessions {
                            if recent.held_until_ms > now && !st.has_seat_for(key, now) {
                                codex_recent_count = codex_recent_count.saturating_add(1);
                                sessions.push(LiveSessionEntry {
                                    session_id: key.session_id.clone(),
                                    inflight: 0,
                                    is_primary: true,
                                    subagents_queued: queued.remove(key).unwrap_or(0),
                                    subagents_running: 0,
                                    parent_session_id: None,
                                    recent_until_ms: Some(recent.held_until_ms),
                                    held_until_ms: None,
                                });
                            }
                        }
                    }
                    sessions.sort_by(|a, b| {
                        b.inflight
                            .cmp(&a.inflight)
                            .then_with(|| a.session_id.cmp(&b.session_id))
                    });
                    let occupied_sessions_count = st.occupied_seat_count_at(now);
                    let occupied_primary_count = st
                        .occupied_primary_seat_count_at(now)
                        .saturating_add(codex_recent_count);
                    let mut model_cooldowns: Vec<LiveModelCooldownEntry> = st
                        .model_cooldowns
                        .iter()
                        .filter(|(_, mc)| mc.until_ms > now)
                        .map(|(scope, mc)| LiveModelCooldownEntry {
                            model_scope: scope.clone(),
                            reason: mc.reason.clone(),
                            cooldown_until_ms: mc.until_ms,
                            cooldown_left_ms: mc.until_ms.saturating_sub(now),
                        })
                        .collect();
                    for (grp, mc) in &st.model_group_cooldowns {
                        if mc.until_ms > now {
                            let scope = admission::format_quota_group_scope(grp.as_str())
                                .unwrap_or_else(|| grp.clone());
                            if !model_cooldowns.iter().any(|e| e.model_scope == scope) {
                                model_cooldowns.push(LiveModelCooldownEntry {
                                    model_scope: scope,
                                    reason: mc.reason.clone(),
                                    cooldown_until_ms: mc.until_ms,
                                    cooldown_left_ms: mc.until_ms.saturating_sub(now),
                                });
                            }
                        }
                    }
                    model_cooldowns.sort_by(|a, b| a.model_scope.cmp(&b.model_scope));
                    let active_model_cooldowns = model_cooldowns.len();
                    LiveNodeSnapshot {
                        node_key: cfg.node_key.clone(),
                        node_type: cfg.node_type,
                        node_id: cfg.node_id.clone(),
                        enabled: cfg.enabled,
                        schedulable: st.schedulable,
                        unschedulable_reason: st.unschedulable_reason.clone(),
                        in_flight: st.in_flight,
                        external_in_flight: st.external_in_flight,
                        effective_in_flight: st.effective_in_flight(),
                        max_concurrency: cap.max_concurrency,
                        effective_max_concurrency: st.effective_max_concurrency(cap),
                        kernel_busy: st.kernel_busy,
                        kernel_ready_slots: st.kernel_ready_slots_at(now),
                        online_sessions: Some(st.online_root_count()),
                        held_sessions: Some(
                            occupied_sessions_count.saturating_sub(st.online_root_count()),
                        ),
                        // Legacy clients include recent history in the list total.
                        active_sessions: occupied_sessions_count.saturating_add(codex_recent_count),
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: occupied_primary_count,
                        max_primary_sessions: max_primary,
                        max_subagents_per_session: max_subagents,
                        sessions,
                        session_queue_depth: node_gate_waiters
                            .get(&cfg.node_key)
                            .map(|v| *v)
                            .unwrap_or(0),
                        recent_rpm: st.recent_rpm_at(now),
                        weight_tier,
                        sub_weight,
                        quota_util_5h_pct: st.effective_quota_5h_pct(now),
                        quota_util_7d_pct: st.effective_quota_7d_pct(now),
                        quota_reset_7d_at_ms: st.quota_reset_7d_at_ms,
                        sink_seq: st.effective_sink_seq(now),
                        consecutive_failures: st.consecutive_failures,
                        probe_in_flight: st.probe_in_flight,
                        permanent_unschedulable: st.permanent_unschedulable,
                        permanent_reason: st.permanent_reason.clone(),
                        node_cooldown_until_ms: st.node_cooldown_until_ms,
                        cooldown_left_ms: st.node_cooldown_until_ms.saturating_sub(now),
                        node_cooldown_reason: st.node_cooldown_reason.clone(),
                        active_model_cooldowns,
                        model_cooldowns,
                        availability_state: cls.availability_state,
                        restricted: cls.restricted,
                        restrict_reasons: cls.restrict_reasons.into_vec(),
                        unavailable_reasons: cls.unavailable_reasons.into_vec(),
                        effective_sub_weight,
                        main_pool,
                        restriction_until_ms: cls.restriction_until_ms,
                        health_verdict,
                        health_mode: Some(health_mode),
                    }
                } else {
                    let weight_tier = cfg.effective_base_weight_tier_at(None, now).clamp(1, 10);
                    let (cls, _) = admission::classify_node_with_state(
                        &snap,
                        &dummy_pool,
                        &member_stub,
                        cfg,
                        None,
                        None,
                        false,
                        false,
                        false,
                        Some(&self.daily_ledger),
                        Some(&self.account_caps),
                        now,
                    );
                    let sessions: Vec<LiveSessionEntry> = Vec::new();
                    let active_sessions = 0u32;
                    LiveNodeSnapshot {
                        node_key: cfg.node_key.clone(),
                        node_type: cfg.node_type,
                        node_id: cfg.node_id.clone(),
                        enabled: cfg.enabled,
                        schedulable: true,
                        unschedulable_reason: None,
                        in_flight: 0,
                        external_in_flight: 0,
                        effective_in_flight: 0,
                        max_concurrency: cap.max_concurrency,
                        effective_max_concurrency: cap.max_concurrency,
                        kernel_busy: false,
                        kernel_ready_slots: None,
                        online_sessions: Some(0),
                        held_sessions: Some(active_sessions),
                        active_sessions,
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: active_sessions,
                        max_primary_sessions: max_primary,
                        max_subagents_per_session: max_subagents,
                        sessions,
                        session_queue_depth: 0,
                        recent_rpm: 0,
                        weight_tier,
                        sub_weight,
                        quota_util_5h_pct: 0.0,
                        quota_util_7d_pct: 0.0,
                        quota_reset_7d_at_ms: None,
                        sink_seq: 0,
                        consecutive_failures: 0,
                        probe_in_flight: false,
                        permanent_unschedulable: false,
                        permanent_reason: None,
                        node_cooldown_until_ms: 0,
                        cooldown_left_ms: 0,
                        node_cooldown_reason: None,
                        active_model_cooldowns: 0,
                        model_cooldowns: Vec::new(),
                        availability_state: cls.availability_state,
                        restricted: cls.restricted,
                        restrict_reasons: cls.restrict_reasons.into_vec(),
                        unavailable_reasons: cls.unavailable_reasons.into_vec(),
                        effective_sub_weight,
                        main_pool,
                        restriction_until_ms: cls.restriction_until_ms,
                        health_verdict,
                        health_mode: Some(health_mode),
                    }
                }
            })
            .collect();
        nodes.sort_by(|a, b| a.node_key.cmp(&b.node_key));
        // A ticket can outlast its parent's visible seat. Attribute it once to the
        // serving VM without adding an online or held seat to admission counters.
        for (key, count) in queued {
            let serving = self.session_sticks.get(&key).map(|stick| {
                stick
                    .stand_in_node
                    .as_ref()
                    .unwrap_or(&stick.pinned_node)
                    .clone()
            });
            let Some(pool) = snap.get_pool(&key.pool_id) else {
                continue;
            };
            let target = nodes
                .iter()
                .position(|node| Some(&node.node_key) == serving.as_ref())
                .or_else(|| {
                    nodes.iter().position(|node| {
                        pool.members
                            .iter()
                            .any(|m| m.enabled && m.node_key == node.node_key)
                    })
                });
            if let Some(index) = target {
                nodes[index].sessions.push(LiveSessionEntry {
                    session_id: key.session_id,
                    inflight: 0,
                    is_primary: true,
                    subagents_running: 0,
                    subagents_queued: count,
                    parent_session_id: None,
                    recent_until_ms: None,
                    held_until_ms: None,
                });
            }
        }

        let global_queue_depth = self.pool_queues.global_depth();
        let queue_max = snap
            .raw
            .pools
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.queue_max)
            .max()
            .unwrap_or(50);

        let mut pools = Vec::with_capacity(snap.raw.pools.len());
        let mut main_pools: BTreeMap<MainPoolKind, MainPoolLiveSummary> = BTreeMap::new();

        for pool in &snap.raw.pools {
            let queue_depth = self.pool_queues.pool_depth(&pool.id);
            let pool_main = pool.resolved_main_pool();

            let mut available = Vec::with_capacity(pool.members.len());
            let mut unavailable = Vec::new();
            for member in &pool.members {
                match admission::evaluate_pool_member_live(
                    &snap,
                    pool,
                    member,
                    &self.nodes,
                    &self.daily_ledger,
                    Some(&self.account_caps),
                    now,
                ) {
                    admission::LiveMemberState::Available(cand) => available.push(cand),
                    admission::LiveMemberState::Unavailable {
                        node_key,
                        node_id,
                        tier,
                        sub_weight,
                        main_pool,
                        metrics,
                        unavailable_reasons,
                        legacy_reason,
                    } => unavailable.push((
                        node_key,
                        node_id,
                        tier,
                        sub_weight,
                        main_pool,
                        metrics,
                        unavailable_reasons,
                        legacy_reason,
                    )),
                }
            }

            let available_refs: Vec<&AdmittedCandidate<'_>> = available.iter().collect();
            let empty_occ = Occupancy::none();
            let ranked = tier_rank::rank_candidates_with_context(
                pool,
                &available_refs,
                &self.swrr_states,
                None,
                &empty_occ,
                None,
            );

            let mut ranked_nodes = Vec::with_capacity(ranked.len() + unavailable.len());
            let mut unrestricted_count = 0usize;
            let mut restricted_count = 0usize;

            // ALL `available` nodes (unrestricted FIRST, then restricted automatically sunk to bottom)
            // receive a valid 0-based `rank: Some(idx)` and NEVER `exclude_reason: Some("full")`.
            for (idx, cand) in ranked.iter().enumerate() {
                let m = &cand.metrics;
                if cand.restricted {
                    restricted_count += 1;
                } else {
                    unrestricted_count += 1;
                }
                ranked_nodes.push(LivePoolRankEntry {
                    node_key: cand.node_key.clone(),
                    node_id: cand.node_id.clone(),
                    rank: Some(idx as u32),
                    tier: cand.effective_weight_tier,
                    sub_bucket: tier_rank::candidate_sub_bucket(cand),
                    in_flight: m.in_flight,
                    max_concurrency: m.max_concurrency,
                    active_sessions: m.occupied_seats.max(m.active_sessions),
                    max_sessions: m.max_sessions,
                    exclude_reason: None,
                    availability_state: PoolAvailabilityState::Available,
                    restricted: cand.restricted,
                    restrict_reasons: cand.restrict_reasons.to_vec(),
                    unavailable_reasons: Vec::new(),
                    effective_sub_weight: cand.sub_weight,
                    main_pool: cand.node_cfg.resolved_main_pool().or(pool_main),
                });
            }

            let unavailable_count = unavailable.len();
            unavailable.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            for (
                node_key,
                node_id,
                tier,
                sub_weight,
                node_main,
                m,
                unavail_reasons,
                legacy_reason,
            ) in unavailable
            {
                ranked_nodes.push(LivePoolRankEntry {
                    node_key,
                    node_id,
                    rank: None,
                    tier,
                    sub_bucket: tier_rank::health_sub_bucket_with_quota(&m, false),
                    in_flight: m.in_flight,
                    max_concurrency: m.max_concurrency,
                    active_sessions: m.occupied_seats.max(m.active_sessions),
                    max_sessions: m.max_sessions,
                    exclude_reason: Some(CompactString::const_new(legacy_reason)),
                    availability_state: PoolAvailabilityState::Unavailable,
                    restricted: false,
                    restrict_reasons: Vec::new(),
                    unavailable_reasons: unavail_reasons.into_vec(),
                    effective_sub_weight: sub_weight,
                    main_pool: node_main.or(pool_main),
                });
            }

            // Populate `main_pools` preferring canonical virtual pools (`__virtual_*__`).
            if let Some(kind) = pool_main {
                let is_canonical_virtual = pool.id.as_str() == kind.virtual_pool_id();
                let should_insert = is_canonical_virtual || !main_pools.contains_key(&kind);
                if should_insert {
                    main_pools.insert(
                        kind,
                        MainPoolLiveSummary {
                            main_pool: kind,
                            pool_id: pool.id.clone(),
                            strategy: pool.intra_tier_strategy.canonical(),
                            available_count: unrestricted_count + restricted_count,
                            unrestricted_count,
                            restricted_count,
                            unavailable_count,
                            queue_depth,
                            queue_max: pool.queue_max,
                            nodes: ranked_nodes.clone(),
                        },
                    );
                }
            }

            pools.push(LivePoolSnapshot {
                pool_id: pool.id.clone(),
                main_pool: pool_main,
                intra_tier_strategy: pool.intra_tier_strategy.canonical(),
                queue_depth,
                queue_max: pool.queue_max,
                ranked_nodes,
            });
        }

        LiveSnapshotResponse {
            ok: true,
            ts_ms: now,
            config_version: snap.config_version(),
            active_leases: self.leases.len(),
            active_session_gates: self.session_gates.active_count(),
            global_queue_depth,
            queue_max,
            nodes,
            pools,
            main_pools,
            health_breakers: Some(self.health_tracker.breaker_snapshot_json(now)),
        }
    }
}
