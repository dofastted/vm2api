//! Unified `SchedulerEngine` facade orchestrating all 5 scheduling stages, SessionGate,
//! atomic `/schedule/switch`, telemetry, persistence drain, SSE events, and lease reaping.
//!
//! Strict lock-order invariant:
//! - `session_gates` (`DashMap` shard lock), `NodeMutable` (`Mutex`), and `SwrrRound` (`Mutex`)
//!   are NEVER nested simultaneously and NEVER held across `.await`.

use crate::admission::{self, AdmittedCandidate};
use crate::affinity::{self, MachineStick, SessionStick};
use crate::delta::DirtyDeltaRing;
use crate::events::EventRingBuffer;
use crate::health::{self, FailureVerdict, PoisonWindow};
use crate::idle_first::{self, Occupancy};
use crate::lease::{ActiveLease, CachedLeaseReply, IDEMPOTENCY_TTL_MS, PoolQueueGuard};
use crate::node_state::{ModelCooldownEntry, NodeRuntimeState};
use crate::now_ms;
use crate::session_gate::{GateHoldGuard, SessionGateTable};
use crate::snapshot::IndexedSnapshot;
use crate::tier_rank::{self, SwrrRound, TierBucketKey};
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, AffinityWhy, BootstrapRequest, BootstrapResponse,
    CommitRequest, CommitResponse, ConfigSyncRequest, ConfigSyncResponse, DecisionExplain,
    DrainRequest, DrainResponse, ExplainResponse, FailureReport, HealthResponse, HeartbeatRequest,
    HeartbeatResponse, IntraTierStrategy, LeaseId, LiveModelCooldownEntry, LiveNodeSnapshot,
    LivePoolRankEntry, LivePoolSnapshot, LiveSessionEntry, LiveSnapshotResponse, NodeKey,
    PoolConfig, PoolId, Provider, ReleaseOutcome, ReleaseRequest, ReleaseResponse, RequestId, Role,
    ScheduleError, SchedulerEvent, SchedulerEventKind, ScopedMachineKey, ScopedSessionKey,
    SelectedNodeInfo, SessionOverflowPolicy, StickyBindingDto, StickyDeleteKeyDto,
    StickyDeleteResponse, StickyListResponse, StickyQuery, StickyResetWatermarkDto,
    StickyScopeKind, SwitchRequest, TelemetryBatchRequest, TelemetryBatchResponse, UnrestRequest,
    UnrestResponse,
};
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast};

const RESET_WATERMARK_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const RESET_WATERMARK_MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub lease_ttl_ms: u64,
    pub config_barrier_timeout_ms: u64,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            lease_ttl_ms: 120_000,
            config_barrier_timeout_ms: 2_000,
        }
    }
}

pub struct SchedulerEngine {
    opts: EngineOptions,
    started_at: Instant,
    boot_nonce: u64,
    bootstrapped: AtomicBool,
    role: Mutex<Role>,
    config: ArcSwap<IndexedSnapshot>,
    config_notify: Arc<Notify>,
    pub session_gates: Arc<SessionGateTable>,
    nodes: DashMap<NodeKey, Arc<NodeRuntimeState>>,
    session_sticks: DashMap<ScopedSessionKey, SessionStick>,
    machine_sticks: DashMap<ScopedMachineKey, MachineStick>,
    reset_watermarks: DashMap<CompactString, StickyResetWatermarkDto>,
    swrr_states: DashMap<TierBucketKey, Mutex<SwrrRound>>,
    leases: DashMap<LeaseId, ActiveLease>,
    idempotency: DashMap<(RequestId, u32), CachedLeaseReply>,
    poison_tracker: DashMap<RequestId, PoisonWindow>,
    provider_last_healthy: DashMap<Provider, AtomicU64>,
    pool_queues: DashMap<PoolId, Arc<AtomicU32>>,
    pool_last_probe_at_ms: DashMap<PoolId, Arc<AtomicU64>>,
    delta_ring: Arc<DirtyDeltaRing>,
    slot_notify: Arc<Notify>,
    events: Arc<EventRingBuffer>,
    lease_seq: AtomicU64,
    sink_seq: AtomicU64,
    pub expired_leases_total: AtomicU64,
}

impl SchedulerEngine {
    pub fn new(opts: EngineOptions) -> Self {
        let now = now_ms();
        let boot_nonce = (now << 16) ^ (std::process::id() as u64);
        Self {
            opts,
            started_at: Instant::now(),
            boot_nonce,
            bootstrapped: AtomicBool::new(false),
            role: Mutex::new(Role::Leader),
            config: ArcSwap::from_pointee(IndexedSnapshot::default()),
            config_notify: Arc::new(Notify::new()),
            session_gates: Arc::new(SessionGateTable::new()),
            nodes: DashMap::new(),
            session_sticks: DashMap::new(),
            machine_sticks: DashMap::new(),
            reset_watermarks: DashMap::new(),
            swrr_states: DashMap::new(),
            leases: DashMap::new(),
            idempotency: DashMap::new(),
            poison_tracker: DashMap::new(),
            provider_last_healthy: DashMap::new(),
            pool_queues: DashMap::new(),
            pool_last_probe_at_ms: DashMap::new(),
            delta_ring: Arc::new(DirtyDeltaRing::new()),
            slot_notify: Arc::new(Notify::new()),
            events: Arc::new(EventRingBuffer::new("uninitialized")),
            lease_seq: AtomicU64::new(1),
            sink_seq: AtomicU64::new(0),
            expired_leases_total: AtomicU64::new(0),
        }
    }

    pub fn lease_ttl_ms(&self) -> u64 {
        self.opts.lease_ttl_ms
    }

    fn next_lease_id(&self) -> LeaseId {
        let seq = self.lease_seq.fetch_add(1, Ordering::Relaxed);
        CompactString::from(format!(
            "ls_{:012x}_{:08x}",
            self.boot_nonce & 0xFFFF_FFFF_FFFF,
            seq
        ))
    }

    fn ensure_node_state(&self, node_key: &NodeKey) -> Arc<NodeRuntimeState> {
        self.nodes
            .entry(node_key.clone())
            .or_insert_with(|| Arc::new(NodeRuntimeState::new()))
            .clone()
    }

    fn pool_last_probe_ts(&self, pool_id: &PoolId) -> Option<u64> {
        self.pool_last_probe_at_ms
            .get(pool_id)
            .map(|slot| slot.load(Ordering::Acquire))
            .filter(|&ts| ts > 0)
    }

