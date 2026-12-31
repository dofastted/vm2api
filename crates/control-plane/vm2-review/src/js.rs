use vm2_jscompat::json::Value;
use vm2_jscompat::string::eq_str;

pub fn nn<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v?.get(key).filter(|x| !x.is_nullish())
}

pub fn str_at<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a [u16]> {
    v?.get_str(key)
}

pub fn arr_at<'a>(v: Option<&'a Value>, key: &str) -> &'a [Value] {
    v.and_then(|v| v.get_array(key)).map_or(&[], Vec::as_slice)
}

pub fn is(v: Option<&Value>, key: &str, literal: &str) -> bool {
    str_at(v, key).is_some_and(|s| eq_str(s, literal))
}

pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(Value::truthy)
}

pub fn in_set(v: Option<&Value>, key: &str, set: &[&str]) -> bool {
    str_at(v, key).is_some_and(|s| set.iter().any(|t| eq_str(s, t)))
}

pub fn as_str(v: Option<&Value>) -> Option<&[u16]> {
    v.and_then(Value::as_str)
}

pub fn string_or_empty(v: Option<&Value>) -> vm2_jscompat::string::JsString {
    match v {
        Some(x) if x.truthy() => vm2_jscompat::json::to_js_string(x),
        _ => Vec::new(),
    }
}

pub fn number(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, vm2_jscompat::json::to_number)
}

pub fn is_integer(n: f64) -> bool {
    n.is_finite() && n.trunc() == n
}

pub fn is_true(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

pub fn not_false(v: Option<&Value>) -> bool {
    !matches!(v, Some(Value::Bool(false)))
}
