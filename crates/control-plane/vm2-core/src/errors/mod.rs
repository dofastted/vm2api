//! Error taxonomy and client-facing error bodies (core/errors.mjs). Every body is
//! `{ error: { type, code, message, param?, details?, request_id? } }`; `type`/`code`/messages are the
//! exact strings Sub2 and Claude Code key on.
//!
//! Ported here: the constants, `makeError`/`httpError`, overload/pool/policy/refusal builders, retry-after,
//! token/summary sanitizers, cancellation helpers, license masking and the message predicates.
//! Not ported yet (data-plane): `mapUpstreamError`, `classify503Subcategory`, `passthroughUpstreamError`,
//! `validateRequestBody`, `extractErrorLogFields`, `sanitizeErrorDetailsForLog` (errors.mjs:640-2138).

pub mod class;

use crate::jscompat_local::number::{is_safe_integer, math_round};
use crate::jscompat_local::string::{js_lower, js_trim, utf16_len, utf16_prefix};
use crate::jscompat_local::time::{date_parse, iso_millis};
use crate::jscompat_local::value::{
    Js, as_num, as_str, is_true, plain_object, prop, spread, to_js_string_or_empty, to_number,
    truthy,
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
    pub const INVALID_REQUEST: &str = "invalid_request_error";
    pub const NOT_FOUND: &str = "not_found_error";
    pub const RATE_LIMIT: &str = "rate_limit_error";
    pub const QUOTA: &str = "quota_error";
    pub const UPSTREAM: &str = "upstream_error";
    pub const API: &str = "api_error";
    pub const OVERLOADED: &str = "overloaded_error";
    pub const TIMEOUT: &str = "timeout_error";
    pub const PROTOCOL: &str = "protocol_error";
}

