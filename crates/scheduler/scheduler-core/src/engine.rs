//! Unified `SchedulerEngine` facade orchestrating all 5 scheduling stages, SessionGate,
//! atomic `/schedule/switch`, per-pool `PoolAdmissionQueue` O(1) direct handoff, native
//! Anthropic/Codex/Gemini gates, injectable `Clock`, telemetry, persistence drain, SSE events,
//! and lease reaping.
//!
//! Strict lock-order invariant:
//! - `session_gates` (`DashMap` shard lock), `NodeMutable` (`Mutex`), `PoolAdmissionQueue::inner`
//!   (`Mutex`), `DailySessionLedger` (`Mutex`), and `SwrrRound` (`Mutex`) are NEVER nested
//!   simultaneously and NEVER held across `.await`.

use crate::account_cap::AccountConcurrency;
use crate::admission::{self, AdmittedCandidate};
use crate::affinity::{self, MachineStick, SessionStick};
use crate::clock::{Clock, SystemClock};
use crate::daily_gate::DailySessionLedger;
use crate::delta::DirtyDeltaRing;
use crate::events::EventRingBuffer;
use crate::health::{self, FailureVerdict, PoisonWindow};
use crate::health_shadow::CredentialHealthTracker;
use crate::idle_first::{self, Occupancy};
use crate::lease::{ActiveLease, CachedLeaseReply, IDEMPOTENCY_TTL_MS};
use crate::node_state::{ModelCooldownEntry, NodeRuntimeState, TransientBanHold};
use crate::pool_queue::{
    AdmissionTicket, AdmissionTicketGuard, CooldownWakeupHeap, DepthCounter, PoolQueueTable,
    ReservedSlot, TicketPriority,
};
use crate::quality_stats::{self, NodeQuality, QualityStats};
use crate::session_gate::{GateHoldGuard, SessionGateTable};
use crate::snapshot::IndexedSnapshot;
use crate::tier_rank::{self, SwrrRound, TierBucketKey};
use crate::transient_ban;
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, AffinityWhy, BackendNodeConfig, BootstrapRequest,
    BootstrapResponse, CommitRequest, CommitResponse, ConfigSnapshot, ConfigSyncRequest,
    ConfigSyncResponse, CredentialHealthMode, CredentialHealthPolicy, DecisionExplain,
    DrainRequest, DrainResponse, ErrorClass, ExcludeReason, ExcludedEntry, ExplainResponse,
    FailureReport, HealthBreakerResetRequest, HealthBreakerResetResponse,
    HealthCredentialReplacedRequest, HealthCredentialReplacedResponse, HealthObserveRequest,
    HealthObserveResponse, HealthResponse, HealthShadowReportResponse, HeartbeatRequest,
    HeartbeatResponse, IntraTierStrategy, LeaseId, LiveModelCooldownEntry, LiveNodeSnapshot,
    LivePoolRankEntry, LivePoolSnapshot, LiveSessionEntry, LiveSnapshotResponse, MainPoolKind,
    MainPoolLiveSummary, MemberRole, ModelFamily, NodeKey, NodePenaltyDto, NodeType,
    PersistedCredentialHealthDto, PoolAvailabilityState, PoolConfig, PoolId, PoolMemberConfig,
    Provider, QueueKind, ReleaseOutcome, ReleaseRequest, ReleaseResponse, RequestId, Role,
    ScheduleError, SchedulerEvent, SchedulerEventKind, ScopedMachineKey, ScopedSessionKey,
    SelectedNodeInfo, SessionOverflowPolicy, SlotSwitchCause, SlotSwitchExplain, StickyBindingDto,
    StickyDeleteKeyDto, StickyDeleteResponse, StickyEscapeExplain, StickyEscapeReason,
    StickyListResponse, StickyQuery, StickyResetWatermarkDto, StickyScopeKind, SwitchRequest,
    TelemetryBatchRequest, TelemetryBatchResponse, TelemetrySource, UnrestRequest, UnrestResponse,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, oneshot};

const RESET_WATERMARK_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const RESET_WATERMARK_MAX_ENTRIES: usize = 4096;

/// R8 (design §4.1 stage 8, sub2api `openAIAccountSelectionProbeLimit`): one scheduling decision
/// probes (tries to reserve a seat on) at most this many distinct nodes. Re-trying a node that
/// was already probed (e.g. the LRU-evict pass) does not consume budget. Once spent, the rest
/// of the candidates count as "no candidate this round" and the request queues or exhausts.
pub const SELECTION_PROBE_LIMIT: usize = 64;

#[derive(Clone, Debug)]
struct LatestSessionStick {
    pool_id: PoolId,
    node_key: NodeKey,
    generation: u64,
    last_seen_ms: u64,
    expires_at_ms: u64,
}

#[derive(Clone)]
struct WaitablePoolPlan {
    pool: PoolConfig,
    s_key: ScopedSessionKey,
    continuing_node: Option<NodeKey>,
    own_continuing_node: Option<NodeKey>,
    preserve_machine_home: bool,
    machine_home_key: Option<NodeKey>,
    borrow_session_pin: bool,
    wait_ms: u64,
    /// `Capacity` when a seat was waitable, else `Recovery` (R9 `queue_kind`).
    queue_kind: QueueKind,
}

/// R8: distinct nodes probed by one scheduling decision, capped at `SELECTION_PROBE_LIMIT`.
#[derive(Default)]
struct SelectionProbeBudget {
    probed: SmallVec<[NodeKey; 8]>,
    exhausted: bool,
}

impl SelectionProbeBudget {
    /// `true` when `node_key` may be probed: it was already probed in this decision, or the
    /// budget still has room for one more distinct node.
    fn admit(&mut self, node_key: &NodeKey) -> bool {
        if self.probed.contains(node_key) {
            return true;
        }
        if self.probed.len() >= SELECTION_PROBE_LIMIT {
            self.exhausted = true;
            return false;
        }
        self.probed.push(node_key.clone());
        true
    }

    /// `true` when `node_key` may be probed while still keeping at least one slot
    /// in the R8 budget reserved for `fallback` if `fallback` has not yet been probed.
    fn can_probe_preserving_fallback(&self, node_key: &NodeKey, fallback: &NodeKey) -> bool {
        if self.probed.contains(node_key) {
            return true;
        }
        let reserve = usize::from(!self.probed.contains(fallback));
        self.probed.len().saturating_add(reserve) < SELECTION_PROBE_LIMIT
    }

    fn used(&self) -> usize {
        self.probed.len()
    }
}

/// RAII rollback guard ensuring an `AtomicNodeFast` CAS `in_flight` increment (and the
/// account-level reservation taken right after it) is always rolled back if any subsequent
/// cold check returns early.
struct InflightCasGuard<'a> {
    rt: &'a NodeRuntimeState,
    accounts: Option<&'a AccountConcurrency>,
    account_key: Option<CompactString>,
    armed: bool,
}

impl<'a> InflightCasGuard<'a> {
    fn new(rt: &'a NodeRuntimeState) -> Self {
        Self {
            rt,
            accounts: None,
            account_key: None,
            armed: true,
        }
    }

    /// Attach an account-level reservation already taken on `key`; it is released with the
    /// node reservation on every early return, exactly like `in_flight`.
    fn with_account(mut self, accounts: &'a AccountConcurrency, key: CompactString) -> Self {
        self.accounts = Some(accounts);
        self.account_key = Some(key);
        self
    }

    #[inline]
    fn account_key(&self) -> Option<&CompactString> {
        self.account_key.as_ref()
    }

    #[inline]
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InflightCasGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.rt.fast.dec_inflight();
            if let (Some(accounts), Some(key)) = (self.accounts, self.account_key.as_ref()) {
                accounts.release(key);
            }
        }
    }
}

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

/// Version-neutral augmentation applied to an existing node in `base_snapshot` (e.g. a shared
/// CRAGGemini account with ready Google AI Plan OAuth credentials).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExistingNodeAugment {
    pub node_key: NodeKey,
    /// Models appended to `node.supported_models` ONLY when `node.supported_models` is already
    /// non-empty (preserving empty `supported_models` wildcard semantics).
    pub extra_supported_models: Vec<CompactString>,
    /// When `true`, re-enables a CRAG-side disabled `BackendNodeConfig` (and its members inside
    /// the overlay's `pool_ids`) while still honoring explicit manual `NodeRuntimeState.schedulable == false`.
    pub force_enable_if_disabled: bool,
    /// When `true`, bypasses `NodeMutable.crag_license_ok == false` so an explicitly
    /// `google_ai_plan`-routed account can serve Google AI Plan without an active CRAG seat.
    pub bypass_crag_license_gate: bool,
}

#[derive(Clone, Debug, Default)]
struct ExternalNodeOverlay {
    nodes: Vec<BackendNodeConfig>,
    augments: Vec<ExistingNodeAugment>,
    pool_ids: Vec<CompactString>,
}

#[derive(Default)]
struct TopologyOverlayState {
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

/// What an unbind clears (design §12-3): a slot switch / ban / temporary unschedulable / sticky
/// escape releases only the L1 session pin; L2 device stickiness is dropped only when the node
/// is removed or its account is invalid (`admission::is_node_state_account_invalid`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnbindScope {
    SessionOnly,
    SessionAndDevice,
}

fn user_action_unschedulable_reason(action: credential_health::UserAction) -> &'static str {
    match action {
        credential_health::UserAction::Reauth => "reauth_required",
        credential_health::UserAction::VerifyAccount => "verification_required",
        credential_health::UserAction::ChangeLocation => "location_unsupported",
        credential_health::UserAction::ChangeClient => "client_unsupported",
        credential_health::UserAction::CheckEligibility => "account_ineligible",
        credential_health::UserAction::NewCredential => "auth_dead",
    }
}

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

pub struct SchedulerEngine {
    opts: EngineOptions,
    clock: Arc<dyn Clock>,
    started_at: Instant,
    boot_nonce: u64,
    bootstrapped: AtomicBool,
    control_plane_bootstrapped: AtomicBool,
    role: Mutex<Role>,
    topology_overlay: Mutex<TopologyOverlayState>,
    config: ArcSwap<IndexedSnapshot>,
    config_notify: Arc<Notify>,
    pub session_gates: Arc<SessionGateTable>,
    nodes: DashMap<NodeKey, Arc<NodeRuntimeState>>,
    session_sticks: DashMap<ScopedSessionKey, SessionStick>,
    /// O(1) secondary index `(model_family, api_key_id, session_id) -> latest stick`,
    /// eliminating full-table `session_sticks` scans in `resolve_prior_session_stick`
    /// and `resolve_parent_node_key`.
    session_latest_stick: DashMap<(ModelFamily, CompactString, CompactString), LatestSessionStick>,
    machine_sticks: DashMap<ScopedMachineKey, MachineStick>,
    reset_watermarks: DashMap<CompactString, StickyResetWatermarkDto>,
    swrr_states: DashMap<TierBucketKey, Mutex<SwrrRound>>,
    leases: DashMap<LeaseId, ActiveLease>,
    idempotency: DashMap<(RequestId, u32), CachedLeaseReply>,
    poison_tracker: DashMap<RequestId, PoisonWindow>,
    provider_last_healthy: DashMap<Provider, AtomicU64>,
    pool_queues: PoolQueueTable,
    cooldown_wakeups: Arc<CooldownWakeupHeap>,
    /// Nodes carrying an R1 transient ban (any phase); swept by `reap_expired` (R2).
    transient_bans: DashMap<NodeKey, ()>,
    pool_last_probe_at_ms: DashMap<PoolId, Arc<AtomicU64>>,
    /// R7 per-node quality EWMA (memory only, Leader only; cleared on role change).
    quality: QualityStats,
    /// R7 (#4280): per-session escape cooldown deadlines (`cooldown_until_ms`), Leader-only memory.
    session_escape_cooldowns: DashMap<ScopedSessionKey, u64>,
    daily_ledger: DailySessionLedger,
    /// Live per-account in-flight counters behind `codex.quota.account_max_concurrency`.
    account_caps: AccountConcurrency,
    health_tracker: CredentialHealthTracker,
    delta_ring: Arc<DirtyDeltaRing>,
    persistence_wake: Arc<Notify>,
    events: Arc<EventRingBuffer>,
    lease_seq: AtomicU64,
    sink_seq: AtomicU64,
    dataplane_owned_node_types: AtomicU8,
    pub expired_leases_total: AtomicU64,
}

impl SchedulerEngine {
    pub fn new(opts: EngineOptions) -> Self {
        Self::with_clock(opts, Arc::new(SystemClock))
    }

    pub fn with_clock(opts: EngineOptions, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now_ms();
        let boot_nonce = (now << 16) ^ (std::process::id() as u64);
        let events = Arc::new(EventRingBuffer::with_clock(
            "uninitialized",
            Arc::clone(&clock),
        ));
        Self {
            opts,
            clock,
            started_at: Instant::now(),
            boot_nonce,
            bootstrapped: AtomicBool::new(false),
            control_plane_bootstrapped: AtomicBool::new(false),
            role: Mutex::new(Role::Leader),
            topology_overlay: Mutex::new(TopologyOverlayState::default()),
            config: ArcSwap::from_pointee(IndexedSnapshot::default()),
            config_notify: Arc::new(Notify::new()),
            session_gates: Arc::new(SessionGateTable::new()),
            nodes: DashMap::new(),
            session_sticks: DashMap::new(),
            session_latest_stick: DashMap::new(),
            machine_sticks: DashMap::new(),
            reset_watermarks: DashMap::new(),
            swrr_states: DashMap::new(),
            leases: DashMap::new(),
            idempotency: DashMap::new(),
            poison_tracker: DashMap::new(),
            provider_last_healthy: DashMap::new(),
            pool_queues: PoolQueueTable::new(),
            cooldown_wakeups: Arc::new(CooldownWakeupHeap::new()),
            transient_bans: DashMap::new(),
            pool_last_probe_at_ms: DashMap::new(),
            quality: QualityStats::new(),
            session_escape_cooldowns: DashMap::new(),
            daily_ledger: DailySessionLedger::new(),
            account_caps: AccountConcurrency::default(),
            health_tracker: CredentialHealthTracker::new(),
            delta_ring: Arc::new(DirtyDeltaRing::new()),
            persistence_wake: Arc::new(Notify::new()),
            events,
            lease_seq: AtomicU64::new(1),
            sink_seq: AtomicU64::new(0),
            dataplane_owned_node_types: AtomicU8::new(0),
            expired_leases_total: AtomicU64::new(0),
        }
    }

    /// Live in-flight lease count across every node sharing the upstream account `key`
    /// (`codex.quota.account_max_concurrency`). Read-only; `0` when nothing is reserved.
    pub fn account_concurrency_in_flight(&self, key: &str) -> u32 {
        self.account_caps.in_flight(key)
    }

    #[inline]
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Current scheduler role (`Leader` or `Standby`).
    #[inline]
    pub fn role(&self) -> Role {
        *self.role.lock()
    }

    /// Transition scheduler role (used by embedded gateway startup and blue-green handover).
    /// Returns the previous role.
    pub fn set_role(&self, role: Role) -> Role {
        let mut guard = self.role.lock();
        let prev = std::mem::replace(&mut *guard, role);
        if prev != role {
            // R7: the quality EWMA is Leader-only and in-memory; a new term starts from zero.
            self.quality.clear();
            self.session_escape_cooldowns.clear();
        }
        prev
    }

    /// R7: in-memory quality EWMA for `node_key` (`None` until it reported an attempt).
    pub fn node_quality(&self, node_key: &str) -> Option<NodeQuality> {
        self.quality.snapshot(node_key)
    }

    /// R7: record one finished attempt. Only the Leader maintains the EWMA.
    fn in_escape_cooldown(
        &self,
        s_key: &ScopedSessionKey,
        legacy_key: Option<&ScopedSessionKey>,
        pool: &PoolConfig,
        now: u64,
    ) -> bool {
        if pool.sticky_escape_cooldown_ms == 0 || s_key.session_id.is_empty() {
            return false;
        }
        self.session_escape_cooldowns
            .get(s_key)
            .is_some_and(|until| now < *until)
            || legacy_key.is_some_and(|lk| {
                self.session_escape_cooldowns
                    .get(lk)
                    .is_some_and(|until| now < *until)
            })
    }

    fn record_quality(&self, node_key: &NodeKey, success: bool, ttft_ms: Option<u64>) {
        if self.role() == Role::Leader {
            self.quality.report(node_key, success, ttft_ms);
        }
    }

