//! `packed_cap`: `[0..16] in_flight | [16..32] external_in_flight | [32..48] eff_max_concurrency | [48..64] flags`.
//! Low 16 bits mutate ONLY via atomic CAS; upper 48 bits sync under `NodeRuntimeState::inner` preserving low 16 bits.

use compact_str::CompactString;
use parking_lot::Mutex;
use scheduler_proto::codex_quota::{FutureClamp, QuotaOrigin, incoming_wins, quota_account};
use scheduler_proto::{
    ActiveHoursWindow, BackendNodeConfig, LeaseId, ModelGroupQuotaTelemetry, NodeCapacityConfig,
    NodeQuotaOverride, NodeTelemetryUpdate, NodeType, RestrictReason, ScopedSessionKey,
    TelemetrySource, TransientBanCause,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const FLAG_KERNEL_BUSY: u16 = 1 << 0;
pub const FLAG_UNSCHEDULABLE: u16 = 1 << 1;
pub const FLAG_PERMANENT_BAN: u16 = 1 << 2;
pub const FLAG_INACTIVE_HOURS: u16 = 1 << 3;
pub const FLAG_PROXY_NOT_READY: u16 = 1 << 4;
pub const FLAG_LICENSE_INVALID: u16 = 1 << 5;
pub const FLAG_HOST_MEM_PRESSURE: u16 = 1 << 6;
pub const FLAG_NEW_SESSIONS_BLOCKED: u16 = 1 << 7;
pub const FLAG_PROBE_IN_FLIGHT: u16 = 1 << 8;
pub const FLAG_COLD_INSPECT: u16 = 1 << 9;
pub const FLAG_SINK_RATE_LIMIT: u16 = 1 << 10;
pub const FLAG_RECOVERY_WARMUP: u16 = 1 << 11;
const FLAG_QUOTA_5H_OBSERVED: u16 = 1 << 12;
const FLAG_QUOTA_7D_OBSERVED: u16 = 1 << 13;

const DEFAULT_KERNEL_HEALTH_WINDOW_MS: u64 = 6 * 5_000;
const GEMINI_KERNEL_LIMIT: u32 = 64;

#[inline]
fn effective_sink_seq_at(sink_seq: u64, expires_at_ms: u64, now_ms: u64) -> u64 {
    if sink_seq > 0 && expires_at_ms != 0 && now_ms >= expires_at_ms {
        0
    } else {
        sink_seq
    }
}

pub const HARD_UNAVAIL_FLAGS: u16 =
    FLAG_UNSCHEDULABLE | FLAG_PERMANENT_BAN | FLAG_PROXY_NOT_READY | FLAG_LICENSE_INVALID;

pub const COLD_INSPECT_FLAGS: u16 = FLAG_COLD_INSPECT;

#[inline]
pub fn pack_cap_word(in_flight: u16, external: u16, eff_max: u16, flags: u16) -> u64 {
    (in_flight as u64)
        | ((external as u64) << 16)
        | ((eff_max as u64) << 32)
        | ((flags as u64) << 48)
}

#[inline]
pub fn unpack_cap_word(word: u64) -> (u16, u16, u16, u16) {
    (
        (word & 0xFFFF) as u16,
        ((word >> 16) & 0xFFFF) as u16,
        ((word >> 32) & 0xFFFF) as u16,
        ((word >> 48) & 0xFFFF) as u16,
    )
}

#[derive(Clone, Debug)]
pub struct ModelCooldownEntry {
    pub until_ms: u64,
    pub reason: CompactString,
    pub ladder_step: u32,
}

#[derive(Clone, Debug)]
pub struct RecentStickSlot {
    pub key: ScopedSessionKey,
    pub machine_id: Option<CompactString>,
    pub last_seen_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct HeldSeatEntry {
    pub last_seen_ms: u64,
    pub held_until_ms: u64,
    pub is_primary: bool,
}

#[repr(align(64))]
#[derive(Debug)]
pub struct AtomicNodeFast {
    pub packed_cap: AtomicU64,
    pub active_sessions_count: AtomicU32,
    pub active_primary_sessions_count: AtomicU32,
    pub occupied_seats_count: AtomicU32,
    pub oldest_idle_held_ms: AtomicU64,
    pub earliest_held_expiry_ms: AtomicU64,
    pub rpm_count: AtomicU32,
    pub rpm_oldest_ms: AtomicU64,
    pub node_cooldown_until_ms: AtomicU64,
    pub sink_seq: AtomicU64,
    pub sink_expires_at_ms: AtomicU64,
    pub quota_5h_bps: AtomicU32,
    pub quota_7d_bps: AtomicU32,
    pub quota_fable_7d_bps: AtomicU32,
    pub quota_reset_5h_at_ms: AtomicU64,
    pub quota_reset_7d_at_ms: AtomicU64,
    pub codex_weight_reset_ms: AtomicU64,
    pub codex_degraded: std::sync::atomic::AtomicBool,
    pub daily_sessions_used: AtomicU32,
    pub last_recent_session_ms: AtomicU64,
    pub last_success_at_ms: AtomicU64,
    pub soonest_reset_at_ms: AtomicU64,
    pub kernel_full_until_ms: AtomicU64,
}

impl Default for AtomicNodeFast {
    fn default() -> Self {
        Self {
            // Start with `FLAG_COLD_INSPECT` so direct `.inner.lock()` mutations never read stale fast-path zeros.
            packed_cap: AtomicU64::new(pack_cap_word(0, 0, u16::MAX, FLAG_COLD_INSPECT)),
            active_sessions_count: AtomicU32::new(0),
            active_primary_sessions_count: AtomicU32::new(0),
            occupied_seats_count: AtomicU32::new(0),
            oldest_idle_held_ms: AtomicU64::new(0),
            earliest_held_expiry_ms: AtomicU64::new(0),
            rpm_count: AtomicU32::new(0),
            rpm_oldest_ms: AtomicU64::new(0),
            node_cooldown_until_ms: AtomicU64::new(0),
            sink_seq: AtomicU64::new(0),
            sink_expires_at_ms: AtomicU64::new(0),
            quota_5h_bps: AtomicU32::new(0),
            quota_7d_bps: AtomicU32::new(0),
            quota_fable_7d_bps: AtomicU32::new(0),
            quota_reset_5h_at_ms: AtomicU64::new(0),
            quota_reset_7d_at_ms: AtomicU64::new(0),
            codex_weight_reset_ms: AtomicU64::new(0),
            codex_degraded: std::sync::atomic::AtomicBool::new(false),
            daily_sessions_used: AtomicU32::new(0),
            last_recent_session_ms: AtomicU64::new(0),
            last_success_at_ms: AtomicU64::new(0),
            soonest_reset_at_ms: AtomicU64::new(0),
            kernel_full_until_ms: AtomicU64::new(0),
        }
    }
}

impl AtomicNodeFast {
    #[inline]
    pub fn load_packed(&self) -> (u16, u16, u16, u16) {
        unpack_cap_word(self.packed_cap.load(Ordering::Acquire))
    }

    #[inline]
    pub fn in_flight(&self) -> u32 {
        (self.packed_cap.load(Ordering::Acquire) & 0xFFFF) as u32
    }

    #[inline]
    pub fn store_upper(&self, external: u16, eff_max: u16, flags: u16) {
        let upper = ((external as u64) << 16) | ((eff_max as u64) << 32) | ((flags as u64) << 48);
        let _ = self
            .packed_cap
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some((cur & 0xFFFF) | upper)
            });
    }

    #[inline]
    pub fn try_inc_inflight_cas(&self, cap_limit: u32, overflow: u32, is_admin_pin: bool) -> bool {
        let cap_u16 = cap_limit.min(u16::MAX as u32) as u16;
        loop {
            let cur = self.packed_cap.load(Ordering::Acquire);
            let (in_f, ext, cached_max, flags) = unpack_cap_word(cur);
            if !is_admin_pin && (flags & (HARD_UNAVAIL_FLAGS | FLAG_KERNEL_BUSY)) != 0 {
                return false;
            }
            let eff_max = cached_max.min(cap_u16);
            if eff_max == 0
                || u32::from(in_f) + u32::from(ext) >= u32::from(eff_max).saturating_add(overflow)
                || in_f == u16::MAX
            {
                return false;
            }
            let next = cur + 1;
            if self
                .packed_cap
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    #[inline]
    pub fn dec_inflight(&self) {
        let _ = self
            .packed_cap
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let in_f = cur & 0xFFFF;
                if in_f == 0 {
                    Some(cur)
                } else {
                    Some((cur & !0xFFFF) | (in_f - 1))
                }
            });
    }

    #[inline]
    pub fn has_free_concurrency_fast(&self) -> bool {
        self.has_room_fast(0)
    }

    #[inline]
    pub fn has_room_fast(&self, overflow: u32) -> bool {
        let (in_f, ext, eff_max, flags) = self.load_packed();
        (flags & (HARD_UNAVAIL_FLAGS | FLAG_KERNEL_BUSY)) == 0
            && eff_max > 0
            && u32::from(in_f) + u32::from(ext) < u32::from(eff_max).saturating_add(overflow)
    }

    #[inline]
    pub fn is_fast_blocked_at(&self, now_ms: u64) -> bool {
        let (_, _, _, flags) = self.load_packed();
        (flags & FLAG_COLD_INSPECT) == 0
            && ((flags & HARD_UNAVAIL_FLAGS) != 0
                || self.node_cooldown_until_ms.load(Ordering::Acquire) > now_ms)
    }

    #[inline]
    pub fn live_quota_reset_7d_at_ms(&self) -> Option<u64> {
        let ms = self.quota_reset_7d_at_ms.load(Ordering::Acquire);
        (ms > 0).then_some(ms)
    }

    #[inline]
    pub fn snapshot_metrics_fast(
        &self,
        cap: &NodeCapacityConfig,
        now_ms: u64,
    ) -> NodeMetricsSnapshot {
        let (in_f, ext, cached_max, flags) = self.load_packed();
        let eff_max = if cached_max == u16::MAX {
            cap.max_concurrency
        } else {
            cap.max_concurrency.min(cached_max as u32)
        };
        let active_sessions = self.active_sessions_count.load(Ordering::Acquire);
        let occupied_seats = self
            .occupied_seats_count
            .load(Ordering::Acquire)
            .max(active_sessions);
        let reset_5h = self.quota_reset_5h_at_ms.load(Ordering::Acquire);
        let reset_7d = self.quota_reset_7d_at_ms.load(Ordering::Acquire);
        let valid_5h = reset_5h == 0 || reset_5h > now_ms;
        let valid_7d = reset_7d == 0 || reset_7d > now_ms;
        NodeMetricsSnapshot {
            in_flight: (in_f as u32).saturating_add(ext as u32),
            max_concurrency: eff_max,
            account_in_flight: 0,
            account_max_concurrency: 0,
            active_sessions,
            occupied_seats,
            oldest_idle_held_ms: self.oldest_idle_held_ms.load(Ordering::Acquire),
            max_sessions: cap.max_sessions,
            active_primary_sessions: self.active_primary_sessions_count.load(Ordering::Acquire),
            max_primary_sessions: cap.max_primary_sessions.unwrap_or(0),
            recent_rpm: self.rpm_count.load(Ordering::Acquire),
            max_rpm: cap.max_rpm.unwrap_or(0),
            quota_observed: (valid_5h && flags & FLAG_QUOTA_5H_OBSERVED != 0)
                || (valid_7d && flags & FLAG_QUOTA_7D_OBSERVED != 0),
            quota_util_5h_pct: if valid_5h {
                (self.quota_5h_bps.load(Ordering::Acquire) as f32) / 100.0
            } else {
                0.0
            },
            quota_util_7d_pct: if valid_7d {
                (self.quota_7d_bps.load(Ordering::Acquire) as f32) / 100.0
            } else {
                0.0
            },
            soonest_reset_at_ms: {
                let stored_soonest = self.soonest_reset_at_ms.load(Ordering::Acquire);
                if stored_soonest > now_ms {
                    Some(stored_soonest)
                } else {
                    [reset_5h, reset_7d]
                        .into_iter()
                        .filter(|&ts| ts > now_ms)
                        .min()
                }
            },
            sink_seq: effective_sink_seq_at(
                self.sink_seq.load(Ordering::Acquire),
                self.sink_expires_at_ms.load(Ordering::Acquire),
                now_ms,
            ),
            kernel_busy: (flags & FLAG_KERNEL_BUSY) != 0,
            kernel_slots_full: now_ms < self.kernel_full_until_ms.load(Ordering::Acquire),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct QuotaSample {
    pub used_pct: f32,
    pub reset_ms: Option<u64>,
    pub sampled_ms: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CodexPanelSample {
    pub used: Option<(f32, u64)>,
    pub reset: Option<(u64, u64)>,
    pub used_pending: bool,
    pub reset_pending: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingGeminiTest {
    pub model: CompactString,
    pub group_scope: Option<CompactString>,
    pub concurrent_quota_until_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct NodeMutable {
    pub schedulable: bool,
    pub unschedulable_reason: Option<CompactString>,
    /// DataPlane-owned lock: non-DataPlane telemetry cannot flip `schedulable` back to `true`.
    pub dataplane_locked_unschedulable: bool,
    pub gemini_health: Option<std::sync::Arc<credential_health::GeminiHealth>>,
    pub gemini_recheck: Option<CompactString>,
    pub(crate) pending_gemini_test: Option<Box<PendingGeminiTest>>,
    /// Repeated writes of the same reason must invalidate an in-flight success verdict.
    pub credential_lock_generation: u64,
    /// Preserves operator stop reason independently while DataPlane owns the displayed lock.
    pub gemini_operator_stop: Option<CompactString>,
    pub active_hours_ok: bool,
    pub quota_observed: [bool; 2],
    pub quota_util_5h_pct: f32,
    pub quota_util_7d_pct: f32,
    pub quota_fable_util_7d_pct: f32,
    pub quota_reset_5h_at_ms: Option<u64>,
    pub quota_reset_7d_at_ms: Option<u64>,
    pub quota_reset_fable_7d_at_ms: Option<u64>,
    /// Bounded fallback expiry for reset-less rejections; never replaces a real future `quota_reset_*_at_ms`.
    pub quota_5h_fallback_expires_at_ms: Option<u64>,
    pub quota_7d_fallback_expires_at_ms: Option<u64>,
    pub quota_fable_7d_fallback_expires_at_ms: Option<u64>,
    pub quota_sample_account: Option<CompactString>,
    pub quota_samples: [Option<QuotaSample>; 2],
    pub codex_5h_absent: bool,
    pub quota_reading_sampled_ms: [Option<u64>; 5],
    pub quota_future_clamps: [Option<FutureClamp>; 5],
    pub quota_reading_origin: [QuotaOrigin; 5],
    pub codex_grant: Option<scheduler_proto::CodexGrant>,
    pub quota_passive_gen: u64,
    pub codex_seed_pending: bool,
    pub codex_held_week_sample_ms: Option<u64>,
    pub host_memory_pressure: bool,
    pub new_sessions_blocked: bool,
    pub credential_rotated_at_ms: Option<u64>,
    pub(crate) credential_epoch: u64,
    pub openai_degraded_restricted: bool,
    pub restrict_images_on_degraded: bool,
    pub openai_degraded: bool,
    pub recovery_warmup_max_concurrency: Option<u32>,
    pub recovery_warmup_until_ms: u64,
    pub codex_weight_reset_7d_at_ms: Option<u64>,
    pub daily_sessions_used: u32,
    pub daily_images_used: u32,
    pub proxy_ready: bool,
    pub crag_license_ok: bool,
    pub bypass_crag_license_gate: bool,
    pub temp_unschedulable_until_ms: Option<u64>,
    pub temp_unschedulable_reason: Option<CompactString>,
    pub temp_park_live_authoritative: bool,
    pub plan_tier_override: Option<CompactString>,
    pub plan_tier_live_authoritative: bool,
    pub quota_override_live: Option<NodeQuotaOverride>,
    pub quota_override_live_authoritative: bool,
    pub active_hours_window_live: Option<ActiveHoursWindow>,
    pub active_hours_window_live_authoritative: bool,
    pub model_allowlist_live: Vec<CompactString>,
    pub model_allowlist_live_authoritative: bool,
    pub model_group_quotas: BTreeMap<CompactString, ModelGroupQuotaTelemetry>,
    pub dataplane_reported_model_group_quotas: bool,
    pub dataplane_reported_quota_5h: bool,
    pub dataplane_reported_quota_7d: bool,
    pub dataplane_reported_quota_fable: bool,
    pub has_spendable_credits_live: Option<bool>,
    pub codex_credits_expires_at_ms: Option<u64>,
    pub codex_credits_balance: Option<CompactString>,
    pub dataplane_reported_codex_credits: bool,
    pub external_in_flight: u32,
    pub runtime_capabilities: BTreeMap<String, bool>,
    pub worker_capability_overrides: BTreeMap<String, bool>,
    pub worker_capability_overrides_until_ms: u64,
    pub runtime_max_concurrency: Option<u32>,
    pub dataplane_reported_runtime_max_concurrency: bool,
    pub kernel_slots: Option<scheduler_proto::ipc::KernelSlots>,
    pub logged_overflow: Option<(u32, scheduler_proto::ipc::StickyOverflowLimit)>,
    pub cached_cfg_max_concurrency: Option<u32>,
    pub kernel_busy: bool,
    pub dataplane_reported_kernel_busy: bool,
    pub kernel_ready_slots: Option<u32>,
    pub kernel_ready_slots_until_ms: u64,

    pub in_flight: u32,
    pub live_leases: HashSet<LeaseId>,
    pub committed_leases: HashSet<LeaseId>,
    pub active_sessions: HashMap<ScopedSessionKey, u32>,
    pub active_session_machines: HashMap<ScopedSessionKey, CompactString>,
    pub active_session_parents: HashMap<ScopedSessionKey, ScopedSessionKey>,
    pub active_primary_sessions: HashMap<ScopedSessionKey, u32>,
    pub active_subagents: HashMap<ScopedSessionKey, u32>,
    pub held_seats: HashMap<ScopedSessionKey, HeldSeatEntry>,
    // Expiry includes temporarily active roots. LRU only indexes evictable seats.
    pub held_expiry: BTreeSet<(u64, ScopedSessionKey)>,
    pub idle_lru: BTreeSet<(u64, u64, ScopedSessionKey)>,
    pub online_roots: u32,
    pub rpm_ring: VecDeque<u64>,
    pub recent_sessions: SmallVec<[RecentStickSlot; 4]>,
    pub codex_recent_sessions: HashMap<ScopedSessionKey, HeldSeatEntry>,

    pub sink_seq: u64,
    pub sink_is_rate_limit: bool,
    pub sink_expires_at_ms: u64,
    pub permanent_unschedulable: bool,
    pub permanent_reason: Option<CompactString>,
    pub node_cooldown_until_ms: u64,
    pub node_cooldown_reason: Option<CompactString>,
    pub node_cooldown_step: u32,
    pub c_class_backoff_step: u32,
    pub first_byte_timeout_streak: u32,
    pub consecutive_failures: u32,
    pub consecutive_auth_failures: u32,
    pub anti_avalanche_soft_sinks: u32,
    pub model_cooldowns: HashMap<CompactString, ModelCooldownEntry>,
    pub codex_audio_unsupported_until: HashMap<CompactString, u64>,
    pub model_group_cooldowns: HashMap<CompactString, ModelCooldownEntry>,
    pub probe_in_flight: bool,
    pub last_probe_at_ms: u64,
    pub last_success_at_ms: u64,
    pub canary_until_ms: u64,

    pub transient_ban_until_ms: u64,
    pub transient_ban_cause: Option<TransientBanCause>,
    pub transient_ban_hold: Option<TransientBanHold>,
    pub ban_probe_lease: Option<LeaseId>,
    pub ban_last_probe_at_ms: u64,
    pub transient_ban_wait: Option<&'static str>,
}

const CODEX_RECENT_SESSION_MAX_ENTRIES: usize = 256;

pub const TRANSIENT_BAN_MS: u64 = 30_000;
pub const BAN_PROBE_MIN_INTERVAL_MS: u64 = 1_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransientBanHold {
    HalfOpen,
    Held(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransientBanPhase {
    Clear,
    /// `until_ms` is `Some` inside the fixed window, `None` when held or unresolved.
    Banned {
        until_ms: Option<u64>,
    },
    /// Dispatchable only as the single half-open probe.
    HalfOpen {
        probe_ready: bool,
    },
}

impl Default for NodeMutable {
    fn default() -> Self {
        Self {
            schedulable: true,
            unschedulable_reason: None,
            dataplane_locked_unschedulable: false,
            gemini_health: None,
            gemini_recheck: None,
            pending_gemini_test: None,
            credential_lock_generation: 0,
            gemini_operator_stop: None,
            active_hours_ok: true,
            quota_observed: [false; 2],
            quota_util_5h_pct: 0.0,
            quota_util_7d_pct: 0.0,
            quota_fable_util_7d_pct: 0.0,
            quota_reset_5h_at_ms: None,
            quota_reset_7d_at_ms: None,
            quota_reset_fable_7d_at_ms: None,
            quota_5h_fallback_expires_at_ms: None,
            quota_7d_fallback_expires_at_ms: None,
            quota_fable_7d_fallback_expires_at_ms: None,
            quota_sample_account: None,
            quota_samples: [None; 2],
            codex_5h_absent: false,
            quota_reading_sampled_ms: [None; 5],
            quota_future_clamps: Default::default(),
            quota_reading_origin: [QuotaOrigin::Copy; 5],
            codex_grant: None,
            quota_passive_gen: 0,
            codex_seed_pending: false,
            codex_held_week_sample_ms: None,
            host_memory_pressure: false,
            new_sessions_blocked: false,
            credential_rotated_at_ms: None,
            credential_epoch: 0,
            openai_degraded_restricted: false,
            restrict_images_on_degraded: false,
            openai_degraded: false,
            recovery_warmup_max_concurrency: None,
            recovery_warmup_until_ms: 0,
            codex_weight_reset_7d_at_ms: None,
            daily_sessions_used: 0,
            daily_images_used: 0,
            proxy_ready: true,
            crag_license_ok: true,
            bypass_crag_license_gate: false,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            temp_park_live_authoritative: false,
            plan_tier_override: None,
            plan_tier_live_authoritative: false,
            quota_override_live: None,
            quota_override_live_authoritative: false,
            active_hours_window_live: None,
            active_hours_window_live_authoritative: false,
            model_allowlist_live: Vec::new(),
            model_allowlist_live_authoritative: false,
            model_group_quotas: BTreeMap::new(),
            dataplane_reported_model_group_quotas: false,
            dataplane_reported_quota_5h: false,
            dataplane_reported_quota_7d: false,
            dataplane_reported_quota_fable: false,
            has_spendable_credits_live: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
            dataplane_reported_codex_credits: false,
            external_in_flight: 0,
            runtime_capabilities: BTreeMap::new(),
            worker_capability_overrides: BTreeMap::new(),
            worker_capability_overrides_until_ms: 0,
            runtime_max_concurrency: None,
            dataplane_reported_runtime_max_concurrency: false,
            kernel_slots: None,
            logged_overflow: None,
            cached_cfg_max_concurrency: None,
            kernel_busy: false,
            dataplane_reported_kernel_busy: false,
            kernel_ready_slots: None,
            kernel_ready_slots_until_ms: 0,
            in_flight: 0,
            live_leases: HashSet::new(),
            committed_leases: HashSet::new(),
            active_sessions: HashMap::new(),
            active_session_machines: HashMap::new(),
            active_session_parents: HashMap::new(),
            active_primary_sessions: HashMap::new(),
            active_subagents: HashMap::new(),
            held_seats: HashMap::new(),
            held_expiry: BTreeSet::new(),
            idle_lru: BTreeSet::new(),
            online_roots: 0,
            rpm_ring: VecDeque::new(),
            recent_sessions: SmallVec::new(),
            codex_recent_sessions: HashMap::new(),
            sink_seq: 0,
            sink_is_rate_limit: false,
            sink_expires_at_ms: 0,
            permanent_unschedulable: false,
            permanent_reason: None,
            node_cooldown_until_ms: 0,
            node_cooldown_reason: None,
            node_cooldown_step: 0,
            c_class_backoff_step: 0,
            first_byte_timeout_streak: 0,
            consecutive_failures: 0,
            consecutive_auth_failures: 0,
            anti_avalanche_soft_sinks: 0,
            model_cooldowns: HashMap::new(),
            codex_audio_unsupported_until: HashMap::new(),
            model_group_cooldowns: HashMap::new(),
            probe_in_flight: false,
            last_probe_at_ms: 0,
            last_success_at_ms: 0,
            canary_until_ms: 0,
            transient_ban_until_ms: 0,
            transient_ban_cause: None,
            transient_ban_hold: None,
            ban_probe_lease: None,
            ban_last_probe_at_ms: 0,
            transient_ban_wait: None,
        }
    }
}

impl NodeMutable {
    pub(crate) fn audio_unsupported(&self, model: &str, now_ms: u64) -> bool {
        self.codex_audio_unsupported_until
            .get(model)
            .is_some_and(|until| *until > now_ms)
    }

    pub(crate) fn clear_credential_lock(&mut self) {
        self.dataplane_locked_unschedulable = false;
        self.consecutive_auth_failures = 0;
        if self.gemini_health.is_none() {
            self.schedulable = self.gemini_operator_stop.is_none();
            self.unschedulable_reason = self.gemini_operator_stop.clone();
        }
    }

    /// Only telemetry latches observed before the verdict can recover on success.
    pub(crate) fn recover_gemini_inference_lock(&mut self, generation: u64) {
        if self.credential_lock_generation == generation
            && self.dataplane_locked_unschedulable
            && !self.permanent_unschedulable
            && matches!(
                self.unschedulable_reason.as_deref(),
                Some("auth_dead" | "auth_error")
            )
        {
            self.clear_credential_lock();
        }
    }

    pub(crate) fn gemini_needs_user_action(&self) -> bool {
        self.permanent_unschedulable
            || self.gemini_health.as_ref().is_some_and(|health| {
                matches!(health.status, "account_banned" | "reauth_required")
                    && health.next_probe_at_ms.is_none()
            })
            || (!self.schedulable
                && matches!(
                    self.unschedulable_reason.as_deref(),
                    Some(
                        "manual_off"
                            | "manual_disabled"
                            | "schedulable_false"
                            | "disabled"
                            | "account_suspended"
                            | "account_tos_disabled"
                            | "permanent_ban"
                            | "account_banned"
                            | "oauth_revoked"
                            | "reauth_required"
                            | "verification_required"
                            | "location_unsupported"
                            | "client_unsupported"
                            | "account_ineligible"
                    )
                ))
    }

    pub fn effective_reason(&self) -> Option<CompactString> {
        if let Some(health) = &self.gemini_health {
            if let Some(reason) = health.reason.as_deref().or(health.runtime_fault.as_deref()) {
                return Some(reason.into());
            }
        }
        self.unschedulable_reason.clone()
    }

    pub fn apply_transient_ban(&mut self, cause: TransientBanCause, now_ms: u64) {
        self.transient_ban_until_ms = now_ms.saturating_add(TRANSIENT_BAN_MS).max(1);
        self.transient_ban_cause = Some(cause);
        self.transient_ban_hold = None;
        self.ban_probe_lease = None;
        self.ban_last_probe_at_ms = 0;
        self.transient_ban_wait = None;
    }

    pub fn clear_transient_ban(&mut self) {
        self.transient_ban_until_ms = 0;
        self.transient_ban_cause = None;
        self.transient_ban_hold = None;
        self.ban_probe_lease = None;
        self.ban_last_probe_at_ms = 0;
        self.transient_ban_wait = None;
    }

    #[inline]
    pub fn has_transient_ban(&self) -> bool {
        self.transient_ban_until_ms != 0
    }

    #[inline]
    pub fn ban_probe_in_flight(&self) -> bool {
        self.ban_probe_lease
            .as_ref()
            .is_some_and(|l| self.live_leases.contains(l))
    }

    pub fn transient_ban_phase(&self, now_ms: u64) -> TransientBanPhase {
        if self.transient_ban_until_ms == 0 {
            return TransientBanPhase::Clear;
        }
        if now_ms < self.transient_ban_until_ms {
            return TransientBanPhase::Banned {
                until_ms: Some(self.transient_ban_until_ms),
            };
        }
        match self.transient_ban_hold {
            Some(TransientBanHold::HalfOpen) => TransientBanPhase::HalfOpen {
                probe_ready: !self.ban_probe_in_flight()
                    && (self.ban_last_probe_at_ms == 0
                        || now_ms.saturating_sub(self.ban_last_probe_at_ms)
                            >= BAN_PROBE_MIN_INTERVAL_MS),
            },
            Some(TransientBanHold::Held(_)) | None => TransientBanPhase::Banned { until_ms: None },
        }
    }

    #[inline]
    pub fn transient_ban_blocks_dispatch(&self, now_ms: u64) -> bool {
        !matches!(
            self.transient_ban_phase(now_ms),
            TransientBanPhase::Clear | TransientBanPhase::HalfOpen { probe_ready: true }
        )
    }

    pub fn note_reserved_for_transient_ban(&mut self, lease_id: &LeaseId, now_ms: u64) {
        if matches!(
            self.transient_ban_phase(now_ms),
            TransientBanPhase::HalfOpen { probe_ready: true }
        ) {
            self.ban_probe_lease = Some(lease_id.clone());
            self.ban_last_probe_at_ms = now_ms.max(1);
        }
    }

    #[inline]
    pub fn is_half_open_probe_lease(&self, lease_id: &LeaseId) -> bool {
        self.ban_probe_lease.as_ref() == Some(lease_id)
            && self.transient_ban_hold == Some(TransientBanHold::HalfOpen)
    }

    pub fn release_transient_ban_on_probe_success(&mut self, lease_id: &LeaseId) -> bool {
        if self.is_half_open_probe_lease(lease_id) {
            self.clear_transient_ban();
            return true;
        }
        false
    }
    #[inline]
    pub fn effective_crag_license_ok(&self) -> bool {
        self.crag_license_ok || self.bypass_crag_license_gate
    }

    #[inline]
    pub fn effective_schedulable(&self) -> bool {
        if let Some(health) = &self.gemini_health {
            return self.schedulable && health.available();
        }
        self.schedulable
            || (self.bypass_crag_license_gate
                && !self.dataplane_locked_unschedulable
                && is_crag_side_unschedulable_reason(self.unschedulable_reason.as_deref()))
    }

    #[inline]
    pub fn has_committed_in_flight(&self) -> bool {
        !self.committed_leases.is_empty()
    }

    pub fn compute_flags(&self) -> u16 {
        let mut f = 0u16;
        if self.quota_observed[0] {
            f |= FLAG_QUOTA_5H_OBSERVED;
        }
        if self.quota_observed[1] {
            f |= FLAG_QUOTA_7D_OBSERVED;
        }
        if self.kernel_busy {
            f |= FLAG_KERNEL_BUSY;
        }
        if !self.effective_schedulable() {
            f |= FLAG_UNSCHEDULABLE;
        }
        if self.permanent_unschedulable {
            f |= FLAG_PERMANENT_BAN;
        }
        if !self.active_hours_ok {
            f |= FLAG_INACTIVE_HOURS;
        }
        if !self.proxy_ready {
            f |= FLAG_PROXY_NOT_READY;
        }
        if !self.effective_crag_license_ok() {
            f |= FLAG_LICENSE_INVALID;
        }
        if self.host_memory_pressure {
            f |= FLAG_HOST_MEM_PRESSURE;
        }
        if self.new_sessions_blocked {
            f |= FLAG_NEW_SESSIONS_BLOCKED;
        }
        if self.probe_in_flight {
            f |= FLAG_PROBE_IN_FLIGHT;
        }
        if self.sink_seq > 0 && self.sink_is_rate_limit {
            f |= FLAG_SINK_RATE_LIMIT;
        }
        if self.recovery_warmup_until_ms != 0
            && self.recovery_warmup_max_concurrency.is_some_and(|c| c > 0)
        {
            f |= FLAG_RECOVERY_WARMUP;
        }
        if !self.model_cooldowns.is_empty()
            || self.temp_unschedulable_until_ms.is_some()
            || self.temp_park_live_authoritative
            || !self.model_group_quotas.is_empty()
            || !self.model_group_cooldowns.is_empty()
            || self
                .gemini_health
                .as_ref()
                .is_some_and(|h| !h.groups.is_empty())
            || self.quota_override_live.is_some()
            || !self.model_allowlist_live.is_empty()
            || self.active_hours_window_live.is_some()
            || self.transient_ban_until_ms != 0
            || self.has_spendable_credits_live == Some(true)
            || self.quota_5h_fallback_expires_at_ms.is_some()
            || self.quota_7d_fallback_expires_at_ms.is_some()
            || self.quota_fable_7d_fallback_expires_at_ms.is_some()
            || self.openai_degraded_restricted
            // The canary limit depends on the clock, which the packed word cannot hold.
            || self.canary_until_ms != 0
            || self.recovery_warmup_until_ms != 0
        {
            f |= FLAG_COLD_INSPECT;
        }
        f
    }

    pub fn codex_degraded(&self) -> bool {
        self.openai_degraded || self.openai_degraded_restricted
    }

    pub fn codex_weight_reset_ms(&self) -> Option<u64> {
        if self.codex_degraded() {
            return None;
        }
        self.quota_reset_7d_at_ms
            .or(self.codex_weight_reset_7d_at_ms)
    }

    pub fn cached_effective_max_u16(&self) -> u16 {
        let max_c = match (
            self.cached_cfg_max_concurrency,
            self.runtime_max_concurrency,
        ) {
            (Some(c), Some(r)) => c.min(r),
            (Some(c), None) => c,
            (None, Some(r)) => r,
            (None, None) => u16::MAX as u32,
        };
        max_c.min(u16::MAX as u32) as u16
    }

    pub fn sync_fast(&self, fast: &AtomicNodeFast) {
        fast.store_upper(
            self.external_in_flight.min(u16::MAX as u32) as u16,
            self.cached_effective_max_u16(),
            self.compute_flags(),
        );
        fast.active_sessions_count
            .store(self.online_root_count(), Ordering::Release);
        fast.active_primary_sessions_count
            .store(self.online_root_count(), Ordering::Release);
        let (occ_count, oldest_idle, earliest_exp) = self.held_seat_summary_unpruned();
        fast.occupied_seats_count
            .store(occ_count, Ordering::Release);
        fast.oldest_idle_held_ms
            .store(oldest_idle, Ordering::Release);
        fast.earliest_held_expiry_ms
            .store(earliest_exp, Ordering::Release);
        fast.rpm_count
            .store(self.rpm_ring.len() as u32, Ordering::Release);
        fast.rpm_oldest_ms.store(
            self.rpm_ring.front().copied().unwrap_or(0),
            Ordering::Release,
        );
        fast.node_cooldown_until_ms
            .store(self.node_cooldown_until_ms, Ordering::Release);
        fast.sink_seq.store(self.sink_seq, Ordering::Release);
        fast.sink_expires_at_ms
            .store(self.sink_expires_at_ms, Ordering::Release);
        fast.quota_5h_bps.store(
            (self.quota_util_5h_pct.clamp(0.0, 100.0) * 100.0).round() as u32,
            Ordering::Release,
        );
        fast.quota_7d_bps.store(
            (self.quota_util_7d_pct.clamp(0.0, 100.0) * 100.0).round() as u32,
            Ordering::Release,
        );
        fast.quota_fable_7d_bps.store(
            (self.quota_fable_util_7d_pct.clamp(0.0, 100.0) * 100.0).round() as u32,
            Ordering::Release,
        );
        fast.quota_reset_5h_at_ms
            .store(self.quota_reset_5h_at_ms.unwrap_or(0), Ordering::Release);
        fast.quota_reset_7d_at_ms
            .store(self.quota_reset_7d_at_ms.unwrap_or(0), Ordering::Release);
        fast.codex_weight_reset_ms
            .store(self.codex_weight_reset_ms().unwrap_or(0), Ordering::Release);
        fast.codex_degraded
            .store(self.codex_degraded(), Ordering::Release);
        fast.daily_sessions_used
            .store(self.daily_sessions_used, Ordering::Release);
        fast.kernel_full_until_ms
            .store(self.kernel_full_until_ms(), Ordering::Release);
        fast.last_success_at_ms
            .store(self.last_success_at_ms, Ordering::Release);
        let max_recent = self
            .recent_sessions
            .iter()
            .map(|r| r.last_seen_ms)
            .max()
            .unwrap_or(0);
        fast.last_recent_session_ms
            .store(max_recent, Ordering::Release);
        let soonest = self.compute_soonest_reset_unfiltered();
        fast.soonest_reset_at_ms
            .store(soonest.unwrap_or(0), Ordering::Release);
    }

    pub fn record_recent_session(
        &mut self,
        key: &ScopedSessionKey,
        machine_id: Option<&str>,
        last_seen_ms: u64,
        expires_at_ms: u64,
        fast: &AtomicNodeFast,
    ) {
        if key.session_id.is_empty() {
            return;
        }
        let mid = machine_id
            .filter(|s| !s.is_empty())
            .map(CompactString::from);
        if let Some(slot) = self.recent_sessions.iter_mut().find(|s| s.key == *key) {
            if mid.is_some() {
                slot.machine_id = mid;
            }
            slot.last_seen_ms = slot.last_seen_ms.max(last_seen_ms);
            slot.expires_at_ms = expires_at_ms;
        } else if self.recent_sessions.len() < 4 {
            self.recent_sessions.push(RecentStickSlot {
                key: key.clone(),
                machine_id: mid,
                last_seen_ms,
                expires_at_ms,
            });
        } else if let Some((min_idx, min_slot)) = self
            .recent_sessions
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.last_seen_ms)
        {
            if last_seen_ms >= min_slot.last_seen_ms {
                self.recent_sessions[min_idx] = RecentStickSlot {
                    key: key.clone(),
                    machine_id: mid,
                    last_seen_ms,
                    expires_at_ms,
                };
            }
        }
        let max_recent = self
            .recent_sessions
            .iter()
            .map(|r| r.last_seen_ms)
            .max()
            .unwrap_or(0);
        fast.last_recent_session_ms
            .store(max_recent, Ordering::Release);
        let soonest = self.compute_soonest_reset_unfiltered();
        fast.soonest_reset_at_ms
            .store(soonest.unwrap_or(0), Ordering::Release);
    }

    pub fn remove_recent_session(&mut self, key: &ScopedSessionKey, fast: &AtomicNodeFast) {
        if let Some(pos) = self.recent_sessions.iter().position(|s| s.key == *key) {
            self.recent_sessions.swap_remove(pos);
            let max_recent = self
                .recent_sessions
                .iter()
                .map(|r| r.last_seen_ms)
                .max()
                .unwrap_or(0);
            fast.last_recent_session_ms
                .store(max_recent, Ordering::Release);
        }
        self.codex_recent_sessions.remove(key);
    }

    pub fn record_codex_recent_session(
        &mut self,
        key: &ScopedSessionKey,
        held_until_ms: u64,
        now_ms: u64,
    ) {
        if key.session_id.is_empty() || held_until_ms <= now_ms {
            return;
        }
        if self.codex_recent_sessions.len() >= 32 {
            self.prune_expired_codex_recent_sessions(now_ms);
        }
        if self.codex_recent_sessions.len() >= CODEX_RECENT_SESSION_MAX_ENTRIES
            && !self.codex_recent_sessions.contains_key(key)
            && let Some(oldest) = self
                .codex_recent_sessions
                .iter()
                .min_by_key(|(_, h)| h.held_until_ms)
                .map(|(k, _)| k.clone())
        {
            self.codex_recent_sessions.remove(&oldest);
        }
        self.codex_recent_sessions.insert(
            key.clone(),
            HeldSeatEntry {
                last_seen_ms: now_ms,
                held_until_ms,
                is_primary: true,
            },
        );
    }

    pub fn remove_codex_recent_session(&mut self, session_id: &str) {
        self.codex_recent_sessions
            .retain(|k, _| k.session_id != session_id);
    }

    pub fn clear_codex_recent_sessions(&mut self) {
        self.codex_recent_sessions.clear();
    }

    pub fn apply_telemetry(&mut self, upd: &NodeTelemetryUpdate) -> bool {
        self.apply_telemetry_scoped(upd, false, TelemetrySource::Full)
    }

    pub fn apply_telemetry_scoped(
        &mut self,
        upd: &NodeTelemetryUpdate,
        control_plane_only: bool,
        source: TelemetrySource,
    ) -> bool {
        self.apply_telemetry_scoped_at(upd, control_plane_only, source, crate::now_ms())
    }

    fn apply_telemetry_scoped_at(
        &mut self,
        upd: &NodeTelemetryUpdate,
        control_plane_only: bool,
        source: TelemetrySource,
        now_ms: u64,
    ) -> bool {
        let mut became_freer = false;
        let prev_eff_sched = self.effective_schedulable();
        let prev_eff_lic = self.effective_crag_license_ok();

        if self.gemini_health.is_none()
            && source != TelemetrySource::DataPlane
            && upd.node_key.starts_with("gemini_env:")
        {
            if upd.schedulable == Some(true) {
                self.gemini_operator_stop = None;
            } else if upd.schedulable == Some(false) {
                let reason = upd
                    .unschedulable_reason
                    .as_ref()
                    .and_then(|r| r.as_deref())
                    .unwrap_or("schedulable_false");
                if matches!(
                    reason,
                    "manual_off"
                        | "manual_disabled"
                        | "schedulable_false"
                        | "disabled"
                        | "account_suspended"
                        | "account_tos_disabled"
                ) || reason.contains("ban")
                {
                    self.gemini_operator_stop = Some(reason.into());
                }
            }
        }

        // A telemetry refresh cannot replace an explicit Reauth with a recoverable latch.
        let reauth_locked = self.dataplane_locked_unschedulable
            && self.unschedulable_reason.as_deref() == Some("reauth_required")
            && upd.node_key.starts_with("gemini_env:");
        if self.gemini_health.is_some() {
            if source != TelemetrySource::DataPlane {
                if let Some(enabled) = upd.schedulable {
                    self.schedulable = enabled;
                    self.unschedulable_reason = upd.unschedulable_reason.clone().flatten();
                }
            }
        } else if control_plane_only {
            // Lock out ControlPlane `schedulable=true` only when DataPlane set the lock; ControlPlane-set auth reasons stay clearable.
            let dp_locked = self.dataplane_locked_unschedulable;
            if let Some(v) = upd.schedulable {
                if !v {
                    self.schedulable = false;
                } else if !dp_locked {
                    if !self.schedulable {
                        became_freer = true;
                    }
                    self.schedulable = true;
                }
            }
            if !dp_locked {
                if let Some(reason) = &upd.unschedulable_reason {
                    self.unschedulable_reason = reason.clone();
                }
            }
        } else if !reauth_locked {
            if let Some(v) = upd.schedulable {
                if v && !self.schedulable {
                    became_freer = true;
                }
                self.schedulable = v;
            }
            if let Some(reason) = &upd.unschedulable_reason {
                self.unschedulable_reason = reason.clone();
            }
            if source == TelemetrySource::DataPlane {
                if upd.schedulable == Some(false)
                    && is_dataplane_hard_unschedulable_reason(self.unschedulable_reason.as_deref())
                {
                    self.dataplane_locked_unschedulable = true;
                } else if upd.schedulable == Some(true) {
                    self.dataplane_locked_unschedulable = false;
                    self.consecutive_auth_failures = 0;
                }
            }
            if self.dataplane_locked_unschedulable
                && (upd.schedulable == Some(false) || upd.unschedulable_reason.is_some())
            {
                self.credential_lock_generation = self.credential_lock_generation.wrapping_add(1);
            }
        }

        if let Some(v) = upd.active_hours_ok {
            if v && !self.active_hours_ok {
                became_freer = true;
            }
            self.active_hours_ok = v;
        }
        let has_5h_quota_upd = upd.quota_util_5h_pct.is_some()
            || upd.quota_reset_5h_at_ms.is_some()
            || upd.quota_5h_fallback_expires_at_ms.is_some();
        let has_7d_quota_upd = upd.quota_util_7d_pct.is_some()
            || upd.quota_reset_7d_at_ms.is_some()
            || upd.quota_7d_fallback_expires_at_ms.is_some();
        let has_fable_quota_upd = upd.quota_fable_util_7d_pct.is_some()
            || upd.quota_reset_fable_7d_at_ms.is_some()
            || upd.quota_fable_7d_fallback_expires_at_ms.is_some();
        if source == TelemetrySource::DataPlane {
            if has_5h_quota_upd {
                self.dataplane_reported_quota_5h = true;
            }
            if has_7d_quota_upd {
                self.dataplane_reported_quota_7d = true;
            }
            if has_fable_quota_upd {
                self.dataplane_reported_quota_fable = true;
            }
        }
        let is_gemini = upd.node_key.starts_with("gemini_env:");
        let allow_5h = !control_plane_only || (is_gemini && !self.dataplane_reported_quota_5h);
        let allow_7d = !control_plane_only || (is_gemini && !self.dataplane_reported_quota_7d);
        let allow_fable =
            !control_plane_only || (is_gemini && !self.dataplane_reported_quota_fable);
        if allow_5h {
            if let Some(v) = upd.quota_util_5h_pct {
                if v < self.quota_util_5h_pct {
                    became_freer = true;
                }
                self.quota_util_5h_pct = v.clamp(0.0, 100.0);
                self.quota_observed[0] = v.is_finite() && !upd.codex_5h_absent;
                self.quota_5h_fallback_expires_at_ms = None;
            }
            if let Some(v) = &upd.quota_reset_5h_at_ms {
                self.quota_reset_5h_at_ms = *v;
                if v.is_some() {
                    self.quota_5h_fallback_expires_at_ms = None;
                }
            }
            if let Some(exp) = upd.quota_5h_fallback_expires_at_ms.filter(|&e| e > 0)
                && !self.quota_reset_5h_at_ms.is_some_and(|r| r > now_ms)
            {
                self.quota_reset_5h_at_ms = None;
                self.quota_5h_fallback_expires_at_ms = Some(exp);
            }
        }
        if allow_7d {
            if let Some(v) = upd.quota_util_7d_pct {
                if v < self.quota_util_7d_pct {
                    became_freer = true;
                }
                self.quota_util_7d_pct = v.clamp(0.0, 100.0);
                self.quota_observed[1] = v.is_finite();
                self.quota_7d_fallback_expires_at_ms = None;
            }
            if let Some(v) = &upd.quota_reset_7d_at_ms {
                self.quota_reset_7d_at_ms = *v;
                if v.is_some() {
                    self.quota_7d_fallback_expires_at_ms = None;
                }
            }
            if let Some(exp) = upd.quota_7d_fallback_expires_at_ms.filter(|&e| e > 0)
                && !self.quota_reset_7d_at_ms.is_some_and(|r| r > now_ms)
            {
                self.quota_reset_7d_at_ms = None;
                self.quota_7d_fallback_expires_at_ms = Some(exp);
            }
        }
        if allow_fable {
            if let Some(v) = upd.quota_fable_util_7d_pct {
                if v < self.quota_fable_util_7d_pct {
                    became_freer = true;
                }
                self.quota_fable_util_7d_pct = v.clamp(0.0, 100.0);
                self.quota_fable_7d_fallback_expires_at_ms = None;
            }
            if let Some(v) = &upd.quota_reset_fable_7d_at_ms {
                self.quota_reset_fable_7d_at_ms = *v;
                if v.is_some() {
                    self.quota_fable_7d_fallback_expires_at_ms = None;
                }
            }
            if let Some(exp) = upd.quota_fable_7d_fallback_expires_at_ms.filter(|&e| e > 0)
                && !self.quota_reset_fable_7d_at_ms.is_some_and(|r| r > now_ms)
            {
                self.quota_reset_fable_7d_at_ms = None;
                self.quota_fable_7d_fallback_expires_at_ms = Some(exp);
            }
        }
        if let Some(v) = upd.host_memory_pressure {
            if !v && self.host_memory_pressure {
                became_freer = true;
            }
            self.host_memory_pressure = v;
        }
        if source != TelemetrySource::DataPlane
            && let Some(v) = upd.credential_rotated_at_ms
        {
            self.credential_rotated_at_ms = Some(v);
        }
        if !control_plane_only {
            if let Some(v) = upd.new_sessions_blocked {
                if !v && self.new_sessions_blocked {
                    became_freer = true;
                }
                self.new_sessions_blocked = v;
            }
            if let Some(v) = upd.daily_sessions_used {
                if v < self.daily_sessions_used {
                    became_freer = true;
                }
                self.daily_sessions_used = v;
            }
        }
        if let Some(v) = upd.daily_images_used {
            if v < self.daily_images_used {
                became_freer = true;
            }
            self.daily_images_used = v;
        }
        if let Some(v) = upd.proxy_ready {
            if v && !self.proxy_ready {
                became_freer = true;
            }
            self.proxy_ready = v;
        }
        if let Some(v) = upd.crag_license_ok {
            if v && !self.crag_license_ok {
                became_freer = true;
            }
            self.crag_license_ok = v;
        }
        let allow_temp_park = if control_plane_only {
            let incoming_reason = upd
                .temp_unschedulable_reason
                .as_ref()
                .and_then(|o| o.as_deref());
            let kernel_park_yields = self.temp_unschedulable_reason.as_deref()
                == Some(crate::health::KERNEL_LOCAL_COOLDOWN_SIGNATURE)
                && (self
                    .temp_unschedulable_until_ms
                    .is_some_and(|until| until <= now_ms)
                    || matches!(
                        upd.temp_unschedulable_until_ms,
                        Some(Some(until)) if until > now_ms
                    ));
            let existing_is_quota_park = self.temp_unschedulable_until_ms.is_some()
                && !kernel_park_yields
                && is_quota_park_reason(self.temp_unschedulable_reason.as_deref());
            !is_quota_park_reason(incoming_reason) && !existing_is_quota_park
        } else {
            true
        };
        if allow_temp_park {
            if let Some(v) = &upd.temp_unschedulable_until_ms {
                self.temp_park_live_authoritative = true;
                let normalized = match v {
                    None | Some(0) => None,
                    Some(until) => Some(*until),
                };
                if normalized.is_none() && self.temp_unschedulable_until_ms.is_some() {
                    became_freer = true;
                } else if let Some(until) = normalized {
                    if self
                        .temp_unschedulable_until_ms
                        .map(|prev| prev > until)
                        .unwrap_or(false)
                    {
                        became_freer = true;
                    }
                }
                self.temp_unschedulable_until_ms = normalized;
            }
            if let Some(v) = &upd.temp_unschedulable_reason {
                if v.is_none() && self.temp_unschedulable_reason.is_some() {
                    became_freer = true;
                }
                self.temp_unschedulable_reason = v.clone();
            }
        }
        if let Some(v) = &upd.plan_tier {
            self.plan_tier_live_authoritative = true;
            self.plan_tier_override = v.clone();
            became_freer = true;
        }
        if let Some(v) = &upd.quota_override {
            self.quota_override_live_authoritative = true;
            self.quota_override_live = v.clone();
            became_freer = true;
        }
        if let Some(v) = &upd.active_hours_window {
            self.active_hours_window_live_authoritative = true;
            self.active_hours_window_live = v.clone();
            became_freer = true;
        }
        if let Some(v) = &upd.model_allowlist {
            self.model_allowlist_live_authoritative = true;
            self.model_allowlist_live = v.clone().unwrap_or_default();
            became_freer = true;
        }
        if let Some(v) = upd.openai_degraded {
            self.openai_degraded = v;
        }
        if let Some(ms) = upd.codex_weight_reset_7d_at_ms {
            self.codex_weight_reset_7d_at_ms = (ms > 0).then_some(ms);
        }
        if let Some(v) = upd.openai_degraded_restricted {
            if self.openai_degraded_restricted && !v {
                became_freer = true;
            }
            self.openai_degraded_restricted = v;
        }
        if let Some(pause) = upd.restrict_images_on_degraded {
            became_freer |=
                self.openai_degraded_restricted && self.restrict_images_on_degraded && !pause;
            self.restrict_images_on_degraded = pause;
        }
        if let Some(warmup_opt) = &upd.openai_recovery_warmup {
            let prev = (
                self.recovery_warmup_max_concurrency,
                self.recovery_warmup_until_ms,
            );
            match warmup_opt {
                Some(w) if w.max_concurrency > 0 && w.until_ms > 0 => {
                    self.recovery_warmup_max_concurrency = Some(w.max_concurrency);
                    self.recovery_warmup_until_ms = w.until_ms;
                    if prev.0.is_some_and(|p| w.max_concurrency > p)
                        || (prev.1 > 0 && w.until_ms < prev.1)
                    {
                        became_freer = true;
                    }
                }
                _ => {
                    if self.recovery_warmup_until_ms > 0 && !self.codex_degraded() {
                        became_freer = true;
                    }
                    self.recovery_warmup_max_concurrency = None;
                    self.recovery_warmup_until_ms = 0;
                }
            }
        }
        if self.codex_degraded() {
            self.recovery_warmup_max_concurrency = None;
            self.recovery_warmup_until_ms = 0;
        }
        if let Some(groups) = &upd.model_group_quotas {
            if source == TelemetrySource::DataPlane {
                self.dataplane_reported_model_group_quotas = true;
            }
            if !control_plane_only || !self.dataplane_reported_model_group_quotas {
                for (group_key, quota) in groups {
                    let key = CompactString::from(group_key.as_str());
                    let was_blocked = self.model_group_quotas.get(&key).is_some_and(|prev| {
                        prev.exhausted
                            || prev.remaining_fraction.is_some_and(|r| r <= 0.0)
                            || prev.paused_until_ms.is_some()
                    });
                    let now_blocked = quota.exhausted
                        || quota.remaining_fraction.is_some_and(|r| r <= 0.0)
                        || quota.paused_until_ms.is_some();
                    if was_blocked && !now_blocked {
                        became_freer = true;
                    }
                    self.model_group_quotas.insert(key, quota.clone());
                }
            }
        }
        if upd.has_spendable_credits.is_some()
            || upd.codex_credits_expires_at_ms.is_some()
            || upd.codex_credits_balance.is_some()
        {
            let fetched = |expires: Option<u64>| {
                expires.and_then(|ms| ms.checked_sub(scheduler_proto::CODEX_CREDITS_TTL_MS))
            };
            let cp_raw = (source == TelemetrySource::ControlPlane)
                .then(|| {
                    upd.codex_credits_sampled_at_ms
                        .or_else(|| fetched(upd.codex_credits_expires_at_ms.flatten()))
                })
                .flatten();
            // Heartbeat re-reads storage; its first future stamp cannot outrank an already-observed data-plane reading.
            let skewed_tick =
                cp_raw.is_some_and(|at| at > now_ms) && self.dataplane_reported_codex_credits;
            let cp_credits_at =
                cp_raw.map(|at| FutureClamp::apply(&mut self.quota_future_clamps[2], at, now_ms));
            let allow_credits = if source == TelemetrySource::DataPlane {
                self.dataplane_reported_codex_credits = true;
                true
            } else if let Some(at) = cp_credits_at {
                let held = self.quota_reading_sampled_ms[2]
                    .or_else(|| fetched(self.codex_credits_expires_at_ms));
                !skewed_tick && incoming_wins(Some(at), held, now_ms)
            } else {
                !control_plane_only
                    || (!self.dataplane_reported_codex_credits
                        && self.quota_reading_sampled_ms[2].is_none())
            };
            if allow_credits {
                let prev_spendable = self.has_spendable_credits_live == Some(true);
                if let Some(v) = upd.has_spendable_credits {
                    self.has_spendable_credits_live = Some(v);
                }
                if let Some(v) = &upd.codex_credits_expires_at_ms {
                    self.codex_credits_expires_at_ms = v.filter(|ms| *ms > 0);
                }
                if let Some(v) = &upd.codex_credits_balance {
                    self.codex_credits_balance = v.clone();
                }
                if let Some(at) = cp_credits_at {
                    self.quota_reading_sampled_ms[2] = Some(at);
                    self.quota_reading_origin[2] = QuotaOrigin::Copy;
                    if self.codex_credits_expires_at_ms.is_some() {
                        self.codex_credits_expires_at_ms =
                            Some(at.saturating_add(scheduler_proto::CODEX_CREDITS_TTL_MS));
                    }
                }
                if !prev_spendable
                    && self.has_spendable_credits_live == Some(true)
                    && self.codex_credits_expires_at_ms.is_some_and(|ms| ms > 0)
                {
                    became_freer = true;
                }
            }
        }
        if let Some(v) = upd.external_in_flight {
            if v < self.external_in_flight {
                became_freer = true;
            }
            self.external_in_flight = v;
        }
        if let Some(caps) = &upd.runtime_capabilities {
            let mut caps = caps.clone();
            caps.extend(self.worker_capability_overrides.clone());
            if caps
                .iter()
                .any(|(k, &v)| v && !self.runtime_capabilities.get(k).copied().unwrap_or(false))
            {
                became_freer = true;
            }
            self.runtime_capabilities = caps;
        }
        if !upd.worker_capability_overrides.is_empty() {
            self.worker_capability_overrides_until_ms = now_ms.saturating_add(
                upd.worker_capability_ttl_ms
                    .unwrap_or(DEFAULT_KERNEL_HEALTH_WINDOW_MS),
            );
        }
        for (key, &supported) in &upd.worker_capability_overrides {
            self.worker_capability_overrides
                .insert(key.clone(), supported);
            let prev = self.runtime_capabilities.insert(key.clone(), supported);
            became_freer |= supported && prev != Some(true);
        }
        if let Some(add_caps) = &upd.runtime_capabilities_add {
            for (k, &v) in add_caps {
                if v && !self.runtime_capabilities.contains_key(k) {
                    self.runtime_capabilities.insert(k.clone(), true);
                    became_freer = true;
                }
            }
        }
        if let Some(v) = &upd.runtime_max_concurrency {
            if source == TelemetrySource::DataPlane {
                self.dataplane_reported_runtime_max_concurrency = true;
            }
            if !control_plane_only || !self.dataplane_reported_runtime_max_concurrency {
                let prev = self.runtime_max_concurrency;
                self.runtime_max_concurrency = *v;
                match (prev, *v) {
                    (Some(_), None) => became_freer = true,
                    (Some(old), Some(new)) if new > old => became_freer = true,
                    _ => {}
                }
            }
        }
        if let Some(slots) = upd.kernel_slots {
            became_freer |= self
                .kernel_slots
                .is_some_and(|old| slots.running > old.running);
            self.kernel_slots = Some(slots);
        }
        if let Some(v) = upd.kernel_busy {
            if source == TelemetrySource::DataPlane {
                self.dataplane_reported_kernel_busy = true;
            }
            if !control_plane_only || !self.dataplane_reported_kernel_busy {
                if !v && self.kernel_busy {
                    became_freer = true;
                }
                self.kernel_busy = v;
            }
        }
        if !control_plane_only && let Some(slots) = upd.kernel_ready_slots {
            // A partial telemetry batch must never extend a previous zero reading.
            let was_full = self.kernel_ready_slots_at(now_ms) == Some(0);
            self.kernel_ready_slots = slots;
            self.kernel_ready_slots_until_ms = slots.map_or(0, |_| {
                now_ms.saturating_add(
                    upd.kernel_ready_slots_ttl_ms
                        .unwrap_or(DEFAULT_KERNEL_HEALTH_WINDOW_MS),
                )
            });
            became_freer |= was_full && self.kernel_ready_slots_at(now_ms) != Some(0);
        }
        if (!prev_eff_sched && self.effective_schedulable())
            || (!prev_eff_lic && self.effective_crag_license_ok())
        {
            became_freer = true;
        }
        became_freer
    }

    pub fn prune_expired_held_seats(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        while let Some((expiry, key)) = self.held_expiry.first() {
            if *expiry > now_ms {
                break;
            }
            let key = key.clone();
            self.remove_held_seat(&key);
            changed = true;
        }
        changed
    }

    pub(crate) fn set_idle(&mut self, key: &ScopedSessionKey, idle: bool) {
        let Some(seat) = self.held_seats.get(key) else {
            return;
        };
        let entry = (seat.last_seen_ms, seat.held_until_ms, key.clone());
        if idle {
            self.idle_lru.insert(entry);
        } else {
            self.idle_lru.remove(&entry);
        }
    }

    pub(crate) fn begin_root_turn(&mut self, root: &ScopedSessionKey) {
        if !self.has_online_root(root) {
            self.online_roots += 1;
            self.set_idle(root, false);
        }
    }

    pub(crate) fn end_root_turn(&mut self, root: &ScopedSessionKey) {
        if !self.has_online_root(root) {
            self.online_roots -= 1;
            self.set_idle(root, self.can_be_idle(root));
        }
    }

    pub(crate) fn can_be_idle(&self, key: &ScopedSessionKey) -> bool {
        !self.has_online_root(key) && !self.active_session_parents.contains_key(key)
    }

    pub(crate) fn rebuild_held_indexes(&mut self) {
        self.held_expiry.clear();
        self.idle_lru.clear();
        for (key, seat) in &self.held_seats {
            self.held_expiry.insert((seat.held_until_ms, key.clone()));
            if self.can_be_idle(key) {
                self.idle_lru
                    .insert((seat.last_seen_ms, seat.held_until_ms, key.clone()));
            }
        }
    }

    pub fn prune_expired_codex_recent_sessions(&mut self, now_ms: u64) -> bool {
        let before = self.codex_recent_sessions.len();
        if before == 0 {
            return false;
        }
        self.codex_recent_sessions
            .retain(|_, h| h.held_until_ms > now_ms);
        self.codex_recent_sessions.len() != before
    }

    pub fn upsert_held_seat(
        &mut self,
        session_key: ScopedSessionKey,
        is_primary: bool,
        now_ms: u64,
        hold_ttl_ms: u64,
    ) {
        if hold_ttl_ms == 0 || session_key.session_id.is_empty() {
            return;
        }
        self.prune_expired_held_seats(now_ms);
        let held_until_ms = now_ms.saturating_add(hold_ttl_ms);
        let mut seat = HeldSeatEntry {
            last_seen_ms: now_ms,
            held_until_ms,
            is_primary,
        };
        if let Some(previous) = self.held_seats.get(&session_key) {
            seat.last_seen_ms = seat.last_seen_ms.max(previous.last_seen_ms);
            seat.held_until_ms = seat.held_until_ms.max(previous.held_until_ms);
            seat.is_primary |= previous.is_primary;
            self.remove_held_seat(&session_key);
        }
        self.held_expiry
            .insert((seat.held_until_ms, session_key.clone()));
        self.held_seats.insert(session_key.clone(), seat);
        if self.can_be_idle(&session_key) {
            self.set_idle(&session_key, true);
        }
    }

    pub fn remove_held_seat(&mut self, session_key: &ScopedSessionKey) -> bool {
        self.set_idle(session_key, false);
        let Some(seat) = self.held_seats.remove(session_key) else {
            return false;
        };
        self.held_expiry
            .remove(&(seat.held_until_ms, session_key.clone()));
        true
    }

    pub fn has_online_root(&self, key: &ScopedSessionKey) -> bool {
        self.active_primary_sessions.contains_key(key) || self.active_subagents.contains_key(key)
    }

    pub fn has_seat_for(&self, session_key: &ScopedSessionKey, now_ms: u64) -> bool {
        self.has_online_root(session_key) || self.has_held_seat_for(session_key, now_ms)
    }

    pub(crate) fn has_held_seat_for(&self, session_key: &ScopedSessionKey, now_ms: u64) -> bool {
        self.held_seats
            .get(session_key)
            .is_some_and(|h| h.held_until_ms > now_ms)
    }

    pub fn online_root_count(&self) -> u32 {
        self.online_roots
    }

    // Dry-run reads cannot prune; only visit the expired prefix.
    fn expired_idle_count(&self, now_ms: u64) -> u32 {
        self.held_expiry
            .iter()
            .take_while(|(expiry, _)| *expiry <= now_ms)
            .filter(|(_, key)| self.can_be_idle(key))
            .count() as u32
    }

    pub fn occupied_seat_count_at(&self, now_ms: u64) -> u32 {
        self.online_roots + self.idle_lru.len() as u32 - self.expired_idle_count(now_ms)
    }

    pub fn oldest_idle_held_last_seen_ms(&self, now_ms: u64) -> u64 {
        self.idle_lru
            .iter()
            .find(|(_, end, _)| *end > now_ms)
            .map_or(0, |entry| entry.0)
    }

    fn oldest_idle_key(&self, now_ms: u64) -> Option<&ScopedSessionKey> {
        self.idle_lru
            .iter()
            .find(|(_, end, _)| *end > now_ms)
            .map(|entry| &entry.2)
    }

    pub fn has_evictable_idle_held_seat(&self, now_ms: u64) -> bool {
        self.oldest_idle_key(now_ms).is_some()
    }

    pub fn evict_oldest_idle_held_seat(&mut self, now_ms: u64) -> Option<ScopedSessionKey> {
        let victim = self.oldest_idle_key(now_ms)?.clone();
        self.remove_held_seat(&victim);
        Some(victim)
    }

    fn held_seat_summary_unpruned(&self) -> (u32, u64, u64) {
        (
            self.online_roots + self.idle_lru.len() as u32,
            self.idle_lru.first().map_or(0, |entry| entry.0),
            self.held_expiry.first().map_or(0, |entry| entry.0),
        )
    }

    pub fn prune_rpm(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(60_000);
        while let Some(&front) = self.rpm_ring.front() {
            if front < cutoff {
                self.rpm_ring.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn effective_in_flight(&self) -> u32 {
        self.in_flight.saturating_add(self.external_in_flight)
    }

    pub fn effective_max_concurrency(&self, cap: &NodeCapacityConfig) -> u32 {
        match self.runtime_max_concurrency {
            Some(rt_max) => cap.max_concurrency.min(rt_max),
            None => cap.max_concurrency,
        }
    }

    pub fn usable_overflow(&self, node: &scheduler_proto::BackendNodeConfig) -> u32 {
        let cap = &node.capacity;
        self.runtime_max_concurrency
            .into_iter()
            .chain(self.kernel_slots.map(|k| k.running))
            .min()
            .or((node.node_type == NodeType::GeminiEnv).then_some(cap.max_concurrency))
            .map_or(cap.sticky_overflow, |rt| {
                cap.sticky_overflow
                    .min(rt.saturating_sub(cap.max_concurrency))
            })
    }

    pub fn active_recovery_warmup_at(&self, now_ms: u64) -> Option<u32> {
        if self.recovery_warmup_until_ms > now_ms {
            self.recovery_warmup_max_concurrency.filter(|&c| c > 0)
        } else {
            None
        }
    }

    pub fn usable_overflow_at(
        &self,
        node: &scheduler_proto::BackendNodeConfig,
        now_ms: u64,
    ) -> u32 {
        if self.canary_until_ms > now_ms || self.active_recovery_warmup_at(now_ms).is_some() {
            0
        } else {
            self.usable_overflow(node)
        }
    }

    pub fn overflow_limit(
        &self,
        node: &scheduler_proto::BackendNodeConfig,
    ) -> Option<scheduler_proto::ipc::StickyOverflowLimit> {
        use scheduler_proto::ipc::StickyOverflowLimit as Limit;
        let cap = &node.capacity;
        if self.usable_overflow(node) >= cap.sticky_overflow {
            return None;
        }
        let wanted = cap.max_concurrency.saturating_add(cap.sticky_overflow);
        Some(match self.kernel_slots {
            Some(k) if k.planned < wanted => Limit::KernelCapacity,
            Some(k) if k.running >= wanted => Limit::KernelPressure,
            None if node.node_type == NodeType::GeminiEnv
                && self.runtime_max_concurrency == Some(GEMINI_KERNEL_LIMIT) =>
            {
                Limit::KernelCapacity
            }
            _ => Limit::KernelNotReloaded,
        })
    }

    pub fn log_overflow_limit(&mut self, node: &scheduler_proto::BackendNodeConfig) {
        let usable = self.usable_overflow(node);
        let state = self.overflow_limit(node).map(|limit| (usable, limit));
        if self.logged_overflow == state {
            return;
        }
        self.logged_overflow = state;
        let configured = node.capacity.sticky_overflow;
        match state {
            Some((_, reason)) => tracing::warn!(
                node = %node.node_key, configured, usable, ?reason,
                max_concurrency = node.capacity.max_concurrency,
                kernel_slots = ?self.kernel_slots,
                kernel_max = ?self.runtime_max_concurrency,
                "returning sessions get fewer extra requests than configured"
            ),
            None => tracing::info!(
                node = %node.node_key, configured,
                "returning sessions can use every configured extra request"
            ),
        }
    }

    pub fn effective_max_concurrency_at(&self, cap: &NodeCapacityConfig, now_ms: u64) -> u32 {
        let mut limit = self.effective_max_concurrency(cap);
        if let Some(warmup_cap) = self.active_recovery_warmup_at(now_ms) {
            limit = limit.min(warmup_cap);
        }
        if limit > 1 && self.canary_until_ms > now_ms {
            1
        } else {
            limit
        }
    }

    pub fn effective_quota_5h_reset_at_ms(&self) -> Option<u64> {
        self.quota_reset_5h_at_ms
            .filter(|&r| r > 0)
            .or_else(|| self.quota_5h_fallback_expires_at_ms.filter(|&e| e > 0))
    }

    pub fn effective_quota_7d_reset_at_ms(&self) -> Option<u64> {
        self.quota_reset_7d_at_ms
            .filter(|&r| r > 0)
            .or_else(|| self.quota_7d_fallback_expires_at_ms.filter(|&e| e > 0))
    }

    pub fn effective_quota_fable_7d_reset_at_ms(&self) -> Option<u64> {
        self.quota_reset_fable_7d_at_ms
            .filter(|&r| r > 0)
            .or_else(|| {
                self.quota_fable_7d_fallback_expires_at_ms
                    .filter(|&e| e > 0)
            })
    }

    pub fn effective_quota_5h_pct(&self, now_ms: u64) -> f32 {
        if self
            .effective_quota_5h_reset_at_ms()
            .is_some_and(|reset| reset <= now_ms)
        {
            0.0
        } else {
            self.quota_util_5h_pct
        }
    }

    pub fn effective_quota_7d_pct(&self, now_ms: u64) -> f32 {
        if self
            .effective_quota_7d_reset_at_ms()
            .is_some_and(|reset| reset <= now_ms)
        {
            0.0
        } else {
            self.quota_util_7d_pct
        }
    }

    pub fn effective_quota_fable_7d_pct(&self, now_ms: u64) -> f32 {
        if self
            .effective_quota_fable_7d_reset_at_ms()
            .is_some_and(|reset| reset <= now_ms)
        {
            0.0
        } else {
            self.quota_fable_util_7d_pct
        }
    }

    pub fn max_quota_pct(&self) -> f32 {
        self.quota_util_5h_pct.max(self.quota_util_7d_pct)
    }

    pub fn effective_max_quota_pct(&self, now_ms: u64) -> f32 {
        self.effective_quota_5h_pct(now_ms)
            .max(self.effective_quota_7d_pct(now_ms))
    }

    pub fn recent_rpm_at(&self, now_ms: u64) -> u32 {
        let cutoff = now_ms.saturating_sub(60_000);
        self.rpm_ring.iter().filter(|&&ts| ts >= cutoff).count() as u32
    }

    pub fn compute_soonest_reset_at(&self, now_ms: u64) -> Option<u64> {
        let mut best: Option<u64> = None;
        for ts in [
            self.effective_quota_5h_reset_at_ms(),
            self.effective_quota_7d_reset_at_ms(),
            self.effective_quota_fable_7d_reset_at_ms(),
        ]
        .into_iter()
        .flatten()
        {
            if ts > now_ms {
                best = Some(match best {
                    Some(prev) => prev.min(ts),
                    None => ts,
                });
            }
        }
        for q in self.model_group_quotas.values() {
            if let Some(ts) = q.reset_at_ms.filter(|&t| t > now_ms) {
                best = Some(match best {
                    Some(prev) => prev.min(ts),
                    None => ts,
                });
            }
        }
        best
    }

    fn compute_soonest_reset_unfiltered(&self) -> Option<u64> {
        self.compute_soonest_reset_at(0)
    }

    #[inline]
    pub fn effective_sink_seq(&self, now_ms: u64) -> u64 {
        effective_sink_seq_at(self.sink_seq, self.sink_expires_at_ms, now_ms)
    }

    pub fn fresh_worker_capabilities(&self, now_ms: u64) -> Option<&BTreeMap<String, bool>> {
        (now_ms < self.worker_capability_overrides_until_ms)
            .then_some(&self.worker_capability_overrides)
    }

    pub(crate) fn kernel_ready_slots_at(&self, now_ms: u64) -> Option<u32> {
        self.kernel_ready_slots
            .filter(|_| now_ms < self.kernel_ready_slots_until_ms)
    }

    pub(crate) fn kernel_full_until_ms(&self) -> u64 {
        if self.kernel_ready_slots == Some(0) {
            self.kernel_ready_slots_until_ms
        } else {
            0
        }
    }

    pub fn snapshot_metrics_at(
        &self,
        cap: &NodeCapacityConfig,
        now_ms: u64,
    ) -> NodeMetricsSnapshot {
        NodeMetricsSnapshot {
            in_flight: self.effective_in_flight(),
            max_concurrency: self.effective_max_concurrency_at(cap, now_ms),
            account_in_flight: 0,
            account_max_concurrency: 0,
            active_sessions: self.online_root_count(),
            occupied_seats: self.occupied_seat_count_at(now_ms),
            oldest_idle_held_ms: self.oldest_idle_held_last_seen_ms(now_ms),
            max_sessions: cap.max_sessions,
            active_primary_sessions: self.online_root_count(),
            max_primary_sessions: cap.max_primary_sessions.unwrap_or(0),
            recent_rpm: self.recent_rpm_at(now_ms),
            max_rpm: cap.max_rpm.unwrap_or(0),
            quota_observed: (self.quota_observed[0]
                && self
                    .effective_quota_5h_reset_at_ms()
                    .is_none_or(|t| t > now_ms))
                || (self.quota_observed[1]
                    && self
                        .effective_quota_7d_reset_at_ms()
                        .is_none_or(|t| t > now_ms)),
            quota_util_5h_pct: self.effective_quota_5h_pct(now_ms),
            quota_util_7d_pct: self.effective_quota_7d_pct(now_ms),
            soonest_reset_at_ms: self.compute_soonest_reset_at(now_ms),
            sink_seq: self.effective_sink_seq(now_ms),
            kernel_busy: self.kernel_busy,
            kernel_slots_full: now_ms < self.kernel_full_until_ms(),
        }
    }

    pub fn snapshot_metrics(&self, cap: &NodeCapacityConfig) -> NodeMetricsSnapshot {
        let (occupied_seats, oldest_idle_held_ms, _) = self.held_seat_summary_unpruned();
        NodeMetricsSnapshot {
            in_flight: self.effective_in_flight(),
            max_concurrency: self.effective_max_concurrency(cap),
            account_in_flight: 0,
            account_max_concurrency: 0,
            active_sessions: self.online_root_count(),
            occupied_seats,
            oldest_idle_held_ms,
            max_sessions: cap.max_sessions,
            active_primary_sessions: self.online_root_count(),
            max_primary_sessions: cap.max_primary_sessions.unwrap_or(0),
            recent_rpm: self.rpm_ring.len() as u32,
            max_rpm: cap.max_rpm.unwrap_or(0),
            quota_observed: self.quota_observed.contains(&true),
            quota_util_5h_pct: self.quota_util_5h_pct,
            quota_util_7d_pct: self.quota_util_7d_pct,
            soonest_reset_at_ms: self.compute_soonest_reset_unfiltered(),
            sink_seq: self.sink_seq,
            kernel_busy: self.kernel_busy,
            kernel_slots_full: crate::now_ms() < self.kernel_full_until_ms(),
        }
    }
}

#[derive(Debug, Default)]
pub struct NodeRuntimeState {
    pub fast: AtomicNodeFast,
    pub inner: Mutex<NodeMutable>,
    pub(crate) pending_new_roots: AtomicU32,
    pub(crate) pending_balanced: AtomicU32,
    pub(crate) pending_root_wake: std::sync::OnceLock<std::sync::Arc<tokio::sync::Notify>>,
}

impl NodeRuntimeState {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn live_quota_reset_7d_at_ms(&self) -> Option<u64> {
        let (_, _, _, flags) = self.fast.load_packed();
        if (flags & FLAG_COLD_INSPECT) != 0 {
            self.inner.lock().quota_reset_7d_at_ms
        } else {
            self.fast.live_quota_reset_7d_at_ms()
        }
    }

    pub fn apply_telemetry_synced(&self, upd: &NodeTelemetryUpdate) -> bool {
        self.apply_telemetry_scoped_synced(upd, false, TelemetrySource::Full)
    }

    pub fn apply_telemetry_scoped_synced(
        &self,
        upd: &NodeTelemetryUpdate,
        control_plane_only: bool,
        source: TelemetrySource,
    ) -> bool {
        self.apply_telemetry_scoped_synced_at(
            upd,
            control_plane_only,
            source,
            crate::now_ms(),
            None,
        )
    }

    pub(crate) fn apply_telemetry_scoped_synced_at(
        &self,
        upd: &NodeTelemetryUpdate,
        control_plane_only: bool,
        source: TelemetrySource,
        now_ms: u64,
        account: Option<&CompactString>,
    ) -> bool {
        self.apply_telemetry_checked(upd, control_plane_only, source, now_ms, account, |_| true)
            .unwrap_or(false)
    }

    pub(crate) fn bind_codex_grant(
        &self,
        grant: &scheduler_proto::CodexGrant,
        now: u64,
        member_changed: bool,
    ) -> bool {
        let mut st = self.inner.lock();
        let mut refresh = false;
        if let Some(previous) = &st.codex_grant
            && (previous.version != grant.version
                || (previous.account_key != grant.account_key
                    && quota_account(&previous.account_key).is_some()))
        {
            refresh = grant.version > previous.version
                && !member_changed
                && grant.account_key == previous.account_key
                && grant.account_key.starts_with("openai:")
                && st.quota_util_7d_pct >= 100.0
                && st.effective_quota_7d_reset_at_ms().is_some_and(|r| r > now);
            st.codex_held_week_sample_ms = refresh.then(|| {
                st.codex_held_week_sample_ms
                    .or(st.quota_reading_sampled_ms[1])
                    .unwrap_or(0)
            });
            // Keep the passive frame counter monotonic across empty seeds so an in-flight ACK never matches the new occupant.
            st.quota_samples = [None; 2];
            st.codex_5h_absent = false;
            st.quota_reading_sampled_ms = [None; 5];
            st.quota_future_clamps = Default::default();
            st.quota_reading_origin = [QuotaOrigin::Copy; 5];
            st.quota_sample_account = None;
            st.codex_seed_pending = false;
            st.permanent_unschedulable = false;
            st.permanent_reason = None;
            st.node_cooldown_until_ms = 0;
            st.node_cooldown_reason = None;
            st.node_cooldown_step = 0;
            st.model_cooldowns.clear();
            st.model_group_cooldowns.clear();
            if st.dataplane_locked_unschedulable {
                st.clear_credential_lock();
            }
            st.quota_observed = [false, refresh];
            st.quota_util_5h_pct = 0.0;
            st.quota_reset_5h_at_ms = None;
            st.quota_5h_fallback_expires_at_ms = None;
            if !refresh {
                st.quota_util_7d_pct = 0.0;
                st.quota_reset_7d_at_ms = None;
                st.codex_weight_reset_7d_at_ms = None;
                st.quota_7d_fallback_expires_at_ms = None;
            }
            st.has_spendable_credits_live = None;
            st.codex_credits_balance = None;
            st.codex_credits_expires_at_ms = None;
            st.dataplane_reported_codex_credits = false;
            st.sync_fast(&self.fast);
        }
        st.codex_grant = Some(grant.clone());
        refresh
    }

    pub(crate) fn apply_telemetry_checked(
        &self,
        upd: &NodeTelemetryUpdate,
        control_plane_only: bool,
        source: TelemetrySource,
        now_ms: u64,
        account: Option<&CompactString>,
        still_current: impl FnOnce(&NodeMutable) -> bool,
    ) -> Option<bool> {
        let mut st = self.inner.lock();
        // Revalidate against live snapshot under lock; slot may have been reassigned while waiting.
        if !still_current(&st) {
            return None;
        }
        let official = upd.quota_official_probe == Some(true);
        let codex = upd.node_key.as_str().starts_with("codex_vm:");
        let dataplane = source == TelemetrySource::DataPlane && account.is_some();
        let passive = dataplane && !official;
        let mut switched = false;
        if let Some(account) = account
            && (codex || passive)
            && st.quota_sample_account.as_ref() != Some(account)
        {
            switched = codex
                && st
                    .quota_sample_account
                    .as_deref()
                    .and_then(quota_account)
                    .is_some();
            if switched || !codex {
                st.quota_samples = [None; 2];
                st.codex_5h_absent = false;
                st.quota_reading_sampled_ms = [None; 5];
                st.quota_future_clamps = Default::default();
                st.quota_reading_origin = [QuotaOrigin::Copy; 5];
            }
            if switched {
                st.codex_held_week_sample_ms = None;
                st.quota_observed = [false; 2];
                st.quota_util_5h_pct = 0.0;
                st.quota_util_7d_pct = 0.0;
                st.quota_reset_5h_at_ms = None;
                st.quota_reset_7d_at_ms = None;
                st.codex_weight_reset_7d_at_ms = None;
                st.quota_5h_fallback_expires_at_ms = None;
                st.quota_7d_fallback_expires_at_ms = None;
                st.has_spendable_credits_live = None;
                st.codex_credits_balance = None;
                st.codex_credits_expires_at_ms = None;
                st.dataplane_reported_codex_credits = false;
            }
            st.quota_sample_account = Some(account.clone());
        }

        let present = [
            upd.quota_util_5h_pct.is_some() || (!codex && upd.quota_reset_5h_at_ms.is_some()),
            upd.quota_util_7d_pct.is_some() || (!codex && upd.quota_reset_7d_at_ms.is_some()),
            upd.has_spendable_credits.is_some()
                || upd.codex_credits_expires_at_ms.is_some()
                || upd.codex_credits_balance.is_some(),
            codex && upd.quota_reset_5h_at_ms.is_some(),
            codex && upd.quota_reset_7d_at_ms.is_some(),
        ];
        let mut stamps = if passive {
            [Some(now_ms); 5]
        } else if codex && dataplane && official {
            let at = upd.quota_sampled_at_ms;
            let [r5, r7] = upd.codex_reset_sampled_at_ms.unwrap_or([at, at]);
            [at, at, upd.codex_credits_sampled_at_ms.or(at), r5, r7]
        } else if codex && !control_plane_only {
            let [five, seven] = upd.codex_window_sampled_at_ms.unwrap_or_default();
            let [r5, r7] = upd.codex_reset_sampled_at_ms.unwrap_or([five, seven]);
            [five, seven, None, r5, r7] // Control-plane credits are ordered by apply_telemetry_scoped_at.
        } else {
            [None; 5]
        };
        let order = if passive {
            scheduler_proto::codex_quota::SampleOrder::PassiveFrame
        } else {
            scheduler_proto::codex_quota::SampleOrder::Timestamp
        };
        if codex && official {
            for (memo, stored) in st
                .quota_future_clamps
                .iter_mut()
                .zip(upd.codex_quota_future.iter().cloned())
            {
                FutureClamp::restore(memo, stored);
            }
        }
        let mut skip = [false; 5];
        if let Some(held) = st.codex_held_week_sample_ms {
            // A reset-only response must neither retire nor extend a held spent week.
            let fresh = stamps[1]
                .map(|at| at.min(now_ms))
                .filter(|&at| !control_plane_only && at > held)
                .zip(upd.quota_util_7d_pct.filter(|p| (0.0..=100.0).contains(p)));
            let expired = st.effective_quota_7d_pct(now_ms) < 100.0;
            if expired || fresh.is_some_and(|(_, p)| p < 100.0) {
                if expired {
                    st.quota_observed[1] = false;
                    st.quota_util_7d_pct = 0.0;
                }
                st.quota_reset_7d_at_ms = None;
                st.codex_weight_reset_7d_at_ms = None;
                st.quota_7d_fallback_expires_at_ms = None;
                st.codex_held_week_sample_ms = None;
            } else {
                if let Some((at, _)) = fresh {
                    st.codex_held_week_sample_ms = Some(at);
                }
                skip[1] = present[1] || upd.quota_7d_fallback_expires_at_ms.is_some();
                skip[4] = present[4];
            }
        }
        let mut frame_counted = false;
        for (i, stamp) in stamps.iter_mut().enumerate() {
            if !present[i] || skip[i] {
                continue;
            }
            if i >= 3 && official && upd.codex_reset_sampled_at_ms.is_none() && skip[i - 3] {
                skip[i] = true;
                continue;
            }
            let Some(raw) = *stamp else { continue };
            let at = if passive {
                raw
            } else {
                FutureClamp::apply(&mut st.quota_future_clamps[i], raw, now_ms)
            };
            // Same-timestamp tie: a seed replaces a held value only when its origin is at least as committed.
            let field_order = match upd.codex_seed_origin {
                Some(origin) if origin.seed_wins_tie(st.quota_reading_origin[i]) => {
                    scheduler_proto::codex_quota::SampleOrder::PassiveFrame
                }
                Some(_) => scheduler_proto::codex_quota::SampleOrder::Timestamp,
                None => order,
            };
            if codex && !field_order.accepts(Some(at), st.quota_reading_sampled_ms[i], now_ms) {
                skip[i] = true;
                continue;
            }
            *stamp = Some(at);
            st.quota_reading_sampled_ms[i] = Some(at);
            if codex && passive && !frame_counted {
                st.quota_passive_gen += 1;
                frame_counted = true;
            }
            st.quota_reading_origin[i] = if passive {
                QuotaOrigin::Local(st.quota_passive_gen)
            } else {
                upd.codex_seed_origin.unwrap_or_default()
            };
        }
        let mut trimmed;
        let upd = if skip.contains(&true) {
            trimmed = upd.clone();
            if skip[0] {
                trimmed.quota_util_5h_pct = None;
                trimmed.quota_5h_fallback_expires_at_ms = None;
            }
            if skip[1] {
                trimmed.quota_util_7d_pct = None;
                trimmed.quota_7d_fallback_expires_at_ms = None;
            }
            if skip[3] {
                trimmed.quota_reset_5h_at_ms = None;
            }
            if skip[4] {
                trimmed.quota_reset_7d_at_ms = None;
            }
            if skip[2] {
                trimmed.has_spendable_credits = None;
                trimmed.codex_credits_expires_at_ms = None;
                trimmed.codex_credits_balance = None;
            }
            &trimmed
        } else {
            upd
        };
        let freer =
            st.apply_telemetry_scoped_at(upd, control_plane_only, source, now_ms) || switched;
        if codex && !control_plane_only && upd.quota_util_5h_pct.is_some() {
            st.codex_5h_absent = upd.codex_5h_absent;
            if upd.codex_5h_absent {
                st.quota_samples[0] = None;
            }
        }
        if !skip[2]
            && let Some(at) = stamps[2]
            && upd.codex_credits_expires_at_ms.flatten().is_some()
            && codex
            && official
        {
            st.codex_credits_expires_at_ms =
                Some(at.saturating_add(scheduler_proto::CODEX_CREDITS_TTL_MS));
        }
        // Timestamp passive headers at ingress only (release may replay after a newer official query).
        // Keep official probe batches out of the passive cache so they never suppress subsequent probes.
        if passive {
            let windows = [
                (upd.quota_util_5h_pct, upd.quota_reset_5h_at_ms),
                (upd.quota_util_7d_pct, upd.quota_reset_7d_at_ms),
            ];
            for (slot, (pct, reset)) in st.quota_samples.iter_mut().zip(windows) {
                if let Some(used_pct) = pct.filter(|p| p.is_finite()) {
                    *slot = Some(QuotaSample {
                        used_pct: used_pct.clamp(0.0, 100.0),
                        reset_ms: reset.unwrap_or_else(|| {
                            slot.and_then(|s| s.reset_ms).filter(|ms| *ms > now_ms)
                        }),
                        sampled_ms: now_ms,
                    });
                }
            }
        }
        st.sync_fast(&self.fast);
        Some(freer)
    }

    pub fn set_cfg_max_concurrency(&self, max_concurrency: u32) {
        let mut st = self.inner.lock();
        st.cached_cfg_max_concurrency = Some(max_concurrency);
        st.sync_fast(&self.fast);
    }

    pub fn apply_config_sync(&self, max_concurrency: u32) {
        let mut st = self.inner.lock();
        st.cached_cfg_max_concurrency = Some(max_concurrency);
        st.plan_tier_live_authoritative = false;
        st.plan_tier_override = None;
        st.quota_override_live_authoritative = false;
        st.quota_override_live = None;
        st.active_hours_window_live_authoritative = false;
        st.active_hours_window_live = None;
        st.model_allowlist_live_authoritative = false;
        st.model_allowlist_live.clear();
        st.sync_fast(&self.fast);
    }

    pub fn set_bypass_crag_license_gate(&self, bypass: bool) -> bool {
        let mut st = self.inner.lock();
        if st.bypass_crag_license_gate == bypass {
            return false;
        }
        let was_ok = st.effective_crag_license_ok() && st.effective_schedulable();
        st.bypass_crag_license_gate = bypass;
        let now_ok = st.effective_crag_license_ok() && st.effective_schedulable();
        st.sync_fast(&self.fast);
        !was_ok && now_ok
    }

    pub fn snapshot_metrics(&self, node_cfg: &BackendNodeConfig) -> NodeMetricsSnapshot {
        let guard = self.inner.lock();
        guard.snapshot_metrics(&node_cfg.capacity)
    }
}

/// Copyable snapshot used during tier ranking so `NodeMutable` is never held while taking `SwrrRound` locks.
#[derive(Clone, Copy, Debug, Default)]
pub struct NodeMetricsSnapshot {
    pub in_flight: u32,
    pub max_concurrency: u32,
    pub account_in_flight: u32,
    pub account_max_concurrency: u32,
    pub active_sessions: u32,
    pub occupied_seats: u32,
    pub oldest_idle_held_ms: u64,
    pub max_sessions: u32,
    pub active_primary_sessions: u32,
    pub max_primary_sessions: u32,
    pub recent_rpm: u32,
    pub max_rpm: u32,
    pub quota_observed: bool,
    pub quota_util_5h_pct: f32,
    pub quota_util_7d_pct: f32,
    pub soonest_reset_at_ms: Option<u64>,
    pub sink_seq: u64,
    pub kernel_busy: bool,
    pub kernel_slots_full: bool,
}

impl NodeMetricsSnapshot {
    #[inline]
    pub fn max_quota_pct(&self) -> f32 {
        self.quota_util_5h_pct.max(self.quota_util_7d_pct)
    }

    #[inline]
    pub fn account_saturated(&self) -> bool {
        self.account_max_concurrency > 0 && self.account_in_flight >= self.account_max_concurrency
    }

    #[inline]
    pub fn concurrency_saturated(&self) -> bool {
        self.max_concurrency == 0
            || self.in_flight >= self.max_concurrency
            || self.account_saturated()
    }

    #[inline]
    pub fn idle_copy(&self) -> Self {
        let mut idle = *self;
        idle.in_flight = 0;
        idle.account_in_flight = 0;
        idle
    }

    #[inline]
    pub fn has_free_slot(&self) -> bool {
        !self.kernel_busy
            && !self.kernel_slots_full
            && self.max_concurrency > 0
            && self.in_flight < self.max_concurrency
            && !self.account_saturated()
            && (self.max_sessions == 0 || self.active_sessions < self.max_sessions)
            && (self.max_primary_sessions == 0
                || self.active_primary_sessions < self.max_primary_sessions)
            && (self.max_rpm == 0 || self.recent_rpm < self.max_rpm)
    }

    pub fn saturation_reasons(&self, out: &mut SmallVec<[RestrictReason; 4]>) {
        if self.kernel_busy || self.kernel_slots_full {
            out.push(RestrictReason::KernelBusy);
        }
        if self.max_concurrency == 0
            || self.in_flight >= self.max_concurrency
            || self.account_saturated()
        {
            out.push(RestrictReason::ConcurrencyFull);
        }
        if self.max_sessions > 0 && self.active_sessions >= self.max_sessions {
            out.push(RestrictReason::SessionsFull);
        }
        if self.max_primary_sessions > 0
            && self.active_primary_sessions >= self.max_primary_sessions
        {
            out.push(RestrictReason::SeatsFull);
        }
        if self.max_rpm > 0 && self.recent_rpm >= self.max_rpm {
            out.push(RestrictReason::RpmFull);
        }
    }

    #[inline]
    pub fn has_free_seat(&self) -> bool {
        self.has_free_slot() && (self.max_sessions == 0 || self.occupied_seats < self.max_sessions)
    }

    #[inline]
    pub fn load_ratio_bps(&self) -> u32 {
        let conc_bps = if self.max_concurrency == 0 {
            10_000
        } else {
            ((self.in_flight as u64 * 10_000) / self.max_concurrency as u64).min(10_000) as u32
        };
        let sess_bps = if self.max_sessions == 0 {
            0
        } else {
            ((self.occupied_seats.max(self.active_sessions) as u64 * 10_000)
                / self.max_sessions as u64)
                .min(10_000) as u32
        };
        conc_bps.max(sess_bps)
    }

    #[inline]
    pub fn weighted_load_score(&self, sub_weight: u32) -> u64 {
        let w = sub_weight.max(1) as u64;
        (self.in_flight as u64).saturating_mul(1_000_000) / w
    }

    #[inline]
    pub fn weighted_seat_load_score(&self, sub_weight: u32) -> u64 {
        let w = sub_weight.max(1) as u64;
        let load = self.in_flight.max(self.active_sessions) as u64;
        load.saturating_mul(1_000_000) / w
    }

    #[inline]
    pub fn quota_headroom_bps(&self) -> u32 {
        let used = (self.max_quota_pct().clamp(0.0, 100.0) * 100.0) as u32;
        10_000u32.saturating_sub(used)
    }
}

pub fn is_crag_side_unschedulable_reason(reason: Option<&str>) -> bool {
    let Some(raw) = reason else {
        return false;
    };
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty()
        || matches!(
            lower.as_str(),
            "manual_off" | "schedulable_false" | "manual_disabled"
        )
        || lower.contains("ban")
        || lower.contains("ineligible")
        || lower.contains("proxy")
    {
        return false;
    }
    matches!(
        lower.as_str(),
        "disabled"
            | "env_not_ready"
            | "oauth_runtime_issue"
            | "oauth_imported"
            | "crag_license_invalid"
    ) || lower.starts_with("auth_")
        || lower.starts_with("env_")
}

pub fn is_dataplane_hard_unschedulable_reason(reason: Option<&str>) -> bool {
    let lower = reason.unwrap_or("").trim().to_ascii_lowercase();
    lower == "auth_dead"
        || lower == "hard_fault_cooldown"
        || lower.contains("auth")
        || lower.contains("oauth")
        || lower.contains("token")
        || lower.contains("credential")
        || lower.contains("401")
        || lower.contains("revoked")
        || lower.contains("invalid_grant")
        || lower.contains("hard_fault")
        || lower.contains("verification_required")
        || lower.contains("verify_account")
        || lower.contains("validation_required")
        || lower.contains("location_unsupported")
        || lower.contains("ineligible")
        || lower.contains("client_unsupported")
}

fn is_quota_park_reason(reason: Option<&str>) -> bool {
    let Some(raw) = reason else {
        return false;
    };
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.contains("ban")
        || lower.contains("auth")
        || lower.contains("oauth_revoked")
        || lower.contains("offline")
    {
        return false;
    }
    lower.contains("quota")
        || lower.contains("rate_limit")
        || lower.contains("429")
        || lower.contains("exhaust")
        || lower.contains("5h")
        || lower.contains("7d")
        || lower.contains("limit")
}

#[cfg(test)]
mod official_probe_ordering_tests {
    use super::*;
    use scheduler_proto::NodeKey;

    const KEY: &str = "codex_vm:vm-a";
    const T0: u64 = 1_800_000_000_000;

    fn passive(pct_5h: f32, pct_7d: f32) -> NodeTelemetryUpdate {
        NodeTelemetryUpdate {
            node_key: NodeKey::from(KEY),
            quota_util_5h_pct: Some(pct_5h),
            quota_util_7d_pct: Some(pct_7d),
            ..Default::default()
        }
    }

    fn probe(pct_5h: f32, pct_7d: f32, sampled_at_ms: u64) -> NodeTelemetryUpdate {
        NodeTelemetryUpdate {
            node_key: NodeKey::from(KEY),
            quota_util_5h_pct: Some(pct_5h),
            quota_util_7d_pct: Some(pct_7d),
            quota_reset_5h_at_ms: Some(Some(T0 + 3_600_000)),
            quota_official_probe: Some(true),
            quota_sampled_at_ms: Some(sampled_at_ms),
            ..Default::default()
        }
    }

    fn apply(rt: &NodeRuntimeState, upd: &NodeTelemetryUpdate, at: u64, account: &str) {
        rt.apply_telemetry_scoped_synced_at(
            upd,
            false,
            TelemetrySource::DataPlane,
            at,
            Some(&CompactString::from(account)),
        );
    }

    fn reading(rt: &NodeRuntimeState) -> (f32, f32, Option<u64>) {
        let st = rt.inner.lock();
        (
            st.quota_util_5h_pct,
            st.quota_util_7d_pct,
            st.quota_reset_5h_at_ms,
        )
    }

    #[test]
    fn an_older_probe_reading_does_not_overwrite_a_newer_traffic_reading() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(100.0, 40.0), T0 + 5_000, "acct");

        apply(&rt, &probe(30.0, 12.0, T0), T0 + 9_000, "acct");

        assert_eq!(reading(&rt), (100.0, 40.0, None));
    }

    #[test]
    fn a_newer_probe_reading_replaces_an_older_traffic_reading() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(100.0, 40.0), T0, "acct");

        apply(&rt, &probe(30.0, 12.0, T0 + 5_000), T0 + 9_000, "acct");

        assert_eq!(reading(&rt), (30.0, 12.0, Some(T0 + 3_600_000)));
    }

    #[test]
    fn only_the_window_with_a_newer_traffic_sample_is_kept() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(10.0, 40.0), T0, "acct");
        apply(
            &rt,
            &NodeTelemetryUpdate {
                node_key: NodeKey::from(KEY),
                quota_util_5h_pct: Some(100.0),
                ..Default::default()
            },
            T0 + 5_000,
            "acct",
        );

        apply(&rt, &probe(30.0, 12.0, T0 + 2_000), T0 + 9_000, "acct");

        let (u5, u7, reset5) = reading(&rt);
        assert_eq!(u5, 100.0, "5h traffic sample is newer than the probe");
        assert_eq!(reset5, None, "the kept window keeps its own reset");
        assert_eq!(u7, 12.0, "7d traffic sample is older than the probe");
    }

    #[test]
    fn traffic_samples_of_a_previous_account_do_not_block_the_probe() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(100.0, 40.0), T0 + 5_000, "old-acct");

        apply(&rt, &probe(30.0, 12.0, T0), T0 + 9_000, "new-acct");

        assert_eq!(reading(&rt), (30.0, 12.0, Some(T0 + 3_600_000)));
    }

    #[test]
    fn a_probe_without_a_sample_time_applies_unconditionally() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(100.0, 40.0), T0 + 5_000, "acct");
        let mut upd = probe(30.0, 12.0, T0);
        upd.quota_sampled_at_ms = None;

        apply(&rt, &upd, T0 + 9_000, "acct");

        assert_eq!(reading(&rt), (30.0, 12.0, Some(T0 + 3_600_000)));
    }

    fn credits(spendable: bool, fetched_at_ms: u64) -> NodeTelemetryUpdate {
        NodeTelemetryUpdate {
            node_key: NodeKey::from(KEY),
            has_spendable_credits: Some(spendable),
            codex_credits_expires_at_ms: Some(spendable.then_some(fetched_at_ms + 600_000)),
            codex_credits_balance: Some(None),
            ..Default::default()
        }
    }

    fn spendable(rt: &NodeRuntimeState) -> Option<bool> {
        rt.inner.lock().has_spendable_credits_live
    }

    #[test]
    fn an_older_probe_credits_reading_does_not_overwrite_newer_traffic_credits() {
        let rt = NodeRuntimeState::new();
        let mut traffic = passive(100.0, 40.0);
        traffic.has_spendable_credits = Some(false);
        traffic.codex_credits_expires_at_ms = Some(None);
        apply(&rt, &traffic, T0 + 5_000, "acct");
        let mut upd = probe(30.0, 12.0, T0);
        let c = credits(true, T0);
        upd.has_spendable_credits = c.has_spendable_credits;
        upd.codex_credits_expires_at_ms = c.codex_credits_expires_at_ms;

        apply(&rt, &upd, T0 + 9_000, "acct");

        assert_eq!(spendable(&rt), Some(false));
        assert_eq!(reading(&rt), (100.0, 40.0, None));
    }

    #[test]
    fn probe_credits_apply_when_traffic_carried_no_credits() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &passive(100.0, 40.0), T0 + 5_000, "acct");
        let mut upd = probe(30.0, 12.0, T0);
        let c = credits(true, T0);
        upd.has_spendable_credits = c.has_spendable_credits;
        upd.codex_credits_expires_at_ms = c.codex_credits_expires_at_ms;

        apply(&rt, &upd, T0 + 9_000, "acct");

        assert_eq!(spendable(&rt), Some(true));
        assert_eq!(reading(&rt), (100.0, 40.0, None));
    }

    fn apply_control_plane(rt: &NodeRuntimeState, upd: &NodeTelemetryUpdate, at: u64) {
        rt.apply_telemetry_scoped_synced_at(
            upd,
            true,
            TelemetrySource::ControlPlane,
            at,
            Some(&CompactString::from("acct")),
        );
    }

    #[test]
    fn an_older_control_plane_credits_reading_does_not_overwrite_newer_traffic_credits() {
        let rt = NodeRuntimeState::new();
        let mut traffic = passive(100.0, 40.0);
        traffic.has_spendable_credits = Some(false);
        traffic.codex_credits_expires_at_ms = Some(None);
        apply(&rt, &traffic, T0 + 5_000, "acct");

        apply_control_plane(&rt, &credits(true, T0), T0 + 9_000);

        assert_eq!(spendable(&rt), Some(false));
    }

    #[test]
    fn a_newer_control_plane_credits_reading_replaces_older_traffic_credits() {
        let rt = NodeRuntimeState::new();
        let mut traffic = passive(100.0, 40.0);
        traffic.has_spendable_credits = Some(false);
        traffic.codex_credits_expires_at_ms = Some(None);
        apply(&rt, &traffic, T0 + 5_000, "acct");

        apply_control_plane(&rt, &credits(true, T0 + 10_000), T0 + 12_000);

        assert_eq!(spendable(&rt), Some(true));
    }

    fn control_plane_credits(
        spendable: bool,
        fetched_at_ms: u64,
        sampled: bool,
    ) -> NodeTelemetryUpdate {
        let mut upd = credits(spendable, fetched_at_ms);
        if sampled {
            upd.codex_credits_sampled_at_ms = Some(fetched_at_ms);
        }
        upd
    }

    #[test]
    fn a_late_official_credits_reading_does_not_overwrite_newer_control_plane_credits() {
        let rt = NodeRuntimeState::new();
        apply_control_plane(
            &rt,
            &control_plane_credits(false, T0 + 5_000, true),
            T0 + 6_000,
        );
        assert_eq!(spendable(&rt), Some(false));
        let mut late = probe(30.0, 12.0, T0);
        let c = credits(true, T0);
        late.has_spendable_credits = c.has_spendable_credits;
        late.codex_credits_expires_at_ms = c.codex_credits_expires_at_ms;
        late.codex_credits_sampled_at_ms = Some(T0);

        apply(&rt, &late, T0 + 9_000, "acct");

        assert_eq!(
            spendable(&rt),
            Some(false),
            "the older official credits reading must not replace the newer control-plane one"
        );
        apply_control_plane(
            &rt,
            &control_plane_credits(false, T0 + 5_000, true),
            T0 + 12_000,
        );
        assert_eq!(spendable(&rt), Some(false));
    }

    #[test]
    fn a_newer_control_plane_credits_false_replaces_an_older_official_true() {
        let rt = NodeRuntimeState::new();
        let mut official = probe(30.0, 12.0, T0);
        let c = credits(true, T0);
        official.has_spendable_credits = c.has_spendable_credits;
        official.codex_credits_expires_at_ms = c.codex_credits_expires_at_ms;
        official.codex_credits_sampled_at_ms = Some(T0);
        apply(&rt, &official, T0 + 1_000, "acct");
        assert_eq!(spendable(&rt), Some(true));

        apply_control_plane(
            &rt,
            &control_plane_credits(false, T0 + 5_000, true),
            T0 + 6_000,
        );
        assert_eq!(
            spendable(&rt),
            Some(false),
            "newer control-plane false wins"
        );
        apply_control_plane(
            &rt,
            &control_plane_credits(false, T0 + 5_000, true),
            T0 + 12_000,
        );
        assert_eq!(spendable(&rt), Some(false), "a repeated send keeps it");
    }

    #[test]
    fn a_future_stamped_official_reading_does_not_block_later_readings() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &probe(100.0, 40.0, T0 + 86_400_000), T0, "acct");
        assert_eq!(reading(&rt).0, 100.0);

        apply(&rt, &probe(30.0, 12.0, T0 + 60_000), T0 + 61_000, "acct");

        let (u5, u7, _) = reading(&rt);
        assert_eq!(
            (u5, u7),
            (30.0, 12.0),
            "a reading sampled after the skewed one replaces it"
        );
    }

    #[test]
    fn a_future_stamped_control_plane_credits_reading_does_not_block_later_ones() {
        let rt = NodeRuntimeState::new();
        apply_control_plane(
            &rt,
            &control_plane_credits(false, T0 + 86_400_000, true),
            T0,
        );
        let mut later = probe(30.0, 12.0, T0 + 60_000);
        let c = credits(true, T0 + 60_000);
        later.has_spendable_credits = c.has_spendable_credits;
        later.codex_credits_expires_at_ms = c.codex_credits_expires_at_ms;
        later.codex_credits_sampled_at_ms = Some(T0 + 60_000);

        apply(&rt, &later, T0 + 61_000, "acct");

        assert_eq!(spendable(&rt), Some(true));
    }

    #[test]
    fn an_older_probe_reading_does_not_overwrite_a_newer_probe_reading() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &probe(100.0, 40.0, T0 + 2_000), T0 + 5_000, "acct");

        apply(&rt, &probe(30.0, 12.0, T0 + 1_000), T0 + 9_000, "acct");

        let (u5, u7, _) = reading(&rt);
        assert_eq!((u5, u7), (100.0, 40.0));
    }

    #[test]
    fn a_newer_probe_reading_replaces_an_older_probe_reading() {
        let rt = NodeRuntimeState::new();
        apply(&rt, &probe(30.0, 12.0, T0 + 1_000), T0 + 5_000, "acct");

        apply(&rt, &probe(100.0, 40.0, T0 + 2_000), T0 + 9_000, "acct");

        let (u5, u7, _) = reading(&rt);
        assert_eq!((u5, u7), (100.0, 40.0));
    }
}

