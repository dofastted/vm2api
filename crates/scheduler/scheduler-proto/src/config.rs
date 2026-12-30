use crate::types::*;
use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_true() -> bool {
    true
}

fn default_weight_tier() -> u16 {
    5
}

fn default_sub_weight() -> u32 {
    10
}

fn default_max_concurrency() -> u32 {
    4
}

fn default_max_sessions() -> u32 {
    4
}

fn default_session_queue_max() -> u32 {
    16
}

pub const DEFAULT_SESSION_QUEUE_TIMEOUT_MS: u64 = 60_000;

pub fn default_session_queue_timeout_ms() -> u64 {
    DEFAULT_SESSION_QUEUE_TIMEOUT_MS
}

fn default_queue_wait_ms() -> u64 {
    15_000
}

pub const DEFAULT_RECOVERY_WAIT_MS: u64 = 30_000;

pub fn default_recovery_wait_ms() -> u64 {
    DEFAULT_RECOVERY_WAIT_MS
}

fn default_queue_max() -> u32 {
    50
}

/// §13.4: every slot-switch ticket waits this long before it becomes dispatchable (never 0).
pub const DEFAULT_SLOT_SWITCH_ENQUEUE_BUFFER_MS: u64 = 1;

pub fn default_slot_switch_enqueue_buffer_ms() -> u64 {
    DEFAULT_SLOT_SWITCH_ENQUEUE_BUFFER_MS
}

/// §5 StickyWait suggested value (sub2api `sticky_session_max_waiting`), reused by the
/// slot-switch queue lane (R5).
pub const DEFAULT_STICKY_MAX_WAITING: u32 = 3;

pub fn default_sticky_max_waiting() -> u32 {
    DEFAULT_STICKY_MAX_WAITING
}

/// §5 StickyWait suggested value (sub2api `sticky_session_wait_timeout` = 120s).
pub const DEFAULT_STICKY_WAIT_TIMEOUT_MS: u64 = 120_000;

pub fn default_sticky_wait_timeout_ms() -> u64 {
    DEFAULT_STICKY_WAIT_TIMEOUT_MS
}

/// R7 (design §4.2 / §12-3): sticky escape is on by default (sub2api `sticky_escape_enabled`).
pub fn default_sticky_escape_enabled() -> bool {
    true
}

/// R7: escape an L1 stick whose TTFT EWMA is above this (sub2api `sticky_escape_ttft_ms`).
pub const DEFAULT_STICKY_ESCAPE_TTFT_MS: u64 = 15_000;

pub fn default_sticky_escape_ttft_ms() -> u64 {
    DEFAULT_STICKY_ESCAPE_TTFT_MS
}

/// R7: escape an L1 stick whose error-rate EWMA is above this (sub2api `sticky_escape_error_rate`).
pub const DEFAULT_STICKY_ESCAPE_ERROR_RATE: f64 = 0.5;

pub fn default_sticky_escape_error_rate() -> f64 {
    DEFAULT_STICKY_ESCAPE_ERROR_RATE
}

/// R7 (#4280): per-session cooldown window after a quality-driven sticky escape.
/// Prevents rapid ping-pong escapes when a newly selected slot also experiences long-context TTFT.
pub const DEFAULT_STICKY_ESCAPE_COOLDOWN_MS: u64 = 180_000;

pub fn default_sticky_escape_cooldown_ms() -> u64 {
    DEFAULT_STICKY_ESCAPE_COOLDOWN_MS
}

fn default_machine_ttl_seconds() -> u64 {
    604_800 // 7 days
}

fn default_session_ttl_seconds() -> u64 {
    86_400 // 24 hours
}

pub fn default_session_busy_wait_ms() -> u64 {
    5_000 // 5s safe wait before spilling across accounts
}

fn default_unbound_idle_first_window_seconds() -> u64 {
    300 // 5 minutes
}
fn default_prompt_preset() -> CompactString {
    CompactString::const_new("official_full")
}

/// Enforcement mode for Codex prefill pressure guard.
/// Defaults to `Observe` so rollout is safe and non-breaking.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexPrefillGuardMode {
    Off,
    #[default]
    Observe,
    Enforce,
    Rct,
}

fn default_prefill_eta_drain() -> f64 {
    0.65
}
fn default_prefill_eta_hard() -> f64 {
    1.0
}
fn default_prefill_tau_short_sec() -> f64 {
    900.0
}
fn default_prefill_tau_mid_sec() -> f64 {
    5400.0
}
fn default_prefill_tau_long_sec() -> f64 {
    18000.0
}
fn default_prefill_alpha2() -> f64 {
    0.8
}
fn default_prefill_u0_tokens() -> f64 {
    100_000.0
}
fn default_prefill_alpha_c() -> f64 {
    0.02
}
fn default_prefill_alpha_y() -> f64 {
    0.15
}
fn default_prefill_beta_short() -> f64 {
    0.55
}
fn default_prefill_beta_mid() -> f64 {
    0.30
}
fn default_prefill_beta_long() -> f64 {
    0.15
}
fn default_prefill_scale_short() -> f64 {
    2_500_000.0
}
fn default_prefill_scale_mid() -> f64 {
    7_500_000.0
}
fn default_prefill_scale_long() -> f64 {
    20_000_000.0
}
fn default_prefill_headroom_gamma() -> f64 {
    1.5
}
fn default_prefill_ramp_rho0() -> f64 {
    0.15
}
fn default_prefill_ramp_tau_sec() -> f64 {
    5400.0
}
fn default_prefill_ramp_min_u_tokens() -> u64 {
    10_000
}
fn default_prefill_rct_e1_cap_tokens() -> u64 {
    30_000
}

