//! Safe integers (±2^53, -0 -> 0) map to `i64` so serde omits `.0`; NaN/Inf become `null`.
//! Byte-exact output must convert back to `JsValue` because serde float formatting differs.

use serde_json::{Map, Number, Value};

use crate::jscompat_local::json::{JsObject, JsValue};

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

pub fn obj_to_serde(o: &JsObject) -> Map<String, Value> {
    let mut m = Map::with_capacity(o.len());
    for (k, v) in o.iter() {
        m.insert(k.to_string(), to_serde(v));
    }
    m
}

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

pub fn obj_from_serde(m: &Map<String, Value>) -> JsObject {
    let mut o = JsObject::new();
    for (k, v) in m {
        o.set(k.as_str(), from_serde(v));
    }
    o
}

pub fn object_from_serde(v: &Value) -> Option<JsObject> {
    v.as_object().map(obj_from_serde)
}
