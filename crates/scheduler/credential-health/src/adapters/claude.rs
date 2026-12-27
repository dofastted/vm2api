use serde::Deserialize;

use crate::{
    CONSECUTIVE_403_STRIKE_THRESHOLD, CONSECUTIVE_403_STRIKE_WINDOW_MS, Observation, Platform,
    ReasonCode::*, Scope, Signal, Source,
};

use super::{HttpEvidence, Origin};

#[derive(Debug, Deserialize)]
pub struct Evidence {
    #[serde(flatten)]
    pub http: HttpEvidence,
    #[serde(default)]
    pub quota_headers: Vec<QuotaWindow>,
}

/// Parsed from Anthropic unified status/reset headers by the transport boundary.
#[derive(Debug, Deserialize)]
pub struct QuotaWindow {
    pub scope: Scope,
    pub reset_at_ms: u64,
    pub rejected: bool,
    #[serde(default)]
    pub recovered: bool,
}

fn is_account_on_hold(http: &HttpEvidence) -> bool {
    if http
        .error_code
        .as_deref()
        .is_some_and(|c| c.trim().eq_ignore_ascii_case("account_on_hold"))
    {
        return true;
    }
    http.message.as_deref().is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        lower.contains("account_on_hold")
            || lower.contains("account is on hold")
            || lower.contains("account on hold")
            || lower.contains("account has been placed on hold")
    })
}

fn is_identity_verification_required(http: &HttpEvidence) -> bool {
    if http.error_code.as_deref().is_some_and(|c| {
        matches!(
            c.trim().to_ascii_lowercase().as_str(),
            "account_verification" | "verification_required" | "identity_verification_required"
        )
    }) {
        return true;
    }
    http.message.as_deref().is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        lower.contains("identity verification is required")
            || lower.contains("requires verification")
            || lower.contains("verify your account")
            || lower.contains("verification_required")
            || (super::contains_anthropic_portal_host(&lower)
                && (lower.contains("portal.anthropic.com/verify") || lower.contains("verif")))
    })
}

pub fn observe(origin: Origin, raw: &Evidence) -> Observation {
    if origin.channel.platform() != Platform::Claude {
        return origin.observation(vec![]);
    }
    let http = &raw.http;
    if let Some(path) = http.path_failure() {
        return origin.observation(vec![path]);
    }
    let code = match (origin.source, http.http_status, http.error_code.as_deref()) {
        (Source::Refresh, _, Some("oauth_revoked" | "invalid_grant" | "oauth_invalid_grant")) => {
            Some(CredentialRevoked)
        }
        (
            _,
            Some(400 | 401 | 403),
            Some("oauth_revoked" | "invalid_grant" | "oauth_invalid_grant" | "token_revoked"),
        ) => Some(CredentialRevoked),
        (_, Some(400 | 401 | 403), _) if is_account_on_hold(http) => Some(AccountBanned),
        (_, Some(401 | 403), _)
            if http.wording_only_ban || http.error_code.as_deref() == Some("ban_suspected") =>
        {
            Some(BanSuspected)
        }
        (
            _,
            Some(400 | 401 | 403),
            Some("account_banned" | "organization_disabled" | "permanent_ban" | "account_on_hold"),
        ) => Some(AccountBanned),
        (
            _,
            Some(400 | 402),
            Some("credit_balance" | "credit_balance_too_low" | "account_ineligible"),
        ) => Some(AccountIneligible),
        (_, Some(400 | 403), _) if is_identity_verification_required(http) => Some(VerifyAccount),
        (_, Some(401), _) => Some(AuthRejected),
        _ => None,
    };
    let mut signals: Vec<_> = code
        .map(|reason| {
            let mut sig = Signal::account(reason);
            if reason == VerifyAccount {
                sig = sig.with_action_url(super::extract_anthropic_validation_url(
                    http.message.as_deref(),
                ));
            }
            http.decorate(sig)
        })
        .or_else(|| {
            let is_non_edge_403 = http.http_status == Some(403)
                && !http.html_or_edge_403
                && !http.wording_only_ban
                && http.error_code.as_deref().is_some_and(|c| {
                    matches!(
                        c.to_ascii_lowercase().as_str(),
                        "upstream_403"
                            | "permission_denied"
                            | "permission_error"
                            | "forbidden"
                            | "access_denied"
                    )
                });
            is_non_edge_403.then(|| {
                http.decorate(Signal::account(AuthRejected).with_strikes(
                    CONSECUTIVE_403_STRIKE_THRESHOLD,
                    CONSECUTIVE_403_STRIKE_WINDOW_MS,
                ))
            })
        })
        .or_else(|| http.positive(origin.source))
        .into_iter()
        .collect();
    let scoped_capacity = http.capacity(http.quota_scope.clone());
    signals.extend(scoped_capacity);
    signals.extend(raw.quota_headers.iter().filter_map(|window| {
        if window.rejected {
            Some(http.decorate(Signal::scoped(
                QuotaExhausted,
                window.scope.clone(),
                Some(window.reset_at_ms),
            )))
        } else if window.recovered {
            Some(Signal::scoped(
                CapacityAvailable,
                window.scope.clone(),
                None,
            ))
        } else {
            None
        }
    }));
    origin.observation(signals)
}
