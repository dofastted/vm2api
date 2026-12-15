//! serde_json ↔ vm2-slot's `JsValue` (records and routing are JS-shaped in vm2-slot).

use serde_json::Value;
use vm2_slot::jscompat_local::json::{self as jsjson, JsValue};

pub fn to_js(v: &Value) -> JsValue {
    jsjson::parse(&v.to_string()).unwrap_or(JsValue::Null)
}

pub fn to_serde(v: &JsValue) -> Value {
    serde_json::from_str(&jsjson::stringify(v)).unwrap_or(Value::Null)
}
