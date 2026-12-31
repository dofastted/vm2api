use serde_json::{Map, Value};

pub const NO_STORE: &str = "no-store";
pub const PRIVATE_NO_CACHE: &str = "private, no-cache";

#[derive(Clone, Debug, PartialEq)]
pub struct PanelAnswer {
    pub status: u16,
    pub body: Option<Value>,
    pub headers: Vec<(&'static str, String)>,
}

impl PanelAnswer {
    pub fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
            headers: vec![("Cache-Control", NO_STORE.to_owned())],
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn set_header(&mut self, name: &'static str, value: String) {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name, value));
    }
}

pub fn ok(data: Value) -> PanelAnswer {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    m.insert("data".into(), data);
    PanelAnswer::json(200, Value::Object(m))
}

pub fn fail(status: u16, code: &str, message: &str) -> PanelAnswer {
    fail_with(status, code, message, None)
}

pub fn fail_code(status: u16, code: &str) -> PanelAnswer {
    fail_with(status, code, code, None)
}

pub fn fail_with(
    status: u16,
    code: &str,
    message: &str,
    extra: Option<Map<String, Value>>,
) -> PanelAnswer {
    let mut e = Map::new();
    e.insert("code".into(), Value::from(code));
    e.insert("message".into(), Value::from(message));
    if let Some(extra) = extra {
        for (k, v) in extra {
            e.insert(k, v);
        }
    }
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(false));
    m.insert("error".into(), Value::Object(e));
    PanelAnswer::json(status, Value::Object(m))
}

pub fn ok_spread(spread: &Map<String, Value>, data: Value) -> PanelAnswer {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    for (k, v) in spread {
        m.insert(k.clone(), v.clone());
    }
    m.insert("data".into(), data);
    PanelAnswer::json(200, Value::Object(m))
}

pub fn obj<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}
