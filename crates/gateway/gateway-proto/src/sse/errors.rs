use super::{CanonicalStreamError, CompactString, ErrorClass, Value};
use crate::wire::error_localize::is_context_length_exceeded_message;

pub fn anthropic_retry_veto(event: &Value) -> bool {
    event.get("error").unwrap_or(event)["details"]["retryable"] == false
}

/// A wrap slot can carry the provider's headers inside an already open SSE response.
pub fn anthropic_response_headers_veto(event: &Value) -> bool {
    event["headers"].as_object().is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("x-should-failover")
                && value.as_str().is_some_and(|v| {
                    let v = v.trim();
                    v.eq_ignore_ascii_case("false") || v == "0"
                })
        })
    })
}

/// An explicit frame status wins over the generic Anthropic type (including 403/422).
/// Only a typed bad request can imply 400 in the absence of a status.
pub fn anthropic_sse_error(event: &Value) -> CanonicalStreamError {
    let err = event.get("error").unwrap_or(event);
    let ty = err
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && *s != "error");
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let raw = ty.or(code).unwrap_or("api_error");
    let kind = raw.trim().to_ascii_lowercase();
    let explicit = err.get("status").or_else(|| event.get("status"));
    let status = match explicit {
        // Never fall back to an inferred 400 when a conflicting status was supplied.
        Some(value) => value
            .as_u64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|s| (400..=599).contains(s))
            .unwrap_or(502) as u16,
        None => match kind.as_str() {
            "rate_limit_error" => 429,
            "overloaded_error" => 529,
            "timeout_error" => 504,
            "api_error" | "internal_server_error" => 500,
            "authentication_error" => 401,
            "permission_error" => 403,
            "not_found_error" => 404,
            "request_too_large" => 413,
            "invalid_request_error"
            | "upstream_invalid_request"
            | "model_context_window_exceeded" => 400,
            _ => 502,
        },
    };
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream Anthropic stream error");
    // Preserve specific provider codes (including guard exemptions) under the generic type.
    let raw = if kind == "invalid_request_error" {
        code.unwrap_or(raw)
    } else {
        raw
    };
    CanonicalStreamError {
        code: raw.into(),
        message: message.to_owned(),
        status,
        // A synthetic 502 for an unknown error has no upstream retry signal.
        retryable: !anthropic_retry_veto(event)
            && (matches!(status, 408 | 429 | 500 | 504 | 529)
                || (explicit.is_some() && status >= 500)
                || err.get("retryable") == Some(&Value::Bool(true))),
        is_context_length_exceeded: matches!(
            kind.as_str(),
            "request_too_large" | "model_context_window_exceeded"
        ) || is_context_length_exceeded_message(message)
            || message
                .to_ascii_lowercase()
                .contains("exceeds the model's maximum context"),
    }
}

fn is_policy_refusal_code(code_lower: &str) -> bool {
    matches!(
        code_lower,
        "content_filter"
            | "content_filter_refusal"
            | "refusal"
            | "content_policy"
            | "cyber_policy"
            | "moderation_blocked"
            | "safety_violation"
            | "usage_policy"
    )
}

/// Whether an SSE error of this `type`/`code` may be a policy refusal at all. Account faults such
/// as `authentication_error` can quote the usage policy too and must keep their own class.
pub fn sse_error_type_allows_policy_refusal(error_type: &str) -> bool {
    let ty = error_type.trim().to_ascii_lowercase();
    matches!(
        ty.as_str(),
        "" | "invalid_request_error" | "upstream_invalid_request"
    ) || is_policy_refusal_code(&ty)
}

fn is_sse_policy_refusal_error(error_type_lower: &str, msg: &str) -> bool {
    if !sse_error_type_allows_policy_refusal(error_type_lower) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    let combined = if error_type_lower.is_empty() {
        lower.clone()
    } else {
        format!(
            "{error_type_lower}
{lower}"
        )
    };
    let is_third_party_client = combined.contains("third-party apps")
        || combined.contains("third party apps")
        || combined.contains("claude code is only authorized")
        || (combined.contains("extra usage") && combined.contains("third-party"));
    if is_third_party_client {
        return false;
    }
    if is_policy_refusal_code(error_type_lower) {
        return true;
    }
    combined.contains("unable to respond")
        || combined.contains("usage policy")
        || combined.contains("content filtering policy")
        || combined.contains("content filter")
        || combined.contains("api error: refusal")
        || combined.contains("output blocked by content filtering")
        || combined.contains("reasoning_extraction")
        || combined.contains("reverse engineering or duplicating model outputs")
        || combined.contains("flagged session")
        || combined.contains("flag session")
        || combined.contains("flagged this session")
        || combined.contains("flagged the session")
        || combined.contains("session was flagged")
        || combined.contains("session has been flagged")
        || combined.contains("session_flagged")
}

pub(super) fn extract_sse_error_parts(event: &Value) -> (Option<CompactString>, Option<String>) {
    let err = event.get("error").unwrap_or(event);
    let ty = err
        .get("type")
        .or_else(|| err.get("code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (ty, msg)
}

pub(super) fn error_class_from_sse_error(event: &Value) -> ErrorClass {
    sse_error_class(&anthropic_sse_error(event))
}

pub(super) fn sse_error_class(err: &CanonicalStreamError) -> ErrorClass {
    match err.status {
        400 | 413 if err.is_context_length_exceeded => ErrorClass::ContextTooLong,
        400 if is_sse_policy_refusal_error(&err.code.trim().to_ascii_lowercase(), &err.message) => {
            ErrorClass::Refusal
        }
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        401 | 403 => ErrorClass::AuthError,
        408 | 504 => ErrorClass::Timeout,
        400..=499 => ErrorClass::Client4xx,
        _ => ErrorClass::Server5xx,
    }
}
