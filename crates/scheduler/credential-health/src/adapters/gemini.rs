use serde::Deserialize;

use crate::{Observation, Platform, ReasonCode::*, Scope, Signal, Source};

use super::{HttpEvidence, Origin};

#[derive(Debug, Deserialize)]
pub struct Evidence {
    #[serde(flatten)]
    pub http: HttpEvidence,
    pub model: Option<String>,
    pub upstream_reason: Option<String>,
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
}

/// Only evidence from the pinned model test can validate an account. A failed
/// OAuth refresh can invalidate a grant, but a successful refresh cannot admit it.
pub fn observe(origin: Origin, raw: &Evidence) -> Observation {
    let http = &raw.http;
    if origin.channel.platform() != Platform::Gemini {
        return origin.observation(vec![]);
    }
    let reason = raw
        .upstream_reason
        .as_deref()
        .or(http.error_code.as_deref());
    let revoked = [raw.upstream_reason.as_deref(), http.error_code.as_deref()]
        .into_iter()
        .flatten()
        .any(|code| code.eq_ignore_ascii_case("invalid_grant") || code == "oauth_revoked");
    if origin.source == Source::Refresh && revoked {
        return origin.observation(vec![
            http.decorate(Signal::account(Reauth).with_message(Some("invalid_grant".into()))),
        ]);
    }
    if origin.source != Source::ModelTest {
        return origin.observation(vec![]);
    }
    let tested = |mut signal: Signal| {
        signal.model = raw
            .model
            .clone()
            .filter(|model| !model.is_empty() && model.len() <= 256);
        signal.http_status = http.http_status;
        signal
    };
    let scope = http.quota_scope.clone().unwrap_or_default();
    let status = http.http_status;
    if status == Some(200) {
        let mut signals = vec![
            tested(Signal::account(CredentialValidated)),
            Signal::account(CapacityAvailable),
            Signal::account(PathRestored),
        ];
        if scope != Scope::Account {
            signals.push(Signal::scoped(CapacityAvailable, scope, None));
        }
        return origin.observation(signals);
    }
    if revoked
        || (status == Some(401)
            && matches!(
                http.error_code.as_deref(),
                Some("reauth_required" | "oauth_refresh_failed" | "gemini_account_reauth_required")
            ))
    {
        return origin.observation(vec![tested(
            Signal::account(Reauth).with_message(Some(
                if revoked {
                    "invalid_grant"
                } else {
                    "reauth_required"
                }
                .to_owned(),
            )),
        )]);
    }
    if let Some(path) = http.path_failure() {
        return origin.observation(vec![path]);
    }
    let Some(status @ 400..=599) = status else {
        return origin.observation(vec![http.decorate(Signal::account(Transport))]);
    };
    let delay = match status {
        403 => 3_600_000,
        503 | 529 => 30_000,
        _ => 60_000,
    };
    let at = origin.observed_at_ms;
    let retry = http
        .retry_at_ms
        .filter(|&t| t > at && status == 429)
        .unwrap_or_else(|| at.saturating_add(delay));
    let url = super::sanitize_google_validation_url(raw.validation_url.as_deref()).or_else(|| {
        super::sanitize_google_appeal_url(
            raw.appeal_url.as_deref().or(raw.validation_url.as_deref()),
        )
    });
    let (code, scope) = if status == 429 {
        (RateLimited, scope)
    } else {
        (Overloaded, Scope::Account)
    };
    let reason = reason
        .filter(|r| r.len() <= 100 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP_{status}"));
    let failure = Signal::scoped(code, scope, Some(retry))
        .with_http_status(Some(status))
        .with_message(Some(reason))
        .with_action_url(url);
    origin.observation(vec![Signal::account(PathRestored), tested(failure)])
}