#[cfg(test)]
mod saturation_split_tests {
    use super::*;
    use scheduler_proto::RestrictReason;

    #[derive(Default)]
    struct MetricsSpec {
        kernel_busy: bool,
        in_flight: u32,
        max_concurrency: u32,
        active_sessions: u32,
        max_sessions: u32,
        active_primary: u32,
        max_primary: u32,
        recent_rpm: u32,
        max_rpm: u32,
    }

    impl MetricsSpec {
        fn build(&self) -> NodeMetricsSnapshot {
            NodeMetricsSnapshot {
                in_flight: self.in_flight,
                max_concurrency: self.max_concurrency,
                account_in_flight: 0,
                account_max_concurrency: 0,
                active_sessions: self.active_sessions,
                occupied_seats: self.active_sessions,
                oldest_idle_held_ms: 0,
                max_sessions: self.max_sessions,
                active_primary_sessions: self.active_primary,
                max_primary_sessions: self.max_primary,
                recent_rpm: self.recent_rpm,
                max_rpm: self.max_rpm,
                quota_observed: false,
                quota_util_5h_pct: 0.0,
                quota_util_7d_pct: 0.0,
                soonest_reset_at_ms: None,
                sink_seq: 0,
                kernel_busy: self.kernel_busy,
                kernel_slots_full: false,
            }
        }
    }

