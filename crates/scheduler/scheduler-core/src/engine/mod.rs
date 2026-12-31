//! Unified `SchedulerEngine` facade orchestrating all 5 scheduling stages, SessionGate,
//! atomic `/schedule/switch`, per-pool `PoolAdmissionQueue` O(1) direct handoff, native
//! Anthropic/Codex/Gemini gates, injectable `Clock`, telemetry, persistence drain, SSE events,
//! and lease reaping.
//!
//! Strict lock-order invariant:
//! - `session_gates` (`DashMap` shard lock), `NodeMutable` (`Mutex`), `PoolAdmissionQueue::inner`
//!   (`Mutex`), `DailySessionLedger` (`Mutex`), and `SwrrRound` (`Mutex`) are NEVER nested
//!   simultaneously and NEVER held across `.await`.

mod acquire;
mod health_ops;
mod inspect;
mod lease_lifecycle;
mod links;
mod live_snapshot;
mod queue_handoff;
mod reserve;
mod risk_ops;
mod sticky;
mod topology;

pub use risk_ops::{SubnetCascadeConfig, SubnetCascadeOutcome};

use self::topology::TopologyOverlayState;
use crate::account_cap::AccountConcurrency;
use crate::affinity::{MachineStick, SessionStick};
use crate::clock::{Clock, SystemClock};
use crate::daily_gate::DailySessionLedger;
use crate::daily_image_gate::DailyImageLedger;
use crate::delta::DirtyDeltaRing;
use crate::events::EventRingBuffer;
use crate::health::PoisonWindow;
use crate::health_shadow::CredentialHealthTracker;
use crate::lease::{ActiveLease, CachedLeaseReply};
use crate::node_state::NodeRuntimeState;
use crate::pool_queue::{CooldownWakeupHeap, PoolQueueTable};
use crate::quality_stats::{NodeQuality, QualityStats};
use crate::session_gate::SessionGateTable;
use crate::snapshot::IndexedSnapshot;
use crate::tier_rank::{SwrrRound, TierBucketKey};
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use scheduler_proto::{
    BackendNodeConfig, DrainRequest, DrainResponse, HealthResponse, LeaseId, ModelFamily, NodeKey,
    NodeType, PoolConfig, PoolId, Provider, QueueKind, ReleaseOutcome, RequestId, Role,
    ScheduleError, SchedulerEvent, ScopedMachineKey, ScopedSessionKey, StickyResetWatermarkDto,
};
use smallvec::SmallVec;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, watch};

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
    own_stick_stood_in: bool,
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
    credit_check: Option<watch::Receiver<bool>>,
    allow_credit_check: bool,
    probed: SmallVec<[NodeKey; 8]>,
    blocked: SmallVec<[NodeKey; 8]>,
    /// The part of `blocked` where only the shared board has no unit left.
    full: Vec<NodeKey>,
    /// Compatible nodes beyond the probe limit. Collected for a shared line only.
    unprobed: Vec<NodeKey>,
    /// Place in the shared line, and the nodes it offered for this round.
    ticket: u64,
    turns: Vec<NodeKey>,
    /// Nodes this session may return to above their ordinary limit.
    returning: SmallVec<[NodeKey; 2]>,
    blocked_index: std::collections::HashSet<NodeKey>,
    pending_roots: Vec<std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>>,
    deferred_seats: usize,
    snapshot_changed: bool,
    spill_waited: bool,
    queue_on_snapshot_change: bool,
    carried: Option<reserve::ReplanPermit>,
    has_alternative: bool,
    exhausted: bool,
}

impl SelectionProbeBudget {
    // Preserve the ordered wake subscription, but avoid a quadratic scan when
    // a busy tier has many more nodes than the inline list holds.
    fn is_blocked(&self, key: &NodeKey) -> bool {
        if self.blocked_index.is_empty() {
            self.blocked.contains(key)
        } else {
            self.blocked_index.contains(key)
        }
    }

    fn block(&mut self, key: &NodeKey) {
        if self.is_blocked(key) {
            return;
        }
        self.blocked.push(key.clone());
        if !self.blocked_index.is_empty() {
            self.blocked_index.insert(key.clone());
        } else if self.blocked.spilled() {
            self.blocked_index.extend(self.blocked.iter().cloned());
        }
    }

    fn block_full(&mut self, key: &NodeKey) {
        if !self.is_blocked(key) {
            self.full.push(key.clone());
            self.block(key);
        }
    }

