use serde::Deserialize;

use crate::{
    CONSECUTIVE_403_STRIKE_THRESHOLD, CONSECUTIVE_403_STRIKE_WINDOW_MS, Channel, Observation,
    Platform, ReasonCode, ReasonCode::*, Scope, Signal, Source,
};

use super::{HttpEvidence, Origin};

#[derive(Debug, Deserialize)]
pub struct Evidence {
    #[serde(flatten)]
    pub http: HttpEvidence,
    pub model: Option<String>,
    pub eligibility: Option<String>,
    pub upstream_reason: Option<String>,
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
}

/// Only evidence from the pinned model test can validate an account. A failed
/// OAuth refresh can invalidate a grant, but a successful refresh cannot admit it.
pub fn observe(origin: Origin, raw: &Evidence) -> Observation {
    if origin.channel == Channel::GeminiNative {
        return observe_standalone(origin, raw);
    }
    let http = &raw.http;
    if origin.channel.platform() != Platform::Gemini {
        return origin.observation(vec![]);
    }
    let reason = raw
        .upstream_reason
        .as_deref()
        .or(http.error_code.as_deref());
    let revoked_cause = [raw.upstream_reason.as_deref(), http.error_code.as_deref()]
        .into_iter()
        .flatten()
        .find_map(revoked_auth_cause);
    if origin.source == Source::Refresh {
        if let Some(cause) = revoked_cause {
            return origin.observation(vec![
                http.decorate(Signal::account(Reauth).with_message(Some(cause.into()))),
            ]);
        }
    }
    if origin.source == Source::Refresh
        && http.error_code.as_deref() == Some("gemini_proxy_unavailable")
    {
        // Avoid hammering the same unavailable proxy binding every 60s. Binding another proxy
        // changes the credential generation, which drops this fault without waiting.
        const GEMINI_PROXY_UNAVAILABLE_RETRY_MS: u64 = 600_000;
        let mut signal = Signal::account(ProxyEgress).with_message(http.error_code.clone());
        signal.until_ms = Some(
            origin
                .observed_at_ms
                .saturating_add(GEMINI_PROXY_UNAVAILABLE_RETRY_MS),
        );
        return origin.observation(vec![signal]);
    }
    if origin.source == Source::Refresh
        && http.error_code.as_deref() == Some("gemini_proxy_restored")
    {
        return origin.observation(vec![Signal::account(PathRestored)]);
    }
    let appeal_url = || {
        super::sanitize_google_appeal_url(
            raw.appeal_url.as_deref().or(raw.validation_url.as_deref()),
        )
    };
    let rejection = [
        raw.upstream_reason.as_deref(),
        http.error_code.as_deref(),
        raw.eligibility.as_deref(),
    ]
    .into_iter()
    .flatten()
    // During model_test, `gemini_auth_failed` labels any 401 (including an expired access token);
    // definitive OAuth reauth is handled by `revoked_cause` above.
    .filter(|&code| !(origin.source == Source::ModelTest && code == "gemini_auth_failed"))
    .find_map(eligibility);
    // Google can lift these without a new login, so they never quarantine the account: a failed
    // model test is repeated an hour later and a business request only asks for one.
    let retested = rejection.is_some_and(is_retested_rejection);
    let quarantine = rejection.filter(|_| !retested).map(|code| {
        http.decorate(
            Signal::account(code)
                .with_action_url((code == AccountBanned).then(appeal_url).flatten()),
        )
    });
    if origin.source == Source::Inference {
        if http.path_failure().is_some() {
            return origin.observation(vec![]);
        }
        if let Some(cause) = revoked_cause {
            return origin.observation(vec![
                http.decorate(Signal::account(Reauth).with_message(Some(cause.into()))),
            ]);
        }
        if retested {
            return origin.observation(vec![]);
        }
        if let Some(sig) = quarantine {
            return origin.observation(vec![sig]);
        }
        if is_non_edge_upstream_403(http, raw.upstream_reason.as_deref()) {
            let sig = http.decorate(Signal::account(AuthRejected).with_strikes(
                CONSECUTIVE_403_STRIKE_THRESHOLD,
                CONSECUTIVE_403_STRIKE_WINDOW_MS,
            ));
            return origin.observation(vec![sig]);
        }
        if let Some(pos) = http.positive(origin.source) {
            return origin.observation(vec![pos]);
        }
        return origin.observation(vec![]);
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
    if let Some(cause) = revoked_cause {
        return origin.observation(vec![tested(
            Signal::account(Reauth).with_message(Some(cause.into())),
        )]);
    }
    if let Some(sig) = quarantine {
        return origin.observation(vec![Signal::account(PathRestored), tested(sig)]);
    }
    if let Some(path) = http.path_failure() {
        return origin.observation(vec![path]);
    }
    if !retested && is_non_edge_upstream_403(http, raw.upstream_reason.as_deref()) {
        let sig = tested(http.decorate(Signal::account(AuthRejected).with_strikes(
            CONSECUTIVE_403_STRIKE_THRESHOLD,
            CONSECUTIVE_403_STRIKE_WINDOW_MS,
        )));
        return origin.observation(vec![Signal::account(PathRestored), sig]);
    }
    let Some(status @ 400..=599) = status else {
        return origin.observation(vec![http.decorate(Signal::account(Transport))]);
    };
    let delay = match status {
        401 => 300_000,
        403 => 3_600_000,
        503 | 529 => 30_000,
        _ => 60_000,
    };
    let at = origin.observed_at_ms;
    let retry = http
        .retry_at_ms
        .filter(|&t| t > at && status == 429)
        .unwrap_or_else(|| at.saturating_add(delay));
    let url =
        super::sanitize_google_validation_url(raw.validation_url.as_deref()).or_else(appeal_url);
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

/// A pending verification, or an unsupported region, client or account tier.
pub(crate) fn is_retested_rejection(code: ReasonCode) -> bool {
    matches!(
        code,
        VerifyAccount | LocationUnsupported | ClientUnsupported | AccountIneligible
    )
}

// Auth failure markers emitted when OAuth refresh or credential verification
// definitively failed and operator re-authorization is required (excluding
// transient local `oauth_refresh_failed` errors). `gemini_oauth_required` and
// `gemini_auth_failed` label any 401, including an expired access token.
fn revoked_auth_cause(code: &str) -> Option<&'static str> {
    if code.eq_ignore_ascii_case("invalid_grant") || code == "oauth_revoked" {
        Some("invalid_grant")
    } else if code == "oauth_reauth_required" {
        Some("oauth_reauth_required")
    } else if code == "host_reauth_required" {
        Some("host_reauth_required")
    } else {
        None
    }
}

fn is_non_edge_upstream_403(http: &HttpEvidence, upstream_reason: Option<&str>) -> bool {
    if http.http_status != Some(403) || http.html_or_edge_403 || http.wording_only_ban {
        return false;
    }
    [http.error_code.as_deref(), upstream_reason]
        .into_iter()
        .flatten()
        .any(|code| {
            matches!(
                code.to_ascii_lowercase().as_str(),
                "upstream_403" | "permission_denied" | "permission_error"
            )
        })
}

// Standalone Google AI Plan credentials have no host model-test route.
pub fn is_auth_rejection(code: &str) -> bool {
    matches!(
        code,
        "auth_dead"
            | "reauth_required"
            | "gemini_account_reauth_required"
            | "gemini_auth_failed"
            | "crag_license_denied"
            | "license_invalid"
    )
}

fn eligibility(code: &str) -> Option<ReasonCode> {
    match code {
        "VALIDATION_REQUIRED"
        | "verification_required"
        | "gemini_account_verification_required" => Some(VerifyAccount),
        "UNSUPPORTED_REGION"
        | "LOCATION_NOT_SUPPORTED"
        | "USER_LOCATION_UNSUPPORTED"
        | "location_unsupported"
        | "gemini_location_unsupported" => Some(LocationUnsupported),
        "UNSUPPORTED_CLIENT"
        | "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
        | "client_unsupported"
        | "gemini_client_unsupported" => Some(ClientUnsupported),
        "ineligible" | "gemini_account_ineligible" => Some(AccountIneligible),
        "TOS_VIOLATION"
        | "ACCOUNT_SUSPENDED"
        | "GEMINI_ACCOUNT_SUSPENDED"
        | "suspended"
        | "gemini_account_suspended"
        | "gemini_account_tos_disabled" => Some(AccountBanned),
        code if is_auth_rejection(code) => Some(Reauth),
        "ban_suspected" => Some(BanSuspected),
        _ => None,
    }
}

fn observe_standalone(origin: Origin, raw: &Evidence) -> Observation {
    if origin.source == Source::ModelTest {
        return origin.observation(vec![]);
    }
    let http = &raw.http;
    if http.http_status == Some(503)
        && (raw.upstream_reason.as_deref() == Some("MODEL_CAPACITY_EXHAUSTED")
            || http
                .error_code
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("model_capacity_exhausted")))
    {
        return origin.observation(vec![]);
    }
    if let Some(path) = http.path_failure() {
        return origin.observation(vec![path]);
    }
    let credential = match (origin.source, http.http_status, http.error_code.as_deref()) {
        // A generic health 200 (including partial metadata) is not a validation.
        (Source::KernelHealth, Some(200), None)
            if raw.eligibility.as_deref() == Some("eligible")
                && raw.upstream_reason.is_none()
                && raw.validation_url.is_none()
                && raw.appeal_url.is_none() =>
        {
            Some(CredentialValidated)
        }
        (Source::Refresh, _, Some("oauth_revoked" | "invalid_grant")) => Some(CredentialRevoked),
        (_, Some(401 | 403), _)
            if http.wording_only_ban || http.error_code.as_deref() == Some("ban_suspected") =>
        {
            Some(BanSuspected)
        }
        (_, Some(403), _) | (Source::KernelHealth, _, _) => [
            raw.upstream_reason.as_deref(),
            http.error_code.as_deref(),
            raw.eligibility.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(eligibility),
        (Source::Inference, Some(401), _) => Some(Reauth),
        (_, Some(401), _) => Some(AuthRejected),
        _ => None,
    };
    let action_url = match credential {
        Some(VerifyAccount) => super::sanitize_google_validation_url(raw.validation_url.as_deref()),
        Some(AccountBanned | AccountIneligible | LocationUnsupported) => {
            super::sanitize_google_appeal_url(
                raw.appeal_url.as_deref().or(raw.validation_url.as_deref()),
            )
        }
        _ => None,
    };
    let mut signals: Vec<_> = credential
        .map(|code| http.decorate(Signal::account(code).with_action_url(action_url)))
        .or_else(|| {
            is_non_edge_upstream_403(http, raw.upstream_reason.as_deref()).then(|| {
                http.decorate(Signal::account(AuthRejected).with_strikes(
                    CONSECUTIVE_403_STRIKE_THRESHOLD,
                    CONSECUTIVE_403_STRIKE_WINDOW_MS,
                ))
            })
        })
        .or_else(|| http.positive(origin.source))
        .into_iter()
        .collect();
    signals.extend(http.capacity(http.quota_scope.clone()));
    origin.observation(signals)
}
