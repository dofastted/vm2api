//! The few JavaScript semantics these modules depend on: `JSON.stringify` / `JSON.parse` on
//! `serde_json` values (insertion-ordered maps), `Number.isSafeInteger`, the regex character
//! classes used in content-type checks, and base64url as `Buffer` does it.

use base64::Engine;
use serde_json::{Map, Value};

pub const MAX_SAFE: i64 = 9_007_199_254_740_991;

/// `JSON.stringify(value)` (compact).
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v);
    out
}

fn write_value(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_to_string(n)),
        Value::String(s) => write_string(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, x);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, k);
                out.push(':');
                write_value(out, x);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(string)` escaping.
pub fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn quote(s: &str) -> String {
    let mut o = String::new();
    write_string(&mut o, s);
    o
}

/// `String(number)` for a JSON number.
pub fn number_to_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        // JS prints these as doubles.
        return f64_to_js(u as f64);
    }
    f64_to_js(n.as_f64().unwrap_or(0.0))
}

/// `String(x)` for a double (ECMAScript Number::toString).
pub fn f64_to_js(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let mut b = ryu_js::Buffer::new();
    b.format(x).to_string()
}

/// `JSON.parse(text)`; `None` where JSON.parse throws.
pub fn parse(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// A JSON number as JS sees it.
pub fn num(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// `Number.isSafeInteger(v)` → the value.
pub fn safe_int(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if let Some(i) = n.as_i64() {
        return (i.abs() <= MAX_SAFE).then_some(i);
    }
    let f = n.as_f64()?;
    if f.fract() == 0.0 && f.abs() <= MAX_SAFE as f64 {
        Some(f as i64)
    } else {
        None
    }
}

/// `Number.isInteger(v)`.
pub fn is_integer(v: &Value) -> bool {
    v.as_f64()
        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

/// `safeTime` = `Number.isSafeInteger(value) && value >= 0`.
pub fn safe_time(v: &Value) -> Option<i64> {
    safe_int(v).filter(|i| *i >= 0)
}

/// JS `\s` for the Latin-1 range header values can carry.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    ) || ('\u{2000}'..='\u{200a}').contains(&c)
}

/// `/^application\/json(?:\s*;|$)/i`.
pub fn is_json_content_type(ct: &str) -> bool {
    let lower = ct.to_lowercase();
    let Some(rest) = lower.strip_prefix("application/json") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    rest.trim_start_matches(is_js_space).starts_with(';')
}

/// `Buffer.from(s, 'base64url')` round-trip helpers.
pub fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Lenient base64url decode as `Buffer.from(s, 'base64url')` (stops at the first invalid
/// character, ignores trailing bits), used only together with a re-encode equality check.
pub fn b64url_decode_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// `Object.keys(o).sort().join(',')`.
pub fn sorted_keys(m: &Map<String, Value>) -> String {
    let mut k: Vec<&str> = m.keys().map(String::as_str).collect();
    k.sort_unstable();
    k.join(",")
}

/// JS truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}
