//! Translate provider evidence without applying health policy.

pub mod claude;
pub mod codex;
pub mod gemini;

use serde::Deserialize;

use crate::{Channel, Observation, ReasonCode, Scope, Signal, Source};

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Origin {
    pub channel: Channel,
    pub source: Source,
    pub observed_at_ms: u64,
}

impl Origin {
    fn observation(self, signals: Vec<Signal>) -> Observation {
        Observation {
            channel: self.channel,
            source: self.source,
            observed_at_ms: self.observed_at_ms,
            signals,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct HttpEvidence {
    pub http_status: Option<u16>,
    pub error_code: Option<String>,
    pub retry_at_ms: Option<u64>,
    pub quota_scope: Option<Scope>,
    #[serde(default)]
    pub wording_only_ban: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub html_or_edge_403: bool,
    #[serde(default)]
    pub quota_exhausted_confirmed: Option<bool>,
}

pub(super) fn successful(status: Option<u16>) -> bool {
    status.is_some_and(|value| (200..300).contains(&value))
}

fn clean_url(raw: Option<&str>) -> Option<(&str, &str, &str)> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.contains(char::is_whitespace) {
        return None;
    }
    if trimmed.contains('#') {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some((trimmed, authority, path_and_query))
}

pub(super) fn sanitize_google_validation_url(raw: Option<&str>) -> Option<String> {
    let (full, authority, _) = clean_url(raw)?;
    if authority.eq_ignore_ascii_case("accounts.google.com") {
        Some(full.to_owned())
    } else {
        None
    }
}

pub(super) fn sanitize_google_appeal_url(raw: Option<&str>) -> Option<String> {
    let (full, authority, path_and_query) = clean_url(raw)?;
    if authority.eq_ignore_ascii_case("support.google.com") {
        return Some(full.to_owned());
    }
    if authority.eq_ignore_ascii_case("forms.gle") && !path_and_query.contains('?') {
        let slug = path_and_query.strip_prefix('/')?;
        if (6..=64).contains(&slug.len())
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Some(full.to_owned());
        }
    }
    None
}

pub fn is_permission_code(code: &str) -> bool {
    ["upstream_403", "permission_denied", "permission_error"]
        .iter()
        .any(|s| code.eq_ignore_ascii_case(s))
}

/// Permission errors can describe one model, request option or policy rejection.
pub fn request_scoped_403(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "model",
        "parameter",
        "argument",
        "request body",
        "payload",
        "invalid_request",
        "invalid request",
        "request is not allowed",
        "not permitted for this request",
        "not allowed for this request",
        "unsupported field",
        "field is not allowed",
        "request option",
        "max_tokens",
        "tool_choice",
        "content policy",
        "content filtering",
        "usage policy",
        "safety filter",
        "模型",
        "参数",
        "请求体",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

impl HttpEvidence {
    fn auth_403_strike(&self, source: Source, upstream_reason: Option<&str>) -> Option<Signal> {
        if source != Source::Inference
            || self.http_status != Some(403)
            || self.html_or_edge_403
            || self.wording_only_ban
            || self.error_code.as_deref() == Some("upstream_403_empty")
            || ![self.error_code.as_deref(), upstream_reason]
                .into_iter()
                .flatten()
                .any(is_permission_code)
            || [
                self.message.as_deref(),
                upstream_reason,
                self.error_code.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(request_scoped_403)
        {
            return None;
        }
        Some(
            self.decorate(Signal::account(ReasonCode::AuthRejected).with_strikes(
                crate::CONSECUTIVE_403_STRIKE_THRESHOLD,
                crate::CONSECUTIVE_403_STRIKE_WINDOW_MS,
            )),
        )
    }

    pub(super) fn decorate(&self, mut sig: Signal) -> Signal {
        if self.http_status.is_some_and(|s| s >= 400) && sig.http_status.is_none() {
            sig.http_status = self.http_status;
        }
        if sig.message.is_none() {
            sig.message = self.message.clone();
        }
        sig
    }

    fn path_failure(&self) -> Option<Signal> {
        let code = match self.error_code.as_deref() {
            Some("runtime_queue_full") => ReasonCode::KernelBusy,
            Some(
                "license_crag_host_usage_unverified"
                | "license_crag_host_over_quota"
                | "codex_host_admission",
            ) => ReasonCode::HostAdmission,
            Some("proxy_error" | "proxy_not_ready") => ReasonCode::ProxyEgress,
            Some("upstream_timeout" | "runtime_queue_timeout") => ReasonCode::Timeout,
            Some("transport_error") => ReasonCode::Transport,
            _ if self.http_status == Some(403) && self.html_or_edge_403 => ReasonCode::ProxyEgress,
            _ => return None,
        };
        Some(self.decorate(Signal::scoped(code, Scope::Account, self.retry_at_ms)))
    }

    fn positive(&self, source: Source) -> Option<Signal> {
        if !successful(self.http_status) {
            return None;
        }
        let code = match source {
            Source::Inference => ReasonCode::InferenceSucceeded,
            Source::Refresh => ReasonCode::CredentialValidated,
            _ => return None,
        };
        Some(Signal::account(code))
    }

    fn capacity(&self, scope: Option<Scope>) -> Option<Signal> {
        if self.error_code.as_deref() == Some("capacity_available") {
            return Some(Signal::scoped(
                ReasonCode::CapacityAvailable,
                scope.unwrap_or(Scope::Account),
                None,
            ));
        }
        let exhausted = matches!(
            self.error_code.as_deref(),
            Some("quota_exhausted" | "quota_5h_header" | "quota_7d_header")
        );
        match self.http_status {
            Some(529) => Some(self.decorate(Signal::scoped(
                ReasonCode::Overloaded,
                Scope::Account,
                self.retry_at_ms,
            ))),
            Some(429) => Some(self.decorate(Signal::scoped(
                if exhausted {
                    ReasonCode::QuotaExhausted
                } else {
                    ReasonCode::RateLimited
                },
                scope?,
                self.retry_at_ms,
            ))),
            _ => None,
        }
    }
}
