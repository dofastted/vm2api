//! Who a strike is counted against.
//!
//! Ports: core/refusal-guard.mjs `refusalAuditIdentity` :975, `inboundRefusalDeviceId` :971,
//! `riskPrincipal` :1033, the length filter of `refusalSessionId` :1048; and
//! identity/identity-rewrite.mjs `parseUserId` :761 (the lenient form the audit identity uses).
//!
//! `refusalSessionId` itself needs the caller-session resolver (`claudeCodeAgentRootSession` /
//! `extractCallerSession`, identity-rewrite.mjs:1049-1072), which belongs to the dataplane's session
//! identity; [`refusal_session_id`] takes its result. In the fork no request-path code calls it
//! (upstream's session ban is replaced by the 400 replay), so nothing here depends on it.

use crate::js::{self, get, rs};
use vm2_jscompat::json::{Value, parse};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, trim};

const DEVICE_ID_MIN: usize = 8;
const DEVICE_ID_MAX: usize = 200;
const SESSION_ID_MIN: usize = 8;
const SESSION_ID_MAX: usize = 200;

static ID_CHARS: Re = Re::new(r"^[\w.:@+/-]+$", "");
static LEGACY_USER_ID: Re = Re::new(r"^user_(.*?)_account_(.*?)_session_(.*)$", "");

/// The fields `parseUserId` returns that the audit identity reads (JS values, `''` when absent).
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedUserId {
    pub device_id: Value,
    /// `machine_id` (only for the object form, `String(v || '').trim()` of the first non-empty).
    pub machine_id: Option<JsString>,
    pub session_id: Value,
}

/// `cleanIdentityValue(value)`: `String(value || '').trim()`.
fn clean_identity_value(v: Option<&Value>) -> JsString {
    trim(&js::string_or_empty(v)).to_vec()
}

/// `raw.a || raw.b || ''`.
fn first_truthy(raw: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .filter_map(|k| raw.get(k))
        .find(|v| v.truthy())
        .cloned()
        .unwrap_or(Value::String(Vec::new()))
}

/// identity-rewrite.mjs:761 `parseUserId(raw)` (device and session fields).
pub fn parse_user_id(raw: Option<&Value>) -> Option<ParsedUserId> {
    let raw = raw.filter(|v| v.truthy())?;
    if raw.is_object_like() {
        let machine = ["machine_id", "machineId", "meachine_id", "meachineId"]
            .iter()
            .map(|k| clean_identity_value(raw.get(k)))
            .find(|v| !v.is_empty());
        return Some(ParsedUserId {
            device_id: first_truthy(raw, &["device_id", "deviceId"]),
            machine_id: machine,
            session_id: first_truthy(raw, &["session_id", "sessionId"]),
        });
    }
    let s = vm2_jscompat::json::to_js_string(raw);
    if let Ok(p) = vm2_jscompat::json::parse_units(&s) {
        if p.is_object_like() {
            return parse_user_id(Some(&p));
        }
    }
    let m = LEGACY_USER_ID.find(&s)?;
    let group = |i: usize| Value::String(m.get(&s, i).map(<[u16]>::to_vec).unwrap_or_default());
    Some(ParsedUserId {
        device_id: group(1),
        machine_id: None,
        session_id: group(3),
    })
}

/// The identity a strike / ban is recorded under.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditIdentity {
    /// `device || machine`.
    pub device_id: String,
    pub machine_id: String,
    pub session_id: String,
    pub principal: String,
}

/// `valid(value, min)`: a trimmed string of `min..=200` units of `[\w.:@+/-]`.
fn valid(v: Option<&Value>, min: usize) -> Option<JsString> {
    let s = trim(v.and_then(Value::as_str)?);
    (s.len() >= min && s.len() <= DEVICE_ID_MAX && ID_CHARS.test(s)).then(|| s.to_vec())
}

fn first(values: &[Option<&Value>], min: usize) -> String {
    values
        .iter()
        .find_map(|v| valid(*v, min))
        .map(|s| rs(&s))
        .unwrap_or_default()
}

