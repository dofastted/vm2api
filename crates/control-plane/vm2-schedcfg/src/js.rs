use serde_json::{Map, Value};
pub use vm2_core::jscompat_local::value::{
    Js, as_num, as_str, is_nullish, is_true, not_false, prop, to_js_string, to_number, truthy,
};
use vm2_core::jscompat_local::{json::num, math_round, string::js_trim};

pub fn n(x: f64) -> Value {
    num(x)
}

pub fn path<'a>(v: Js<'a>, keys: &[&str]) -> Js<'a> {
    keys.iter().try_fold(v, |acc, k| prop(acc, k).map(Some))?
}

pub fn nullish<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if is_nullish(a) { b } else { a }
}

pub fn coalesce<'a>(chain: &[Js<'a>]) -> Js<'a> {
    let mut last = None;
    for v in chain {
        if !is_nullish(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

pub fn or<'a>(a: Js<'a>, b: Js<'a>) -> Js<'a> {
    if truthy(a) { a } else { b }
}

pub fn trim_str(v: Js<'_>) -> String {
    if is_nullish(v) {
        return String::new();
    }
    js_trim(&to_js_string(v)).to_owned()
}

pub fn trim_or_empty(v: Js<'_>) -> String {
    if truthy(v) {
        js_trim(&to_js_string(v)).to_owned()
    } else {
        String::new()
    }
}

pub fn lower_trim(v: Js<'_>) -> String {
    trim_or_empty(v).to_lowercase()
}

pub fn clamp_int(val: Js<'_>, min: f64, max: f64, fallback: f64) -> f64 {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return fallback;
    }
    let x = to_number(val);
    if !x.is_finite() {
        return fallback;
    }
    max.min(min.max(math_round(x)))
}

pub fn optional_positive_int(val: Js<'_>) -> Option<f64> {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(val);
    (x.is_finite() && x > 0.0).then(|| math_round(x))
}

pub fn positive_int_or_null(val: Js<'_>) -> Option<f64> {
    if is_nullish(val) || val.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(val);
    (x.is_finite() && x > 0.0).then(|| x.trunc())
}

pub fn is_integer_number(v: Js<'_>) -> bool {
    let x = to_number(v);
    x.is_finite() && x.fract() == 0.0
}

pub fn is_finite_number(v: Js<'_>) -> bool {
    to_number(v).is_finite()
}

pub fn opt_num(v: Option<f64>) -> Value {
    v.map(n).unwrap_or(Value::Null)
}

pub fn spread(v: Js<'_>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}
