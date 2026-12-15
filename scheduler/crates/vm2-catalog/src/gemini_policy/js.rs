//! The slice of JavaScript semantics the Gemini protocol clients depend on.
//!
//! Request bytes must equal what Node writes, so bodies are serialized with [`stringify`]
//! (`JSON.stringify` rules: array-index keys first in ascending order, then insertion order;
//! `Number#toString` for numbers). Field checks follow JS truthiness, `String()` and
//! `String#trim`. This is a local copy until `vm2-jscompat` lands; keep it small.

use serde_json::{Map, Number, Value};

/// `JSON.stringify(value)` for a value that came from `JSON.parse` (or was built like one).
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&number_to_string(number_f64(n))),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut first = true;
            for (key, item) in ordered_entries(map) {
                if !first {
                    out.push(',');
                }
                first = false;
                write_string(out, key);
                out.push(':');
                write_value(out, item);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify` string quoting; identical to serde_json's for valid UTF-8.
fn write_string(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()));
}

/// Own-property order of a JS object: array indices ascending, then the rest by insertion.
pub fn ordered_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut indices: Vec<(u32, (&String, &Value))> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::new();
    for (k, v) in map {
        match array_index(k) {
            Some(i) => indices.push((i, (k, v))),
            None => rest.push((k, v)),
        }
    }
    indices.sort_by_key(|(i, _)| *i);
    indices.into_iter().map(|(_, kv)| kv).chain(rest).collect()
}

/// A canonical array index (`"0"`..`"4294967294"`, no leading zero).
pub fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    let n: u64 = key.parse().ok()?;
    if n <= 4_294_967_294 {
        Some(n as u32)
    } else {
        None
    }
}

pub fn number_f64(n: &Number) -> f64 {
    n.as_f64().unwrap_or(0.0)
}

/// `Number.prototype.toString()` for finite doubles (ECMA-262 Number::toString, radix 10).
pub fn number_to_string(x: f64) -> String {
    if x == 0.0 {
        return "0".to_owned();
    }
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let neg = x < 0.0;
    // Rust's `{:e}` prints the shortest round-trip digits: "d.ddde<exp>".
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', (n - k) as usize));
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-n) as usize));
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if n >= 1 { '+' } else { '-' });
        out.push_str(&(n - 1).abs().to_string());
    }
    out
}

/// JS `WhiteSpace` + `LineTerminator` (what `String#trim` and `\s` match).
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// The JS `\s` class, for use inside regex character classes.
pub const JS_SPACE_CLASS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// ASCII-only lowercase. JS `/i` without the `u` flag folds ASCII letters only (no
/// non-ASCII character canonicalizes onto an ASCII one), so matching a lowercase pattern
/// against this is exactly a JS case-insensitive match. Byte offsets are preserved.
pub fn ascii_lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// UTF-16 length (`String#length`).
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS truthiness of a present value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            let f = number_f64(n);
            f != 0.0 && !f.is_nan()
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS truthiness of a possibly-absent property.
pub fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `String(value)`.
pub fn to_js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(number_f64(n)),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `obj?.[key]` where only objects carry properties (arrays and primitives have none
/// of the named fields these protocols read).
pub fn prop<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    match v {
        Some(Value::Object(map)) => map.get(key),
        _ => None,
    }
}

/// The value if it is a plain object (`v && typeof v === 'object' && !Array.isArray(v)`).
pub fn plain(v: Option<&Value>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// `typeof v === 'object' && v` (arrays included).
pub fn is_object_like(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_) | Value::Array(_)))
}

/// `typeof v === 'string' ? v : None`.
pub fn str_of(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// `(typeof v === 'string' && v.trim()) || null`.
pub fn trimmed_str(v: Option<&Value>) -> Option<String> {
    str_of(v)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `Number.isInteger(v)` -> the value.
pub fn integer(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => {
            let f = number_f64(n);
            (f.is_finite() && f.fract() == 0.0).then_some(f)
        }
        _ => None,
    }
}

/// `Number.isSafeInteger(v)` -> the value.
pub fn safe_integer(v: Option<&Value>) -> Option<f64> {
    integer(v).filter(|f| f.abs() <= 9_007_199_254_740_991.0)
}

/// `v === true`.
pub fn is_true(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

/// `typeof v === 'boolean' ? v : None`.
pub fn bool_of(v: Option<&Value>) -> Option<bool> {
    match v {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    }
}

/// `v !== undefined && v !== null`.
pub fn present(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null))
}

/// `JSON.parse(buffer.toString('utf8'))`: invalid UTF-8 becomes U+FFFD first.
pub fn parse_json_lossy(bytes: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(&text).ok()
}

/// `Math.round` (nearest integer, ties toward +Infinity).
pub fn math_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let r = x.floor();
    if x - r >= 0.5 { r + 1.0 } else { r }
}

/// An integer as a JSON number (what JS would hold for it).
pub fn num(n: i64) -> Value {
    Value::from(n)
}

/// A JS number as a JSON value (integers stay integers).
pub fn num_value(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        Value::from(x as i64)
    } else {
        serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
    }
}