    /// Notification handle woken whenever an admin mutation (`unrest` / `delete_sticky`) records
    /// dirty persistence deltas that should flush promptly instead of waiting for the 1s tick.
    #[inline]
    pub fn persistence_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.persistence_wake)
    }

    pub fn lease_ttl_ms(&self) -> u64 {
        self.opts.lease_ttl_ms
    }

    pub fn credential_health_mode_for(&self, node_key: &str) -> CredentialHealthMode {
        let snap = self.config.load();
        snap.get_node(node_key)
            .map(|n| n.node_type)
            .or_else(|| CredentialHealthTracker::infer_node_type_and_id(node_key).map(|(nt, _)| nt))
            .map(|nt| snap.raw.credential_health.mode_for_node_type(nt))
            .unwrap_or(CredentialHealthMode::Off)
    }

    fn apply_credential_lock(&self, node_key: &str, reason: &'static str) {
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.schedulable = false;
            st.dataplane_locked_unschedulable = true;
            st.unschedulable_reason = Some(CompactString::const_new(reason));
            st.sync_fast(&rt.fast);
        }
    }

    fn apply_health_verdict_to_node(
        &self,
        node_key: &str,
        verdict: &credential_health::Verdict,
    ) -> Option<&'static str> {
        let reason = match verdict.credential {
            credential_health::CredentialState::NeedsUserAction { action } => {
                user_action_unschedulable_reason(action)
            }
            credential_health::CredentialState::Revoked => "oauth_revoked",
            credential_health::CredentialState::Banned => "permanent_ban",
            _ => return None,
        };
        self.apply_credential_lock(node_key, reason);
        Some(reason)
    }

    /// Replay an active `Enforce`-mode credential-health quarantine lock (`NeedsUserAction`,
    /// `Revoked`, `Banned`) from `health_tracker` onto `self.nodes[node_key]`.
    ///
    /// Preserves the lock-order invariant (never holds `NodeMutable::inner` while reading
    /// `health_tracker`) and leaves `Off` / `Shadow` / `SuspectedBan` untouched.
    fn replay_enforced_health_verdict(
        &self,
        node_key: &str,
        node_type: NodeType,
        policy: &CredentialHealthPolicy,
        now_ms: u64,
    ) -> Option<&'static str> {
        if policy.mode_for_node_type(node_type) != CredentialHealthMode::Enforce {
            return None;
        }
        let verdict = self.health_tracker.verdict_for(node_key, now_ms)?;
        self.apply_health_verdict_to_node(node_key, &verdict)
    }

    pub fn hydrate_credential_health_states(
        &self,
        states: &[PersistedCredentialHealthDto],
    ) -> usize {
        let now = self.now_ms();
        let hydrated = self.health_tracker.hydrate(states, now);
        if hydrated > 0 {
            let snap = self.config.load();
            let mut seen = HashSet::new();
            for dto in states {
                if !seen.insert(dto.node_key.as_str()) {
                    continue;
                }
                if snap.raw.credential_health.mode_for_node_type(dto.node_type)
                    != CredentialHealthMode::Enforce
                {
                    continue;
                }
                if let Some(v) = self.health_tracker.verdict_for(dto.node_key.as_str(), now) {
                    self.apply_health_verdict_to_node(dto.node_key.as_str(), &v);
                }
            }
        }
        hydrated
    }

    pub fn observe_health(&self, req: HealthObserveRequest) -> HealthObserveResponse {
        let now = self.now_ms();
        let snap = self.config.load();
        let resp = self
            .health_tracker
            .observe_request(&req, &snap.raw, &self.delta_ring, now);
        if resp.mode == CredentialHealthMode::Enforce && resp.accepted > 0 {
            if let Some(v) = self.health_tracker.verdict_for(req.node_key.as_str(), now) {
                if !resp.breaker_tripped {
                    self.apply_health_verdict_to_node(req.node_key.as_str(), &v);
                }
                // Release only the metadata latch. The control plane must still
                // report schedulable=true; never force-enable or clear cooldowns.
                if req.source == "kernel_health"
                    && req.http_status == Some(200)
                    && req.error_code.is_none()
                    && req.eligibility.as_deref() == Some("eligible")
                    && req.node_key.starts_with("gemini_env:")
                    && v.credential == credential_health::CredentialState::Valid
                {
                    if let Some(rt) = self.nodes.get(&req.node_key) {
                        let mut st = rt.inner.lock();
                        if st.unschedulable_reason.as_deref() == Some("account_ineligible") {
                            st.dataplane_locked_unschedulable = false;
                            st.sync_fast(&rt.fast);
                        }
                    }
                }
            }
        }
        resp
    }

    pub fn credential_replaced(
        &self,
        req: HealthCredentialReplacedRequest,
    ) -> HealthCredentialReplacedResponse {
        let now = self.now_ms();
        let resp = self
            .health_tracker
            .credential_replaced_request(&req, &self.delta_ring, now);
        if resp.cleared
            && self.credential_health_mode_for(&req.node_key) == CredentialHealthMode::Enforce
        {
            let _ = health::unrest_node(
                &self.nodes,
                &self.delta_ring,
                &self.events,
                &req.node_key,
                None,
                false,
            );
            if let Some(rt) = self.nodes.get(&req.node_key) {
                let mut st = rt.inner.lock();
                if st.node_cooldown_reason.as_deref() == Some("ban_suspected") {
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                    st.sync_fast(&rt.fast);
                }
            }
            self.try_handoff_for_node(&req.node_key);
        }
        resp
    }

    pub fn health_shadow_report(&self) -> HealthShadowReportResponse {
        let now = self.now_ms();
        let snap = self.config.load();
        self.health_tracker
            .shadow_report(&snap.raw.credential_health, now)
    }

    pub fn reset_health_breaker(
        &self,
        req: HealthBreakerResetRequest,
    ) -> HealthBreakerResetResponse {
        self.health_tracker
            .reset_breaker(req.platform.as_str(), self.now_ms())
    }

    /// Failure attribution (+ credential health) and R1 transient-ban registration.
    fn apply_failure_with_health(
        &self,
        lease: &ActiveLease,
        failure: &FailureReport,
        snap: &IndexedSnapshot,
        now: u64,
    ) -> FailureVerdict {
        let verdict = self.apply_failure_with_health_inner(lease, failure, snap, now);
        self.track_transient_ban(&lease.node_key);
        verdict
    }

    fn apply_failure_with_health_inner(
        &self,
        lease: &ActiveLease,
        failure: &FailureReport,
        snap: &IndexedSnapshot,
        now: u64,
    ) -> FailureVerdict {
        let mode = snap
            .raw
            .credential_health
            .mode_for_node_type(lease.node_type);
        let eff_class = health::infer_error_class(failure);
        if mode == CredentialHealthMode::Off
            || health::is_request_scoped_failure(lease.node_type, failure)
        {
            return health::apply_failure(
                lease,
                failure,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
        }

        if mode == CredentialHealthMode::Shadow {
            let fv = health::apply_failure(
                lease,
                failure,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
            let (legacy_sched, legacy_reason) = self
                .nodes
                .get(&lease.node_key)
                .map(|rt| {
                    let st = rt.inner.lock();
                    let sched = st.effective_schedulable()
                        && !st.permanent_unschedulable
                        && st.node_cooldown_until_ms <= now;
                    let reason = st
                        .permanent_reason
                        .clone()
                        .or_else(|| st.node_cooldown_reason.clone())
                        .or_else(|| st.unschedulable_reason.clone());
                    (sched, reason)
                })
                .unwrap_or((true, None));
            let _ = self.health_tracker.observe_http_failure(
                lease.node_type,
                &lease.node_key,
                lease.model.as_str(),
                lease.quota_group.as_deref(),
                failure,
                eff_class,
                &snap.raw,
                &self.delta_ring,
                now,
                legacy_sched,
                legacy_reason,
            );
            return fv;
        }

        // CredentialHealthMode::Enforce: run health tracker OUTSIDE NodeMutable locks first.
        let (legacy_sched, legacy_reason) = self
            .nodes
            .get(&lease.node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (st.effective_schedulable(), st.unschedulable_reason.clone())
            })
            .unwrap_or((true, None));
        let outcome = self.health_tracker.observe_http_failure(
            lease.node_type,
            &lease.node_key,
            lease.model.as_str(),
            lease.quota_group.as_deref(),
            failure,
            eff_class,
            &snap.raw,
            &self.delta_ring,
            now,
            legacy_sched,
            legacy_reason,
        );

        if eff_class == ErrorClass::PermanentBan && outcome.breaker_tripped {
            // Fleet breaker tripped: a ban-class signal is downgraded to a transient fault with
            // no cooldown. It is not a real 5xx, so it keeps the pre-R1 penalty (sink only) and
            // does NOT start the 30s transient ban (`Transport` shares that branch).
            let mut adjusted = failure.clone();
            adjusted.error_class = ErrorClass::Transport;
            adjusted.retry_after_sec = Some(0);
            return health::apply_failure(
                lease,
                &adjusted,
                Some(snap),
                &self.nodes,
                &self.poison_tracker,
                &self.provider_last_healthy,
                &self.sink_seq,
                &self.delta_ring,
                &self.events,
                now,
            );
        }

        if outcome.accepted == 0
            && failure.http_status == 503
            && failure.upstream_reason.as_deref() == Some("MODEL_CAPACITY_EXHAUSTED")
        {
            return FailureVerdict::Recorded;
        }

        if !outcome.breaker_tripped {
            if let Some(ref v) = outcome.verdict {
                match v.credential {
                    credential_health::CredentialState::SuspectedBan { until_ms, .. }
                        if matches!(
                            eff_class,
                            ErrorClass::PermanentBan | ErrorClass::AuthError
                        ) =>
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            if st.node_cooldown_until_ms <= now
                                || until_ms >= st.node_cooldown_until_ms
                            {
                                st.node_cooldown_until_ms = until_ms;
                                st.node_cooldown_reason =
                                    Some(CompactString::const_new("ban_suspected"));
                            }
                            st.sync_fast(&rt.fast);
                        }
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some(format!("ban_suspected until_ms={until_ms}")),
                        );
                        return FailureVerdict::Recorded;
                    }
                    credential_health::CredentialState::Banned
                        if eff_class == ErrorClass::AuthError =>
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            st.permanent_unschedulable = true;
                            st.permanent_reason = Some(CompactString::const_new("account_banned"));
                            st.sync_fast(&rt.fast);
                        }
                        self.delta_ring
                            .record_penalty_upsert(scheduler_proto::NodePenaltyDto {
                                node_key: lease.node_key.clone(),
                                node_type: lease.node_type,
                                node_id: lease.node_id.clone(),
                                model_scope: CompactString::const_new("*"),
                                reason: CompactString::const_new("permanent_ban"),
                                cooldown_until_ms: u64::MAX / 2,
                                ladder_step: 0,
                                permanent: true,
                                updated_at_ms: now,
                            });
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some("account_banned".to_owned()),
                        );
                        return FailureVerdict::Recorded;
                    }
                    credential_health::CredentialState::NeedsUserAction { action }
                        if matches!(
                            eff_class,
                            ErrorClass::PermanentBan | ErrorClass::AuthError
                        ) =>
                    {
                        self.apply_credential_lock(
                            &lease.node_key,
                            user_action_unschedulable_reason(action),
                        );
                        self.events.emit(
                            SchedulerEventKind::NodeCooldown,
                            Some(lease.resolved_pool_id.clone()),
                            Some(lease.node_key.clone()),
                            Some(lease.request_id.clone()),
                            Some("needs_user_action".to_owned()),
                        );
                        return FailureVerdict::Recorded;
                    }
                    _ => {}
                }
            }
        }

        if outcome.verdict.as_ref().is_some_and(|v| !v.quarantined) {
            if let Some(rt) = self.nodes.get(&lease.node_key) {
                let mut st = rt.inner.lock();
                if st.node_cooldown_reason.as_deref() == Some("ban_suspected")
                    && st.node_cooldown_until_ms <= now
                {
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                    st.sync_fast(&rt.fast);
                }
            }
        }

        health::apply_failure(
            lease,
            failure,
            Some(snap),
            &self.nodes,
            &self.poison_tracker,
            &self.provider_last_healthy,
            &self.sink_seq,
            &self.delta_ring,
            &self.events,
            now,
        )
    }

    #[inline]
    pub fn has_pool(&self, pool_id: &str) -> bool {
        self.config.load().get_pool(pool_id).is_some()
    }

    #[inline]
    pub fn config_snapshot(&self) -> Arc<IndexedSnapshot> {
        self.config.load_full()
    }

    /// Resolve the tenant `owner_user_id` of a dispatched VM or Gemini environment
    /// (matching Node `UsageLogsRepo.vmOwnerOf`: returns `None` for `"__platform__"`,
    /// empty owners, or `api_endpoint` IDs).
    pub fn resolve_vm_owner_user_id(&self, vm_id: Option<&str>) -> Option<String> {
        let raw = vm_id?.trim();
        if raw.is_empty() {
            return None;
        }
        let snap = self.config.load();
        let lookup = |prefix: &str, id: &str| -> Option<&BackendNodeConfig> {
            let total = prefix.len() + id.len();
            if total <= 256 {
                let mut buf = [0u8; 256];
                buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
                buf[prefix.len()..total].copy_from_slice(id.as_bytes());
                let key = std::str::from_utf8(&buf[..total]).ok()?;
                snap.get_node(key)
            } else {
                let mut key = String::with_capacity(total);
                key.push_str(prefix);
                key.push_str(id);
                snap.get_node(&key)
            }
        };
        let candidate = if let Some(env_id) = raw.strip_prefix("gemini:") {
            let env_trim = env_id.trim();
            if env_trim.is_empty() {
                return None;
            }
            lookup("gemini_env:", env_trim)
        } else {
            lookup("claude_vm:", raw)
                .or_else(|| lookup("codex_vm:", raw))
                .or_else(|| lookup("gemini_env:", raw))
        }?;
        let owner = candidate.owner_id.as_deref()?.trim();
        if owner.is_empty() || owner == "__platform__" {
            return None;
        }
        Some(owner.to_owned())
    }

    fn next_lease_id(&self) -> LeaseId {
        let seq = self.lease_seq.fetch_add(1, Ordering::Relaxed);
        CompactString::from(format!(
            "ls_{:012x}_{:08x}",
            self.boot_nonce & 0xFFFF_FFFF_FFFF,
            seq
        ))
    }

    fn get_or_ensure_node_state(&self, node_key: &NodeKey) -> Arc<NodeRuntimeState> {
        if let Some(existing) = self.nodes.get(node_key) {
            return Arc::clone(&existing);
        }
        self.nodes
            .entry(node_key.clone())
            .or_insert_with(|| {
                let rt = Arc::new(NodeRuntimeState::new());
                let st = rt.inner.lock();
                st.sync_fast(&rt.fast);
                drop(st);
                rt
            })
            .clone()
    }

    fn track_transient_ban(&self, node_key: &NodeKey) {
        if self
            .nodes
            .get(node_key)
            .is_some_and(|rt| rt.inner.lock().has_transient_ban())
        {
            self.transient_bans.insert(node_key.clone(), ());
        }
    }

    /// R2 sweep (reaper tick): resolve every banned node whose window has ended, including
    /// held / half-open ones whose recovery state may have changed since the last tick.
    fn sweep_transient_bans(&self, now: u64) {
        let keys: Vec<NodeKey> = self
            .transient_bans
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for nk in keys {
            if self.resolve_transient_ban(&nk, now) {
                self.try_handoff_for_node(&nk);
            }
        }
    }

    /// R2: decide what an ended 30s ban does next (design §13.2, ted Q1 = B / Q2) and apply it.
    /// No-op inside the fixed window. Returns `true` when the node became dispatchable again
    /// (released, or newly half-open).
    pub fn resolve_transient_ban(&self, node_key: &NodeKey, now: u64) -> bool {
        let Some(rt) = self.nodes.get(node_key).map(|r| Arc::clone(&r)) else {
            self.transient_bans.remove(node_key);
            return false;
        };
        let observed_until = {
            let st = rt.inner.lock();
            if !st.has_transient_ban() {
                drop(st);
                self.transient_bans.remove(node_key);
                return false;
            }
            if now < st.transient_ban_until_ms {
                return false;
            }
            st.transient_ban_until_ms
        };
        let snap = self.config.load();
        let node_cfg = snap.get_node(node_key);
        // Lock order: credential-health tracker strictly before `NodeMutable`.
        let enforce_decision = (self.credential_health_mode_for(node_key)
            == CredentialHealthMode::Enforce)
            .then(|| {
                let verdict = self.health_tracker.verdict_for(node_key, now);
                transient_ban::decide_enforce(verdict.as_ref(), now)
            });
        let mut st = rt.inner.lock();
        if st.transient_ban_until_ms != observed_until {
            // A new failure restarted the 30s window meanwhile.
            return false;
        }
        let decision =
            enforce_decision.unwrap_or_else(|| transient_ban::decide_fallback(&st, node_cfg, now));
        let was_half_open = st.transient_ban_hold == Some(TransientBanHold::HalfOpen);
        let before = (
            st.transient_ban_until_ms,
            st.transient_ban_hold.clone(),
            st.transient_ban_wait,
        );
        let became_dispatchable = match decision {
            transient_ban::BanExpiryDecision::Release => {
                st.clear_transient_ban();
                true
            }
            transient_ban::BanExpiryDecision::WaitUntil { until_ms, reason } => {
                st.transient_ban_until_ms = until_ms;
                st.transient_ban_hold = None;
                st.transient_ban_wait = Some(reason);
                st.ban_probe_lease = None;
                false
            }
            transient_ban::BanExpiryDecision::HalfOpen => {
                st.transient_ban_hold = Some(TransientBanHold::HalfOpen);
                !was_half_open
            }
            transient_ban::BanExpiryDecision::Held(reason) => {
                st.transient_ban_hold = Some(TransientBanHold::Held(reason));
                st.ban_probe_lease = None;
                false
            }
        };
        let released = !st.has_transient_ban();
        let changed = before
            != (
                st.transient_ban_until_ms,
                st.transient_ban_hold.clone(),
                st.transient_ban_wait,
            );
        st.sync_fast(&rt.fast);
        drop(st);
        if released {
            self.transient_bans.remove(node_key);
        }
        if let transient_ban::BanExpiryDecision::WaitUntil { until_ms, .. } = decision {
            self.cooldown_wakeups.schedule(until_ms, node_key.clone());
        }
        if changed {
            let detail = match decision {
                transient_ban::BanExpiryDecision::Release => "released".to_owned(),
                transient_ban::BanExpiryDecision::HalfOpen => "half_open".to_owned(),
                transient_ban::BanExpiryDecision::WaitUntil { until_ms, reason } => {
                    format!("wait_until={until_ms} reason={reason}")
                }
                transient_ban::BanExpiryDecision::Held(reason) => format!("held={reason}"),
            };
            self.events.emit(
                SchedulerEventKind::NodeCooldown,
                None,
                Some(node_key.clone()),
                None,
                Some(format!("transient_ban_expiry {detail}")),
            );
        }
        became_dispatchable
    }

    fn schedule_node_wakeup_if_needed(&self, node_key: &NodeKey, now_ms: u64) {
        if let Some(rt) = self.nodes.get(node_key) {
            if let Some(until_ms) = health::earliest_wakeup_for_node(&rt, now_ms) {
                self.cooldown_wakeups.schedule(until_ms, node_key.clone());
            }
        }
    }

    /// Pop all due cooldown / quota-reset wakeups from `CooldownWakeupHeap` and trigger
    /// Tier-ordered O(1) handoffs on affected waiting pools.
    pub fn process_due_cooldown_wakeups(&self) -> usize {
        let now = self.now_ms();
        let due = self.cooldown_wakeups.pop_due(now);
        if due.is_empty() {
            return 0;
        }
        for nk in &due {
            // R2: a node whose transient-ban window just ended is resolved before handoff.
            self.resolve_transient_ban(nk, now);
            self.try_handoff_for_node(nk);
            // Re-arm if the node still has a subsequent cooldown/reset timestamp in the future.
            self.schedule_node_wakeup_if_needed(nk, now);
        }
        self.try_handoff_all_waiting_pools();
        due.len()
    }

    #[allow(clippy::too_many_arguments)]
    fn record_latest_session_stick(
        &self,
        model_family: ModelFamily,
        api_key_id: &CompactString,
        session_id: &CompactString,
        pool_id: &PoolId,
        node_key: &NodeKey,
        generation: u64,
        last_seen_ms: u64,
        expires_at_ms: u64,
    ) {
        if session_id.is_empty() {
            return;
        }
        let idx_key = (model_family, api_key_id.clone(), session_id.clone());
        let next = LatestSessionStick {
            pool_id: pool_id.clone(),
            node_key: node_key.clone(),
            generation,
            last_seen_ms,
            expires_at_ms,
        };
        if let Some(mut cur) = self.session_latest_stick.get_mut(&idx_key) {
            if last_seen_ms >= cur.last_seen_ms {
                *cur = next;
            }
            return;
        }
        self.session_latest_stick.insert(idx_key, next);
    }

    fn record_node_recent_session(
        &self,
        node_key: &NodeKey,
        session_id: &str,
        machine_id: Option<&str>,
        last_seen_ms: u64,
        expires_at_ms: u64,
    ) {
        if session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.record_recent_session(
                session_id,
                machine_id,
                last_seen_ms,
                expires_at_ms,
                &rt.fast,
            );
        }
    }

    fn record_node_held_seat(
        &self,
        node_key: &NodeKey,
        session_key: ScopedSessionKey,
        is_primary: bool,
        now_ms: u64,
        hold_ttl_ms: u64,
    ) {
        if hold_ttl_ms == 0 || session_key.session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.upsert_held_seat(session_key, is_primary, now_ms, hold_ttl_ms);
            st.sync_fast(&rt.fast);
        }
    }

    fn remove_node_held_seat(&self, node_key: &NodeKey, session_key: &ScopedSessionKey) {
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            if st.remove_held_seat(session_key) {
                st.sync_fast(&rt.fast);
            }
        }
    }

    fn remove_node_recent_session(&self, node_key: &NodeKey, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        if let Some(rt) = self.nodes.get(node_key) {
            let mut st = rt.inner.lock();
            st.remove_recent_session(session_id, &rt.fast);
            if st.remove_held_seats_for_session_id(session_id) {
                st.sync_fast(&rt.fast);
            }
        }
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

    #[inline]
    pub fn is_control_plane_bootstrapped(&self) -> bool {
        self.control_plane_bootstrapped.load(Ordering::Acquire)
    }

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
            self.config.store(Arc::new(indexed));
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

        let (node_meta, evict_nodes, evict_pool_nodes, bypass_crag_license_nodes) = {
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
                                && a.weight_tier == b.weight_tier
                                && a.sub_weight == b.sub_weight
                                && a.supported_models == b.supported_models
                                && a.capacity.max_concurrency == b.capacity.max_concurrency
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

            let cur = self.config.load();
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
            let (evict_nodes, evict_pool_nodes) = compute_snapshot_evictions(&cur, &indexed);
            self.config.store(Arc::new(indexed));
            if has_nodes {
                self.bootstrapped.store(true, Ordering::Release);
            }
            (node_meta, evict_nodes, evict_pool_nodes, bypass_set)
        };

        for (nk, max_conc, provider) in node_meta {
            if overlay_node_keys.contains(&nk) {
                let rt = self.get_or_ensure_node_state(&nk);
                rt.apply_config_sync(max_conc);
                health::mark_provider_healthy(&self.provider_last_healthy, provider, now);
            }
        }
        let bypass_evict_nodes = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);
        for nk in &evict_nodes {
            self.unbind_all_sticks_for_node(nk);
        }
        for nk in &bypass_evict_nodes {
            if !evict_nodes.contains(nk) {
                self.unbind_sticks_for_unavailable_node(None, nk);
            }
        }
        for (pid, nk) in &evict_pool_nodes {
            self.unbind_pool_sticks_for_node(pid, nk);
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
            if self.release_lease_internal(&lid, ReleaseOutcome::Aborted, None, None) {
                orphans_reaped += 1;
            }
        }

        // 2. Store role, epoch, node states, and compiled snapshot (preserving external overlays)
        *self.role.lock() = req.role;
        self.events.set_epoch(&req.controller_epoch);

        for node in &req.config_snapshot.nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }

        let (daily_tz, merged_nodes, bypass_crag_license_nodes) = {
            let mut topo = self.topology_overlay.lock();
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
            self.config.store(Arc::new(indexed));
            (daily_tz, node_meta, bypass_set)
        };

        for (nk, max_conc, provider) in merged_nodes {
            let rt = self.get_or_ensure_node_state(&nk);
            rt.apply_config_sync(max_conc);
            health::mark_provider_healthy(&self.provider_last_healthy, provider, now);
        }
        let _ = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);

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
                    let stick = SessionStick::from_dto(binding);
                    self.record_latest_session_stick(
                        binding.model_family,
                        &key.api_key_id,
                        &binding.identity_id,
                        &binding.pool_id,
                        &binding.node_key,
                        stick.generation,
                        stick.last_seen_ms,
                        stick.expires_at_ms,
                    );
                    self.record_node_recent_session(
                        &binding.node_key,
                        &binding.identity_id,
                        binding.machine_id.as_deref(),
                        stick.last_seen_ms,
                        stick.expires_at_ms,
                    );
                    let snap_cur = self.config.load();
                    let hold_ttl_ms = snap_cur
                        .get_pool(&binding.pool_id)
                        .map(|p| p.unbound_idle_first_window_seconds.saturating_mul(1000))
                        .unwrap_or(0);
                    if hold_ttl_ms > 0
                        && stick.last_seen_ms.saturating_add(hold_ttl_ms) > now
                        && !binding.stood_in
                    {
                        if let Some(rt) = self.nodes.get(&binding.node_key) {
                            let mut st = rt.inner.lock();
                            st.upsert_held_seat(key.clone(), true, stick.last_seen_ms, hold_ttl_ms);
                            st.prune_expired_held_seats(now);
                            st.sync_fast(&rt.fast);
                        }
                    }
                    self.session_sticks.insert(key, stick);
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

        // 3b. Hydrate reset watermarks (merge max generation without marking dirty!)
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
            let rt = self.get_or_ensure_node_state(&p.node_key);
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
            st.sync_fast(&rt.fast);
            drop(st);
            self.schedule_node_wakeup_if_needed(&p.node_key, now);
            penalties_loaded += 1;
        }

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

        // 7. Evict hydrated sticky bindings targeting nodes/members that are already
        //    explicitly disabled or hard-unavailable in config / penalties / initial telemetry.
        let mut evict_nodes: SmallVec<[(NodeKey, UnbindScope); 8]> = SmallVec::new();
        for node in &snap_ref.raw.nodes {
            if !node.enabled {
                evict_nodes.push((node.node_key.clone(), UnbindScope::SessionAndDevice));
            }
        }
        for entry in self.nodes.iter() {
            let nk = entry.key().clone();
            let node_cfg = snap_ref.get_node(&nk);
            let (is_hard_unavail, account_invalid) = {
                let st = entry.value().inner.lock();
                (
                    admission::is_node_state_hard_unavailable(&st, node_cfg, now),
                    admission::is_node_state_account_invalid(&st),
                )
            };
            if is_hard_unavail && !evict_nodes.iter().any(|(k, _)| *k == nk) {
                let scope = if account_invalid {
                    UnbindScope::SessionAndDevice
                } else {
                    UnbindScope::SessionOnly
                };
                evict_nodes.push((nk, scope));
            }
        }
        let mut evict_pool_nodes: SmallVec<[(PoolId, NodeKey); 8]> = SmallVec::new();
        for pool in &snap_ref.raw.pools {
            for member in &pool.members {
                if !member.enabled {
                    evict_pool_nodes.push((pool.id.clone(), member.node_key.clone()));
                }
            }
        }
        for (nk, scope) in &evict_nodes {
            self.unbind_sticks_matching_with_watermark(None, nk, *scope, false, now);
        }
        for (pid, nk) in &evict_pool_nodes {
            self.unbind_sticks_matching_with_watermark(
                Some(pid),
                nk,
                UnbindScope::SessionAndDevice,
                false,
                now,
            );
        }

        self.bootstrapped.store(true, Ordering::Release);
        self.control_plane_bootstrapped
            .store(true, Ordering::Release);
        self.config_notify.notify_waiters();
        self.try_handoff_all_waiting_pools();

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

    /// Hydrate persisted sticky bindings, active penalties, and reset watermarks directly from
    /// DB at gateway startup (without marking dirty in `DirtyDeltaRing` or overriding bootstrap
    /// state, so a subsequent Node `/internal/v1/bootstrap` remains 100% compatible).
    pub fn hydrate_persisted_state(
        &self,
        active_sticky_bindings: &[StickyBindingDto],
        active_penalties: &[NodePenaltyDto],
        sticky_reset_watermarks: &[StickyResetWatermarkDto],
    ) -> (usize, usize) {
        let now = self.now_ms();
        let mut sticky_loaded = 0usize;
        for binding in active_sticky_bindings {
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
                    let stick = SessionStick::from_dto(binding);
                    self.record_latest_session_stick(
                        binding.model_family,
                        &key.api_key_id,
                        &binding.identity_id,
                        &binding.pool_id,
                        &binding.node_key,
                        stick.generation,
                        stick.last_seen_ms,
                        stick.expires_at_ms,
                    );
                    self.record_node_recent_session(
                        &binding.node_key,
                        &binding.identity_id,
                        binding.machine_id.as_deref(),
                        stick.last_seen_ms,
                        stick.expires_at_ms,
                    );
                    let snap_cur = self.config.load();
                    let hold_ttl_ms = snap_cur
                        .get_pool(&binding.pool_id)
                        .map(|p| p.unbound_idle_first_window_seconds.saturating_mul(1000))
                        .unwrap_or(0);
                    if hold_ttl_ms > 0
                        && stick.last_seen_ms.saturating_add(hold_ttl_ms) > now
                        && !binding.stood_in
                    {
                        if let Some(rt) = self.nodes.get(&binding.node_key) {
                            let mut st = rt.inner.lock();
                            st.upsert_held_seat(key.clone(), true, stick.last_seen_ms, hold_ttl_ms);
                            st.prune_expired_held_seats(now);
                            st.sync_fast(&rt.fast);
                        }
                    }
                    self.session_sticks.insert(key, stick);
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

        let mut penalties_loaded = 0usize;
        for p in active_penalties {
            if !p.permanent && p.cooldown_until_ms <= now {
                continue;
            }
            let rt = self.get_or_ensure_node_state(&p.node_key);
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
            st.sync_fast(&rt.fast);
            drop(st);
            self.schedule_node_wakeup_if_needed(&p.node_key, now);
            penalties_loaded += 1;
        }
        (sticky_loaded, penalties_loaded)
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

    /// `/internal/v1/config/sync`: Atomic higher-version snapshot replacement via `ArcSwap`.
    pub fn sync_config(&self, mut req: ConfigSyncRequest) -> ConfigSyncResponse {
        let now = self.now_ms();
        for node in &req.config_snapshot.nodes {
            let _ = self.get_or_ensure_node_state(&node.node_key);
        }

        let (
            merged_nodes,
            evict_nodes,
            evict_pool_nodes,
            bypass_crag_license_nodes,
            cred_health_policy,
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
            let (evict_nodes, evict_pool_nodes) = compute_snapshot_evictions(&cur, &indexed);
            self.config.store(Arc::new(indexed));
            self.bootstrapped.store(true, Ordering::Release);
            self.control_plane_bootstrapped
                .store(true, Ordering::Release);
            (
                node_meta,
                evict_nodes,
                evict_pool_nodes,
                bypass_set,
                cred_health_policy,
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
        let bypass_evict_nodes = self.sync_overlay_runtime_flags(&bypass_crag_license_nodes);
        for nk in &evict_nodes {
            self.unbind_sticks_matching_with_watermark(
                None,
                nk,
                UnbindScope::SessionAndDevice,
                false,
                now,
            );
        }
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
        for (pid, nk) in &evict_pool_nodes {
            self.unbind_sticks_matching_with_watermark(
                Some(pid),
                nk,
                UnbindScope::SessionAndDevice,
                false,
                now,
            );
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
        let now = self.now_ms();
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
            // The standalone Node client sends unscoped batches (Full). A clean
            // account snapshot is not proof that a quarantined Gemini worker
            // is ready. Keep explicit DataPlane updates and other providers as-is.
            let gemini_full = source == TelemetrySource::Full
                && node_type == Some(NodeType::GeminiEnv)
                && health_mode == CredentialHealthMode::Enforce;
            let allow_enable = if health_mode != CredentialHealthMode::Off
                && (source == TelemetrySource::ControlPlane || gemini_full)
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

            let rt = self.get_or_ensure_node_state(&upd.node_key);
            let was_hard_unavail = {
                let st = rt.inner.lock();
                admission::is_node_state_hard_unavailable(&st, node_cfg, now)
            };
            let mut became_freer = rt.apply_telemetry_scoped_synced_at(
                effective_upd,
                control_plane_only,
                source,
                now,
                node_cfg.and_then(|node| node.account_session_key.as_ref()),
            );
            if health_mode == CredentialHealthMode::Enforce
                && (source == TelemetrySource::ControlPlane || gemini_full)
            {
                if let Some(v) = self.health_tracker.verdict_for(&upd.node_key, now) {
                    if self
                        .apply_health_verdict_to_node(&upd.node_key, &v)
                        .is_some()
                    {
                        became_freer = false;
                    }
                }
            }
            let now_hard_unavail = {
                let st = rt.inner.lock();
                admission::is_node_state_hard_unavailable(&st, node_cfg, now)
            };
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

    async fn ensure_fresh_snapshot(
        &self,
        min_config_version: u64,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<Arc<IndexedSnapshot>, ScheduleError> {
        if !self.bootstrapped.load(Ordering::Acquire) {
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

    /// `/internal/v1/schedule/acquire`
    pub async fn acquire(&self, req: AcquireRequest) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_with_deadline(req, None).await
    }

    /// `/internal/v1/schedule/acquire` bounded by an explicit caller deadline.
    pub async fn acquire_with_deadline(
        &self,
        req: AcquireRequest,
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        self.acquire_inner(req, false, explicit_deadline).await
    }

    /// `/internal/v1/schedule/explain` (strictly read-only dry-run; never blocks SessionGate).
    pub async fn explain(&self, req: AcquireRequest) -> Result<ExplainResponse, ScheduleError> {
        match self.acquire_inner(req, true, None).await {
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
                    ScheduleError::PoolExhausted { explain, .. }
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
        let now = self.now_ms();
        let Some(hit) = self.idempotency.get(&(request_id.clone(), attempt_no)) else {
            return Ok(None);
        };
        if now > hit.expires_at_ms {
            return Ok(None);
        }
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
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();
        let req_deadline = combine_req_deadline(explicit_deadline, req.max_wait_ms);

        if !dry_run {
            if let Some(reply) = self.cached_acquire_reply(&req.request_id, req.attempt_no)? {
                return Ok(reply);
            }
        }

        let snap = self
            .ensure_fresh_snapshot(req.min_config_version, req_deadline)
            .await?;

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

        // 3. Entry Atomic FIFO SessionGate (before any slot reservation).
        //    Empty/whitespace `session_id` bypasses SessionGate (matching sticky/recent-session
        //    guards) so sessionless requests never serialize an entire `(pool, model_family)`.
        let has_session_id = !req.session_id.trim().is_empty();
        let gate_key = ScopedSessionKey::for_api_key(
            &start_pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            &req.session_id,
        );
        let t_gate = tokio::time::Instant::now();
        let gate_timeout_ms = if start_pool.session_queue_timeout_ms == 0 {
            scheduler_proto::DEFAULT_SESSION_QUEUE_TIMEOUT_MS
        } else {
            start_pool.session_queue_timeout_ms
        };
        let gate_deadline = combine_req_deadline(req_deadline, Some(gate_timeout_ms));
        let mut gate_wait_ms = 0u64;
        let mut session_gate_overflow_node: Option<NodeKey> = None;
        let mut early_spill = false;
        let mut gate_guard: Option<GateHoldGuard> = if !dry_run
            && !req.is_ephemeral_probe
            && !req.skip_session_gate
            && has_session_id
        {
            const SESSION_GATE_OVERFLOW_WAIT_CAP_MS: u64 = 15_000;
            let gate_rem = remaining_deadline_ms(req_deadline);
            let g = if gate_rem == Some(0) {
                match self.session_gates.try_acquire(&gate_key) {
                    Some(g) => Some(g),
                    None => {
                        self.session_gates.record_timeout();
                        self.log_session_queue_timeout(
                            &req,
                            &gate_key,
                            0,
                            t_gate.elapsed().as_millis() as u64,
                        );
                        return Err(ScheduleError::SessionQueueTimeout);
                    }
                }
            } else {
                let timeout_ms = match gate_rem {
                    Some(rem) => gate_timeout_ms.min(rem),
                    None => gate_timeout_ms,
                };
                let allow_gate_overflow =
                    start_pool.session_overflow_policy != SessionOverflowPolicy::Strict;
                let normal_wait_ms = if allow_gate_overflow {
                    timeout_ms.min(SESSION_GATE_OVERFLOW_WAIT_CAP_MS)
                } else {
                    timeout_ms
                };
                let first_wait_ms = self
                    .claude_spill_wait_ms(&snap, start_pool, &gate_key, &req)
                    .filter(|wait| {
                        wait.saturating_add(start_pool.slot_switch_enqueue_buffer_ms.max(1))
                            < normal_wait_ms
                    })
                    .unwrap_or(normal_wait_ms);
                match self
                    .session_gates
                    .acquire(
                        &gate_key,
                        false,
                        start_pool.session_queue_max,
                        first_wait_ms,
                    )
                    .await
                {
                    Ok(g) => Some(g),
                    Err(ScheduleError::SessionQueueTimeout) => {
                        let remaining_ms = match remaining_deadline_ms(req_deadline) {
                            Some(rem) => timeout_ms.saturating_sub(first_wait_ms).min(rem),
                            None => timeout_ms.saturating_sub(first_wait_ms),
                        };
                        let overflow_holder = if allow_gate_overflow {
                            self.find_committed_session_gate_overflow_holder(
                                &snap, start_pool, &gate_key, &req,
                            )
                        } else {
                            None
                        };
                        if let Some(holder_nk) = overflow_holder {
                            let wait_ms = t_gate.elapsed().as_millis() as u64;
                            tracing::warn!(
                                request_id = %req.request_id,
                                gate_key = %gate_key,
                                holder_node_key = %holder_nk,
                                timeout_ms,
                                wait_ms,
                                "session FIFO queue waited on committed long turn; overflowing to stand-in slot"
                            );
                            session_gate_overflow_node = Some(holder_nk);
                            early_spill = first_wait_ms < normal_wait_ms;
                            None
                        } else if remaining_ms > 0 {
                            match self
                                .session_gates
                                .acquire(
                                    &gate_key,
                                    false,
                                    start_pool.session_queue_max,
                                    remaining_ms,
                                )
                                .await
                            {
                                Ok(g) => Some(g),
                                Err(ScheduleError::SessionQueueTimeout) => {
                                    let late_overflow_holder = if allow_gate_overflow {
                                        self.find_committed_session_gate_overflow_holder(
                                            &snap, start_pool, &gate_key, &req,
                                        )
                                    } else {
                                        None
                                    };
                                    if let Some(holder_nk) = late_overflow_holder {
                                        let wait_ms = t_gate.elapsed().as_millis() as u64;
                                        tracing::warn!(
                                            request_id = %req.request_id,
                                            gate_key = %gate_key,
                                            holder_node_key = %holder_nk,
                                            timeout_ms,
                                            wait_ms,
                                            "session FIFO queue timed out on committed holder; overflowing to stand-in slot"
                                        );
                                        session_gate_overflow_node = Some(holder_nk);
                                        None
                                    } else {
                                        self.log_session_queue_timeout(
                                            &req,
                                            &gate_key,
                                            timeout_ms,
                                            t_gate.elapsed().as_millis() as u64,
                                        );
                                        return Err(ScheduleError::SessionQueueTimeout);
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            self.log_session_queue_timeout(
                                &req,
                                &gate_key,
                                timeout_ms,
                                t_gate.elapsed().as_millis() as u64,
                            );
                            return Err(ScheduleError::SessionQueueTimeout);
                        }
                    }
                    Err(err) => return Err(err),
                }
            };
            gate_wait_ms = t_gate.elapsed().as_millis() as u64;
            g
        } else {
            None
        };

        // R5: a SessionGate overflow moves the turn onto a stand-in slot, so it is a slot switch
        // and waits out the enqueue buffer before it may be dispatched.
        if let Some(holder_node) = session_gate_overflow_node {
            let Some(sw) = self
                .enter_slot_switch(
                    start_pool,
                    SlotSwitchCause::SessionGateOverflow,
                    req_deadline,
                )
                .await
            else {
                return Err(ScheduleError::SessionQueueTimeout);
            };
            let mut overflow_req = req.clone();
            overflow_req.no_queue |= early_spill;
            if !overflow_req.exclude_nodes.contains(&holder_node) {
                overflow_req.exclude_nodes.push(holder_node.clone());
            }
            let overflow = self
                .plan_and_reserve_holding_gate(
                    &snap,
                    start_pool,
                    is_downgraded,
                    &overflow_req,
                    None,
                    gate_wait_ms,
                    Some(holder_node),
                    dry_run,
                    t_total,
                    SchedulerEventKind::LeaseAcquired,
                    Some(sw),
                    req_deadline,
                )
                .await;
            if !matches!(overflow, Err(ScheduleError::PoolExhausted { .. })) {
                return overflow;
            }

            // A statically eligible stand-in can still be rejected at runtime. Resume the
            // original session's FIFO wait with its remaining budget and exclusions.
            let remaining_ms = remaining_deadline_ms(gate_deadline).unwrap_or(0);
            if remaining_ms == 0 {
                return Err(ScheduleError::SessionQueueTimeout);
            }
            gate_guard = Some(
                self.session_gates
                    .acquire(&gate_key, false, start_pool.session_queue_max, remaining_ms)
                    .await?,
            );
            gate_wait_ms = t_gate.elapsed().as_millis() as u64;
        }

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req,
            gate_guard,
            gate_wait_ms,
            None,
            dry_run,
            t_total,
            SchedulerEventKind::LeaseAcquired,
            None,
            req_deadline,
        )
        .await
    }

    /// `/internal/v1/schedule/switch`: Single-RTT atomic slot switch during Try Loop.
    /// Releases ONLY the old VM slot, records error / runs poison detection, triggers O(1) handoff,
    /// and inherits the exact immutable `(gate_key, gate_token)` WITHOUT releasing SessionGate!
    pub async fn switch(&self, req: SwitchRequest) -> Result<AcquireResponse, ScheduleError> {
        self.switch_with_deadline(req, None).await
    }

    /// `/internal/v1/schedule/switch` bounded by an explicit caller deadline.
    pub async fn switch_with_deadline(
        &self,
        mut req: SwitchRequest,
        explicit_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        let t_total = Instant::now();
        let now = self.now_ms();
        let req_deadline = combine_req_deadline(explicit_deadline, req.next_attempt.max_wait_ms);
        if let Some(reply) =
            self.cached_acquire_reply(&req.next_attempt.request_id, req.next_attempt.attempt_no)?
        {
            return Ok(reply);
        }

        // 1. Pop old lease, free ONLY its node slot, and re-arm its immutable GateHoldGuard.
        let (old_lease, gate_guard) = self.release_node_slot_keeping_gate(&req.release_lease_id)?;

        // 2. Apply failure attribution & poison detection BEFORE waking waiters on the failed node
        //    so any new cooldown/sink is already visible to woken waiters!
        let failure_snap = self.config.load();
        if let FailureVerdict::PoisonAbort(reason) =
            self.apply_failure_with_health(&old_lease, &req.failure, failure_snap.as_ref(), now)
        {
            self.try_handoff_for_node(&old_lease.node_key);
            return Err(ScheduleError::PoisonAbort { reason });
        }

        // Now schedule any new cooldown wakeup & trigger O(1) handoff for the freed node.
        self.schedule_node_wakeup_if_needed(&old_lease.node_key, now);
        self.try_handoff_for_node(&old_lease.node_key);

        // If failure made the node permanently/auth-unavailable (permanent ban / auth_error /
        // unschedulable), disconnect all sticky sessions and machine bindings pinned to it
        // immediately. A transient ban (30s on 5xx) is a slot switch for *this* request only: the
        // node comes back by itself, so the other sessions pinned to it keep their affinity. Same
        // rule as the release path (#4495); the switching lease's own pins are unbound below.
        let hard_unavail = self.is_node_hard_exclude_unavailable(
            &old_lease.node_key,
            Some(failure_snap.as_ref()),
            now,
        );
        if hard_unavail {
            self.unbind_sticks_for_unavailable_node(None, &old_lease.node_key);
        }

        // Transient ban is read before any later bookkeeping so the switch cause reflects the
        // failure that was just applied (R4: ban-triggered switches go through the switch queue).
        let old_node_banned = self
            .nodes
            .get(&old_lease.node_key)
            .is_some_and(|rt| rt.inner.lock().has_transient_ban());

        // 4-in-1 atomic sticky unbind (L1 session + held_seats + L2 machine) + watermark bump on node faults.
        let eff_class = health::infer_error_class(&req.failure);
        let node_fault = !health::is_request_scoped_failure(old_lease.node_type, &req.failure);
        if node_fault {
            // R7: the failed attempt counts against the old node's quality EWMA.
            self.record_quality(&old_lease.node_key, false, None);
        }
        if node_fault && !old_lease.strict_session_overflow && !old_lease.is_ephemeral_probe {
            self.unbind_lease_sticks_on_fault(&old_lease, now);
        }

        // Exclude the failed node on the next attempt:
        // - Hard faults (`PermanentBan`, `AuthError`, hard-unschedulable, or request/model mismatch)
        //   go into permanent `exclude_nodes`.
        // - Transient faults (429/529/503/timeout/quota, including R1 30s transient bans) go into
        //   `transient_tried_nodes` so Pass 1 skips them across all pools, while Pass 2
        //   (`PoolAdmissionQueue` wait) clears `transient_tried_nodes` to allow cooled/unbanned
        //   accounts to wake and serve the request!
        let hard_exclude_unavail = self.is_node_hard_exclude_unavailable(
            &old_lease.node_key,
            Some(failure_snap.as_ref()),
            now,
        );
        let hard_exclude = hard_exclude_unavail
            || matches!(
                eff_class,
                scheduler_proto::ErrorClass::PermanentBan | scheduler_proto::ErrorClass::AuthError
            )
            || !node_fault;
        if hard_exclude {
            if !req.next_attempt.exclude_nodes.contains(&old_lease.node_key) {
                req.next_attempt
                    .exclude_nodes
                    .push(old_lease.node_key.clone());
            }
        } else if !req.next_attempt.exclude_nodes.contains(&old_lease.node_key)
            && !req
                .next_attempt
                .transient_tried_nodes
                .contains(&old_lease.node_key)
        {
            req.next_attempt
                .transient_tried_nodes
                .push(old_lease.node_key.clone());
        }

        // 3. Plan & reserve holding the EXACT same SessionGate!
        let snap = self
            .ensure_fresh_snapshot(req.next_attempt.min_config_version, req_deadline)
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

        // Admin diagnostic `pin_node_key` must never fail over to another node during `switch()`.
        if let Some(pin_key) = req
            .next_attempt
            .pin_node_key
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            if !req.next_attempt.is_admin_diagnostic {
                return Err(ScheduleError::Forbidden(
                    "pin_node_key requires is_admin_diagnostic=true".to_owned(),
                ));
            }
            if req
                .next_attempt
                .exclude_nodes
                .iter()
                .any(|k| k.as_str() == pin_key)
            {
                let mut explain = DecisionExplain::new(
                    &req.next_attempt.request_id,
                    snap.config_version(),
                    &req.next_attempt.origin_pool_id,
                    &start_pool.id,
                    &req.next_attempt.model,
                    is_downgraded,
                    req.next_attempt.machine_id.is_some(),
                    req.next_attempt.session_id_source.clone(),
                );
                explain.excluded.push(ExcludedEntry {
                    pool_id: start_pool.id.clone(),
                    node: CompactString::from(pin_key),
                    reason: ExcludeReason::ExplicitExclude,
                    detail: "pinned_diagnostic_no_failover".to_owned(),
                    transient_ban: None,
                });
                explain.decide_us = t_total.elapsed().as_micros() as u64;
                return Err(ScheduleError::PoolExhausted {
                    retry_after_sec: None,
                    explain: Box::new(explain),
                });
            }
            return self.acquire_pinned(
                &snap,
                start_pool,
                pin_key,
                &req.next_attempt,
                false,
                t_total,
            );
        }

        // R4/R5: the switch ticket waits out the enqueue buffer (after the 4-in-1 reset above)
        // before it may be dispatched to a new slot.
        let cause = if old_node_banned {
            SlotSwitchCause::TransientBan
        } else if eff_class == scheduler_proto::ErrorClass::RateLimit429
            || req.failure.http_status == 429
        {
            SlotSwitchCause::RateLimited
        } else {
            SlotSwitchCause::Failover
        };
        let Some(slot_switch) = self
            .enter_slot_switch(start_pool, cause, req_deadline)
            .await
        else {
            let mut explain = DecisionExplain::new(
                &req.next_attempt.request_id,
                snap.config_version(),
                &req.next_attempt.origin_pool_id,
                &start_pool.id,
                &req.next_attempt.model,
                is_downgraded,
                req.next_attempt.machine_id.is_some(),
                req.next_attempt.session_id_source.clone(),
            );
            explain.decide_us = t_total.elapsed().as_micros() as u64;
            return Err(ScheduleError::PoolExhausted {
                retry_after_sec: None,
                explain: Box::new(explain),
            });
        };

        self.plan_and_reserve_holding_gate(
            &snap,
            start_pool,
            is_downgraded,
            &req.next_attempt,
            gate_guard,
            0,
            None,
            false,
            t_total,
            SchedulerEventKind::LeaseSwitched,
            Some(slot_switch),
            req_deadline,
        )
        .await
    }

    /// R5 enqueue buffer: a slot-switch ticket is not dispatchable until
    /// `slot_switch_enqueue_buffer_ms` (never less than 1ms) has passed. The ticket sits in no
    /// queue while buffering, so no handoff can pick it up early.
    async fn enter_slot_switch(
        &self,
        pool: &PoolConfig,
        cause: SlotSwitchCause,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Option<SlotSwitchExplain> {
        let entered_at_ms = self.now_ms();
        let buffer_ms = pool.slot_switch_enqueue_buffer_ms.max(1);
        let buffer = Duration::from_millis(buffer_ms);
        if let Some(deadline) = req_deadline {
            let now = tokio::time::Instant::now();
            if deadline.saturating_duration_since(now) < buffer {
                return None;
            }
            if tokio::time::timeout_at(deadline, tokio::time::sleep(buffer))
                .await
                .is_err()
            {
                return None;
            }
        } else {
            tokio::time::sleep(buffer).await;
        }
        Some(SlotSwitchExplain {
            cause,
            buffer_ms,
            entered_at_ms,
            dispatchable_at_ms: entered_at_ms.saturating_add(buffer_ms),
        })
    }

    /// Slot-switch tickets currently waiting in `pool_id`'s switch lane (R5).
    pub fn pool_switch_queue_depth(&self, pool_id: &str) -> u32 {
        self.pool_queues.pool_switch_depth(pool_id)
    }

    /// Tickets currently counted against `pool_id`'s `queue_max`.
    pub fn pool_queue_depth(&self, pool_id: &str) -> u32 {
        self.pool_queues.pool_depth(pool_id)
    }

    fn is_node_hard_exclude_unavailable(
        &self,
        node_key: &NodeKey,
        snap: Option<&IndexedSnapshot>,
        now_ms: u64,
    ) -> bool {
        let Some(rt) = self.nodes.get(node_key) else {
            return false;
        };
        let node_cfg = snap.and_then(|s| s.get_node(node_key));
        let st = rt.inner.lock();
        admission::is_node_state_permanently_or_auth_unavailable(&st, node_cfg, now_ms)
    }

    /// Whether the account behind `node_key` is invalid (deleted is handled by config eviction),
    /// i.e. whether L2 device stickiness may be dropped together with L1.
    fn node_account_invalid(&self, node_key: &NodeKey) -> bool {
        self.nodes
            .get(node_key)
            .is_some_and(|rt| admission::is_node_state_account_invalid(&rt.inner.lock()))
    }

    /// Unbind sticks on a node that just became hard-unavailable: L1 always, L2 only when the
    /// account is invalid (§12-3).
    fn unbind_sticks_for_unavailable_node(&self, pool_filter: Option<&PoolId>, node_key: &NodeKey) {
        let scope = if self.node_account_invalid(node_key) {
            UnbindScope::SessionAndDevice
        } else {
            UnbindScope::SessionOnly
        };
        self.unbind_sticks_matching_with_watermark(
            pool_filter,
            node_key,
            scope,
            true,
            self.now_ms(),
        );
    }

    fn unbind_sticks_matching(&self, pool_filter: Option<&PoolId>, node_key: &NodeKey) {
        self.unbind_sticks_matching_with_watermark(
            pool_filter,
            node_key,
            UnbindScope::SessionAndDevice,
            true,
            self.now_ms(),
        );
    }

    fn unbind_sticks_matching_with_watermark(
        &self,
        pool_filter: Option<&PoolId>,
        node_key: &NodeKey,
        scope: UnbindScope,
        record_watermark: bool,
        now: u64,
    ) {
        let mut bumped: BTreeMap<CompactString, StickyResetWatermarkDto> = BTreeMap::new();
        // 1. Clear stand-in references to `node_key` without disturbing healthy home pins.
        let stand_in_keys: Vec<ScopedSessionKey> = self
            .session_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id)
                    && v.pinned_node != *node_key
                    && v.stand_in_node.as_ref() == Some(node_key)
            })
            .map(|e| e.key().clone())
            .collect();
        for k in stand_in_keys {
            let mut cleared_dto = None;
            if let Some(mut entry) = self.session_sticks.get_mut(&k) {
                if entry.stand_in_node.as_ref() == Some(node_key) {
                    entry.stand_in_node = None;
                    cleared_dto = Some(entry.to_dto(&k));
                }
            }
            if let Some(dto) = cleared_dto {
                self.remove_node_recent_session(node_key, &k.session_id);
                self.delta_ring.record_sticky_upsert(dto);
            }
        }

        // 2. Evict all session sticks pinned to `node_key` (preserving `session_latest_stick`
        //    so the next turn still carries `prior_node_key` / monotonic `sticky_generation`
        //    and records why the conversation left this node in `affinity.notes`).
        let session_keys: Vec<ScopedSessionKey> = self
            .session_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id) && v.pinned_node == *node_key
            })
            .map(|e| e.key().clone())
            .collect();
        for k in session_keys {
            if let Some((removed_k, removed_v)) = self
                .session_sticks
                .remove_if(&k, |_, v| v.pinned_node == *node_key)
            {
                self.remove_node_held_seat(&removed_v.pinned_node, &removed_k);
                self.remove_node_recent_session(&removed_v.pinned_node, &removed_k.session_id);
                if let Some(sn) = removed_v.stand_in_node.as_ref() {
                    self.remove_node_recent_session(sn, &removed_k.session_id);
                }
                self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                    scope_kind: StickyScopeKind::Session,
                    pool_id: removed_k.pool_id.clone(),
                    model_family: removed_k.model_family,
                    identity_id: removed_k.session_id.clone(),
                });
                if record_watermark && !removed_k.session_id.is_empty() {
                    let scope_key =
                        CompactString::from(format!("session:{}", removed_k.session_id));
                    self.bump_reset_watermark(
                        &scope_key,
                        removed_v.generation.max(1),
                        now,
                        &mut bumped,
                    );
                }
            }
        }
        if !bumped.is_empty() {
            self.prune_reset_watermarks(now);
        }

        // 3. Evict all L2 machine sticks homed on `node_key` — only when the node is removed or
        //    its account is invalid; every other unbind leaves L2 to its own `expires_at_ms`.
        if scope == UnbindScope::SessionOnly {
            return;
        }
        let machine_keys: Vec<ScopedMachineKey> = self
            .machine_sticks
            .iter()
            .filter(|e| {
                let (k, v) = (e.key(), e.value());
                pool_filter.is_none_or(|p| *p == k.pool_id) && v.home_node == *node_key
            })
            .map(|e| e.key().clone())
            .collect();
        for k in machine_keys {
            if self
                .machine_sticks
                .remove_if(&k, |_, v| v.home_node == *node_key)
                .is_some()
            {
                self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                    scope_kind: StickyScopeKind::Machine,
                    pool_id: k.pool_id,
                    model_family: k.model_family,
                    identity_id: k.machine_id,
                });
            }
        }
    }

    fn unbind_all_sticks_for_node(&self, node_key: &NodeKey) {
        self.unbind_sticks_matching(None, node_key);
    }

    fn unbind_pool_sticks_for_node(&self, pool_id: &PoolId, node_key: &NodeKey) {
        self.unbind_sticks_matching(Some(pool_id), node_key);
    }

    /// Voluntarily move a session off its L1 node (429-sink / standby migration, R7 sticky
    /// escape): release ONLY the L1 session stick and its held seat, and bump the session reset
    /// watermark so the next slot runs the full slot-switch sanitize. L2 machine sticks stay
    /// until they expire (R3).
    fn release_l1_for_switch(
        &self,
        s_key: &ScopedSessionKey,
        node_key: &NodeKey,
        stick_generation: u64,
        now: u64,
    ) {
        self.unbind_session_stick_preserving_prior(s_key, node_key);
        self.remove_node_held_seat(node_key, s_key);
        if !s_key.session_id.is_empty() {
            let mut bumped = BTreeMap::new();
            let scope_key = CompactString::from(format!("session:{}", s_key.session_id));
            self.bump_reset_watermark(&scope_key, stick_generation.max(1), now, &mut bumped);
            self.prune_reset_watermarks(now);
        }
    }

    fn unbind_session_stick_preserving_prior(
        &self,
        session_key: &ScopedSessionKey,
        node_key: &NodeKey,
    ) {
        if let Some((_, removed_v)) = self
            .session_sticks
            .remove_if(session_key, |_, v| v.pinned_node == *node_key)
        {
            self.remove_node_recent_session(node_key, &session_key.session_id);
            if let Some(sn) = removed_v.stand_in_node.as_ref() {
                self.remove_node_recent_session(sn, &session_key.session_id);
            }
            self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                scope_kind: StickyScopeKind::Session,
                pool_id: session_key.pool_id.clone(),
                model_family: session_key.model_family,
                identity_id: session_key.session_id.clone(),
            });
        }
    }

    fn find_session_gate_holder(
        &self,
        gate_key: &ScopedSessionKey,
    ) -> Option<(LeaseId, RequestId, NodeKey, bool, u64, u64)> {
        let now = self.now_ms();
        self.leases.iter().find_map(|entry| {
            let lease = entry.value();
            if lease
                .gate_hold
                .as_ref()
                .is_some_and(|(gk, _)| gk == gate_key)
            {
                Some((
                    lease.lease_id.clone(),
                    lease.request_id.clone(),
                    lease.node_key.clone(),
                    lease.committed,
                    now.saturating_sub(lease.created_at_ms),
                    lease.expires_at_ms.saturating_sub(now),
                ))
            } else {
                None
            }
        })
    }

    fn claude_spill_wait_ms(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        gate_key: &ScopedSessionKey,
        req: &AcquireRequest,
    ) -> Option<u64> {
        const FIRST_SPILL_MS: u64 = 3_000;
        const REUSE_STAND_IN_MS: u64 = 1;
        if req.model_family != ModelFamily::Claude
            || req.is_tool_continuation
            || pool.session_overflow_policy != SessionOverflowPolicy::SpillImmediately
            || self.session_gates.peek(gate_key) != (true, 0)
        {
            return None;
        }
        let (_, _, holder, true, _, _) = self.find_session_gate_holder(gate_key)? else {
            return None;
        };
        let now = self.now_ms();
        let stick = affinity::get_live_session_stick(&self.session_sticks, gate_key, now)
            .filter(|stick| pool.session_sticky_enabled && stick.pinned_node == holder);
        let (admitted, _, _) = admission::filter_members_detailed_with_recovery_window(
            snap,
            pool,
            req,
            &self.nodes,
            Some(&self.daily_ledger),
            now,
            None,
            None,
            self.pool_last_probe_ts(&pool.id),
            0,
            false,
            Some(&self.account_caps),
        );
        let stand_in = stick.and_then(|entry| entry.stand_in_node);
        admitted
            .iter()
            .filter(|candidate| {
                candidate.node_key != holder
                    && candidate.restricted_band == 0
                    && candidate.metrics.has_free_seat()
            })
            .map(|candidate| {
                if stand_in.as_ref() == Some(&candidate.node_key) {
                    REUSE_STAND_IN_MS
                } else {
                    FIRST_SPILL_MS
                }
            })
            .min()
    }

    fn find_committed_session_gate_overflow_holder(
        &self,
        snap: &IndexedSnapshot,
        start_pool: &PoolConfig,
        gate_key: &ScopedSessionKey,
        req: &AcquireRequest,
    ) -> Option<NodeKey> {
        let (_, _, holder_node_key, holder_committed, _, _) =
            self.find_session_gate_holder(gate_key)?;
        if !holder_committed {
            return None;
        }
        let mut visited = SmallVec::<[PoolId; 4]>::new();
        let mut cur_pool = start_pool;
        loop {
            visited.push(cur_pool.id.clone());
            let has_other_member = cur_pool.members.iter().any(|m| {
                m.node_key != holder_node_key
                    && snap.get_node(&m.node_key).is_some_and(|node| {
                        admission::request_matches_static_node(cur_pool, m, node, req)
                    })
            });
            if has_other_member {
                return Some(holder_node_key);
            }
            if let Some(next_id) = cur_pool.fallback_pool_id.as_ref() {
                if visited.len() < 3 && !visited.contains(next_id) {
                    if let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope)
                    {
                        if snap.fallback_prompt_allowed(cur_pool, next_pool) {
                            cur_pool = next_pool;
                            continue;
                        }
                    }
                }
            }
            return None;
        }
    }

    fn log_session_queue_timeout(
        &self,
        req: &AcquireRequest,
        gate_key: &ScopedSessionKey,
        timeout_ms: u64,
        wait_ms: u64,
    ) {
        let (gate_busy, queue_depth) = self.session_gates.peek(gate_key);
        let holder = self.find_session_gate_holder(gate_key);
        match holder {
            Some((
                holder_lease_id,
                holder_request_id,
                holder_node_key,
                holder_committed,
                holder_age_ms,
                holder_ttl_left_ms,
            )) => {
                tracing::warn!(
                    request_id = %req.request_id,
                    gate_key = %gate_key,
                    timeout_ms,
                    wait_ms,
                    gate_busy,
                    queue_depth,
                    holder_lease_id = %holder_lease_id,
                    holder_request_id = %holder_request_id,
                    holder_node_key = %holder_node_key,
                    holder_committed,
                    holder_age_ms,
                    holder_ttl_left_ms,
                    "session FIFO queue wait timed out"
                );
            }
            None => {
                tracing::warn!(
                    request_id = %req.request_id,
                    gate_key = %gate_key,
                    timeout_ms,
                    wait_ms,
                    gate_busy,
                    queue_depth,
                    "session FIFO queue wait timed out (no active holder lease in leases map)"
                );
            }
        }
    }

    fn unbind_session_stick_for_node(
        &self,
        session_key: &ScopedSessionKey,
        node_key: &NodeKey,
    ) -> u64 {
        if let Some((_, removed_v)) = self
            .session_sticks
            .remove_if(session_key, |_, v| v.pinned_node == *node_key)
        {
            // Preserve `session_latest_stick` (matching `unbind_sticks_matching`) so the replacement
            // attempt & subsequent turns still see `prior_node_key` and monotonic `sticky_generation`.
            self.remove_node_held_seat(node_key, session_key);
            self.remove_node_recent_session(node_key, &session_key.session_id);
            if let Some(sn) = removed_v.stand_in_node.as_ref() {
                self.remove_node_recent_session(sn, &session_key.session_id);
            }
            self.delta_ring.record_sticky_delete(StickyDeleteKeyDto {
                scope_kind: StickyScopeKind::Session,
                pool_id: session_key.pool_id.clone(),
                model_family: session_key.model_family,
                identity_id: session_key.session_id.clone(),
            });
            removed_v.generation
        } else {
            self.remove_node_held_seat(node_key, session_key);
            0
        }
    }

    /// Slot switch after a node fault: release the L1 session pin (+ held seat) and bump the
    /// session reset watermark. L2 device stickiness stays until its own `expires_at_ms` (§12-3);
    /// only node removal or an invalid account clears it.
    fn unbind_lease_sticks_on_fault(&self, lease: &ActiveLease, now: u64) {
        let removed_gen = self.unbind_session_stick_for_node(&lease.session_key, &lease.node_key);
        if !lease.session_key.session_id.is_empty() {
            let mut bumped = BTreeMap::new();
            let scope_key =
                CompactString::from(format!("session:{}", lease.session_key.session_id));
            let min_gen = removed_gen.max(lease.prior_generation).max(1);
            self.bump_reset_watermark(&scope_key, min_gen, now, &mut bumped);
            self.prune_reset_watermarks(now);
        }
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

        let rt = snap
            .get_node_rt(&node.node_key)
            .cloned()
            .unwrap_or_else(|| self.get_or_ensure_node_state(&node.node_key));
        let synthetic_member = PoolMemberConfig {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        };
        let s_key = ScopedSessionKey::for_api_key(
            &start_pool.id,
            req.model_family,
            &req.api_key_scope.api_key_id,
            &req.session_id,
        );
        let now = self.now_ms();
        let mut no_gate: Option<GateHoldGuard> = None;

        if let Some(slot) = self.try_reserve_slot(
            snap,
            start_pool,
            &synthetic_member,
            node,
            &rt,
            req,
            &s_key,
            false,
            true,
            false,
            false,
            false,
            false,
            true,
            dry_run,
            Some(&mut explain),
            now,
        ) {
            explain.set_affinity(AffinityWhy::PinnedDiagnostic, &slot.node_key);
            Ok(self.finalize_reserved_slot(
                slot,
                node,
                snap,
                start_pool,
                req,
                false,
                &mut no_gate,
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
        session_gate_overflow_node: Option<NodeKey>,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
        slot_switch: Option<SlotSwitchExplain>,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<AcquireResponse, ScheduleError> {
        let is_slot_switch = slot_switch.is_some();
        let mut probe_budget = SelectionProbeBudget::default();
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
        explain.slot_switch = slot_switch;

        if dry_run
            && !req.is_ephemeral_probe
            && !req.skip_session_gate
            && !req.session_id.trim().is_empty()
        {
            let gk = ScopedSessionKey::for_api_key(
                &start_pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let (busy, depth) = self.session_gates.peek(&gk);
            explain.set_gate_peek(busy, depth);
        }

        if !dry_run {
            self.process_due_cooldown_wakeups();
        }
        let now = self.now_ms();
        let mut cur_pool = if !is_downgraded && !req.is_ephemeral_probe {
            affinity::locate_existing_session_pool(
                snap,
                start_pool,
                req,
                &self.session_sticks,
                &self.nodes,
                now,
            )
        } else {
            start_pool
        };

        let mut visited_pools = SmallVec::<[PoolId; 4]>::new();
        let mut earliest_restricted_until_ms: Option<u64> = None;
        let mut waiting_on_in_flight = false;
        let mut waitable_pools: SmallVec<[WaitablePoolPlan; 3]> = SmallVec::new();

        loop {
            visited_pools.push(cur_pool.id.clone());
            explain.resolved_pool_id = cur_pool.id.clone();

            let s_key = ScopedSessionKey::for_api_key(
                &cur_pool.id,
                req.model_family,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let legacy_key_opt = req
                .legacy_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != req.session_id.as_str())
                .map(|lid| {
                    ScopedSessionKey::for_api_key(
                        &cur_pool.id,
                        req.model_family,
                        &req.api_key_scope.api_key_id,
                        lid,
                    )
                })
                .filter(|lk| *lk != s_key);
            let (own_stick, hit_legacy_stick) = if cur_pool.session_sticky_enabled {
                match affinity::get_live_session_stick_with_legacy(
                    &self.session_sticks,
                    &cur_pool.id,
                    req.model_family,
                    &req.api_key_scope.api_key_id,
                    &req.session_id,
                    req.legacy_session_id.as_ref(),
                    now,
                ) {
                    Some((stick, is_legacy)) => (Some(stick), is_legacy),
                    None => (None, false),
                }
            } else {
                (None, false)
            };
            if hit_legacy_stick {
                tracing::debug!(
                    request_id = %req.request_id,
                    pool_id = %cur_pool.id,
                    session_id = %req.session_id,
                    legacy_session_id = %req.legacy_session_id.as_deref().unwrap_or(""),
                    "sticky lookup hit legacy v1 session binding; migrating on commit"
                );
            }
            let own_continuing_node = own_stick.as_ref().map(|s| s.pinned_node.clone());
            let parent_stick = if own_continuing_node.is_none() && cur_pool.session_sticky_enabled {
                req.parent_session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|pid| {
                        let p_key = ScopedSessionKey::for_api_key(
                            &cur_pool.id,
                            req.model_family,
                            &req.api_key_scope.api_key_id,
                            pid,
                        );
                        affinity::get_live_session_stick(&self.session_sticks, &p_key, now)
                    })
            } else {
                None
            };
            let continuing_node = own_continuing_node
                .clone()
                .or_else(|| parent_stick.as_ref().map(|s| s.pinned_node.clone()));

            let eff_recovery_wait_ms = if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                cur_pool.recovery_wait_ms
            } else {
                0
            };
            let (mut admitted, excluded, pool_earliest_until) =
                admission::filter_members_detailed_with_recovery_window(
                    snap,
                    cur_pool,
                    req,
                    &self.nodes,
                    Some(&self.daily_ledger),
                    now,
                    continuing_node.as_ref(),
                    own_continuing_node.as_ref(),
                    self.pool_last_probe_ts(&cur_pool.id),
                    eff_recovery_wait_ms,
                    true,
                    Some(&self.account_caps),
                );
            // Exempt the request's own (or parent's) already-held idle seat from its per-request
            // `occupied_seats` view so a session family never treats its own seat as foreign-full.
            if !req.is_ephemeral_probe && !admitted.is_empty() {
                let parent_key_opt = req
                    .parent_session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|pid| {
                        ScopedSessionKey::for_api_key(
                            &cur_pool.id,
                            req.model_family,
                            &req.api_key_scope.api_key_id,
                            pid,
                        )
                    });
                for cand in &mut admitted {
                    if cand.metrics.occupied_seats > 0 {
                        if let Some(rt) = cand.node_rt.as_deref() {
                            let st = rt.inner.lock();
                            let owns_idle_seat = (!st.active_sessions.contains_key(&s_key)
                                && st
                                    .held_seats
                                    .get(&s_key)
                                    .is_some_and(|h| h.held_until_ms > now))
                                || legacy_key_opt.as_ref().is_some_and(|lk| {
                                    !st.active_sessions.contains_key(lk)
                                        && st
                                            .held_seats
                                            .get(lk)
                                            .is_some_and(|h| h.held_until_ms > now)
                                })
                                || parent_key_opt.as_ref().is_some_and(|pk| {
                                    !st.active_sessions.contains_key(pk)
                                        && st
                                            .held_seats
                                            .get(pk)
                                            .is_some_and(|h| h.held_until_ms > now)
                                });
                            if owns_idle_seat {
                                cand.metrics.occupied_seats =
                                    cand.metrics.occupied_seats.saturating_sub(1);
                            }
                        }
                    }
                }
            }
            if let Some(u) = pool_earliest_until.filter(|&t| t > now) {
                earliest_restricted_until_ms = Some(match earliest_restricted_until_ms {
                    Some(prev) => prev.min(u),
                    None => u,
                });
            }
            let pool_excluded_start = explain.excluded.len();
            if !excluded.is_empty() {
                explain.excluded.extend(excluded);
            }

            if !admitted.is_empty() {
                let strategy = cur_pool.intra_tier_strategy.canonical();
                let mut skip_machine_stage = session_gate_overflow_node.is_some();
                let mut preserve_machine_home =
                    is_downgraded || session_gate_overflow_node.is_some();
                let mut spill_exclude = SmallVec::<[NodeKey; 4]>::new();
                let mut machine_home_node_key: Option<NodeKey> = None;
                let mut borrow_session_pin = session_gate_overflow_node.is_some();
                if let Some(ref holder_nk) = session_gate_overflow_node {
                    spill_exclude.push(holder_nk.clone());
                    explain.note(AffinityWhy::SessionSpillBusy, holder_nk);
                }

                // Derived stateless sessions (`derived_*`) may skip FIFO `SessionGate` queuing
                // without sacrificing Stage 1 L1 prompt-cache stickiness under `CacheFirst`.
                let skip_gate_is_batch_like = req.skip_session_gate
                    && !matches!(
                        req.session_id_source.as_deref(),
                        Some("derived_first_turn" | "derived_multi_turn" | "derived_digest")
                    );
                // O(1) occupancy check ONLY for `CacheFirst` intra-tier idle preference!
                // Never hijacks `Balanced` weight ratios or `Fill` packing, and never inverts priority tiers.
                let occupancy = if !req.is_ephemeral_probe
                    && strategy == IntraTierStrategy::CacheFirst
                    && cur_pool.unbound_idle_first_window_seconds > 0
                    && (own_stick.is_none() || skip_gate_is_batch_like)
                {
                    let parent_key = req
                        .parent_session_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|pid| {
                            ScopedSessionKey::for_api_key(
                                &cur_pool.id,
                                req.model_family,
                                &req.api_key_scope.api_key_id,
                                pid,
                            )
                        });
                    idle_first::compute(
                        &admitted,
                        &self.nodes,
                        &s_key,
                        parent_key.as_ref(),
                        req.machine_id.as_deref(),
                        now,
                        cur_pool
                            .unbound_idle_first_window_seconds
                            .saturating_mul(1000),
                    )
                } else {
                    Occupancy::none()
                };

                // Ephemeral (auxiliary/summary fork, seatless probe): read-only follow of session's
                // (or parent's) pinned slot. Inherit the followed stick's `stood_in` flag (normally
                // `false`) so auxiliary requests on the same pinned slot keep `outbound_epoch = vm:...`
                // and share the main session's rebuilt `X-Claude-Code-Session-Id` instead of splitting
                // onto `standin:...`, while `preserve_machine_home = true` & `is_ephemeral_probe = true`
                // still guarantee zero sticky/machine-stick mutation.
                if req.is_ephemeral_probe && cur_pool.session_sticky_enabled {
                    if let Some(cand) = continuing_node
                        .as_ref()
                        .and_then(|p| admitted.iter().find(|c| c.node_key == *p))
                    {
                        let follow_stood_in = own_stick
                            .as_ref()
                            .filter(|s| s.pinned_node == cand.node_key)
                            .map(|s| s.stood_in)
                            .or_else(|| {
                                parent_stick
                                    .as_ref()
                                    .filter(|s| s.pinned_node == cand.node_key)
                                    .map(|s| s.stood_in)
                            })
                            .unwrap_or(false);
                        if let Some(slot) = self.try_reserve_candidate(
                            &mut probe_budget,
                            &mut explain,
                            snap,
                            cur_pool,
                            cand,
                            req,
                            &s_key,
                            follow_stood_in,
                            true,
                            false,
                            dry_run,
                            now,
                        ) {
                            explain
                                .set_affinity(AffinityWhy::EphemeralFollowSession, &cand.node_key);
                            return Ok(self.finalize_reserved_slot(
                                slot,
                                cand.node_cfg,
                                snap,
                                cur_pool,
                                req,
                                false,
                                &mut gate_guard,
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
                            if skip_gate_is_batch_like
                                && strategy == IntraTierStrategy::CacheFirst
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
                            let migrate_off_429_sink = cand.restrict_reasons.iter().any(|r| {
                                matches!(
                                    r,
                                    scheduler_proto::RestrictReason::RateLimited429
                                        | scheduler_proto::RestrictReason::UpstreamOverloaded
                                )
                            }) && admitted.iter().any(|p| {
                                p.node_key != cand.node_key
                                    && p.restricted_band == 0
                                    && p.metrics.has_free_slot()
                            });
                            let migrate_off_standby = cand.member_role == MemberRole::Standby
                                && !req.is_tool_continuation
                                && admitted.iter().any(|p| {
                                    p.member_role == MemberRole::Active
                                        && p.restricted_band == 0
                                        && p.metrics.has_free_slot()
                                });
                            // R7: quality escape (voluntary, checked before trying the L1 node,
                            // like sub2api) unless an existing migration or session-gate overflow
                            // already leaves/borrows it, the session is in escape cooldown, or the
                            // caller's remaining deadline cannot cover the switch enqueue buffer.
                            let quality_escape = if migrate_off_429_sink
                                || migrate_off_standby
                                || borrow_session_pin
                                || self.in_escape_cooldown(
                                    &s_key,
                                    legacy_key_opt.as_ref(),
                                    cur_pool,
                                    now,
                                )
                                || (!dry_run
                                    && !is_slot_switch
                                    && remaining_deadline_ms(req_deadline).is_some_and(|rem| {
                                        rem < cur_pool.slot_switch_enqueue_buffer_ms.max(1)
                                    })) {
                                None
                            } else {
                                quality_sticky_escape(
                                    cur_pool,
                                    req,
                                    cand,
                                    &admitted,
                                    &spill_exclude,
                                    self.quality.snapshot(&cand.node_key),
                                    &self.quality,
                                )
                            };
                            if migrate_off_429_sink || migrate_off_standby {
                                if !dry_run {
                                    self.release_l1_for_switch(
                                        &s_key,
                                        &cand.node_key,
                                        stick.generation,
                                        now,
                                    );
                                }
                                skip_machine_stage = true;
                                spill_exclude.push(cand.node_key.clone());
                                explain.note(AffinityWhy::SessionNodeUnavailable, &cand.node_key);
                            } else {
                                let mut stage1_now = now;
                                if let Some(esc) = quality_escape {
                                    let home_group = priority_group_key(cand);
                                    let home_node_key = cand.node_key.clone();
                                    let (proceed_escape, pending_switch) =
                                        if !dry_run && !is_slot_switch {
                                            match self
                                                .enter_slot_switch(
                                                    cur_pool,
                                                    SlotSwitchCause::StickyEscape,
                                                    req_deadline,
                                                )
                                                .await
                                            {
                                                Some(sw) => (true, Some(sw)),
                                                None => (false, None),
                                            }
                                        } else {
                                            (true, None)
                                        };
                                    let escape_now = self.now_ms();
                                    stage1_now = escape_now;
                                    let live_admitted = if proceed_escape {
                                        admission::filter_members_detailed_with_recovery_window(
                                            snap,
                                            cur_pool,
                                            req,
                                            &self.nodes,
                                            Some(&self.daily_ledger),
                                            escape_now,
                                            continuing_node.as_ref(),
                                            own_continuing_node.as_ref(),
                                            self.pool_last_probe_ts(&cur_pool.id),
                                            eff_recovery_wait_ms,
                                            false,
                                            Some(&self.account_caps),
                                        )
                                        .0
                                    } else {
                                        Vec::new()
                                    };
                                    let pinned_quality = self.quality.snapshot(&home_node_key);
                                    let escape_peers: Vec<&AdmittedCandidate<'_>> =
                                        if quality_stats::quality_escape_reason(
                                            pinned_quality.as_ref(),
                                            cur_pool,
                                        )
                                        .is_some()
                                        {
                                            live_admitted
                                                .iter()
                                                .filter(|p| {
                                                    p.node_key != home_node_key
                                                        && !spill_exclude.contains(&p.node_key)
                                                        && !p.is_probe_one
                                                        && !p.is_ban_probe
                                                        && priority_group_key(p) <= home_group
                                                        && quality_stats::is_better_escape_peer(
                                                            esc.reason,
                                                            pinned_quality.as_ref(),
                                                            self.quality
                                                                .snapshot(&p.node_key)
                                                                .as_ref(),
                                                            cur_pool,
                                                        )
                                                })
                                                .collect()
                                        } else {
                                            Vec::new()
                                        };
                                    if !escape_peers.is_empty() {
                                        let mut peer_explain = explain.clone();
                                        peer_explain.note(
                                            AffinityWhy::SessionNodeUnavailable,
                                            &home_node_key,
                                        );
                                        let ranked_peers = tier_rank::rank_candidates_with_context(
                                            cur_pool,
                                            &escape_peers,
                                            &self.swrr_states,
                                            machine_home_node_key.as_ref(),
                                            &occupancy,
                                            false,
                                            Some(&mut peer_explain),
                                        );
                                        for peer in ranked_peers {
                                            if !dry_run
                                                && remaining_deadline_ms(req_deadline) == Some(0)
                                            {
                                                return Err(ScheduleError::PoolExhausted {
                                                    retry_after_sec: None,
                                                    explain: Box::new(peer_explain),
                                                });
                                            }
                                            if !probe_budget.can_probe_preserving_fallback(
                                                &peer.node_key,
                                                &home_node_key,
                                            ) {
                                                break;
                                            }
                                            if let Some(slot) = self.try_reserve_candidate(
                                                &mut probe_budget,
                                                &mut peer_explain,
                                                snap,
                                                cur_pool,
                                                peer,
                                                req,
                                                &s_key,
                                                preserve_machine_home,
                                                preserve_machine_home,
                                                false,
                                                dry_run,
                                                escape_now,
                                            ) {
                                                if !dry_run {
                                                    self.release_l1_for_switch(
                                                        &s_key,
                                                        &home_node_key,
                                                        stick.generation,
                                                        escape_now,
                                                    );
                                                    if !s_key.session_id.is_empty()
                                                        && cur_pool.sticky_escape_cooldown_ms > 0
                                                    {
                                                        self.session_escape_cooldowns.insert(
                                                            s_key.clone(),
                                                            escape_now.saturating_add(
                                                                cur_pool.sticky_escape_cooldown_ms,
                                                            ),
                                                        );
                                                    }
                                                    tracing::info!(
                                                        request_id = %req.request_id,
                                                        node_key = %esc.node,
                                                        reason = esc.reason.as_str(),
                                                        error_rate = esc.error_rate,
                                                        ttft_ms = ?esc.ttft_ms,
                                                        "sticky escape: released L1 session stick, switching slot"
                                                    );
                                                    tier_rank::commit_swrr_pick(
                                                        cur_pool,
                                                        peer,
                                                        &live_admitted,
                                                        &self.swrr_states,
                                                    );
                                                }
                                                if let Some(sw) = pending_switch {
                                                    peer_explain.slot_switch = Some(sw);
                                                }
                                                peer_explain.sticky_escape = Some(esc);
                                                peer_explain.set_affinity(
                                                    AffinityWhy::SessionSpillBusy,
                                                    &peer.node_key,
                                                );
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    peer.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    borrow_session_pin,
                                                    &mut gate_guard,
                                                    gate_wait_ms,
                                                    peer_explain,
                                                    dry_run,
                                                    t_total,
                                                    event_kind,
                                                ));
                                            }
                                        }
                                    }
                                    // Escape peers raced full or unavailable during buffer wait:
                                    // keep L1 stick intact and fall through to normal sticky path.
                                }
                                if !dry_run && remaining_deadline_ms(req_deadline) == Some(0) {
                                    return Err(ScheduleError::PoolExhausted {
                                        retry_after_sec: None,
                                        explain: Box::new(explain),
                                    });
                                }
                                if let Some(slot) = self.try_reserve_candidate(
                                    &mut probe_budget,
                                    &mut explain,
                                    snap,
                                    cur_pool,
                                    cand,
                                    req,
                                    &s_key,
                                    stick.stood_in,
                                    true,
                                    true,
                                    dry_run,
                                    stage1_now,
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
                                    return Ok(self.finalize_reserved_slot(
                                        slot,
                                        cand.node_cfg,
                                        snap,
                                        cur_pool,
                                        req,
                                        false,
                                        &mut gate_guard,
                                        gate_wait_ms,
                                        explain,
                                        dry_run,
                                        t_total,
                                        event_kind,
                                    ));
                                }

                                // Scenario C: bound node busy by other sessions
                                let wait_ms = if req.no_queue {
                                    0
                                } else {
                                    cur_pool.session_busy_wait_ms
                                };
                                match cur_pool.session_overflow_policy {
                                    SessionOverflowPolicy::SpillImmediately => {
                                        skip_machine_stage = true;
                                        preserve_machine_home = true;
                                        borrow_session_pin = true;
                                        spill_exclude.push(cand.node_key.clone());
                                        explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                    }
                                    SessionOverflowPolicy::WaitThenSpill => {
                                        if wait_ms > 0 && !dry_run {
                                            if let Some(slot) = self
                                                .wait_single_node_queue(
                                                    cur_pool,
                                                    &cand.node_key,
                                                    req,
                                                    &s_key,
                                                    continuing_node.clone(),
                                                    own_continuing_node.clone(),
                                                    true,
                                                    wait_ms,
                                                    req_deadline,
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
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    cand.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    false,
                                                    &mut gate_guard,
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
                                        borrow_session_pin = true;
                                        spill_exclude.push(cand.node_key.clone());
                                        explain.note(AffinityWhy::SessionSpillBusy, &cand.node_key);
                                    }
                                    SessionOverflowPolicy::Strict => {
                                        if wait_ms > 0 && !dry_run {
                                            if let Some(slot) = self
                                                .wait_single_node_queue(
                                                    cur_pool,
                                                    &cand.node_key,
                                                    req,
                                                    &s_key,
                                                    continuing_node.clone(),
                                                    own_continuing_node.clone(),
                                                    true,
                                                    wait_ms,
                                                    req_deadline,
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
                                                return Ok(self.finalize_reserved_slot(
                                                    slot,
                                                    cand.node_cfg,
                                                    snap,
                                                    cur_pool,
                                                    req,
                                                    false,
                                                    &mut gate_guard,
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

                                // Reuse remembered stand-in node across consecutive transient busy turns
                                // while preserving `pinned_node` so the session returns home once free.
                                if borrow_session_pin {
                                    if let Some(stand_cand) = stick
                                        .stand_in_node
                                        .as_ref()
                                        .filter(|sn| **sn != cand.node_key)
                                        .and_then(|sn| admitted.iter().find(|c| c.node_key == *sn))
                                    {
                                        if let Some(slot) = self.try_reserve_candidate(
                                            &mut probe_budget,
                                            &mut explain,
                                            snap,
                                            cur_pool,
                                            stand_cand,
                                            req,
                                            &s_key,
                                            true,
                                            true,
                                            true,
                                            dry_run,
                                            now,
                                        ) {
                                            explain.set_affinity(
                                                AffinityWhy::SessionStandInHit,
                                                &stand_cand.node_key,
                                            );
                                            if !dry_run {
                                                tier_rank::compensate_swrr_for_sticky(
                                                    cur_pool,
                                                    stand_cand,
                                                    &admitted,
                                                    &self.swrr_states,
                                                );
                                            }
                                            return Ok(self.finalize_reserved_slot(
                                                slot,
                                                stand_cand.node_cfg,
                                                snap,
                                                cur_pool,
                                                req,
                                                true,
                                                &mut gate_guard,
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
                        } else {
                            let pinned_hard_unavailable = affinity::is_pool_node_hard_unavailable(
                                snap,
                                cur_pool,
                                &stick.pinned_node,
                                &self.nodes,
                                now,
                            );
                            explain.note(AffinityWhy::SessionNodeUnavailable, &stick.pinned_node);

                            if pinned_hard_unavailable {
                                if !dry_run {
                                    self.unbind_session_stick_preserving_prior(
                                        &s_key,
                                        &stick.pinned_node,
                                    );
                                }
                            } else {
                                skip_machine_stage = true;
                                preserve_machine_home = true;
                                borrow_session_pin = borrow_session_pin
                                    || (req.keep_pin_on_model_gate
                                        && pinned_node_model_gated(
                                            req,
                                            &explain,
                                            &stick.pinned_node,
                                        ));

                                if let Some(cand) = stick
                                    .stand_in_node
                                    .as_ref()
                                    .and_then(|sn| admitted.iter().find(|c| c.node_key == *sn))
                                {
                                    if let Some(slot) = self.try_reserve_candidate(
                                        &mut probe_budget,
                                        &mut explain,
                                        snap,
                                        cur_pool,
                                        cand,
                                        req,
                                        &s_key,
                                        true,
                                        true,
                                        true,
                                        dry_run,
                                        now,
                                    ) {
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
                                        return Ok(self.finalize_reserved_slot(
                                            slot,
                                            cand.node_cfg,
                                            snap,
                                            cur_pool,
                                            req,
                                            borrow_session_pin,
                                            &mut gate_guard,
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
                    } else if let Some(parent_sid) =
                        req.parent_session_id.as_deref().filter(|s| !s.is_empty())
                    {
                        let p_key = ScopedSessionKey::for_api_key(
                            &cur_pool.id,
                            req.model_family,
                            &req.api_key_scope.api_key_id,
                            parent_sid,
                        );
                        let parent_node_key =
                            affinity::get_live_session_stick(&self.session_sticks, &p_key, now)
                                .map(|s| s.pinned_node)
                                .or_else(|| {
                                    self.leases.iter().find_map(|entry| {
                                        let lease = entry.value();
                                        (lease.session_key == p_key && lease.expires_at_ms > now)
                                            .then(|| lease.node_key.clone())
                                    })
                                });
                        if let Some(p_node_key) = parent_node_key {
                            if let Some(cand) = admitted.iter().find(|c| c.node_key == p_node_key) {
                                if let Some(slot) = self.try_reserve_candidate(
                                    &mut probe_budget,
                                    &mut explain,
                                    snap,
                                    cur_pool,
                                    cand,
                                    req,
                                    &s_key,
                                    false,
                                    true,
                                    true,
                                    dry_run,
                                    now,
                                ) {
                                    explain.set_affinity(
                                        AffinityWhy::SubagentFollowParent,
                                        &cand.node_key,
                                    );
                                    return Ok(self.finalize_reserved_slot(
                                        slot,
                                        cand.node_cfg,
                                        snap,
                                        cur_pool,
                                        req,
                                        false,
                                        &mut gate_guard,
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

                // Stage 2 (Intra-Tier L2 machine_id affinity — ONLY for `CacheFirst`!):
                // Never hijacks `Balanced` weight ratios, never overrides `Fill` weight packing,
                // and strictly respects priority tiers (cannot invert Tier 7 over Tier 9!).
                let mut machine_home_was_full = false;
                if !skip_machine_stage
                    && strategy == IntraTierStrategy::CacheFirst
                    && cur_pool.machine_sticky_enabled
                    && !req.is_ephemeral_probe
                {
                    if let Some(mid) = req.machine_id.as_deref().filter(|s| !s.is_empty()) {
                        let m_key = ScopedMachineKey::new(&cur_pool.id, req.model_family, mid);
                        if let Some(m_stick) =
                            affinity::get_live_machine_stick(&self.machine_sticks, &m_key, now)
                        {
                            explain.affinity.machine_home_node = Some(m_stick.home_node.clone());
                            machine_home_node_key = Some(m_stick.home_node.clone());
                            match admitted.iter().find(|c| c.node_key == m_stick.home_node) {
                                Some(home_cand) => {
                                    if home_cand.waitable_seats
                                        || !home_cand.metrics.has_free_slot()
                                    {
                                        machine_home_was_full = true;
                                        preserve_machine_home = true;
                                        spill_exclude.push(home_cand.node_key.clone());
                                        explain.note(
                                            AffinityWhy::MachineHomeCapacitySpill,
                                            &home_cand.node_key,
                                        );
                                    }
                                }
                                None => {
                                    let excluded_for_seats =
                                        explain.excluded[pool_excluded_start..].iter().any(|e| {
                                            e.node == m_stick.home_node
                                                && matches!(
                                                    e.reason,
                                                    ExcludeReason::CapacityFull
                                                        | ExcludeReason::RpmExceeded
                                                )
                                        });
                                    if excluded_for_seats {
                                        machine_home_was_full = true;
                                        preserve_machine_home = true;
                                        explain.note(
                                            AffinityWhy::MachineHomeCapacitySpill,
                                            &m_stick.home_node,
                                        );
                                    } else {
                                        explain.note(
                                            AffinityWhy::MachineHomeUnavailable,
                                            &m_stick.home_node,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                // Stage 3: Global restricted_band sink + strict role + strict priority tier DESC + intra-tier strategy
                let eligible: Vec<&AdmittedCandidate<'_>> = admitted
                    .iter()
                    .filter(|c| !spill_exclude.contains(&c.node_key))
                    .collect();
                // R6: a new session (no L1 hit, not Continuing) starts on the slot with the most
                // quota headroom inside its tier/band group. `continuing_node` already covers the
                // request's own L1 stick and its parent's stick.
                let is_new_session =
                    continuing_node.is_none() && req.continuing_node_keys.is_empty();
                let ranked = tier_rank::rank_candidates_with_context(
                    cur_pool,
                    &eligible,
                    &self.swrr_states,
                    machine_home_node_key.as_ref(),
                    &occupancy,
                    is_new_session,
                    Some(&mut explain),
                );

                // Tier-preserving two-pass reservation:
                // Within each contiguous `(restricted_band, member_role, effective_weight_tier)` group
                // (highest priority tier first):
                // - Pass 1 (`allow_lru_evict = false`): strictly prefer genuinely free execution seats.
                // - Pass 2 (`allow_lru_evict = true`): when every peer in this tier has all seats held
                //   by idle sticky sessions, evict this tier's LRU idle held seat BEFORE spilling to
                //   a lower priority tier (preserving strict priority tiers).
                let mut tier_start = 0usize;
                while tier_start < ranked.len() {
                    let first = ranked[tier_start];
                    let group_key = (
                        first.restricted_band,
                        first.member_role,
                        first.effective_weight_tier,
                    );
                    let mut tier_end = tier_start + 1;
                    while tier_end < ranked.len() {
                        let c = ranked[tier_end];
                        if (c.restricted_band, c.member_role, c.effective_weight_tier) != group_key
                        {
                            break;
                        }
                        tier_end += 1;
                    }
                    let tier_slice = &ranked[tier_start..tier_end];
                    tier_start = tier_end;

                    for allow_lru_evict in [false, true] {
                        for cand in tier_slice {
                            let is_machine_home_hit = machine_home_node_key
                                .as_ref()
                                .is_some_and(|hk| *hk == cand.node_key)
                                && cand.restricted_band == 0;
                            let stood_in = if is_machine_home_hit {
                                false
                            } else {
                                preserve_machine_home || machine_home_was_full
                            };
                            let preserve = if is_machine_home_hit {
                                is_downgraded
                            } else {
                                preserve_machine_home || machine_home_was_full
                            };

                            if let Some(slot) = self.try_reserve_candidate(
                                &mut probe_budget,
                                &mut explain,
                                snap,
                                cur_pool,
                                cand,
                                req,
                                &s_key,
                                stood_in,
                                preserve,
                                allow_lru_evict,
                                dry_run,
                                now,
                            ) {
                                let keep_pin = borrow_session_pin
                                    || (slot.stood_in && !req.session_affinity_first);
                                let why = if cand.is_probe_one {
                                    AffinityWhy::ProbeOne
                                } else if is_machine_home_hit {
                                    AffinityWhy::MachineHomeHit
                                } else if machine_home_was_full {
                                    AffinityWhy::MachineHomeCapacitySpill
                                } else if !spill_exclude.is_empty() {
                                    AffinityWhy::SessionSpillBusy
                                } else if strategy == IntraTierStrategy::CacheFirst
                                    && !occupancy.is_empty()
                                    && !occupancy.is_occupied(&cand.node_key)
                                    && ranked.iter().any(|peer| {
                                        peer.restricted_band == cand.restricted_band
                                            && peer.member_role == cand.member_role
                                            && peer.effective_weight_tier
                                                == cand.effective_weight_tier
                                            && occupancy.is_occupied(&peer.node_key)
                                    })
                                {
                                    AffinityWhy::UnboundIdleFirst
                                } else {
                                    AffinityWhy::TierRanked
                                };
                                explain.set_affinity(why, &cand.node_key);
                                if !dry_run {
                                    if is_machine_home_hit {
                                        tier_rank::compensate_swrr_for_sticky(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    } else {
                                        tier_rank::commit_swrr_pick(
                                            cur_pool,
                                            cand,
                                            &admitted,
                                            &self.swrr_states,
                                        );
                                    }
                                }
                                return Ok(self.finalize_reserved_slot(
                                    slot,
                                    cand.node_cfg,
                                    snap,
                                    cur_pool,
                                    req,
                                    keep_pin,
                                    &mut gate_guard,
                                    gate_wait_ms,
                                    explain,
                                    dry_run,
                                    t_total,
                                    event_kind,
                                ));
                            } else if !allow_lru_evict && is_machine_home_hit {
                                // Home node raced full right at CAS -> spill immediately with zero wait!
                                machine_home_was_full = true;
                                preserve_machine_home = true;
                                explain.note(AffinityWhy::MachineHomeCapacitySpill, &cand.node_key);
                            }
                        }
                    }
                }

                // A running request can finish before any excluded peer's reset.
                // Remember this across fallback pools without changing queue eligibility.
                waiting_on_in_flight |= admitted.iter().any(|c| {
                    c.waitable_seats
                        && !c.is_probe_one
                        && !c.is_ban_probe
                        && c.metrics.concurrency_saturated()
                        && c.metrics.idle_copy().has_free_slot()
                });

                // Record dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue eligibility for Pass 2
                // AFTER scanning all authorized fallback pools non-blockingly!
                if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                    let has_seat_waitable = admitted
                        .iter()
                        .any(|c| c.waitable_seats || !c.metrics.has_free_slot());
                    let rec_wait_ms = pool_earliest_until
                        .filter(|&u| u > now && u <= now.saturating_add(cur_pool.recovery_wait_ms))
                        .map(|u| {
                            u.saturating_sub(now)
                                .saturating_add(250)
                                .min(cur_pool.recovery_wait_ms)
                        })
                        .unwrap_or(0);
                    let wait_ms = if has_seat_waitable {
                        cur_pool.queue_wait_ms.max(rec_wait_ms)
                    } else {
                        rec_wait_ms
                    };
                    if wait_ms > 0 {
                        for m in &cur_pool.members {
                            if m.enabled {
                                self.schedule_node_wakeup_if_needed(&m.node_key, now);
                            }
                        }
                        waitable_pools.push(WaitablePoolPlan {
                            pool: cur_pool.clone(),
                            s_key,
                            continuing_node,
                            own_continuing_node,
                            preserve_machine_home,
                            machine_home_key: machine_home_node_key,
                            borrow_session_pin,
                            wait_ms,
                            queue_kind: if has_seat_waitable {
                                QueueKind::Capacity
                            } else {
                                QueueKind::Recovery
                            },
                        });
                    }
                }
            } else if !dry_run && !req.no_queue && cur_pool.queue_wait_ms > 0 {
                // `admitted` is empty (e.g. all nodes in short 429/529/quota cooldown <= recovery_wait_ms)!
                // Check if either `pool_earliest_until` OR clearing `transient_tried_nodes` yields a recovery window.
                let mut eff_earliest = pool_earliest_until;
                let mut seat_waitable_after_reset = false;
                if eff_earliest.is_none() && !req.transient_tried_nodes.is_empty() {
                    let mut probe_req = req.clone();
                    probe_req.transient_tried_nodes.clear();
                    let (re_adm, _, re_until) =
                        admission::filter_members_detailed_with_recovery_window(
                            snap,
                            cur_pool,
                            &probe_req,
                            &self.nodes,
                            Some(&self.daily_ledger),
                            now,
                            continuing_node.as_ref(),
                            own_continuing_node.as_ref(),
                            self.pool_last_probe_ts(&cur_pool.id),
                            cur_pool.recovery_wait_ms,
                            false,
                            Some(&self.account_caps),
                        );
                    if re_adm
                        .iter()
                        .any(|c| c.waitable_seats || !c.metrics.has_free_slot())
                    {
                        seat_waitable_after_reset = true;
                        eff_earliest = Some(now.saturating_add(cur_pool.queue_wait_ms));
                    } else {
                        eff_earliest = re_until;
                    }
                    if let Some(u) = eff_earliest.filter(|&t| t > now) {
                        earliest_restricted_until_ms = Some(match earliest_restricted_until_ms {
                            Some(prev) => prev.min(u),
                            None => u,
                        });
                    }
                }
                let rec_wait_ms = eff_earliest
                    .filter(|&u| u > now && u <= now.saturating_add(cur_pool.recovery_wait_ms))
                    .map(|u| {
                        u.saturating_sub(now)
                            .saturating_add(250)
                            .min(cur_pool.recovery_wait_ms)
                    })
                    .unwrap_or(0);
                if rec_wait_ms > 0 {
                    for m in &cur_pool.members {
                        if m.enabled {
                            self.schedule_node_wakeup_if_needed(&m.node_key, now);
                        }
                    }
                    waitable_pools.push(WaitablePoolPlan {
                        pool: cur_pool.clone(),
                        s_key,
                        continuing_node,
                        own_continuing_node,
                        preserve_machine_home: is_downgraded
                            || session_gate_overflow_node.is_some(),
                        machine_home_key: None,
                        borrow_session_pin: session_gate_overflow_node.is_some(),
                        wait_ms: rec_wait_ms,
                        queue_kind: if seat_waitable_after_reset {
                            QueueKind::Capacity
                        } else {
                            QueueKind::Recovery
                        },
                    });
                }
            }

            // Stage 4: Pool-level ordered fallback chain (max depth 3, cycle-safe, auth + prompt guard)
            let mut advanced_fallback = false;
            if let Some(next_id) = cur_pool.fallback_pool_id.as_ref() {
                if !is_downgraded && visited_pools.len() < 3 && !visited_pools.contains(next_id) {
                    if let Ok(next_pool) = snap.resolve_authorized_pool(next_id, &req.api_key_scope)
                    {
                        if snap.fallback_prompt_allowed(cur_pool, next_pool) {
                            explain.record_fallback(&next_pool.id);
                            cur_pool = next_pool;
                            advanced_fallback = true;
                        } else {
                            explain.excluded.push(scheduler_proto::ExcludedEntry {
                                pool_id: next_pool.id.clone(),
                                node: CompactString::from(format!("pool:{}", next_pool.id)),
                                reason: scheduler_proto::ExcludeReason::CrossPromptFallbackBlocked,
                                detail: "cross-prompt fallback disabled".to_owned(),
                                transient_ban: None,
                            });
                        }
                    }
                }
            }
            if advanced_fallback {
                continue;
            }

            if probe_budget.exhausted {
                tracing::info!(
                    request_id = %req.request_id,
                    probed = probe_budget.used(),
                    limit = SELECTION_PROBE_LIMIT,
                    "selection probe budget exhausted; remaining candidates count as none this round"
                );
            }

            // Pass 2: All pools in the chain scanned non-blockingly with 0 free slots ->
            // enter joint dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue wait!
            if !waitable_pools.is_empty() {
                let (queue_kind, won) = self
                    .wait_joint_pool_queues(
                        &waitable_pools,
                        req,
                        &explain,
                        is_slot_switch,
                        req_deadline,
                    )
                    .await?;
                explain.queue_kind = Some(queue_kind);
                if let Some((won_idx, slot)) = won {
                    if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        self.rollback_reserved_slot(&slot);
                    } else {
                        let won = &waitable_pools[won_idx];
                        let keep_pin = won.borrow_session_pin
                            || (slot.stood_in && !req.session_affinity_first);
                        explain.resolved_pool_id = won.pool.id.clone();
                        explain.set_affinity(AffinityWhy::PoolFullQueueWake, &slot.node_key);
                        let latest_snap = self.config.load();
                        let target_pool = latest_snap.get_pool(&won.pool.id).unwrap_or(&won.pool);
                        let node_cfg = latest_snap
                            .get_node(&slot.node_key)
                            .or_else(|| snap.get_node(&slot.node_key));
                        if let Some(ncfg) = node_cfg {
                            return Ok(self.finalize_reserved_slot(
                                slot,
                                ncfg,
                                &latest_snap,
                                target_pool,
                                req,
                                keep_pin,
                                &mut gate_guard,
                                gate_wait_ms,
                                explain,
                                false,
                                t_total,
                                event_kind,
                            ));
                        } else {
                            self.rollback_reserved_slot(&slot);
                        }
                    }
                }
            }

            explain.concurrency_only_exhausted = req.no_queue
                && !probe_budget.exhausted
                && explain.excluded.is_empty()
                && !admitted.is_empty()
                && admitted.iter().all(|candidate| {
                    // Saturation split: pure concurrency saturation now reports
                    // `ConcurrencyFull` (was the collapsed `SeatsFull` before the split),
                    // so accept exactly that single reason.
                    !candidate.is_probe_one
                        && !candidate.is_ban_probe
                        && candidate.restrict_reasons.as_slice()
                            == [scheduler_proto::RestrictReason::ConcurrencyFull]
                        && candidate.metrics.concurrency_saturated()
                        && candidate.metrics.idle_copy().has_free_slot()
                });
            explain.decide_us = t_total.elapsed().as_micros() as u64;
            let retry_after_sec = compute_dynamic_retry_after(
                earliest_restricted_until_ms.filter(|_| !waiting_on_in_flight),
                self.now_ms(),
            );
            return Err(ScheduleError::PoolExhausted {
                retry_after_sec,
                explain: Box::new(explain),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_reserve_candidate(
        &self,
        budget: &mut SelectionProbeBudget,
        explain: &mut DecisionExplain,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        cand: &AdmittedCandidate<'_>,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        allow_lru_evict: bool,
        dry_run: bool,
        now: u64,
    ) -> Option<ReservedSlot> {
        let admitted = budget.admit(&cand.node_key);
        explain.probe_budget_used = budget.used() as u32;
        if !admitted {
            return None;
        }
        let rt = cand
            .node_rt
            .clone()
            .unwrap_or_else(|| self.get_or_ensure_node_state(&cand.node_key));
        let member = pool
            .members
            .iter()
            .find(|m| m.node_key == cand.node_key)
            .cloned()
            .unwrap_or(PoolMemberConfig {
                node_key: cand.node_key.clone(),
                node_type: cand.node_type,
                node_id: cand.node_id.clone(),
                enabled: true,
                member_role: cand.member_role,
                weight_tier_override: Some(cand.effective_weight_tier),
                sub_weight_override: Some(cand.sub_weight),
                prompt_mask_override: None,
                member_order: cand.member_order,
            });
        self.try_reserve_slot(
            snap,
            pool,
            &member,
            cand.node_cfg,
            &rt,
            req,
            session_key,
            stood_in,
            preserve_machine_home,
            cand.continuing,
            cand.continuing_known_session,
            cand.continuing_own_session,
            cand.is_probe_one,
            allow_lru_evict,
            dry_run,
            Some(&mut *explain),
            now,
        )
    }

    /// Atomic CAS fast-path + live cold gate verification + atomic daily session gate reservation.
    /// NEVER nests `NodeMutable` with `DailySessionLedger`, `PoolAdmissionQueue`, or `SessionGate`.
    #[allow(clippy::too_many_arguments)]
    fn try_reserve_slot(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        member: &PoolMemberConfig,
        node: &BackendNodeConfig,
        rt: &NodeRuntimeState,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        stood_in: bool,
        preserve_machine_home: bool,
        continuing: bool,
        continuing_known_session: bool,
        continuing_own_session: bool,
        is_probe_one: bool,
        allow_lru_evict: bool,
        dry_run: bool,
        explain: Option<&mut DecisionExplain>,
        now: u64,
    ) -> Option<ReservedSlot> {
        let is_admin_pin =
            req.is_admin_diagnostic && req.pin_node_key.as_deref().is_some_and(|k| !k.is_empty());
        let cap = &node.capacity;

        // 1. Lock-free single-word CAS reservation on `AtomicNodeFast::packed_cap` (zero lock if full/busy!).
        let mut cas_guard = if !dry_run {
            if !rt
                .fast
                .try_inc_inflight_cas(cap.max_concurrency, is_admin_pin)
            {
                return None;
            }
            let mut guard = InflightCasGuard::new(rt);
            // 1b. Optional account-level cap: one atomic check-and-increment on the shared
            // account counter, taken BEFORE `NodeMutable` (never nested). A node that loses this
            // race is refused exactly like a node that raced full on its own CAS: the guard
            // drops the node reservation on the way out. Admin pins bypass it like they bypass
            // the per-node cap.
            if !is_admin_pin {
                let account_cap = snap.raw.codex_quota.account_max_concurrency;
                if let Some(key) = AccountConcurrency::shared_key(node).filter(|_| account_cap > 0)
                {
                    if !self.account_caps.try_acquire(&key, account_cap) {
                        if let Some(ex) = explain {
                            ex.excluded.push(ExcludedEntry {
                                pool_id: pool.id.clone(),
                                node: node.node_key.clone(),
                                reason: ExcludeReason::CapacityFull,
                                detail: format!(
                                    "account_concurrency={}/{}",
                                    self.account_caps.in_flight(&key),
                                    account_cap
                                ),
                                transient_ban: None,
                            });
                        }
                        return None;
                    }
                    guard = guard.with_account(&self.account_caps, key);
                }
            }
            Some(guard)
        } else {
            None
        };

        let parent_key = req
            .parent_session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|pid| {
                ScopedSessionKey::for_api_key(
                    &pool.id,
                    req.model_family,
                    &req.api_key_scope.api_key_id,
                    pid,
                )
            });

        // Claim the pool-level probeOne throttle slot BEFORE taking `NodeMutable` (zero nested
        // locks). Automatically rolls back via `Drop` if node/daily reservation fails below.
        let mut pool_probe_claim = if is_probe_one && !dry_run {
            Some(self.try_claim_pool_probe_slot(&pool.id, now)?)
        } else {
            None
        };

        let effective_weight_tier =
            admission::resolve_live_effective_weight_tier(member, node, Some(rt), now);
        let sub_weight = member
            .sub_weight_override
            .unwrap_or(node.sub_weight)
            .clamp(1, 1000);

        let (lease_id, daily_check_info) = {
            let mut st = rt.inner.lock();

            let effective_plan_tier: Option<CompactString> = if st.plan_tier_live_authoritative {
                st.plan_tier_override.clone()
            } else {
                node.plan_tier.clone()
            };
            let effective_override = if st.quota_override_live_authoritative {
                st.quota_override_live.clone()
            } else {
                node.quota_override.clone()
            };

            // Live gate re-check atomically inside `NodeMutable` lock (covers queued wakeups & races!)
            let group_keys = admission::applicable_gemini_group_keys(
                req.model_group.as_deref(),
                req.quota_group.as_deref(),
            );
            if !is_admin_pin {
                if is_probe_one {
                    let strict_no_probe = node.node_type == NodeType::GeminiEnv
                        && ((st.node_cooldown_until_ms > now
                            && st.node_cooldown_reason.as_deref() == Some("quota_exhausted"))
                            || admission::active_model_cooldown(
                                &st,
                                &req.model,
                                req.model_group.as_deref(),
                                req.quota_group.as_deref(),
                                now,
                            )
                            .is_some_and(|a| a.has_quota_exhausted)
                            || group_keys.iter().any(|&g| {
                                st.model_group_cooldowns.get(g).is_some_and(|mc| {
                                    mc.until_ms > now && mc.reason.as_str() == "quota_exhausted"
                                })
                            }));
                    if strict_no_probe
                        || admission::codex_probe_blocked(
                            node,
                            Some(&st),
                            &st.snapshot_metrics_at(cap, now),
                            &snap.raw.codex_quota,
                            continuing_own_session,
                            now,
                        )
                        || (st.node_cooldown_until_ms > now
                            && st.node_cooldown_reason.as_deref() == Some("auth_error"))
                        || st.probe_in_flight
                        || (st.last_probe_at_ms > 0
                            && now.saturating_sub(st.last_probe_at_ms)
                                < admission::PROBE_ONE_MIN_INTERVAL_MS)
                        || st.permanent_unschedulable
                        || !st.effective_schedulable()
                        || !st.active_hours_ok
                        || !st.proxy_ready
                        || !st.effective_crag_license_ok()
                        || st.transient_ban_blocks_dispatch(now)
                        || (st.host_memory_pressure && !continuing)
                        || (st.new_sessions_blocked && !continuing_known_session)
                    {
                        return None;
                    }
                } else {
                    let (cls, _) = admission::classify_node_with_state(
                        snap,
                        pool,
                        member,
                        node,
                        Some(&st),
                        Some(req),
                        continuing,
                        continuing_known_session,
                        continuing_own_session,
                        None, // Daily ledger verified right after releasing `st` lock (no nesting!)
                        Some(&self.account_caps),
                        now,
                    );
                    if !cls.dispatchable_now {
                        return None;
                    }
                }
            } else if node.node_type != NodeType::GeminiEnv
                && !is_probe_one
                && (st.node_cooldown_until_ms > now
                    || st.transient_ban_blocks_dispatch(now)
                    || admission::active_model_cooldown(
                        &st,
                        &req.model,
                        req.model_group.as_deref(),
                        req.quota_group.as_deref(),
                        now,
                    )
                    .is_some())
            {
                return None;
            }

            // Concurrency & kernel-saturation limit (SSOT: `node.capacity` already resolves
            // inherited tier defaults vs. per-slot overrides, matching `admission` / `live_snapshot`).
            let eff_max_concurrency = st.effective_max_concurrency(cap);
            // A wrap kernel that reports `ready_slots == 0` has every resident process slot
            // taken: a NEW session would be refused by the kernel itself with its local
            // no-capacity 503. A session already resident on it (own sticky session continuing)
            // still gets served by its own live process.
            let kernel_slots_full =
                !is_admin_pin && !continuing_own_session && now < st.kernel_full_until_ms();
            if (!is_admin_pin && st.kernel_busy)
                || kernel_slots_full
                || eff_max_concurrency == 0
                || st.effective_in_flight() >= eff_max_concurrency
            {
                return None;
            }

            // Non-ephemeral session, held-seat, primary-session, subagent, and RPM checks
            if !req.is_ephemeral_probe {
                if !dry_run && st.prune_expired_held_seats(now) {
                    st.sync_fast(&rt.fast);
                }

                let mut need_evict_any = false;
                if cap.max_sessions > 0 {
                    let already_active = st.active_sessions.contains_key(session_key);
                    if !already_active && (st.active_sessions.len() as u32) >= cap.max_sessions {
                        return None;
                    }
                    let has_own_seat = st.has_seat_for(session_key, now)
                        || parent_key
                            .as_ref()
                            .is_some_and(|pk| st.has_seat_for(pk, now));
                    if !has_own_seat && st.occupied_seat_count_at(now) >= cap.max_sessions {
                        if !allow_lru_evict || !st.has_evictable_idle_held_seat(now, false) {
                            return None;
                        }
                        need_evict_any = true;
                    }
                }

                let mut need_evict_primary = false;
                if parent_key.is_none() {
                    if let Some(max_primary) = cap.max_primary_sessions {
                        let already_active = st.active_primary_sessions.contains_key(session_key);
                        if !already_active
                            && (st.active_primary_sessions.len() as u32) >= max_primary
                        {
                            return None;
                        }
                        let has_own_primary = already_active
                            || st
                                .held_seats
                                .get(session_key)
                                .is_some_and(|h| h.is_primary && h.held_until_ms > now);
                        if !has_own_primary && st.occupied_primary_seat_count_at(now) >= max_primary
                        {
                            if !allow_lru_evict || !st.has_evictable_idle_held_seat(now, true) {
                                return None;
                            }
                            need_evict_primary = true;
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

                // Perform LRU idle held-seat eviction only AFTER all admission checks (including RPM) passed.
                if !dry_run && need_evict_primary {
                    if let Some(max_primary) = cap.max_primary_sessions {
                        while st.occupied_primary_seat_count_at(now) >= max_primary {
                            st.evict_oldest_idle_held_seat(now, true)?;
                        }
                    }
                }
                if !dry_run && need_evict_any && cap.max_sessions > 0 {
                    while st.occupied_seat_count_at(now) >= cap.max_sessions {
                        st.evict_oldest_idle_held_seat(now, false)?;
                    }
                }
            }

            let daily_limit = if node.node_type == NodeType::CodexVm {
                snap.raw.codex_quota.daily_session_limit
            } else {
                DailySessionLedger::resolve_limit(
                    snap.raw.anthropic_quota.as_ref(),
                    node,
                    effective_plan_tier.as_deref(),
                    effective_override.as_ref(),
                )
            };
            let node_daily_used = st.daily_sessions_used;

            let lease_id = if dry_run {
                CompactString::const_new("dry_run")
            } else {
                let id = self.next_lease_id();
                st.in_flight = st.in_flight.saturating_add(1);
                st.live_leases.insert(id.clone());
                if is_probe_one {
                    st.probe_in_flight = true;
                    st.last_probe_at_ms = now.max(1);
                }
                // Q1 = B: claim the single half-open probe atomically with the reservation.
                st.note_reserved_for_transient_ban(&id, now);
                if !req.is_ephemeral_probe {
                    *st.active_sessions.entry(session_key.clone()).or_insert(0) += 1;
                    if let Some(mid) = req.machine_id.as_deref().filter(|s| !s.is_empty()) {
                        st.active_session_machines
                            .insert(session_key.clone(), CompactString::from(mid));
                    }
                    if let Some(pk) = parent_key.as_ref() {
                        *st.active_subagents.entry(pk.clone()).or_insert(0) += 1;
                    } else {
                        *st.active_primary_sessions
                            .entry(session_key.clone())
                            .or_insert(0) += 1;
                    }
                    st.rpm_ring.push_back(now);
                }
                st.sync_fast(&rt.fast);
                id
            };
            (lease_id, (daily_limit, node_daily_used))
        }; // `NodeMutable` lock released!

        // Disarm the raw CAS guard now that `st` and `rt.fast` are in lockstep;
        // if daily ledger fails below, we roll back BOTH `st` and `rt.fast` cleanly.
        // The account-level reservation moves onto the slot, so every later rollback path
        // releases it together with the node slot.
        let reserved_account_key = cas_guard
            .as_ref()
            .and_then(InflightCasGuard::account_key)
            .cloned();
        if let Some(mut g) = cas_guard.take() {
            g.disarm();
        }

        // 2. Atomic daily session creation gate check/reservation (outside `NodeMutable` lock!)
        let (daily_limit, node_daily_used) = daily_check_info;
        let mut reserved_daily_account: Option<CompactString> = None;
        if daily_limit > 0 {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|p| p.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            let acc_key = DailySessionLedger::account_key(node);
            let is_summary_fork =
                req.is_ephemeral_probe && req.session_id_source.as_deref() == Some("summary_fork");
            let exempt = is_admin_pin
                || continuing_own_session
                || is_summary_fork
                || (node.node_type == NodeType::CodexVm && req.is_ephemeral_probe);
            let daily_sid = DailySessionLedger::session_key(
                node.node_type,
                &req.api_key_scope.api_key_id,
                &req.session_id,
            );
            let ok = if dry_run || !DailySessionLedger::countable(node.node_type, req) {
                self.daily_ledger.is_available(
                    &acc_key,
                    daily_limit,
                    node_daily_used,
                    Some(daily_sid.as_str()),
                    exempt,
                    tz,
                    now,
                )
            } else {
                let res = self.daily_ledger.try_reserve(
                    &acc_key,
                    daily_limit,
                    node_daily_used,
                    &lease_id,
                    &daily_sid,
                    exempt,
                    tz,
                    now,
                );
                if res && !exempt {
                    reserved_daily_account = Some(acc_key);
                }
                res
            };
            if !ok {
                if !dry_run {
                    self.rollback_node_slot_raw(
                        rt,
                        &lease_id,
                        session_key,
                        parent_key.as_ref(),
                        req.is_ephemeral_probe,
                        is_probe_one,
                        reserved_account_key.as_ref(),
                    );
                    Self::undo_ban_probe_claim(rt, &lease_id);
                }
                return None;
            }
        }

        if let Some(mut claim) = pool_probe_claim.take() {
            claim.disarm();
        }

        Some(ReservedSlot {
            lease_id,
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier,
            sub_weight,
            member_role: member.member_role,
            is_ephemeral_probe: req.is_ephemeral_probe,
            is_probe_one,
            stood_in,
            preserve_machine_home,
            session_key: session_key.clone(),
            parent_session_key: parent_key,
            daily_account_key: reserved_daily_account,
            account_key: reserved_account_key,
            reserved_at_ms: now,
        })
    }

    /// Releases the node slot of `lease_id`. `account_key` is the shared upstream account whose
    /// `AccountConcurrency` slot was reserved with it; it is released here, and only here,
    /// under the same `live_leases.remove` idempotency guard as the node counters, so no
    /// release path can double-decrement or miss it. The account counter is touched only after
    /// `NodeMutable` is dropped (lock order: account shard locks are never held under it).
    #[allow(clippy::too_many_arguments)]
    fn rollback_node_slot_raw(
        &self,
        rt: &NodeRuntimeState,
        lease_id: &LeaseId,
        session_key: &ScopedSessionKey,
        parent_session_key: Option<&ScopedSessionKey>,
        is_ephemeral_probe: bool,
        is_probe_one: bool,
        account_key: Option<&CompactString>,
    ) {
        let mut st = rt.inner.lock();
        let released = st.live_leases.remove(lease_id);
        if released {
            st.in_flight = st.in_flight.saturating_sub(1);
            rt.fast.dec_inflight();
        }
        st.committed_leases.remove(lease_id);
        if is_probe_one {
            st.probe_in_flight = false;
        }
        if !is_ephemeral_probe {
            if let Some(cnt) = st.active_sessions.get_mut(session_key) {
                if *cnt <= 1 {
                    st.active_sessions.remove(session_key);
                    st.active_session_machines.remove(session_key);
                } else {
                    *cnt -= 1;
                }
            }
            if let Some(pk) = parent_session_key {
                if let Some(cnt) = st.active_subagents.get_mut(pk) {
                    if *cnt <= 1 {
                        st.active_subagents.remove(pk);
                    } else {
                        *cnt -= 1;
                    }
                }
            } else if let Some(cnt) = st.active_primary_sessions.get_mut(session_key) {
                if *cnt <= 1 {
                    st.active_primary_sessions.remove(session_key);
                } else {
                    *cnt -= 1;
                }
            }
        }
        st.sync_fast(&rt.fast);
        drop(st);
        if released {
            if let Some(key) = account_key {
                self.account_caps.release(key);
            }
        }
    }

    /// A reservation that never became a dispatched lease must not consume the half-open probe
    /// turn (it would otherwise throttle the next probe by `BAN_PROBE_MIN_INTERVAL_MS`).
    fn undo_ban_probe_claim(rt: &NodeRuntimeState, lease_id: &LeaseId) {
        let mut st = rt.inner.lock();
        if st.ban_probe_lease.as_ref() == Some(lease_id) {
            st.ban_probe_lease = None;
            st.ban_last_probe_at_ms = 0;
        }
    }

    fn rollback_reserved_slot(&self, slot: &ReservedSlot) {
        if let Some(acc_key) = slot.daily_account_key.as_deref() {
            self.daily_ledger.rollback(acc_key, &slot.lease_id);
        }
        if let Some(rt) = self.nodes.get(&slot.node_key) {
            self.rollback_node_slot_raw(
                &rt,
                &slot.lease_id,
                &slot.session_key,
                slot.parent_session_key.as_ref(),
                slot.is_ephemeral_probe,
                slot.is_probe_one,
                slot.account_key.as_ref(),
            );
            Self::undo_ban_probe_claim(&rt, &slot.lease_id);
        } else if let Some(key) = slot.account_key.as_ref() {
            // Defensive: the node slot could not be rolled back without its runtime state, but
            // the account reservation is engine-global and must never be left behind.
            self.account_caps.release(key);
        }
        self.try_handoff_for_node(&slot.node_key);
    }

    /// Per-pool atomic wait for a single pinned node (`WaitThenSpill` / `Strict`).
    #[allow(clippy::too_many_arguments)]
    async fn wait_single_node_queue(
        &self,
        pool: &PoolConfig,
        node_key: &NodeKey,
        req: &AcquireRequest,
        session_key: &ScopedSessionKey,
        continuing_node: Option<NodeKey>,
        own_continuing_node: Option<NodeKey>,
        preserve_machine_home: bool,
        wait_ms: u64,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Option<ReservedSlot> {
        let bounded_wait_ms = match remaining_deadline_ms(req_deadline) {
            Some(0) => return None,
            Some(rem) => wait_ms.min(rem),
            None => wait_ms,
        };
        let queue = self.pool_queues.get_or_create(&pool.id);
        let ticket_id = self.pool_queues.alloc_ticket_id();
        let (tx, rx) = oneshot::channel();
        queue.waiters_count.fetch_add(1, Ordering::AcqRel);
        let now_enq = self.now_ms();
        {
            let mut inner = queue.inner.lock();
            inner.push_back(AdmissionTicket {
                ticket_id,
                priority: TicketPriority::Continuing,
                enqueued_at_ms: now_enq,
                claimed: None,
                req: Arc::new(req.clone()),
                session_key: session_key.clone(),
                continuing_node,
                own_continuing_node,
                only_node: Some(node_key.clone()),
                machine_home_key: None,
                preserve_machine_home,
                tx,
            });
        }
        let mut guard =
            AdmissionTicketGuard::new(queue, ticket_id, DepthCounter::None, rx, |slot| {
                self.rollback_reserved_slot(&slot);
            });

        // Close enqueue race: try handoff right after publishing ticket.
        self.try_handoff_for_node(node_key);

        match tokio::time::timeout(Duration::from_millis(bounded_wait_ms), &mut guard.rx).await {
            Ok(Ok(slot)) => {
                guard.mark_completed();
                Some(slot)
            }
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// Joint dual-mode (`SeatWaitable` + `RecoveryWaitable`) queue wait across all waitable pools
    /// in the fallback chain, with:
    /// - Automatic clearing of `transient_tried_nodes` (preserving hard `exclude_nodes`).
    /// - Shared `AtomicBool` claim guard so at most ONE pool can claim the request.
    /// - `<10ms` event-driven `CooldownWakeupHeap` wakeup when any node's 429/529/quota cooldown expires.
    ///
    /// Slot-switch tickets (R5) first take the pool's switch lane (capped by `sticky_max_waiting`);
    /// when that lane is full they fall back to the regular `queue_max` lane, so a switch is never
    /// rejected earlier than before. Either way a switch ticket waits the regular `plan.wait_ms`:
    /// it is looking for any servable node, not waiting for its old one, so the sticky wait
    /// (`sticky_wait_timeout_ms`) does not apply and it never hangs longer than a regular queue
    /// ticket would (decision 4).
    async fn wait_joint_pool_queues(
        &self,
        plans: &[WaitablePoolPlan],
        req: &AcquireRequest,
        explain: &DecisionExplain,
        is_slot_switch: bool,
        req_deadline: Option<tokio::time::Instant>,
    ) -> Result<(QueueKind, Option<(usize, ReservedSlot)>), ScheduleError> {
        if remaining_deadline_ms(req_deadline) == Some(0) {
            return Ok((plans[0].queue_kind, None));
        }
        let mut queued_req = req.clone();
        queued_req.transient_tried_nodes.clear();
        let queued_req = Arc::new(queued_req);
        let claimed = Arc::new(AtomicBool::new(false));
        let now_enq = self.now_ms();

        let mut guards = Vec::with_capacity(plans.len());
        let mut max_wait_ms = 0u64;

        for (plan_idx, plan) in plans.iter().enumerate() {
            let queue = self.pool_queues.get_or_create(&plan.pool.id);
            let counted_in = if is_slot_switch
                && queue.try_acquire_switch_depth_slot(plan.pool.sticky_max_waiting)
            {
                DepthCounter::SwitchLane
            } else if queue.try_acquire_depth_slot(plan.pool.queue_max) {
                DepthCounter::Queue
            } else {
                continue;
            };
            max_wait_ms = max_wait_ms.max(plan.wait_ms);
            let priority =
                if plan.continuing_node.is_some() || !queued_req.continuing_node_keys.is_empty() {
                    TicketPriority::Continuing
                } else {
                    TicketPriority::Normal
                };
            let ticket_id = self.pool_queues.alloc_ticket_id();
            let (tx, rx) = oneshot::channel();
            queue.waiters_count.fetch_add(1, Ordering::AcqRel);
            {
                let mut inner = queue.inner.lock();
                inner.push_back(AdmissionTicket {
                    ticket_id,
                    priority,
                    enqueued_at_ms: now_enq,
                    claimed: Some(Arc::clone(&claimed)),
                    req: Arc::clone(&queued_req),
                    session_key: plan.s_key.clone(),
                    continuing_node: plan.continuing_node.clone(),
                    own_continuing_node: plan.own_continuing_node.clone(),
                    only_node: None,
                    machine_home_key: plan.machine_home_key.clone(),
                    preserve_machine_home: plan.preserve_machine_home,
                    tx,
                });
            }
            let guard = AdmissionTicketGuard::new(queue, ticket_id, counted_in, rx, |slot| {
                self.rollback_reserved_slot(&slot);
            });
            let kind = if counted_in == DepthCounter::SwitchLane {
                QueueKind::Switch
            } else {
                plan.queue_kind
            };
            guards.push((plan_idx, kind, guard));
        }

        if guards.is_empty() {
            return Err(ScheduleError::PoolQueueFull {
                explain: Box::new(explain.clone()),
            });
        }
        // Reported on timeout: the first (origin-most) queue entered.
        let first_kind = guards[0].1;

        // Close enqueue race & process any already-due cooldowns immediately!
        self.process_due_cooldown_wakeups();
        for (plan_idx, _, _) in &guards {
            self.try_handoff_pool(&plans[*plan_idx].pool.id);
        }

        let started = tokio::time::Instant::now();
        let pool_deadline = started + Duration::from_millis(max_wait_ms);
        let overall_deadline = req_deadline.map_or(pool_deadline, |d| pool_deadline.min(d));
        let mut closed = vec![false; guards.len()];

        loop {
            if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                return Ok((first_kind, None));
            }
            for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                if closed[i] {
                    continue;
                }
                match g.rx.try_recv() {
                    Ok(slot) => {
                        if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                            self.rollback_reserved_slot(&slot);
                            guards[i].2.mark_completed();
                            return Ok((first_kind, None));
                        }
                        let (plan_idx, kind) = (guards[i].0, guards[i].1);
                        guards[i].2.mark_completed();
                        return Ok((kind, Some((plan_idx, slot))));
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        closed[i] = true;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }
            if closed.iter().all(|&c| c) {
                return Ok((first_kind, None));
            }

            let now_tokio = tokio::time::Instant::now();
            if req_deadline.is_some_and(|d| now_tokio >= d) {
                return Ok((first_kind, None));
            }
            if now_tokio >= pool_deadline && now_tokio >= overall_deadline {
                self.process_due_cooldown_wakeups();
                if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    return Ok((first_kind, None));
                }
                for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                    if closed[i] {
                        continue;
                    }
                    if let Ok(slot) = g.rx.try_recv() {
                        if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                            self.rollback_reserved_slot(&slot);
                            guards[i].2.mark_completed();
                            return Ok((first_kind, None));
                        }
                        let (plan_idx, kind) = (guards[i].0, guards[i].1);
                        guards[i].2.mark_completed();
                        return Ok((kind, Some((plan_idx, slot))));
                    }
                }
                return Ok((first_kind, None));
            }

            let now_wall = self.now_ms();
            let wakeup_sleep_dur = match self.cooldown_wakeups.next_due_ms() {
                Some(due_ms) if due_ms <= now_wall => {
                    self.process_due_cooldown_wakeups();
                    Duration::from_millis(5)
                }
                Some(due_ms) => Duration::from_millis(
                    due_ms.saturating_sub(now_wall).saturating_add(5).min(5_000),
                ),
                None => Duration::from_millis(250),
            };
            let next_tick = (now_tokio + wakeup_sleep_dur).min(overall_deadline);

            let recv_fut = std::future::poll_fn(|cx| {
                for (i, (_, _, g)) in guards.iter_mut().enumerate() {
                    if closed[i] {
                        continue;
                    }
                    if let std::task::Poll::Ready(res) = std::pin::Pin::new(&mut g.rx).poll(cx) {
                        return std::task::Poll::Ready((i, res));
                    }
                }
                std::task::Poll::Pending
            });

            tokio::select! {
                biased;
                (won_i, res) = recv_fut => {
                    match res {
                        Ok(slot) => {
                            if req_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                                self.rollback_reserved_slot(&slot);
                                guards[won_i].2.mark_completed();
                                return Ok((first_kind, None));
                            }
                            let (plan_idx, kind) = (guards[won_i].0, guards[won_i].1);
                            guards[won_i].2.mark_completed();
                            return Ok((kind, Some((plan_idx, slot))));
                        }
                        Err(_) => {
                            closed[won_i] = true;
                        }
                    }
                }
                _ = self.cooldown_wakeups.notify.notified() => {
                    self.process_due_cooldown_wakeups();
                }
                _ = tokio::time::sleep_until(next_tick) => {
                    self.process_due_cooldown_wakeups();
                }
            }
        }
    }

    /// O(1) targeted direct handoff when `node_key` becomes freer (release / switch / telemetry / unrest / recovery).
    /// Checks `has_waiters()` (~1ns) and touches ONLY pools containing `node_key` via reverse `node_pools`.
    fn try_handoff_for_node(&self, node_key: &NodeKey) {
        let snap = self.config.load();
        let pool_ids = snap.pools_for_node(node_key);
        if pool_ids.is_empty() {
            return;
        }
        let Some(node) = snap.get_node(node_key) else {
            return;
        };
        let Some(rt) = snap
            .get_node_rt(node_key)
            .cloned()
            .or_else(|| self.nodes.get(node_key).map(|r| Arc::clone(&r)))
        else {
            return;
        };

        // ~1ns fast exit when node has no free concurrency right now
        if !rt.fast.has_free_concurrency_fast() {
            return;
        }
        for pool_id in pool_ids {
            let Some(queue) = self.pool_queues.get(pool_id) else {
                continue;
            };
            if !queue.has_waiters() {
                continue;
            }
            let Some(pool) = snap.get_pool(pool_id) else {
                continue;
            };
            let Some(member) = pool.members.iter().find(|m| m.node_key == *node_key) else {
                continue;
            };
            if !member.enabled {
                continue;
            }
            let _ = self.handoff_node_to_pool_queue(&snap, pool, member, node, &rt, &queue);
            if !rt.fast.has_free_concurrency_fast() {
                break;
            }
        }
    }

    /// Scan all dispatchable nodes in `pool_id` ranked strictly by Tier 10->1 + SWRR
    /// for immediate handoff to its `PoolAdmissionQueue`.
    fn try_handoff_pool(&self, pool_id: &PoolId) {
        let Some(queue) = self.pool_queues.get(pool_id) else {
            return;
        };
        if !queue.has_waiters() {
            return;
        }
        let snap = self.config.load();
        let Some(pool) = snap.get_pool(pool_id) else {
            return;
        };
        let now = self.now_ms();
        let mut candidates: Vec<(usize, AdmittedCandidate<'_>, Arc<NodeRuntimeState>)> =
            Vec::with_capacity(pool.members.len());
        for (member_idx, member) in pool.members.iter().enumerate() {
            if !member.enabled {
                continue;
            }
            let Some(node) = snap.get_node(&member.node_key) else {
                continue;
            };
            if !node.enabled {
                continue;
            }
            let Some(rt) = snap
                .get_node_rt(&member.node_key)
                .cloned()
                .or_else(|| self.nodes.get(&member.node_key).map(|r| Arc::clone(&r)))
            else {
                continue;
            };
            if !rt.fast.has_free_concurrency_fast() {
                continue;
            }
            let (cls, metrics) = admission::classify_node(
                &snap,
                pool,
                member,
                node,
                Some(&rt),
                None,
                false,
                false,
                false,
                Some(&self.daily_ledger),
                Some(&self.account_caps),
                now,
            );
            if cls.availability_state == PoolAvailabilityState::Unavailable {
                continue;
            }
            let eff_tier =
                admission::resolve_live_effective_weight_tier(member, node, Some(&rt), now);
            let sub_weight = member
                .sub_weight_override
                .unwrap_or(node.sub_weight)
                .clamp(1, 1000);
            candidates.push((
                member_idx,
                AdmittedCandidate {
                    node_key: node.node_key.clone(),
                    node_type: node.node_type,
                    node_id: node.node_id.clone(),
                    provider: node.provider,
                    effective_weight_tier: eff_tier,
                    sub_weight,
                    member_role: member.member_role,
                    member_order: member.member_order,
                    is_probe_one: false,
                    is_ban_probe: cls.ban_probe,
                    node_cfg: node,
                    node_rt: Some(Arc::clone(&rt)),
                    metrics,
                    restricted_band: cls.restricted_band,
                    restricted: cls.restricted,
                    restrict_reasons: cls.restrict_reasons,
                    restriction_until_ms: cls.restriction_until_ms,
                    waitable_seats: cls.waitable_seats,
                    continuing: false,
                    continuing_known_session: false,
                    continuing_own_session: false,
                },
                rt,
            ));
        }

        if candidates.is_empty() {
            return;
        }
        let admitted_only: Vec<AdmittedCandidate<'_>> =
            candidates.iter().map(|(_, c, _)| c.clone()).collect();
        let cand_refs: Vec<&AdmittedCandidate<'_>> = admitted_only.iter().collect();
        let empty_occ = Occupancy::none();
        let ranked = tier_rank::rank_candidates_with_context(
            pool,
            &cand_refs,
            &self.swrr_states,
            None,
            &empty_occ,
            false,
            None,
        );

        for ranked_cand in ranked {
            if !queue.has_waiters() {
                break;
            }
            if let Some((member_idx, _, rt)) = candidates
                .iter()
                .find(|(_, c, _)| c.node_key == ranked_cand.node_key)
            {
                let member = &pool.members[*member_idx];
                let handed = self.handoff_node_to_pool_queue(
                    &snap,
                    pool,
                    member,
                    ranked_cand.node_cfg,
                    rt,
                    &queue,
                );
                for _ in 0..handed {
                    tier_rank::commit_swrr_pick(
                        pool,
                        ranked_cand,
                        &admitted_only,
                        &self.swrr_states,
                    );
                }
            }
        }
    }

    fn try_handoff_all_waiting_pools(&self) {
        let waiting = self.pool_queues.waiting_pool_ids();
        for pid in waiting {
            self.try_handoff_pool(&pid);
        }
    }

    /// Pop compatible FIFO tickets (`Continuing > Normal`), atomically reserve a slot on `node`
    /// with FULL live gate re-check, and deliver via `oneshot::Sender<ReservedSlot>`.
    /// Never nests `queue.inner` lock and `NodeMutable` lock!
    fn handoff_node_to_pool_queue(
        &self,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        member: &PoolMemberConfig,
        node: &BackendNodeConfig,
        rt: &NodeRuntimeState,
        queue: &crate::pool_queue::PoolAdmissionQueue,
    ) -> usize {
        let now = self.now_ms();
        let mut skipped: Vec<AdmissionTicket> = Vec::new();
        let mut handed_off = 0usize;

        while rt.fast.has_free_concurrency_fast() {
            let ticket_opt = {
                let mut inner = queue.inner.lock();
                inner.pop_next_matching(now, |t| {
                    t.only_node
                        .as_ref()
                        .is_none_or(|only| *only == node.node_key)
                        && admission::request_matches_static_node(pool, member, node, &t.req)
                })
            };

            let Some(ticket) = ticket_opt else {
                break;
            };

            let continuing = ticket.continuing_node.as_ref() == Some(&node.node_key);
            // Queued tickets can outlive their sticky binding. A cross-day
            // continuation must not spend a second daily seat on handoff.
            let scoped_daily =
                node.node_type == NodeType::CodexVm && snap.raw.codex_quota.daily_session_limit > 0;
            let ledger_continuing = scoped_daily
                && self.daily_ledger.is_session_continuing_for_account(
                    &DailySessionLedger::account_key(node),
                    &DailySessionLedger::session_key(
                        node.node_type,
                        &ticket.req.api_key_scope.api_key_id,
                        &ticket.req.session_id,
                    ),
                    now,
                );
            let continuing_known_session = continuing
                || ledger_continuing
                || ticket.req.continuing_node_keys.contains(&node.node_key);
            let continuing_own_session = ledger_continuing
                || ticket.own_continuing_node.as_ref() == Some(&node.node_key)
                || ticket.req.continuing_node_keys.contains(&node.node_key);
            let is_original_home = ticket
                .machine_home_key
                .as_ref()
                .is_some_and(|hk| *hk == node.node_key);
            let preserve = if is_original_home {
                false
            } else {
                ticket.preserve_machine_home
            };

            if let Some(slot) = self.try_reserve_slot(
                snap,
                pool,
                member,
                node,
                rt,
                &ticket.req,
                &ticket.session_key,
                preserve,
                preserve,
                continuing,
                continuing_known_session,
                continuing_own_session,
                false,
                true,
                false,
                None,
                now,
            ) {
                if !ticket.try_claim() {
                    // Sibling pool in joint multi-pool wait already won this ticket!
                    if let Some(acc_key) = slot.daily_account_key.as_deref() {
                        self.daily_ledger.rollback(acc_key, &slot.lease_id);
                    }
                    self.rollback_node_slot_raw(
                        rt,
                        &slot.lease_id,
                        &slot.session_key,
                        slot.parent_session_key.as_ref(),
                        slot.is_ephemeral_probe,
                        slot.is_probe_one,
                        slot.account_key.as_ref(),
                    );
                    Self::undo_ban_probe_claim(rt, &slot.lease_id);
                    continue;
                }
                match ticket.tx.send(slot) {
                    Ok(()) => {
                        handed_off += 1;
                        // Direct handoff succeeded! Keep checking if node still has more free seats.
                    }
                    Err(unclaimed_slot) => {
                        // Waiter closed/timed out in the race window -> roll back and continue!
                        if let Some(acc_key) = unclaimed_slot.daily_account_key.as_deref() {
                            self.daily_ledger
                                .rollback(acc_key, &unclaimed_slot.lease_id);
                        }
                        self.rollback_node_slot_raw(
                            rt,
                            &unclaimed_slot.lease_id,
                            &unclaimed_slot.session_key,
                            unclaimed_slot.parent_session_key.as_ref(),
                            unclaimed_slot.is_ephemeral_probe,
                            unclaimed_slot.is_probe_one,
                            unclaimed_slot.account_key.as_ref(),
                        );
                        Self::undo_ban_probe_claim(rt, &unclaimed_slot.lease_id);
                    }
                }
            } else {
                // Reservation failed for this ticket (either live gate like `new_sessions_blocked`
                // rejected this ticket, OR the node raced full). Preserve FIFO order!
                skipped.push(ticket);
                if !rt.fast.has_free_concurrency_fast() {
                    break;
                }
            }
        }

        // Restore any skipped tickets at the FRONT of their priority deques in exact original FIFO order.
        if !skipped.is_empty() {
            let mut inner = queue.inner.lock();
            for ticket in skipped.into_iter().rev() {
                if !ticket.tx.is_closed() && !ticket.is_claimed() {
                    inner.push_front(ticket);
                }
            }
        }
        handed_off
    }

    /// O(1) prior session stick lookup (zero `session_sticks` full-table scan!).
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
            let origin_key = ScopedSessionKey::for_api_key(
                origin_pool_id,
                s_key.model_family,
                &s_key.api_key_id,
                &s_key.session_id,
            );
            if let Some(s) =
                affinity::get_live_session_stick(&self.session_sticks, &origin_key, now)
            {
                return Some((s.pinned_node, s.generation));
            }
        }
        if s_key.session_id.is_empty() {
            return None;
        }
        let idx_key = (
            s_key.model_family,
            s_key.api_key_id.clone(),
            s_key.session_id.clone(),
        );
        if let Some(found) = self.session_latest_stick.get(&idx_key).and_then(|entry| {
            let v = entry.value();
            (now <= v.expires_at_ms).then(|| (v.node_key.clone(), v.generation))
        }) {
            return Some(found);
        }
        if !s_key.api_key_id.is_empty() {
            let legacy_idx = (
                s_key.model_family,
                CompactString::const_new(""),
                s_key.session_id.clone(),
            );
            return self
                .session_latest_stick
                .get(&legacy_idx)
                .and_then(|entry| {
                    let v = entry.value();
                    (now <= v.expires_at_ms).then(|| (v.node_key.clone(), v.generation))
                });
        }
        None
    }

    /// O(1) parent session node lookup (zero `session_sticks` full-table scan!).
    fn resolve_parent_node_key(
        &self,
        parent_session_key: Option<&ScopedSessionKey>,
        origin_pool_id: &PoolId,
        now: u64,
    ) -> Option<NodeKey> {
        let pk = parent_session_key?;
        if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, pk, now) {
            return Some(s.pinned_node);
        }
        if *origin_pool_id != pk.pool_id {
            let origin_pk = ScopedSessionKey::for_api_key(
                origin_pool_id,
                pk.model_family,
                &pk.api_key_id,
                &pk.session_id,
            );
            if let Some(s) = affinity::get_live_session_stick(&self.session_sticks, &origin_pk, now)
            {
                return Some(s.pinned_node);
            }
        }
        if pk.session_id.is_empty() {
            return None;
        }
        let idx_key = (
            pk.model_family,
            pk.api_key_id.clone(),
            pk.session_id.clone(),
        );
        if let Some(found) = self.session_latest_stick.get(&idx_key).and_then(|entry| {
            let v = entry.value();
            (now <= v.expires_at_ms).then(|| v.node_key.clone())
        }) {
            return Some(found);
        }
        if !pk.api_key_id.is_empty() {
            let legacy_idx = (
                pk.model_family,
                CompactString::const_new(""),
                pk.session_id.clone(),
            );
            return self
                .session_latest_stick
                .get(&legacy_idx)
                .and_then(|entry| {
                    let v = entry.value();
                    (now <= v.expires_at_ms).then(|| v.node_key.clone())
                });
        }
        None
    }

    /// Fast empty-map short-circuit avoids 4x `format!()` allocations on hot path!
    fn max_reset_watermark(
        &self,
        s_key: &ScopedSessionKey,
        resolved_pool_id: &PoolId,
        node_key: &NodeKey,
        machine_id: Option<&str>,
        now: u64,
    ) -> u64 {
        if self.reset_watermarks.is_empty() {
            return 0;
        }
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
        if self.reset_watermarks.is_empty() {
            return;
        }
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

    /// Compute sticky generations upfront and insert `ActiveLease` into `self.leases` in a SINGLE write.
    #[allow(clippy::too_many_arguments)]
    fn finalize_reserved_slot(
        &self,
        slot: ReservedSlot,
        node_cfg: &BackendNodeConfig,
        snap: &IndexedSnapshot,
        pool: &PoolConfig,
        req: &AcquireRequest,
        keep_session_pin: bool,
        gate_guard: &mut Option<GateHoldGuard>,
        gate_wait_ms: u64,
        mut explain: DecisionExplain,
        dry_run: bool,
        t_total: Instant,
        event_kind: SchedulerEventKind,
    ) -> AcquireResponse {
        let now = self.now_ms();
        let prior_info = self
            .resolve_prior_session_stick(&slot.session_key, &req.origin_pool_id, now)
            .or_else(|| {
                let lid = req
                    .legacy_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != req.session_id.as_str())?;
                let legacy_key = ScopedSessionKey::for_api_key(
                    &slot.session_key.pool_id,
                    slot.session_key.model_family,
                    &req.api_key_scope.api_key_id,
                    lid,
                );
                if legacy_key == slot.session_key {
                    return None;
                }
                self.resolve_prior_session_stick(&legacy_key, &req.origin_pool_id, now)
            });
        let prior_node_key = prior_info.as_ref().map(|(nk, _)| nk.clone());
        let prior_generation = prior_info.as_ref().map(|(_, g)| *g).unwrap_or(0);
        let parent_node_key = self.resolve_parent_node_key(
            slot.parent_session_key.as_ref(),
            &req.origin_pool_id,
            now,
        );
        let wm_max = self.max_reset_watermark(
            &slot.session_key,
            &pool.id,
            &slot.node_key,
            req.machine_id.as_deref(),
            now,
        );
        let reset_generation = if prior_info.as_ref().is_some_and(|(_, pg)| *pg > wm_max) {
            0
        } else {
            wm_max
        };
        let sticky_generation =
            if prior_node_key.as_ref() == Some(&slot.node_key) && reset_generation == 0 {
                prior_generation.max(1)
            } else if prior_node_key.is_none() && reset_generation == 0 {
                1
            } else {
                prior_generation.max(reset_generation).saturating_add(1)
            };

        let gate_hold = if dry_run {
            None
        } else {
            gate_guard.take().map(GateHoldGuard::disarm_into_parts)
        };

        let lease = ActiveLease {
            lease_id: slot.lease_id.clone(),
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
            model_group: req
                .model_group
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(CompactString::from),
            quota_group: req.quota_group.clone(),
            model_family: req.model_family,
            provider: slot.provider,
            node_key: slot.node_key.clone(),
            node_type: slot.node_type,
            node_id: slot.node_id.clone(),
            session_key: slot.session_key,
            parent_session_key: slot.parent_session_key,
            machine_id: req.machine_id.clone(),
            daily_account_key: slot.daily_account_key,
            account_key: slot.account_key,
            is_ephemeral_probe: req.is_ephemeral_probe,
            is_probe_one: slot.is_probe_one,
            stood_in: slot.stood_in,
            preserve_machine_home: slot.preserve_machine_home,
            keep_session_pin,
            prior_node_key: prior_node_key.clone(),
            prior_generation,
            parent_node_key: parent_node_key.clone(),
            reset_generation,
            target_generation: sticky_generation,
            committed: false,
            strict_session_overflow: pool.session_overflow_policy == SessionOverflowPolicy::Strict,
            gate_hold,
            created_at_ms: slot.reserved_at_ms,
            expires_at_ms: now.saturating_add(self.opts.lease_ttl_ms),
        };

        let lease_id = lease.lease_id.clone();
        let stood_in = lease.stood_in;
        let preserve_machine_home = lease.preserve_machine_home;
        let attempt_no = lease.attempt_no;
        let request_id = lease.request_id.clone();

        if !dry_run {
            self.leases.insert(lease_id.clone(), lease);
        }

        let prompt_policy = snap.resolve_prompt_policy(pool, node_cfg);
        explain.resolved_pool_id = pool.id.clone();
        explain.prompt_policy = prompt_policy.clone();
        explain.affinity.selected_node = Some(slot.node_key.clone());
        explain.affinity.stood_in = stood_in;
        explain.affinity.preserve_machine_home = preserve_machine_home;
        explain.quality = self.quality.snapshot(&slot.node_key).map(|q| q.explain());
        explain.decide_us = t_total.elapsed().as_micros() as u64;

        let resp = AcquireResponse {
            lease_id: lease_id.clone(),
            lease_ttl_ms: self.opts.lease_ttl_ms,
            selected_node: SelectedNodeInfo {
                node_key: slot.node_key.clone(),
                node_type: slot.node_type,
                node_id: slot.node_id,
                provider: slot.provider,
                effective_weight_tier: slot.effective_weight_tier,
                sub_weight: slot.sub_weight,
            },
            resolved_pool_id: pool.id.clone(),
            prompt_policy,
            stood_in,
            preserve_machine_home,
            session_gate_wait_ms: gate_wait_ms,
            prior_node_key,
            prior_generation,
            keep_session_pin,
            parent_node_key,
            reset_generation,
            sticky_generation,
            explain,
        };

        if !dry_run {
            self.idempotency.insert(
                (request_id.clone(), attempt_no),
                CachedLeaseReply {
                    response: resp.clone(),
                    expires_at_ms: now.saturating_add(IDEMPOTENCY_TTL_MS),
                },
            );
            self.events.emit(
                event_kind,
                Some(pool.id.clone()),
                Some(slot.node_key),
                Some(request_id),
                Some(format!(
                    "lease_id={lease_id},attempt={attempt_no},stood_in={stood_in}"
                )),
            );
        }

        resp
    }

    /// `/internal/v1/schedule/heartbeat`: Batch lease TTL renewal.
    pub fn heartbeat(&self, req: HeartbeatRequest) -> HeartbeatResponse {
        let now = self.now_ms();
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
    /// bindings, committing daily session reservation, updating O(1) recent-session cache,
    /// and clearing Sink/failures.
    pub fn commit(&self, req: CommitRequest) -> CommitResponse {
        let now = self.now_ms();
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
        let mut cleared_cooldown = false;
        if let Some(rt) = self.nodes.get(&lease_snapshot.node_key) {
            cleared_cooldown = health::record_healthy_recovery(
                &lease_snapshot.node_key,
                &lease_snapshot.model,
                lease_snapshot.quota_group.as_deref(),
                lease_snapshot.is_probe_one,
                Some(&lease_snapshot.lease_id),
                Some(&lease_snapshot.lease_id),
                &rt,
                &self.delta_ring,
                now,
            );
        }
        if cleared_cooldown {
            self.try_handoff_for_node(&lease_snapshot.node_key);
        }
        if lease_snapshot.is_probe_one {
            self.clear_pool_probe_timestamp(&lease_snapshot.resolved_pool_id);
        }
        health::mark_provider_healthy(&self.provider_last_healthy, lease_snapshot.provider, now);

        let snap = self.config.load();
        if let Some(acc_key) = lease_snapshot.daily_account_key.as_ref() {
            let tz = snap
                .raw
                .anthropic_quota
                .as_ref()
                .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
                .unwrap_or("UTC");
            let platform = platform_for_node_type(lease_snapshot.node_type);
            if let Some(dto) = self.daily_ledger.commit_with_record(
                platform,
                acc_key,
                lease_snapshot.node_id.as_str(),
                &lease_snapshot.lease_id,
                &DailySessionLedger::session_key(
                    lease_snapshot.node_type,
                    &lease_snapshot.session_key.api_key_id,
                    &lease_snapshot.session_key.session_id,
                ),
                tz,
                now,
            ) {
                if !lease_snapshot.is_ephemeral_probe {
                    self.delta_ring.record_daily_session_creation(dto);
                }
            }
        }

        if !lease_snapshot.is_ephemeral_probe {
            let (sess_enabled, sess_ttl_ms, mach_enabled, mach_ttl_ms, hold_ttl_ms) = snap
                .get_pool(&lease_snapshot.resolved_pool_id)
                .map(|p| {
                    let s_ttl = p.session_ttl_seconds.saturating_mul(1000);
                    let h_ttl = p
                        .unbound_idle_first_window_seconds
                        .saturating_mul(1000)
                        .min(s_ttl);
                    (
                        p.session_sticky_enabled,
                        s_ttl,
                        p.machine_sticky_enabled,
                        p.machine_ttl_seconds.saturating_mul(1000),
                        h_ttl,
                    )
                })
                .unwrap_or((true, 86_400_000, true, 604_800_000, 0));

            // L1 session_sticks write + O(1) secondary, held-seat, and recent-session index updates
            if sess_enabled {
                let s_key = lease_snapshot.session_key.clone();
                let (dto, pinned_node, prev_pinned_node, stand_in_node, generation, expires_at_ms) = {
                    let mut prev_pinned: Option<NodeKey> = None;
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
                            prev_pinned = Some(entry.pinned_node.clone());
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
                    (
                        entry.to_dto(&s_key),
                        entry.pinned_node.clone(),
                        prev_pinned,
                        entry.stand_in_node.clone(),
                        entry.generation,
                        entry.expires_at_ms,
                    )
                };
                if let Some(old_node) = prev_pinned_node.as_ref() {
                    self.remove_node_held_seat(old_node, &s_key);
                }
                if hold_ttl_ms > 0 {
                    self.record_node_held_seat(
                        &lease_snapshot.node_key,
                        s_key.clone(),
                        lease_snapshot.parent_session_key.is_none(),
                        now,
                        hold_ttl_ms,
                    );
                } else {
                    self.remove_node_held_seat(&lease_snapshot.node_key, &s_key);
                }
                self.record_latest_session_stick(
                    s_key.model_family,
                    &s_key.api_key_id,
                    &s_key.session_id,
                    &s_key.pool_id,
                    &pinned_node,
                    generation,
                    now,
                    expires_at_ms,
                );
                self.record_node_recent_session(
                    &pinned_node,
                    &s_key.session_id,
                    lease_snapshot.machine_id.as_deref(),
                    now,
                    expires_at_ms,
                );
                if let Some(sn) = stand_in_node.as_ref() {
                    self.record_node_recent_session(
                        sn,
                        &s_key.session_id,
                        lease_snapshot.machine_id.as_deref(),
                        now,
                        expires_at_ms,
                    );
                }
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
                    // §12-3: a live L2 device binding is never moved to another node by a commit
                    // (slot switch, ban, cooldown, spill all land here); it only ends at its own
                    // `expires_at_ms` or when node removal / an invalid account clears it.
                    let held_elsewhere = self.machine_sticks.get(&m_key).is_some_and(|e| {
                        e.home_node != lease_snapshot.node_key && now <= e.expires_at_ms
                    });
                    let dto = if held_elsewhere {
                        None
                    } else {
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
                        Some(entry.to_dto(&m_key))
                    };
                    if let Some(dto) = dto {
                        self.delta_ring.record_sticky_upsert(dto);
                    }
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
        let failure = if !matches!(req.outcome, ReleaseOutcome::Ok | ReleaseOutcome::Aborted)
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
                exit_id: req.exit_id,
                wording_only_ban: req.wording_only_ban,
                upstream_reason: req.upstream_reason,
                action_url: req.action_url,
                html_or_edge_403: req.html_or_edge_403,
                quota_exhausted_confirmed: req.quota_exhausted_confirmed,
            })
        } else {
            if let Some(qh) = req.quota_headers {
                if let Some(lease) = self.leases.get(&req.lease_id) {
                    let node_type = lease.node_type;
                    let node_key = lease.node_key.clone();
                    if let Some(rt) = self.nodes.get(&node_key) {
                        health::apply_quota_headers(&rt, &qh);
                    }
                    if !qh.rejected_fable_7d && qh.quota_util_fable_7d_pct.is_some_and(|u| u < 95.0)
                    {
                        let snap = self.config.load();
                        if snap.raw.credential_health.mode_for_node_type(node_type)
                            != CredentialHealthMode::Off
                        {
                            let _ = self.health_tracker.observe_quota_recovery(
                                node_type,
                                &node_key,
                                credential_health::Scope::Model("claude-fable-5".to_owned()),
                                &snap.raw,
                                &self.delta_ring,
                                self.now_ms(),
                            );
                        }
                    }
                }
            }
            None
        };

        let released =
            self.release_lease_internal(&req.lease_id, req.outcome, failure.as_ref(), req.ttft_ms);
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

        if !lease.committed {
            if let Some(acc_key) = lease.daily_account_key.as_deref() {
                self.daily_ledger.rollback(acc_key, &lease.lease_id);
            }
        }

        // Record failed probe timestamp before clearing `probe_in_flight` so concurrent
        // or immediate follow-up switches honor the 1000ms minimum probeOne interval.
        let failed_probe_ts = if lease.is_probe_one && !lease.committed {
            let ts = self.now_ms();
            self.record_pool_probe_timestamp(&lease.resolved_pool_id, ts);
            Some(ts)
        } else {
            None
        };

        // Release node slot (NodeMutable lock only, never nested with SessionGate!)
        self.decrement_node_slot(&lease, failed_probe_ts);

        let gate_guard = lease
            .gate_hold
            .clone()
            .map(|(gk, tok)| self.session_gates.rearm_guard(gk, tok));

        Ok((lease, gate_guard))
    }

    /// Unified single exit point for normal release, abort, timeout reap, and epoch orphan reap.
    ///
    /// Strict lock sequence (never nested!):
    /// 1. Roll back uncommitted daily session reservation (if any).
    /// 2. Apply health/failure attribution (so newly triggered cooldown/sink is visible before handoff!).
    /// 3. Decrement node slot -> trigger O(1) direct handoff to `PoolAdmissionQueue`.
    /// 4. Release immutable SessionGate + FIFO handoff.
    fn release_lease_internal(
        &self,
        lease_id: &str,
        outcome: ReleaseOutcome,
        failure: Option<&FailureReport>,
        ttft_ms: Option<u64>,
    ) -> bool {
        let Some((_, lease)) = self.leases.remove(lease_id) else {
            return false;
        };

        let now = self.now_ms();
        let failed_probe_ts =
            if lease.is_probe_one && !lease.committed && outcome != ReleaseOutcome::Ok {
                self.record_pool_probe_timestamp(&lease.resolved_pool_id, now);
                Some(now)
            } else {
                None
            };

        // Roll back uncommitted daily session reservation on abort/error/timeout.
        if !lease.committed {
            if let Some(acc_key) = lease.daily_account_key.as_deref() {
                self.daily_ledger.rollback(acc_key, &lease.lease_id);
            }
        }

        // Step 1: Health / sticky attribution BEFORE triggering handoff so any newly applied
        // cooldown/429-sink is immediately respected by woken waiters!
        if outcome == ReleaseOutcome::Ok {
            self.record_quality(&lease.node_key, true, ttft_ms);
            if let Some(rt) = self.nodes.get(&lease.node_key) {
                let _ = health::record_healthy_recovery(
                    &lease.node_key,
                    &lease.model,
                    lease.quota_group.as_deref(),
                    lease.is_probe_one,
                    None,
                    Some(&lease.lease_id),
                    &rt,
                    &self.delta_ring,
                    now,
                );
            }
            if lease.is_probe_one {
                self.clear_pool_probe_timestamp(&lease.resolved_pool_id);
            }
            health::mark_provider_healthy(&self.provider_last_healthy, lease.provider, now);
            if lease.committed {
                let snap = self.config.load();
                let mode = snap
                    .raw
                    .credential_health
                    .mode_for_node_type(lease.node_type);
                if mode != CredentialHealthMode::Off {
                    let out = self.health_tracker.observe_inference_success(
                        lease.node_type,
                        &lease.node_key,
                        &snap.raw,
                        &self.delta_ring,
                        now,
                    );
                    if mode == CredentialHealthMode::Enforce
                        && out.verdict.is_some_and(|v| !v.quarantined)
                    {
                        if let Some(rt) = self.nodes.get(&lease.node_key) {
                            let mut st = rt.inner.lock();
                            if st.node_cooldown_reason.as_deref() == Some("ban_suspected") {
                                st.node_cooldown_until_ms = 0;
                                st.node_cooldown_reason = None;
                                st.sync_fast(&rt.fast);
                            }
                        }
                    }
                }
            }
        } else {
            let node_fault = outcome == ReleaseOutcome::Error
                && failure.is_some_and(|f| !health::is_request_scoped_failure(lease.node_type, f));
            if node_fault
                && !lease.committed
                && !lease.strict_session_overflow
                && !lease.is_ephemeral_probe
            {
                self.unbind_lease_sticks_on_fault(&lease, now);
            }
            let is_post_commit_timeout = lease.committed
                && (outcome == ReleaseOutcome::Timeout
                    || failure.is_some_and(|f| {
                        health::infer_error_class(f) == scheduler_proto::ErrorClass::Timeout
                    }));
            if outcome != ReleaseOutcome::Aborted && !is_post_commit_timeout {
                if let Some(f) = failure {
                    let failure_snap = self.config.load();
                    let verdict =
                        self.apply_failure_with_health(&lease, f, failure_snap.as_ref(), now);
                    // R7: only failures attributed to the node count against its quality
                    // (request faults and cross-node poison requests do not).
                    if matches!(verdict, FailureVerdict::Recorded)
                        && !health::is_request_scoped_failure(lease.node_type, f)
                    {
                        self.record_quality(&lease.node_key, false, ttft_ms);
                    }
                    self.schedule_node_wakeup_if_needed(&lease.node_key, now);
                    // Only a permanent/auth/credential-unavailable node drops its L1 session pins.
                    // A transient ban (30s on 5xx) is a slot switch for *this* request — the node
                    // comes back by itself, and unbinding every sticky session on the slot throws
                    // away their prompt caches and scatters traffic across accounts. Health
                    // re-admits the node after the ban window; sessions pinned to it keep their
                    // affinity (they simply queue on the pool gate while it is banned).
                    if self.is_node_hard_exclude_unavailable(
                        &lease.node_key,
                        Some(failure_snap.as_ref()),
                        now,
                    ) {
                        self.unbind_sticks_for_unavailable_node(None, &lease.node_key);
                    }
                }
            }
        }

        // Step 2: Refresh sticky held seat from turn completion (so idle window counts from turn end)
        // and release VM concurrency slot + O(1) direct handoff to PoolAdmissionQueue.
        if outcome == ReleaseOutcome::Ok && lease.committed && !lease.is_ephemeral_probe {
            let snap = self.config.load();
            if let Some(pool_cfg) = snap.get_pool(&lease.resolved_pool_id) {
                let hold_ttl_ms = pool_cfg
                    .unbound_idle_first_window_seconds
                    .saturating_mul(1000)
                    .min(pool_cfg.session_ttl_seconds.saturating_mul(1000));
                if pool_cfg.session_sticky_enabled && hold_ttl_ms > 0 {
                    self.record_node_held_seat(
                        &lease.node_key,
                        lease.session_key.clone(),
                        lease.parent_session_key.is_none(),
                        now,
                        hold_ttl_ms,
                    );
                } else {
                    self.remove_node_held_seat(&lease.node_key, &lease.session_key);
                }
            }
        }
        self.decrement_node_slot(&lease, failed_probe_ts);
        self.try_handoff_for_node(&lease.node_key);

        // Step 3: Release immutable SessionGate + FIFO handoff (session_gates shard lock ONLY)
        if let Some((gate_key, gate_token)) = &lease.gate_hold {
            self.session_gates.release(gate_key, *gate_token);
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
            if lease.is_probe_one {
                if let Some(ts) = failed_probe_at_ms {
                    let mut st = rt.inner.lock();
                    st.last_probe_at_ms = st.last_probe_at_ms.max(ts.max(1));
                }
            }
            self.rollback_node_slot_raw(
                &rt,
                &lease.lease_id,
                &lease.session_key,
                lease.parent_session_key.as_ref(),
                lease.is_ephemeral_probe,
                lease.is_probe_one,
                lease.account_key.as_ref(),
            );
        } else if let Some(key) = lease.account_key.as_ref() {
            // Defensive: node runtime state gone, so the node slot cannot be rolled back, but
            // the account reservation is engine-global and is released exactly once per lease.
            self.account_caps.release(key);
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
        let now = self.now_ms();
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
        let now = self.now_ms();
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
                    let idx_key = (
                        removed_k.model_family,
                        removed_k.api_key_id.clone(),
                        removed_k.session_id.clone(),
                    );
                    self.session_latest_stick
                        .remove_if(&idx_key, |_, v| v.pool_id == removed_k.pool_id);
                    self.remove_node_recent_session(&removed_v.pinned_node, &removed_k.session_id);
                    if let Some(sn) = removed_v.stand_in_node.as_ref() {
                        self.remove_node_recent_session(sn, &removed_k.session_id);
                    }
                    self.session_escape_cooldowns.remove(&removed_k);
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

        let reset_watermarks: Vec<StickyResetWatermarkDto> = bumped.into_values().collect();
        if deleted > 0 || !reset_watermarks.is_empty() {
            self.persistence_wake.notify_one();
        }
        StickyDeleteResponse {
            ok: true,
            deleted,
            reset_watermarks,
        }
    }

    /// `POST /internal/v1/admin/unrest`
    pub fn unrest(&self, req: UnrestRequest) -> UnrestResponse {
        let now = self.now_ms();
        let resp = health::unrest_node(
            &self.nodes,
            &self.delta_ring,
            &self.events,
            &req.node_key,
            req.model_scope.as_deref(),
            req.permanent_only,
        );
        if req.credential_replaced {
            let _ = self.health_tracker.credential_replaced_request(
                &HealthCredentialReplacedRequest {
                    node_key: req.node_key.clone(),
                    channel: None,
                    source: None,
                    observed_at_ms: Some(now),
                },
                &self.delta_ring,
                now,
            );
        } else {
            let _ = self.health_tracker.clear_recoverable_node(
                &req.node_key,
                req.clear_ban || req.permanent_only,
                &self.delta_ring,
                now,
            );
        }
        if resp.cleared_cooldowns > 0 {
            self.persistence_wake.notify_one();
        }
        self.try_handoff_for_node(&req.node_key);
        resp
    }

    /// `GET /internal/v1/events?after=<epoch:seq>`
    pub fn subscribe_events(
        &self,
        after: Option<&str>,
    ) -> Result<(Vec<SchedulerEvent>, broadcast::Receiver<SchedulerEvent>), ScheduleError> {
        self.events.subscribe(after)
    }

    /// Background reaper: expires overdue leases (simultaneously releasing node slots +
    /// SessionGates!), purges stale 60s idempotency entries, 120s poison windows, expired sticks,
    /// and attempts handoff on waiting pools (e.g. if a cooldown or temp park expired).
    pub fn reap_expired(&self) -> usize {
        let now = self.now_ms();

        let expired_lease_ids: Vec<LeaseId> = self
            .leases
            .iter()
            .filter(|e| now >= e.value().expires_at_ms)
            .map(|e| e.key().clone())
            .collect();

        let mut reaped = 0usize;
        for lid in expired_lease_ids {
            if self.release_lease_internal(&lid, ReleaseOutcome::Timeout, None, None) {
                reaped += 1;
                self.expired_leases_total.fetch_add(1, Ordering::Relaxed);
            }
        }

        self.idempotency.retain(|_, v| now <= v.expires_at_ms);
        self.poison_tracker.retain(|_, v| now <= v.expires_at_ms);
        self.session_sticks.retain(|_, v| now <= v.expires_at_ms);
        self.session_latest_stick
            .retain(|_, v| now <= v.expires_at_ms);
        self.machine_sticks.retain(|_, v| now <= v.expires_at_ms);
        self.session_escape_cooldowns
            .retain(|_, until_ms| now < *until_ms);
        self.prune_reset_watermarks(now);
        self.sweep_transient_bans(now);
        self.process_due_cooldown_wakeups();
        self.try_handoff_all_waiting_pools();

        reaped
    }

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
        let mut nodes: Vec<LiveNodeSnapshot> = snap
            .raw
            .nodes
            .iter()
            .map(|cfg| {
                let cap = &cfg.capacity;
                let max_primary = cap.max_primary_sessions.unwrap_or(0);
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
                            held_until_ms: st
                                .held_seats
                                .get(sk)
                                .filter(|h| h.held_until_ms > now)
                                .map(|h| h.held_until_ms),
                        })
                        .collect();
                    for (sk, h) in &st.held_seats {
                        if h.held_until_ms > now && !st.active_sessions.contains_key(sk) {
                            sessions.push(LiveSessionEntry {
                                session_id: sk.session_id.clone(),
                                inflight: 0,
                                is_primary: h.is_primary,
                                held_until_ms: Some(h.held_until_ms),
                            });
                        }
                    }
                    sessions.sort_by(|a, b| {
                        b.inflight
                            .cmp(&a.inflight)
                            .then_with(|| a.session_id.cmp(&b.session_id))
                    });
                    let occupied_sessions_count = sessions.len() as u32;
                    let occupied_primary_count =
                        sessions.iter().filter(|s| s.is_primary).count() as u32;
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
                        active_sessions: occupied_sessions_count,
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: occupied_primary_count,
                        max_primary_sessions: max_primary,
                        sessions,
                        session_queue_depth: node_gate_waiters
                            .get(&cfg.node_key)
                            .map(|v| *v)
                            .unwrap_or(0),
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
                        active_sessions: 0,
                        max_sessions: cap.max_sessions,
                        active_primary_sessions: 0,
                        max_primary_sessions: max_primary,
                        sessions: Vec::new(),
                        session_queue_depth: 0,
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
                false,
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

    /// Whether `node_key` is present in the current config snapshot. Telemetry for an
    /// unknown node is dropped by the scheduler anyway; the check lets callers bail out
    /// before pushing a fact onto a node the account no longer backs.
    pub fn node_configured(&self, node_key: &str) -> bool {
        self.config.load().get_node(node_key).is_some()
    }

    /// Actual 5h / 7d observations for the current credential, in window order.
    pub fn node_quota_samples(
        &self,
        node_key: &str,
        account: &str,
    ) -> [Option<crate::node_state::QuotaSample>; 2] {
        let Some(rt) = self.nodes.get(node_key) else {
            return [None; 2];
        };
        let st = rt.inner.lock();
        if st.quota_sample_account.as_deref() != Some(account) {
            return [None; 2];
        }
        st.quota_samples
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

    /// Helper for tests & observability to inspect how many active sessions on a node carry a machine id.
    pub fn node_active_session_machines(&self, node_key: &str) -> usize {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().active_session_machines.len())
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

    /// Helper for tests: consecutive anti-avalanche soft sinks of a node (429/529 downgraded to
    /// sink-only because the node was the last dispatchable one in its pool).
    pub fn anti_avalanche_soft_sinks(&self, node_key: &str) -> u32 {
        self.nodes
            .get(node_key)
            .map(|rt| rt.inner.lock().anti_avalanche_soft_sinks)
            .unwrap_or(0)
    }

    /// Helper for tests: `until_ms` of a node/model cooldown entry (`0` = no entry).
    pub fn model_cooldown_until_ms(&self, node_key: &str, model: &str) -> u64 {
        self.nodes
            .get(node_key)
            .and_then(|rt| {
                let st = rt.inner.lock();
                st.model_cooldowns.get(model).map(|mc| mc.until_ms)
            })
            .unwrap_or(0)
    }

    /// Helper for tests: `(transient_ban_until_ms, cause, hold)` of a node (R1/R2).
    pub fn transient_ban_snapshot(
        &self,
        node_key: &str,
    ) -> (
        u64,
        Option<scheduler_proto::TransientBanCause>,
        Option<TransientBanHold>,
    ) {
        self.nodes
            .get(node_key)
            .map(|rt| {
                let st = rt.inner.lock();
                (
                    st.transient_ban_until_ms,
                    st.transient_ban_cause,
                    st.transient_ban_hold.clone(),
                )
            })
            .unwrap_or((0, None, None))
    }

    /// Helper for tests to check poison tracker entry count.
    pub fn poison_tracker_len(&self) -> usize {
        self.poison_tracker.len()
    }
}

fn combine_req_deadline(
    explicit_deadline: Option<tokio::time::Instant>,
    max_wait_ms: Option<u64>,
) -> Option<tokio::time::Instant> {
    let from_wait = max_wait_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    match (explicit_deadline, from_wait) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn remaining_deadline_ms(deadline: Option<tokio::time::Instant>) -> Option<u64> {
    deadline.map(|d| {
        d.saturating_duration_since(tokio::time::Instant::now())
            .as_millis()
            .min(u64::MAX as u128) as u64
    })
}

fn compute_dynamic_retry_after(earliest_until_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    let sec = earliest_until_ms
        .filter(|&u| u > now_ms)
        .map(|u| u.saturating_sub(now_ms).div_ceil(1000).max(1))
        .unwrap_or(1);
    Some(sec)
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
/// `(restricted_band, member_role, weight_tier)` priority group key in ranking order
/// (smaller sorts first, see `tier_rank::rank_candidates_with_context`).
#[inline]
fn priority_group_key(c: &AdmittedCandidate<'_>) -> (u8, u8, std::cmp::Reverse<u16>) {
    (
        c.restricted_band,
        tier_rank::role_ordinal(c.member_role),
        std::cmp::Reverse(c.effective_weight_tier),
    )
}

/// R7 escape route: another admitted, non-probe candidate with a free slot right now, in the
/// L1 node's priority group or a better one (P4: quality must never move a session to a
/// lower tier), and strictly healthier than the pinned node per R7 hysteresis rules.
fn sticky_escape_route_exists(
    pool: &PoolConfig,
    cand: &AdmittedCandidate<'_>,
    pinned_quality: Option<&NodeQuality>,
    reason: StickyEscapeReason,
    admitted: &[AdmittedCandidate<'_>],
    spill_exclude: &[NodeKey],
    quality_stats: &QualityStats,
) -> bool {
    let home_group = priority_group_key(cand);
    admitted.iter().any(|p| {
        p.node_key != cand.node_key
            && !spill_exclude.contains(&p.node_key)
            && !p.is_probe_one
            && !p.is_ban_probe
            && p.metrics.has_free_slot()
            && priority_group_key(p) <= home_group
            && quality_stats::is_better_escape_peer(
                reason,
                pinned_quality,
                quality_stats.snapshot(&p.node_key).as_ref(),
                pool,
            )
    })
}

fn sticky_escape_explain(
    node_key: &NodeKey,
    reason: StickyEscapeReason,
    quality: Option<&NodeQuality>,
) -> StickyEscapeExplain {
    StickyEscapeExplain {
        node: node_key.clone(),
        reason,
        error_rate: quality.map_or(0.0, |q| q.error_rate),
        ttft_ms: quality.and_then(NodeQuality::ttft_ms_rounded),
    }
}

/// R7 quality escape (TTFT / error-rate EWMA) for a live L1 hit on `cand`. Voluntary, like the
/// standby migration: never mid-tool-loop, never in `Strict` overflow pools, and only when a
/// free healthier slot exists in the same or a better priority group.
fn quality_sticky_escape(
    pool: &PoolConfig,
    req: &AcquireRequest,
    cand: &AdmittedCandidate<'_>,
    admitted: &[AdmittedCandidate<'_>],
    spill_exclude: &[NodeKey],
    quality: Option<NodeQuality>,
    quality_stats: &QualityStats,
) -> Option<StickyEscapeExplain> {
    if req.is_tool_continuation || pool.session_overflow_policy == SessionOverflowPolicy::Strict {
        return None;
    }
    let reason = quality_stats::quality_escape_reason(quality.as_ref(), pool)?;
    sticky_escape_route_exists(
        pool,
        cand,
        quality.as_ref(),
        reason,
        admitted,
        spill_exclude,
        quality_stats,
    )
    .then(|| sticky_escape_explain(&cand.node_key, reason, quality.as_ref()))
}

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

#[inline]
fn node_type_mask(node_type: NodeType) -> u8 {
    match node_type {
        NodeType::ClaudeVm => 1 << 0,
        NodeType::CodexVm => 1 << 1,
        NodeType::GeminiEnv => 1 << 2,
        NodeType::ApiEndpoint => 1 << 3,
    }
}

fn infer_node_type_from_key(node_key: &str) -> Option<NodeType> {
    if node_key.starts_with("claude_vm:") {
        Some(NodeType::ClaudeVm)
    } else if node_key.starts_with("codex_vm:") {
        Some(NodeType::CodexVm)
    } else if node_key.starts_with("gemini_env:") {
        Some(NodeType::GeminiEnv)
    } else if node_key.starts_with("api_endpoint:") {
        Some(NodeType::ApiEndpoint)
    } else {
        None
    }
}

fn platform_for_node_type(node_type: NodeType) -> &'static str {
    match node_type {
        NodeType::ClaudeVm => "anthropic",
        NodeType::CodexVm => "openai",
        NodeType::GeminiEnv => "gemini",
        NodeType::ApiEndpoint => "api",
    }
}

fn format_node_key_for_platform(platform: &str, vm_id: &str) -> Option<NodeKey> {
    if vm_id.is_empty() {
        return None;
    }
    let prefix = if platform.eq_ignore_ascii_case("anthropic")
        || platform.eq_ignore_ascii_case("claude")
    {
        "claude_vm"
    } else if platform.eq_ignore_ascii_case("openai") || platform.eq_ignore_ascii_case("codex") {
        "codex_vm"
    } else if platform.eq_ignore_ascii_case("gemini") || platform.eq_ignore_ascii_case("google") {
        "gemini_env"
    } else if platform.eq_ignore_ascii_case("api") {
        "api_endpoint"
    } else {
        return None;
    };
    Some(NodeKey::from(format!("{prefix}:{vm_id}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_proto::{
        ApiKeyScope, NodeCapacityConfig, NodeTelemetryUpdate, ProviderScope, SystemPromptMode,
        WeightTierMode,
    };

    fn minimal_acquire_req(pool_id: &str, model: &str) -> AcquireRequest {
        AcquireRequest {
            request_id: CompactString::const_new("req-db-hydrate-1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep-1"),
            min_config_version: 0,
            origin_pool_id: PoolId::from(pool_id),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                api_key_id: CompactString::const_new("ak_test"),
                pool_binding_mode: scheduler_proto::PoolBindingMode::LegacyScope,
                allowed_pool_ids: vec![PoolId::from(pool_id)],
                ..Default::default()
            },
            model: CompactString::from(model),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic"),
            machine_id: None,
            session_id: CompactString::const_new("sess-1"),
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: false,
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
    }

    #[tokio::test]
    async fn hydrate_topology_from_db_enables_acquire_and_yields_to_control_plane_bootstrap() {
        let engine = SchedulerEngine::new(EngineOptions::default());
        assert!(!engine.health().bootstrapped);
        assert!(!engine.is_control_plane_bootstrapped());

        let node_key = NodeKey::from("claude_vm:vm-db-1");
        let db_snap = ConfigSnapshot {
            config_version: 99, // hydrate_topology_from_db must pin to 0 before Node push
            pools: vec![PoolConfig {
                id: PoolId::from("__virtual_claude__"),
                slug: CompactString::const_new("__virtual_claude__"),
                name: CompactString::const_new("Virtual Legacy Claude"),
                provider_scope: ProviderScope::Anthropic,
                main_pool: Some(MainPoolKind::Anthropic),
                system_prompt_mode: SystemPromptMode::InheritGlobal,
                members: vec![PoolMemberConfig {
                    node_key: node_key.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-db-1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                }],
                ..Default::default()
            }],
            nodes: vec![BackendNodeConfig {
                node_key: node_key.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-db-1"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: Some(CompactString::const_new("__platform__")),
                plan_tier: Some(CompactString::const_new("max")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 5,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: Vec::new(),
                capacity: NodeCapacityConfig::default(),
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
            }],
            ..Default::default()
        };

        assert!(engine.hydrate_topology_from_db(db_snap.clone()));
        assert!(engine.health().bootstrapped);
        assert_eq!(engine.health().config_version, 0);
        assert!(!engine.is_control_plane_bootstrapped());

        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: node_key.clone(),
                    schedulable: Some(true),
                    proxy_ready: Some(true),
                    ..Default::default()
                }],
            },
        );
        let acq = engine
            .acquire(minimal_acquire_req(
                "__virtual_claude__",
                "claude-sonnet-4-6",
            ))
            .await
            .expect("DB-hydrated topology must serve acquire before Node bootstrap");
        assert_eq!(acq.selected_node.node_key, node_key);
        let _ = engine.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });

        // Hosted Node bootstrap supersedes DB hydration and blocks subsequent DB overwrites.
        let cp_snap = ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: PoolId::from("pool_cp_only"),
                slug: CompactString::const_new("pool_cp_only"),
                name: CompactString::const_new("Control Plane Pool"),
                provider_scope: ProviderScope::Anthropic,
                main_pool: Some(MainPoolKind::Anthropic),
                members: Vec::new(),
                ..Default::default()
            }],
            nodes: Vec::new(),
            ..Default::default()
        };
        let boot = engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-cp"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: cp_snap,
            ..Default::default()
        });
        assert!(boot.bootstrapped);
        assert_eq!(boot.config_version, 1);
        assert!(engine.is_control_plane_bootstrapped());
        assert!(
            !engine.hydrate_topology_from_db(db_snap),
            "hydrate_topology_from_db must become no-op once control-plane bootstrap landed"
        );
        assert_eq!(engine.health().config_version, 1);
    }

    #[tokio::test]
    async fn set_role_gates_persistence_drain_and_admin_mutations_wake_flusher() {
        let engine = SchedulerEngine::new(EngineOptions::default());
        assert_eq!(engine.role(), Role::Leader);

        // Switching to Standby must immediately block persistence drain even without Node bootstrap.
        assert_eq!(engine.set_role(Role::Standby), Role::Leader);
        assert_eq!(engine.role(), Role::Standby);
        assert!(matches!(
            engine.drain_persistence(DrainRequest {
                max_items: 16,
                ack_batch_id: None,
                ack_only: false,
            }),
            Err(ScheduleError::StandbyDrainForbidden)
        ));

        // Promoting back to Leader re-enables persistence drain.
        assert_eq!(engine.set_role(Role::Leader), Role::Standby);
        assert!(
            engine
                .drain_persistence(DrainRequest {
                    max_items: 16,
                    ack_batch_id: None,
                    ack_only: false,
                })
                .is_ok()
        );

        // Seed a sticky binding and a penalty via hydrate, then verify delete_sticky & unrest wake persistence_wake.
        let now = engine.now_ms();
        let node_key = NodeKey::from("claude_vm:vm-wake");
        engine.hydrate_persisted_state(
            &[StickyBindingDto {
                scope_kind: StickyScopeKind::Session,
                pool_id: PoolId::from("pool_wake"),
                model_family: ModelFamily::Claude,
                identity_id: CompactString::const_new("sess-wake"),
                node_key: node_key.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-wake"),
                machine_id: None,
                generation: 1,
                bound_at_ms: now,
                last_seen_ms: now,
                expires_at_ms: now + 60_000,
                hits: 1,
                stood_in: false,
            }],
            &[NodePenaltyDto {
                node_key: node_key.clone(),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-wake"),
                model_scope: CompactString::const_new("*"),
                reason: CompactString::const_new("rate_limit_429"),
                cooldown_until_ms: now + 60_000,
                ladder_step: 1,
                permanent: false,
                updated_at_ms: now,
            }],
            &[],
        );

        let wake = engine.persistence_wake();
        let del_resp = engine.delete_sticky(&StickyQuery {
            pool_id: Some(PoolId::from("pool_wake")),
            session_id: Some(CompactString::const_new("sess-wake")),
            record_reset: Some(true),
            ..Default::default()
        });
        assert_eq!(del_resp.deleted, 1);
        tokio::time::timeout(std::time::Duration::from_millis(100), wake.notified())
            .await
            .expect("delete_sticky must wake persistence_wake");

        let unrest_resp = engine.unrest(UnrestRequest {
            node_key,
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: false,
        });
        assert!(unrest_resp.cleared_cooldowns >= 1);
        tokio::time::timeout(std::time::Duration::from_millis(100), wake.notified())
            .await
            .expect("unrest must wake persistence_wake");
    }
}