/// `ErrorCode` (errors.mjs:31).
pub mod error_code {
    pub const INVALID_API_KEY: &str = "invalid_api_key";
    pub const MISSING_API_KEY: &str = "missing_api_key";
    pub const INVALID_JSON: &str = "invalid_json";
    pub const BODY_TOO_LARGE: &str = "body_too_large";
    pub const IMAGE_TOO_LARGE: &str = "image_too_large";
    pub const EMPTY_BODY: &str = "empty_body";
    pub const MISSING_FIELD: &str = "missing_field";
    pub const INVALID_FIELD: &str = "invalid_field";
    pub const INVALID_MESSAGES: &str = "invalid_messages";
    pub const INVALID_CONTENT: &str = "invalid_content";
    pub const MODEL_REQUIRED: &str = "model_required";
    pub const MODEL_NOT_SUPPORTED: &str = "model_not_supported";
    pub const GATEWAY_RATE_LIMIT: &str = "gateway_rate_limit";
    pub const QUOTA_5H_SAFETY: &str = "quota_5h_safety";
    pub const QUOTA_7D_SAFETY: &str = "quota_7d_safety";
    pub const QUOTA_GUARD_REQUEST_TOO_LARGE: &str = "quota_guard_request_too_large";
    pub const CONCURRENCY_LIMIT: &str = "concurrency_limit";
    pub const API_KEY_DISABLED: &str = "api_key_disabled";
    pub const API_KEY_EXPIRED: &str = "api_key_expired";
    pub const API_KEY_QUOTA_EXHAUSTED: &str = "api_key_quota_exhausted";
    pub const API_KEY_RATE_LIMIT: &str = "api_key_rate_limit";
    pub const API_KEY_CONCURRENCY_LIMIT: &str = "api_key_concurrency_limit";
    pub const API_KEY_MODEL_NOT_ALLOWED: &str = "api_key_model_not_allowed";
    pub const KEY_GROUP_MISMATCH: &str = "key_group_mismatch";
    pub const VM_POOL_UNAVAILABLE: &str = "vm_pool_unavailable";
    pub const API_BACKEND_FORBIDDEN: &str = "api_backend_forbidden";
    pub const CLAUDE_CODE_ONLY: &str = "claude_code_only";
    pub const CLIENT_BLOCKED: &str = "client_blocked";
    pub const UPSTREAM_AUTH: &str = "upstream_auth_error";
    pub const UPSTREAM_RATE_LIMIT: &str = "upstream_rate_limit";
    pub const UPSTREAM_INVALID: &str = "upstream_invalid_request";
    pub const UPSTREAM_BILLING: &str = "upstream_billing_required";
    pub const UPSTREAM_OVERLOADED: &str = "upstream_overloaded";
    pub const UPSTREAM_TIMEOUT: &str = "upstream_timeout";
    pub const REQUEST_QUARANTINED: &str = "request_quarantined";
    pub const REQUEST_TOO_LARGE_FOR_SLOT: &str = "request_too_large_for_slot";
    pub const UPSTREAM_ERROR: &str = "upstream_error";
    pub const UPSTREAM_NETWORK: &str = "upstream_network_error";
    pub const UPSTREAM_STREAM_INTERRUPTED: &str = "upstream_stream_interrupted";
    pub const UPSTREAM_EMPTY_STREAM: &str = "upstream_empty_stream";
    pub const CLI_ERROR: &str = "cli_error";
    pub const KERNEL_UNAVAILABLE: &str = "kernel_unavailable";
    pub const WRAP_CONNECTION_ERROR: &str = "wrap_connection_error";
    pub const SLOT_OAUTH_UNAVAILABLE: &str = "slot_oauth_unavailable";
    pub const CLUSTER_SLOT_RECONNECTING: &str = "cluster_slot_reconnecting";
    pub const CLUSTER_DELIVERY_UNCONFIRMED: &str = "cluster_delivery_unconfirmed";
    pub const KERNEL_ERROR: &str = "kernel_error";
    pub const CONTINUATION_STORAGE_ERROR: &str = "continuation_storage_error";
    pub const TOOL_GRANT_STORAGE_ERROR: &str = "tool_grant_storage_error";
    pub const STORAGE_UNAVAILABLE: &str = "storage_unavailable";
    pub const RUNTIME_QUEUE_FULL: &str = "runtime_queue_full";
    pub const RUNTIME_QUEUE_TIMEOUT: &str = "runtime_queue_timeout";
    pub const SLOT_BUSY: &str = "slot_busy";
    pub const WORKER_PROCESS_EXIT: &str = "worker_process_exit";
    pub const PROVIDER_OVERLOADED: &str = "provider_overloaded";
    pub const UPSTREAM_SERVER_ERROR: &str = "upstream_server_error";
    pub const NO_AVAILABLE_ACCOUNT: &str = "no_available_account";
    pub const SCHEDULER_UNAVAILABLE: &str = "scheduler_unavailable";
    pub const FABLE_REQUIRES_MAX: &str = "fable_requires_max";
    pub const DAILY_SESSION_LIMIT: &str = "daily_session_limit";
    pub const HOURLY_SESSION_LIMIT: &str = "hourly_session_limit";
    pub const NATIVE_HANDOFF_MISSING: &str = "native_handoff_missing";
    pub const NATIVE_HANDOFF_INVALID: &str = "native_handoff_invalid";
    pub const NATIVE_HANDOFF_CONFLICT: &str = "native_handoff_conflict";
    pub const NATIVE_HANDOFF_INCOMPLETE: &str = "native_handoff_incomplete";
    pub const INCOMPLETE_RESPONSE: &str = "incomplete_response";
    pub const CLIENT_CANCELLED: &str = "client_cancelled";
    pub const PROTOCOL_UNSUPPORTED: &str = "protocol_unsupported";
    pub const CONVERT_FAILED: &str = "convert_failed";
    pub const HEALTH_UNAVAILABLE: &str = "health_unavailable";
    pub const DISTILL_BLOCKED: &str = "distill_blocked";
    pub const REFUSAL_GUARD: &str = "refusal_guard";
    pub const CONTENT_FILTER_REFUSAL: &str = "content_filter_refusal";
    pub const THIRD_PARTY_CLIENT: &str = "third_party_client";
    pub const POLICY_BLOCKED: &str = "policy_blocked";
    pub const POLICY_JUDGE_BUSY: &str = "policy_judge_busy";
    pub const POLICY_REVIEW_INCOMPLETE: &str = "policy_review_incomplete";
    pub const VM_NOT_FOUND: &str = "vm_not_found";
    pub const NOT_FOUND: &str = "not_found";
    pub const OAUTH_NEED_REIMPORT: &str = "oauth_need_reimport";
    pub const OAUTH_REFRESH_FAILED: &str = "oauth_refresh_failed";
    pub const COUNT_TOKENS_UNSUPPORTED: &str = "count_tokens_unsupported";
    pub const USAGE_UNSUPPORTED: &str = "usage_unsupported";
    pub const POOL_OVERLOADED: &str = "pool_overloaded";
    pub const SESSION_BUSY: &str = "session_busy";
    pub const POOL_UNAVAILABLE: &str = "pool_unavailable";
    /// handover.mjs:18-19 (503 codes a non-leader returns).
    pub const CONTROLLER_STANDBY: &str = "controller_standby";
    pub const CONTROLLER_DRAINING: &str = "controller_draining";
    pub const SERVER_SHUTTING_DOWN: &str = "server_shutting_down";
    pub const RESTORE_IN_PROGRESS: &str = "restore_in_progress";
}