/// Three-scale continuous-time prefill pressure control and post-recovery ramp envelope
/// configuration for Codex slots.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexPrefillGuardConfig {
    #[serde(default)]
    pub mode: CodexPrefillGuardMode,
    #[serde(default = "default_prefill_eta_drain")]
    pub eta_drain: f64,
    #[serde(default = "default_prefill_eta_hard")]
    pub eta_hard: f64,
    #[serde(default = "default_prefill_tau_short_sec")]
    pub tau_short_sec: f64,
    #[serde(default = "default_prefill_tau_mid_sec")]
    pub tau_mid_sec: f64,
    #[serde(default = "default_prefill_tau_long_sec")]
    pub tau_long_sec: f64,
    #[serde(default = "default_prefill_alpha2")]
    pub alpha2: f64,
    #[serde(default = "default_prefill_u0_tokens")]
    pub u0_tokens: f64,
    #[serde(default = "default_prefill_alpha_c")]
    pub alpha_c: f64,
    #[serde(default = "default_prefill_alpha_y")]
    pub alpha_y: f64,
    #[serde(default = "default_prefill_beta_short")]
    pub beta_short: f64,
    #[serde(default = "default_prefill_beta_mid")]
    pub beta_mid: f64,
    #[serde(default = "default_prefill_beta_long")]
    pub beta_long: f64,
    #[serde(default = "default_prefill_scale_short")]
    pub scale_short: f64,
    #[serde(default = "default_prefill_scale_mid")]
    pub scale_mid: f64,
    #[serde(default = "default_prefill_scale_long")]
    pub scale_long: f64,
    #[serde(default = "default_prefill_headroom_gamma")]
    pub headroom_gamma: f64,
    #[serde(default = "default_prefill_ramp_rho0")]
    pub ramp_rho0: f64,
    #[serde(default = "default_prefill_ramp_tau_sec")]
    pub ramp_tau_sec: f64,
    #[serde(default = "default_prefill_ramp_min_u_tokens")]
    pub ramp_min_u_tokens: u64,
    #[serde(default = "default_prefill_rct_e1_cap_tokens")]
    pub rct_e1_uncached_cap_tokens: u64,
}

impl Default for CodexPrefillGuardConfig {
    fn default() -> Self {
        Self {
            mode: CodexPrefillGuardMode::Observe,
            eta_drain: default_prefill_eta_drain(),
            eta_hard: default_prefill_eta_hard(),
            tau_short_sec: default_prefill_tau_short_sec(),
            tau_mid_sec: default_prefill_tau_mid_sec(),
            tau_long_sec: default_prefill_tau_long_sec(),
            alpha2: default_prefill_alpha2(),
            u0_tokens: default_prefill_u0_tokens(),
            alpha_c: default_prefill_alpha_c(),
            alpha_y: default_prefill_alpha_y(),
            beta_short: default_prefill_beta_short(),
            beta_mid: default_prefill_beta_mid(),
            beta_long: default_prefill_beta_long(),
            scale_short: default_prefill_scale_short(),
            scale_mid: default_prefill_scale_mid(),
            scale_long: default_prefill_scale_long(),
            headroom_gamma: default_prefill_headroom_gamma(),
            ramp_rho0: default_prefill_ramp_rho0(),
            ramp_tau_sec: default_prefill_ramp_tau_sec(),
            ramp_min_u_tokens: default_prefill_ramp_min_u_tokens(),
            rct_e1_uncached_cap_tokens: default_prefill_rct_e1_cap_tokens(),
        }
    }
}

/// Global Codex soft utilization gates (`routing.codex.quota.limit_*` fractions).
/// Serde field defaults (0.95) preserve legacy Rust admission when JSON omits the object.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodexQuotaPolicy {
    /// Optional cutoff for new conversations only. Zero keeps legacy admission.
    #[serde(default)]
    pub new_session_ratio: f64,
    /// Distinct stable sessions per Codex account and day. Zero disables accounting.
    #[serde(default)]
    pub daily_session_limit: u32,
    /// Maximum generated images per Codex account and day. Zero disables the cap.
    #[serde(default)]
    pub daily_image_limit: u32,
    #[serde(default = "default_codex_quota_limit_5h")]
    pub limit_5h: f64,
    #[serde(default = "default_codex_quota_limit_7d")]
    pub limit_7d: f64,
    /// Optional cap on the sum of in-flight leases across every Codex node sharing one upstream
    /// account (`account_session_key` with the `openai:` prefix). `0` (the default) keeps the
    /// cap off, so per-node capacity alone governs exactly as before.
    #[serde(default)]
    pub account_max_concurrency: u32,
    /// Three-scale prefill pressure guard & recovery ramp configuration.
    #[serde(default)]
    pub prefill_guard: CodexPrefillGuardConfig,
}

fn default_codex_quota_limit_5h() -> f64 {
    0.95
}

fn default_codex_quota_limit_7d() -> f64 {
    0.95
}

