use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use std::fmt;

pub type PoolId = CompactString;
pub type NodeKey = CompactString;
pub type RequestId = CompactString;
pub type LeaseId = CompactString;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Leader,
    Standby,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeType {
    ClaudeVm,
    CodexVm,
    GeminiEnv,
    ApiEndpoint,
}

impl NodeType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeVm => "claude_vm",
            Self::CodexVm => "codex_vm",
            Self::GeminiEnv => "gemini_env",
            Self::ApiEndpoint => "api_endpoint",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    Openai,
    #[serde(alias = "gemini")]
    Google,
    ApiCustom,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderScope {
    Anthropic,
    Openai,
    #[serde(alias = "gemini")]
    Google,
    Api,
    #[default]
    Mixed,
}

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Claude,
    Openai,
    Gemini,
    #[default]
    Other,
}

impl ModelFamily {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolRole {
    Primary,
    #[default]
    Standard,
    Overflow,
    Downgrade,
    Dedicated,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    #[default]
    Active,
    Standby,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MainPoolKind {
    Anthropic,
    Openai,
    #[serde(alias = "gemini")]
    Google,
}

impl MainPoolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Google => "google",
        }
    }

    pub fn virtual_pool_id(&self) -> &'static str {
        match self {
            Self::Anthropic => "__virtual_claude__",
            Self::Openai => "__virtual_codex__",
            Self::Google => "__virtual_gemini__",
        }
    }

    pub fn from_pool_id(pool_id: &str) -> Option<Self> {
        match pool_id {
            "__virtual_claude__" => Some(Self::Anthropic),
            "__virtual_codex__" => Some(Self::Openai),
            "__virtual_gemini__" => Some(Self::Google),
            _ => None,
        }
    }

    pub fn from_provider_scope(scope: ProviderScope) -> Option<Self> {
        match scope {
            ProviderScope::Anthropic => Some(Self::Anthropic),
            ProviderScope::Openai => Some(Self::Openai),
            ProviderScope::Google => Some(Self::Google),
            ProviderScope::Api | ProviderScope::Mixed => None,
        }
    }

    pub fn from_node(
        node_type: NodeType,
        provider: Provider,
        protocol: Option<&str>,
    ) -> Option<Self> {
        match node_type {
            NodeType::ClaudeVm => Some(Self::Anthropic),
            NodeType::CodexVm => Some(Self::Openai),
            NodeType::GeminiEnv => Some(Self::Google),
            NodeType::ApiEndpoint => {
                if let Some(proto) = protocol {
                    if proto.eq_ignore_ascii_case("anthropic") {
                        return Some(Self::Anthropic);
                    }
                    if proto.eq_ignore_ascii_case("openai") {
                        return Some(Self::Openai);
                    }
                    if proto.eq_ignore_ascii_case("google") || proto.eq_ignore_ascii_case("gemini")
                    {
                        return Some(Self::Google);
                    }
                }
                match provider {
                    Provider::Anthropic => Some(Self::Anthropic),
                    Provider::Openai => Some(Self::Openai),
                    Provider::Google => Some(Self::Google),
                    Provider::ApiCustom => None,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolAvailabilityState {
    #[default]
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestrictReason {
    SeatsFull,
    #[serde(rename = "concurrency_full")]
    ConcurrencyFull,
    #[serde(rename = "sessions_full")]
    SessionsFull,
    #[serde(rename = "rpm_full")]
    RpmFull,
    #[serde(rename = "kernel_busy")]
    KernelBusy,
    #[serde(rename = "rate_limited_429", alias = "rate_limited429")]
    RateLimited429,
    #[serde(rename = "upstream_overloaded")]
    UpstreamOverloaded,
    QuotaGateReached,
    #[serde(rename = "quota_7d_exhausted")]
    Quota7dExhausted,
    NewSessionsBlocked,
    ActiveHoursRest,
    #[serde(rename = "openai_degraded")]
    OpenaiDegraded,
}

impl RestrictReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SeatsFull => "seats_full",
            Self::ConcurrencyFull => "concurrency_full",
            Self::SessionsFull => "sessions_full",
            Self::RpmFull => "rpm_full",
            Self::KernelBusy => "kernel_busy",
            Self::RateLimited429 => "rate_limited_429",
            Self::UpstreamOverloaded => "upstream_overloaded",
            Self::QuotaGateReached => "quota_gate_reached",
            Self::Quota7dExhausted => "quota_7d_exhausted",
            Self::NewSessionsBlocked => "new_sessions_blocked",
            Self::ActiveHoursRest => "active_hours_rest",
            Self::OpenaiDegraded => "openai_degraded",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    Disabled,
    PermanentBan,
    BanSuspected,
    AuthDead,
    Offline,
    ProxyNotReady,
    LicenseInvalid,
    HardFaultCooldown,
}

impl UnavailableReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::PermanentBan => "permanent_ban",
            Self::BanSuspected => "ban_suspected",
            Self::AuthDead => "auth_dead",
            Self::Offline => "offline",
            Self::ProxyNotReady => "proxy_not_ready",
            Self::LicenseInvalid => "license_invalid",
            Self::HardFaultCooldown => "hard_fault_cooldown",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransientBanCause {
    Timeout,
    Server5xx,
}

impl TransientBanCause {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Server5xx => "server_5xx",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotSwitchCause {
    TransientBan,
    RateLimited,
    SessionGateOverflow,
    StickyEscape,
    Failover,
}

impl SlotSwitchCause {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TransientBan => "transient_ban",
            Self::RateLimited => "rate_limited",
            Self::SessionGateOverflow => "session_gate_overflow",
            Self::StickyEscape => "sticky_escape",
            Self::Failover => "failover",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StickyEscapeReason {
    Ttft,
    ErrorRate,
}

impl StickyEscapeReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ttft => "ttft",
            Self::ErrorRate => "error_rate",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntraTierStrategy {
    #[default]
    #[serde(alias = "round_robin")]
    Balanced,
    LeastInflightSwrr,
    Fill,
    CacheFirst,
    Ordered,
    QuotaBalanced,
}

impl IntraTierStrategy {
    pub fn is_balanced(self) -> bool {
        matches!(self.canonical(), Self::Balanced | Self::QuotaBalanced)
    }

    #[inline]
    pub fn canonical(self) -> Self {
        match self {
            Self::LeastInflightSwrr => Self::Balanced,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOverflowPolicy {
    SpillImmediately,
    #[default]
    WaitThenSpill,
    Strict,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPromptMode {
    Official,
    ZeroInject,
    Override,
    Append,
    #[default]
    Passthrough,
    InheritGlobal,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientSystemPolicy {
    #[default]
    PrependPool,
    AppendPool,
    ReplaceClient,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptPolicySource {
    Pool,
    Global,
    #[default]
    ProviderExempt,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevProfile {
    #[default]
    InheritGlobal,
    Enforce,
    DowngradeOnly,
    BypassTrusted,
}

/// `On`/`Off` force replacement on `zero_inject` pools regardless of global `enabled`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingSignatureReplaceMode {
    #[default]
    Inherit,
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTierPolicy {
    #[default]
    FollowClient,
    ForceFast,
    ForceStandard,
}

impl ServiceTierPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowClient => "follow_client",
            Self::ForceFast => "force_fast",
            Self::ForceStandard => "force_standard",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolBindingMode {
    #[default]
    StrictPool,
    LegacyScope,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightTierMode {
    #[default]
    Manual,
    Auto7dReset,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseOutcome {
    #[default]
    Ok,
    Error,
    Aborted,
    Timeout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StickyScopeKind {
    Machine,
    Session,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    #[serde(alias = "rate_limit_429")]
    RateLimit429,
    #[serde(alias = "overloaded_529")]
    Overloaded529,
    KernelBusy,
    QuotaExhausted,
    AuthError,
    Server5xx,
    Client4xx,
    ContextTooLong,
    /// Local contract failure, not evidence of node health.
    RequestProtocol,
    JevBlocked,
    Refusal,
    PermanentBan,
    Transport,
    Timeout,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct ScopedSessionKey {
    pub pool_id: PoolId,
    pub model_family: ModelFamily,
    #[serde(default, skip_serializing_if = "CompactString::is_empty")]
    pub api_key_id: CompactString,
    pub session_id: CompactString,
}

impl ScopedSessionKey {
    pub fn new(
        pool_id: impl AsRef<str>,
        model_family: ModelFamily,
        session_id: impl AsRef<str>,
    ) -> Self {
        Self {
            pool_id: CompactString::from(pool_id.as_ref()),
            model_family,
            api_key_id: CompactString::const_new(""),
            session_id: CompactString::from(session_id.as_ref()),
        }
    }

    pub fn for_api_key(
        pool_id: impl AsRef<str>,
        model_family: ModelFamily,
        api_key_id: &str,
        session_id: impl AsRef<str>,
    ) -> Self {
        Self {
            pool_id: CompactString::from(pool_id.as_ref()),
            model_family,
            api_key_id: CompactString::from(api_key_id.trim()),
            session_id: CompactString::from(session_id.as_ref()),
        }
    }
}

impl fmt::Display for ScopedSessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.api_key_id.is_empty() {
            write!(
                f,
                "{}:{}:{}",
                self.pool_id,
                self.model_family.as_str(),
                self.session_id
            )
        } else {
            write!(
                f,
                "{}:{}:{}:{}",
                self.pool_id,
                self.model_family.as_str(),
                self.api_key_id,
                self.session_id
            )
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ScopedMachineKey {
    pub pool_id: PoolId,
    pub model_family: ModelFamily,
    pub machine_id: CompactString,
}

impl ScopedMachineKey {
    pub fn new(
        pool_id: impl AsRef<str>,
        model_family: ModelFamily,
        machine_id: impl AsRef<str>,
    ) -> Self {
        Self {
            pool_id: CompactString::from(pool_id.as_ref()),
            model_family,
            machine_id: CompactString::from(machine_id.as_ref()),
        }
    }
}

impl fmt::Display for ScopedMachineKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.pool_id,
            self.model_family.as_str(),
            self.machine_id
        )
    }
}