    fn reasons(m: &NodeMetricsSnapshot) -> Vec<RestrictReason> {
        let mut out = SmallVec::new();
        m.saturation_reasons(&mut out);
        out.into_vec()
    }

    #[test]
    fn free_node_reports_nothing() {
        let m = MetricsSpec {
            max_concurrency: 8,
            max_sessions: 2,
            max_primary: 2,
            ..Default::default()
        }
        .build();
        assert!(m.has_free_slot());
        assert!(reasons(&m).is_empty());
    }

    #[test]
    fn concurrency_only_names_concurrency_full() {
        let m = MetricsSpec {
            in_flight: 8,
            max_concurrency: 8,
            active_sessions: 3,
            max_sessions: 20,
            active_primary: 2,
            max_primary: 20,
            recent_rpm: 11,
            max_rpm: 80,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::ConcurrencyFull]);
    }

    #[test]
    fn primary_sessions_full_names_seats_full() {
        let m = MetricsSpec {
            in_flight: 1,
            max_concurrency: 8,
            active_sessions: 4,
            max_sessions: 20,
            active_primary: 4,
            max_primary: 4,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::SeatsFull]);
    }

    #[test]
    fn sessions_full_names_sessions_full() {
        let m = MetricsSpec {
            in_flight: 1,
            max_concurrency: 8,
            active_sessions: 2,
            max_sessions: 2,
            active_primary: 1,
            max_primary: 20,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::SessionsFull]);
    }

    #[test]
    fn rpm_cap_names_rpm_full() {
        let m = MetricsSpec {
            in_flight: 1,
            max_concurrency: 8,
            active_sessions: 1,
            max_sessions: 2,
            active_primary: 1,
            max_primary: 2,
            recent_rpm: 80,
            max_rpm: 80,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::RpmFull]);
    }

    #[test]
    fn kernel_busy_names_kernel_busy() {
        let m = MetricsSpec {
            kernel_busy: true,
            max_concurrency: 8,
            max_sessions: 2,
            max_primary: 2,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::KernelBusy]);
    }

    #[test]
    fn zero_concurrency_cap_saturates_like_has_free_slot() {
        let m = MetricsSpec {
            max_sessions: 2,
            max_primary: 2,
            ..Default::default()
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(reasons(&m), vec![RestrictReason::ConcurrencyFull]);
    }

    #[test]
    fn multiple_conditions_all_reported() {
        let m = MetricsSpec {
            kernel_busy: true,
            in_flight: 8,
            max_concurrency: 8,
            active_sessions: 20,
            max_sessions: 20,
            active_primary: 20,
            max_primary: 20,
            recent_rpm: 80,
            max_rpm: 80,
        }
        .build();
        assert!(!m.has_free_slot());
        assert_eq!(
            reasons(&m),
            vec![
                RestrictReason::KernelBusy,
                RestrictReason::ConcurrencyFull,
                RestrictReason::SessionsFull,
                RestrictReason::SeatsFull,
                RestrictReason::RpmFull,
            ]
        );
    }

    #[test]
    fn unlimited_caps_are_skipped() {
        let m = MetricsSpec {
            max_concurrency: 8,
            active_sessions: 999,
            active_primary: 999,
            recent_rpm: 999,
            ..Default::default()
        }
        .build();
        assert!(m.has_free_slot());
        assert!(reasons(&m).is_empty());
    }
}