impl Default for CodexQuotaPolicy {
    fn default() -> Self {
        Self {
            new_session_ratio: 0.0,
            daily_session_limit: 0,
            daily_image_limit: 0,
            limit_5h: default_codex_quota_limit_5h(),
            limit_7d: default_codex_quota_limit_7d(),
            account_max_concurrency: 0,
            prefill_guard: CodexPrefillGuardConfig::default(),
        }
    }
}

impl CodexQuotaPolicy {
    pub const LEGACY_FALLBACK_PCT: f32 = 95.0;

    pub fn limit_5h_percent(&self) -> f32 {
        Self::fraction_to_threshold_pct(self.limit_5h)
    }

    pub fn limit_7d_percent(&self) -> f32 {
        Self::fraction_to_threshold_pct(self.limit_7d)
    }

    fn fraction_to_threshold_pct(v: f64) -> f32 {
        if !v.is_finite() {
            return Self::LEGACY_FALLBACK_PCT;
        }
        let clamped = v.clamp(0.3, 1.0);
        (clamped * 100.0) as f32
    }
}

fn default_global_prompt_mode() -> SystemPromptMode {
    SystemPromptMode::Official
}

fn default_pool_prompt_mode() -> SystemPromptMode {
    SystemPromptMode::InheritGlobal
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GlobalPromptPolicy {
    #[serde(default = "default_global_prompt_mode")]
    pub mode: SystemPromptMode,
    #[serde(default = "default_prompt_preset")]
    pub preset: CompactString,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub client_system_policy: ClientSystemPolicy,
}

impl Default for GlobalPromptPolicy {
    fn default() -> Self {
        Self {
            mode: default_global_prompt_mode(),
            preset: default_prompt_preset(),
            text: String::new(),
            client_system_policy: ClientSystemPolicy::PrependPool,
        }
    }
}

fn default_anthropic_limit_5h() -> f64 {
    0.85
}

fn default_anthropic_limit_7d() -> f64 {
    0.80
}

fn default_exhaustion_guard_new_session() -> f64 {
    0.90
}

fn default_exhaustion_guard_stop() -> f64 {
    0.97
}

fn default_gate_overshoot() -> f64 {
    0.05
}

fn default_critical_band() -> f64 {
    0.05
}

fn default_large_cold_uncached_tokens() -> u64 {
    100_000
}

fn default_fable_share() -> f64 {
    0.5
}

fn default_utc_timezone() -> CompactString {
    CompactString::const_new("UTC")
}

/// Per-tier Anthropic quota and concurrency limits (`tiers.{default|pro|max}`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicTierPolicy {
    #[serde(default = "default_anthropic_limit_5h", alias = "safety_ratio")]
    pub limit_5h: f64,
    #[serde(default = "default_anthropic_limit_7d", alias = "weekly_safety_ratio")]
    pub limit_7d: f64,
    /// Optional tier concurrency cap (`0` = inherit `node.capacity.max_concurrency`).
    #[serde(default)]
    pub max_concurrency: u32,
    /// Optional tier RPM cap (`0` = inherit `node.capacity.max_rpm`).
    #[serde(default)]
    pub max_rpm: u32,
}

impl AnthropicTierPolicy {
    pub fn default_tier() -> Self {
        Self {
            limit_5h: 0.85,
            limit_7d: 0.80,
            max_concurrency: 0,
            max_rpm: 0,
        }
    }

    pub fn pro_tier() -> Self {
        Self {
            limit_5h: 0.85,
            limit_7d: 0.80,
            max_concurrency: 0,
            max_rpm: 0,
        }
    }

    pub fn max_tier() -> Self {
        Self {
            limit_5h: 0.95,
            limit_7d: 0.95,
            max_concurrency: 0,
            max_rpm: 0,
        }
    }
}