/// refusal-guard.mjs:975 `refusalAuditIdentity({ inbound, body, headers, principal })`.
/// `body: None` means the same object as `inbound`; `headers` is the lower-cased header object.
pub fn refusal_audit_identity(
    inbound: &Value,
    body: Option<&Value>,
    headers: Option<&Value>,
    principal: &str,
) -> AuditIdentity {
    let bodies: Vec<&Value> = match body {
        Some(b) if !std::ptr::eq(b, inbound) => vec![inbound, b],
        _ => vec![inbound],
    };
    let decoded: Vec<Option<ParsedUserId>> = bodies
        .iter()
        .map(|src| parse_user_id(js::path(Some(src), &["metadata", "user_id"])))
        .collect();
    let decoded_obj: Vec<Option<Value>> = decoded
        .iter()
        .map(|d| {
            d.as_ref().map(|d| {
                js::Obj::new()
                    .set("device_id", d.device_id.clone())
                    .set_if(d.machine_id.is_some(), "machine_id", || {
                        Value::String(d.machine_id.clone().unwrap_or_default())
                    })
                    .set("session_id", d.session_id.clone())
                    .done()
            })
        })
        .collect();
    // sources = [...decoded, ...bodies.flatMap(s => [s?.metadata, s])]
    let mut sources: Vec<Option<&Value>> = decoded_obj.iter().map(Option::as_ref).collect();
    for b in &bodies {
        sources.push(get(Some(b), "metadata"));
        sources.push(Some(b));
    }
    let h = |k: &str| get(headers, k);

    let mut dev: Vec<Option<&Value>> = decoded_obj
        .iter()
        .map(|d| get(d.as_ref(), "device_id"))
        .collect();
    for s in &sources {
        dev.push(get(*s, "device_id"));
        dev.push(get(*s, "deviceId"));
    }
    dev.push(h("x-kin-device-id"));
    let device = first(&dev, DEVICE_ID_MIN);

    let mut mach: Vec<Option<&Value>> = Vec::new();
    for s in &sources {
        mach.push(get(*s, "machine_id"));
        mach.push(get(*s, "machineId"));
        mach.push(get(*s, "meachine_id"));
    }
    mach.push(h("x-kin-machine-id"));
    mach.push(h("x-machine-id"));
    let machine = first(&mach, DEVICE_ID_MIN);

    let mut sess: Vec<Option<&Value>> = decoded_obj
        .iter()
        .map(|d| get(d.as_ref(), "session_id"))
        .collect();
    for s in &sources {
        sess.push(get(*s, "session_id"));
        sess.push(get(*s, "sessionId"));
        sess.push(get(*s, "session"));
    }
    for k in [
        "x-claude-code-session-id",
        "x-session-id",
        "session-id",
        "session_id",
    ] {
        sess.push(h(k));
    }
    let session_id = first(&sess, 1);

    AuditIdentity {
        device_id: if device.is_empty() {
            machine.clone()
        } else {
            device
        },
        machine_id: machine,
        session_id,
        principal: principal.to_string(),
    }
}

/// refusal-guard.mjs:971 `inboundRefusalDeviceId({ inbound, body, headers })`.
pub fn inbound_refusal_device_id(
    inbound: &Value,
    body: Option<&Value>,
    headers: Option<&Value>,
) -> String {
    refusal_audit_identity(inbound, body, headers, "").device_id
}

/// refusal-guard.mjs:1033 `riskPrincipal(req)` from `apiKeyRecord.user_id`, `panelUserId` and
/// `apiKeyRecord.id`.
pub fn risk_principal(
    key_user_id: Option<&Value>,
    panel_user_id: Option<&Value>,
    key_id: Option<&Value>,
) -> String {
    let user = js::coalesce(key_user_id, panel_user_id);
    if let Some(u) = user.filter(|u| !u.is_nullish() && !js::is_str(Some(u), "")) {
        return format!("user:{}", rs(&vm2_jscompat::json::to_js_string(u)));
    }
    if js::truthy(key_id) {
        return format!("key:{}", rs(&js::string(key_id)));
    }
    "platform".into()
}

/// The length filter of refusal-guard.mjs:1048 `refusalSessionId`: `root` is
/// `claudeCodeAgentRootSession(ctx) || extractCallerSession(ctx)`.
pub fn refusal_session_id(root: &str) -> String {
    let t = rs(trim(&vm2_jscompat::string::w(root)));
    let n = t.encode_utf16().count();
    if !(SESSION_ID_MIN..=SESSION_ID_MAX).contains(&n) {
        String::new()
    } else {
        t
    }
}

/// Parse a JSON text into the JS value model (test and integration helper).
pub fn parse_json(text: &str) -> Option<Value> {
    parse(text).ok()
}
