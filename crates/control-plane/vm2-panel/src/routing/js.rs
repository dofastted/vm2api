//! Small JavaScript idioms over `serde_json::Value` (preserve_order maps = JS insertion order) used
//! by the routing / notify config ports. `Option<&Value>` is a property read (`None` = undefined).

use serde_json::{Map, Value};
pub use vm2_core::jscompat_local::json::num;
pub use vm2_core::jscompat_local::utf16_len;
pub use vm2_core::jscompat_local::value::{
    Js, is_nullish, is_true, not_false, plain_object, prop, set, spread, to_js_string,
    to_js_string_or_empty, to_number, truthy,
};

pub type Obj = Map<String, Value>;

/// `v && typeof v === 'object'` (arrays included).
pub fn is_objlike(v: Js<'_>) -> bool {
    matches!(v, Some(Value::Object(_) | Value::Array(_)))
}

/// `v && typeof v === 'object' ? v : {}` as a property source.
pub fn src(v: Js<'_>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// `m?.[k]`.
pub fn get<'a>(m: Option<&'a Map<String, Value>>, k: &str) -> Js<'a> {
    m.and_then(|m| m.get(k))
}

/// `Object.hasOwn(m, k)`.
pub fn has(m: Option<&Map<String, Value>>, k: &str) -> bool {
    m.is_some_and(|m| m.contains_key(k))
}

pub fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}

/// `.slice(0, n)` on UTF-16 units.
pub fn slice16(v: &str, n: usize) -> String {
    vm2_core::jscompat_local::utf16_prefix(v, n).to_owned()
}

pub fn trim(v: &str) -> &str {
    vm2_core::jscompat_local::js_trim(v)
}

/// `String(v ?? fallback)`.
pub fn str_or(v: Js<'_>, fallback: &str) -> String {
    if is_nullish(v) {
        fallback.to_owned()
    } else {
        to_js_string(v)
    }
}

/// `String(v || fallback)`.
pub fn str_truthy_or(v: Js<'_>, fallback: &str) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        fallback.to_owned()
    }
}

/// JS `toLowerCase` (Unicode-aware, same as Rust for the inputs these configs hold).
pub fn lower(v: &str) -> String {
    vm2_core::jscompat_local::string::js_lower(v)
}

/// `Math.round(x)`.
pub fn round(x: f64) -> f64 {
    vm2_core::jscompat_local::math_round(x)
}

/// `typeof v === 'number' && Number.isInteger(v)`.
pub fn int_of(v: Js<'_>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite() && x.trunc() == *x),
        _ => None,
    }
}

/// `typeof v === 'boolean'`.
pub fn is_bool(v: Js<'_>) -> bool {
    matches!(v, Some(Value::Bool(_)))
}

/// The common `asBool(value, fallback)` (health / usage / warmup / notify).
pub fn as_bool(v: Js<'_>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        other => match lower(trim(&to_js_string(other))).as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
    }
}

/// `clampInt` of health-probe / usage-probe / zombie guard: non-finite or `<= 0` → fallback.
pub fn clamp_pos_int(v: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    max.min(min.max(round(n)))
}

/// `Object.keys(m)` (JS order).
pub fn keys(m: &Map<String, Value>) -> Vec<String> {
    vm2_core::jscompat_local::value::keys(m)
}

/// `[...new Set(list)]` of strings.
pub fn uniq(list: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in list {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

/// `{ ...a, ...b }`.
pub fn merge2(a: Js<'_>, b: Js<'_>) -> Obj {
    let mut out = spread(a);
    for (k, v) in spread(b) {
        set(&mut out, &k, v);
    }
    out
}

/// `/^[A-Za-z0-9_-]+$/.test(id) && !isReservedVmId(id)` (vm-file.mjs:32).
pub fn is_valid_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && {
            let l = id.to_ascii_lowercase();
            !["active", "create", "create-options", "import", "package"].contains(&l.as_str())
                && !l.ends_with("-chat")
        }
}

/// JSON text of `v` as JS would print it in a template (`${v}`).
pub fn tpl(v: Js<'_>) -> String {
    to_js_string(v)
}
