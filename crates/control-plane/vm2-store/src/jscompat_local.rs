//! JavaScript-compatible helpers (kept local until the shared `vm2-jscompat` crate exists; the
//! main session will move them there). Everything here mirrors what the Node build does to
//! values before they reach PostgreSQL: `Number(x)`, `String(x)`, truthiness, `parseInt`,
//! UTF-16 `slice`/`length`, `trim`, `JSON.stringify` number formatting, and the
//! `Date.prototype.toISOString()` / `Date.parse` pair (`YYYY-MM-DDTHH:MM:SS.mmmZ`, data.md 难点 6).
//! Covered by golden samples produced by Node itself (`tests/golden/jscompat.json`).

use serde_json::Value;
use std::borrow::Cow;

/// ECMAScript WhiteSpace + LineTerminator (what `String.prototype.trim` strips).
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `String.prototype.trimStart` / `replace(/^\s+/, '')`.
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// JS truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            f != 0.0 && !f.is_nan()
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `x == null` for a field read off a JS object (missing or null).
pub fn is_nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn radix_digits_to_f64(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let mut acc = 0f64;
    for c in digits.chars() {
        let d = c.to_digit(radix)?;
        acc = acc * radix as f64 + d as f64;
    }
    Some(acc)
}

/// ECMAScript `ToNumber(string)` (StringToNumber).
pub fn string_to_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let bytes = t.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => Some(16),
            b'o' | b'O' => Some(8),
            b'b' | b'B' => Some(2),
            _ => None,
        };
        if let Some(r) = radix {
            return radix_digits_to_f64(&t[2..], r).unwrap_or(f64::NAN);
        }
    }
    // StrDecimalLiteral: [+-] (digits [. digits?] | . digits) [e [+-] digits]
    let body = match bytes[0] {
        b'+' | b'-' => &t[1..],
        _ => t,
    };
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let mant_ok = match mantissa.find('.') {
        Some(i) => {
            let (a, b) = (&mantissa[..i], &mantissa[i + 1..]);
            (is_ascii_digits(a) || a.is_empty())
                && (is_ascii_digits(b) || b.is_empty())
                && !(a.is_empty() && b.is_empty())
        }
        None => is_ascii_digits(mantissa),
    };
    let exp_ok = match exponent {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            is_ascii_digits(e)
        }
    };
    if !mant_ok || !exp_ok {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// ECMAScript `Number(v)` for a JSON value (`undefined` is represented by the caller).
pub fn to_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => string_to_number(s),
        Value::Array(_) => string_to_number(&to_js_string(v)),
        Value::Object(_) => f64::NAN,
    }
}

/// `Number(v)` where a missing property is `undefined` (NaN).
pub fn to_number_opt(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(v) => to_number(v),
    }
}

/// `Number(x) || 0`.
pub fn number_or_zero(v: Option<&Value>) -> f64 {
    let n = to_number_opt(v);
    if n.is_nan() || n == 0.0 { 0.0 } else { n }
}

/// ECMAScript `Number::toString(10)`.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if x < 0.0 {
        return format!("-{}", number_to_string(-x));
    }
    // Shortest round-trip digits, closest to the exact value (ryu via serde_json, the same
    // choice ECMAScript Number::toString makes).
    let (digits, n) = shortest_digits(x);
    let k = digits.len() as i32;
    if k <= n && n <= 21 {
        let mut s = digits;
        s.extend(std::iter::repeat_n('0', (n - k) as usize));
        s
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        let sign = if n > 0 { '+' } else { '-' };
        let abs = (n - 1).abs();
        if k == 1 {
            format!("{digits}e{sign}{abs}")
        } else {
            format!("{}.{}e{sign}{abs}", &digits[..1], &digits[1..])
        }
    }
}