use error_code as code;
use error_type as ty;

/// `KERNEL_FAILURE_STATUS` (errors.mjs:134).
pub fn kernel_failure_status(c: &str) -> Option<u16> {
    Some(match c {
        code::UPSTREAM_NETWORK
        | code::UPSTREAM_ERROR
        | code::UPSTREAM_STREAM_INTERRUPTED
        | code::UPSTREAM_EMPTY_STREAM
        | code::CLI_ERROR
        | code::KERNEL_ERROR
        | code::CLUSTER_DELIVERY_UNCONFIRMED
        | code::NATIVE_HANDOFF_MISSING
        | code::NATIVE_HANDOFF_INVALID
        | code::NATIVE_HANDOFF_CONFLICT
        | code::NATIVE_HANDOFF_INCOMPLETE => 502,
        code::KERNEL_UNAVAILABLE | code::CLUSTER_SLOT_RECONNECTING => 503,
        _ => return None,
    })
}

pub const CLIENT_POOL_BUSY_MESSAGE: &str = "号池负载过高，稍后再试";
pub const CLIENT_POOL_UNAVAILABLE_MESSAGE: &str = "号池当前没有可用账号";
pub const CLIENT_POOL_RATE_LIMITED_MESSAGE: &str = "号池账号均被上游限流，稍后再试";
pub const CLIENT_POOL_FABLE_RATE_LIMITED_MESSAGE: &str =
    "号池中暂无可用 Fable 额度，请等待额度重置";
pub const CLIENT_OVERLOAD_429_MESSAGE: &str = "负载过高稍后重试";
pub const CRAG_LICENSE_INVALID_RETRY_DELAY_MS: f64 = 5_000.0;
pub const THIRD_PARTY_CLIENT_CLIENT_MESSAGE: &str = "上游将此请求识别为第三方客户端调用，不按订阅额度计费，已拒绝。这不是内容拒答；原样重试会得到同样结果。";
pub const IMAGE_TOO_LARGE_MESSAGE: &str = "请求包含的图片体积或尺寸超出上限，请压缩或裁剪后重试";
pub const REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. Anthropic's API previously refused this pattern.";
pub const POOL_OVERLOADED_STATUS: u16 = 529;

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

/// errors.mjs:320 `makeImageTooLargeError`.
pub fn make_image_too_large_error(
    param: Option<&str>,
    details: Option<&Value>,
    request_id: Option<&str>,
) -> ApiError {
    let mut d = spread(details);
    d.insert("retryable".into(), json!(false));
    make_error(MakeError {
        error_type: Some(ty::INVALID_REQUEST),
        code: Some(code::IMAGE_TOO_LARGE),
        message: Some(IMAGE_TOO_LARGE_MESSAGE),
        param,
        status: Some(400),
        details: Some(Value::Object(d)),
        request_id,
    })
}

/// errors.mjs:333 `makeThirdPartyClientError`.
pub fn make_third_party_client_error(
    request_id: Option<&str>,
    upstream_message: Js<'_>,
    upstream_type: Js<'_>,
    upstream_status: Js<'_>,
) -> ApiError {
    let mut d = Map::new();
    d.insert(
        "upstream_message".into(),
        json!(utf16_prefix(&to_js_string_or_empty(upstream_message), 300)),
    );
    if let Some(t) = upstream_type {
        d.insert("upstream_type".into(), t.clone());
    }
    if let Some(s) = upstream_status {
        d.insert("upstream_status".into(), s.clone());
    }
    d.insert("retryable".into(), json!(false));
    make_error(MakeError {
        error_type: Some(ty::INVALID_REQUEST),
        code: Some(code::THIRD_PARTY_CLIENT),
        message: Some(THIRD_PARTY_CLIENT_CLIENT_MESSAGE),
        status: Some(400),
        details: Some(Value::Object(d)),
        request_id,
        ..Default::default()
    })
}