    /// This gateway already runs all units it may. If the board nevertheless
    /// offered one, step out of the line so that a peer can take it.
    fn block_local(&mut self, key: &NodeKey) {
        if self.turns.contains(key) {
            self.block(key);
        } else {
            self.block_full(key);
        }
    }

    fn clear_blocked(&mut self) {
        self.full.clear();
        self.unprobed.clear();
        self.blocked.clear();
        self.blocked_index.clear();
    }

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
    /// Percentage (`0..=90`) of healthy pool concurrency reserved against
    /// `reserved_headroom_yield_keys` for non-yielding callers (e.g. `30` keeps
    /// 30% free for them). `0` disables the reservation.
    pub reserved_headroom_pct: u8,
    /// API key IDs that yield new requests once free healthy capacity falls to
    /// or below `ceil(total_cap * reserved_headroom_pct / 100)`.
    pub reserved_headroom_yield_keys: Vec<CompactString>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            lease_ttl_ms: 120_000,
            config_barrier_timeout_ms: 2_000,
            reserved_headroom_pct: 0,
            reserved_headroom_yield_keys: Vec::new(),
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

/// What an unbind clears (design §12-3): a slot switch / ban / temporary unschedulable / sticky
/// escape releases only the L1 session pin; L2 device stickiness is dropped only when the node
/// is removed or its account is invalid (`admission::is_node_state_account_invalid`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnbindScope {
    SessionOnly,
    SessionAndDevice,
}

struct LinkOwner {
    node_key: NodeKey,
    node_type: NodeType,
    node_id: CompactString,
    machine_id: Option<CompactString>,
}

#[derive(Clone)]
struct SessionLink {
    path: Arc<crate::lease::SessionAncestor>,
    root: ScopedSessionKey,
    expires_at_ms: u64,
    // Only a link-only publication needs its own reset filters. Sticky
    // publications use the binding's filters under its existing shard lock.
    unbound: Option<Arc<LinkOwner>>,
    // A long stream can renew only the publication it still owns. A weak
    // handle lets the reaper distinguish expiry from explicit revocation.
    publisher: std::sync::Weak<Mutex<crate::lease::SessionPublication>>,
}

/// Start or join the gateway's read-only quota query. Dropping the receiver never cancels it.
pub type CodexCreditRecheck =
    dyn Fn(&str, scheduler_proto::CodexGrant) -> Option<watch::Receiver<bool>> + Send + Sync;

pub type CodexReimportRefresh = dyn Fn(CompactString, scheduler_proto::CodexGrant) + Send + Sync;

/// In-process only. A wire caller cannot attest to independent text history.
#[derive(Clone, Copy)]
pub enum CodexTurn {
    Serial,
    /// Full CLI messages may carry IDs. Never use them for cross-slot spill.
    Cli {
        current: [u8; 32],
        prefix: Option<[u8; 32]>,
        interrupted: bool,
    },
    Text {
        current: [u8; 32],
        previous: Option<[u8; 32]>,
    },
}

struct CancelledTurn {
    history: [u8; 32],
    expires_at_ms: u64,
    node: NodeKey,
    grant: scheduler_proto::CodexGrant,
    /// A completed resume can hand off once, only under the original live holder.
    holder: Option<crate::GateToken>,
}