impl Default for AnthropicTierPolicy {
    fn default() -> Self {
        Self::default_tier()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicTierPolicies {
    #[serde(default = "AnthropicTierPolicy::default_tier")]
    pub default: AnthropicTierPolicy,
    #[serde(default = "AnthropicTierPolicy::pro_tier")]
    pub pro: AnthropicTierPolicy,
    #[serde(default = "AnthropicTierPolicy::max_tier")]
    pub max: AnthropicTierPolicy,
}

impl Default for AnthropicTierPolicies {
    fn default() -> Self {
        Self {
            default: AnthropicTierPolicy::default_tier(),
            pro: AnthropicTierPolicy::pro_tier(),
            max: AnthropicTierPolicy::max_tier(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicWeeklySplitPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_fable_share")]
    pub fable_share: f64,
}

impl Default for AnthropicWeeklySplitPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            fable_share: default_fable_share(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicDailySessionGatePolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_utc_timezone")]
    pub reset_timezone: CompactString,
    /// Tier key (`default`, `pro`, `max_5x`, `max_20x`, `team`, `enterprise`) -> daily new session limit (`0` = unlimited).
    #[serde(default)]
    pub tier_limits: BTreeMap<CompactString, u32>,
    /// Tier key -> new sessions allowed per rolling 60-minute window (`0` / absent = unlimited).
    #[serde(default)]
    pub hourly_tier_limits: BTreeMap<CompactString, u32>,
}

impl Default for AnthropicDailySessionGatePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            reset_timezone: default_utc_timezone(),
            tier_limits: BTreeMap::new(),
            hourly_tier_limits: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicQuotaRules {
    #[serde(default = "default_true")]
    pub block_on_5h: bool,
    #[serde(default = "default_true")]
    pub block_on_7d: bool,
    #[serde(default)]
    pub exhaustion_guard: bool,
    #[serde(default = "default_exhaustion_guard_new_session")]
    pub exhaustion_guard_new_session: f64,
    #[serde(default = "default_exhaustion_guard_stop")]
    pub exhaustion_guard_stop: f64,
    #[serde(default = "default_gate_overshoot")]
    pub gate_overshoot: f64,
    #[serde(default = "default_true")]
    pub guard_large_cold: bool,
    #[serde(default = "default_critical_band")]
    pub critical_band: f64,
    #[serde(default = "default_large_cold_uncached_tokens")]
    pub large_cold_uncached_tokens: u64,
    #[serde(default = "default_true")]
    pub fable_requires_max: bool,
    /// Independent Fable weekly (7d_oi) gate: when true, a Fable window at its limit
    /// stops dispatching Fable requests ONLY (#4073) — the shared 5h/7d gates keep
    /// serving other models at their own levels. The Fable utilization is read from
    /// the dedicated telemetry field, not derived from the shared windows.
    #[serde(default)]
    pub fable_7d_gate: bool,
    #[serde(default)]
    pub weekly_split: AnthropicWeeklySplitPolicy,
    #[serde(default)]
    pub daily_session_gate: AnthropicDailySessionGatePolicy,
}

impl Default for AnthropicQuotaRules {
    fn default() -> Self {
        Self {
            block_on_5h: true,
            block_on_7d: true,
            exhaustion_guard: false,
            exhaustion_guard_new_session: default_exhaustion_guard_new_session(),
            exhaustion_guard_stop: default_exhaustion_guard_stop(),
            gate_overshoot: default_gate_overshoot(),
            guard_large_cold: true,
            critical_band: default_critical_band(),
            large_cold_uncached_tokens: default_large_cold_uncached_tokens(),
            fable_requires_max: true,
            fable_7d_gate: false,
            weekly_split: AnthropicWeeklySplitPolicy::default(),
            daily_session_gate: AnthropicDailySessionGatePolicy::default(),
        }
    }
}

/// Global Anthropic quota, exhaustion guard, Fable weekly split, large-cold guard,
/// and atomic daily session creation gate policy synced from control-plane config.
///
/// Deserializes both the canonical nested `{ tiers, quota: { ... } }` structure and
/// flat top-level rule fields (e.g. `{ tiers, fable_requires_max, block_on_5h, ... }`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AnthropicQuotaPolicy {
    #[serde(default)]
    pub tiers: AnthropicTierPolicies,
    #[serde(default)]
    pub quota: AnthropicQuotaRules,
}

#[derive(Deserialize)]
struct AnthropicQuotaPolicyWire {
    #[serde(default)]
    tiers: AnthropicTierPolicies,
    #[serde(default)]
    quota: Option<AnthropicQuotaRules>,
    #[serde(default)]
    block_on_5h: Option<bool>,
    #[serde(default)]
    block_on_7d: Option<bool>,
    #[serde(default)]
    exhaustion_guard: Option<bool>,
    #[serde(default)]
    exhaustion_guard_new_session: Option<f64>,
    #[serde(default)]
    exhaustion_guard_stop: Option<f64>,
    #[serde(default)]
    gate_overshoot: Option<f64>,
    #[serde(default)]
    guard_large_cold: Option<bool>,
    #[serde(default)]
    critical_band: Option<f64>,
    #[serde(default)]
    large_cold_uncached_tokens: Option<u64>,
    #[serde(default)]
    fable_requires_max: Option<bool>,
    #[serde(default)]
    fable_7d_gate: Option<bool>,
    #[serde(default)]
    weekly_split: Option<AnthropicWeeklySplitPolicy>,
    #[serde(default)]
    daily_session_gate: Option<AnthropicDailySessionGatePolicy>,
}

impl<'de> Deserialize<'de> for AnthropicQuotaPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = AnthropicQuotaPolicyWire::deserialize(deserializer)?;
        let mut quota = wire.quota.unwrap_or_default();
        if let Some(v) = wire.block_on_5h {
            quota.block_on_5h = v;
        }
        if let Some(v) = wire.block_on_7d {
            quota.block_on_7d = v;
        }
        if let Some(v) = wire.exhaustion_guard {
            quota.exhaustion_guard = v;
        }
        if let Some(v) = wire.exhaustion_guard_new_session {
            quota.exhaustion_guard_new_session = v;
        }
        if let Some(v) = wire.exhaustion_guard_stop {
            quota.exhaustion_guard_stop = v;
        }
        if let Some(v) = wire.gate_overshoot {
            quota.gate_overshoot = v;
        }
        if let Some(v) = wire.guard_large_cold {
            quota.guard_large_cold = v;
        }
        if let Some(v) = wire.critical_band {
            quota.critical_band = v;
        }
        if let Some(v) = wire.large_cold_uncached_tokens {
            quota.large_cold_uncached_tokens = v;
        }
        if let Some(v) = wire.fable_requires_max {
            quota.fable_requires_max = v;
        }
        if let Some(v) = wire.fable_7d_gate {
            quota.fable_7d_gate = v;
        }
        if let Some(v) = wire.weekly_split {
            quota.weekly_split = v;
        }
        if let Some(v) = wire.daily_session_gate {
            quota.daily_session_gate = v;
        }
        Ok(Self {
            tiers: wire.tiers,
            quota,
        })
    }
}

impl AnthropicQuotaPolicy {
    pub fn resolve_tier_policy(&self, plan_tier: Option<&str>) -> &AnthropicTierPolicy {
        let lower = plan_tier.unwrap_or("").trim().to_ascii_lowercase();
        if lower == "max" || lower.starts_with("max_") || lower.contains("claude_max") {
            &self.tiers.max
        } else if lower == "pro" {
            &self.tiers.pro
        } else {
            &self.tiers.default
        }
    }

    pub fn is_max_plan(plan_tier: Option<&str>) -> bool {
        let lower = plan_tier.unwrap_or("").trim().to_ascii_lowercase();
        lower == "max" || lower.starts_with("max_") || lower.contains("claude_max")
    }

    pub fn resolve_daily_session_tier(plan_tier: Option<&str>) -> &'static str {
        let lower = plan_tier.unwrap_or("").trim().to_ascii_lowercase();
        if lower.contains("max_20x") || lower == "20x" {
            "max_20x"
        } else if lower.contains("max_5x") || lower == "5x" || lower == "max" {
            "max_5x"
        } else if lower.contains("enterprise") {
            "enterprise"
        } else if lower.contains("team") {
            "team"
        } else if lower == "pro" {
            "pro"
        } else {
            "default"
        }
    }
}

/// Per-node quota override layered over `AnthropicQuotaPolicy`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeQuotaOverride {
    /// Derived from the Claude subscription and seat, independent of the quota tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fable_plan_eligible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_5h: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_7d: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_on_5h: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_on_7d: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_split: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_session_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_image_limit: Option<u32>,
}