/// Decimal digits (no leading/trailing zeros) and decimal-point position of a finite x > 0.
fn shortest_digits(x: f64) -> (String, i32) {
    let text = serde_json::to_string(&x).unwrap_or_else(|_| format!("{x:e}"));
    let (mant, exp) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (text.as_str(), 0),
    };
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    let mut digits: String = format!("{int}{frac}");
    let mut point = int.len() as i32 + exp;
    while digits.starts_with('0') && digits.len() > 1 {
        digits.remove(0);
        point -= 1;
    }
    while digits.ends_with('0') && digits.len() > 1 {
        digits.pop();
    }
    (digits, point)
}

/// ECMAScript `String(v)` for a JSON value.
pub fn to_js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `Number.parseInt(s, 10)`; `None` is NaN.
pub fn parse_int10(s: &str) -> Option<f64> {
    let t = js_trim_start(s);
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    let end = rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let v: f64 = rest[..end].parse().ok()?;
    Some(if neg { -v } else { v })
}

/// `Math.round`.
pub fn math_round(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// Length in UTF-16 code units (`str.length`).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `str.slice(0, max)` measured in UTF-16 code units. A surrogate pair cut in half
/// leaves a lone surrogate in JS, which node-postgres encodes as U+FFFD; mirror that.
pub fn utf16_prefix(s: &str, max: usize) -> Cow<'_, str> {
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > max {
            if units < max {
                // Half of a surrogate pair survives the cut.
                let mut out = String::with_capacity(i + 3);
                out.push_str(&s[..i]);
                out.push('\u{FFFD}');
                return Cow::Owned(out);
            }
            return Cow::Borrowed(&s[..i]);
        }
        units += w;
    }
    Cow::Borrowed(s)
}

/// `str.replace(/\0/g, '')` / `sanitizePgParams`.
pub fn strip_nul(s: &str) -> Cow<'_, str> {
    if s.contains('\0') {
        Cow::Owned(s.replace('\0', ""))
    } else {
        Cow::Borrowed(s)
    }
}

