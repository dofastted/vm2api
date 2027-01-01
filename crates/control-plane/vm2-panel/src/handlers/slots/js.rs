use serde_json::{Map, Number, Value};

pub const NULL: Value = Value::Null;

pub fn at<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|v| v.as_object()).and_then(|o| o.get(k))
}

pub fn path<'a>(v: Option<&'a Value>, keys: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in keys {
        cur = at(cur, k);
    }
    cur
}

pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

pub fn present(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null))
}

pub fn or<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    for v in vals {
        if truthy(*v) {
            return *v;
        }
    }
    vals.last().copied().flatten()
}

pub fn or_null(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .find(|v| truthy(**v))
        .and_then(|v| v.cloned())
        .unwrap_or(Value::Null)
}

pub fn coalesce<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    for v in vals {
        if present(*v) {
            return *v;
        }
    }
    vals.last().copied().flatten()
}

pub fn coalesce_null(vals: &[Option<&Value>]) -> Value {
    coalesce(vals).cloned().unwrap_or(Value::Null)
}

pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

pub fn string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => num_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

pub fn string_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

pub fn trimmed(v: Option<&Value>) -> String {
    trim(&string_or_empty(v)).to_owned()
}

pub fn string_nullish(v: Option<&Value>) -> String {
    if present(v) { string(v) } else { String::new() }
}

pub fn str_to_number(raw: &str) -> f64 {
    let s = trim(raw);
    if s.is_empty() {
        return 0.0;
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let lower = s.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0f64, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    let ok = s
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'));
    if !ok || s.contains("inf") || s.contains("nan") {
        return f64::NAN;
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

pub fn number(v: Option<&Value>) -> f64 {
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
        Some(Value::String(s)) => str_to_number(s),
        Some(Value::Array(a)) => match a.len() {
            0 => 0.0,
            1 => str_to_number(&string(a.first())),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

pub fn number_or0(v: Option<&Value>) -> f64 {
    let n = number(v);
    if n.is_nan() { 0.0 } else { n }
}

pub fn finite(n: f64) -> bool {
    n.is_finite()
}

pub fn is_integer(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0))
}

pub fn num(n: f64) -> Value {
    if !n.is_finite() {
        return Value::Null;
    }
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        return Value::Number(Number::from(n as i64));
    }
    Number::from_f64(n)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub fn num_to_string(n: f64) -> String {
    vm2_slot::jscompat_local::json::js_number_to_string(n)
}

pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    (x + 0.5).floor()
}

pub fn date_parse(s: &str) -> Option<f64> {
    let s = trim(s);
    if s.is_empty() || !s.is_ascii() {
        return None;
    }
    if let Some(ms) = vm2_slot::lifecycle::parse_iso_ms(s) {
        return Some(ms as f64);
    }
    let b = s.as_bytes();
    if b.len() >= 16
        && matches!(b.get(10), Some(b'T' | b't'))
        && !s.ends_with(['Z', 'z'])
        && let Some(tail) = s.get(16..)
        && !tail.contains('+')
        && !tail.contains('-')
    {
        return vm2_slot::lifecycle::parse_iso_ms(&format!("{s}Z")).map(|v| v as f64);
    }
    None
}

pub fn date_parse_v(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::String(s)) => date_parse(s).unwrap_or(f64::NAN),
        Some(Value::Number(n)) => {
            let _ = n;
            f64::NAN
        }
        _ => f64::NAN,
    }
}

pub fn iso(ms: f64) -> String {
    vm2_slot::util::iso_from_ms(ms.floor() as i64)
}

#[derive(Default)]
pub struct Obj(pub Map<String, Value>);

impl Obj {
    pub fn new() -> Self {
        Self(Map::new())
    }
    pub fn set(&mut self, k: &str, v: impl Into<Value>) -> &mut Self {
        self.0.insert(k.to_owned(), v.into());
        self
    }
    pub fn opt(&mut self, k: &str, v: Option<Value>) -> &mut Self {
        if let Some(v) = v {
            self.0.insert(k.to_owned(), v);
        }
        self
    }
    pub fn spread(&mut self, src: Option<&Value>) -> &mut Self {
        if let Some(Value::Object(m)) = src {
            for (k, v) in m {
                self.0.insert(k.clone(), v.clone());
            }
        }
        self
    }
    pub fn build(self) -> Value {
        Value::Object(self.0)
    }
}

pub fn clone_obj(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

pub fn obj_or_empty(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(x @ Value::Object(_)) => Some(x),
        _ => None,
    }
}

pub fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}