static SAFE_ERROR_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9][A-Za-z0-9_.:/-]{0,127}$"));
static SECRET_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:sk-(?:ant|kin|vm)-|AIza|eyJ)"));

/// errors.mjs:807 `sanitizeErrorToken`.
pub fn sanitize_error_token(value: Js<'_>, max_len: Js<'_>) -> Option<String> {
    let v = as_str(value)?;
    let trimmed = js_trim(v);
    let n = to_number(max_len);
    let limit = 128f64.min(1f64.max(if n == 0.0 || n.is_nan() { 128.0 } else { n }));
    if trimmed.is_empty() || utf16_len(trimmed) as f64 > limit {
        return None;
    }
    if !SAFE_ERROR_TOKEN.is_match(trimmed) || SECRET_PREFIX.is_match(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

pub fn sanitize_token(value: &str) -> Option<String> {
    sanitize_error_token(Some(&Value::String(value.to_owned())), None)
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

/// errors.mjs:1080 `makeClientOverload429Error`. `retry_after` is `Number(retryAfterSec)` (NaN when
/// unparsable); the default is 1.
pub fn make_client_overload_429(
    request_id: Option<&str>,
    retry_after: f64,
    code_: Option<&str>,
    details: Option<Value>,
) -> ApiError {
    let c = code_
        .and_then(sanitize_token)
        .unwrap_or_else(|| code::UPSTREAM_OVERLOADED.to_owned());
    let mut e = make_error(MakeError {
        error_type: Some(ty::OVERLOADED),
        code: Some(&c),
        message: Some(CLIENT_OVERLOAD_429_MESSAGE),
        status: Some(429),
        details: details.filter(|d| !d.is_null()),
        request_id,
        ..Default::default()
    });
    e.retry_after_sec = Some(if retry_after.is_finite() && retry_after >= 1.0 {
        retry_after.ceil() as u64
    } else {
        1
    });
    e
}

/// errors.mjs:443 `makePolicyOverloadError` (disguised 429 for JEV cooldowns).
pub fn make_policy_overload_error(request_id: Option<&str>, retry_after: f64) -> ApiError {
    let secs = if retry_after.is_finite() && retry_after > 0.0 {
        retry_after.ceil().max(1.0) as u64
    } else {
        600
    };
    let mut e = make_error(MakeError {
        error_type: Some(ty::OVERLOADED),
        code: Some(code::POOL_OVERLOADED),
        message: Some(CLIENT_POOL_BUSY_MESSAGE),
        status: Some(429),
        request_id,
        ..Default::default()
    });
    e.retry_after_sec = Some(secs);
    e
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

static POOL_CAPACITY_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)no eligible|no ready api|account pool|号池没有|无可用账号|eligible claude")
});

/// Pool error class for client rewriting (errors.mjs:499 `poolErrorKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolErrorKind {
    Overloaded,
    RateLimited,
    FableRateLimited,
    Unavailable,
}

impl PoolErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overloaded => "overloaded",
            Self::RateLimited => "rate_limited",
            Self::FableRateLimited => "fable_rate_limited",
            Self::Unavailable => "unavailable",
        }
    }
}

pub fn pool_error_kind(code_: &str, message: &str) -> Option<PoolErrorKind> {
    let key = js_trim(code_);
    match key {
        "pool_fable_rate_limited" => Some(PoolErrorKind::FableRateLimited),
        "pool_overloaded"
        | "pool_wait_queue_full"
        | "pool_queue_timeout"
        | "pool_overload_cooldown" => Some(PoolErrorKind::Overloaded),
        "pool_rate_limited" => Some(PoolErrorKind::RateLimited),
        code::POOL_UNAVAILABLE
        | code::SLOT_OAUTH_UNAVAILABLE
        | "pool_exhausted"
        | "account_pool_exhausted"
        | "api_pool_exhausted"
        | "no_available_accounts"
        | "no_eligible_accounts" => Some(PoolErrorKind::Unavailable),
        _ if POOL_CAPACITY_MESSAGE.is_match(message) => Some(PoolErrorKind::Unavailable),
        _ => None,
    }
}