/// JS UTF-16 code-unit comparison (`a < b` on strings; also default `Array.prototype.sort`).
pub fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Serialize a JS number the way `JSON.stringify` does into a `serde_json::Value`
/// (integers stay integers so the stored text matches byte for byte).
pub fn number_value(x: f64) -> Value {
    if !x.is_finite() {
        return Value::Null;
    }
    if x == x.trunc() && x.abs() < 9_007_199_254_740_992.0 {
        return Value::from(x as i64);
    }
    serde_json::Number::from_f64(x)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Canonical array-index key (`"0"`, `"17"`, < 2^32 - 1): JS objects list these first, ascending.
fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    k.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

/// JS own-property order: integer-like keys ascending, then the rest in insertion order.
pub fn js_key_order(map: &serde_json::Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut idx: Vec<(u32, (&String, &Value))> = Vec::new();
    let mut rest = Vec::new();
    for (k, v) in map {
        match array_index(k) {
            Some(n) => idx.push((n, (k, v))),
            None => rest.push((k, v)),
        }
    }
    idx.sort_by_key(|e| e.0);
    idx.into_iter().map(|e| e.1).chain(rest).collect()
}

/// `JSON.stringify(value)` for a JSON value: like serde_json, but numbers are written the way
/// JavaScript prints them (`1` not `1.0`, `1e+21`).
pub fn json_stringify(v: &Value) -> String {
    let mut out = String::new();
    write_json(v, &mut out);
    out
}

fn write_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let exact = n
                .as_i64()
                .map(|i| i.unsigned_abs() <= 1 << 53)
                .or_else(|| n.as_u64().map(|u| u <= 1 << 53));
            if exact == Some(true) {
                out.push_str(&n.to_string());
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.is_finite() {
                    out.push_str(&number_to_string(f));
                } else {
                    out.push_str("null");
                }
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, item)) in js_key_order(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

// ---------------------------------------------------------------- dates

const MS_PER_DAY: i64 = 86_400_000;
/// ECMAScript time value range (±8.64e15 ms).
pub const MAX_TIME_MS: i64 = 8_640_000_000_000_000;

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `new Date(ms).toISOString()`; `None` where JS throws `RangeError: Invalid time value`.
pub fn try_iso_from_ms(ms: i64) -> Option<String> {
    if !(-MAX_TIME_MS..=MAX_TIME_MS).contains(&ms) {
        return None;
    }
    let days = ms.div_euclid(MS_PER_DAY);
    let rem = ms.rem_euclid(MS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let year = if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else if y < 0 {
        format!("-{:06}", -y)
    } else {
        format!("+{y:06}")
    };
    Some(format!(
        "{year}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem / 60_000) % 60,
        (rem / 1000) % 60,
        rem % 1000
    ))
}

/// `new Date(ms).toISOString()` for in-range values (falls back to the epoch string).
pub fn iso_from_ms(ms: i64) -> String {
    try_iso_from_ms(ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

/// `new Date(0).toISOString()`.
pub const EPOCH_ISO: &str = "1970-01-01T00:00:00.000Z";

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn digits(&mut self, n: usize) -> Option<i64> {
        if self.i + n > self.b.len() {
            return None;
        }
        let mut v = 0i64;
        for k in 0..n {
            let c = self.b[self.i + k];
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        self.i += n;
        Some(v)
    }
    fn done(&self) -> bool {
        self.i == self.b.len()
    }
}

/// `Date.parse` for the ECMAScript date-time string format (what the Node build writes and
/// reads back): `YYYY[-MM[-DD]][THH:mm[:ss[.sss]][Z|±HH:mm]]`, extended `±YYYYYY` years.
/// A date-time without an offset is local time in JS; the vm2 containers run in UTC, so it
/// is read as UTC here. Returns `None` for NaN.
pub fn parse_date_ms(s: &str) -> Option<i64> {
    let mut c = Cursor {
        b: s.as_bytes(),
        i: 0,
    };
    let year = match c.peek()? {
        b'+' | b'-' => {
            let neg = c.peek() == Some(b'-');
            c.i += 1;
            let y = c.digits(6)?;
            if neg && y == 0 {
                return None;
            }
            if neg { -y } else { y }
        }
        _ => c.digits(4)?,
    };
    let mut month = 1;
    let mut day = 1;
    if c.eat(b'-') {
        month = c.digits(2)?;
        if c.eat(b'-') {
            day = c.digits(2)?;
        }
    }
    // V8 accepts day 1..=31 in every month and lets it roll over (2026-02-30 = 2026-03-02).
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (mut hh, mut mi, mut ss, mut ms) = (0i64, 0i64, 0i64, 0i64);
    let mut offset_min = 0i64;
    if c.eat(b'T') {
        hh = c.digits(2)?;
        if !c.eat(b':') {
            return None;
        }
        mi = c.digits(2)?;
        if c.eat(b':') {
            ss = c.digits(2)?;
            if c.eat(b'.') {
                let start = c.i;
                while matches!(c.peek(), Some(b'0'..=b'9')) {
                    c.i += 1;
                }
                let frac = &s[start..c.i];
                if frac.is_empty() {
                    return None;
                }
                let mut v = 0i64;
                for (k, ch) in frac.bytes().take(3).enumerate() {
                    v += (ch - b'0') as i64 * [100, 10, 1][k];
                }
                ms = v;
            }
        }
        if c.eat(b'Z') {
        } else if matches!(c.peek(), Some(b'+') | Some(b'-')) {
            let neg = c.peek() == Some(b'-');
            c.i += 1;
            let oh = c.digits(2)?;
            if !c.eat(b':') {
                return None;
            }
            let om = c.digits(2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            offset_min = (oh * 60 + om) * if neg { -1 } else { 1 };
        }
        if hh > 24 || mi > 59 || ss > 59 || (hh == 24 && (mi > 0 || ss > 0 || ms > 0)) {
            return None;
        }
    }
    if !c.done() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let t = days * MS_PER_DAY + ((hh * 60 + mi) * 60 + ss) * 1000 + ms - offset_min * 60_000;
    if !(-MAX_TIME_MS..=MAX_TIME_MS).contains(&t) {
        return None;
    }
    Some(t)
}
