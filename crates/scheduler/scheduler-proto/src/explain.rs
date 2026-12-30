use crate::config::PromptMaskMode;
use crate::types::*;
use compact_str::CompactString;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AffinityWhy {
    SessionHit,
    SessionHitAfterWait,
    SessionSpillBusy,
    SessionNodeUnavailable,
    /// Borrowed conversation (`keep_pin_on_model_gate`) returned to its remembered
    /// stand-in node while its home pin remained model-gated/unavailable.
    SessionStandInHit,
    SubagentFollowParent,
    /// Summary fork / seatless probe placed on its session's (or parent's) pinned
    /// node without touching any stick (238 summary + seatless reconcileSticky).
    EphemeralFollowSession,
    MachineHomeHit,
    MachineHomeCapacitySpill,
    MachineHomeUnavailable,
    TierRanked,
    /// Unbound request placed on an idle node while another candidate was occupied
    /// by an active or recent conversation (`unbound_idle_first_window_seconds`).
    UnboundIdleFirst,
    /// Note recorded when an unbound batch stick or machine home was skipped
    /// because another conversation occupied that node while idle capacity existed.
    UnboundSkipOccupied,
    PoolFullQueueWake,
    PinnedDiagnostic,
    ProbeOne,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludeReason {
    MemberDisabled,
    NodeMissing,
    NodeDisabled,
    KeyScopeFiltered,
    TenantMismatch,
    ModelUnsupported,
    NotSchedulable,
    InactiveHours,
    QuotaExhausted,
    MemoryPressure,
    ProxyNotReady,
    LicenseInvalid,
    PermanentUnschedulable,
    NodeCooldown,
    ModelCooldown,
    ExplicitExclude,
    CapacityFull,
    RpmExceeded,
    SubagentLimitExceeded,
    CrossPromptFallbackBlocked,
    CapabilityMismatch,
    /// Node takes only conversations already pinned to it (quota guard band,
    /// host memory pressure).
    NewSessionBlocked,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionGateExplain {
    pub wait_ms: u64,
    pub busy_at_peek: bool,
    pub queue_depth_at_peek: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AffinityExplain {
    pub machine_id_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id_source: Option<CompactString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<AffinityWhy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<AffinityNote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_home_node: Option<NodeKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_node: Option<NodeKey>,
    pub stood_in: bool,
    pub preserve_machine_home: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AffinityNote {
    pub why: AffinityWhy,
    pub node: NodeKey,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedPromptPolicy {
    pub mode: SystemPromptMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<CompactString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_system_policy: Option<ClientSystemPolicy>,
    #[serde(default)]
    pub prompt_mask_mode: PromptMaskMode,
    #[serde(default)]
    pub thinking_signature_replace_mode: ThinkingSignatureReplaceMode,
    pub source: PromptPolicySource,
}

impl Default for ResolvedPromptPolicy {
    fn default() -> Self {
        Self {
            mode: SystemPromptMode::Passthrough,
            preset: None,
            text: None,
            client_system_policy: None,
            prompt_mask_mode: PromptMaskMode::Inherit,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            source: PromptPolicySource::ProviderExempt,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderEntry {
    pub node: NodeKey,
    pub tier: u16,
    pub sub_weight: u32,
    pub sub_bucket: u8,
    pub in_flight: u32,
    pub max_conc: u32,
    /// In-flight leases across every node sharing this node's upstream account
    /// (`codex.quota.account_max_concurrency`). Both are `0` when the cap is off or the node
    /// is not aggregated.
    #[serde(default)]
    pub account_in_flight: u32,
    #[serde(default)]
    pub account_max_conc: u32,
    pub active_sessions: u32,
    pub max_sessions: u32,
    pub sunk: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExcludedEntry {
    pub pool_id: PoolId,
    pub node: NodeKey,
    pub reason: ExcludeReason,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Present only when the node is excluded by the 30s transient ban (R1/R2, R9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_ban: Option<TransientBanExplain>,
}

/// R9: where an excluded node stands in its transient ban (design §13.2, ted Q1/Q2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransientBanExplain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<TransientBanCause>,
    pub recovery: BanRecoveryState,
    /// `window` / `waiting`: when the node is resolved again. `half_open_throttled`: when the
    /// next probe may go. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    /// `waiting`: `credential_auto` / `node_cooldown` / `quota_park`. `held`: `user_action` /
    /// `manual` / `account_invalid` / ... Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<CompactString>,
}

/// R9: recovery verdict of a transient ban at decision time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BanRecoveryState {
    /// Inside the fixed 30s window.
    Window,
    /// Window over; the recovery verdict asked to wait (`reason`) until `until_ms`.
    Waiting,
    /// Half-open (`Recovery::Probe`): the next real request may probe it (shown only when
    /// another check excludes the node).
    HalfOpenProbeReady,
    /// Half-open with its single probe in flight.
    HalfOpenProbeInFlight,
    /// Half-open, but the last probe was under 1s ago; the next may go at `until_ms`.
    HalfOpenThrottled,
    /// Not released (`reason`); re-evaluated on every sweep.
    Held,
    /// Window over, expiry not resolved yet.
    Pending,
}

/// R9: which admission queue the request waited in (design §4.4, §5.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    /// Slot-switch sub-queue (R4/R5: capped by `sticky_max_waiting`, waits as long as a regular
    /// queue ticket).
    Switch,
    /// Recovery wait: no seat to wait for, only a restriction about to end (#3755).
    Recovery,
    /// Capacity wait: seats were full (the wait may also end on a recovery).
    Capacity,
}

/// R9: the selected node's in-memory quality EWMA at decision time (R7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QualityExplain {
    pub error_rate_ewma: f64,
    /// Absent until the node reported a first TTFT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ewma_ms: Option<u64>,
    pub samples: u64,
}

/// Record only: the node a "skip the slow nodes" rule would have picked for a new Gemini session.
/// `node` equals the selected node when the rule agrees with the ranking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtftShadowExplain {
    pub node: NodeKey,
    /// TTFT EWMAs at decision time; absent while a node has too few samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_ttft_ms: Option<u64>,
    pub median_ttft_ms: u64,
    /// Nodes of the selected priority group that were free to take the session.
    pub peers: u32,
    /// How many of them the rule skipped.
    pub slow: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DecisionExplain {
    pub request_id: RequestId,
    pub config_version: u64,
    pub origin_pool_id: PoolId,
    pub resolved_pool_id: PoolId,
    pub model: CompactString,
    pub is_downgraded: bool,
    #[serde(default)]
    pub fallback_chain: Vec<PoolId>,
    pub session_gate: SessionGateExplain,
    pub affinity: AffinityExplain,
    pub prompt_policy: ResolvedPromptPolicy,
    #[serde(default)]
    pub order: Vec<OrderEntry>,
    #[serde(default)]
    pub excluded: Vec<ExcludedEntry>,
    #[serde(skip)]
    pub concurrency_only_exhausted: bool,
    /// In-process only: some pool still had an admitted candidate before ranking. Busy sticky
    /// nodes can spill out of `order`, so an empty `order` alone does not mean "no candidate".
    #[serde(skip)]
    pub admitted_before_rank: bool,
    /// In-process only: the daily image limit is what stopped this request, and no other account
    /// is about to recover. Waiting or retrying before the day resets cannot help.
    #[serde(skip)]
    pub daily_image_limit_exhausted: bool,
    pub decide_us: u64,
    /// Present only when this decision served a slot-switch ticket (R4/R5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_switch: Option<SlotSwitchExplain>,
    /// Present only when the request's live L1 stick was escaped (R7, design §4.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_escape: Option<StickyEscapeExplain>,
    /// Present only when the request waited in a pool admission queue (R9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_kind: Option<QueueKind>,
    /// Wall time spent waiting for a pool ticket, excluding SessionGate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_queue_wait_ms: Option<u64>,
    /// Selected node's quality EWMA; absent when it has no sample (R9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityExplain>,
    /// Present only for a new Gemini session placed by the ranking, once enough nodes have samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_shadow: Option<TtftShadowExplain>,
    /// Distinct nodes probed by this decision, out of `SELECTION_PROBE_LIMIT` (R8, R9).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub probe_budget_used: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Slot-switch ticket timing (engine clock): the ticket entered at `entered_at_ms` and only
/// became dispatchable after the `buffer_ms` enqueue buffer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotSwitchExplain {
    pub cause: SlotSwitchCause,
    pub buffer_ms: u64,
    pub entered_at_ms: u64,
    pub dispatchable_at_ms: u64,
}

/// The escaped L1 node and the in-memory quality EWMA it was judged on (R7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StickyEscapeExplain {
    pub node: NodeKey,
    pub reason: StickyEscapeReason,
    /// Error-rate EWMA (0..=1) at decision time.
    pub error_rate: f64,
    /// TTFT EWMA (ms) at decision time; absent until the node reported a first TTFT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
}

impl DecisionExplain {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        request_id: impl AsRef<str>,
        config_version: u64,
        origin_pool_id: impl AsRef<str>,
        resolved_pool_id: impl AsRef<str>,
        model: impl AsRef<str>,
        is_downgraded: bool,
        machine_id_present: bool,
        session_id_source: Option<CompactString>,
    ) -> Self {
        Self {
            request_id: CompactString::from(request_id.as_ref()),
            config_version,
            origin_pool_id: CompactString::from(origin_pool_id.as_ref()),
            resolved_pool_id: CompactString::from(resolved_pool_id.as_ref()),
            model: CompactString::from(model.as_ref()),
            is_downgraded,
            fallback_chain: Vec::new(),
            session_gate: SessionGateExplain::default(),
            affinity: AffinityExplain {
                machine_id_present,
                session_id_source,
                ..Default::default()
            },
            prompt_policy: ResolvedPromptPolicy::default(),
            order: Vec::new(),
            excluded: Vec::new(),
            concurrency_only_exhausted: false,
            admitted_before_rank: false,
            daily_image_limit_exhausted: false,
            decide_us: 0,
            slot_switch: None,
            sticky_escape: None,
            queue_kind: None,
            pool_queue_wait_ms: None,
            quality: None,
            ttft_shadow: None,
            probe_budget_used: 0,
        }
    }

    pub fn set_gate_peek(&mut self, busy: bool, queue_depth: usize) {
        self.session_gate.busy_at_peek = busy;
        self.session_gate.queue_depth_at_peek = queue_depth;
    }

    pub fn set_affinity(&mut self, why: AffinityWhy, node: &NodeKey) {
        self.affinity.why = Some(why);
        self.affinity.selected_node = Some(node.clone());
    }

    pub fn note(&mut self, why: AffinityWhy, node: &NodeKey) {
        self.affinity.notes.push(AffinityNote {
            why,
            node: node.clone(),
        });
    }

    pub fn record_fallback(&mut self, to_pool: &PoolId) {
        self.fallback_chain.push(to_pool.clone());
    }
}