/// errors.mjs:512 `poolClientError`.
pub fn pool_client_error(kind: PoolErrorKind) -> ApiError {
    match kind {
        PoolErrorKind::Overloaded => {
            let mut e = make_error(MakeError {
                error_type: Some(ty::OVERLOADED),
                code: Some(code::POOL_OVERLOADED),
                message: Some(CLIENT_POOL_BUSY_MESSAGE),
                status: Some(POOL_OVERLOADED_STATUS),
                ..Default::default()
            });
            e.retry_after_sec = Some(1);
            e
        }
        PoolErrorKind::RateLimited | PoolErrorKind::FableRateLimited => {
            let mut e = make_error(MakeError {
                error_type: Some(ty::RATE_LIMIT),
                code: Some(code::UPSTREAM_RATE_LIMIT),
                message: Some(if kind == PoolErrorKind::FableRateLimited {
                    CLIENT_POOL_FABLE_RATE_LIMITED_MESSAGE
                } else {
                    CLIENT_POOL_RATE_LIMITED_MESSAGE
                }),
                status: Some(429),
                ..Default::default()
            });
            e.retry_after_sec = Some(1);
            e
        }
        PoolErrorKind::Unavailable => make_error(MakeError {
            error_type: Some(ty::OVERLOADED),
            code: Some(code::POOL_UNAVAILABLE),
            message: Some(CLIENT_POOL_UNAVAILABLE_MESSAGE),
            status: Some(503),
            ..Default::default()
        }),
    }
}

fn str_at<'a>(v: Option<&'a Value>, path: &str) -> Option<&'a str> {
    v.and_then(|v| v.pointer(path))
        .filter(|x| truthy(Some(x)))
        .and_then(Value::as_str)
}

/// errors.mjs:546 `rewritePoolErrorForClient`; `None` keeps `mapped`.
pub fn rewrite_pool_error_for_client(
    mapped: &ApiError,
    original_body: Option<&Value>,
) -> Option<ApiError> {
    let c = str_at(original_body, "/error/code")
        .or_else(|| str_at(Some(&mapped.body), "/error/code"))
        .unwrap_or("");
    let m = str_at(original_body, "/error/message")
        .or_else(|| str_at(Some(&mapped.body), "/error/message"))
        .unwrap_or("");
    pool_error_kind(c, m).map(pool_client_error)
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

static CLIENT_CANCEL_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)client_aborted|request_cancelled|selection_cancelled|context canceled")
});

/// errors.mjs:601 `isClientCancelledCode`.
pub fn is_client_cancelled_code(code_: &str, message: &str) -> bool {
    if matches!(
        js_trim(code_),
        "client_cancelled" | "request_cancelled" | "client_aborted" | "selection_cancelled"
    ) {
        return true;
    }
    CLIENT_CANCEL_TEXT.is_match(&format!("{code_} {message}"))
}

/// errors.mjs:617 `clientCancelledResult`: merges into a JS result object.
pub fn client_cancelled_result(result: Js<'_>, details: Js<'_>) -> Value {
    let mut out = spread(result);
    let committed = truthy(prop(result, "committed"));
    for (k, v) in [
        ("ok", json!(false)),
        ("status", json!(499)),
        ("clientCancelled", json!(true)),
        ("transportError", json!(false)),
        ("terminalState", json!("cancelled")),
        ("finalState", json!("cancelled")),
        ("committed", json!(committed)),
    ] {
        crate::jscompat_local::value::set(&mut out, k, v);
    }
    let mut err = Map::new();
    err.insert("type".into(), json!(ty::TIMEOUT));
    err.insert("code".into(), json!(code::CLIENT_CANCELLED));
    err.insert("message".into(), json!("Client closed the connection"));
    if let Some(d) = plain_object(details).filter(|m| !m.is_empty()) {
        err.insert("details".into(), Value::Object(d.clone()));
    }
    crate::jscompat_local::value::set(&mut out, "body", json!({ "type": "error", "error": err }));
    Value::Object(out)
}

/// errors.mjs:1104 `rewriteClient503To429`; `None` keeps `mapped`.
pub fn rewrite_client_503_to_429(mapped: &ApiError, panel_diagnostics: bool) -> Option<ApiError> {
    if panel_diagnostics || mapped.status != 503 {
        return None;
    }
    let code_ = str_at(Some(&mapped.body), "/error/code").unwrap_or(code::UPSTREAM_OVERLOADED);
    let retry = mapped.retry_after_sec.filter(|r| *r > 0).unwrap_or(1) as f64;
    Some(make_client_overload_429(
        mapped.request_id(),
        retry,
        Some(code_),
        None,
    ))
}

