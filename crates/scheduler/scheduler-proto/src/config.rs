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

pub const DEFAULT_SLOT_SWITCH_ENQUEUE_BUFFER_MS: u64 = 1;

pub fn default_slot_switch_enqueue_buffer_ms() -> u64 {
    DEFAULT_SLOT_SWITCH_ENQUEUE_BUFFER_MS
}

pub const DEFAULT_STICKY_MAX_WAITING: u32 = 3;

pub fn default_sticky_max_waiting() -> u32 {
    DEFAULT_STICKY_MAX_WAITING
}

pub const DEFAULT_STICKY_WAIT_TIMEOUT_MS: u64 = 120_000;

pub fn default_sticky_wait_timeout_ms() -> u64 {
    DEFAULT_STICKY_WAIT_TIMEOUT_MS
}

pub fn default_sticky_escape_enabled() -> bool {
    true
}

pub const DEFAULT_STICKY_ESCAPE_TTFT_MS: u64 = 15_000;

pub fn default_sticky_escape_ttft_ms() -> u64 {
    DEFAULT_STICKY_ESCAPE_TTFT_MS
}

pub const DEFAULT_STICKY_ESCAPE_ERROR_RATE: f64 = 0.5;

pub fn default_sticky_escape_error_rate() -> f64 {
    DEFAULT_STICKY_ESCAPE_ERROR_RATE
}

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodexQuotaPolicy {
    #[serde(default)]
    pub new_session_ratio: f64,
    #[serde(default)]
    pub daily_session_limit: u32,
    #[serde(default)]
    pub daily_image_limit: u32,
    #[serde(default = "default_codex_quota_limit_5h")]
    pub limit_5h: f64,
    #[serde(default = "default_codex_quota_limit_7d")]
    pub limit_7d: f64,
    #[serde(default)]
    pub account_max_concurrency: u32,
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

pub fn normalize_gate_overshoot(value: f64) -> f64 {
    if (0.0..=1.0).contains(&value) {
        value
    } else {
        default_gate_overshoot()
    }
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicTierPolicy {
    #[serde(default = "default_anthropic_limit_5h", alias = "safety_ratio")]
    pub limit_5h: f64,
    #[serde(default = "default_anthropic_limit_7d", alias = "weekly_safety_ratio")]
    pub limit_7d: f64,
    #[serde(default)]
    pub max_concurrency: u32,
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
    #[serde(default)]
    pub tier_limits: BTreeMap<CompactString, u32>,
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
    /// Stops Fable models only when 7d_oi hits its limit; read from dedicated telemetry.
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

/// Deserializes both nested `{ tiers, quota }` and flat top-level fields.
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeQuotaOverride {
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveHoursWindow {
    #[serde(default)]
    pub start: CompactString,
    #[serde(default)]
    pub end: CompactString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<Vec<u8>>,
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
    /// Local topology owner failed to fetch host inventory; never treated as a grant.
    #[serde(skip)]
    pub gemini_inventory_unavailable: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub codex_grant_versions: BTreeMap<NodeKey, u64>,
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
    /// Slot-switch dispatch buffer; `0` is treated as 1ms.
    #[serde(default = "default_slot_switch_enqueue_buffer_ms")]
    pub slot_switch_enqueue_buffer_ms: u64,
    #[serde(default = "default_sticky_max_waiting")]
    pub sticky_max_waiting: u32,
    /// Reserved; slot-switch tickets do not use this timeout.
    #[serde(default = "default_sticky_wait_timeout_ms")]
    pub sticky_wait_timeout_ms: u64,
    #[serde(default = "default_sticky_escape_enabled")]
    pub sticky_escape_enabled: bool,
    #[serde(default = "default_sticky_escape_ttft_ms")]
    pub sticky_escape_ttft_ms: u64,
    #[serde(default = "default_sticky_escape_error_rate")]
    pub sticky_escape_error_rate: f64,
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
    #[serde(default = "default_session_busy_wait_ms")]
    pub session_busy_wait_ms: u64,
    #[serde(default)]
    pub session_overflow_policy: SessionOverflowPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_foreign_session: Option<CompactString>,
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
    #[serde(default)]
    pub required_runtime_capabilities: Vec<String>,
    #[serde(default)]
    pub allowed_models: Vec<CompactString>,
    /// Distinguishes malformed JSON from an intentionally empty allowlist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_model_rules_invalid: bool,
    #[serde(default)]
    pub prompt_mask_mode: PromptMaskMode,
    #[serde(default)]
    pub thinking_signature_replace_mode: ThinkingSignatureReplaceMode,
    #[serde(default)]
    pub service_tier_policy: ServiceTierPolicy,
    #[serde(default)]
    pub members: Vec<PoolMemberConfig>,
}

impl PoolConfig {
    pub fn idle_window_ms(&self) -> u64 {
        self.unbound_idle_first_window_seconds
            .min(self.session_ttl_seconds)
            .saturating_mul(1000)
    }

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
            service_tier_policy: ServiceTierPolicy::FollowClient,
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
    #[serde(default)]
    pub auto_weight_tier: Option<u16>,
    #[serde(default = "default_sub_weight")]
    pub sub_weight: u32,
    #[serde(default)]
    pub supported_models: Vec<CompactString>,
    #[serde(default)]
    pub capacity: NodeCapacityConfig,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub temp_unschedulable_until_ms: Option<u64>,
    #[serde(default)]
    pub temp_unschedulable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_override: Option<NodeQuotaOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_allowlist: Vec<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_hours_window: Option<ActiveHoursWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_session_key: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_spendable_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_credits_expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_credits_balance: Option<CompactString>,
}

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

    /// Codex requires a dated weekly reset boundary even in manual snapshots.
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRoute {
    pub pool_id: PoolId,
    pub node_keys: Vec<NodeKey>,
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
    #[serde(default)]
    pub allowed_models: Vec<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_model_ids: Option<Vec<String>>,
    #[serde(default)]
    pub owner_id: Option<CompactString>,
    #[serde(default)]
    pub strict_tenant_only: bool,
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
