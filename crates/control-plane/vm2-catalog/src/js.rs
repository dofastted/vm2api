//! The JS value semantics the policy documents need (object spread, truthiness, `Number()`,
//! `localeCompare` on model ids).

use serde_json::{Map, Value};

/// `typeof v === 'object' && v !== null && !Array.isArray(v)` (the policy code only spreads
/// plain objects).
pub fn is_obj(v: &Value) -> bool {
    v.is_object()
}

/// `{ ...v }` of a plain object (anything else spreads nothing).
pub fn obj(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

/// `Object.entries(m)` in JS property order (array-index keys first, ascending).
pub fn entries(m: &Map<String, Value>) -> Vec<(String, Value)> {
    crate::gemini_policy::js::ordered_entries(m)
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// JS truthiness of an optional property read.
pub fn truthy(v: Option<&Value>) -> bool {
    vm2_core::jscompat_local::value::truthy(v)
}

/// `Number(v)`.
pub fn num(v: Option<&Value>) -> f64 {
    vm2_core::jscompat_local::value::to_number(v)
}

/// `String(v)`.
pub fn string(v: Option<&Value>) -> String {
    vm2_core::jscompat_local::value::to_js_string(v)
}

/// JSON number the way `JSON.stringify` prints it.
pub fn number(x: f64) -> Value {
    vm2_core::jscompat_local::json::num(x)
}

/// `(x.sort ?? d)` as the numeric sort key (`NaN` compares as equal, like the JS comparator).
pub fn sort_key(v: Option<&Value>, d: f64) -> f64 {
    match v {
        None | Some(Value::Null) => d,
        other => num(other),
    }
}

/// `String#localeCompare` (ICU root) on ASCII model ids: punctuation before digits before
/// letters, case-insensitive first, then lower case before upper case (vm2-dataplane D4-06).
pub fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn key(c: char) -> (u8, u32) {
        if let Some(i) = PUNCT.find(c) {
            return (0, i as u32);
        }
        match c {
            '0'..='9' => (1, c as u32),
            'a'..='z' => (2, c as u32),
            'A'..='Z' => (2, c.to_ascii_lowercase() as u32),
            _ => (3, c as u32),
        }
    }
    let ka: Vec<(u8, u32)> = a.chars().map(key).collect();
    let kb: Vec<(u8, u32)> = b.chars().map(key).collect();
    ka.cmp(&kb).then_with(|| {
        let ca: Vec<bool> = a.chars().map(|c| c.is_ascii_uppercase()).collect();
        let cb: Vec<bool> = b.chars().map(|c| c.is_ascii_uppercase()).collect();
        ca.cmp(&cb)
    })
}

/// String items of a JS array (`String(x || '')` per item; non-arrays give `[]`).
pub fn str_items(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                if truthy(Some(x)) {
                    string(Some(x))
                } else {
                    String::new()
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}
