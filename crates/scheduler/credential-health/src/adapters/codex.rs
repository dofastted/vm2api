use serde::{Deserialize, Deserializer};

use crate::{Observation, Platform, ReasonCode::*, Scope, Signal};

use super::{HttpEvidence, Origin, successful};

pub const OPENAI_403_COOLDOWN_MS: u64 = 600_000;
pub const OPENAI_403_STRIKE_THRESHOLD: u8 = 3;
pub const OPENAI_403_STRIKE_WINDOW_MS: u64 = 10_800_000;
pub const OPENAI_401_REFRESH_COOLDOWN_MS: u64 = 600_000;
/// Normalized by the gateway after verifying the shared kernel's credential rejection.
/// A provider's expired access token alone may still be refreshable.
pub const CODEX_KERNEL_REAUTH_SIGNATURE: &str = "codex_kernel_reauth_required";
pub const OPENAI_TRANSIENT_429_COOLDOWN_MS: u64 = 30_000;
const OPENAI_TRANSIENT_429_CAP_MS: u64 = 120_000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Credential {
    Ok,
    Missing,
    ReauthRequired,
    Refreshing,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Breaker {
    Closed,
    HalfOpen,
    Open,
}

#[derive(Debug, Deserialize)]
pub struct Breakers {
    pub http: Breaker,
    pub websocket: Breaker,
}

#[derive(Debug, Default)]
pub enum Generation {
    #[default]
    MissingField,
    NoFile,
    Present(u64),
}

fn generation<'de, D: Deserializer<'de>>(de: D) -> Result<Generation, D::Error> {
    Ok(match Option::<u64>::deserialize(de)? {
        None => Generation::NoFile,
        Some(value) => Generation::Present(value),
    })
}

#[derive(Debug, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub state: String,
    pub credential: Credential,
    #[serde(default, deserialize_with = "generation")]
    pub credential_generation: Generation,
    pub credential_writeback_pending: bool,
    pub proxy_ok: bool,
    pub breaker: Breakers,
}

/// `None` means the health response cannot supply a CAS generation, not that the account is unhealthy.
pub fn import_generation(http_status: Option<u16>, health: &Health) -> Option<u64> {
    if !successful(http_status) {
        return None;
    }
    match health.credential_generation {
        Generation::MissingField => None,
        Generation::NoFile => Some(0),
        Generation::Present(value) => (value <= crate::MAX_WIRE_MS).then_some(value),
    }
}

#[derive(Debug, Deserialize)]
pub struct Evidence {
    #[serde(flatten)]
    pub http: HttpEvidence,
    pub health: Option<Health>,
    /// Parsed from the fleet's `codex_limited_until` timestamp.
    pub codex_limited_until_ms: Option<u64>,
    #[serde(default, rename = "grantDead")]
    pub grant_dead: bool,
}

fn health_signals(health: &Health) -> Vec<Signal> {
    let mut signals = Vec::new();
    match health.credential {
        Credential::Missing | Credential::ReauthRequired => signals.push(Signal::account(Reauth)),
        Credential::Ok if health.ok && health.state == "ready" && health.proxy_ok => {
            signals.push(Signal::account(CredentialValidated));
        }
        _ => {}
    }
    let path_code = if !health.proxy_ok {
        Some(ProxyEgress)
    } else if matches!(health.breaker.http, Breaker::Open)
        && matches!(health.breaker.websocket, Breaker::Open)
    {
        Some(BreakerOpen)
    } else if health.ok
        && matches!(health.breaker.http, Breaker::Closed)
        && matches!(health.breaker.websocket, Breaker::Closed)
    {
        Some(PathRestored)
    } else {
        None
    };
    signals.extend(path_code.map(Signal::account));
    signals
}

pub fn observe(origin: Origin, raw: &Evidence) -> Observation {
    if origin.channel.platform() != Platform::Codex {
        return origin.observation(vec![]);
    }
    let http = &raw.http;
    if let Some(path) = http.path_failure() {
        return origin.observation(vec![path]);
    }
    let mut signals = if let Some(health) = &raw.health {
        if origin.source == crate::Source::KernelHealth && successful(http.http_status) {
            health_signals(health)
        } else {
            vec![]
        }
    } else if raw.grant_dead
        || matches!(
            http.error_code.as_deref(),
            Some(
                "oauth_revoked"
                    | "token_revoked"
                    | "invalid_grant"
                    | "token_invalidated"
                    | "unauthorized_detail"
            )
        )
    {
        vec![http.decorate(Signal::account(CredentialRevoked))]
    } else if matches!(http.http_status, Some(401 | 403))
        && (http.wording_only_ban || http.error_code.as_deref() == Some("ban_suspected"))
    {
        vec![http.decorate(Signal::account(BanSuspected))]
    } else if matches!(http.http_status, Some(401..=403))
        && matches!(
            http.error_code.as_deref(),
            Some(
                "account_banned"
                    | "organization_disabled"
                    | "permanent_ban"
                    | "deactivated_workspace"
                    | "workspace_deactivated"
                    | "account_deactivated"
            )
        )
    {
        vec![http.decorate(Signal::account(AccountBanned))]
    } else if http.http_status == Some(403)
        && !http.html_or_edge_403
        && !matches!(
            http.error_code.as_deref(),
            None | Some("") | Some("upstream_403_empty")
        )
    {
        vec![
            http.decorate(
                Signal::scoped(
                    BanSuspected,
                    Scope::Account,
                    Some(origin.observed_at_ms.saturating_add(OPENAI_403_COOLDOWN_MS)),
                )
                .with_strikes(OPENAI_403_STRIKE_THRESHOLD, OPENAI_403_STRIKE_WINDOW_MS),
            ),
        ]
    } else if http.http_status == Some(401)
        && http.error_code.as_deref() == Some(CODEX_KERNEL_REAUTH_SIGNATURE)
    {
        vec![http.decorate(Signal::account(Reauth))]
    } else if http.http_status == Some(401) {
        vec![
            http.decorate(Signal::scoped(
                AuthRejected,
                Scope::Account,
                Some(
                    origin
                        .observed_at_ms
                        .saturating_add(OPENAI_401_REFRESH_COOLDOWN_MS),
                ),
            )),
        ]
    } else {
        http.positive(origin.source).into_iter().collect()
    };
    let scope = http.quota_scope.clone().unwrap_or(Scope::Account);
    if http.http_status == Some(429) && http.quota_exhausted_confirmed == Some(false) {
        let cap_until = origin
            .observed_at_ms
            .saturating_add(OPENAI_TRANSIENT_429_CAP_MS);
        let until_ms = http
            .retry_at_ms
            .map(|r| r.min(cap_until))
            .unwrap_or_else(|| {
                origin
                    .observed_at_ms
                    .saturating_add(OPENAI_TRANSIENT_429_COOLDOWN_MS)
            });
        signals.push(http.decorate(Signal::scoped(RateLimited, scope, Some(until_ms))));
    } else if let Some(until) = raw.codex_limited_until_ms {
        signals.push(http.decorate(Signal::scoped(QuotaExhausted, scope, Some(until))));
    } else {
        signals.extend(http.capacity(Some(scope)));
    }
    origin.observation(signals)
}
