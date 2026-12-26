//! Error taxonomy and client-facing error bodies (core/errors.mjs). Every body is
//! `{ error: { type, code, message, param?, details?, request_id? } }`; `type`/`code`/messages are the
//! exact strings Sub2 and Claude Code key on.
//!
//! Includes `makeError`/`httpError`, policy and refusal builders, retry-after parsing,
//! summary sanitization and message predicates.
//! Not ported yet (data-plane): `mapUpstreamError`, `classify503Subcategory`, `passthroughUpstreamError`,
//! `validateRequestBody`, `extractErrorLogFields`, `sanitizeErrorDetailsForLog` (errors.mjs:640-2138).

pub mod class;

use crate::jscompat_local::number::is_safe_integer;
use crate::jscompat_local::string::{js_lower, js_trim, utf16_len, utf16_prefix};
use crate::jscompat_local::time::{date_parse, iso_millis};
use crate::jscompat_local::value::{
    Js, as_num, as_str, is_true, plain_object, prop, spread, to_number,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

/// JS `\s` / `trim()` set as a regex character-class body.
pub(crate) const JS_SPACE: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

pub(crate) fn re(pattern: &str) -> Regex {
    Regex::new(&pattern.replace("\\s", &format!("[{JS_SPACE}]")))
        .unwrap_or_else(|e| panic!("static regex {pattern}: {e}"))
}

pub mod error_type {
    pub const AUTH: &str = "authentication_error";
    pub const PERMISSION: &str = "permission_error";
    pub const POLICY: &str = "policy_blocked";
    pub const NOT_FOUND: &str = "not_found_error";
    pub const QUOTA: &str = "quota_error";
    pub const API: &str = "api_error";
    pub const OVERLOADED: &str = "overloaded_error";
    pub const PROTOCOL: &str = "protocol_error";
}

/// `ErrorCode` (errors.mjs:31).
pub mod error_code {
    pub const CLAUDE_CODE_ONLY: &str = "claude_code_only";
    pub const CLIENT_BLOCKED: &str = "client_blocked";
    pub const UPSTREAM_AUTH: &str = "upstream_auth_error";
    pub const RUNTIME_QUEUE_FULL: &str = "runtime_queue_full";
    pub const REFUSAL_GUARD: &str = "refusal_guard";
    pub const NOT_FOUND: &str = "not_found";
    /// handover.mjs:18-19 (503 codes a non-leader returns).
    pub const CONTROLLER_STANDBY: &str = "controller_standby";
    pub const CONTROLLER_DRAINING: &str = "controller_draining";
}

use error_code as code;
use error_type as ty;

pub const CLIENT_POOL_BUSY_MESSAGE: &str = "号池负载过高，稍后再试";
pub const REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. Anthropic's API previously refused this pattern.";

/// A ready-to-send error: HTTP status, JSON body, optional `Retry-After` seconds and (for refusal-guard
/// errors) the internal `errorDetails` that go to the log but not the client.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
    pub retry_after_sec: Option<u64>,
    pub error_details: Option<Value>,
}

impl ApiError {
    pub fn code(&self) -> Option<&str> {
        self.body.pointer("/error/code").and_then(Value::as_str)
    }
    pub fn message(&self) -> Option<&str> {
        self.body.pointer("/error/message").and_then(Value::as_str)
    }
    pub fn request_id(&self) -> Option<&str> {
        self.body
            .pointer("/error/request_id")
            .and_then(Value::as_str)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status, self.message().unwrap_or(""))
    }
}

impl std::error::Error for ApiError {}

/// `makeError({...})` arguments. Empty strings behave like absent ones, as in JS (`if (param)`).
#[derive(Debug, Clone, Default)]
pub struct MakeError<'a> {
    pub error_type: Option<&'a str>,
    pub code: Option<&'a str>,
    pub message: Option<&'a str>,
    pub param: Option<&'a str>,
    pub details: Option<Value>,
    pub status: Option<u16>,
    pub request_id: Option<&'a str>,
}

