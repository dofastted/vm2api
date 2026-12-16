//! Pure numeric / time helpers that vm2-panel took from vm2-dataplane (`parse_reset_ms`,
//! `to_percent_used`, `round8`). Reserved here for M3 so vm2-panel does not need vm2-dataplane.
//! Bodies are byte-identical to the vm2-dataplane originals.

use serde_json::Value;
use vm2_core::jscompat_local::number::math_round;
use vm2_core::jscompat_local::time::date_parse;
use vm2_core::jscompat_local::value::to_number;

/// quota-window.mjs:27 `parseResetMs(reset)`.
pub fn parse_reset_ms(reset: Option<&Value>) -> f64 {
    match reset {
        None | Some(Value::Null) => f64::NAN,
        Some(Value::String(s)) if s.is_empty() => f64::NAN,
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() {
                if x < 10_000_000_000.0 { x * 1000.0 } else { x }
            } else {
                f64::NAN
            }
        }
        Some(v) => {
            let s = vm2_core::jscompat_local::value::to_js_string(Some(v));
            let s = vm2_core::jscompat_local::string::js_trim(&s);
            if s.is_empty() {
                return f64::NAN;
            }
            let numeric = {
                let (int, frac) = s.split_once('.').unwrap_or((s, ""));
                !int.is_empty()
                    && int.bytes().all(|b| b.is_ascii_digit())
                    && (!s.contains('.')
                        || (!frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit())))
            };
            if numeric {
                let n = vm2_core::jscompat_local::number::string_to_number(s);
                if !n.is_finite() || n <= 0.0 {
                    return f64::NAN;
                }
                return if n < 10_000_000_000.0 { n * 1000.0 } else { n };
            }
            date_parse(s).unwrap_or(f64::NAN)
        }
    }
}

/// pool/quota-window.mjs:385 `toPercentUsed(value)`.
pub fn to_percent_used(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.is_empty() => return None,
        _ => {}
    }
    let n = to_number(v);
    if !n.is_finite() {
        return None;
    }
    Some(if n < 0.0 {
        0.0
    } else if n <= 1.0 {
        vm2_core::jscompat_local::number::math_round(n * 10000.0) / 100.0
    } else if n > 100.0 {
        100.0
    } else {
        n
    })
}

/// `round8(v)`.
pub fn round8(v: f64) -> f64 {
    let x = if v.is_nan() { 0.0 } else { v };
    math_round(x * 1e8) / 1e8
}
