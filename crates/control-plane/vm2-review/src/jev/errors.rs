//! The client-facing error bodies of a JEV decision that could not be made (intercept-gate.mjs:
//! `policyBlockError` jev-intercept.mjs:1055, the unavailable branch :765-776, `unavailablePrimary`
//! :962, `withJudgeRetry`'s 529 :935-958, the review-incomplete 400 :742-760). Built as JS values
//! (`{ error: { type, code, message, … } }` in `makeError`'s key order, core/errors.mjs:562) so the
//! bytes equal Node's.

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, collapse_space, slice_head, trim, w};

use super::config::POLICY_BLOCK_MESSAGE;

pub const JUDGE_BUSY_MESSAGE: &str = "内容审核繁忙，请稍后重试";
pub const REVIEW_INCOMPLETE_MESSAGE: &str = "请求未完成内容审核：工具证据或相关上下文不完整。未出站，不计违规；原样重试无法完成，请拆分任务并保留完整相关上下文。";

/// `{ status, body }` plus the gate's `errorMessage`.
#[derive(Clone, Debug, PartialEq)]
pub struct GateError {
    pub status: u16,
    pub body: Value,
    pub error_message: JsString,
}

impl GateError {
    /// `error.body.error`.
    fn inner(&self) -> Option<&Object> {
        self.body.get("error").and_then(Value::as_object)
    }

    pub fn message(&self) -> JsString {
        self.inner()
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(<[u16]>::to_vec)
            .unwrap_or_default()
    }

    /// `error.body.error.details.detail` as `String(… || '')`.
    pub fn details_detail(&self) -> JsString {
        match self
            .inner()
            .and_then(|e| e.get("details"))
            .and_then(|d| d.get("detail"))
        {
            Some(v) if v.truthy() => vm2_jscompat::json::to_js_string(v),
            _ => Vec::new(),
        }
    }

    /// `{ status, body }` as Node's error object.
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("status", Value::Number(f64::from(self.status)));
        o.set("body", self.body.clone());
        Value::Object(o)
    }
}

/// core/errors.mjs `makeError` (no `param`).
fn make_error(
    error_type: &str,
    code: &str,
    message: JsString,
    details: Option<Object>,
    status: u16,
    request_id: Option<&[u16]>,
) -> (u16, Value) {
    let mut error = Object::new();
    error.set("type", Value::str(error_type));
    error.set("code", Value::str(code));
    error.set(
        "message",
        Value::String(if message.is_empty() { w(code) } else { message }),
    );
    if let Some(d) = details.filter(|d| !d.is_empty()) {
        error.set("details", Value::Object(d));
    }
    if let Some(id) = request_id.filter(|r| !r.is_empty()) {
        error.set("request_id", Value::String(id.to_vec()));
    }
    let mut body = Object::new();
    body.set("error", Value::Object(error));
    (status, Value::Object(body))
}

/// jev-intercept.mjs:1055 `policyBlockError(requestId)` (403 `policy_blocked`).
pub fn policy_block_error(request_id: Option<&[u16]>) -> GateError {
    let (status, body) = make_error(
        "permission_error",
        "policy_blocked",
        w(POLICY_BLOCK_MESSAGE),
        None,
        403,
        request_id,
    );
    GateError {
        status,
        body,
        error_message: w(POLICY_BLOCK_MESSAGE),
    }
}

/// `String(verdict.detail || '').replace(/\s+/g, ' ').trim().slice(0, 120)`.
pub fn clean_detail(detail: Option<&Value>) -> JsString {
    let raw = match detail {
        Some(v) if v.truthy() => vm2_jscompat::json::to_js_string(v),
        _ => Vec::new(),
    };
    slice_head(trim(&collapse_space(&raw)), 120).to_vec()
}

/// The gate's block for an unavailable JEV verdict (intercept-gate.mjs:765-776): a 403 whose
/// message says the decision model was unavailable and nothing was banned; `details.reason` is
/// `unavailable` (+ `detail`). `detail` is the verdict's raw `detail`.
pub fn unavailable_block_error(request_id: Option<&[u16]>, detail: Option<&Value>) -> GateError {
    let mut e = policy_block_error(request_id);
    let detail = clean_detail(detail);
    let mut message = w(POLICY_BLOCK_MESSAGE);
    if detail.is_empty() {
        message.extend(w(": 决策模型不可用。本次请求已拦截，未封禁设备"));
    } else {
        message.extend(w(": 决策模型不可用（"));
        message.extend_from_slice(&detail);
        message.extend(w("）。本次请求已拦截，未封禁设备"));
    }
    let mut details = Object::new();
    details.set("reason", Value::str("unavailable"));
    if !detail.is_empty() {
        details.set("detail", Value::String(detail));
    }
    if let Value::Object(body) = &mut e.body {
        if let Some(Value::Object(err)) = body.get_mut("error") {
            err.set("message", Value::String(message.clone()));
            err.set("details", Value::Object(details));
        }
    }
    e.error_message = message;
    e
}

/// intercept-gate.mjs:962 `unavailablePrimary(requestId)`: the plain 403.
pub fn unavailable_primary(request_id: Option<&[u16]>) -> GateError {
    policy_block_error(request_id)
}

/// `withJudgeRetry`'s final answer after the retries (intercept-gate.mjs:944-957): a retryable 529
/// `policy_judge_busy` carrying the last unavailable block's detail.
pub fn judge_busy_error(request_id: Option<&[u16]>, last: &GateError) -> GateError {
    let detail = last.details_detail();
    let mut message = w(JUDGE_BUSY_MESSAGE);
    if !detail.is_empty() {
        message.extend(w("（"));
        message.extend_from_slice(&detail);
        message.extend(w("）"));
    }
    let mut details = Object::new();
    details.set("retryable", Value::Bool(true));
    details.set("reason", Value::str("unavailable"));
    if !detail.is_empty() {
        details.set("detail", Value::String(detail));
    }
    let (status, body) = make_error(
        "overloaded_error",
        "policy_judge_busy",
        message,
        Some(details),
        529,
        request_id,
    );
    // `${JUDGE_BUSY_MESSAGE}: ${last.errorMessage || last.error?.body?.error?.message || ''}`.replace(/: $/, '')
    let inner = if !last.error_message.is_empty() {
        last.error_message.clone()
    } else {
        last.message()
    };
    let mut error_message = w(JUDGE_BUSY_MESSAGE);
    error_message.extend(w(": "));
    error_message.extend(inner);
    if error_message.ends_with(&w(": ")) {
        error_message.truncate(error_message.len() - 2);
    }
    GateError {
        status,
        body,
        error_message,
    }
}

/// The review-incomplete 400 (intercept-gate.mjs:742-760); `deferred_tool_review` picks the
/// `tool_evidence_incomplete` keyword over `context_incomplete`.
pub fn review_incomplete_error(
    request_id: Option<&[u16]>,
    deferred_tool_review: bool,
) -> GateError {
    let keyword = if deferred_tool_review {
        "tool_evidence_incomplete"
    } else {
        "context_incomplete"
    };
    let mut details = Object::new();
    details.set("reason", Value::str("review_incomplete"));
    details.set("patterns", Value::Array(vec![Value::str(keyword)]));
    details.set("retryable", Value::Bool(false));
    let (status, body) = make_error(
        "invalid_request_error",
        "policy_review_incomplete",
        w(REVIEW_INCOMPLETE_MESSAGE),
        Some(details),
        400,
        request_id,
    );
    GateError {
        status,
        body,
        error_message: w(REVIEW_INCOMPLETE_MESSAGE),
    }
}