pub struct SchedulerEngine {
    pub codex_credit_recheck: std::sync::OnceLock<Box<CodexCreditRecheck>>,
    pub codex_reimport_refresh: std::sync::OnceLock<Box<CodexReimportRefresh>>,
    opts: EngineOptions,
    clock: Arc<dyn Clock>,
    started_at: Instant,
    boot_nonce: u64,
    bootstrapped: AtomicBool,
    // A gateway needs installed node/grant identities to restore persisted state.
    // Config syncs and external overlays may bootstrap the graph during that read.
    startup_hydration_pending: AtomicBool,
    control_plane_bootstrapped: AtomicBool,
    role: Mutex<Role>,
    topology_overlay: Mutex<TopologyOverlayState>,
    // Keep the admin scan and its reset publication indivisible to committing leases.
    sticky_reset: RwLock<()>,
    config: ArcSwap<IndexedSnapshot>,
    config_notify: Arc<Notify>,
    pub session_gates: Arc<SessionGateTable>,
    cancelled_turns: Mutex<std::collections::HashMap<ScopedSessionKey, CancelledTurn>>,
    nodes: DashMap<NodeKey, Arc<NodeRuntimeState>>,
    // Parent identity is independent of routing affinity. Both raw and derived
    // names resolve to a scoped root, which must still be online or held.
    session_links: DashMap<ScopedSessionKey, SessionLink>,
    // Legacy session bindings lack caller identity. Keep them out of every L1 lookup.
    route_hints: DashMap<ScopedSessionKey, scheduler_proto::StickyBindingDto>,
    session_sticks: DashMap<ScopedSessionKey, SessionStick>,
    /// O(1) secondary index `(model_family, api_key_id, session_id) -> latest stick`,
    /// eliminating full-table `session_sticks` scans in `resolve_prior_session_stick`
    /// and `resolve_parent_node_key`.
    session_latest_stick: DashMap<(ModelFamily, CompactString, CompactString), LatestSessionStick>,
    machine_sticks: DashMap<ScopedMachineKey, MachineStick>,
    reset_watermarks: DashMap<CompactString, StickyResetWatermarkDto>,
    swrr_states: DashMap<TierBucketKey, Mutex<SwrrRound>>,
    leases: DashMap<LeaseId, ActiveLease>,
    execution: std::sync::OnceLock<Arc<dyn crate::execution::ExecutionBoard>>,
    execution_permits: DashMap<LeaseId, Box<dyn crate::execution::ExecutionPermit>>,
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
    /// Per-node 10m sliding-window tracker for protective cooldown on 2+ real upstream refusals.
    refusal_cooldowns: Mutex<crate::risk_guards::NodeRefusalCooldownTracker>,
    /// Per-`/24` 24h sliding-window tracker for same-subnet Claude A-class ban cascades.
    subnet_cascade_tracker: Mutex<crate::risk_guards::SubnetCascadeTracker>,
    daily_ledger: DailySessionLedger,
    daily_image_ledger: DailyImageLedger,
    /// Three-scale continuous-time prefill pressure tracker for Codex slots.
    pub codex_prefill: crate::codex_prefill::CodexPrefillPressureTracker,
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
            codex_credit_recheck: Default::default(),
            codex_reimport_refresh: Default::default(),
            opts,
            clock,
            started_at: Instant::now(),
            boot_nonce,
            bootstrapped: AtomicBool::new(false),
            startup_hydration_pending: AtomicBool::new(false),
            control_plane_bootstrapped: AtomicBool::new(false),
            role: Mutex::new(Role::Leader),
            topology_overlay: Mutex::new(TopologyOverlayState::default()),
            sticky_reset: RwLock::new(()),
            config: ArcSwap::from_pointee(IndexedSnapshot::default()),
            config_notify: Arc::new(Notify::new()),
            session_gates: Arc::new(SessionGateTable::new()),
            cancelled_turns: Mutex::default(),
            nodes: DashMap::new(),
            session_links: DashMap::new(),
            route_hints: DashMap::new(),
            session_sticks: DashMap::new(),
            session_latest_stick: DashMap::new(),
            machine_sticks: DashMap::new(),
            reset_watermarks: DashMap::new(),
            swrr_states: DashMap::new(),
            leases: DashMap::new(),
            execution: Default::default(),
            execution_permits: DashMap::new(),
            idempotency: DashMap::new(),
            poison_tracker: DashMap::new(),
            provider_last_healthy: DashMap::new(),
            pool_queues: PoolQueueTable::new(),
            cooldown_wakeups: Arc::new(CooldownWakeupHeap::new()),
            transient_bans: DashMap::new(),
            pool_last_probe_at_ms: DashMap::new(),
            quality: QualityStats::new(),
            session_escape_cooldowns: DashMap::new(),
            refusal_cooldowns: Mutex::new(crate::risk_guards::NodeRefusalCooldownTracker::default()),
            subnet_cascade_tracker: Mutex::new(crate::risk_guards::SubnetCascadeTracker::default()),
            daily_ledger: DailySessionLedger::new(),
            daily_image_ledger: DailyImageLedger::new(),
            codex_prefill: crate::codex_prefill::CodexPrefillPressureTracker::new(),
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

