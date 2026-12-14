//! The JS operators `buildConfigSnapshot` uses, over `serde_json::Value` (`None` = `undefined`).
//! Number semantics are `Number(v)` (vm2-core jscompat); integral results are emitted as JSON
//! integers the way `JSON.stringify` prints them.

use serde_json::{Map, Value};
pub use vm2_core::jscompat_local::value::{
    Js, as_num, as_str, is_nullish, is_true, not_false, prop, to_js_string, to_number, truthy,
};
use vm2_core::jscompat_local::{json::num, math_round, string::js_trim};

/// A JS number as JSON (`5`, not `5.0`).
pub fn n(x: f64) -> Value {
    num(x)
}

/// `a?.b?.c` over plain objects.
pub fn path<'a>(v: Js<'a>, keys: &[&str]) -> Js<'a> {
    keys.iter().try_fold(v, |acc, k| prop(acc, k).map(Some))?
}

/// `a ?? b` (`undefined` / `null` skip).
pub fn nullish<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if is_nullish(a) { b } else { a }
}

/// First non-nullish of a chain (`a ?? b ?? c`); the last value when all are nullish.
pub fn coalesce<'a>(chain: &[Js<'a>]) -> Js<'a> {
    let mut last = None;
    for v in chain {
        if !is_nullish(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

/// `a || b`.
pub fn or<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if truthy(a) { a } else { b }
}

/// `String(v ?? '').trim()` / `String(v || '').trim()` share this when `v` is nullish or a string.
pub fn trim_str(v: Js<'_>) -> String {
    if is_nullish(v) {
        return String::new();
    }
    js_trim(&to_js_string(v)).to_owned()
}

/// `String(v || '').trim()`.
pub fn trim_or_empty(v: Js<'_>) -> String {
    if truthy(v) {
        js_trim(&to_js_string(v)).to_owned()
    } else {
        String::new()
    }
}

/// `String(v || '').trim().toLowerCase()` (JS lower-casing of ASCII and BMP letters).
pub fn lower_trim(v: Js<'_>) -> String {
    trim_or_empty(v).to_lowercase()
}

/// `clampInt(val, min, max, fallback)` (scheduler-runtime.mjs:628).
pub fn clamp_int(val: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return fallback;
    }
    let x = to_number(val);
    if !x.is_finite() {
        return fallback;
    }
    max.min(min.max(math_round(x)))
}

/// `optionalPositiveInt(val)` (scheduler-runtime.mjs:635).
pub fn optional_positive_int(val: Js<'_>) -> Option<f64> {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(val);
    (x.is_finite() && x > 0.0).then(|| math_round(x))
}

/// `positiveIntOrNull(value)` (scheduler-runtime.mjs:1407, `Math.trunc`).
pub fn positive_int_or_null(val: Js<'_>) -> Option<f64> {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(val);
    (x.is_finite() && x > 0.0).then(|| x.trunc())
}

/// `Number.isInteger(Number(v))`.
pub fn is_integer_number(v: Js<'_>) -> bool {
    let x = to_number(v);
    x.is_finite() && x.fract() == 0.0
}

/// `Number.isFinite(Number(v))`.
pub fn is_finite_number(v: Js<'_>) -> bool {
    to_number(v).is_finite()
}

/// `v != null ? JSON : null`.
pub fn opt_num(v: Option<f64>) -> Value {
    v.map(n).unwrap_or(Value::Null)
}

/// `{ ...a }` of a plain object (anything else spreads to nothing).
pub fn spread(v: Js<'_>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

/// `typeof v === 'object' && v` (arrays included) as the object, else `None`.
pub fn object_of(v: Js<'_>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}