/// errors.mjs:562 `makeError`.
pub fn make_error(a: MakeError<'_>) -> ApiError {
    let c = a.code.unwrap_or("unknown_error");
    let mut error = Map::new();
    error.insert("type".into(), json!(a.error_type.unwrap_or(ty::API)));
    error.insert("code".into(), json!(c));
    error.insert(
        "message".into(),
        json!(a.message.filter(|m| !m.is_empty()).unwrap_or(c)),
    );
    if let Some(p) = a.param.filter(|p| !p.is_empty()) {
        error.insert("param".into(), json!(p));
    }
    if let Some(d) = a
        .details
        .filter(|d| d.as_object().is_some_and(|m| !m.is_empty()))
    {
        error.insert("details".into(), d);
    }
    if let Some(r) = a.request_id.filter(|r| !r.is_empty()) {
        error.insert("request_id".into(), json!(r));
    }
    ApiError {
        status: a.status.unwrap_or(500),
        body: json!({ "error": error }),
        retry_after_sec: None,
        error_details: None,
    }
}
static SUMMARY_RES: LazyLock<[(Regex, &'static str); 6]> = LazyLock::new(|| {
    [
        (
            re(r"(?i)(?-u:\b)Bearer\s+[A-Za-z0-9._~+/-]+=*"),
            "Bearer [REDACTED]",
        ),
        (
            re(r"(?i)((?-u:\b)[a-z][a-z0-9+.-]*://)[^\s/@]+@"),
            "${1}[REDACTED]@",
        ),
        (
            re(r#"(?i)((?-u:\b)(?:api[_-]?key|x-api-key)["']?\s*[:=]\s*["']?)[^\s"'&,;}]+"#),
            "${1}[REDACTED]",
        ),
        (
            re(r"(?i)(?:Bearer|(?-u:\b)sk-|(?-u:\b)AIza|(?-u:\b)eyJ)[A-Za-z0-9._-]+"),
            "[REDACTED]",
        ),
        (re(r"[\r\n\t]+"), " "),
        (re(r"\s+"), " "),
    ]
});

/// errors.mjs:818 `sanitizeErrorSummary`.
pub fn sanitize_error_summary(value: Js<'_>, max_len: Js<'_>) -> Option<String> {
    let v = as_str(value)?;
    let mut cleaned = v.to_owned();
    for (r, rep) in SUMMARY_RES.iter() {
        cleaned = r.replace_all(&cleaned, *rep).into_owned();
    }
    let cleaned = js_trim(&cleaned);
    if cleaned.is_empty() {
        return None;
    }
    let n = to_number(max_len);
    let limit = 240f64.min(16f64.max(if n == 0.0 || n.is_nan() { 200.0 } else { n }));
    if utf16_len(cleaned) as f64 > limit {
        let keep = (limit - 3.0).max(0.0) as usize;
        Some(format!("{}...", utf16_prefix(cleaned, keep)))
    } else {
        Some(cleaned.to_owned())
    }
}

fn nullable_string(v: Js<'_>) -> Value {
    match as_str(v).map(js_trim) {
        Some(t) if !t.is_empty() => json!(t),
        _ => Value::Null,
    }
}

fn rfc3339_or_null(v: Js<'_>) -> Value {
    match as_str(v) {
        Some(s) if !js_trim(s).is_empty() => date_parse(s)
            .and_then(iso_millis)
            .map(Value::String)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

static STRIKE_FINGERPRINT: LazyLock<Regex> = LazyLock::new(|| re(r"^ask:[0-9a-f]{64}$"));

/// errors.mjs:388 `policyDisposition`, taking Node's camelCase argument object.
pub fn policy_disposition(input: Js<'_>) -> Value {
    let a = |k: &str| prop(input, k);
    let action = as_str(a("action"))
        .filter(|k| matches!(*k, "reject" | "cooldown" | "device_ban"))
        .unwrap_or("reject");
    let strikes = as_num(a("strikeCount")).filter(|x| is_safe_integer(*x) && *x >= 0.0);
    let mut out = Map::new();
    out.insert("action".into(), json!(action));
    out.insert(
        "new".into(),
        json!(action != "reject" && is_true(a("isNew"))),
    );
    out.insert("device_id".into(), nullable_string(a("deviceId")));
    out.insert(
        "expires_at".into(),
        if action == "cooldown" {
            rfc3339_or_null(a("expiresAt"))
        } else {
            Value::Null
        },
    );
    out.insert(
        "source_request_id".into(),
        if action == "device_ban" {
            nullable_string(a("sourceRequestId"))
        } else {
            Value::Null
        },
    );
    out.insert(
        "strike_count".into(),
        strikes
            .map(crate::jscompat_local::value::number)
            .unwrap_or(Value::Null),
    );
    if let Some(fp) = as_str(a("fingerprint")) {
        if STRIKE_FINGERPRINT.is_match(fp) {
            out.insert("fingerprint".into(), json!(fp));
        }
    }
    if let Some(b @ ("jev" | "hard_regex" | "upstream")) = as_str(a("basis")) {
        out.insert("basis".into(), json!(b));
    }
    if action == "reject" && strikes.is_none() {
        if let Some(
            e @ ("unconfirmed" | "passed_before" | "session_title" | "operator_no_penalty"),
        ) = as_str(a("strikeExempt"))
        {
            out.insert("strike_exempt".into(), json!(e));
        }
    }
    Value::Object(out)
}

/// errors.mjs:416 `normalizeWireDisposition`.
pub fn normalize_wire_disposition(value: Js<'_>) -> Value {
    let Some(m) = plain_object(value) else {
        return policy_disposition(None);
    };
    let mut camel = Map::new();
    for (from, to) in [
        ("action", "action"),
        ("new", "isNew"),
        ("device_id", "deviceId"),
        ("expires_at", "expiresAt"),
        ("source_request_id", "sourceRequestId"),
        ("strike_count", "strikeCount"),
        ("fingerprint", "fingerprint"),
        ("basis", "basis"),
        ("strike_exempt", "strikeExempt"),
    ] {
        if let Some(v) = m.get(from) {
            camel.insert(to.into(), v.clone());
        }
    }
    let camel = Value::Object(camel);
    policy_disposition(Some(&camel))
}

/// errors.mjs:432 `withPolicyDisposition`.
pub fn with_policy_disposition(mut e: ApiError, disposition: Js<'_>) -> ApiError {
    if let Some(Value::Object(err)) = e.body.get_mut("error") {
        let mut details = spread(err.get("details"));
        details.insert(
            "disposition".into(),
            normalize_wire_disposition(disposition),
        );
        err.insert("details".into(), Value::Object(details));
    }
    e
}

static UUID_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$"));

fn refusal_message(kind: &str) -> String {
    match kind {
        "exact" | "cooldown" => REFUSAL_GUARD_MESSAGE.to_owned(),
        "similar" => format!("{REFUSAL_GUARD_MESSAGE} 当前提示词与曾被拒答的内容相似。"),
        "device" => format!("{REFUSAL_GUARD_MESSAGE} 该设备此前已被封禁。"),
        "session" => format!("{REFUSAL_GUARD_MESSAGE} 这个会话此前被上游拒答。"),
        _ => "Anthropic refused this request under its usage policy. Do not retry this request."
            .to_owned(),
    }
}

/// errors.mjs:461 `makeRefusalGuardError`.
pub fn make_refusal_guard_error(
    request_id: Option<&str>,
    blocked_by: Option<&str>,
    source_request_id: Js<'_>,
    details: Js<'_>,
    message: Option<&str>,
) -> ApiError {
    let kind = match blocked_by.unwrap_or("upstream") {
        k @ ("exact" | "similar" | "device" | "cooldown" | "session" | "upstream") => k,
        _ => "upstream",
    };
    let mut safe = spread(details);
    safe.insert("blocked_by".into(), json!(kind));
    safe.insert("retryable".into(), json!(false));
    let src = plain_object(details);
    let mut internal_keys = vec!["copy_preset", "session_block_scenario"];
    if internal_keys
        .iter()
        .any(|k| src.is_some_and(|m| m.contains_key(*k)))
    {
        internal_keys.push("ban_reason");
    }
    let mut internal = Map::new();
    for k in internal_keys {
        if let Some(v) = safe.shift_remove(k) {
            internal.insert(k.into(), v);
        }
    }
    safe.shift_remove("source_request_id");
    safe.insert(
        "disposition".into(),
        normalize_wire_disposition(prop(details, "disposition")),
    );
    let sid = as_str(source_request_id).map(js_trim).unwrap_or("");
    if kind == "device" && UUID_RE.is_match(sid) {
        safe.insert("source_request_id".into(), json!(sid));
    }
    let msg = message
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| refusal_message(kind));
    let mut e = make_error(MakeError {
        error_type: Some(ty::POLICY),
        code: Some(code::REFUSAL_GUARD),
        message: Some(&msg),
        status: Some(400),
        request_id,
        details: Some(Value::Object(safe.clone())),
        ..Default::default()
    });
    let mut all = safe;
    for (k, v) in internal {
        all.insert(k, v);
    }
    e.error_details = Some(Value::Object(all));
    e
}

/// errors.mjs:554 `retryAfterSeconds`: delta seconds or an HTTP date, as whole seconds ≥ 1.
pub fn retry_after_seconds(value: &str, now_ms: f64) -> Option<u64> {
    let raw = js_trim(value);
    if raw.is_empty() {
        return None;
    }
    let numeric = {
        let (int, frac) = raw
            .split_once('.')
            .map_or((raw, None), |(a, b)| (a, Some(b)));
        !int.is_empty()
            && int.bytes().all(|b| b.is_ascii_digit())
            && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    let secs = if numeric {
        raw.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        date_parse(raw).map_or(f64::NAN, |ms| (ms - now_ms) / 1000.0)
    };
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(secs.ceil().max(1.0) as u64)
}

/// errors.mjs:587 `httpError`: the thrown form keeps the same status/body.
pub fn http_error(a: MakeError<'_>) -> ApiError {
    make_error(a)
}

static USAGE_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)usage policy|legal/aup|unable to respond to this request|violate our usage|content_filter_refusal",
    )
});
static THIRD_PARTY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)third[-\s]?party apps now draw from|no third[-\s]?party apps(?:\s+are)?\s+allowed")
});
pub fn is_usage_policy_error_message(message: &str) -> bool {
    USAGE_POLICY.is_match(message)
}
/// Content-policy refusal only (`isUnanswerablePromptMessage`).
pub fn is_unanswerable_prompt_message(message: &str) -> bool {
    is_usage_policy_error_message(message)
}
pub fn is_upstream_billing_message(message: &str) -> bool {
    THIRD_PARTY.is_match(message) && !is_usage_policy_error_message(message)
}
pub fn is_third_party_client_message(message: &str) -> bool {
    THIRD_PARTY.is_match(message) && !USAGE_POLICY.is_match(message)
}
/// errors.mjs:295 `isContentPolicyErrorCode`.
pub fn is_content_policy_error_code(c: &str) -> bool {
    matches!(
        js_lower(js_trim(c)).as_str(),
        "content_policy"
            | "content_filter"
            | "content_filter_refusal"
            | "cyber_policy"
            | "moderation_blocked"
            | "safety_violation"
            | "usage_policy"
    )
}
