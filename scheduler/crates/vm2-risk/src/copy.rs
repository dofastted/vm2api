//! Error bodies, the persisted-punishment disposition Sub2 mirrors, and the refusal-guard texts.
//!
//! Ports:
//! - core/errors.mjs: `makeError` :562, `policyDisposition` :388, `normalizeWireDisposition`
//!   :414, `withPolicyDisposition` :432, `makeRefusalGuardError` :461, `REFUSAL_GUARD_MESSAGE` :349.
//! - core/refusal-guard.mjs: `refusalBlockSuffix` :879, `refusalGuardError` :942.
//! - protocol/intercept-stats.mjs: `gateVerdict` :86.
//!
//! Fork 1.4.236.1: no ban is permanent, so every timed ban is reported to Sub2 as
//! `action: "cooldown"` with its `expires_at`; Sub2 turns a new `cooldown` into a timed user
//! restriction (a new `device_ban` would be permanent there).

use crate::js::{self, Obj, get, rs, vs};
use gateway_store::vm2_risk_repo::js_compat::{
    iso_from_ms, math_round, number_to_string, parse_date_ms,
};
use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, collapse_space, slice_head, trim, w};

pub const REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. Anthropic's API previously refused this pattern.";
/// `ErrorType.POLICY`.
pub const ERROR_TYPE_POLICY: &str = "policy_blocked";
/// `ErrorType.INVALID_REQUEST`.
pub const ERROR_TYPE_INVALID_REQUEST: &str = "invalid_request_error";
/// `ErrorCode.REFUSAL_GUARD`.
pub const ERROR_CODE_REFUSAL_GUARD: &str = "refusal_guard";

/// `REFUSAL_GUARD_MESSAGES[kind]` (errors.mjs:352).
fn refusal_guard_message(kind: &str) -> String {
    match kind {
        "similar" => format!("{REFUSAL_GUARD_MESSAGE} 当前提示词与曾被拒答的内容相似。"),
        "device" => format!("{REFUSAL_GUARD_MESSAGE} 该设备此前已被封禁。"),
        "session" => format!("{REFUSAL_GUARD_MESSAGE} 这个会话此前被上游拒答。"),
        "upstream" => {
            "Anthropic refused this request under its usage policy. Do not retry this request."
                .to_string()
        }
        _ => REFUSAL_GUARD_MESSAGE.to_string(),
    }
}

const REFUSAL_GUARD_KINDS: &[&str] = &[
    "exact", "similar", "device", "cooldown", "session", "upstream",
];

/// A Node `{ status, body }` error (plus `errorDetails` for refusal-guard errors).
#[derive(Clone, Debug, PartialEq)]
pub struct ErrorResult {
    pub status: u16,
    /// `{ error: { type, code, message, param?, details?, request_id? } }`.
    pub body: Value,
    /// `errorDetails` (refusal-guard errors only: public details plus internal keys).
    pub error_details: Option<Value>,
}

impl ErrorResult {
    /// `body.error`.
    pub fn error(&self) -> Option<&Object> {
        self.body.get("error").and_then(Value::as_object)
    }
    fn error_mut(&mut self) -> Option<&mut Object> {
        match &mut self.body {
            Value::Object(o) => match o.get_mut("error") {
                Some(Value::Object(e)) => Some(e),
                _ => None,
            },
            _ => None,
        }
    }
    /// `body.error.message`.
    pub fn message(&self) -> String {
        self.error()
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(rs)
            .unwrap_or_default()
    }
    /// The Node object (`{status, body[, errorDetails]}`).
    pub fn to_value(&self) -> Value {
        let mut o = Obj::new()
            .num("status", f64::from(self.status))
            .set("body", self.body.clone());
        if let Some(d) = &self.error_details {
            o = o.set("errorDetails", d.clone());
        }
        o.done()
    }
}