    /// Closed-loop post-response calibration for Codex prefill pressure buckets and
    /// session prefix snapshots. No-op when `codex.quota.prefill_guard.mode == Off`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_codex_completed_usage(
        &self,
        node_key: &str,
        session_id: Option<&str>,
        prefix_hash: u64,
        total_input_tokens: u64,
        cache_read_tokens: u64,
        output_tokens: u64,
        now_ms: u64,
    ) {
        let snap = self.config.load();
        let cfg = &snap.raw.codex_quota.prefill_guard;
        if cfg.mode == scheduler_proto::CodexPrefillGuardMode::Off {
            return;
        }
        self.codex_prefill.record_completed_usage(
            node_key,
            session_id,
            prefix_hash,
            total_input_tokens,
            cache_read_tokens,
            output_tokens,
            cfg,
            now_ms,
        );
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
            self.cancelled_turns.lock().clear();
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

    /// Close admission before installing the first topology, including external overlays.
    pub fn begin_startup_hydration(&self) {
        self.startup_hydration_pending
            .store(true, Ordering::Release);
    }

    pub fn finish_startup_hydration(&self) {
        self.startup_hydration_pending
            .store(false, Ordering::Release);
    }

    fn ready_for_admission(&self) -> bool {
        self.bootstrapped.load(Ordering::Acquire)
            && !self.startup_hydration_pending.load(Ordering::Acquire)
    }

    pub fn health(&self) -> HealthResponse {
        let snap = self.config.load();
        HealthResponse {
            ok: true,
            bootstrapped: self.ready_for_admission(),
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

    /// Slot-switch tickets currently waiting in `pool_id`'s switch lane (R5).
    pub fn pool_switch_queue_depth(&self, pool_id: &str) -> u32 {
        self.pool_queues.pool_switch_depth(pool_id)
    }

    /// Tickets currently counted against `pool_id`'s `queue_max`.
    pub fn pool_queue_depth(&self, pool_id: &str) -> u32 {
        self.pool_queues.pool_depth(pool_id)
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
        self.reap_with_hook(|| {})
    }

    fn reap_with_hook(&self, after_scan: impl FnOnce()) -> usize {
        let now = self.now_ms();

        let expired_lease_ids: Vec<LeaseId> = self
            .leases
            .iter()
            .filter(|e| now >= e.value().expires_at_ms)
            .map(|e| e.key().clone())
            .collect();

        after_scan();
        let mut reaped = 0usize;
        for lid in expired_lease_ids {
            if self.release_lease_internal(&lid, ReleaseOutcome::Timeout, None, None, Some(now)) {
                reaped += 1;
                self.expired_leases_total.fetch_add(1, Ordering::Relaxed);
            }
        }

        self.idempotency.retain(|_, v| now <= v.expires_at_ms);
        self.cancelled_turns
            .lock()
            .retain(|_, turn| now < turn.expires_at_ms);
        self.route_hints.retain(|_, row| now < row.expires_at_ms);
        self.session_links
            .retain(|_, link| now < link.expires_at_ms || link.publisher.strong_count() > 0);
        self.poison_tracker.retain(|_, v| now <= v.expires_at_ms);
        // A heartbeat can keep a turn active beyond its commit-time sticky TTL.
        let expired: Vec<_> = self
            .session_sticks
            .iter()
            .filter(|entry| now > entry.expires_at_ms)
            .map(|entry| entry.key().clone())
            .collect();
        for key in expired {
            self.remove_session_binding(&key, true, |stick| {
                now > stick.expires_at_ms
                    && !self
                        .nodes
                        .get(stick.stand_in_node.as_ref().unwrap_or(&stick.pinned_node))
                        .is_some_and(|node| node.inner.lock().active_sessions.contains_key(&key))
            });
        }
        self.session_latest_stick
            .retain(|_, v| now <= v.expires_at_ms);
        self.machine_sticks.retain(|_, v| now <= v.expires_at_ms);
        self.session_escape_cooldowns
            .retain(|_, until_ms| now < *until_ms);
        let mut freed_nodes: Vec<NodeKey> = Vec::new();
        for entry in self.nodes.iter() {
            let rt = entry.value();
            let mut st = rt.inner.lock();
            let pruned_held = st.prune_expired_held_seats(now);
            let pruned_codex = st.prune_expired_codex_recent_sessions(now);
            if pruned_held || pruned_codex {
                st.sync_fast(&rt.fast);
                if pruned_held {
                    freed_nodes.push(entry.key().clone());
                }
            }
        }
        for nk in freed_nodes {
            self.try_handoff_for_node(&nk);
        }
        self.prune_reset_watermarks(now);
        self.daily_ledger.prune_expired(now);
        let daily_tz = self
            .config
            .load()
            .raw
            .anthropic_quota
            .as_ref()
            .map(|q| q.quota.daily_session_gate.reset_timezone.clone())
            .unwrap_or_else(|| CompactString::const_new("UTC"));
        self.daily_image_ledger.prune_expired(now, &daily_tz);
        self.sweep_transient_bans(now);
        self.process_due_cooldown_wakeups();
        self.try_handoff_all_waiting_pools();

        reaped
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
mod tests;