static CRAG_LICENSE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^license_(required|expired|not_yet_valid|invalid|binding_mismatch|unconfigured|crag_host_over_quota|crag_host_usage_unverified|crag_kvm_sync_failed|crag_slot_sync_failed)$",
    )
});
static CRAG_LICENSE_INVALID_MESSAGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)the license or encrypted package is invalid"));

/// errors.mjs:165 `extractCragLicenseCode`.
pub fn extract_crag_license_code(body: Js<'_>) -> Option<String> {
    if !matches!(body, Some(Value::Object(_) | Value::Array(_))) {
        return None;
    }
    let err = prop(body, "error").filter(|v| matches!(v, Value::Object(_) | Value::Array(_)));
    for candidate in [prop(err, "code"), prop(err, "type"), prop(body, "code")] {
        if let Some(c) = as_str(candidate) {
            let t = js_trim(c);
            if CRAG_LICENSE_CODE.is_match(t) {
                return Some(t.to_owned());
            }
        }
    }
    let pick = |v: Js<'_>| as_str(v).filter(|s| !s.is_empty()).map(str::to_owned);
    let msg = pick(prop(err, "message"))
        .or_else(|| pick(prop(body, "error")))
        .or_else(|| pick(prop(body, "message")))
        .or_else(|| pick(prop(body, "raw")))
        .unwrap_or_default();
    CRAG_LICENSE_INVALID_MESSAGE
        .is_match(&msg)
        .then(|| "license_invalid".to_owned())
}

/// errors.mjs:1117 `sanitizeClientLicenseInvalidError`; `None` keeps `mapped`.
pub fn sanitize_client_license_invalid_error(
    mapped: &ApiError,
    panel_diagnostics: bool,
    original_body: Js<'_>,
    retry_after_default: f64,
) -> Option<ApiError> {
    if panel_diagnostics {
        return None;
    }
    let c = extract_crag_license_code(Some(&mapped.body))
        .or_else(|| extract_crag_license_code(original_body));
    if c.as_deref() != Some("license_invalid") {
        return None;
    }
    let mapped_retry = mapped.retry_after_sec.unwrap_or(0) as f64;
    let fallback = if retry_after_default != 0.0 && !retry_after_default.is_nan() {
        retry_after_default
    } else {
        5.0
    };
    let retry = 5f64.max(if mapped_retry != 0.0 {
        mapped_retry
    } else {
        fallback
    });
    Some(make_client_overload_429(
        mapped.request_id(),
        retry,
        Some(code::UPSTREAM_OVERLOADED),
        None,
    ))
}

/// errors.mjs:191 `resolveLicenseInvalidRetryDelayMs`.
pub fn resolve_license_invalid_retry_delay_ms(explicit: Js<'_>, routing: Js<'_>) -> f64 {
    let raw = match explicit {
        Some(v) if !v.is_null() => Some(v),
        _ => prop(prop(routing, "inference"), "license_invalid_retry_delay_ms"),
    };
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return CRAG_LICENSE_INVALID_RETRY_DELAY_MS;
    };
    if raw.as_str() == Some("") {
        return CRAG_LICENSE_INVALID_RETRY_DELAY_MS;
    }
    let n = to_number(Some(raw));
    if !n.is_finite() || n < 0.0 {
        return CRAG_LICENSE_INVALID_RETRY_DELAY_MS;
    }
    30_000f64.min(math_round(n))
}

static WRAP_CONNECTION: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)provider error:[^\n\r\u{2028}\u{2029}]*connection error"));
static USAGE_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)usage policy|legal/aup|unable to respond to this request|violate our usage|content_filter_refusal",
    )
});
static THIRD_PARTY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)third[-\s]?party apps now draw from|no third[-\s]?party apps(?:\s+are)?\s+allowed")
});
static IMAGE_DIMENSIONS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)image dimensions? exceed max allowed size"));

pub fn is_wrap_connection_error(message: &str) -> bool {
    WRAP_CONNECTION.is_match(message)
}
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
pub fn is_image_dimensions_too_large_message(message: &str) -> bool {
    IMAGE_DIMENSIONS.is_match(message)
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