/// errors.mjs:562 `makeError({ type, code, message, param, details, status, request_id })`.
pub fn make_error(
    error_type: &str,
    code: &str,
    message: Option<&str>,
    param: Option<&str>,
    details: Option<Object>,
    status: u16,
    request_id: Option<&str>,
) -> ErrorResult {
    let mut error = Object::new();
    error.set("type", vs(error_type));
    error.set("code", vs(code));
    error.set(
        "message",
        vs(message.filter(|m| !m.is_empty()).unwrap_or(code)),
    );
    if let Some(p) = param.filter(|p| !p.is_empty()) {
        error.set("param", vs(p));
    }
    if let Some(d) = details.filter(|d| !d.is_empty()) {
        error.set("details", Value::Object(d));
    }
    if let Some(id) = request_id.filter(|r| !r.is_empty()) {
        error.set("request_id", vs(id));
    }
    ErrorResult {
        status,
        body: Obj::new().set("error", Value::Object(error)).done(),
        error_details: None,
    }
}

// ------------------------------------------------------------------------------ disposition

const DISPOSITION_ACTIONS: &[&str] = &["reject", "cooldown", "device_ban"];
const DISPOSITION_BASES: &[&str] = &["jev", "hard_regex", "upstream"];
const STRIKE_EXEMPTIONS: &[&str] = &[
    "unconfirmed",
    "passed_before",
    "session_title",
    "operator_no_penalty",
];
static STRIKE_FINGERPRINT: Re = Re::new(r"^ask:[0-9a-f]{64}$", "");

/// Arguments of `policyDisposition({...})`. Fields that are not strings / numbers in JS behave as
/// absent, so the typed options cover every input.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DispositionInput {
    pub action: Option<String>,
    pub is_new: bool,
    pub device_id: Option<String>,
    pub expires_at: Option<String>,
    pub source_request_id: Option<String>,
    pub strike_count: Option<f64>,
    pub fingerprint: Option<String>,
    pub basis: Option<String>,
    pub strike_exempt: Option<String>,
}

/// What the gate actually persisted (errors.mjs:388 `policyDisposition`).
#[derive(Clone, Debug, PartialEq)]
pub struct Disposition {
    pub action: &'static str,
    pub new: bool,
    pub device_id: Option<String>,
    pub expires_at: Option<String>,
    pub source_request_id: Option<String>,
    pub strike_count: Option<i64>,
    pub fingerprint: Option<String>,
    pub basis: Option<&'static str>,
    pub strike_exempt: Option<&'static str>,
}

/// `nullableString(value)`.
fn nullable_string(v: Option<&str>) -> Option<String> {
    let units = w(v?);
    let t = trim(&units);
    if t.is_empty() { None } else { Some(rs(t)) }
}

/// `rfc3339OrNull(value)`: `Date.parse` (ISO forms) → `toISOString()`.
fn rfc3339_or_null(v: Option<&str>) -> Option<String> {
    let raw = v?;
    if trim(&w(raw)).is_empty() {
        return None;
    }
    parse_date_ms(raw).map(iso_from_ms)
}