    /// Lock-free CAS claim for the pool-level probeOne throttle window (zero nested locks).
    /// When no failed probe has armed the pool window (`cur == 0`), returns a no-op guard so
    /// concurrent head-of-line unlock across distinct cooled nodes remains intact. Once armed,
    /// strictly one probe can claim the post-1000ms wake-up slot; any reservation failure rolls
    /// back via `Drop`.
    fn try_claim_pool_probe_slot(&self, pool_id: &PoolId, now: u64) -> Option<PoolProbeClaimGuard> {
        let Some(slot) = self
            .pool_last_probe_at_ms
            .get(pool_id)
            .map(|e| e.value().clone())
        else {
            return Some(PoolProbeClaimGuard::noop());
        };
        let claimed = now.max(1);
        let mut cur = slot.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return Some(PoolProbeClaimGuard::noop());
            }
            if now.saturating_sub(cur) < admission::PROBE_ONE_MIN_INTERVAL_MS {
                return None;
            }
            match slot.compare_exchange_weak(cur, claimed, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(PoolProbeClaimGuard {
                        slot: Some(slot),
                        prev: cur,
                        claimed,
                        armed: true,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn record_pool_probe_timestamp(&self, pool_id: &PoolId, ts: u64) {
        let slot = self
            .pool_last_probe_at_ms
            .entry(pool_id.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        slot.fetch_max(ts.max(1), Ordering::AcqRel);
    }

    fn clear_pool_probe_timestamp(&self, pool_id: &PoolId) {
        if let Some(slot) = self.pool_last_probe_at_ms.get(pool_id) {
            slot.store(0, Ordering::Release);
        }
    }

    pub fn health(&self) -> HealthResponse {
        let snap = self.config.load();
        HealthResponse {
            ok: true,
            bootstrapped: self.bootstrapped.load(Ordering::Acquire),
            role: *self.role.lock(),
            config_version: snap.config_version(),
            epoch: self.events.current_epoch(),
            active_leases: self.leases.len(),
            active_session_gates: self.session_gates.active_count(),
            dirty_deltas: self.delta_ring.pending_count(),
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
        }
    }

    /// `/internal/v1/bootstrap`: Full warm-up, orphan epoch lease reaping (also releasing
    /// associated SessionGates!), sticky/penalty/telemetry hydration.
    pub fn bootstrap(&self, mut req: BootstrapRequest) -> BootstrapResponse {
        let now = now_ms();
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
            if self.release_lease_internal(&lid, ReleaseOutcome::Aborted, None) {
                orphans_reaped += 1;
            }
        }

        // 2. Store role, epoch, and snapshot
        *self.role.lock() = req.role;
        self.events.set_epoch(&req.controller_epoch);

        for node in &req.config_snapshot.nodes {
            self.ensure_node_state(&node.node_key);
            health::mark_provider_healthy(&self.provider_last_healthy, node.provider, now);
        }

        let indexed = IndexedSnapshot::from_config(req.config_snapshot);
        self.config.store(Arc::new(indexed));

        // 3. Hydrate live sticky bindings (without marking dirty in DirtyDeltaRing!)
        let mut sticky_loaded = 0usize;
        for binding in &req.active_sticky_bindings {
            if binding.expires_at_ms < now {
                continue;
            }
            match binding.scope_kind {
                StickyScopeKind::Session => {
                    let key = ScopedSessionKey::new(
                        &binding.pool_id,
                        binding.model_family,
                        &binding.identity_id,
                    );
                    self.session_sticks
                        .insert(key, SessionStick::from_dto(binding));
                    sticky_loaded += 1;
                }
                StickyScopeKind::Machine => {
                    let key = ScopedMachineKey::new(
                        &binding.pool_id,
                        binding.model_family,
                        &binding.identity_id,
                    );
                    self.machine_sticks
                        .insert(key, MachineStick::from_dto(binding));
                    sticky_loaded += 1;
                }
            }
        }

        // 3b. Hydrate reset watermarks (merge max generation without marking dirty in DirtyDeltaRing!)
        for wm in &req.sticky_reset_watermarks {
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

        // 4. Hydrate active penalties (without marking dirty!)
        let mut penalties_loaded = 0usize;
        for p in &req.active_penalties {
            if !p.permanent && p.cooldown_until_ms <= now {
                continue;
            }
            let rt = self.ensure_node_state(&p.node_key);
            let mut st = rt.inner.lock();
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
            penalties_loaded += 1;
        }

        // 5. Hydrate initial telemetry
        let mut telemetry_loaded = 0usize;
        for upd in &req.initial_telemetry {
            let rt = self.ensure_node_state(&upd.node_key);
            rt.inner.lock().apply_telemetry(upd);
            telemetry_loaded += 1;
        }

        self.bootstrapped.store(true, Ordering::Release);
        self.config_notify.notify_waiters();
        self.slot_notify.notify_waiters();

        self.events.emit(
            SchedulerEventKind::Bootstrap,
            None,
            None,
            None,
            Some(format!(
                "config_version={config_version},orphans_reaped={orphans_reaped}"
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

    /// `/internal/v1/config/sync`: Atomic higher-version snapshot replacement via `ArcSwap`.
    pub fn sync_config(&self, mut req: ConfigSyncRequest) -> ConfigSyncResponse {
        let cur = self.config.load();
        let cur_ver = cur.config_version();
        if req.config_version <= cur_ver {
            return ConfigSyncResponse {
                ok: true,
                applied: false,
                config_version: cur_ver,
            };
        }

        let now = now_ms();
        req.config_snapshot.config_version = req.config_version;
        for node in &req.config_snapshot.nodes {
            self.ensure_node_state(&node.node_key);
            self.provider_last_healthy
                .entry(node.provider)
                .or_insert_with(|| AtomicU64::new(now));
        }

        let indexed = IndexedSnapshot::from_config(req.config_snapshot);
        self.config.store(Arc::new(indexed));
        self.config_notify.notify_waiters();
        self.slot_notify.notify_waiters();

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

    /// `/internal/v1/nodes/telemetry`: High-frequency in-place runtime state update.
    /// Zero `config_version` bump, zero `ArcSwap` rebuild.
    pub fn update_telemetry(&self, req: TelemetryBatchRequest) -> TelemetryBatchResponse {
        let mut updated = 0usize;
        let mut any_freer = false;

        for upd in &req.nodes {
            let rt = self.ensure_node_state(&upd.node_key);
            if rt.inner.lock().apply_telemetry(upd) {
                any_freer = true;
            }
            updated += 1;
        }

        if any_freer {
            self.slot_notify.notify_waiters();
        }

        TelemetryBatchResponse { ok: true, updated }
    }

    async fn ensure_fresh_snapshot(
        &self,
        min_config_version: u64,
    ) -> Result<Arc<IndexedSnapshot>, ScheduleError> {
        if !self.bootstrapped.load(Ordering::Acquire) {
            return Err(ScheduleError::NotBootstrapped);
        }
        let snap = self.config.load_full();
        if snap.config_version() >= min_config_version {
            return Ok(snap);
        }

        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(self.opts.config_barrier_timeout_ms);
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

    /// `/internal/v1/schedule/acquire`
    pub async fn acquire(&self, req: AcquireRequest) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_inner(req, false).await
    }

    /// `/internal/v1/schedule/explain` (strictly read-only dry-run; never blocks SessionGate).
    pub async fn explain(&self, req: AcquireRequest) -> Result<ExplainResponse, ScheduleError> {
        match self.acquire_inner(req, true).await {
            Ok(resp) => Ok(ExplainResponse {
                ok: true,
                selected_node: Some(resp.selected_node),
                resolved_pool_id: Some(resp.resolved_pool_id),
                prompt_policy: Some(resp.prompt_policy),
                stood_in: resp.stood_in,
                preserve_machine_home: resp.preserve_machine_home,
                error_code: None,
                explain: resp.explain,
            }),
            Err(err) => {
                let code = err.code();
                match err {
                    ScheduleError::PoolExhausted { explain }
                    | ScheduleError::PoolQueueFull { explain }
                    | ScheduleError::SessionNodeBusy { explain, .. }
                    | ScheduleError::NodeBusy { explain, .. } => Ok(ExplainResponse {
                        ok: false,
                        selected_node: None,
                        resolved_pool_id: None,
                        prompt_policy: None,
                        stood_in: false,
                        preserve_machine_home: false,
                        error_code: Some(code),
                        explain: *explain,
                    }),
                    other => Err(other),
                }
            }
        }
    }

    fn cached_acquire_reply(
        &self,
        request_id: &RequestId,
        attempt_no: u32,
    ) -> Result<Option<AcquireResponse>, ScheduleError> {
        let now = now_ms();
        let Some(hit) = self.idempotency.get(&(request_id.clone(), attempt_no)) else {
            return Ok(None);
        };
        if now > hit.expires_at_ms {
            return Ok(None);
        }
        // A control-plane admission check can reject and release a granted lease.
        // Keep the attempt idempotent, but never replay a success without capacity.
        if self
            .leases
            .get(&hit.response.lease_id)
            .is_none_or(|lease| now >= lease.expires_at_ms)
        {
            return Err(ScheduleError::LeaseNotFound(
                "Cached attempt lease is no longer active; use a new request or attempt".to_owned(),
            ));
        }
        Ok(Some(hit.response.clone()))
    }

    async fn acquire_inner(
        &self,
        req: AcquireRequest,
        dry_run: bool,
    ) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();

        if !dry_run {
            if let Some(reply) = self.cached_acquire_reply(&req.request_id, req.attempt_no)? {
                return Ok(reply);
            }
        }

        let snap = self.ensure_fresh_snapshot(req.min_config_version).await?;

        // 1. Fail-Closed authorization on origin_pool_id + trusted JEV downgrade pool check.
        let origin_pool = snap.resolve_authorized_pool(&req.origin_pool_id, &req.api_key_scope)?;
        let (start_pool, is_downgraded) = match req.jev_downgrade_pool_id.as_deref() {
            Some(dp_id) if !dp_id.is_empty() => (
                snap.resolve_trusted_downgrade_pool(dp_id, &req.api_key_scope)?,
                true,
            ),
            _ => (origin_pool, false),
        };

        // 2. Admin diagnostic pin_node_key bypass (strictly requires is_admin_diagnostic=true).
        if let Some(pin_key) = req.pin_node_key.as_deref().filter(|s| !s.is_empty()) {
            if !req.is_admin_diagnostic {
                return Err(ScheduleError::Forbidden(
                    "pin_node_key requires is_admin_diagnostic=true".to_owned(),
                ));
            }
            return self.acquire_pinned(&snap, start_pool, pin_key, &req, dry_run, t_total);
        }

        // 3. ★ Entry Atomic FIFO SessionGate (BEFORE any candidate filtering or slot reservation!) ★
        //    Key uses `start_pool.id` so Turn 1 fallback to P2 and Turn 2 share the exact same gate.
        //    `req.no_queue` (`x-kin-queue: off`) skips pool/node capacity waiting only; same-session
        //    turn FIFO serialization (`session_queue_timeout_ms`) remains unaffected.
        let gate_key = ScopedSessionKey::new(&start_pool.id, req.model_family, &req.session_id);
        let mut gate_wait_ms = 0u64;
        let gate_guard: Option<GateHoldGuard> =
            if !dry_run && !req.is_ephemeral_probe && !req.skip_session_gate {
                let t_gate = Instant::now();
                let g = self
                    .session_gates
                    .acquire(
                        &gate_key,
                        false,
                        start_pool.session_queue_max,
                        start_pool.session_queue_timeout_ms,
                    )
                    .await?;
                gate_wait_ms = t_gate.elapsed().as_millis() as u64;
                Some(g)
            } else {
                None
            };

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req,
            gate_guard,
            gate_wait_ms,
            dry_run,
            t_total,
            SchedulerEventKind::LeaseAcquired,
        )
        .await
    }

    /// `/internal/v1/schedule/switch`: Single-RTT atomic slot switch during Try Loop.
    /// Releases ONLY the old VM slot, records error / runs poison detection, and inherits the
    /// exact immutable `(gate_key, gate_token)` WITHOUT releasing SessionGate!
    pub async fn switch(&self, mut req: SwitchRequest) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();
        let now = now_ms();
        if let Some(reply) =
            self.cached_acquire_reply(&req.next_attempt.request_id, req.next_attempt.attempt_no)?
        {
            return Ok(reply);
        }

        // 1. Pop old lease, free ONLY its node slot, and re-arm its immutable GateHoldGuard.
        let (old_lease, gate_guard) = self.release_node_slot_keeping_gate(&req.release_lease_id)?;

        // 2. Apply failure attribution & poison detection.
        //    On PoisonAbort, returning Err drops `gate_guard`, releasing SessionGate & waking FIFO head!
        if let FailureVerdict::PoisonAbort(reason) = health::apply_failure(
            &old_lease,
            &req.failure,
            &self.nodes,
            &self.poison_tracker,
            &self.provider_last_healthy,
            &self.sink_seq,
            &self.delta_ring,
            &self.events,
            now,
        ) {
            return Err(ScheduleError::PoisonAbort { reason });
        }

        // Unbind stale session stickiness on pre-commit node faults (e.g. 429) so even if
        // the subsequent switch fails with PoolExhausted, follow-up turns are no longer pinned
        // to the failed node.
        let node_fault = !health::is_request_fault(
            health::infer_error_class(&req.failure),
            req.failure.http_status,
        );
        if node_fault
            && !old_lease.committed
            && !old_lease.strict_session_overflow
            && !old_lease.is_ephemeral_probe
        {
            let removed = self
                .session_sticks
                .remove_if(&old_lease.session_key, |_, v| {
                    v.pinned_node == old_lease.node_key
                })
                .is_some();
            if removed {
                self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                    scope_kind: StickyScopeKind::Session,
                    pool_id: old_lease.session_key.pool_id.clone(),
                    model_family: old_lease.session_key.model_family,
                    identity_id: old_lease.session_key.session_id.clone(),
                });
            }
        }

        // Always exclude the failed node on the next attempt.
        if !req.next_attempt.exclude_nodes.contains(&old_lease.node_key) {
            req.next_attempt
                .exclude_nodes
                .push(old_lease.node_key.clone());
        }

        // 3. Plan & reserve holding the EXACT same SessionGate!
        //    If planning fails or is cancelled, `gate_guard` Drop releases the gate automatically.
        let snap = self
            .ensure_fresh_snapshot(req.next_attempt.min_config_version)
            .await?;
        let origin_pool = snap.resolve_authorized_pool(
            &req.next_attempt.origin_pool_id,
            &req.next_attempt.api_key_scope,
        )?;
        let (start_pool, is_downgraded) = match req.next_attempt.jev_downgrade_pool_id.as_deref() {
            Some(dp_id) if !dp_id.is_empty() => (
                snap.resolve_trusted_downgrade_pool(dp_id, &req.next_attempt.api_key_scope)?,
                true,
            ),
            _ => (origin_pool, false),
        };

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req.next_attempt,
            gate_guard,
            0,
            false,
            t_total,
            SchedulerEventKind::LeaseSwitched,
        )
        .await
    }

    fn acquire_pinned(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        pin_key: &str,
        req: &AcquireRequest,
        dry_run: bool,
        t_total: Instant,
    ) -> Result<AcquireResponse, ScheduleError> {
        let node = snap
            .get_node(pin_key)
            .ok_or_else(|| ScheduleError::NodeNotFound(format!("node '{pin_key}' not found")))?;

        let mut explain = DecisionExplain::new(
            &req.request_id,
            snap.config_version(),
            &req.origin_pool_id,
            &start_pool.id,
            &req.model,
            false,
            req.machine_id.is_some(),
            req.session_id_source.clone(),
        );

        let cand = AdmittedCandidate {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier: node.effective_base_weight_tier(),
            sub_weight: node.sub_weight.clamp(1, 1000),
            member_role: scheduler_proto::MemberRole::Active,
            member_order: 0,
            is_probe_one: false,
            node_cfg: node,
            metrics: Default::default(),
            continuing: false,
            continuing_known_session: false,
        };

        let s_key = ScopedSessionKey::new(&start_pool.id, req.model_family, &req.session_id);
        let mut no_gate: Option<GateHoldGuard> = None;

        if let Some(lease) = self.try_reserve_node(
            &cand,
            start_pool,
            req,
            &s_key,
            false,
            true,
            &mut no_gate,
            dry_run,
        ) {
            explain.set_affinity(AffinityWhy::PinnedDiagnostic, &cand.node_key);
            Ok(self.finalize_acquire(
                lease,
                &cand,
                snap,
                start_pool,
                0,
                explain,
                dry_run,
                t_total,
                SchedulerEventKind::LeaseAcquired,
            ))
        } else {
            Err(ScheduleError::NodeBusy {
                node_key: pin_key.to_owned(),
                explain: Box::new(explain),
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_and_reserve_holding_gate(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        is_downgraded: bool,
        req: &AcquireRequest,
        mut gate_guard: Option<GateHoldGuard>,
        gate_wait_ms: u64,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
    ) -> Result<AcquireResponse, ScheduleError> {
        let mut explain = DecisionExplain::new(
            &req.request_id,
            snap.config_version(),
            &req.origin_pool_id,
            &start_pool.id,
            &req.model,
            is_downgraded,
            req.machine_id.is_some(),
            req.session_id_source.clone(),
        );
        explain.session_gate.wait_ms = gate_wait_ms;

        if dry_run && !req.is_ephemeral_probe && !req.skip_session_gate {
            let gk = ScopedSessionKey::new(&start_pool.id, req.model_family, &req.session_id);
            let (busy, depth) = self.session_gates.peek(&gk);
            explain.set_gate_peek(busy, depth);
        }

        let now = now_ms();
        let mut cur_pool = if !is_downgraded && !req.is_ephemeral_probe {
            affinity::locate_existing_session_pool(snap, start_pool, req, &self.session_sticks, now)
        } else {
            start_pool
        };

        let mut visited_pools = SmallVec::<[PoolId; 4]>::new();

        loop {
            visited_pools.push(cur_pool.id.clone());
            explain.resolved_pool_id = cur_pool.id.clone();

            // Stage 0: Hard admission filter. The node this conversation (or its
            // parent) is pinned to keeps the new-session-only gates open.
            let s_key = ScopedSessionKey::new(&cur_pool.id, req.model_family, &req.session_id);
            let continuing_node = if cur_pool.session_sticky_enabled {
                affinity::get_live_session_stick(&self.session_sticks, &s_key, now)
                    .map(|s| s.pinned_node)
                    .or_else(|| {
                        let pid = req.parent_session_id.as_deref().filter(|s| !s.is_empty())?;
                        let p_key = ScopedSessionKey::new(&cur_pool.id, req.model_family, pid);
                        affinity::get_live_session_stick(&self.session_sticks, &p_key, now)
                            .map(|s| s.pinned_node)
                    })
            } else {
                None
            };
            let (admitted, excluded) = admission::filter_members_for(
                snap,
                cur_pool,
                req,
                &self.nodes,
                now,
                continuing_node.as_ref(),
                self.pool_last_probe_ts(&cur_pool.id),
            );
            explain.excluded.extend(excluded);

            if !admitted.is_empty() {
                let mut skip_machine_stage = false;
                let mut preserve_machine_home = is_downgraded;
                let mut spill_exclude = SmallVec::<[NodeKey; 4]>::new();
                let mut machine_home_node_key: Option<NodeKey> = None;
                let mut borrow_session_pin = false;

                let own_stick = if cur_pool.session_sticky_enabled && !req.is_ephemeral_probe {
                    affinity::get_live_session_stick(&self.session_sticks, &s_key, now)
                } else {
                    None
                };
                let occupancy = if !req.is_ephemeral_probe
                    && cur_pool.unbound_idle_first_window_seconds > 0
                    && cur_pool.intra_tier_strategy != IntraTierStrategy::Fill
                    && (own_stick.is_none() || req.skip_session_gate)
                {
                    let parent_key = req
                        .parent_session_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|pid| ScopedSessionKey::new(&cur_pool.id, req.model_family, pid));
                    idle_first::compute(
                        &admitted,
                        &self.nodes,
                        &self.session_sticks,
                        &s_key,
                        parent_key.as_ref(),
                        now,
                        cur_pool
                            .unbound_idle_first_window_seconds
                            .saturating_mul(1000),
                    )
                } else {
                    Occupancy::none()
                };

                // Ephemeral (summary fork, seatless probe): read-only follow of the
                // session's pin, else the parent's. No stick, gate or session count.
                if req.is_ephemeral_probe && cur_pool.session_sticky_enabled {
                    let pinned =
                        affinity::get_live_session_stick(&self.session_sticks, &s_key, now)
                            .map(|s| s.pinned_node)
                            .or_else(|| {
                                let pid =
                                    req.parent_session_id.as_deref().filter(|s| !s.is_empty())?;
                                let p_key =
                                    ScopedSessionKey::new(&cur_pool.id, req.model_family, pid);
                                affinity::get_live_session_stick(&self.session_sticks, &p_key, now)
                                    .map(|s| s.pinned_node)
                            });
                    if let Some(cand) = pinned
                        .as_ref()
                        .and_then(|p| admitted.iter().find(|c| c.node_key == *p))
                    {
                        if let Some(lease) = self.try_reserve_node(
                            cand,
                            cur_pool,
                            req,
                            &s_key,
                            true,
                            true,
                            &mut gate_guard,
                            dry_run,
                        ) {
                            explain
                                .set_affinity(AffinityWhy::EphemeralFollowSession, &cand.node_key);
                            return Ok(self.finalize_acquire(
                                lease,
                                cand,
                                snap,
                                cur_pool,
                                gate_wait_ms,
                                explain,
                                dry_run,
                                t_total,
                                event_kind,
                            ));
                        }
                    }
                }

                // Stage 1: L1 session_id 1:1 stickiness
                if cur_pool.session_sticky_enabled && !req.is_ephemeral_probe {
                    let stage1_stick = match own_stick.clone() {
                        Some(stick)
                            if req.skip_session_gate
                                && occupancy.is_occupied(&stick.pinned_node) =>
                        {
                            explain.note(AffinityWhy::UnboundSkipOccupied, &stick.pinned_node);
                            None
                        }
                        other => other,
                    };
                    if let Some(stick) = stage1_stick {
                        if let Some(cand) =
                            admitted.iter().find(|c| c.node_key == stick.pinned_node)
                        {
                            if let Some(lease) = self.try_reserve_node(
                                cand,
                                cur_pool,
                                req,
                                &s_key,
                                stick.stood_in,
                                true,
                                &mut gate_guard,
                                dry_run,
                            ) {
                                explain.set_affinity(AffinityWhy::SessionHit, &cand.node_key);
                                if !dry_run {
                                    tier_rank::compensate_swrr_for_sticky(
                                        cur_pool,
                                        cand,
                                        &admitted,
                                        &self.swrr_states,
                                    );
                                }
                                return Ok(self.finalize_acquire(
                                    lease,
                                    cand,
                                    snap,
                                    cur_pool,
                                    gate_wait_ms,
                                    explain,
                                    dry_run,
                                    t_total,
                                    event_kind,
                                ));
                            }

                            // ★ Scenario C: bound node busy by other sessions ★
                            // Default locked to D2: `SpillImmediately` + `session_busy_wait_ms=0`!
                            let wait_ms = if req.no_queue {
                                0
                            } else {
                                cur_pool.session_busy_wait_ms
                            };
                            match cur_pool.session_overflow_policy {
                                SessionOverflowPolicy::SpillImmediately => {
                                    skip_machine_stage = true;
                                    preserve_machine_home = true;
                                    spill_exclude.push(cand.node_key.clone());
                                    explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                }
                                SessionOverflowPolicy::WaitThenSpill => {
                                    if wait_ms > 0 && !dry_run {
                                        if let Some(lease) = self
                                            .wait_single_node(
                                                cand,
                                                cur_pool,
                                                req,
                                                &s_key,
                                                stick.stood_in,
                                                true,
                                                &mut gate_guard,
                                                wait_ms,
                                            )
                                            .await
                                        {
                                            explain.set_affinity(
                                                AffinityWhy::SessionHitAfterWait,
                                                &cand.node_key,
                                            );
                                            tier_rank::compensate_swrr_for_sticky(
                                                cur_pool,
                                                cand,
                                                &admitted,
                                                &self.swrr_states,
                                            );
                                            return Ok(self.finalize_acquire(
                                                lease,
                                                cand,
                                                snap,
                                                cur_pool,
                                                gate_wait_ms,
                                                explain,
                                                false,
                                                t_total,
                                                event_kind,
                                            ));
                                        }
                                    }
                                    skip_machine_stage = true;
                                    preserve_machine_home = true;
                                    spill_exclude.push(cand.node_key.clone());
                                    explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                }
                                SessionOverflowPolicy::Strict => {
                                    if wait_ms > 0 && !dry_run {
                                        if let Some(lease) = self
                                            .wait_single_node(
                                                cand,
                                                cur_pool,
                                                req,
                                                &s_key,
                                                stick.stood_in,
                                                true,
                                                &mut gate_guard,
                                                wait_ms,
                                            )
                                            .await
                                        {
                                            explain.set_affinity(
                                                AffinityWhy::SessionHitAfterWait,
                                                &cand.node_key,
                                            );
                                            tier_rank::compensate_swrr_for_sticky(
                                                cur_pool,
                                                cand,
                                                &admitted,
                                                &self.swrr_states,
                                            );
                                            return Ok(self.finalize_acquire(
                                                lease,
                                                cand,
                                                snap,
                                                cur_pool,
                                                gate_wait_ms,
                                                explain,
                                                false,
                                                t_total,
                                                event_kind,
                                            ));
                                        }
                                    }
                                    explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                    explain.decide_us = t_total.elapsed().as_micros() as u64;
                                    return Err(ScheduleError::SessionNodeBusy {
                                        retry_after_sec: 2,
                                        explain: Box::new(explain),
                                    });
                                }
                            }
                        } else {
                            skip_machine_stage = true;
                            preserve_machine_home = true;
                            borrow_session_pin = req.keep_pin_on_model_gate
                                && pinned_node_model_gated(req, &explain, &stick.pinned_node);
                            explain.note(AffinityWhy::SessionNodeUnavailable, &stick.pinned_node);

                            if let Some(cand) = stick
                                .stand_in_node
                                .as_ref()
                                .and_then(|sn| admitted.iter().find(|c| c.node_key == *sn))
                            {
                                if let Some(mut lease) = self.try_reserve_node(
                                    cand,
                                    cur_pool,
                                    req,
                                    &s_key,
                                    true,
                                    true,
                                    &mut gate_guard,
                                    dry_run,
                                ) {
                                    if borrow_session_pin {
                                        self.mark_session_pin_borrowed(&mut lease, dry_run);
                                    }
                                    explain.set_affinity(
                                        AffinityWhy::SessionStandInHit,
                                        &cand.node_key,
                                    );
                                    if !dry_run {
                                        tier_rank::compensate_swrr_for_sticky(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    }
                                    return Ok(self.finalize_acquire(
                                        lease,
                                        cand,
                                        snap,
                                        cur_pool,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }
                            }
                        }
                    } else if let Some(parent_sid) =
                        req.parent_session_id.as_deref().filter(|s| !s.is_empty())
                    {
                        // Sub-agent follows parent session's VM when capacity & subagent limit allow.
                        let p_key =
                            ScopedSessionKey::new(&cur_pool.id, req.model_family, parent_sid);
                        if let Some(p_stick) =
                            affinity::get_live_session_stick(&self.session_sticks, &p_key, now)
                        {
                            if let Some(cand) =
                                admitted.iter().find(|c| c.node_key == p_stick.pinned_node)
                            {
                                if let Some(lease) = self.try_reserve_node(
                                    cand,
                                    cur_pool,
                                    req,
                                    &s_key,
                                    false,
                                    true,
                                    &mut gate_guard,
                                    dry_run,
                                ) {
                                    explain.set_affinity(
                                        AffinityWhy::SubagentFollowParent,
                                        &cand.node_key,
                                    );
                                    return Ok(self.finalize_acquire(
                                        lease,
                                        cand,
                                        snap,
                                        cur_pool,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }
                            }
                        }
                    }
                }

                // Stage 2: L2 machine_id stickiness weight 1 (only when Stage 1 did not spill).
                if !skip_machine_stage && cur_pool.machine_sticky_enabled && !req.is_ephemeral_probe
                {
                    if let Some(mid) = req.machine_id.as_deref().filter(|s| !s.is_empty()) {
                        let m_key = ScopedMachineKey::new(&cur_pool.id, req.model_family, mid);
                        if let Some(m_stick) =
                            affinity::get_live_machine_stick(&self.machine_sticks, &m_key, now)
                        {
                            explain.affinity.machine_home_node = Some(m_stick.home_node.clone());
                            machine_home_node_key = Some(m_stick.home_node.clone());
                            if occupancy.is_occupied(&m_stick.home_node) {
                                preserve_machine_home = true;
                                spill_exclude.push(m_stick.home_node.clone());
                                explain.note(AffinityWhy::UnboundSkipOccupied, &m_stick.home_node);
                            } else if let Some(home_cand) =
                                admitted.iter().find(|c| c.node_key == m_stick.home_node)
                            {
                                if let Some(lease) = self.try_reserve_node(
                                    home_cand,
                                    cur_pool,
                                    req,
                                    &s_key,
                                    false,
                                    is_downgraded,
                                    &mut gate_guard,
                                    dry_run,
                                ) {
                                    explain.set_affinity(
                                        AffinityWhy::MachineHomeHit,
                                        &home_cand.node_key,
                                    );
                                    if !dry_run {
                                        tier_rank::compensate_swrr_for_sticky(
                                            cur_pool,
                                            home_cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    }
                                    return Ok(self.finalize_acquire(
                                        lease,
                                        home_cand,
                                        snap,
                                        cur_pool,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }
                                // ★ Scenario B: home VM full -> zero-wait, zero-cooldown immediate spill!
                                //   Original `machine_id -> home_node` binding stays untouched.
                                preserve_machine_home = true;
                                spill_exclude.push(home_cand.node_key.clone());
                                explain.note(
                                    AffinityWhy::MachineHomeCapacitySpill,
                                    &home_cand.node_key,
                                );
                            } else {
                                explain
                                    .note(AffinityWhy::MachineHomeUnavailable, &m_stick.home_node);
                            }
                        }
                    }
                }

                // Stage 3: Strict weight_tier ranking + 85% soft quota sub-buckets + prefix SWRR
                let eligible: Vec<&AdmittedCandidate<'_>> = admitted
                    .iter()
                    .filter(|c| !spill_exclude.contains(&c.node_key))
                    .collect();
                let ranked = if occupancy.idle_available() {
                    let (idle, held): (Vec<_>, Vec<_>) = eligible
                        .iter()
                        .copied()
                        .partition(|c| occupancy.prefers_idle_candidate(c));
                    let mut ranked = tier_rank::rank_candidates(
                        cur_pool,
                        &idle,
                        &self.swrr_states,
                        &mut explain,
                    );
                    let mut held_explain = explain.clone();
                    ranked.extend(tier_rank::rank_candidates(
                        cur_pool,
                        &held,
                        &self.swrr_states,
                        &mut held_explain,
                    ));
                    explain.order.extend(held_explain.order);
                    ranked
                } else {
                    tier_rank::rank_candidates(cur_pool, &eligible, &self.swrr_states, &mut explain)
                };

                for cand in &ranked {
                    if let Some(mut lease) = self.try_reserve_node(
                        cand,
                        cur_pool,
                        req,
                        &s_key,
                        preserve_machine_home,
                        preserve_machine_home,
                        &mut gate_guard,
                        dry_run,
                    ) {
                        if borrow_session_pin || (lease.stood_in && !req.session_affinity_first) {
                            self.mark_session_pin_borrowed(&mut lease, dry_run);
                        }
                        let why = if cand.is_probe_one {
                            AffinityWhy::ProbeOne
                        } else if !spill_exclude.is_empty() && machine_home_node_key.is_some() {
                            AffinityWhy::MachineHomeCapacitySpill
                        } else if !spill_exclude.is_empty() {
                            AffinityWhy::SessionSpillBusy
                        } else if occupancy.prefers_idle_candidate(cand) {
                            AffinityWhy::UnboundIdleFirst
                        } else {
                            AffinityWhy::TierRanked
                        };
                        explain.set_affinity(why, &cand.node_key);
                        if !dry_run {
                            tier_rank::commit_swrr_pick(
                                cur_pool,
                                cand,
                                &admitted,
                                &self.swrr_states,
                            );
                        }
                        return Ok(self.finalize_acquire(
                            lease,
                            cand,
                            snap,
                            cur_pool,
                            gate_wait_ms,
                            explain,
                            dry_run,
                            t_total,
                            event_kind,
                        ));
                    }
                }

                // All healthy nodes in this pool are full -> bounded work-stealing wait.
                // Re-include `spill_exclude` so single-node pools or early home-node releases work!
                if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                    let wait_candidates: Vec<&AdmittedCandidate<'_>> = if spill_exclude.is_empty() {
                        ranked
                    } else {
                        let all_refs: Vec<&AdmittedCandidate<'_>> = admitted.iter().collect();
                        tier_rank::rank_candidates(
                            cur_pool,
                            &all_refs,
                            &self.swrr_states,
                            &mut explain,
                        )
                    };

                    if let Some((mut lease, cand)) = self
                        .wait_any_ready_node(
                            cur_pool,
                            &wait_candidates,
                            req,
                            &s_key,
                            preserve_machine_home,
                            machine_home_node_key.as_ref(),
                            &mut gate_guard,
                            &explain,
                        )
                        .await?
                    {
                        if borrow_session_pin || (lease.stood_in && !req.session_affinity_first) {
                            self.mark_session_pin_borrowed(&mut lease, false);
                        }
                        explain.set_affinity(AffinityWhy::PoolFullQueueWake, &cand.node_key);
                        tier_rank::commit_swrr_pick(cur_pool, cand, &admitted, &self.swrr_states);
                        return Ok(self.finalize_acquire(
                            lease,
                            cand,
                            snap,
                            cur_pool,
                            gate_wait_ms,
                            explain,
                            false,
                            t_total,
                            event_kind,
                        ));
                    }
                }
            }

            // Stage 4: Pool-level ordered fallback chain (max depth 3, cycle-safe, auth + prompt guard)
            match cur_pool.fallback_pool_id.as_ref() {
                Some(next_id)
                    if !is_downgraded
                        && visited_pools.len() < 3
                        && !visited_pools.contains(next_id) =>
                {
                    if let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope)
                    {
                        if snap.fallback_prompt_allowed(cur_pool, next_pool) {
                            explain.record_fallback(&next_pool.id);
                            cur_pool = next_pool;
                            continue;
                        }
                        explain.excluded.push(scheduler_proto::ExcludedEntry {
                            pool_id: next_pool.id.clone(),
                            node: CompactString::from(format!("pool:{}", next_pool.id)),
                            reason: scheduler_proto::ExcludeReason::CrossPromptFallbackBlocked,
                            detail: "cross-prompt fallback disabled".to_owned(),
                        });
                    }
                    explain.decide_us = t_total.elapsed().as_micros() as u64;
                    return Err(ScheduleError::PoolExhausted {
                        explain: Box::new(explain),
                    });
                }
                _ => {
                    explain.decide_us = t_total.elapsed().as_micros() as u64;
                    return Err(ScheduleError::PoolExhausted {
                        explain: Box::new(explain),
                    });
                }
            }
        }
    }

    fn mark_session_pin_borrowed(&self, lease: &mut ActiveLease, dry_run: bool) {
        lease.keep_session_pin = true;
        if !dry_run {
            if let Some(mut entry) = self.leases.get_mut(&lease.lease_id) {
                entry.keep_session_pin = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_reserve_node(
        &self,
        cand: &AdmittedCandidate<'_>,
        pool: &PoolConfig,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        gate_guard: &mut Option<GateHoldGuard>,
        dry_run: bool,
    ) -> Option<ActiveLease> {
        let now = now_ms();
        let rt = self.ensure_node_state(&cand.node_key);
        let cap = &cand.node_cfg.capacity;
        let parent_key = req
            .parent_session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|pid| ScopedSessionKey::new(&pool.id, req.model_family, pid));

        // Claim the pool-level probeOne throttle slot BEFORE taking `NodeMutable` (zero nested
        // locks). Automatically rolls back via `Drop` if node reservation fails below.
        let mut pool_probe_claim = if cand.is_probe_one && !dry_run {
            Some(self.try_claim_pool_probe_slot(&pool.id, now)?)
        } else {
            None
        };

        let lease_id = {
            let mut st = rt.inner.lock();

            // Re-check health/probe invariants atomically inside the NodeMutable lock.
            // Admin diagnostic pins (`is_admin_diagnostic=true` + `pin_node_key`) are explicitly
            // targeting a single slot for panel test-chat / diagnostics, so unschedulable or
            // off-hours slots remain testable without toggling `schedulable`. Gemini diagnostic
            // pins also bypass node/model cooldowns so operators see live upstream results;
            // concurrency limits are still enforced.
            let is_admin_pin = req.is_admin_diagnostic
                && req.pin_node_key.as_deref().is_some_and(|k| !k.is_empty());
            if !is_admin_pin
                && (st.permanent_unschedulable || !st.schedulable || !st.active_hours_ok)
            {
                return None;
            }
            // Stage 0's new-session-only gates, re-checked with its continuing
            // verdict: telemetry can close the node while this request queued.
            if !is_admin_pin
                && ((st.host_memory_pressure && !cand.continuing)
                    || (st.new_sessions_blocked && !cand.continuing_known_session))
            {
                return None;
            }
            if cand.is_probe_one {
                let strict_no_probe = cand.node_type == scheduler_proto::NodeType::GeminiEnv
                    && ((st.node_cooldown_until_ms > now
                        && st.node_cooldown_reason.as_deref() == Some("quota_exhausted"))
                        || admission::active_model_cooldown(
                            &st,
                            &req.model,
                            req.quota_group.as_deref(),
                            now,
                        )
                        .is_some_and(|a| a.has_quota_exhausted));
                if strict_no_probe
                    || st.probe_in_flight
                    || (st.last_probe_at_ms > 0
                        && now.saturating_sub(st.last_probe_at_ms)
                            < admission::PROBE_ONE_MIN_INTERVAL_MS)
                {
                    return None;
                }
            } else if !(is_admin_pin && cand.node_type == scheduler_proto::NodeType::GeminiEnv)
                && (st.node_cooldown_until_ms > now
                    || admission::active_model_cooldown(
                        &st,
                        &req.model,
                        req.quota_group.as_deref(),
                        now,
                    )
                    .is_some())
            {
                return None;
            }

            // Concurrency & kernel-saturation limit
            let eff_max_concurrency = st.effective_max_concurrency(cap);
            if (!is_admin_pin && st.kernel_busy)
                || eff_max_concurrency == 0
                || st.effective_in_flight() >= eff_max_concurrency
            {
                return None;
            }

            // Non-ephemeral session, primary-session, subagent, and RPM checks
            if !req.is_ephemeral_probe {
                if cap.max_sessions > 0 {
                    let already_active = st.active_sessions.contains_key(session_key);
                    if !already_active && (st.active_sessions.len() as u32) >= cap.max_sessions {
                        return None;
                    }
                }

                if parent_key.is_none() {
                    if let Some(max_primary) = cap.max_primary_sessions {
                        let already_active = st.active_primary_sessions.contains_key(session_key);
                        if !already_active
                            && (st.active_primary_sessions.len() as u32) >= max_primary
                        {
                            return None;
                        }
                    }
                } else if let (Some(max_sub), Some(pk)) =
                    (cap.max_subagents_per_session, parent_key.as_ref())
                {
                    let cur_subs = st.active_subagents.get(pk).copied().unwrap_or(0);
                    if cur_subs >= max_sub {
                        return None;
                    }
                }

                if let Some(max_rpm) = cap.max_rpm {
                    st.prune_rpm(now);
                    if (st.rpm_ring.len() as u32) >= max_rpm {
                        return None;
                    }
                }
            }

            let lease_id = if dry_run {
                CompactString::const_new("dry_run")
            } else {
                let id = self.next_lease_id();
                st.in_flight = st.in_flight.saturating_add(1);
                st.live_leases.insert(id.clone());
                if cand.is_probe_one {
                    st.probe_in_flight = true;
                    st.last_probe_at_ms = now.max(1);
                }
                if !req.is_ephemeral_probe {
                    *st.active_sessions.entry(session_key.clone()).or_insert(0) += 1;
                    if let Some(pk) = parent_key.as_ref() {
                        *st.active_subagents.entry(pk.clone()).or_insert(0) += 1;
                    } else {
                        *st.active_primary_sessions
                            .entry(session_key.clone())
                            .or_insert(0) += 1;
                    }
                    st.rpm_ring.push_back(now);
                }
                id
            };
            lease_id
        }; // NodeMutable lock released here!

        if let Some(mut claim) = pool_probe_claim.take() {
            claim.disarm();
        }

        let gate_hold = if dry_run {
            None
        } else {
            gate_guard.take().map(GateHoldGuard::disarm_into_parts)
        };

        let lease = ActiveLease {
            lease_id: lease_id.clone(),
            request_id: req.request_id.clone(),
            attempt_no: req.attempt_no,
            controller_epoch: if req.controller_epoch.is_empty() {
                self.events.current_epoch()
            } else {
                req.controller_epoch.clone()
            },
            origin_pool_id: req.origin_pool_id.clone(),
            resolved_pool_id: pool.id.clone(),
            model: req.model.clone(),
            model_family: req.model_family,
            quota_group: req.quota_group.clone(),
            provider: cand.provider,
            node_key: cand.node_key.clone(),
            node_type: cand.node_type,
            node_id: cand.node_id.clone(),
            session_key: session_key.clone(),
            parent_session_key: parent_key,
            machine_id: req.machine_id.clone(),
            is_ephemeral_probe: req.is_ephemeral_probe,
            is_probe_one: cand.is_probe_one,
            stood_in,
            preserve_machine_home,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 1,
            committed: false,
            strict_session_overflow: pool.session_overflow_policy == SessionOverflowPolicy::Strict,
            gate_hold,
            created_at_ms: now,
            expires_at_ms: now.saturating_add(self.opts.lease_ttl_ms),
        };

        if !dry_run {
            self.leases.insert(lease_id, lease.clone());
        }

        Some(lease)
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_single_node(
        &self,
        cand: &AdmittedCandidate<'_>,
        pool: &PoolConfig,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        gate_guard: &mut Option<GateHoldGuard>,
        wait_ms: u64,
    ) -> Option<ActiveLease> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let notified = self.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(lease) = self.try_reserve_node(
                cand,
                pool,
                req,
                session_key,
                stood_in,
                preserve_machine_home,
                gate_guard,
                false,
            ) {
                return Some(lease);
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_any_ready_node<'a, 'b>(
        &self,
        pool: &PoolConfig,
        candidates: &[&'a AdmittedCandidate<'b>],
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        preserve_machine_home: bool,
        machine_home_key: Option<&NodeKey>,
        gate_guard: &mut Option<GateHoldGuard>,
        explain: &DecisionExplain,
    ) -> Result<Option<(ActiveLease, &'a AdmittedCandidate<'b>)>, ScheduleError> {
        let Some(_queue_guard) =
            PoolQueueGuard::try_enter(&self.pool_queues, &pool.id, pool.queue_max)
        else {
            return Err(ScheduleError::PoolQueueFull {
                explain: Box::new(explain.clone()),
            });
        };

        let deadline = tokio::time::Instant::now() + Duration::from_millis(pool.queue_wait_ms);
        loop {
            let notified = self.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            for &cand in candidates {
                let is_original_home = machine_home_key.is_some_and(|hk| *hk == cand.node_key);
                let preserve = if is_original_home {
                    false
                } else {
                    preserve_machine_home
                };
                if let Some(lease) = self.try_reserve_node(
                    cand,
                    pool,
                    req,
                    session_key,
                    preserve,
                    preserve,
                    gate_guard,
                    false,
                ) {
                    return Ok(Some((lease, cand)));
                }
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(None);
            }
        }
    }

    fn resolve_prior_session_stick(
        &self,
        s_key: &ScopedSessionKey,
        origin_pool_id: &PoolId,
        now: u64,
    ) -> Option<(NodeKey, u64)> {
        if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, s_key, now) {
            return Some((s.pinned_node, s.generation));
        }
        if *origin_pool_id != s_key.pool_id {
            let origin_key =
                ScopedSessionKey::new(origin_pool_id, s_key.model_family, &s_key.session_id);
            if let Some(s) =
                affinity::get_live_session_stick(&self.session_sticks, &origin_key, now)
            {
                return Some((s.pinned_node, s.generation));
            }
        }
        if s_key.session_id.is_empty() {
            return None;
        }
        let mut best: Option<(u64, NodeKey, u64)> = None;
        for entry in self.session_sticks.iter() {
            let (k, v) = (entry.key(), entry.value());
            if k.model_family == s_key.model_family
                && k.session_id == s_key.session_id
                && now <= v.expires_at_ms
                && best.as_ref().is_none_or(|(ts, _, _)| v.last_seen_ms > *ts)
            {
                best = Some((v.last_seen_ms, v.pinned_node.clone(), v.generation));
            }
        }
        best.map(|(_, nk, generation)| (nk, generation))
    }

    fn resolve_parent_node_key(&self, lease: &ActiveLease, now: u64) -> Option<NodeKey> {
        let pk = lease.parent_session_key.as_ref()?;
        if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, pk, now) {
            return Some(s.pinned_node);
        }
        if lease.origin_pool_id != pk.pool_id {
            let origin_pk =
                ScopedSessionKey::new(&lease.origin_pool_id, pk.model_family, &pk.session_id);
            if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, &origin_pk, now)
            {
                return Some(s.pinned_node);
            }
        }
        let mut best: Option<(u64, NodeKey)> = None;
        for entry in self.session_sticks.iter() {
            let (k, v) = (entry.key(), entry.value());
            if k.model_family == pk.model_family
                && k.session_id == pk.session_id
                && now <= v.expires_at_ms
                && best.as_ref().is_none_or(|(ts, _)| v.last_seen_ms > *ts)
            {
                best = Some((v.last_seen_ms, v.pinned_node.clone()));
            }
        }
        best.map(|(_, nk)| nk)
    }

    fn max_reset_watermark(
        &self,
        s_key: &ScopedSessionKey,
        resolved_pool_id: &PoolId,
        node_key: &NodeKey,
        machine_id: Option<&str>,
        now: u64,
    ) -> u64 {
        let mut wm_max = 0u64;
        let check_key = |scope_key: &str, cur_max: &mut u64| {
            if let Some(entry) = self.reset_watermarks.get(scope_key) {
                let v = entry.value();
                if now.saturating_sub(v.updated_at_ms) <= RESET_WATERMARK_TTL_MS {
                    *cur_max = (*cur_max).max(v.reset_generation);
                }
            }
        };
        if !s_key.session_id.is_empty() {
            let sk = format!("session:{}", s_key.session_id);
            check_key(&sk, &mut wm_max);
        }
        if let Some(mid) = machine_id.filter(|m| !m.is_empty()) {
            let mk = format!("machine:{mid}");
            check_key(&mk, &mut wm_max);
        }
        if !node_key.is_empty() {
            let nk = format!("node:{node_key}");
            check_key(&nk, &mut wm_max);
        }
        if !resolved_pool_id.is_empty() {
            let pk = format!("pool:{resolved_pool_id}");
            check_key(&pk, &mut wm_max);
        }
        check_key("all", &mut wm_max);
        wm_max
    }

    fn bump_reset_watermark(
        &self,
        scope_key: &CompactString,
        min_removed_gen: u64,
        now: u64,
        bumped: &mut BTreeMap<CompactString, StickyResetWatermarkDto>,
    ) {
        if scope_key.is_empty() {
            return;
        }
        if let Some(prev_in_call) = bumped.get_mut(scope_key) {
            let target = prev_in_call.reset_generation.max(min_removed_gen);
            if target > prev_in_call.reset_generation {
                prev_in_call.reset_generation = target;
                prev_in_call.updated_at_ms = now;
                if let Some(mut cur) = self.reset_watermarks.get_mut(scope_key) {
                    cur.reset_generation = cur.reset_generation.max(target);
                    cur.updated_at_ms = cur.updated_at_ms.max(now);
                }
                self.delta_ring.record_reset_watermark(prev_in_call.clone());
            }
            return;
        }
        let next_gen = self
            .reset_watermarks
            .get(scope_key)
            .map(|v| v.reset_generation)
            .unwrap_or(0)
            .saturating_add(1)
            .max(min_removed_gen);
        let dto = StickyResetWatermarkDto {
            scope_key: scope_key.clone(),
            reset_generation: next_gen,
            updated_at_ms: now,
        };
        self.reset_watermarks.insert(scope_key.clone(), dto.clone());
        self.delta_ring.record_reset_watermark(dto.clone());
        bumped.insert(scope_key.clone(), dto);
    }

    fn prune_reset_watermarks(&self, now: u64) {
        self.reset_watermarks
            .retain(|_, v| now.saturating_sub(v.updated_at_ms) <= RESET_WATERMARK_TTL_MS);
        let len = self.reset_watermarks.len();
        if len > RESET_WATERMARK_MAX_ENTRIES {
            let mut entries: Vec<(CompactString, u64)> = self
                .reset_watermarks
                .iter()
                .map(|e| (e.key().clone(), e.value().updated_at_ms))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = len.saturating_sub(RESET_WATERMARK_MAX_ENTRIES);
            for (k, _) in entries.into_iter().take(remove_count) {
                self.reset_watermarks.remove(&k);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_acquire(
        &self,
        mut lease: ActiveLease,
        cand: &AdmittedCandidate<'_>,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        gate_wait_ms: u64,
        mut explain: DecisionExplain,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
    ) -> AcquireResponse {
        let now = now_ms();
        let prior_info =
            self.resolve_prior_session_stick(&lease.session_key, &lease.origin_pool_id, now);
        let prior_node_key = prior_info.as_ref().map(|(nk, _)| nk.clone());
        let prior_generation = prior_info.as_ref().map(|(_, g)| *g).unwrap_or(0);
        let parent_node_key = self.resolve_parent_node_key(&lease, now);
        let wm_max = self.max_reset_watermark(
            &lease.session_key,
            &pool.id,
            &cand.node_key,
            lease.machine_id.as_deref(),
            now,
        );
        let reset_generation = if prior_info.as_ref().is_some_and(|(_, pg)| *pg > wm_max) {
            0
        } else {
            wm_max
        };
        let sticky_generation =
            if prior_node_key.as_ref() == Some(&cand.node_key) && reset_generation == 0 {
                prior_generation.max(1)
            } else if prior_node_key.is_none() && reset_generation == 0 {
                1
            } else {
                prior_generation.max(reset_generation).saturating_add(1)
            };

        lease.prior_node_key = prior_node_key.clone();
        lease.prior_generation = prior_generation;
        lease.parent_node_key = parent_node_key.clone();
        lease.reset_generation = reset_generation;
        lease.target_generation = sticky_generation;
        if !dry_run {
            if let Some(mut entry) = self.leases.get_mut(&lease.lease_id) {
                entry.prior_node_key = prior_node_key.clone();
                entry.prior_generation = prior_generation;
                entry.parent_node_key = parent_node_key.clone();
                entry.reset_generation = reset_generation;
                entry.target_generation = sticky_generation;
            }
        }

        let prompt_policy = snap.resolve_prompt_policy(pool, cand.node_cfg);
        explain.resolved_pool_id = pool.id.clone();
        explain.prompt_policy = prompt_policy.clone();
        explain.affinity.selected_node = Some(cand.node_key.clone());
        explain.affinity.stood_in = lease.stood_in;
        explain.affinity.preserve_machine_home = lease.preserve_machine_home;
        explain.decide_us = t_total.elapsed().as_micros() as u64;

        let resp = AcquireResponse {
            lease_id: lease.lease_id.clone(),
            lease_ttl_ms: self.opts.lease_ttl_ms,
            selected_node: SelectedNodeInfo {
                node_key: cand.node_key.clone(),
                node_type: cand.node_type,
                node_id: cand.node_id.clone(),
                provider: cand.provider,
                effective_weight_tier: cand.effective_weight_tier,
                sub_weight: cand.sub_weight,
            },
            resolved_pool_id: pool.id.clone(),
            prompt_policy,
            stood_in: lease.stood_in,
            preserve_machine_home: lease.preserve_machine_home,
            session_gate_wait_ms: gate_wait_ms,
            prior_node_key,
            prior_generation,
            keep_session_pin: lease.keep_session_pin,
            parent_node_key,
            reset_generation,
            sticky_generation,
            explain,
        };

        if !dry_run {
            self.idempotency.insert(
                (lease.request_id.clone(), lease.attempt_no),
                CachedLeaseReply {
                    response: resp.clone(),
                    expires_at_ms: now.saturating_add(IDEMPOTENCY_TTL_MS),
                },
            );
            self.events.emit(
                event_kind,
                Some(pool.id.clone()),
                Some(cand.node_key.clone()),
                Some(lease.request_id.clone()),
                Some(format!(
                    "lease_id={},attempt={},stood_in={}",
                    lease.lease_id, lease.attempt_no, lease.stood_in
                )),
            );
        }

        resp
    }

    /// `/internal/v1/schedule/heartbeat`: Batch lease TTL renewal (also keeps associated
    /// SessionGate alive by preventing lease expiration).
    pub fn heartbeat(&self, req: HeartbeatRequest) -> HeartbeatResponse {
        let now = now_ms();
        let new_exp = now.saturating_add(self.opts.lease_ttl_ms);
        let mut renewed = 0usize;
        let mut missing = Vec::new();

        for lid in req.lease_ids {
            if let Some(mut lease) = self.leases.get_mut(&lid) {
                if req.controller_epoch.is_empty() || lease.controller_epoch == req.controller_epoch
                {
                    lease.expires_at_ms = new_exp;
                    renewed += 1;
                } else {
                    missing.push(lid);
                }
            } else {
                missing.push(lid);
            }
        }

        HeartbeatResponse {
            ok: true,
            renewed,
            missing,
        }
    }

    /// `/internal/v1/schedule/commit`: Idempotent first-byte / success commit writing sticky
    /// bindings (honoring `preserve_machine_home` and `!stood_in`) and clearing Sink/failures.
    pub fn commit(&self, req: CommitRequest) -> CommitResponse {
        let now = now_ms();
        let (lease_snapshot, already_committed) = match self.leases.get_mut(&req.lease_id) {
            Some(mut entry) => {
                let already = entry.committed;
                entry.committed = true;
                (entry.clone(), already)
            }
            None => {
                return CommitResponse {
                    ok: true,
                    committed: false,
                    already_committed: false,
                    lease_found: false,
                };
            }
        };

        if already_committed {
            return CommitResponse {
                ok: true,
                committed: true,
                already_committed: true,
                lease_found: true,
            };
        }

        // Clear node Sink, consecutive failures, and expired/probed cooldown state on confirmed success.
        if let Some(rt) = self.nodes.get(&lease_snapshot.node_key) {
            health::record_healthy_recovery(
                &lease_snapshot.node_key,
                &lease_snapshot.model,
                lease_snapshot.quota_group.as_deref(),
                lease_snapshot.is_probe_one,
                Some(&lease_snapshot.lease_id),
                &rt,
                &self.delta_ring,
                &self.slot_notify,
                now,
            );
        }
        if lease_snapshot.is_probe_one {
            self.clear_pool_probe_timestamp(&lease_snapshot.resolved_pool_id);
        }
        health::mark_provider_healthy(&self.provider_last_healthy, lease_snapshot.provider, now);

        if !lease_snapshot.is_ephemeral_probe {
            let snap = self.config.load();
            let (sess_enabled, sess_ttl_ms, mach_enabled, mach_ttl_ms) = snap
                .get_pool(&lease_snapshot.resolved_pool_id)
                .map(|p| {
                    (
                        p.session_sticky_enabled,
                        p.session_ttl_seconds.saturating_mul(1000),
                        p.machine_sticky_enabled,
                        p.machine_ttl_seconds.saturating_mul(1000),
                    )
                })
                .unwrap_or((true, 86_400_000, true, 604_800_000));

            // L1 session_sticks write
            if sess_enabled {
                let s_key = lease_snapshot.session_key.clone();
                let dto = {
                    let mut entry =
                        self.session_sticks
                            .entry(s_key.clone())
                            .or_insert_with(|| SessionStick {
                                pinned_node: lease_snapshot.node_key.clone(),
                                node_type: lease_snapshot.node_type,
                                node_id: lease_snapshot.node_id.clone(),
                                machine_id: lease_snapshot.machine_id.clone(),
                                stood_in: lease_snapshot.stood_in,
                                bound_at_ms: now,
                                last_seen_ms: now,
                                expires_at_ms: now.saturating_add(sess_ttl_ms),
                                hits: 0,
                                generation: lease_snapshot.target_generation.max(1),
                                stand_in_node: None,
                            });
                    if !lease_snapshot.keep_session_pin {
                        if entry.pinned_node != lease_snapshot.node_key {
                            entry.pinned_node = lease_snapshot.node_key.clone();
                            entry.node_type = lease_snapshot.node_type;
                            entry.node_id = lease_snapshot.node_id.clone();
                            entry.stand_in_node = None;
                        }
                        entry.generation = lease_snapshot
                            .target_generation
                            .max(entry.generation)
                            .max(1);
                        entry.machine_id = lease_snapshot.machine_id.clone();
                        entry.stood_in = lease_snapshot.stood_in;
                    } else if entry.pinned_node != lease_snapshot.node_key {
                        entry.stand_in_node = Some(lease_snapshot.node_key.clone());
                    }
                    entry.last_seen_ms = now;
                    entry.expires_at_ms = now.saturating_add(sess_ttl_ms);
                    entry.hits = entry.hits.saturating_add(1);
                    entry.to_dto(&s_key)
                };
                self.delta_ring.record_sticky_upsert(dto);
            }

            // L2 machine_sticks write ONLY when `!preserve_machine_home && !stood_in`!
            if mach_enabled && !lease_snapshot.preserve_machine_home && !lease_snapshot.stood_in {
                if let Some(mid) = lease_snapshot
                    .machine_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let m_key = ScopedMachineKey::new(
                        &lease_snapshot.resolved_pool_id,
                        lease_snapshot.model_family,
                        mid,
                    );
                    let dto = {
                        let mut entry =
                            self.machine_sticks.entry(m_key.clone()).or_insert_with(|| {
                                MachineStick {
                                    home_node: lease_snapshot.node_key.clone(),
                                    node_type: lease_snapshot.node_type,
                                    node_id: lease_snapshot.node_id.clone(),
                                    bound_at_ms: now,
                                    last_seen_ms: now,
                                    expires_at_ms: now.saturating_add(mach_ttl_ms),
                                    hits: 0,
                                    generation: 1,
                                }
                            });
                        if entry.home_node != lease_snapshot.node_key {
                            entry.home_node = lease_snapshot.node_key.clone();
                            entry.node_type = lease_snapshot.node_type;
                            entry.node_id = lease_snapshot.node_id.clone();
                            entry.generation = entry.generation.saturating_add(1);
                        }
                        entry.last_seen_ms = now;
                        entry.expires_at_ms = now.saturating_add(mach_ttl_ms);
                        entry.hits = entry.hits.saturating_add(1);
                        entry.to_dto(&m_key)
                    };
                    self.delta_ring.record_sticky_upsert(dto);
                }
            }
        }

        self.events.emit(
            SchedulerEventKind::LeaseCommitted,
            Some(lease_snapshot.resolved_pool_id),
            Some(lease_snapshot.node_key),
            Some(lease_snapshot.request_id),
            Some(format!("lease_id={}", lease_snapshot.lease_id)),
        );

        CommitResponse {
            ok: true,
            committed: true,
            already_committed: false,
            lease_found: true,
        }
    }

    /// `/internal/v1/schedule/release`: Idempotent final release of VM slot + SessionGate.
    pub fn release(&self, req: ReleaseRequest) -> ReleaseResponse {
        let failure = if req.outcome != ReleaseOutcome::Ok
            && (req.http_status.is_some()
                || req.error_class.is_some()
                || req.error_signature.is_some()
                || req.error_message.is_some()
                || req.quota_headers.is_some())
        {
            Some(FailureReport {
                http_status: req.http_status.unwrap_or(0),
                error_class: req.error_class.unwrap_or_default(),
                error_signature: req.error_signature,
                error_message: req.error_message,
                retry_after_sec: req.retry_after_sec,
                quota_headers: req.quota_headers,
                cooldown_scope: req.cooldown_scope,
            })
        } else {
            if let Some(qh) = req.quota_headers {
                if let Some(lease) = self.leases.get(&req.lease_id) {
                    if let Some(rt) = self.nodes.get(&lease.node_key) {
                        health::apply_quota_headers(&rt, &qh);
                    }
                }
            }
            None
        };

        let released = self.release_lease_internal(&req.lease_id, req.outcome, failure.as_ref());
        ReleaseResponse { ok: true, released }
    }

    /// Release ONLY the node concurrency/session slot while extracting the immutable
    /// `(gate_key, gate_token)` back into a live `GateHoldGuard` for `/schedule/switch`.
    fn release_node_slot_keeping_gate(
        &self,
        lease_id: &str,
    ) -> Result<(ActiveLease, Option<GateHoldGuard>), ScheduleError> {
        let Some((_, lease)) = self.leases.remove(lease_id) else {
            return Err(ScheduleError::LeaseNotFound(format!(
                "lease '{lease_id}' not found"
            )));
        };

        // Record failed probe timestamp before clearing `probe_in_flight` so concurrent
        // or immediate follow-up switches honor the 1000ms minimum probeOne interval.
        let failed_probe_ts = if lease.is_probe_one && !lease.committed {
            let ts = now_ms();
            self.record_pool_probe_timestamp(&lease.resolved_pool_id, ts);
            Some(ts)
        } else {
            None
        };

        // Release node slot (NodeMutable lock only, never nested with SessionGate!)
        self.decrement_node_slot(&lease, failed_probe_ts);
        self.slot_notify.notify_waiters();

        // Re-arm the EXACT immutable `(gate_key, gate_token)` WITHOUT releasing the gate!
        let gate_guard = lease
            .gate_hold
            .clone()
            .map(|(gk, tok)| self.session_gates.rearm_guard(gk, tok));

        Ok((lease, gate_guard))
    }

    /// Unified single exit point for normal release, abort, timeout reap, and epoch orphan reap.
    ///
    /// Strict lock sequence (never nested!):
    /// 1. Lock `NodeMutable` -> decrement `in_flight` & `active_sessions` -> unlock -> `slot_notify.notify_waiters()`.
    /// 2. Lock `session_gates.entry(gate_key)` -> direct FIFO handoff or `occ.remove()` -> unlock.
    /// 3. Error attribution / stale sticky cleanup.
    fn release_lease_internal(
        &self,
        lease_id: &str,
        outcome: ReleaseOutcome,
        failure: Option<&FailureReport>,
    ) -> bool {
        let Some((_, lease)) = self.leases.remove(lease_id) else {
            return false;
        };

        let now = now_ms();
        let failed_probe_ts =
            if lease.is_probe_one && !lease.committed && outcome != ReleaseOutcome::Ok {
                self.record_pool_probe_timestamp(&lease.resolved_pool_id, now);
                Some(now)
            } else {
                None
            };

        // Step 1: Release VM slot + wake waiters (NodeMutable lock ONLY)
        self.decrement_node_slot(&lease, failed_probe_ts);
        self.slot_notify.notify_waiters();

        // Step 2: Release immutable SessionGate + FIFO handoff (session_gates shard lock ONLY)
        if let Some((gate_key, gate_token)) = &lease.gate_hold {
            self.session_gates.release(gate_key, *gate_token);
        }

        // Step 3: Post-release health / sticky attribution
        if outcome == ReleaseOutcome::Ok {
            if let Some(rt) = self.nodes.get(&lease.node_key) {
                health::record_healthy_recovery(
                    &lease.node_key,
                    &lease.model,
                    lease.quota_group.as_deref(),
                    lease.is_probe_one,
                    None,
                    &rt,
                    &self.delta_ring,
                    &self.slot_notify,
                    now,
                );
            }
            if lease.is_probe_one {
                self.clear_pool_probe_timestamp(&lease.resolved_pool_id);
            }
            health::mark_provider_healthy(&self.provider_last_healthy, lease.provider, now);
        } else {
            // Unbind the session stick only on a node-side hard failure before first byte.
            // Client aborts, timeouts, orphan reaps and request-side faults keep the 1:1 binding.
            let node_fault = outcome == ReleaseOutcome::Error
                && failure.is_some_and(|f| {
                    !health::is_request_fault(health::infer_error_class(f), f.http_status)
                });
            if node_fault
                && !lease.committed
                && !lease.strict_session_overflow
                && !lease.is_ephemeral_probe
            {
                // Hard failure before first-byte commit: unbind stale session binding to this node.
                let removed = self
                    .session_sticks
                    .remove_if(&lease.session_key, |_, v| v.pinned_node == lease.node_key)
                    .is_some();
                if removed {
                    self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                        scope_kind: StickyScopeKind::Session,
                        pool_id: lease.session_key.pool_id.clone(),
                        model_family: lease.session_key.model_family,
                        identity_id: lease.session_key.session_id.clone(),
                    });
                }
            }
            let is_post_commit_timeout = lease.committed
                && (outcome == ReleaseOutcome::Timeout
                    || failure.is_some_and(|f| {
                        health::infer_error_class(f) == scheduler_proto::ErrorClass::Timeout
                    }));
            if !is_post_commit_timeout {
                if let Some(f) = failure {
                    health::apply_failure(
                        &lease,
                        f,
                        &self.nodes,
                        &self.poison_tracker,
                        &self.provider_last_healthy,
                        &self.sink_seq,
                        &self.delta_ring,
                        &self.events,
                        now,
                    );
                }
            }
        }

        let ev_kind = if outcome == ReleaseOutcome::Timeout {
            SchedulerEventKind::LeaseExpired
        } else {
            SchedulerEventKind::LeaseReleased
        };
        self.events.emit(
            ev_kind,
            Some(lease.resolved_pool_id),
            Some(lease.node_key),
            Some(lease.request_id),
            Some(format!("lease_id={lease_id},outcome={outcome:?}")),
        );

        true
    }

    fn decrement_node_slot(&self, lease: &ActiveLease, failed_probe_at_ms: Option<u64>) {
        if let Some(rt) = self.nodes.get(&lease.node_key) {
            let mut st = rt.inner.lock();
            st.in_flight = st.in_flight.saturating_sub(1);
            st.live_leases.remove(&lease.lease_id);
            st.committed_leases.remove(&lease.lease_id);
            if lease.is_probe_one {
                if let Some(ts) = failed_probe_at_ms {
                    st.last_probe_at_ms = st.last_probe_at_ms.max(ts.max(1));
                }
                st.probe_in_flight = false;
            }
            if !lease.is_ephemeral_probe {
                if let Some(cnt) = st.active_sessions.get_mut(&lease.session_key) {
                    if *cnt <= 1 {
                        st.active_sessions.remove(&lease.session_key);
                    } else {
                        *cnt -= 1;
                    }
                }
                if let Some(pk) = lease.parent_session_key.as_ref() {
                    if let Some(cnt) = st.active_subagents.get_mut(pk) {
                        if *cnt <= 1 {
                            st.active_subagents.remove(pk);
                        } else {
                            *cnt -= 1;
                        }
                    }
                } else if let Some(cnt) = st.active_primary_sessions.get_mut(&lease.session_key) {
                    if *cnt <= 1 {
                        st.active_primary_sessions.remove(&lease.session_key);
                    } else {
                        *cnt -= 1;
                    }
                }
            }
        }
    }

    /// `/internal/v1/persistence/drain`: Leader-only dirty delta pull + ACK.
    pub fn drain_persistence(&self, req: DrainRequest) -> Result<DrainResponse, ScheduleError> {
        if *self.role.lock() == Role::Standby {
            return Err(ScheduleError::StandbyDrainForbidden);
        }
        Ok(self
            .delta_ring
            .drain(req.max_items, req.ack_batch_id, req.ack_only))
    }

    /// `GET /internal/v1/sticky`
    pub fn query_sticky(&self, q: &StickyQuery) -> StickyListResponse {
        let now = now_ms();
        let mut out: Vec<StickyBindingDto> = Vec::new();
        let limit = q.limit.unwrap_or(500);

        let want_session = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Session);
        let want_machine = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Machine);

        if want_session {
            for entry in self.session_sticks.iter() {
                if out.len() >= limit {
                    break;
                }
                let (k, v) = (entry.key(), entry.value());
                if now > v.expires_at_ms {
                    continue;
                }
                if q.pool_id.as_ref().is_some_and(|p| *p != k.pool_id) {
                    continue;
                }
                if q.model_family.is_some_and(|mf| mf != k.model_family) {
                    continue;
                }
                if q.session_id.as_ref().is_some_and(|s| *s != k.session_id) {
                    continue;
                }
                if q.machine_id
                    .as_ref()
                    .is_some_and(|m| v.machine_id.as_ref() != Some(m))
                {
                    continue;
                }
                if q.node_key.as_ref().is_some_and(|n| *n != v.pinned_node) {
                    continue;
                }
                out.push(v.to_dto(k));
            }
        }

        if want_machine {
            for entry in self.machine_sticks.iter() {
                if out.len() >= limit {
                    break;
                }
                let (k, v) = (entry.key(), entry.value());
                if now > v.expires_at_ms {
                    continue;
                }
                if q.pool_id.as_ref().is_some_and(|p| *p != k.pool_id) {
                    continue;
                }
                if q.model_family.is_some_and(|mf| mf != k.model_family) {
                    continue;
                }
                if q.machine_id.as_ref().is_some_and(|m| *m != k.machine_id) {
                    continue;
                }
                if q.session_id.is_some() {
                    continue;
                }
                if q.node_key.as_ref().is_some_and(|n| *n != v.home_node) {
                    continue;
                }
                out.push(v.to_dto(k));
            }
        }

        let total = out.len();
        StickyListResponse {
            ok: true,
            bindings: out,
            total,
        }
    }

    /// `DELETE /internal/v1/sticky`
    pub fn delete_sticky(&self, q: &StickyQuery) -> StickyDeleteResponse {
        let now = now_ms();
        let mut deleted = 0usize;
        let record_reset = q.should_record_reset();
        let mut bumped: BTreeMap<CompactString, StickyResetWatermarkDto> = BTreeMap::new();
        let mut max_removed_gen: u64 = 0;

        let want_session = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Session);
        let want_machine = q.scope_kind.is_none() || q.scope_kind == Some(StickyScopeKind::Machine);

        if want_session {
            let keys: Vec<ScopedSessionKey> = self
                .session_sticks
                .iter()
                .filter(|e| {
                    let (k, v) = (e.key(), e.value());
                    q.pool_id.as_ref().is_none_or(|p| *p == k.pool_id)
                        && q.model_family.is_none_or(|mf| mf == k.model_family)
                        && q.session_id.as_ref().is_none_or(|s| *s == k.session_id)
                        && q.machine_id
                            .as_ref()
                            .is_none_or(|m| v.machine_id.as_ref() == Some(m))
                        && q.node_key.as_ref().is_none_or(|n| *n == v.pinned_node)
                })
                .map(|e| e.key().clone())
                .collect();

            for k in keys {
                if let Some((removed_k, removed_v)) = self.session_sticks.remove(&k) {
                    deleted += 1;
                    max_removed_gen = max_removed_gen.max(removed_v.generation);
                    self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                        scope_kind: StickyScopeKind::Session,
                        pool_id: removed_k.pool_id,
                        model_family: removed_k.model_family,
                        identity_id: removed_k.session_id.clone(),
                    });
                    if record_reset && !removed_k.session_id.is_empty() {
                        let scope_key =
                            CompactString::from(format!("session:{}", removed_k.session_id));
                        self.bump_reset_watermark(
                            &scope_key,
                            removed_v.generation,
                            now,
                            &mut bumped,
                        );
                    }
                }
            }

            if record_reset {
                if let Some(sid) = q.session_id.as_deref().filter(|s| !s.is_empty()) {
                    let scope_key = CompactString::from(format!("session:{sid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(mid) = q.machine_id.as_deref().filter(|m| !m.is_empty()) {
                    let scope_key = CompactString::from(format!("machine:{mid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(nk) = q.node_key.as_ref().filter(|n| !n.is_empty()) {
                    let scope_key = CompactString::from(format!("node:{nk}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if let Some(pid) = q.pool_id.as_ref().filter(|p| !p.is_empty()) {
                    let scope_key = CompactString::from(format!("pool:{pid}"));
                    self.bump_reset_watermark(&scope_key, max_removed_gen, now, &mut bumped);
                } else if q.model_family.is_none() {
                    self.bump_reset_watermark(
                        &CompactString::const_new("all"),
                        max_removed_gen,
                        now,
                        &mut bumped,
                    );
                }
                if !bumped.is_empty() {
                    self.prune_reset_watermarks(now);
                }
            }
        }

        if want_machine && q.session_id.is_none() {
            let keys: Vec<ScopedMachineKey> = self
                .machine_sticks
                .iter()
                .filter(|e| {
                    let (k, v) = (e.key(), e.value());
                    q.pool_id.as_ref().is_none_or(|p| *p == k.pool_id)
                        && q.model_family.is_none_or(|mf| mf == k.model_family)
                        && q.machine_id.as_ref().is_none_or(|m| *m == k.machine_id)
                        && q.node_key.as_ref().is_none_or(|n| *n == v.home_node)
                })
                .map(|e| e.key().clone())
                .collect();

            for k in keys {
                if self.machine_sticks.remove(&k).is_some() {
                    deleted += 1;
                    self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                        scope_kind: StickyScopeKind::Machine,
                        pool_id: k.pool_id,
                        model_family: k.model_family,
                        identity_id: k.machine_id,
                    });
                }
            }
        }

        StickyDeleteResponse {
            ok: true,
            deleted,
            reset_watermarks: bumped.into_values().collect(),
        }
    }

    /// `POST /internal/v1/admin/unrest`
    pub fn unrest(&self, req: UnrestRequest) -> UnrestResponse {
        health::unrest_node(
            &self.nodes,
            &self.delta_ring,
            &self.slot_notify,
            &self.events,
            &req.node_key,
            req.model_scope.as_deref(),
            req.permanent_only,
        )
    }

    /// `GET /internal/v1/events?after=<epoch:seq>`
    pub fn subscribe_events(
        &self,
        after: Option<&str>,
    ) -> Result<(Vec<SchedulerEvent>, broadcast::Receiver<SchedulerEvent>), ScheduleError> {
        self.events.subscribe(after)
    }

    /// Background 5s reaper: expires overdue leases (simultaneously releasing node slots +
    /// SessionGates!), purges stale 60s idempotency entries, 120s poison windows, and expired sticks.
    pub fn reap_expired(&self) -> usize {
        let now = now_ms();

        // 1. Reap expired leases + linked SessionGates
        let expired_lease_ids: Vec<LeaseId> = self
            .leases
            .iter()
            .filter(|e| now >= e.value().expires_at_ms)
            .map(|e| e.key().clone())
            .collect();

        let mut reaped = 0usize;
        for lid in expired_lease_ids {
            if self.release_lease_internal(&lid, ReleaseOutcome::Timeout, None) {
                reaped += 1;
                self.expired_leases_total.fetch_add(1, Ordering::Relaxed);
            }
        }

        // 2. Purge expired idempotency replies (60s TTL)
        self.idempotency.retain(|_, v| now <= v.expires_at_ms);

        // 3. Purge expired poison windows (120s TTL)
        self.poison_tracker.retain(|_, v| now <= v.expires_at_ms);

        // 4. Purge expired sticky bindings & reset watermarks
        self.session_sticks.retain(|_, v| now <= v.expires_at_ms);
        self.machine_sticks.retain(|_, v| now <= v.expires_at_ms);
        self.prune_reset_watermarks(now);

        reaped
    }

    /// `GET /internal/v1/live`: Strictly read-only snapshot of live node metrics,
    /// active sessions, queue depths, and dry-run pool rankings. Never mutates SWRR
    /// or leases and never holds nested locks.
    pub fn live_snapshot(&self) -> LiveSnapshotResponse {
        let now = now_ms();
        let snap = self.config.load();

        let mut nodes: Vec<LiveNodeSnapshot> = snap
            .raw
            .nodes
            .iter()
            .map(|cfg| {
                let cap = &cfg.capacity;
                let max_primary = cap.max_primary_sessions.unwrap_or(0);
                let weight_tier = cfg.effective_base_weight_tier().clamp(1, 10);
                let sub_weight = cfg.sub_weight.clamp(1, 1000) as u16;
                if let Some(rt) = self.nodes.get(&cfg.node_key) {
                    let st = rt.inner.lock();
                    let mut sessions: Vec<LiveSessionEntry> = st
                        .active_sessions
                        .iter()
                        .filter(|&(_, &cnt)| cnt > 0)
                        .map(|(sk, &cnt)| LiveSessionEntry {
                            session_id: sk.session_id.clone(),
                            inflight: cnt,
                            is_primary: st.active_primary_sessions.contains_key(sk),
                        })
                        .collect();
                    sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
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
                        active_sessions: st.active_sessions.len() as u32,
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: st.active_primary_sessions.len() as u32,
                        max_primary_sessions: max_primary,
                        sessions,
                        weight_tier,
                        sub_weight,
                        quota_util_5h_pct: st.quota_util_5h_pct,
                        quota_util_7d_pct: st.quota_util_7d_pct,
                        sink_seq: st.sink_seq,
                        consecutive_failures: st.consecutive_failures,
                        probe_in_flight: st.probe_in_flight,
                        permanent_unschedulable: st.permanent_unschedulable,
                        permanent_reason: st.permanent_reason.clone(),
                        node_cooldown_until_ms: st.node_cooldown_until_ms,
                        cooldown_left_ms: st.node_cooldown_until_ms.saturating_sub(now),
                        node_cooldown_reason: st.node_cooldown_reason.clone(),
                        active_model_cooldowns,
                        model_cooldowns,
                    }
                } else {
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
                        active_sessions: 0,
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: 0,
                        max_primary_sessions: max_primary,
                        sessions: Vec::new(),
                        weight_tier,
                        sub_weight,
                        quota_util_5h_pct: 0.0,
                        quota_util_7d_pct: 0.0,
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
                    }
                }
            })
            .collect();
        nodes.sort_by(|a, b| a.node_key.cmp(&b.node_key));

        let global_queue_depth: u32 = self
            .pool_queues
            .iter()
            .map(|entry| entry.value().load(Ordering::Relaxed))
            .sum();
        let queue_max = snap
            .get_pool("__virtual_claude__")
            .filter(|p| p.enabled)
            .map(|p| p.queue_max)
            .or_else(|| {
                snap.raw
                    .pools
                    .iter()
                    .filter(|p| p.enabled)
                    .map(|p| p.queue_max)
                    .max()
            })
            .unwrap_or(50);

        let mut pools = Vec::with_capacity(snap.raw.pools.len());
        for pool in &snap.raw.pools {
            let queue_depth = self
                .pool_queues
                .get(&pool.id)
                .map(|q| q.load(Ordering::Relaxed))
                .unwrap_or(0);

            let mut eligible = Vec::with_capacity(pool.members.len());
            let mut excluded = Vec::new();
            for member in &pool.members {
                match admission::evaluate_pool_member_live(&snap, pool, member, &self.nodes, now) {
                    admission::LiveMemberState::Eligible(cand) => eligible.push(cand),
                    admission::LiveMemberState::Excluded {
                        node_key,
                        node_id,
                        tier,
                        metrics,
                        reason,
                    } => excluded.push((node_key, node_id, tier, metrics, reason)),
                }
            }

            let eligible_refs: Vec<&AdmittedCandidate<'_>> = eligible.iter().collect();
            let mut dry_explain = DecisionExplain::new(
                "live",
                snap.config_version(),
                &pool.id,
                &pool.id,
                "",
                false,
                false,
                None,
            );
            let ranked = tier_rank::rank_candidates(
                pool,
                &eligible_refs,
                &self.swrr_states,
                &mut dry_explain,
            );

            let mut ranked_nodes = Vec::with_capacity(ranked.len() + excluded.len());
            let mut next_rank = 1u32;
            for cand in ranked {
                let m = &cand.metrics;
                let has_slot = m.has_free_slot();
                let rank = if has_slot {
                    let r = next_rank;
                    next_rank += 1;
                    Some(r)
                } else {
                    None
                };
                ranked_nodes.push(LivePoolRankEntry {
                    node_key: cand.node_key.clone(),
                    node_id: cand.node_id.clone(),
                    rank,
                    tier: cand.effective_weight_tier,
                    sub_bucket: tier_rank::health_sub_bucket(m),
                    in_flight: m.in_flight,
                    max_concurrency: m.max_concurrency,
                    active_sessions: m.active_sessions,
                    max_sessions: m.max_sessions,
                    exclude_reason: if has_slot {
                        None
                    } else {
                        Some(CompactString::const_new("full"))
                    },
                });
            }

            excluded.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            for (node_key, node_id, tier, m, reason) in excluded {
                ranked_nodes.push(LivePoolRankEntry {
                    node_key,
                    node_id,
                    rank: None,
                    tier,
                    sub_bucket: tier_rank::health_sub_bucket(&m),
                    in_flight: m.in_flight,
                    max_concurrency: m.max_concurrency,
                    active_sessions: m.active_sessions,
                    max_sessions: m.max_sessions,
                    exclude_reason: Some(CompactString::const_new(reason)),
                });
            }

            pools.push(LivePoolSnapshot {
                pool_id: pool.id.clone(),
                intra_tier_strategy: pool.intra_tier_strategy,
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
        }
    }

    /// Helper for tests & observability to inspect current in-flight count on a node.
    pub fn node_inflight(&self, node_key: &str) -> u32 {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().in_flight)
            .unwrap_or(0)
    }

    /// Helper for tests & observability to inspect current active sessions on a node.
    pub fn node_active_sessions(&self, node_key: &str) -> usize {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().active_sessions.len())
            .unwrap_or(0)
    }

    /// Helper for tests to inspect whether a node is currently in cooldown or sunk.
    pub fn node_health_snapshot(&self, node_key: &str) -> (u64, u64, bool, u32) {
        self.nodes
            .get(node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (
                    st.node_cooldown_until_ms,
                    st.sink_seq,
                    st.permanent_unschedulable,
                    st.consecutive_failures,
                )
            })
            .unwrap_or((0, 0, false, 0))
    }

    /// Helper for tests to check poison tracker entry count.
    pub fn poison_tracker_len(&self) -> usize {
        self.poison_tracker.len()
    }
}

struct PoolProbeClaimGuard {
    slot: Option<Arc<AtomicU64>>,
    prev: u64,
    claimed: u64,
    armed: bool,
}

impl PoolProbeClaimGuard {
    fn noop() -> Self {
        Self {
            slot: None,
            prev: 0,
            claimed: 0,
            armed: false,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PoolProbeClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(slot) = &self.slot {
                let _ = slot.compare_exchange(
                    self.claimed,
                    self.prev,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }
}

/// The session's pinned node was excluded only because it cannot serve this
/// model: either the caller reported it as model-gated, or Rust admission
/// dropped it for a model reason (and for nothing else).
fn pinned_node_model_gated(
    req: &AcquireRequest,
    explain: &DecisionExplain,
    pinned: &NodeKey,
) -> bool {
    if req.model_gated_node_keys.iter().any(|k| k == pinned) {
        return true;
    }
    let mut any = false;
    for e in explain.excluded.iter().filter(|e| e.node == *pinned) {
        match e.reason {
            scheduler_proto::ExcludeReason::ModelCooldown
            | scheduler_proto::ExcludeReason::ModelUnsupported => any = true,
            _ => return false,
        }
    }
    any
}
