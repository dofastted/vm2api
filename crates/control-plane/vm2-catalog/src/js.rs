use serde_json::{Map, Value};

pub fn is_obj(v: &Value) -> bool {
    v.is_object()
}

pub fn obj(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

pub fn entries(m: &Map<String, Value>) -> Vec<(String, Value)> {
    crate::gemini_policy::js::ordered_entries(m)
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn truthy(v: Option<&Value>) -> bool {
    vm2_core::jscompat_local::value::truthy(v)
}

pub fn num(v: Option<&Value>) -> f64 {
    vm2_core::jscompat_local::value::to_number(v)
}

pub fn string(v: Option<&Value>) -> String {
    vm2_core::jscompat_local::value::to_js_string(v)
}

pub fn number(x: f64) -> Value {
    vm2_core::jscompat_local::json::num(x)
}

pub fn sort_key(v: Option<&Value>, d: f64) -> f64 {
    match v {
        None | Some(Value::Null) => d,
        other => num(other),
    }
}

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
