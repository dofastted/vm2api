//! Small JS-semantics helpers shared by the notify port (`Number(x || 0)`, `toFixed`, ISO dates,
//! `Date.parse`, Intl wall-clock parts in a zone).

use serde_json::{Map, Value};
pub use vm2_core::jscompat_local::value::{
    Js, is_nullish, prop, to_js_string, to_js_string_or_empty, to_number, truthy,
};
pub use vm2_core::jscompat_local::{math_round, number_to_string};

/// A JS number as JSON (integers without `.0`, non-finite → `null`).
pub fn num(x: f64) -> Value {
    vm2_core::jscompat_local::json::num(x)
}

/// `Number(v || 0)`.
pub fn num0(v: Js<'_>) -> f64 {
    if !truthy(v) {
        return 0.0;
    }
    to_number(v)
}

/// `v ?? fallback` (a JS value or `None` for nullish).
pub fn nn(v: Js<'_>) -> Js<'_> {
    v.filter(|x| !x.is_null())
}

/// `Number(v ?? d)`.
pub fn num_or(v: Js<'_>, d: f64) -> f64 {
    match nn(v) {
        Some(x) => to_number(Some(x)),
        None => d,
    }
}

/// `Date.parse(String(v || ''))` (NaN when invalid).
pub fn date_parse(s: &str) -> f64 {
    if s.is_empty() {
        return f64::NAN;
    }
    vm2_core::jscompat_local::time::date_parse(s).unwrap_or(f64::NAN)
}

/// `new Date(ms).toISOString()`; `None` for an invalid date (Node throws).
pub fn iso(ms: f64) -> String {
    vm2_core::jscompat_local::time::iso_millis(ms).unwrap_or_default()
}

/// `Number.prototype.toFixed(digits)` (exact decimal value, ties away from zero like V8).
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return number_to_string(x);
    }
    if x.abs() >= 1e21 {
        return number_to_string(x);
    }
    let base = format!("{:.*}", digits, x);
    // Rust rounds exact ties to even; V8 picks the larger magnitude. Detect an exact tie.
    let wide = format!("{:.*}", digits + 40, x.abs());
    let (_, frac) = wide.split_once('.').unwrap_or((&wide, ""));
    let tail = &frac[digits.min(frac.len())..];
    let is_tie = tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0');
    let out = if is_tie {
        let scale = 10f64.powi(digits as i32);
        let up = (x.abs() * scale).floor() + 1.0;
        let v = up / scale;
        let s = format!("{:.*}", digits, v);
        if x < 0.0 { format!("-{s}") } else { s }
    } else {
        base
    };
    // `(-0.001).toFixed(2)` is "-0.00" in V8 as well; keep Rust's sign handling.
    out
}

/// `Number(x.toFixed(d))`.
pub fn fixed_num(x: f64, d: usize) -> f64 {
    to_fixed(x, d).parse::<f64>().unwrap_or(f64::NAN)
}

/// `Math.round(x)` as f64.
pub fn round(x: f64) -> f64 {
    math_round(x)
}

/// `String(v || '')` trimmed.
pub fn str_trim(v: Js<'_>) -> String {
    to_js_string_or_empty(v).trim().to_owned()
}

/// An object (`{}` when not an object).
pub fn obj(v: Js<'_>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

/// `Array.isArray(v) ? v : []`.
pub fn arr(v: Js<'_>) -> &[Value] {
    match v {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    }
}

/// Wall-clock parts `(y, mo, d, h, mi, s)` of `ms` in `tz` (`Intl.DateTimeFormat` with
/// `hourCycle: 'h23'`). Unknown zones read as UTC.
pub fn zoned(tz: &str, ms: f64) -> (i64, i64, i64, i64, i64, i64) {
    let z = vm2_panel::tz::zone(&vm2_panel::tz::report_timezone(tz));
    vm2_panel::tz::zoned_parts(&z, ms as i64)
}

/// `new Intl.DateTimeFormat('en-CA', { timeZone, year, month: '2-digit', day: '2-digit' }).format(ms)`.
pub fn ymd(tz: &str, ms: f64) -> String {
    let (y, mo, d, ..) = zoned(tz, ms);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// `new Date(iso).toLocaleString('zh-CN', { timeZone: 'Asia/Shanghai', hour12: false })`.
pub fn zh_cn_clock(ms: f64) -> String {
    if !ms.is_finite() {
        return "Invalid Date".into();
    }
    let (y, mo, d, h, mi, s) = zoned("Asia/Shanghai", ms);
    format!("{y}/{mo}/{d} {h:02}:{mi:02}:{s:02}")
}
