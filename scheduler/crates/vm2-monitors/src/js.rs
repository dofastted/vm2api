//! The few JavaScript idioms the monitors need over `serde_json::Value` (property reads are
//! `Option<&Value>`, `None` = undefined). Thin re-exports of the panel's audited helpers plus the
//! ones only these modules use.

pub use vm2_panel::handlers::slots::js::{
    at, date_parse, is_integer, iso, num, num_to_string, number, path, present, string, trim,
    truthy,
};

use serde_json::Value;

/// `clampNum(value, min, max, fallback)` (account-warmup.mjs:30 / warmup-monitor.mjs:28): `Number`,
/// non-finite or `<= 0` → fallback, else clamped (no rounding).
pub fn clamp_num(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    clamp_num_f(number(v), min, max, fallback)
}

pub fn clamp_num_f(n: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    max.min(min.max(n))
}

/// `clampInt(value, min, max, fallback)` (health-probe.mjs:185): like `clampNum` with `Math.round`.
pub fn clamp_int(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    max.min(min.max(math_round(n)))
}

/// `Math.round(x)`.
pub fn math_round(x: f64) -> f64 {
    vm2_panel::handlers::slots::js::round(x)
}

/// `asBool(value, fallback)` (account-warmup.mjs:36, health-probe.mjs:191).
pub fn as_bool(v: Option<&Value>, fallback: bool) -> bool {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => *b,
        Some(other) => match trim(&string(Some(other))).to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
    }
}

/// `String(x)` lowercased and trimmed of `x ?? fallback`.
pub fn lower_trim(v: Option<&Value>, fallback: &str) -> String {
    let s = if present(v) {
        string(v)
    } else {
        fallback.to_owned()
    };
    trim(&s).to_lowercase()
}

/// `Date.parse(String(x))` as Node calls it on an unknown value (`NaN` → `None`).
pub fn date_parse_any(v: Option<&Value>) -> Option<f64> {
    date_parse(&string(v))
}

/// `new Date(ms).toISOString()` (a finite, in-range `ms`).
pub fn iso_ms(ms: i64) -> String {
    vm2_slot::util::iso_from_ms(ms)
}

/// `x && typeof x === 'object'` (arrays included).
pub fn is_object_like(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_) | Value::Array(_)))
}

/// `Number(x) || 0`.
pub fn number_or0(v: Option<&Value>) -> f64 {
    let n = number(v);
    if n.is_nan() { 0.0 } else { n }
}

/// `/\s/` (JS whitespace) for `split(/\s+/)`.
pub fn is_ws(c: char) -> bool {
    vm2_panel::handlers::slots::js::is_js_space(c)
}

/// `a.localeCompare(b)` for ASCII model ids (ICU root collation: punctuation < digits < letters,
/// case-insensitive first; a prefix sorts first).
pub fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| -> Vec<(u8, u8)> {
        s.bytes()
            .map(|c| {
                let class = if c.is_ascii_alphabetic() {
                    2
                } else if c.is_ascii_digit() {
                    1
                } else {
                    0
                };
                (class, c.to_ascii_lowercase())
            })
            .collect()
    };
    key(a).cmp(&key(b))
}
