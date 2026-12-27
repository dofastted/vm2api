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
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.contains('#')
        || trimmed.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '\\' | '<' | '>' | '"' | '\'')
        })
    {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some((trimmed, authority, path_and_query))
}

pub(crate) fn contains_anthropic_portal_host(text_lower: &str) -> bool {
    const HOST: &str = "portal.anthropic.com";
    let bytes = text_lower.as_bytes();
    let mut offset = 0;
    while let Some(rel) = text_lower[offset..].find(HOST) {
        let start = offset + rel;
        let end = start + HOST.len();
        let valid_before = start == 0
            || !matches!(
                bytes[start - 1],
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'
            );
        let valid_after = match bytes.get(end).copied() {
            None => true,
            Some(b'/' | b'\\' | b'?' | b'"' | b'\'' | b')' | b']' | b'}' | b',' | b'>' | b';') => {
                true
            }
            Some(b) if b.is_ascii_whitespace() => true,
            Some(b'.') => bytes.get(end + 1).is_none_or(|&next| {
                next.is_ascii_whitespace()
                    || matches!(next, b'"' | b'\'' | b')' | b']' | b'}' | b',' | b'>')
            }),
            _ => false,
        };
        if valid_before && valid_after {
            return true;
        }
        offset = end;
    }
    false
}

pub(crate) fn sanitize_anthropic_validation_url(raw: Option<&str>) -> Option<String> {
    let (full, authority, _) = clean_url(raw)?;
    if authority.eq_ignore_ascii_case("portal.anthropic.com") {
        Some(full.to_owned())
    } else {
        None
    }
}

pub(crate) fn extract_anthropic_validation_url(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if let Some(direct) = sanitize_anthropic_validation_url(Some(raw)) {
        return Some(direct);
    }
    let normalized = raw
        .replace(r"\/", "/")
        .replace(r"\u0026", "&")
        .replace(r"\U0026", "&")
        .replace(r"\u003d", "=")
        .replace(r"\u003D", "=")
        .replace(r"\U003d", "=")
        .replace(r"\U003D", "=");
    let mut rest = normalized.as_str();
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '\\' | ')' | ']' | '}' | ',' | '>' | '<' | ';'
                    )
            })
            .unwrap_or(candidate_slice.len());
        let candidate = candidate_slice[..end].trim_end_matches('.');
        if let Some(valid) = sanitize_anthropic_validation_url(Some(candidate)) {
            return Some(valid);
        }
        rest = &candidate_slice[end.max("https://".len())..];
    }
    None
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

impl HttpEvidence {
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
