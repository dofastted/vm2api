use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrikeProgress {
    pub count: u8,
    pub threshold: u8,
    pub window_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Claude,
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    ClaudeDocker,
    ClaudeKvm,
    ClaudeNode,
    ClaudeApi,
    CodexKernel,
    GeminiHost,
    GeminiNative,
}

impl Channel {
    pub const fn platform(self) -> Platform {
        match self {
            Self::ClaudeDocker | Self::ClaudeKvm | Self::ClaudeNode | Self::ClaudeApi => {
                Platform::Claude
            }
            Self::CodexKernel => Platform::Codex,
            Self::GeminiHost | Self::GeminiNative => Platform::Gemini,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ModelTest,
    Inference,
    Refresh,
    KernelHealth,
    UsageProbe,
    AuxiliaryEndpoint,
    Timer,
}

impl Source {
    pub const fn strength(self) -> u8 {
        match self {
            Self::ModelTest => 6,
            Self::Inference => 5,
            Self::Refresh => 4,
            Self::KernelHealth => 3,
            Self::UsageProbe => 2,
            Self::AuxiliaryEndpoint => 1,
            Self::Timer => 0,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Account,
    Model(String),
    QuotaGroup(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    InferenceSucceeded,
    CredentialValidated,
    CredentialReplaced,
    PathRestored,
    CapacityAvailable,
    Reauth,
    IdentityDrift,
    VerifyAccount,
    LocationUnsupported,
    ClientUnsupported,
    AccountIneligible,
    AuthRejected,
    CredentialRevoked,
    BanSuspected,
    AccountBanned,
    RateLimited,
    QuotaExhausted,
    Overloaded,
    KernelBusy,
    HostAdmission,
    ProxyEgress,
    Timeout,
    Transport,
    BreakerOpen,
    OperatorPaused,
}

impl ReasonCode {
    pub const ALL: &[Self] = &[
        Self::InferenceSucceeded,
        Self::CredentialValidated,
        Self::CredentialReplaced,
        Self::PathRestored,
        Self::CapacityAvailable,
        Self::Reauth,
        Self::IdentityDrift,
        Self::VerifyAccount,
        Self::LocationUnsupported,
        Self::ClientUnsupported,
        Self::AccountIneligible,
        Self::AuthRejected,
        Self::CredentialRevoked,
        Self::BanSuspected,
        Self::AccountBanned,
        Self::RateLimited,
        Self::QuotaExhausted,
        Self::Overloaded,
        Self::KernelBusy,
        Self::HostAdmission,
        Self::ProxyEgress,
        Self::Timeout,
        Self::Transport,
        Self::BreakerOpen,
        Self::OperatorPaused,
    ];

    /// For displaying old values, not for replaying them as upstream facts.
    pub fn from_legacy_alias(alias: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|code| code.legacy_aliases().contains(&alias))
    }

    pub const fn legacy_aliases(self) -> &'static [&'static str] {
        use ReasonCode::*;
        match self {
            InferenceSucceeded | CredentialValidated | CredentialReplaced | PathRestored
            | CapacityAvailable | OperatorPaused => &[],
            Reauth => &[
                "reauth_required",
                "credential_missing",
                "oauth_refresh_required",
            ],
            IdentityDrift => &["principal_identity_drift"],
            VerifyAccount => &[
                "verification_required",
                "account_verification",
                "identity_verification_required",
                "gemini_account_verification_required",
                "VALIDATION_REQUIRED",
            ],
            LocationUnsupported => &[
                "location_unsupported",
                "gemini_location_unsupported",
                "UNSUPPORTED_REGION",
            ],
            ClientUnsupported => &[
                "client_unsupported",
                "gemini_client_unsupported",
                "UNSUPPORTED_CLIENT",
            ],
            AccountIneligible => &[
                "account_ineligible",
                "ineligible",
                "gemini_account_ineligible",
                "credit_balance",
                "credit_balance_too_low",
            ],
            AuthRejected => &["auth_dead", "auth_error", "upstream_auth_error"],
            CredentialRevoked => &[
                "oauth_revoked",
                "oauth_invalid_grant",
                "invalid_grant",
                "token_revoked",
                "token_invalidated",
                "unauthorized_detail",
            ],
            BanSuspected => &["ban_suspected", "node_cooldown:ban_suspected"],
            AccountBanned => &[
                "permanent_ban",
                "account_banned",
                "organization_disabled",
                "deactivated_workspace",
                "workspace_deactivated",
                "account_deactivated",
                "account_suspended",
                "suspended",
                "gemini_account_suspended",
                "account_tos_disabled",
                "TOS_VIOLATION",
                "ACCOUNT_SUSPENDED",
                "GEMINI_ACCOUNT_SUSPENDED",
            ],
            RateLimited => &["rate_limit429", "rate_limit_429"],
            QuotaExhausted => &["quota_5h_header", "quota_7d_header", "codex_limited_until"],
            Overloaded => &["overloaded529", "overloaded_529"],
            KernelBusy => &["runtime_queue_full"],
            HostAdmission => &[
                "license_crag_host_usage_unverified",
                "license_crag_host_over_quota",
            ],
            ProxyEgress => &["proxy_not_ready", "proxy_error"],
            Timeout => &["upstream_timeout"],
            Transport => &["transport_error"],
            BreakerOpen => &["circuit_open"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub code: ReasonCode,
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strike_threshold: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strike_window_ms: Option<u64>,
}

impl Signal {
    pub fn account(code: ReasonCode) -> Self {
        Self {
            model: None,
            code,
            scope: Scope::Account,
            until_ms: None,
            http_status: None,
            message: None,
            action_url: None,
            strike_threshold: None,
            strike_window_ms: None,
        }
    }

    pub fn scoped(code: ReasonCode, scope: Scope, until_ms: Option<u64>) -> Self {
        Self {
            model: None,
            code,
            scope,
            until_ms,
            http_status: None,
            message: None,
            action_url: None,
            strike_threshold: None,
            strike_window_ms: None,
        }
    }

    pub fn with_http_status(mut self, status: Option<u16>) -> Self {
        self.http_status = status;
        self
    }

    pub fn with_message(mut self, message: Option<String>) -> Self {
        self.message = message;
        self
    }

    pub fn with_action_url(mut self, url: Option<String>) -> Self {
        self.action_url = url;
        self
    }

    pub fn with_strikes(mut self, threshold: u8, window_ms: u64) -> Self {
        self.strike_threshold = Some(threshold);
        self.strike_window_ms = Some(window_ms);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub channel: Channel,
    pub source: Source,
    pub observed_at_ms: u64,
    pub signals: Vec<Signal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAction {
    Reauth,
    VerifyAccount,
    ChangeLocation,
    ChangeClient,
    CheckEligibility,
    NewCredential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CredentialState {
    Unknown,
    Valid,
    SuspectedBan {
        until_ms: u64,
        confirm_deadline_ms: u64,
    },
    NeedsUserAction {
        action: UserAction,
    },
    Revoked,
    Banned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapacityState {
    Ok,
    RateLimited { scope: Scope, until_ms: u64 },
    QuotaExhausted { scope: Scope, until_ms: u64 },
    Overloaded { until_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathFault {
    KernelBusy,
    HostAdmission,
    ProxyEgress,
    Timeout,
    Transport,
    BreakerOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PathState {
    Ok,
    Fault { fault: PathFault },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Credential,
    Capacity,
    Path,
    Operator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Temporary,
    ActionRequired,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Recovery {
    Auto { until_ms: u64 },
    Probe { next_probe_at_ms: u64 },
    UserAction { action: UserAction },
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub source: Source,
    pub code: ReasonCode,
    pub observed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub axis: Axis,
    pub code: ReasonCode,
    pub severity: Severity,
    pub scope: Scope,
    pub since: u64,
    pub recovery: Recovery,
    pub evidence: Vec<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strikes: Option<StrikeProgress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorPause {
    pub since: u64,
    pub until_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedulability {
    Eligible,
    Restricted { scopes: Vec<Scope> },
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini: Option<GeminiHealth>,
    pub credential: CredentialState,
    pub quarantined: bool,
    pub capacity: Vec<CapacityState>,
    pub path: PathState,
    pub operator_pause: Option<OperatorPause>,
    pub schedulability: Schedulability,
    pub findings: Vec<Finding>,
}

impl Verdict {
    pub fn has_identity_drift(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.code == ReasonCode::IdentityDrift)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeminiHealth {
    pub last_test: Option<GeminiModelTest>,
    pub status: &'static str,
    pub initial_group_limit: bool,
    pub reason: Option<String>,
    pub next_probe_at_ms: Option<u64>,
    pub action_url: Option<String>,
    pub runtime_fault: Option<String>,
    pub groups: Vec<Finding>,
}

impl GeminiHealth {
    pub fn available(&self) -> bool {
        self.status == "available" && self.runtime_fault.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeminiModelTest {
    pub model: String,
    pub observed_at_ms: u64,
    pub http_status: u16,
    pub reason: Option<String>,
    pub action_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedHealthSlot {
    #[serde(default)]
    pub last_test: Option<GeminiModelTest>,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub action_url: Option<String>,
    pub channel: Channel,
    pub axis: Axis,
    pub scope: Scope,
    pub code: ReasonCode,
    pub source: Source,
    pub observed_at_ms: u64,
    pub until_ms: u64,
    pub confirm_deadline_ms: u64,
    pub history: Vec<Evidence>,
}
