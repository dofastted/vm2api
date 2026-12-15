//! JS-style coercing deserializers for repository inputs.
//!
//! Node repositories take plain objects and coerce fields where they use them (`x ? 1 : 0`,
//! `Number(x)`, `String(x)`, `x ?? default`, `x !== undefined ? x : existing`). Panel bodies reach
//! the Rust repositories as JSON, so the input structs coerce the same way while deserializing:
//!
//! - `opt_*`: `undefined`/`null` → `None`, anything else coerced (`??` semantics);
//! - `patch_*`: tri-state for `!== undefined` checks — field missing → `None`, explicit `null` →
//!   `Some(None)`, value → `Some(Some(coerced))` (use with `#[serde(default)]`).

use crate::jscompat_local::{to_js_string, to_number, truthy};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// A field that distinguishes "not given" from "given as null".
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

pub fn opt_value<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => None,
        Some(v) => Some(v),
    })
}

pub fn patch_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Patch<bool>, D::Error> {
    Ok(Some(match Value::deserialize(d)? {
        Value::Null => None,
        v => Some(truthy(&v)),
    }))
}

pub fn patch_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Patch<f64>, D::Error> {
    Ok(Some(match Value::deserialize(d)? {
        Value::Null => None,
        v => Some(to_number(&v)),
    }))
}

pub fn patch_string<'de, D: Deserializer<'de>>(d: D) -> Result<Patch<String>, D::Error> {
    Ok(Some(match Value::deserialize(d)? {
        Value::Null => None,
        v => Some(to_js_string(&v)),
    }))
}

pub fn patch_value<'de, D: Deserializer<'de>>(d: D) -> Result<Patch<Value>, D::Error> {
    Ok(Some(match Value::deserialize(d)? {
        Value::Null => None,
        v => Some(v),
    }))
}

/// Read-only view of a JS object argument (`input.x`, `input.x ?? d`, `input.x !== undefined`).
#[derive(Clone, Copy)]
pub struct Js<'a>(pub &'a serde_json::Map<String, Value>);

impl<'a> Js<'a> {
    pub fn new(m: &'a serde_json::Map<String, Value>) -> Self {
        Js(m)
    }
    /// `input.k` (`None` = undefined).
    pub fn get(&self, k: &str) -> Option<&'a Value> {
        self.0.get(k)
    }
    /// `input.k !== undefined`.
    pub fn defined(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    /// `input.k ?? …`: `None` when missing or null.
    pub fn nn(&self, k: &str) -> Option<&'a Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    /// `input.k ?? input.k2` (first non-nullish).
    pub fn nn2(&self, k: &str, k2: &str) -> Option<&'a Value> {
        self.nn(k).or_else(|| self.nn(k2))
    }
    /// `input.k ?? null` as a string column value (`String(v)` like PG's text cast).
    pub fn str_nn(&self, k: &str) -> Option<String> {
        self.nn(k).map(to_js_string)
    }
    /// `Boolean(input.k)`.
    pub fn truthy(&self, k: &str) -> bool {
        self.0.get(k).is_some_and(truthy)
    }
    /// `input.k || …` as a string (`None` when falsy).
    pub fn str_or(&self, k: &str) -> Option<String> {
        self.0.get(k).filter(|v| truthy(v)).map(to_js_string)
    }
    /// `Number(input.k)` (`undefined` → NaN).
    pub fn num(&self, k: &str) -> f64 {
        crate::jscompat_local::to_number_opt(self.0.get(k))
    }
}

/// `String(x).trim()` on an optional string (`''` when missing), like `String(x || '').trim()`.
pub fn trimmed(v: Option<&str>) -> String {
    crate::jscompat_local::js_trim(v.unwrap_or("")).to_string()
}

/// `cleanStr`: `null` → `None`; trimmed, empty → `None`.
pub fn clean_str(v: Option<&str>) -> Option<String> {
    let t = crate::jscompat_local::js_trim(v?);
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Integer column value from a JS number. PostgreSQL rejects a fractional text value for an
/// integer column with the same message node-postgres surfaces.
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

/// BIGINT column value from a JS number (see [`to_i32`]).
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
