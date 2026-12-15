//! JavaScript value semantics the ported Node code relies on (`||`, `String(x)`, `Number(x)`,
//! `Math.round`, `JSON.stringify(x, null, 2)`), over `serde_json::Value`.
//!
//! `None` stands for JS `undefined` (a missing property); `Some(Value::Null)` is JS `null`.

use serde_json::{Map, Number, Value};

/// JS truthiness.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `a || b || c ...`: the first truthy operand, else the last operand (JS semantics).
pub fn or<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    let mut last = None;
    for v in values {
        if truthy(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

/// Property access `obj?.key` (only objects have properties here).
pub fn get<'a>(obj: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    match obj {
        Some(Value::Object(m)) => m.get(key),
        _ => None,
    }
}

/// `typeof v === 'object' && v !== null && !Array.isArray(v)`.
pub fn as_object(v: Option<&Value>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// JS `Number.prototype.toString()` for finite doubles (and the NaN/Infinity spellings).
pub fn number_to_string(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if f == 0.0 {
        return "0".into();
    }
    if f.fract() == 0.0 && f.abs() < 1e21 {
        return format!("{f:.0}");
    }
    // Shortest round-trip digits, then JS exponent rules.
    let s = format!("{f:e}");
    let (mantissa, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    let body = if (k..=21).contains(&n) {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        if k == 1 {
            format!("{digits}e{sign}{}", e.abs())
        } else {
            format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    if negative { format!("-{body}") } else { body }
}

/// JS `String(v)`; `None` is `"undefined"`.
pub fn to_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `String(v || '')`.
pub fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        to_string(v)
    } else {
        String::new()
    }
}

/// JS `Number(string)`.
pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    let (sign, rest) = match t.as_bytes()[0] {
        b'-' => (-1.0, &t[1..]),
        b'+' => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    if rest == "Infinity" {
        return sign * f64::INFINITY;
    }
    let radix = |prefix: &str, radix: u32| -> Option<f64> {
        let body = t
            .strip_prefix(prefix)
            .or_else(|| t.strip_prefix(&prefix.to_uppercase()))?;
        if body.is_empty() {
            return Some(f64::NAN);
        }
        let mut acc = 0f64;
        for c in body.chars() {
            acc = acc * radix as f64 + c.to_digit(radix)? as f64;
        }
        Some(acc)
    };
    for (prefix, r) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if t.len() > 2 && (t.starts_with(prefix) || t.starts_with(&prefix.to_uppercase())) {
            return radix(prefix, r).unwrap_or(f64::NAN);
        }
    }
    let valid = rest
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '.');
    if !valid {
        return f64::NAN;
    }
    rest.parse::<f64>().map(|f| sign * f).unwrap_or(f64::NAN)
}

/// JS `Number(v)`.
pub fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => string_to_number(s),
        Some(Value::Array(items)) => match items.len() {
            0 => 0.0,
            1 => string_to_number(&to_string(Some(&items[0]))),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(v) || 0`.
pub fn num_or_zero(v: Option<&Value>) -> f64 {
    let n = to_number(v);
    if n.is_nan() { 0.0 } else { n }
}

/// JS `Math.round`.
pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// A JS number as JSON: integral values print without a fraction, like `JSON.stringify`.
pub fn num(f: f64) -> Value {
    if !f.is_finite() {
        return Value::Null;
    }
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        return Value::Number(Number::from(f as i64));
    }
    Number::from_f64(f)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// `JSON.stringify(v, null, 2)`.
pub fn stringify_pretty(v: &Value) -> String {
    let mut out = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b"  ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    if serde::Serialize::serialize(v, &mut ser).is_err() {
        return String::new();
    }
    String::from_utf8(out).unwrap_or_default()
}

/// `JSON.stringify(v)`.
pub fn stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// `new Date(ms).toISOString()`.
pub fn iso_from_ms(ms: i64) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms) {
        Some(t) => t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        None => String::new(),
    }
}

/// JS `Date.parse` for the ISO-8601 shapes the panel writes (and RFC 3339 in general).
pub fn date_parse(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis());
    }
    // Date-only form is UTC midnight in JS.
    if let Ok(d) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return d
            .and_hms_opt(0, 0, 0)
            .map(|n| n.and_utc().timestamp_millis());
    }
    // Date-time without offset is local time in JS; the control plane runs in UTC.
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(t, f) {
            return Some(n.and_utc().timestamp_millis());
        }
    }
    None
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `str.slice(0, n)` on UTF-16 code units (never splits a surrogate pair into invalid UTF-8;
/// a cut through a pair drops the whole pair, which only differs from JS for that one char).
pub fn slice_utf16(s: &str, n: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > n {
            return s[..i].to_string();
        }
        units += w;
        end = i + c.len_utf8();
    }
    s[..end].to_string()
}
