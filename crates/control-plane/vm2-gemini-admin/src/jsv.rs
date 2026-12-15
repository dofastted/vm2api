//! The JavaScript value semantics the ported panel code leans on: `String#slice` in UTF-16 units,
//! `Date.parse` (ECMAScript date-time strings), `toISOString`, `Number(x)`, `Number.isSafeInteger`.
//!
//! Map deletes must keep insertion order (`delete obj[k]`): always `shift_remove`, never
//! `serde_json::Map::remove` (that is `swap_remove` with `preserve_order`).

use serde_json::{Map, Number, Value};

pub use vm2_catalog::gemini_policy::js::{
    ascii_lower, is_true, ordered_entries, plain, str_of, to_js_string, trim, truthy,
};

const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// `s.slice(0, n)` in UTF-16 code units. A cut through a surrogate pair drops the half (Node
/// would keep a lone surrogate, which JSON cannot carry as UTF-8; DIFFERENCES.md).
pub fn slice16(s: &str, n: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > n {
            return s[..i].to_owned();
        }
        units += w;
        end = i + c.len_utf8();
    }
    s[..end].to_owned()
}

/// `s.length` (UTF-16 units).
pub fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The f64 of a JSON number.
pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// `Number.isSafeInteger(v) ? v : null`.
pub fn safe_int(v: Option<&Value>) -> Option<i64> {
    let x = num(v?)?;
    (x.fract() == 0.0 && x.abs() <= MAX_SAFE).then_some(x as i64)
}

/// `Number.isInteger(v)`.
pub fn is_integer(v: Option<&Value>) -> Option<f64> {
    let x = num(v?)?;
    (x.is_finite() && x.fract() == 0.0).then_some(x)
}

/// `Number.isFinite(v)` (no coercion).
pub fn finite(v: Option<&Value>) -> Option<f64> {
    v.and_then(num).filter(|x| x.is_finite())
}

/// `Number(v)` for a JSON value (`undefined` -> NaN, `null` -> 0).
pub fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let units: Vec<u16> = s.encode_utf16().collect();
            vm2_jscompat::number::string_to_number(&units)
        }
        Some(Value::Array(items)) => match items.len() {
            0 => 0.0,
            1 => match &items[0] {
                Value::Array(_) | Value::Object(_) => to_number(Some(&items[0])),
                Value::Null => 0.0,
                other => to_number(Some(&Value::String(to_js_string(other)))),
            },
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(a || 0)`: falsy -> 0.
pub fn num_or0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(Some(x)),
        _ => 0.0,
    }
}

/// A JS number as a JSON value (integers stay integers, NaN/Infinity -> null like JSON.stringify).
pub fn number(x: f64) -> Value {
    if !x.is_finite() {
        return Value::Null;
    }
    if x.fract() == 0.0 && x.abs() <= MAX_SAFE {
        if x == 0.0 {
            return Value::from(0);
        }
        return Value::from(x as i64);
    }
    Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// `new Date(ms).toISOString()` (`None` where JS throws).
pub fn iso(ms: f64) -> Option<String> {
    vm2_jscompat::time::iso_millis(ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn digits(b: &[u8], i: usize, n: usize) -> Option<i64> {
    let s = b.get(i..i + n)?;
    if !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

/// `Date.parse(s)` for the ECMAScript date-time string format (date-only = UTC, date-time
/// without offset = local time, taken as UTC; DIFFERENCES.md) plus V8's `YYYY-MM-DD HH:mm`
/// space form. V8's legacy free-form fallback is not reproduced.
pub fn date_parse(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let (year, mut i) = match b.first()? {
        b'+' | b'-' => {
            let y = digits(b, 1, 6)?;
            if b[0] == b'-' && y == 0 {
                return None;
            }
            (if b[0] == b'-' { -y } else { y }, 7)
        }
        _ => (digits(b, 0, 4)?, 4),
    };
    let mut month = 1;
    let mut day = 1;
    if b.get(i) == Some(&b'-') {
        month = digits(b, i + 1, 2)?;
        i += 3;
        if b.get(i) == Some(&b'-') {
            day = digits(b, i + 1, 2)?;
            i += 3;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (mut h, mut mi, mut sec, mut ms) = (0i64, 0i64, 0i64, 0f64);
    let mut offset_min: i64 = 0;
    if i < b.len() {
        if b[i] != b'T' && b[i] != b't' && b[i] != b' ' {
            return None;
        }
        h = digits(b, i + 1, 2)?;
        if b.get(i + 3) != Some(&b':') {
            return None;
        }
        mi = digits(b, i + 4, 2)?;
        i += 6;
        if b.get(i) == Some(&b':') {
            sec = digits(b, i + 1, 2)?;
            i += 3;
            if b.get(i) == Some(&b'.') {
                let start = i + 1;
                let mut j = start;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j == start {
                    return None;
                }
                let frac = std::str::from_utf8(&b[start..j.min(start + 3)]).ok()?;
                let scale = 10f64.powi(3 - frac.len() as i32);
                ms = frac.parse::<f64>().ok()? * scale;
                i = j;
            }
        }
        match b.get(i) {
            None => {}
            Some(b'Z') | Some(b'z') if i + 1 == b.len() => {}
            Some(c @ (b'+' | b'-')) => {
                let oh = digits(b, i + 1, 2)?;
                if b.get(i + 3) != Some(&b':') {
                    return None;
                }
                let om = digits(b, i + 4, 2)?;
                if i + 6 != b.len() || oh > 23 || om > 59 {
                    return None;
                }
                offset_min = (oh * 60 + om) * if *c == b'+' { 1 } else { -1 };
            }
            _ => return None,
        }
        if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi > 0 || sec > 0 || ms > 0.0)) {
            return None;
        }
    }
    // Day overflow (Feb 30) is rejected by V8 for this format.
    let dim = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = if month == 2 && leap {
        29
    } else {
        dim[(month - 1) as usize]
    };
    if day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let t = (days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60) as f64 * 1000.0 + ms;
    (t.abs() <= 8.64e15).then_some(t)
}

/// `Number.isFinite(Date.parse(s))`.
pub fn date_ok(s: &str) -> bool {
    date_parse(s).is_some()
}

/// `{}`.
pub fn empty() -> Value {
    Value::Object(Map::new())
}

/// `typeof v === 'object' && v !== null && !Array.isArray(v)` view.
pub fn object(v: Option<&Value>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// `v == null` (undefined or null).
pub fn nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `a ?? b` over optional JSON values.
pub fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if nullish(a) { b } else { a }
}