#[cfg(test)]
mod fast_snapshot_quota_tests {
    use super::*;

    #[test]
    fn quota_balanced_distinguishes_zero_percent_headers_from_missing_samples() {
        let rt = NodeRuntimeState::new();
        let cap = NodeCapacityConfig::default();
        assert!(!rt.fast.snapshot_metrics_fast(&cap, 1).quota_observed);
        crate::health::apply_quota_headers(
            &rt,
            &scheduler_proto::QuotaHeaders {
                quota_util_5h_pct: Some(0.),
                reset_5h_at_ms: Some(10),
                ..Default::default()
            },
        );
        assert!(rt.fast.snapshot_metrics_fast(&cap, 1).quota_observed);
        assert!(!rt.fast.snapshot_metrics_fast(&cap, 10).quota_observed);
        crate::health::apply_quota_headers(
            &rt,
            &scheduler_proto::QuotaHeaders {
                quota_util_7d_pct: Some(50.),
                ..Default::default()
            },
        );
        assert!(rt.inner.lock().snapshot_metrics_at(&cap, 10).quota_observed);
    }

    #[test]
    fn snapshot_metrics_fast_decays_expired_quotas_and_unexpired_soonest_reset() {
        let cap = NodeCapacityConfig {
            max_concurrency: 4,
            ..Default::default()
        };
        let fast = AtomicNodeFast::default();
        let node = NodeMutable {
            quota_observed: [true; 2],
            quota_util_5h_pct: 82.5,
            quota_util_7d_pct: 64.0,
            quota_reset_5h_at_ms: Some(10_000),
            quota_reset_7d_at_ms: Some(50_000),
            ..Default::default()
        };
        node.sync_fast(&fast);

        for (now, observed) in [(5_000, true), (10_000, true), (50_000, false)] {
            assert_eq!(
                fast.snapshot_metrics_fast(&cap, now).quota_observed,
                observed
            );
            assert_eq!(node.snapshot_metrics_at(&cap, now).quota_observed, observed);
        }

        let before = fast.snapshot_metrics_fast(&cap, 5_000);
        assert_eq!(before.quota_util_5h_pct, 82.5);
        assert_eq!(before.quota_util_7d_pct, 64.0);
        assert_eq!(before.soonest_reset_at_ms, Some(10_000));

        let at_5h_reset = fast.snapshot_metrics_fast(&cap, 10_000);
        assert_eq!(at_5h_reset.quota_util_5h_pct, 0.0);
        assert_eq!(at_5h_reset.quota_util_7d_pct, 64.0);
        assert_eq!(at_5h_reset.soonest_reset_at_ms, Some(50_000));

        let after_both = fast.snapshot_metrics_fast(&cap, 50_000);
        assert_eq!(after_both.quota_util_5h_pct, 0.0);
        assert_eq!(after_both.quota_util_7d_pct, 0.0);
        assert_eq!(after_both.soonest_reset_at_ms, None);

        let unset_resets = NodeMutable {
            quota_util_5h_pct: 45.0,
            quota_util_7d_pct: 30.0,
            ..Default::default()
        };
        unset_resets.sync_fast(&fast);
        let unset = fast.snapshot_metrics_fast(&cap, 50_000);
        assert_eq!(unset.quota_util_5h_pct, 45.0);
        assert_eq!(unset.quota_util_7d_pct, 30.0);
        assert_eq!(unset.soonest_reset_at_ms, None);
    }

    #[test]
    fn recovery_warmup_flag_is_isolated_from_canary_and_other_cold_inspect_states() {
        let fast = AtomicNodeFast::default();
        let canary = NodeMutable {
            canary_until_ms: 99_000,
            has_spendable_credits_live: Some(true),
            ..Default::default()
        };
        canary.sync_fast(&fast);
        let (_, _, _, flags_canary) = fast.load_packed();
        assert_ne!(flags_canary & FLAG_COLD_INSPECT, 0);
        assert_eq!(flags_canary & FLAG_RECOVERY_WARMUP, 0);

        let warming = NodeMutable {
            recovery_warmup_max_concurrency: Some(1),
            recovery_warmup_until_ms: 99_000,
            ..Default::default()
        };
        warming.sync_fast(&fast);
        let (_, _, _, flags_warming) = fast.load_packed();
        assert_ne!(flags_warming & FLAG_COLD_INSPECT, 0);
        assert_ne!(flags_warming & FLAG_RECOVERY_WARMUP, 0);
    }
}
