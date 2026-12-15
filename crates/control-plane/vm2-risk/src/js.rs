//! Small JavaScript idioms over [`vm2_jscompat::json::Value`] used by the ports in this crate
//! (`a?.b`, `a ?? b`, `String(a || '')`, `[...].filter(Boolean).join('\n')`, object literals).

use vm2_jscompat::json::{Object, Value, to_js_string, to_number};
use vm2_jscompat::string::{JsString, eq_str, lossy, w};

/// `v?.[key]` (`undefined` = `None`; JSON `null` stays `Some(Null)`).
pub fn get<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v?.get(key)
}

/// `v?.a?.b?...`.
pub fn path<'a>(v: Option<&'a Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(v?, |cur, k| cur.get(k))
}

/// `a ?? b` over optional values (`undefined` and `null` both fall through).
pub fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if !v.is_nullish() => Some(v),
        _ => b,
    }
}

/// JS truthiness of an optional value (`undefined` is falsy).
pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(Value::truthy)
}

/// `a || b`.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) { a } else { b }
}

/// `v === "literal"`.
pub fn is_str(v: Option<&Value>, literal: &str) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| eq_str(s, literal))
}

/// `v === true`.
pub fn is_true(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

/// `v === false`.
pub fn is_false(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(false)))
}

/// `String(v)` (`undefined` → `"undefined"`).
pub fn string(v: Option<&Value>) -> JsString {
    match v {
        None => w("undefined"),
        Some(v) => to_js_string(v),
    }
}

/// `String(v || '')`.
pub fn string_or_empty(v: Option<&Value>) -> JsString {
    if truthy(v) { string(v) } else { Vec::new() }
}

/// `Number(v)` (`undefined` → NaN).
pub fn number(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, to_number)
}

/// `[a, b, …].filter(Boolean).join(sep)` (array elements stringify like `Array#join`).
pub fn join_truthy(parts: &[Option<&Value>], sep: &str) -> JsString {
    let sep = w(sep);
    let mut out = JsString::new();
    let mut first = true;
    for p in parts.iter().filter(|p| truthy(**p)) {
        if !first {
            out.extend_from_slice(&sep);
        }
        first = false;
        out.extend(join_element(p.unwrap_or(&Value::Null)));
    }
    out
}

/// One `Array#join` element: `null` / `undefined` become `""`.
fn join_element(v: &Value) -> JsString {
    match v {
        Value::Null => Vec::new(),
        other => to_js_string(other),
    }
}

/// `typeof v === 'string'`.
pub fn as_str(v: Option<&Value>) -> Option<&[u16]> {
    v.and_then(Value::as_str)
}

/// Rust `String` of a JS string (lone surrogates become U+FFFD, as Node's UTF-8 encoder does).
pub fn rs(s: &[u16]) -> String {
    lossy(s)
}

/// Builder for object literals in JS property order.
#[derive(Default)]
pub struct Obj(pub Object);

impl Obj {
    pub fn new() -> Self {
        Self(Object::new())
    }
    pub fn set(mut self, key: &str, v: Value) -> Self {
        self.0.set(key, v);
        self
    }
    pub fn set_if(self, cond: bool, key: &str, v: impl FnOnce() -> Value) -> Self {
        if cond { self.set(key, v()) } else { self }
    }
    pub fn str(self, key: &str, s: &str) -> Self {
        self.set(key, Value::str(s))
    }
    pub fn opt_str(self, key: &str, s: Option<&str>) -> Self {
        self.set(key, s.map_or(Value::Null, Value::str))
    }
    pub fn bool(self, key: &str, b: bool) -> Self {
        self.set(key, Value::Bool(b))
    }
    pub fn num(self, key: &str, n: f64) -> Self {
        self.set(key, Value::Number(n))
    }
    pub fn done(self) -> Value {
        Value::Object(self.0)
    }
}

/// `{ ...a, ...b }` (later keys overwrite in place, new keys append).
pub fn spread(parts: &[&Value]) -> Object {
    let mut out = Object::new();
    for p in parts {
        if let Value::Object(o) = p {
            for (k, v) in o.iter() {
                out.set_units(k.clone(), v.clone());
            }
        }
    }
    out
}

/// `Value::String` from a Rust string.
pub fn vs(s: &str) -> Value {
    Value::str(s)
}

/// `Value::String` from UTF-16.
pub fn vu(s: JsString) -> Value {
    Value::String(s)
}

/// Optional string or `null`.
pub fn vs_opt(s: Option<&str>) -> Value {
    s.map_or(Value::Null, Value::str)
}
