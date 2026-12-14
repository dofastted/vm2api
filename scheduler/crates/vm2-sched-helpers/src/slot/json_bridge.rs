//! Lossless conversion between this crate's [`JsValue`] (JS semantics: every
//! number is an f64, objects enumerate integer-like keys first) and
//! `serde_json::Value` (with `preserve_order`), the currency of vm2-oauth.
//!
//! "Lossless" in the JS sense: `from_serde(&to_serde(v)) == v` for every
//! value (NaN/±Infinity aside, which JSON cannot hold) —
//! * a number that is an integer within ±2^53 (and `-0`, which
//!   `JSON.stringify` prints as `0`) becomes an `i64`, so serde prints it the
//!   way JS does (`1`, not `1.0`; same rule as vm2-oauth's `js::num`); any
//!   other finite number stays an `f64` (serde's digits for those can differ
//!   from ECMAScript's, e.g. `1e21` vs `1e+21` — byte-exact files are printed
//!   with [`crate::slot::jscompat_local::json`] after converting back);
//!   `NaN`/`±Infinity` become `null` (what `JSON.stringify` writes);
//! * object keys keep the [`JsObject`] enumeration order; coming back, a
//!   serde map whose integer-like keys are not first is re-ordered the way a
//!   JS engine enumerates it (which is what Node would have seen).

use serde_json::{Map, Number, Value};

use crate::slot::jscompat_local::json::{JsObject, JsValue};

const MAX_SAFE: f64 = 9_007_199_254_740_992.0; // 2^53

fn number(n: f64) -> Value {
    if !n.is_finite() {
        return Value::Null;
    }
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE {
        return Value::Number(Number::from(n as i64));
    }
    Number::from_f64(n)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// [`JsValue`] → `serde_json::Value`.
pub fn to_serde(v: &JsValue) -> Value {
    match v {
        JsValue::Null => Value::Null,
        JsValue::Bool(b) => Value::Bool(*b),
        JsValue::Number(n) => number(*n),
        JsValue::String(s) => Value::String(s.clone()),
        JsValue::Array(a) => Value::Array(a.iter().map(to_serde).collect()),
        JsValue::Object(o) => Value::Object(obj_to_serde(o)),
    }
}

/// [`JsObject`] → serde map (same key order).
pub fn obj_to_serde(o: &JsObject) -> Map<String, Value> {
    let mut m = Map::with_capacity(o.len());
    for (k, v) in o.iter() {
        m.insert(k.to_string(), to_serde(v));
    }
    m
}

/// `serde_json::Value` → [`JsValue`].
pub fn from_serde(v: &Value) -> JsValue {
    match v {
        Value::Null => JsValue::Null,
        Value::Bool(b) => JsValue::Bool(*b),
        Value::Number(n) => JsValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => JsValue::String(s.clone()),
        Value::Array(a) => JsValue::Array(a.iter().map(from_serde).collect()),
        Value::Object(m) => JsValue::Object(obj_from_serde(m)),
    }
}

/// serde map → [`JsObject`].
pub fn obj_from_serde(m: &Map<String, Value>) -> JsObject {
    let mut o = JsObject::new();
    for (k, v) in m {
        o.set(k.as_str(), from_serde(v));
    }
    o
}

/// `from_serde` for a value that must be an object (`None` otherwise).
pub fn object_from_serde(v: &Value) -> Option<JsObject> {
    v.as_object().map(obj_from_serde)
}