/// Per-node active working hours window (`start`/`end` in `"HH:MM"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveHoursWindow {
    #[serde(default)]
    pub start: CompactString,
    #[serde(default)]
    pub end: CompactString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<CompactString>,
    /// Allowed start weekdays (`0` = Sunday .. `6` = Saturday). Empty/None = every day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<Vec<u8>>,
    /// Optional explicit UTC offset in minutes when caller pre-resolved DST/IANA offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_minutes: Option<i32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialHealthMode {
    Off,
    Shadow,
    #[default]
    Enforce,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CredentialHealthPolicy {
    #[serde(default)]
    pub claude: CredentialHealthMode,
    #[serde(default)]
    pub codex: CredentialHealthMode,
    #[serde(default)]
    pub gemini: CredentialHealthMode,
}

impl CredentialHealthPolicy {
    pub const fn mode_for_node_type(self, node_type: NodeType) -> CredentialHealthMode {
        match node_type {
            NodeType::ClaudeVm => self.claude,
            NodeType::CodexVm => self.codex,
            NodeType::GeminiEnv => self.gemini,
            NodeType::ApiEndpoint => CredentialHealthMode::Off,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GeminiTurnBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_generation: Option<String>,
    #[serde(default)]
    pub api_key: bool,
    #[serde(default)]
    pub resources: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    #[serde(default)]
    pub config_version: u64,
    #[serde(default)]
    pub global_prompt_policy: GlobalPromptPolicy,
    #[serde(default)]
    pub trusted_downgrade_pool_ids: Vec<PoolId>,
    #[serde(default)]
    pub pools: Vec<PoolConfig>,
    #[serde(default)]
    pub nodes: Vec<BackendNodeConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gemini_turn_bindings: BTreeMap<NodeKey, GeminiTurnBinding>,
    /// Local topology owner could not obtain a usable host inventory. Never a grant.
    #[serde(skip)]
    pub gemini_inventory_unavailable: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub codex_grant_versions: BTreeMap<NodeKey, u64>,
    /// Local-only discriminator for different members of one ChatGPT workspace.
    #[serde(skip)]
    pub codex_member_hashes: BTreeMap<NodeKey, [u8; 32]>,
    #[serde(default)]
    pub codex_quota: CodexQuotaPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_quota: Option<AnthropicQuotaPolicy>,
    #[serde(default)]
    pub credential_health: CredentialHealthPolicy,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMaskMode {
    #[default]
    Inherit,
    On,
    Off,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolConfig {
    pub id: PoolId,
    #[serde(default)]
    pub slug: CompactString,
    #[serde(default)]
    pub name: CompactString,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub exclusive_members: bool,
    #[serde(default)]
    pub provider_scope: ProviderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_pool: Option<MainPoolKind>,
    #[serde(default)]
    pub plan_tags: Vec<CompactString>,
    #[serde(default)]
    pub pool_role: PoolRole,
    #[serde(default)]
    pub sort_order: i32,
    #[serde(default)]
    pub fallback_pool_id: Option<PoolId>,
    #[serde(default)]
    pub allow_cross_prompt_fallback: bool,
    #[serde(default)]
    pub intra_tier_strategy: IntraTierStrategy,
    #[serde(default = "default_session_queue_max")]
    pub session_queue_max: u32,
    #[serde(default = "default_session_queue_timeout_ms")]
    pub session_queue_timeout_ms: u64,
    #[serde(default = "default_queue_wait_ms")]
    pub queue_wait_ms: u64,
    #[serde(default = "default_recovery_wait_ms")]
    pub recovery_wait_ms: u64,
    #[serde(default = "default_queue_max")]
    pub queue_max: u32,
    /// Buffer before a slot-switch ticket (ban / sticky escape / cross-account 429 /
    /// SessionGate overflow) becomes dispatchable. `0` is treated as 1ms.
    #[serde(default = "default_slot_switch_enqueue_buffer_ms")]
    pub slot_switch_enqueue_buffer_ms: u64,
    /// Slot-switch queue lane depth; overflow falls back to `queue_max`. A ticket in this lane
    /// waits the regular queue wait, like any other queue ticket.
    #[serde(default = "default_sticky_max_waiting")]
    pub sticky_max_waiting: u32,
    /// Reserved for the §5 StickyWait on a busy L1 node; currently read by nothing. Slot-switch
    /// tickets do NOT use it: they wait the regular queue wait (decision 4).
    #[serde(default = "default_sticky_wait_timeout_ms")]
    pub sticky_wait_timeout_ms: u64,
    /// R7: leave a live L1 stick when its node's quality EWMA crosses a threshold.
    /// `Strict` overflow pools never escape.
    #[serde(default = "default_sticky_escape_enabled")]
    pub sticky_escape_enabled: bool,
    /// R7: TTFT EWMA threshold (ms); escape when the EWMA is strictly above it.
    #[serde(default = "default_sticky_escape_ttft_ms")]
    pub sticky_escape_ttft_ms: u64,
    /// R7: error-rate EWMA threshold (0..=1); escape when the EWMA is strictly above it.
    #[serde(default = "default_sticky_escape_error_rate")]
    pub sticky_escape_error_rate: f64,
    /// R7 (#4280): per-session cooldown window (ms) after a quality escape.
    #[serde(default = "default_sticky_escape_cooldown_ms")]
    pub sticky_escape_cooldown_ms: u64,
    #[serde(default = "default_true")]
    pub machine_sticky_enabled: bool,
    #[serde(default = "default_machine_ttl_seconds")]
    pub machine_ttl_seconds: u64,
    #[serde(default = "default_true")]
    pub session_sticky_enabled: bool,
    #[serde(default = "default_session_ttl_seconds")]
    pub session_ttl_seconds: u64,
    /// Safe default: 5000ms wait before spilling to another account.
    #[serde(default = "default_session_busy_wait_ms")]
    pub session_busy_wait_ms: u64,
    /// Safe default: WaitThenSpill (avoids instant cross-pool session diffusion).
    #[serde(default)]
    pub session_overflow_policy: SessionOverflowPolicy,
    /// Claude VM history admission. An absent override inherits routing.pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_foreign_session: Option<CompactString>,
    /// Window (seconds) during which another conversation's session stick marks
    /// a node as occupied for unbound requests (`0` disables idle-first).
    #[serde(default = "default_unbound_idle_first_window_seconds")]
    pub unbound_idle_first_window_seconds: u64,
    #[serde(default = "default_pool_prompt_mode")]
    pub system_prompt_mode: SystemPromptMode,
    #[serde(default = "default_prompt_preset")]
    pub system_prompt_preset: CompactString,
    #[serde(default)]
    pub system_prompt_text: String,
    #[serde(default)]
    pub client_system_policy: ClientSystemPolicy,
    #[serde(default)]
    pub jev_profile: JevProfile,
    /// Optional pool-level runtime capability gate (e.g. `os_kvm_native_smbios`,
    /// `vsock_transport_v1`). Empty/omitted preserves 100% legacy behavior.
    #[serde(default)]
    pub required_runtime_capabilities: Vec<String>,
    /// Optional pool-level model allowlist / tier tokens (`@anthropic:new`, `@anthropic:legacy`, or explicit model IDs).
    /// Empty means unrestricted.
    #[serde(default)]
    pub allowed_models: Vec<CompactString>,
    /// Preserve malformed legacy JSON separately from an intentionally empty allowlist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_model_rules_invalid: bool,
    #[serde(default)]
    pub prompt_mask_mode: PromptMaskMode,
    #[serde(default)]
    pub thinking_signature_replace_mode: ThinkingSignatureReplaceMode,
    #[serde(default)]
    pub members: Vec<PoolMemberConfig>,
}

impl PoolConfig {
    pub fn idle_window_ms(&self) -> u64 {
        self.unbound_idle_first_window_seconds
            .min(self.session_ttl_seconds)
            .saturating_mul(1000)
    }

    /// Resolve canonical main pool (`anthropic | openai | google`), auto-deriving
    /// from virtual pool ID or `provider_scope` when `main_pool` is omitted.
    pub fn resolved_main_pool(&self) -> Option<MainPoolKind> {
        self.main_pool
            .or_else(|| MainPoolKind::from_pool_id(&self.id))
            .or_else(|| MainPoolKind::from_provider_scope(self.provider_scope))
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            id: CompactString::const_new(""),
            slug: CompactString::const_new(""),
            name: CompactString::const_new(""),
            enabled: true,
            exclusive_members: false,
            provider_scope: ProviderScope::Mixed,
            main_pool: None,
            plan_tags: Vec::new(),
            pool_role: PoolRole::Standard,
            sort_order: 0,
            fallback_pool_id: None,
            allow_cross_prompt_fallback: false,
            intra_tier_strategy: IntraTierStrategy::Balanced,
            session_queue_max: default_session_queue_max(),
            session_queue_timeout_ms: default_session_queue_timeout_ms(),
            queue_wait_ms: default_queue_wait_ms(),
            recovery_wait_ms: default_recovery_wait_ms(),
            queue_max: default_queue_max(),
            slot_switch_enqueue_buffer_ms: default_slot_switch_enqueue_buffer_ms(),
            sticky_max_waiting: default_sticky_max_waiting(),
            sticky_wait_timeout_ms: default_sticky_wait_timeout_ms(),
            sticky_escape_enabled: default_sticky_escape_enabled(),
            sticky_escape_ttft_ms: default_sticky_escape_ttft_ms(),
            sticky_escape_error_rate: default_sticky_escape_error_rate(),
            sticky_escape_cooldown_ms: default_sticky_escape_cooldown_ms(),
            machine_sticky_enabled: true,
            machine_ttl_seconds: default_machine_ttl_seconds(),
            session_sticky_enabled: true,
            session_ttl_seconds: default_session_ttl_seconds(),
            session_busy_wait_ms: default_session_busy_wait_ms(),
            session_overflow_policy: SessionOverflowPolicy::WaitThenSpill,
            reject_foreign_session: None,
            unbound_idle_first_window_seconds: default_unbound_idle_first_window_seconds(),
            system_prompt_mode: default_pool_prompt_mode(),
            system_prompt_preset: default_prompt_preset(),
            system_prompt_text: String::new(),
            client_system_policy: ClientSystemPolicy::PrependPool,
            jev_profile: JevProfile::InheritGlobal,
            required_runtime_capabilities: Vec::new(),
            allowed_models: Vec::new(),
            image_model_rules_invalid: false,
            prompt_mask_mode: PromptMaskMode::Inherit,
            thinking_signature_replace_mode: ThinkingSignatureReplaceMode::Inherit,
            members: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolMemberConfig {
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub member_role: MemberRole,
    #[serde(default)]
    pub weight_tier_override: Option<u16>,
    #[serde(default)]
    pub sub_weight_override: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mask_override: Option<PromptMaskMode>,
    #[serde(default)]
    pub member_order: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeCapacityConfig {
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
    #[serde(default = "default_max_sessions")]
    pub max_sessions: u32,
    #[serde(default)]
    pub max_primary_sessions: Option<u32>,
    #[serde(default)]
    pub max_subagents_per_session: Option<u32>,
    #[serde(default)]
    pub max_rpm: Option<u32>,
    /// Requests that sessions returning to this node may run above its limits.
    #[serde(default)]
    pub sticky_overflow: u32,
}

impl Default for NodeCapacityConfig {
    fn default() -> Self {
        Self {
            max_concurrency: default_max_concurrency(),
            max_sessions: default_max_sessions(),
            max_primary_sessions: None,
            max_subagents_per_session: None,
            max_rpm: None,
            sticky_overflow: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackendNodeConfig {
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub provider: Provider,
    /// Protocol for api_endpoint nodes (e.g. "anthropic", "openai", "google").
    #[serde(default)]
    pub protocol: Option<CompactString>,
    #[serde(default)]
    pub owner_id: Option<CompactString>,
    #[serde(default)]
    pub plan_tier: Option<CompactString>,
    #[serde(default)]
    pub weight_tier_mode: WeightTierMode,
    #[serde(default = "default_weight_tier")]
    pub weight_tier: u16,
    /// Pre-computed 1..7 tier when `weight_tier_mode == Auto7dReset`.
    #[serde(default)]
    pub auto_weight_tier: Option<u16>,
    #[serde(default = "default_sub_weight")]
    pub sub_weight: u32,
    /// Empty means all models for this node's provider are supported.
    #[serde(default)]
    pub supported_models: Vec<CompactString>,
    #[serde(default)]
    pub capacity: NodeCapacityConfig,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Account/ quota park window end (epoch ms). Bootstrap baseline; telemetry overrides.
    #[serde(default)]
    pub temp_unschedulable_until_ms: Option<u64>,
    #[serde(default)]
    pub temp_unschedulable_reason: Option<String>,
    /// Optional per-node quota override layered over `ConfigSnapshot.anthropic_quota`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_override: Option<NodeQuotaOverride>,
    /// Optional per-node explicit model allowlist (empty = unrestricted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_allowlist: Vec<CompactString>,
    /// Optional per-node active working hours window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_hours_window: Option<ActiveHoursWindow>,
    /// Optional canonical account key for daily session accounting across VMs sharing one account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_session_key: Option<CompactString>,
    /// Whether this Codex node currently has spendable credits waiving 5h/7d quota windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_spendable_credits: Option<bool>,
    /// Epoch ms until which `has_spendable_credits == Some(true)` remains valid (`fetched_at + 10m`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_credits_expires_at_ms: Option<u64>,
    /// Optional raw decimal credit balance string reported by Codex (`x-codex-credits-balance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_credits_balance: Option<CompactString>,
    /// Prior trust parameter θ_i ∈ (0, 1] for Codex prefill pressure control (C0: never rejects admission).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_trust_theta: Option<f64>,
    /// Plan capacity multiplier κ_i for Codex prefill pressure control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_plan_kappa: Option<f64>,
}

/// TTL for a Codex credits reading waiving 5h/7d quota windows (matches `CODEX_CREDITS_TTL_MS`).
pub const CODEX_CREDITS_TTL_MS: u64 = 10 * 60 * 1000;

pub const AUTO_WEIGHT_TIER_DAY_MS: u64 = 24 * 60 * 60 * 1000;

impl BackendNodeConfig {
    pub fn resolved_main_pool(&self) -> Option<MainPoolKind> {
        MainPoolKind::from_node(self.node_type, self.provider, self.protocol.as_deref())
    }
    pub fn effective_base_weight_tier(&self) -> u16 {
        if self.node_type == NodeType::CodexVm {
            return 1;
        }
        let raw = match self.weight_tier_mode {
            WeightTierMode::Manual => self.weight_tier,
            WeightTierMode::Auto7dReset => self.auto_weight_tier.unwrap_or(self.weight_tier),
        };
        raw.clamp(1, 10)
    }

    /// Resolve effective base weight tier using live `quota_reset_7d_at_ms` when
    /// `weight_tier_mode == Auto7dReset`. Matches `automaticScheduleLevel()` in
    /// `src/lib/pool/credential-weight.mjs` (`7 - floor((reset - now) / 24h)` clamped to `1..=7`).
    /// Codex requires a dated weekly boundary even for legacy manual snapshots.
    pub fn effective_base_weight_tier_at(
        &self,
        live_reset_7d_at_ms: Option<u64>,
        now_ms: u64,
    ) -> u16 {
        if self.node_type != NodeType::CodexVm && self.weight_tier_mode == WeightTierMode::Manual {
            return self.effective_base_weight_tier();
        }
        let Some(reset) = live_reset_7d_at_ms.filter(|&ms| ms > 0) else {
            return self.effective_base_weight_tier();
        };
        if reset <= now_ms {
            return 1;
        }
        let full_days_remaining = (reset - now_ms) / AUTO_WEIGHT_TIER_DAY_MS;
        7u64.saturating_sub(full_days_remaining).max(1) as u16
    }

    pub fn is_anthropic_prompt_eligible(&self) -> bool {
        match self.node_type {
            NodeType::ClaudeVm => true,
            NodeType::CodexVm | NodeType::GeminiEnv => false,
            NodeType::ApiEndpoint => self
                .protocol
                .as_deref()
                .map(|p| p.eq_ignore_ascii_case("anthropic"))
                .unwrap_or(self.provider == Provider::Anthropic),
        }
    }
}

/// A pass over an authorized pool. Mixed pools have separate account and channel passes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRoute {
    pub pool_id: PoolId,
    pub node_keys: Vec<NodeKey>,
    /// An administrator's preferred pool takes precedence over cross-pool affinity.
    #[serde(default)]
    pub preferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_routes: Vec<ResourceRoute>,
    #[serde(default)]
    pub api_key_id: CompactString,
    #[serde(default)]
    pub pool_binding_mode: PoolBindingMode,
    #[serde(default)]
    pub default_pool_id: Option<PoolId>,
    #[serde(default)]
    pub allowed_pool_ids: Vec<PoolId>,
    /// Empty means no additional model restriction.
    #[serde(default)]
    pub allowed_models: Vec<CompactString>,
    /// Image-only requests carry the canonical ID first, then exact aliases and snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_model_ids: Option<Vec<String>>,
    #[serde(default)]
    pub owner_id: Option<CompactString>,
    /// When true, key may only use nodes explicitly owned by `owner_id`.
    #[serde(default)]
    pub strict_tenant_only: bool,
    /// Optional legacy per-node allowlist; empty means all pool members allowed.
    #[serde(default)]
    pub allowed_node_keys: Vec<NodeKey>,
}

#[cfg(test)]
mod tests {
    use super::PoolConfig;
    use crate::explain::ExcludeReason;

    #[test]
    fn pool_config_required_runtime_capabilities_defaults_to_empty_for_compat() {
        let legacy_json = r#"{
            "id": "pool_legacy",
            "members": []
        }"#;
        let pool: PoolConfig = serde_json::from_str(legacy_json).expect("legacy PoolConfig json");
        assert!(pool.required_runtime_capabilities.is_empty());
        assert_eq!(
            serde_json::to_string(&ExcludeReason::CapabilityMismatch).unwrap(),
            "\"capability_mismatch\""
        );
    }

    #[test]
    fn fable_7d_gate_is_read_from_nested_and_flat_wire_forms() {
        use super::AnthropicQuotaPolicy;
        let default: AnthropicQuotaPolicy = serde_json::from_str("{}").unwrap();
        assert!(!default.quota.fable_7d_gate);
        let nested: AnthropicQuotaPolicy =
            serde_json::from_str(r#"{"quota":{"fable_7d_gate":true}}"#).unwrap();
        assert!(nested.quota.fable_7d_gate);
        let flat: AnthropicQuotaPolicy = serde_json::from_str(r#"{"fable_7d_gate":true}"#).unwrap();
        assert!(flat.quota.fable_7d_gate);
        let both: AnthropicQuotaPolicy =
            serde_json::from_str(r#"{"quota":{"fable_7d_gate":false},"fable_7d_gate":true}"#)
                .unwrap();
        assert!(both.quota.fable_7d_gate, "flat form wins over nested");
    }
}
