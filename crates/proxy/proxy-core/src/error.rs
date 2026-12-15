use thiserror::Error;

/// Error classification strings compatible with Go `kin-egress` `spliceError.class`.
pub const CLASS_IDLE_CLOSE: &str = "idle_close";
pub const CLASS_SPLICE_RST: &str = "splice_rst";
pub const CLASS_SOCKS_DIAL: &str = "socks_dial";
pub const CLASS_AMBIGUOUS_DOMAIN: &str = "ambiguous_domain";
pub const CLASS_NO_ROUTE: &str = "no_route";
pub const CLASS_OAUTH_TOKEN_BLOCKED: &str = "oauth_token_blocked";
pub const CLASS_EXIT_UNAVAILABLE: &str = "exit_unavailable";
pub const CLASS_CAPACITY_EXCEEDED: &str = "capacity_exceeded";
pub const CLASS_SELF_DESTINED: &str = "self_destined";

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("{CLASS_OAUTH_TOKEN_BLOCKED} dest={dest}: CRAG OAuth refresh blocked")]
    OAuthTokenBlocked { dest: String },

    #[error("{CLASS_NO_ROUTE} src={src}: {message}")]
    NoRoute { src: String, message: String },

    #[error("{CLASS_EXIT_UNAVAILABLE} exit={exit_id}: {reason}")]
    ExitUnavailable { exit_id: String, reason: String },

    #[error("{CLASS_AMBIGUOUS_DOMAIN} dest={dest}: refusing to guess a hostname for {ip}")]
    AmbiguousDomain { dest: String, ip: String },

    #[error("{CLASS_SELF_DESTINED} dest={dest}: refusing self-destined connection")]
    SelfDestined { dest: String },

    #[error("{CLASS_CAPACITY_EXCEEDED} scope={scope}: concurrency limit reached")]
    CapacityExceeded { scope: &'static str },

    #[error("proxy authentication failed: {0}")]
    AuthFailed(String),

    #[error("tls verification failed: {0}")]
    TlsVerifyFailed(String),

    #[error("upstream dial timeout: {0}")]
    DialTimeout(String),

    #[error("upstream dial transport error: {0}")]
    DialTransport(String),

    #[error("upstream proxy rejected target: {0}")]
    UpstreamRejected(String),

    #[error("upstream protocol error: {0}")]
    Protocol(String),

    #[error("invalid target: {0}")]
    InvalidTarget(String),

    #[error("{CLASS_IDLE_CLOSE} dest={dest}: idle timeout exceeded")]
    IdleClose { dest: String },

    #[error("{CLASS_SPLICE_RST} dest={dest}: {message}")]
    SpliceReset { dest: String, message: String },

    #[error("invalid config: {0}")]
    InvalidConfig(String),

    #[error("stale epoch: {0}")]
    StaleEpoch(String),

    #[error("offline renew-only mode: {0}")]
    OfflineRenewOnly(String),

    #[error("exit not found: {0}")]
    ExitNotFound(String),

    #[error("snapshot required: {message}")]
    SnapshotRequired {
        message: String,
        current_epoch: u64,
        oldest_seq: u64,
        latest_seq: u64,
    },

    #[error("original destination error: {0}")]
    OriginalDst(String),

    #[error("dns error: {0}")]
    Dns(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl ProxyError {
    pub fn class(&self) -> &'static str {
        match self {
            Self::OAuthTokenBlocked { .. } => CLASS_OAUTH_TOKEN_BLOCKED,
            Self::NoRoute { .. } => CLASS_NO_ROUTE,
            Self::ExitUnavailable { .. } => CLASS_EXIT_UNAVAILABLE,
            Self::AmbiguousDomain { .. } => CLASS_AMBIGUOUS_DOMAIN,
            Self::SelfDestined { .. } => CLASS_SELF_DESTINED,
            Self::CapacityExceeded { .. } => CLASS_CAPACITY_EXCEEDED,
            Self::IdleClose { .. } => CLASS_IDLE_CLOSE,
            Self::SpliceReset { .. } => CLASS_SPLICE_RST,
            Self::AuthFailed(_)
            | Self::TlsVerifyFailed(_)
            | Self::DialTimeout(_)
            | Self::DialTransport(_)
            | Self::UpstreamRejected(_)
            | Self::Protocol(_)
            | Self::InvalidTarget(_) => CLASS_SOCKS_DIAL,
            Self::InvalidConfig(_) => "invalid_config",
            Self::StaleEpoch(_) => "stale_epoch",
            Self::OfflineRenewOnly(_) => "offline_renew_only",
            Self::ExitNotFound(_) => "exit_not_found",
            Self::SnapshotRequired { .. } => "snapshot_required",
            Self::OriginalDst(_) => "original_dst",
            Self::Dns(_) => "dns",
            Self::Io(_) => "io",
        }
    }

    pub fn is_auth_failure(&self) -> bool {
        matches!(self, Self::AuthFailed(_))
    }

    pub fn is_tls_verify_failure(&self) -> bool {
        matches!(self, Self::TlsVerifyFailed(_))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::DialTimeout(_))
    }
}
