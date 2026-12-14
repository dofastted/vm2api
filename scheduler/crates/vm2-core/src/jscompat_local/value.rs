//! JS operators over `serde_json::Value`. `Option<&Value>` models a property read: `None` is `undefined`.

use super::json::{array_index, js_keys, num};
use super::number::{number_to_string, string_to_number};
use serde_json::{Map, Value};

pub type Js<'a> = Option<&'a Value>;

/// `obj.key` for plain objects; arrays/strings/primitives have no such own data property here.
pub fn prop<'a>(v: Js<'a>, key: &str) -> Js<'a> {
    match v {
        Some(Value::Object(m)) => m.get(key),
        _ => None,
    }
}

/// `Boolean(v)`.
pub fn truthy(v: Js<'_>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// `v && typeof v === 'object' && !Array.isArray(v)`.
pub fn plain_object<'a>(v: Js<'a>) -> Option<&'a Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// `v && typeof v === 'object'` (arrays included).
pub fn object_like(v: Js<'_>) -> bool {
    matches!(v, Some(Value::Object(_) | Value::Array(_)))
}

/// `v === true`.
pub fn is_true(v: Js<'_>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

/// `v !== false`.
pub fn not_false(v: Js<'_>) -> bool {
    !matches!(v, Some(Value::Bool(false)))
}

/// `v == null`.
pub fn is_nullish(v: Js<'_>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `typeof v === 'string'` → the string.
pub fn as_str<'a>(v: Js<'a>) -> Option<&'a str> {
    match v {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// `typeof v === 'number'` → the number.
pub fn as_num(v: Js<'_>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

/// `v === s` for a string literal.
pub fn eq_str(v: Js<'_>, s: &str) -> bool {
    as_str(v) == Some(s)
}

/// `Number(v)`.
pub fn to_number(v: Js<'_>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => string_to_number(s),
        Some(Value::Array(_)) => string_to_number(&to_js_string(v)),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `String(v)`.
pub fn to_js_string(v: Js<'_>) -> String {
    match v {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|it| match it {
                Value::Null => String::new(),
                other => to_js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// `String(v || '')`.
pub fn to_js_string_or_empty(v: Js<'_>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

/// `{ ...v }` as an object literal source.
pub fn spread(v: Js<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    match v {
        Some(Value::Object(m)) => {
            for k in js_keys(m) {
                if let Some(val) = m.get(k) {
                    out.insert(k.clone(), val.clone());
                }
            }
        }
        Some(Value::Array(items)) => {
            for (i, it) in items.iter().enumerate() {
                out.insert(i.to_string(), it.clone());
            }
        }
        Some(Value::String(s)) => {
            let units: Vec<u16> = s.encode_utf16().collect();
            for (i, u) in units.iter().enumerate() {
                let ch = char::decode_utf16([*u])
                    .next()
                    .and_then(Result::ok)
                    .unwrap_or('\u{FFFD}');
                out.insert(i.to_string(), Value::String(ch.to_string()));
            }
        }
        _ => {}
    }
    out
}

/// `Object.keys(v)` for a plain object, in JS order.
pub fn keys(m: &Map<String, Value>) -> Vec<String> {
    js_keys(m).into_iter().cloned().collect()
}

/// Insert keeping JS semantics: an existing key keeps its position.
pub fn set(m: &mut Map<String, Value>, key: &str, v: Value) {
    if let Some(slot) = m.get_mut(key) {
        *slot = v;
    } else {
        m.insert(key.to_owned(), v);
    }
}

/// `delete m[key]` (order of the remaining keys unchanged).
pub fn delete(m: &mut Map<String, Value>, key: &str) {
    m.shift_remove(key);
}

pub fn number(x: f64) -> Value {
    num(x)
}

pub fn is_index_key(key: &str) -> bool {
    array_index(key).is_some()
}
