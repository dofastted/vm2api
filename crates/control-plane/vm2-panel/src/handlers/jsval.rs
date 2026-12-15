//! JavaScript value semantics the P3 handlers need on parsed JSON bodies (`Number(v)`,
//! `Math.round`, `Number.isInteger`, `String#localeCompare`, `URLSearchParams#get`).

use crate::jscompat_local::js_string;
use serde_json::Value;
use std::cmp::Ordering;

/// `Number(v)` for a JSON value (`undefined` -> NaN).
pub fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => crate::config::js_number(s),
        Some(a @ Value::Array(_)) => crate::config::js_number(&js_string(Some(a))),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Math.round(x)` (ties toward +Infinity).
pub fn math_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `Number.isInteger(v)`: only JSON numbers qualify.
pub fn is_integer(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    let f = n.as_f64()?;
    (f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15).then_some(f as i64)
}

/// `v == null` (undefined or null).
pub fn is_nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `String(v ?? '')`.
pub fn string_or_empty(v: Option<&Value>) -> String {
    if is_nullish(v) {
        String::new()
    } else {
        js_string(v)
    }
}

/// `String(v || '')`.
pub fn string_or_empty_falsy(v: Option<&Value>) -> String {
    if crate::jscompat_local::truthy(v) {
        js_string(v)
    } else {
        String::new()
    }
}

/// JS `String#length` (UTF-16 code units).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `toLowerCase()` (full Unicode lowercase mapping).
pub fn js_lower(s: &str) -> String {
    s.to_lowercase()
}

/// `new URLSearchParams(search).get(name)`.
pub fn search_param(search: &str, name: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// Primary weight of an ASCII character in the ICU root collation (CLDR, non-ignorable):
/// whitespace < punctuation < symbols < currency < digits < letters (case-folded).
fn ascii_primary(c: u8) -> u32 {
    const ORDER: &[u8] = b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789";
    if let Some(i) = ORDER.iter().position(|&o| o == c) {
        return i as u32 + 1;
    }
    if c.is_ascii_alphabetic() {
        return 100 + u32::from(c.to_ascii_lowercase() - b'a');
    }
    // Control characters are completely ignorable in ICU.
    0
}

/// `a.localeCompare(b)` with Node's default ICU root collation, exact for ASCII (golden-tested
/// against Node). Non-ASCII characters sort after ASCII by code point (DIFFERENCES.md).
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    fn primary(s: &str) -> Vec<u32> {
        s.chars()
            .filter_map(|c| {
                let w = if c.is_ascii() {
                    ascii_primary(c as u8)
                } else {
                    1_000 + c as u32
                };
                (w != 0).then_some(w)
            })
            .collect()
    }
    fn tertiary(s: &str) -> Vec<u8> {
        s.chars()
            .filter(|c| !c.is_ascii() || ascii_primary(*c as u8) != 0)
            .map(|c| u8::from(c.is_uppercase()))
            .collect()
    }
    primary(a)
        .cmp(&primary(b))
        .then_with(|| tertiary(a).cmp(&tertiary(b)))
}

/// Default `Array#sort()` comparison (UTF-16 code units).
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}
