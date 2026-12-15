//! What a Gemini panel handler answers: status, JSON body (none for a 304) and the headers the
//! handler itself sets. The panel package adds CORS / security headers and serializes the body
//! with its `json()` (the same `JSON.stringify` rules as Node).

use serde_json::{Map, Value};

/// `Cache-Control` every Gemini panel answer carries (`res.setHeader('Cache-Control', 'no-store')`,
/// routes.mjs:3983), except the cached inventory (`private, no-cache`).
pub const NO_STORE: &str = "no-store";
pub const PRIVATE_NO_CACHE: &str = "private, no-cache";

#[derive(Clone, Debug, PartialEq)]
pub struct PanelAnswer {
    pub status: u16,
    /// `None` only for a 304 Not Modified.
    pub body: Option<Value>,
    /// Header names as Node sets them (`Cache-Control`, `ETag`, `X-Snapshot-Cache`).
    pub headers: Vec<(&'static str, String)>,
}

impl PanelAnswer {
    /// `json(res, status, body)` after `Cache-Control: no-store`.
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

    /// `res.setHeader(name, value)`: replaces an earlier value of the same header.
    pub fn set_header(&mut self, name: &'static str, value: String) {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name, value));
    }
}

/// `ok(data)` = `json(res, 200, { ok: true, data })`.
pub fn ok(data: Value) -> PanelAnswer {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    m.insert("data".into(), data);
    PanelAnswer::json(200, Value::Object(m))
}

/// `fail(status, code, message = code, extra = null)` =
/// `json(res, status, { ok: false, error: { code, message, ...extra } })`.
pub fn fail(status: u16, code: &str, message: &str) -> PanelAnswer {
    fail_with(status, code, message, None)
}

/// `fail(status, code)` (message defaults to the code).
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

/// `json(res, 200, { ok: true, ...spread, data })` (config / usage-probe answers).
pub fn ok_spread(spread: &Map<String, Value>, data: Value) -> PanelAnswer {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    for (k, v) in spread {
        m.insert(k.clone(), v.clone());
    }
    m.insert("data".into(), data);
    PanelAnswer::json(200, Value::Object(m))
}

/// Object literal helper: `obj([("a", v), ...])` keeps the insertion order JS would.
pub fn obj<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}