fn pick(set: &[&'static str], v: Option<&str>) -> Option<&'static str> {
    let v = v?;
    set.iter().copied().find(|s| *s == v)
}

/// errors.mjs:388 `policyDisposition(input)`.
pub fn policy_disposition(input: &DispositionInput) -> Disposition {
    let kind = pick(DISPOSITION_ACTIONS, input.action.as_deref()).unwrap_or("reject");
    let strikes = input
        .strike_count
        .filter(|n| {
            n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 && *n >= 0.0
        })
        .map(|n| n as i64);
    let fingerprint = input.fingerprint.clone().filter(|f| {
        let units = w(f);
        STRIKE_FINGERPRINT.test(&units)
    });
    let strike_exempt = if kind == "reject" && strikes.is_none() {
        pick(STRIKE_EXEMPTIONS, input.strike_exempt.as_deref())
    } else {
        None
    };
    Disposition {
        action: kind,
        new: kind != "reject" && input.is_new,
        device_id: nullable_string(input.device_id.as_deref()),
        expires_at: if kind == "cooldown" {
            rfc3339_or_null(input.expires_at.as_deref())
        } else {
            None
        },
        source_request_id: if kind == "device_ban" {
            nullable_string(input.source_request_id.as_deref())
        } else {
            None
        },
        strike_count: strikes,
        fingerprint,
        basis: pick(DISPOSITION_BASES, input.basis.as_deref()),
        strike_exempt,
    }
}

impl Disposition {
    /// The plain `reject` with no device (`policyDisposition()`).
    pub fn reject() -> Disposition {
        policy_disposition(&DispositionInput::default())
    }

    /// The wire object, in Node key order.
    pub fn to_value(&self) -> Value {
        let opt = |s: &Option<String>| s.as_deref().map_or(Value::Null, vs);
        let mut o = Obj::new()
            .str("action", self.action)
            .bool("new", self.new)
            .set("device_id", opt(&self.device_id))
            .set("expires_at", opt(&self.expires_at))
            .set("source_request_id", opt(&self.source_request_id))
            .set(
                "strike_count",
                self.strike_count
                    .map_or(Value::Null, |n| Value::Number(n as f64)),
            );
        if let Some(f) = &self.fingerprint {
            o = o.str("fingerprint", f);
        }
        if let Some(b) = self.basis {
            o = o.str("basis", b);
        }
        if let Some(s) = self.strike_exempt {
            o = o.str("strike_exempt", s);
        }
        o.done()
    }

    /// The input that reproduces this disposition (`normalizeWireDisposition` of its own output).
    pub fn as_input(&self) -> DispositionInput {
        DispositionInput {
            action: Some(self.action.to_string()),
            is_new: self.new,
            device_id: self.device_id.clone(),
            expires_at: self.expires_at.clone(),
            source_request_id: self.source_request_id.clone(),
            strike_count: self.strike_count.map(|n| n as f64),
            fingerprint: self.fingerprint.clone(),
            basis: self.basis.map(str::to_string),
            strike_exempt: self.strike_exempt.map(str::to_string),
        }
    }
}

/// errors.mjs:414 `normalizeWireDisposition(value)` for a JSON value.
pub fn normalize_wire_disposition(value: Option<&Value>) -> Disposition {
    let Some(v @ Value::Object(_)) = value else {
        return Disposition::reject();
    };
    let s = |k: &str| js::as_str(v.get(k)).map(rs);
    policy_disposition(&DispositionInput {
        action: s("action"),
        is_new: js::is_true(v.get("new")),
        device_id: s("device_id"),
        expires_at: s("expires_at"),
        source_request_id: s("source_request_id"),
        strike_count: match v.get("strike_count") {
            Some(Value::Number(n)) => Some(*n),
            _ => None,
        },
        fingerprint: s("fingerprint"),
        basis: s("basis"),
        strike_exempt: s("strike_exempt"),
    })
}

/// errors.mjs:432 `withPolicyDisposition(error, disposition)`: merge into `body.error.details`.
pub fn with_policy_disposition(error: &mut ErrorResult, disposition: &Disposition) {
    let wire = normalize_wire_disposition(Some(&disposition.to_value())).to_value();
    let Some(e) = error.error_mut() else { return };
    let mut details = match e.get("details") {
        Some(Value::Object(d)) => d.clone(),
        _ => Object::new(),
    };
    details.set("disposition", wire);
    e.set("details", Value::Object(details));
}

static REQUEST_UUID: Re = Re::new(r"^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$", "i");

/// errors.mjs:461 `makeRefusalGuardError({ requestId, blockedBy, sourceRequestId, details, message })`.
pub fn make_refusal_guard_error(
    request_id: Option<&str>,
    blocked_by: &str,
    source_request_id: Option<&str>,
    details: &Object,
    message: Option<&str>,
) -> ErrorResult {
    let kind = if REFUSAL_GUARD_KINDS.contains(&blocked_by) {
        blocked_by
    } else {
        "upstream"
    };
    let mut safe = details.clone();
    safe.set("blocked_by", vs(kind));
    safe.set("retryable", Value::Bool(false));
    let mut internal = Object::new();
    let mut internal_keys = vec!["copy_preset", "session_block_scenario"];
    if internal_keys.iter().any(|k| details.has(k)) {
        internal_keys.push("ban_reason");
    }
    for k in internal_keys {
        if let Some(v) = safe.remove(k) {
            internal.set(k, v);
        }
    }
    safe.remove("source_request_id");
    safe.set(
        "disposition",
        normalize_wire_disposition(details.get("disposition")).to_value(),
    );
    let source = source_request_id
        .map(|s| rs(trim(&w(s))))
        .unwrap_or_default();
    if kind == "device" && REQUEST_UUID.test(&w(&source)) {
        safe.set("source_request_id", vs(&source));
    }
    let default_message = refusal_guard_message(kind);
    let mut error = make_error(
        ERROR_TYPE_POLICY,
        ERROR_CODE_REFUSAL_GUARD,
        Some(
            message
                .filter(|m| !m.is_empty())
                .unwrap_or(&default_message),
        ),
        None,
        Some(safe.clone()),
        400,
        request_id,
    );
    let mut all = safe;
    for (k, v) in internal.iter() {
        all.set_units(k.clone(), v.clone());
    }
    error.error_details = Some(Value::Object(all));
    error
}

// ------------------------------------------------------------------------------ refusal guard text

/// A stored-refusal match (`matchStoredRefusal` result, or `{ kind: 'cooldown' }`).
#[derive(Clone, Debug, PartialEq)]
pub struct RefusalMatch {
    /// `device` | `exact` | `similar` | `session` | `cooldown`.
    pub kind: String,
    pub device_id: String,
    pub fingerprint: Option<String>,
    pub score: Option<f64>,
    /// `match.row` as the Node record object (device ban / guard record / session row).
    pub row: Option<Value>,
}

impl RefusalMatch {
    pub fn cooldown() -> Self {
        RefusalMatch {
            kind: "cooldown".into(),
            device_id: String::new(),
            fingerprint: None,
            score: None,
            row: None,
        }
    }
    fn row_field(&self, k: &str) -> Option<&Value> {
        get(self.row.as_ref(), k)
    }
}

struct Suffix {
    message: String,
    standalone: bool,
    details: Option<Object>,
}

/// `String(x || '').replace(/\s+/g, ' ').trim().slice(0, 80)`.
fn ban_text(v: Option<&Value>) -> JsString {
    slice_head(trim(&collapse_space(&js::string_or_empty(v))), 80).to_vec()
}

/// refusal-guard.mjs:879 `refusalBlockSuffix(match)`.
fn refusal_block_suffix(m: &RefusalMatch) -> Option<Suffix> {
    match m.kind.as_str() {
        "device" => {
            let ban = ban_text(m.row_field("reason"));
            let expires_at = m.row_field("expires_at");
            let session = js::is_str(m.row_field("subject_kind"), "session");
            let identity = m.row_field("identity_value");
            let aliased = js::truthy(identity) && identity != m.row_field("device_id");
            if session || js::truthy(expires_at) || aliased {
                let message = if session {
                    "此会话已封禁，请勿继续使用此会话。".to_string()
                } else if js::truthy(expires_at) {
                    format!("此设备已封禁至 {}。", rs(&js::string(expires_at)))
                } else {
                    "此设备已永久封禁。".to_string()
                };
                let mut details = Obj::new()
                    .str("reason", if session { "session" } else { "device" })
                    .set("ban_reason", Value::String(ban));
                if js::truthy(expires_at) {
                    details = details.set("expires_at", expires_at.cloned().unwrap_or(Value::Null));
                }
                let Value::Object(d) = details.done() else {
                    return None;
                };
                return Some(Suffix {
                    message,
                    standalone: true,
                    details: Some(d),
                });
            }
            let message = if ban.is_empty() {
                " 该设备此前已被封禁。".to_string()
            } else {
                format!(" 该设备此前已被封禁（{}）。", rs(&ban))
            };
            let details = if ban.is_empty() {
                Obj::new().str("reason", "device").done()
            } else {
                Obj::new()
                    .str("reason", "device")
                    .set("ban_reason", Value::String(ban))
                    .done()
            };
            Some(Suffix {
                message,
                standalone: false,
                details: details.as_object().cloned(),
            })
        }
        "session" => {
            let reason = js::string_or_empty(m.row_field("reason"));
            if vm2_jscompat::string::starts_with(&reason, &w("jev:")) {
                return Some(Suffix {
                    message: "此会话已封禁，请开启新会话。".into(),
                    standalone: true,
                    details: Obj::new()
                        .str("reason", "session")
                        .set(
                            "ban_reason",
                            Value::String(slice_head(&reason, 80).to_vec()),
                        )
                        .done()
                        .as_object()
                        .cloned(),
                });
            }
            Some(Suffix {
                message: " 这个会话此前被上游拒答，已永久停止转发；请开启新会话。".into(),
                standalone: false,
                details: Obj::new()
                    .str("reason", "session")
                    .done()
                    .as_object()
                    .cloned(),
            })
        }
        "similar" => {
            let score = m.score.unwrap_or(f64::NAN);
            let finite = score.is_finite();
            let message = if finite {
                let pct = math_round(score * 100.0);
                format!(
                    " 当前提示词与曾被拒答的内容相似（相似度 {}%）。",
                    number_to_string(pct)
                )
            } else {
                " 当前提示词与曾被拒答的内容相似。".to_string()
            };
            let details = if finite {
                Obj::new()
                    .str("reason", "similar")
                    .num("score", score)
                    .done()
            } else {
                Obj::new().str("reason", "similar").done()
            };
            Some(Suffix {
                message: message + NEW_SESSION_HINT,
                standalone: false,
                details: details.as_object().cloned(),
            })
        }
        "exact" => Some(Suffix {
            message: format!(" 当前提示词与曾被拒答的内容完全一致。{NEW_SESSION_HINT}"),
            standalone: false,
            details: Obj::new()
                .str("reason", "exact")
                .done()
                .as_object()
                .cloned(),
        }),
        _ => None,
    }
}

const NEW_SESSION_HINT: &str = "请开一个新会话再继续。";

/// refusal-guard.mjs:942 `refusalGuardError(requestId, match)`.
pub fn refusal_guard_error(request_id: Option<&str>, m: &RefusalMatch) -> ErrorResult {
    let extra = refusal_block_suffix(m);
    let message = match &extra {
        Some(s) if s.standalone => s.message.clone(),
        Some(s) => format!("{REFUSAL_GUARD_MESSAGE}{}", s.message),
        None => REFUSAL_GUARD_MESSAGE.to_string(),
    };
    let details = extra.and_then(|s| s.details).unwrap_or_default();
    let source = m
        .row_field("source_request_id")
        .and_then(Value::as_str)
        .map(rs);
    let kind = if m.kind.is_empty() {
        "exact"
    } else {
        m.kind.as_str()
    };
    make_refusal_guard_error(
        request_id,
        kind,
        source.as_deref(),
        &details,
        Some(&message),
    )
}

/// intercept-stats.mjs:86 `gateVerdict({ kind, by, keyword, rule })` (the `intercept` log field).
pub fn gate_verdict(pass: bool, by: &str, keyword: &str, rule: &str) -> String {
    let v = Obj::new()
        .str("kind", if pass { "pass" } else { "block" })
        .set("by", Value::String(slice_head(&w(by), 40).to_vec()))
        .set(
            "keyword",
            Value::String(slice_head(&w(keyword), 40).to_vec()),
        )
        .set("rule", Value::String(slice_head(&w(rule), 120).to_vec()))
        .done();
    rs(&json::stringify(&v))
}
