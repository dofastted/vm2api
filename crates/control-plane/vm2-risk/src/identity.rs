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

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedUserId {
    pub device_id: Value,
    pub machine_id: Option<JsString>,
    pub session_id: Value,
}

fn clean_identity_value(v: Option<&Value>) -> JsString {
    trim(&js::string_or_empty(v)).to_vec()
}

fn first_truthy(raw: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .filter_map(|k| raw.get(k))
        .find(|v| v.truthy())
        .cloned()
        .unwrap_or(Value::String(Vec::new()))
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditIdentity {
    pub device_id: String,
    pub machine_id: String,
    pub session_id: String,
    pub principal: String,
}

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

pub fn inbound_refusal_device_id(
    inbound: &Value,
    body: Option<&Value>,
    headers: Option<&Value>,
) -> String {
    refusal_audit_identity(inbound, body, headers, "").device_id
}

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

pub fn refusal_session_id(root: &str) -> String {
    let t = rs(trim(&vm2_jscompat::string::w(root)));
    let n = t.encode_utf16().count();
    if !(SESSION_ID_MIN..=SESSION_ID_MAX).contains(&n) {
        String::new()
    } else {
        t
    }
}

pub fn parse_json(text: &str) -> Option<Value> {
    parse(text).ok()
}
