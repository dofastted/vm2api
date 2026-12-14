//! `boundVmIdsOf(proxy)` / `parseBoundVmIds` (proxy-pool bindings), lifted from vm2-slot `exit.rs`.
//! Only the pure parsing half; the bind/unbind operations stay with the slot control plane.

use crate::slot::jscompat_local::json::{self as jsjson, JsObject, JsValue};

pub const MAX_VMS_PER_PROXY: f64 = 5.0;
pub const BIND_LIMIT_MIN: f64 = 1.0;
pub const BIND_LIMIT_MAX: f64 = 32.0;

/// `clampBindLimit(value, fallback)`.
pub fn clamp_bind_limit(value: &JsValue, fallback: f64) -> f64 {
    let n = match value {
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        JsValue::Null => 0.0,
        _ => f64::NAN,
    };
    if !n.is_finite() || n.fract() != 0.0 {
        return fallback;
    }
    n.clamp(BIND_LIMIT_MIN, BIND_LIMIT_MAX)
}

fn normalize_vm_ids(list: &[JsValue]) -> Vec<String> {
    let cap = BIND_LIMIT_MAX as usize;
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let id = crate::slot::kind::trimmed(Some(item));
        if id.is_empty() || out.contains(&id) {
            continue;
        }
        out.push(id);
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// `parseBoundVmIds(value)`: array, `{ids}`, JSON text, comma list or single id.
pub fn parse_bound_vm_ids(value: Option<&JsValue>) -> Vec<String> {
    match value {
        None | Some(JsValue::Null) => Vec::new(),
        Some(JsValue::Array(a)) => normalize_vm_ids(a),
        Some(JsValue::Object(o)) => match o.get("ids") {
            Some(JsValue::Array(a)) => normalize_vm_ids(a),
            _ => parse_text(&JsValue::Object(o.clone()).to_js_string()),
        },
        Some(JsValue::String(s)) if s.is_empty() => Vec::new(),
        Some(v) => parse_text(&v.to_js_string()),
    }
}

fn parse_text(raw: &str) -> Vec<String> {
    let raw = jsjson::js_trim(raw);
    if raw.is_empty() {
        return Vec::new();
    }
    if raw.starts_with('[') {
        return match jsjson::parse(raw) {
            Ok(JsValue::Array(a)) => normalize_vm_ids(&a),
            Ok(JsValue::String(s)) => normalize_vm_ids(&[JsValue::String(s)]),
            _ => Vec::new(),
        };
    }
    if raw.contains(',') {
        let parts: Vec<JsValue> = raw.split(',').map(JsValue::from).collect();
        return normalize_vm_ids(&parts);
    }
    normalize_vm_ids(&[JsValue::from(raw)])
}

/// `boundVmIdsOf(proxy)`.
pub fn bound_vm_ids_of(row: &JsObject) -> Vec<String> {
    match row.get("bound_vm_ids") {
        Some(JsValue::Array(a)) if !a.is_empty() => parse_bound_vm_ids(row.get("bound_vm_ids")),
        _ => parse_bound_vm_ids(row.get("bound_vm_id")),
    }
}
