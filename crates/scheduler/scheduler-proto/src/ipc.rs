use crate::config::*;
use crate::error::ErrorCode;
use crate::explain::{DecisionExplain, ResolvedPromptPolicy};
use crate::types::*;
use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_attempt_no() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_max_items() -> usize {
    500
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub bootstrapped: bool,
    pub role: Role,
    pub config_version: u64,
    pub epoch: CompactString,
    pub active_leases: usize,
    pub active_session_gates: usize,
    pub dirty_deltas: usize,
    pub uptime_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StickyBindingDto {
    pub scope_kind: StickyScopeKind,
    pub pool_id: PoolId,
    pub model_family: ModelFamily,
    pub identity_id: CompactString,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    #[serde(default)]
    pub machine_id: Option<CompactString>,
    #[serde(default)]
    pub stood_in: bool,
    pub bound_at_ms: u64,
    pub last_seen_ms: u64,
    pub expires_at_ms: u64,
    #[serde(default)]
    pub hits: u64,
    #[serde(default)]
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct StickyDeleteKeyDto {
    pub scope_kind: StickyScopeKind,
    pub pool_id: PoolId,
    pub model_family: ModelFamily,
    pub identity_id: CompactString,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickyResetWatermarkDto {
    /// "session:<id>" | "machine:<id>" | "node:<node_key>" | "pool:<pool_id>" | "all"
    pub scope_key: CompactString,
    pub reset_generation: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodePenaltyDto {
    #[serde(default, skip_serializing_if = "CodexGrant::is_empty")]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    /// `"*"` for node-level cooldown, or specific model name for model-level cooldown.
    pub model_scope: CompactString,
    pub reason: CompactString,
    pub cooldown_until_ms: u64,
    #[serde(default)]
    pub ladder_step: u32,
    #[serde(default)]
    pub permanent: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PenaltyDeleteKeyDto {
    #[serde(default, skip_serializing_if = "CodexGrant::is_empty")]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    pub model_scope: CompactString,
}

/// Per-model-group quota telemetry (used natively for Gemini model groups).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelGroupQuotaTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_fraction: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<u64>,
    #[serde(default)]
    pub exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_until_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodeTelemetryUpdate {
    pub node_key: NodeKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedulable: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub unschedulable_reason: Option<Option<CompactString>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_hours_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_util_5h_pct: Option<f32>,
    /// The zero used for admission represents a retired window, not an observed 0%.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_5h_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_util_7d_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_fable_util_7d_pct: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub quota_reset_5h_at_ms: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub quota_reset_7d_at_ms: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub quota_reset_fable_7d_at_ms: Option<Option<u64>>,
    /// Bounded scheduling expiry for a rejected 5h/7d/7d_oi reading that lacked a real upstream
    /// window reset timestamp (#4590). Applied only when no valid future `quota_reset_*_at_ms`
    /// exists so real upstream window resets (and `Auto7dReset` weight tiers) are strictly
    /// preserved while a cold-started or restarted slot cannot remain permanently bricked at 100%.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_5h_fallback_expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_7d_fallback_expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_fable_7d_fallback_expires_at_ms: Option<u64>,
    /// True when the quota fields of this update come from the official `/usage` probe
    /// (an admission fact), not from a passive response-header observation. The node
    /// state keeps such readings out of the passive `quota_samples` cache: a probe
    /// sample merged back into `unified.headers` would look newer than the probe itself
    /// and suppress every later probe for that window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_official_probe: Option<bool>,
    /// Epoch ms at which an official probe reading was sampled upstream (not when it is
    /// pushed). With it, each of the 5h / 7d / credits fields that already holds a newer
    /// reading for the node's current account (a traffic response's ingress time, or another
    /// official reading's sample time) keeps that reading: a probe that started before a traffic
    /// response, or a probe answer that arrives after a later one, must not overwrite it.
    /// Without it the probe applies unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_sampled_at_ms: Option<u64>,
    /// Per-window clocks for control-plane snapshots assembled from several Codex samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_window_sampled_at_ms: Option<[Option<u64>; 2]>,
    /// Older producers date resets with the corresponding window utilization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_reset_sampled_at_ms: Option<[Option<u64>; 2]>,
    /// Epoch ms at which the credits reading in this update was fetched upstream (an official
    /// probe's credits, or the vm.json / runtime-row credits a control-plane tick re-reads). With
    /// it the credits fields are ordered against the node's current credits reading by this time,
    /// like the windows by `quota_sampled_at_ms`: a "none spendable" reading has no expiry but
    /// still has a fetch time. An official reading without it orders its credits by
    /// `quota_sampled_at_ms`; a control-plane tick without it keeps the expiry comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_credits_sampled_at_ms: Option<u64>,
    /// Local restart/promotion seed only: the persisted per-field future high-water marks
    /// (indexed by `QuotaField`). The producer clock never determines a field's order or TTL.
    #[serde(skip)]
    pub codex_quota_future: [Option<crate::codex_quota::FutureClamp>; 5],
    /// Local restart/promotion seed only: the update re-enters a persisted reading of this origin
    /// (vm.json or the runtime row at a revision). At an equal sample time
    /// [`crate::codex_quota::QuotaOrigin::seed_wins_tie`] decides whether it replaces the held
    /// value: a held official copy yes, as a cold start would pick it; a passive frame this node
    /// took itself and has not seen committed, or a newer row revision, never.
    #[serde(skip)]
    pub codex_seed_origin: Option<crate::codex_quota::QuotaOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_memory_pressure: Option<bool>,
    /// 238 exhaustion_guard `continuing` band: only sessions already pinned to
    /// this node may use it; new conversations go elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_sessions_blocked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_sessions_used: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_images_used: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_ready: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crag_license_ok: Option<bool>,
    /// External in-flight load (e.g. blue/green handover-load.json).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_in_flight: Option<u32>,
    /// Dynamic per-slot concurrency ceiling reported by the slot runtime
    /// (e.g., CRAG Mode B adaptive builders under host CPU/RAM pressure).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub runtime_max_concurrency: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_slots: Option<KernelSlots>,
    /// Kernel-wide busy or CLI recovery blocks dispatch including sticky turns.
    /// Pure process-slot exhaustion travels separately in `kernel_ready_slots`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_busy: Option<bool>,
    /// Free process slots of the wrap kernel (`ready_slots` from `/internal/health`),
    /// when it reports a number. `Some(Some(0))` means every resident `cli-node`
    /// process slot is taken, so a NEW session would be refused by the kernel itself;
    /// `Some(None)` explicitly withdraws a previous numeric report (kernel switched or
    /// downgraded); a missing field is an incremental update that keeps the old value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub kernel_ready_slots: Option<Option<u32>>,
    /// Lifetime of this numeric sample only. Omitted by older senders (30 s health window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_ready_slots_ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_capabilities: Option<BTreeMap<String, bool>>,
    /// Atomic additive runtime-capability delta merged under the node lock: inserts `cap -> true`
    /// only when absent, never overwriting explicit `false` entries or concurrently pushed caps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_capabilities_add: Option<BTreeMap<String, bool>>,
    /// In-process health probe decisions that take precedence over topology snapshots.
    #[serde(skip)]
    pub worker_capability_overrides: BTreeMap<String, bool>,
    /// How long `worker_capability_overrides` stays the worker's live report (in-process only).
    #[serde(skip)]
    pub worker_capability_ttl_ms: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub temp_unschedulable_until_ms: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub temp_unschedulable_reason: Option<Option<CompactString>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub plan_tier: Option<Option<CompactString>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub quota_override: Option<Option<NodeQuotaOverride>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub active_hours_window: Option<Option<ActiveHoursWindow>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub model_allowlist: Option<Option<Vec<CompactString>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group_quotas: Option<BTreeMap<String, ModelGroupQuotaTelemetry>>,
    /// Whether this Codex node currently has spendable credits waiving 5h/7d quota windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_spendable_credits: Option<bool>,
    /// Epoch ms until which `has_spendable_credits == Some(true)` remains valid (`fetched_at + 10m`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub codex_credits_expires_at_ms: Option<Option<u64>>,
    /// Optional raw decimal credit balance string reported by Codex (`x-codex-credits-balance`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_patch::double_option"
    )]
    pub codex_credits_balance: Option<Option<CompactString>>,
    /// Whether the `openai-degraded` plugin has placed this Codex slot into scheduling
    /// restriction (`RestrictReason::OpenaiDegraded`), blocking regular API key traffic while
    /// exempting admin diagnostics/probes and image requests regardless of key mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_degraded_restricted: Option<bool>,
    /// Persisted plugin verdict, independent of whether the admission gate is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_degraded: Option<bool>,
    /// Ranking-only weekly boundary from the control plane (zero clears the fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_weight_reset_7d_at_ms: Option<u64>,
    /// Epoch ms of the slot's latest OAuth credential rotation. The control plane keeps it
    /// current from `vm.claude.refreshed_at`; the data plane compares it with an attempt's
    /// start time to tell a stale-token 401 from a genuinely rejected credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_rotated_at_ms: Option<u64>,
    /// Epoch ms at which the upstream attempt behind this update began. The data plane stamps
    /// it on an `auth_dead` observation: a 401 from an attempt that began before the slot's
    /// latest rotation reports the access token that rotation replaced, not the credential
    /// now in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_started_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySource {
    #[default]
    Full,
    ControlPlane,
    DataPlane,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TelemetryBatchRequest {
    #[serde(default)]
    pub source: TelemetrySource,
    #[serde(default, alias = "updates")]
    pub nodes: Vec<NodeTelemetryUpdate>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TelemetryBatchResponse {
    pub ok: bool,
    pub updated: usize,
}

/// Persistent daily session creation row mirroring `vm_daily_session_creations`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailySessionCreationDto {
    pub platform: CompactString,
    pub account_key: CompactString,
    pub day_key: CompactString,
    pub session_id: CompactString,
    pub vm_id: CompactString,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BootstrapRequest {
    pub controller_epoch: CompactString,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub config_version: Option<u64>,
    pub config_snapshot: ConfigSnapshot,
    #[serde(default)]
    pub active_sticky_bindings: Vec<StickyBindingDto>,
    #[serde(default)]
    pub active_penalties: Vec<NodePenaltyDto>,
    #[serde(default)]
    pub initial_telemetry: Vec<NodeTelemetryUpdate>,
    #[serde(default)]
    pub sticky_reset_watermarks: Vec<StickyResetWatermarkDto>,
    #[serde(default)]
    pub daily_session_creations: Vec<DailySessionCreationDto>,
    #[serde(default)]
    pub credential_health_states: Vec<PersistedCredentialHealthDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BootstrapResponse {
    pub ok: bool,
    pub bootstrapped: bool,
    pub role: Role,
    pub epoch: CompactString,
    pub config_version: u64,
    pub orphans_reaped: usize,
    pub sticky_loaded: usize,
    pub penalties_loaded: usize,
    pub telemetry_loaded: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigSyncRequest {
    pub config_version: u64,
    pub config_snapshot: ConfigSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigSyncResponse {
    pub ok: bool,
    pub applied: bool,
    pub config_version: u64,
}

/// Optional gateway evidence for one candidate. The request-wide estimate stays cold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifiedQuotaRead {
    pub node_key: NodeKey,
    pub account_id: CompactString,
    pub expires_at_ms: u64,
    pub uncached_tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquireRequest {
    pub request_id: RequestId,
    #[serde(default = "default_attempt_no")]
    pub attempt_no: u32,
    #[serde(default)]
    pub controller_epoch: CompactString,
    #[serde(default)]
    pub min_config_version: u64,
    pub origin_pool_id: PoolId,
    #[serde(default)]
    pub jev_downgrade_pool_id: Option<PoolId>,
    #[serde(default)]
    pub api_key_scope: ApiKeyScope,
    pub model: CompactString,
    /// True when the request contains input audio and requires audio-capable Codex nodes.
    #[serde(default)]
    pub input_audio: bool,
    #[serde(default)]
    pub model_family: ModelFamily,
    #[serde(default)]
    pub protocol: CompactString,
    #[serde(default)]
    pub machine_id: Option<CompactString>,
    pub session_id: CompactString,
    /// Original caller ID of a verified child with a derived scheduling ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_session_id: Option<CompactString>,
    /// Optional previous v1 derived session ID for read-only sticky lookup fallback
    /// during rolling upgrades from v1 to v2 session derivation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_session_id: Option<CompactString>,
    #[serde(default)]
    pub session_id_source: Option<CompactString>,
    #[serde(default)]
    pub parent_session_id: Option<CompactString>,
    #[serde(default)]
    pub is_ephemeral_probe: bool,
    #[serde(default)]
    pub no_queue: bool,
    #[serde(default)]
    pub is_admin_diagnostic: bool,
    #[serde(default)]
    pub pin_node_key: Option<NodeKey>,
    #[serde(default)]
    pub exclude_nodes: Vec<NodeKey>,
    /// Nodes already attempted during the current non-blocking pass due to transient
    /// capacity/429/503/timeout faults. Excluded during fast-pass scanning across pools,
    /// and automatically cleared when entering `PoolAdmissionQueue` recovery waiting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transient_tried_nodes: Vec<NodeKey>,
    /// True when the current turn is an active mid-tool-loop continuation (`ToolResult` turn)
    /// that should preserve degraded (`Standby`) session affinity until the next fresh user turn.
    #[serde(default)]
    pub is_tool_continuation: bool,
    /// True only when the inbound turn actually ends in a `tool_result` (excludes pure-text
    /// turns that merely carry `previous_response_id`).
    #[serde(default)]
    pub has_trailing_tool_results: bool,
    /// Verified issuing slot for this response, independent of the session's text affinity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_response_node: Option<NodeKey>,
    /// Gateway-verified self-contained Responses history, never a wire hint.
    #[serde(skip)]
    pub self_contained_responses: bool,
    /// 238 `pool.keep_pin_on_model_gate`: when the session's pinned node is out
    /// only because it cannot serve this model, the request borrows another node
    /// and the session / machine pins stay home.
    #[serde(default)]
    pub keep_pin_on_model_gate: bool,
    /// Nodes the caller dropped from `allowed_node_keys` for a model reason
    /// (plan gate, per-model wait). Rust cannot tell these from scope filtering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_gated_node_keys: Vec<NodeKey>,
    /// Batch-group member (238 batchMember): sticky and counted like a session,
    /// but concurrent requests of one member are not serialized by SessionGate.
    #[serde(default)]
    pub skip_session_gate: bool,
    /// Pool-level `session_affinity_first` (defaults to `true`): for a `stood_in` spill
    /// that does not borrow a busy home pin, controls whether commit moves the existing pin.
    /// A transient busy spill always borrows the home pin and remains a temporary stand-in.
    #[serde(default = "default_true")]
    pub session_affinity_first: bool,
    /// Nodes where `session_id` was already committed on an earlier calendar day
    /// (verified from persistent DB), exempting those nodes from `new_sessions_blocked`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuing_node_keys: Vec<NodeKey>,
    /// Optional provider quota bucket for family/group-scoped cooldown checks
    /// (e.g. `"gemini"`, `"3p"`, `"gemini-argon-wtu"` for `gemini_env`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_group: Option<CompactString>,
    /// True when this request is a large cold prompt (for Anthropic critical-band guard).
    #[serde(default)]
    pub is_large_cold: bool,
    /// Optional marginal uncached input token estimate (for Anthropic critical-band guard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_uncached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_quota_read: Option<VerifiedQuotaRead>,
    /// True when the requested model belongs to the Anthropic Fable family.
    #[serde(default)]
    pub is_fable_model: bool,
    /// Optional model group key (e.g. `"gemini"`, `"gemini-argon-wtu"`, `"3p"`) for native group quota enforcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    /// True when third-party / exempt traffic bypasses Gemini model-group quota checks.
    #[serde(default)]
    pub bypass_model_group_quota: bool,
    /// Optional remaining caller deadline in milliseconds (bounds SessionGate wait, slot-switch
    /// enqueue buffer, and pool/recovery queue waits so scheduling never outlives the caller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait_ms: Option<u64>,
    /// Number of generated images requested by this call (`0` for non-image requests).
    /// When `> 0`, Codex nodes with an active `daily_image_limit` check and reserve this count
    /// atomically against their per-account daily image ledger without affecting text requests.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub requested_image_count: u32,
    /// Estimated inbound text payload bytes for Codex prefill pressure tracking (`0` = unset).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub codex_text_bytes: u64,
    /// Rolling 64-bit FNV-1a hash of the leading 4 KiB inbound text prefix (`0` = unset).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub codex_prefix_hash: u64,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

impl Default for AcquireRequest {
    fn default() -> Self {
        Self {
            request_id: CompactString::default(),
            attempt_no: default_attempt_no(),
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            origin_pool_id: CompactString::default(),
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope::default(),
            model: CompactString::default(),
            input_audio: false,
            model_family: ModelFamily::default(),
            protocol: CompactString::default(),
            machine_id: None,
            session_id: CompactString::default(),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: false,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            transient_tried_nodes: Vec::new(),
            is_tool_continuation: false,
            has_trailing_tool_results: false,
            codex_response_node: None,
            self_contained_responses: false,
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: Vec::new(),
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            verified_quota_read: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            max_wait_ms: None,
            requested_image_count: 0,
            codex_text_bytes: 0,
            codex_prefix_hash: 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodexGrant {
    pub account_key: CompactString,
    pub version: Option<u64>,
}
impl CodexGrant {
    /// An empty account in a known Codex slot is its fallback, including ABI 1
    /// records written before grant versions. Outside a slot it stays empty.
    pub fn for_slot(mut self, id: &str) -> Self {
        if self.account_key.is_empty() && !id.is_empty() {
            self.account_key = format!("codex_vm:{id}").into();
        }
        self
    }

    /// Only quota observations captured before a versioned slot learned its ID
    /// can follow that binding. Administrative writes still require equality.
    pub fn completes(&self, previous: &Self) -> bool {
        self.version.is_some()
            && self.version == previous.version
            && self.account_key.starts_with("openai:")
            && crate::codex_quota::quota_account(&previous.account_key).is_none()
    }

    /// Resolve evidence against the confirmed owner of this slot. Only a
    /// versioned binding proves that an anonymous observation belongs to a
    /// known account. Never infer a binding in the opposite direction.
    pub fn resolve(&self, slot: &str, sampled: &Self) -> Option<Self> {
        if self.version != sampled.version {
            return None;
        }
        if self == sampled {
            return Some(self.clone());
        }
        let id = slot.strip_prefix("codex_vm:").unwrap_or(slot);
        if self.account_key.strip_prefix("codex_vm:") == Some(id) && sampled.account_key.is_empty()
        {
            return Some(sampled.clone());
        }
        let owner = self.clone().for_slot(id);
        if owner == *sampled {
            return Some(owner);
        }
        let anonymous = sampled.account_key.is_empty()
            || sampled.account_key.strip_prefix("codex_vm:") == Some(id);
        (anonymous
            && (owner.account_key.strip_prefix("codex_vm:") == Some(id)
                || owner.completes(sampled)))
        .then_some(owner)
    }

    pub fn is_empty(&self) -> bool {
        self.account_key.is_empty() && self.version.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectedNodeInfo {
    /// The exact binding at admission. A later snapshot may already name a new credential.
    #[serde(skip)]
    pub gemini_binding: Option<Box<GeminiTurnBinding>>,
    #[serde(skip)]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub provider: Provider,
    pub effective_weight_tier: u16,
    pub sub_weight: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquireResponse {
    pub lease_id: LeaseId,
    pub lease_ttl_ms: u64,
    pub selected_node: SelectedNodeInfo,
    pub resolved_pool_id: PoolId,
    pub prompt_policy: ResolvedPromptPolicy,
    pub stood_in: bool,
    pub preserve_machine_home: bool,
    pub session_gate_wait_ms: u64,
    #[serde(default)]
    pub prior_node_key: Option<NodeKey>,
    #[serde(default)]
    pub prior_generation: u64,
    #[serde(default)]
    pub keep_session_pin: bool,
    #[serde(default)]
    pub parent_node_key: Option<NodeKey>,
    #[serde(default)]
    pub reset_generation: u64,
    #[serde(default)]
    pub sticky_generation: u64,
    pub explain: DecisionExplain,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaHeaders {
    #[serde(default)]
    pub quota_util_5h_pct: Option<f32>,
    #[serde(default)]
    pub quota_util_7d_pct: Option<f32>,
    #[serde(default)]
    pub resets_at_ms: Option<u64>,
    #[serde(default)]
    pub rejected_5h: bool,
    #[serde(default)]
    pub rejected_7d: bool,
    #[serde(default)]
    pub rejected_fable_7d: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_util_fable_7d_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_5h_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_7d_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_fable_7d_at_ms: Option<u64>,
    /// When true, this payload carries failure-classification metadata only (rejection flags and
    /// cooldown reset timestamps); live utilization/reset telemetry was already ingested in real
    /// time by a stream tap and MUST NOT be replayed onto live `NodeRuntimeState` (#4590).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_live_telemetry: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailureReport {
    #[serde(default)]
    pub http_status: u16,
    #[serde(default)]
    pub error_class: ErrorClass,
    #[serde(default)]
    pub error_signature: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub retry_after_sec: Option<u64>,
    #[serde(default)]
    pub quota_headers: Option<QuotaHeaders>,
    /// Optional target cooldown scope override (`"*"`, `"group:gemini"`, `"group:3p"`,
    /// `"group:gemini-argon-wtu"`, or a specific model name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_scope: Option<CompactString>,
    /// Optional egress exit identity (e.g. `proxy_id`) so `poison_tracker` does not
    /// misclassify shared-IP edge errors across co-located slots as poison requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_id: Option<String>,
    #[serde(default)]
    pub wording_only_ban: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_reason: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default)]
    pub html_or_edge_403: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_exhausted_confirmed: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwitchRequest {
    pub release_lease_id: LeaseId,
    #[serde(default)]
    pub failure: FailureReport,
    pub next_attempt: AcquireRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub controller_epoch: CompactString,
    #[serde(default)]
    pub lease_ids: Vec<LeaseId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub ok: bool,
    pub renewed: usize,
    #[serde(default)]
    pub missing: Vec<LeaseId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitRequest {
    pub lease_id: LeaseId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitResponse {
    pub ok: bool,
    pub committed: bool,
    pub already_committed: bool,
    pub lease_found: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReleaseRequest {
    pub lease_id: LeaseId,
    #[serde(default)]
    pub outcome: ReleaseOutcome,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub error_class: Option<ErrorClass>,
    #[serde(default)]
    pub error_signature: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub retry_after_sec: Option<u64>,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub tokens_used: Option<u64>,
    #[serde(default)]
    pub quota_headers: Option<QuotaHeaders>,
    /// Optional target cooldown scope override for failure releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_scope: Option<CompactString>,
    /// Optional egress exit identity (e.g. `proxy_id`) for failure releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_id: Option<String>,
    #[serde(default)]
    pub wording_only_ban: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_reason: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default)]
    pub html_or_edge_403: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_exhausted_confirmed: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseResponse {
    pub ok: bool,
    pub released: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExplainResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_node: Option<SelectedNodeInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_pool_id: Option<PoolId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_policy: Option<ResolvedPromptPolicy>,
    pub stood_in: bool,
    pub preserve_machine_home: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    pub explain: DecisionExplain,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DrainRequest {
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    #[serde(default)]
    pub ack_batch_id: Option<u64>,
    #[serde(default)]
    pub ack_only: bool,
}

impl Default for DrainRequest {
    fn default() -> Self {
        Self {
            max_items: default_max_items(),
            ack_batch_id: None,
            ack_only: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DrainResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<u64>,
    #[serde(default)]
    pub sticky_upserts: Vec<StickyBindingDto>,
    #[serde(default)]
    pub sticky_deletes: Vec<StickyDeleteKeyDto>,
    #[serde(default)]
    pub penalty_upserts: Vec<NodePenaltyDto>,
    #[serde(default)]
    pub penalty_deletes: Vec<PenaltyDeleteKeyDto>,
    #[serde(default)]
    pub sticky_reset_watermarks: Vec<StickyResetWatermarkDto>,
    #[serde(default)]
    pub daily_session_creations: Vec<DailySessionCreationDto>,
    #[serde(default)]
    pub credential_health_upserts: Vec<PersistedCredentialHealthDto>,
    #[serde(default)]
    pub credential_health_deletes: Vec<CredentialHealthDeleteKeyDto>,
    /// Ring revisions in upserts-then-deletes order, before grant aliases
    /// collapse onto the same database key. Legacy batches omit these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub penalty_revisions: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_health_revisions: Vec<u64>,
    pub remaining: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StickyQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_id: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_type: Option<NodeType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<CompactString>,
    #[serde(default)]
    pub pool_id: Option<PoolId>,
    #[serde(default)]
    pub scope_kind: Option<StickyScopeKind>,
    #[serde(default)]
    pub model_family: Option<ModelFamily>,
    #[serde(default)]
    pub machine_id: Option<CompactString>,
    #[serde(default)]
    pub session_id: Option<CompactString>,
    #[serde(default)]
    pub node_key: Option<NodeKey>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub record_reset: Option<bool>,
}

impl StickyQuery {
    pub fn matches_binding(&self, identity: &str, kind: NodeType, id: &str, key: &str) -> bool {
        self.identity_id.as_deref().is_none_or(|s| s == identity)
            && self.node_type.is_none_or(|t| t == kind)
            && self.node_id.as_deref().is_none_or(|s| s == id)
            && self.node_key.as_deref().is_none_or(|s| s == key)
    }

    pub fn should_record_reset(&self) -> bool {
        self.record_reset.unwrap_or(true)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StickyListResponse {
    pub ok: bool,
    pub bindings: Vec<StickyBindingDto>,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StickyDeleteResponse {
    pub ok: bool,
    pub deleted: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_watermarks: Vec<StickyResetWatermarkDto>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UnrestRequest {
    pub node_key: NodeKey,
    #[serde(default)]
    pub model_scope: Option<CompactString>,
    #[serde(default)]
    pub permanent_only: bool,
    #[serde(default)]
    pub clear_ban: bool,
    #[serde(default)]
    pub credential_replaced: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnrestResponse {
    pub ok: bool,
    pub node_key: NodeKey,
    pub cleared_cooldowns: usize,
    pub sink_cleared: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerEventKind {
    Bootstrap,
    ConfigSync,
    LeaseAcquired,
    LeaseSwitched,
    LeaseCommitted,
    LeaseReleased,
    LeaseExpired,
    NodeCooldown,
    NodeSunk,
    PoisonAbort,
    AdminUnrest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchedulerEvent {
    pub cursor: String,
    pub epoch: CompactString,
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: SchedulerEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_id: Option<PoolId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_key: Option<NodeKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<RequestId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSessionEntry {
    pub session_id: CompactString,
    pub inflight: u32,
    pub is_primary: bool,
    #[serde(default)]
    pub subagents_running: u32,
    #[serde(default)]
    pub subagents_queued: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<CompactString>,
    /// Codex history display deadline. This entry consumes no idle seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiveModelCooldownEntry {
    pub model_scope: CompactString,
    pub reason: CompactString,
    pub cooldown_until_ms: u64,
    pub cooldown_left_ms: u64,
}

/// Requests a slot's kernel can run at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelSlots {
    /// In the running kernel.
    pub running: u32,
    /// After its next reload, with the memory and pids the slot has.
    pub planned: u32,
}

/// Why returning sessions get fewer extra requests than `sticky_overflow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StickyOverflowLimit {
    /// The slot's memory, pids or kernel type leave no room. A reload does not help.
    KernelCapacity,
    /// The running kernel still has its old limit.
    KernelNotReloaded,
    /// The kernel lowered its own limit for now (memory pressure).
    KernelPressure,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveNodeSnapshot {
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub enabled: bool,
    pub schedulable: bool,
    pub unschedulable_reason: Option<CompactString>,
    pub in_flight: u32,
    pub external_in_flight: u32,
    pub effective_in_flight: u32,
    pub max_concurrency: u32,
    #[serde(default)]
    pub effective_max_concurrency: u32,
    /// Extra requests of returning sessions: configured, usable now, and why fewer.
    #[serde(default)]
    pub sticky_overflow: u32,
    #[serde(default)]
    pub sticky_overflow_usable: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_overflow_limit: Option<StickyOverflowLimit>,
    #[serde(default)]
    pub kernel_busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_ready_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online_sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_sessions: Option<u32>,
    pub active_sessions: u32,
    pub max_sessions: u32,
    pub active_primary_sessions: u32,
    pub max_primary_sessions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_subagents_per_session: Option<u32>,
    pub sessions: Vec<LiveSessionEntry>,
    /// Requests waiting for THIS node: later turns behind its sticky session gate, and
    /// pool-queue requests no other node may take. A request another node may still take
    /// counts only in the pool-level `queue_depth`.
    #[serde(default)]
    pub session_queue_depth: u32,
    #[serde(default)]
    pub recent_rpm: u32,
    pub weight_tier: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_degraded: Option<bool>,
    pub sub_weight: u16,
    pub quota_util_5h_pct: f32,
    pub quota_util_7d_pct: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reset_7d_at_ms: Option<u64>,
    pub sink_seq: u64,
    pub consecutive_failures: u32,
    pub probe_in_flight: bool,
    pub permanent_unschedulable: bool,
    pub permanent_reason: Option<CompactString>,
    pub node_cooldown_until_ms: u64,
    pub cooldown_left_ms: u64,
    pub node_cooldown_reason: Option<CompactString>,
    pub active_model_cooldowns: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_cooldowns: Vec<LiveModelCooldownEntry>,
    #[serde(default)]
    pub availability_state: PoolAvailabilityState,
    #[serde(default)]
    pub restricted: bool,
    #[serde(default)]
    pub restrict_reasons: Vec<RestrictReason>,
    #[serde(default)]
    pub unavailable_reasons: Vec<UnavailableReason>,
    #[serde(default)]
    pub effective_sub_weight: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_pool: Option<MainPoolKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_verdict: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_mode: Option<CredentialHealthMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LivePoolRankEntry {
    pub node_key: NodeKey,
    pub node_id: CompactString,
    pub rank: Option<u32>,
    pub tier: u16,
    pub sub_bucket: u8,
    pub in_flight: u32,
    pub max_concurrency: u32,
    pub active_sessions: u32,
    pub max_sessions: u32,
    pub exclude_reason: Option<CompactString>,
    #[serde(default)]
    pub availability_state: PoolAvailabilityState,
    #[serde(default)]
    pub restricted: bool,
    #[serde(default)]
    pub restrict_reasons: Vec<RestrictReason>,
    #[serde(default)]
    pub unavailable_reasons: Vec<UnavailableReason>,
    #[serde(default)]
    pub effective_sub_weight: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_pool: Option<MainPoolKind>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LivePoolSnapshot {
    pub pool_id: PoolId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_pool: Option<MainPoolKind>,
    pub intra_tier_strategy: IntraTierStrategy,
    pub queue_depth: u32,
    pub queue_max: u32,
    pub ranked_nodes: Vec<LivePoolRankEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MainPoolLiveSummary {
    pub main_pool: MainPoolKind,
    pub pool_id: PoolId,
    pub strategy: IntraTierStrategy,
    pub available_count: usize,
    pub unrestricted_count: usize,
    pub restricted_count: usize,
    pub unavailable_count: usize,
    pub queue_depth: u32,
    pub queue_max: u32,
    pub nodes: Vec<LivePoolRankEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSnapshotResponse {
    pub ok: bool,
    pub ts_ms: u64,
    pub config_version: u64,
    pub active_leases: usize,
    pub active_session_gates: usize,
    pub global_queue_depth: u32,
    pub queue_max: u32,
    pub nodes: Vec<LiveNodeSnapshot>,
    pub pools: Vec<LivePoolSnapshot>,
    #[serde(default)]
    pub main_pools: BTreeMap<MainPoolKind, MainPoolLiveSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_breakers: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCredentialHealthDto {
    #[serde(default, skip_serializing_if = "CodexGrant::is_empty")]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub channel: CompactString,
    pub axis: CompactString,
    pub scope_kind: CompactString,
    pub scope_id: CompactString,
    pub code: CompactString,
    pub source: CompactString,
    pub observed_at_ms: u64,
    #[serde(default)]
    pub until_ms: u64,
    #[serde(default)]
    pub confirm_deadline_ms: u64,
    #[serde(default)]
    pub history_json: String,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialHealthDeleteKeyDto {
    #[serde(default, skip_serializing_if = "CodexGrant::is_empty")]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub axis: CompactString,
    pub scope_kind: CompactString,
    pub scope_id: CompactString,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HealthObserveRequest {
    #[serde(default, skip_serializing_if = "CodexGrant::is_empty")]
    pub codex_grant: CodexGrant,
    pub node_key: NodeKey,
    #[serde(default)]
    pub channel: Option<CompactString>,
    pub source: CompactString,
    #[serde(default)]
    pub observed_at_ms: Option<u64>,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub error_code: Option<CompactString>,
    #[serde(default)]
    pub retry_at_ms: Option<u64>,
    #[serde(default)]
    pub quota_scope_kind: Option<CompactString>,
    #[serde(default)]
    pub quota_scope_id: Option<CompactString>,
    #[serde(default)]
    pub wording_only_ban: bool,
    #[serde(default)]
    pub grant_dead: bool,
    #[serde(default)]
    pub codex_limited_until_ms: Option<u64>,
    #[serde(default)]
    pub eligibility: Option<CompactString>,
    #[serde(default)]
    pub upstream_reason: Option<CompactString>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub validation_url: Option<String>,
    #[serde(default)]
    pub appeal_url: Option<String>,
    #[serde(default)]
    pub html_or_edge_403: bool,
    #[serde(default)]
    pub quota_exhausted_confirmed: Option<bool>,
    #[serde(default)]
    pub raw_json: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthObserveResponse {
    pub ok: bool,
    pub accepted: usize,
    pub mode: CredentialHealthMode,
    pub breaker_tripped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HealthCredentialReplacedRequest {
    pub node_key: NodeKey,
    #[serde(default)]
    pub channel: Option<CompactString>,
    #[serde(default)]
    pub source: Option<CompactString>,
    #[serde(default)]
    pub observed_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthCredentialReplacedResponse {
    pub ok: bool,
    pub cleared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HealthBreakerResetRequest {
    pub platform: CompactString,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthBreakerResetResponse {
    pub ok: bool,
    pub platform: CompactString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthShadowDiffEntry {
    pub observed_at_ms: u64,
    pub node_key: NodeKey,
    pub platform: CompactString,
    pub legacy_schedulable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_reason: Option<CompactString>,
    pub shadow_schedulability: CompactString,
    pub shadow_credential: CompactString,
    pub shadow_quarantined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_reason: Option<CompactString>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthShadowPlatformStats {
    pub platform: CompactString,
    pub mode: CredentialHealthMode,
    pub observations: u64,
    pub diffs: u64,
    pub quarantined_nodes: usize,
    pub breaker_tripped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthShadowReportResponse {
    pub ok: bool,
    pub platforms: Vec<HealthShadowPlatformStats>,
    pub recent_diffs: Vec<HealthShadowDiffEntry>,
}
