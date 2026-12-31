use crate::jscompat_local::{to_js_string, to_number, truthy};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Distinguishes missing field (`None`) from explicit `null` (`Some(None)`).
pub type Patch<T> = Option<Option<T>>;

pub fn opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => None,
        Some(v) => Some(truthy(&v)),
    })
}

pub fn opt_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => None,
        Some(v) => Some(to_number(&v)),
    })
}

pub fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => None,
        Some(v) => Some(to_js_string(&v)),
    })
}

pub fn patch_value<'de, D: Deserializer<'de>>(d: D) -> Result<Patch<Value>, D::Error> {
    Ok(Some(match Value::deserialize(d)? {
        Value::Null => None,
        v => Some(v),
    }))
}

#[derive(Clone, Copy)]
pub struct Js<'a>(pub &'a serde_json::Map<String, Value>);

impl<'a> Js<'a> {
    pub fn new(m: &'a serde_json::Map<String, Value>) -> Self {
        Js(m)
    }
    pub fn get(&self, k: &str) -> Option<&'a Value> {
        self.0.get(k)
    }
    pub fn defined(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    pub fn nn(&self, k: &str) -> Option<&'a Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    pub fn str_nn(&self, k: &str) -> Option<String> {
        self.nn(k).map(to_js_string)
    }
    pub fn truthy(&self, k: &str) -> bool {
        self.0.get(k).is_some_and(truthy)
    }
    pub fn str_or(&self, k: &str) -> Option<String> {
        self.0.get(k).filter(|v| truthy(v)).map(to_js_string)
    }
    pub fn num(&self, k: &str) -> f64 {
        crate::jscompat_local::to_number_opt(self.0.get(k))
    }
}

pub fn trimmed(v: Option<&str>) -> String {
    crate::jscompat_local::js_trim(v.unwrap_or("")).to_string()
}

pub fn clean_str(v: Option<&str>) -> Option<String> {
    let t = crate::jscompat_local::js_trim(v?);
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

pub fn to_i32(n: f64) -> crate::Result<i32> {
    if n.is_finite() && n == n.trunc() && n >= i32::MIN as f64 && n <= i32::MAX as f64 {
        Ok(n as i32)
    } else {
        Err(crate::StoreError::Invalid(format!(
            "invalid input syntax for type integer: \"{}\"",
            crate::jscompat_local::number_to_string(n)
        )))
    }
}

pub fn to_i64(n: f64) -> crate::Result<i64> {
    if n.is_finite() && n == n.trunc() && n.abs() <= 9.2e18 {
        Ok(n as i64)
    } else {
        Err(crate::StoreError::Invalid(format!(
            "invalid input syntax for type bigint: \"{}\"",
            crate::jscompat_local::number_to_string(n)
        )))
    }
}
