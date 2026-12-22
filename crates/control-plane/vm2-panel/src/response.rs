//! Response envelopes and error bodies, as the Node panel writes them.
//!
//! * `panel.ok(data, meta)` -> `{ ok: true, data, meta? }` (`src/lib/admin/panel-api.mjs:168`).
//! * `makeError({ type, code, message, status, ... })` -> `{ error: { type, code, message, param?, details? } }`
//!   (`src/lib/core/errors.mjs:562`).
//! * Panel-style failures -> `{ ok: false, error: { code, message, ... } }`.
//! * `negotiateEncoding` (`src/lib/http/respond.mjs:34-90`) and the JSON compression rules of
//!   `json()` (`respond.mjs:425-508`) are applied by the outer layer in [`crate::app`].
//!
//! 401 is reserved for authentication failures: [`json`] refuses to build it (it would make the
//! web console drop the session); the only 401 builders live in [`crate::auth`].

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};

/// Marker extension: the body is a JSON document produced by [`json`] (eligible for compression).
#[derive(Clone, Copy, Debug)]
pub struct JsonBody;

/// Serialize `body` as `application/json; charset=utf-8`.
///
/// A 401 status is turned into 500 (and asserts in debug builds): only `crate::auth` answers 401,
/// and `tests/no_stray_401.rs` checks that no other module names the status.
pub fn json(status: StatusCode, body: &Value) -> Response {
    let status = if status == StatusCode::UNAUTHORIZED {
        debug_assert!(false, "unauthorized status outside crate::auth");
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        status
    };
    build_json(status, body)
}

fn build_json(status: StatusCode, body: &Value) -> Response {
    let text = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut res = Response::new(Body::from(text));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    res.extensions_mut().insert(JsonBody);
    res
}

/// `panel.ok(data)`.
pub fn ok(data: Value) -> Value {
    json!({ "ok": true, "data": data })
}

/// `panel.ok(data, meta)`.
pub fn ok_with_meta(data: Value, meta: Value) -> Value {
    json!({ "ok": true, "data": data, "meta": meta })
}

/// `makeError({ type, code, message })` body.
pub fn make_error_body(kind: &str, code: &str, message: &str) -> Value {
    json!({ "error": { "type": kind, "code": code, "message": message } })
}

/// `{ ok: false, error: { code, message } }`.
pub fn fail_body(code: &str, message: &str) -> Value {
    json!({ "ok": false, "error": { "code": code, "message": message } })
}

/// `{ ok: false, error: { ...fields } }` with arbitrary error fields (in the given order).
pub fn fail_body_with(fields: Map<String, Value>) -> Value {
    json!({ "ok": false, "error": Value::Object(fields) })
}

/// The panel 404 at the end of the `/api/panel` block (`panel-routes.mjs:12141`).
pub fn panel_route_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "type": "not_found_error", "code": "not_found", "message": "panel route not found" } }),
    )
}

/// The server-wide 404 for unknown `/admin/*` paths (`server.mjs:3204`).
pub fn server_not_found(path: &str) -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "error": { "message": format!("not found: {path}") } }),
    )
}

/// Registered-but-not-yet-ported endpoint. 501, never 404/401, so the console shows a plain error.
pub fn not_implemented(method: &str, path_pattern: &str) -> Response {
    json(
        StatusCode::NOT_IMPLEMENTED,
        &json!({
            "ok": false,
            "error": {
                "type": "api_error",
                "code": "not_implemented",
                "message": format!("Rust 面板尚未实现该接口：{method} {path_pattern}"),
                "route": { "method": method, "path": path_pattern },
            }
        }),
    )
}

/// `server.mjs:3205-3217`: an unexpected failure (no structured body) -> 500 `internal error`.
pub fn internal_error() -> Response {
    json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "error": { "message": "internal error", "type": "server_error" } }),
    )
}

/// A response built from an explicit status, body and extra headers (handlers' error path).
#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub body: Value,
    pub headers: Vec<(header::HeaderName, HeaderValue)>,
}

impl ApiError {
    pub fn new(status: StatusCode, body: Value) -> Self {
        Self {
            status,
            body,
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: header::HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    /// `makeError({ type, code, message, status })`.
    pub fn make(status: StatusCode, kind: &str, code: &str, message: &str) -> Self {
        Self::new(status, make_error_body(kind, code, message))
    }

    /// `{ ok:false, error:{ code, message } }`.
    pub fn fail(status: StatusCode, code: &str, message: &str) -> Self {
        Self::new(status, fail_body(code, message))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = json(self.status, &self.body);
        for (k, v) in self.headers {
            res.headers_mut().insert(k, v);
        }
        res
    }
}

/// Accept-Encoding negotiation (`negotiateEncoding(header, ['br','gzip'])`).
pub fn negotiate_encoding(header: Option<&str>) -> Option<&'static str> {
    negotiate_encoding_with_identity(header).0
}

/// The preferred encoding and whether a caller may fall back to an uncompressed response.
pub fn negotiate_encoding_with_identity(header: Option<&str>) -> (Option<&'static str>, bool) {
    let Some(header) = header.filter(|h| !h.is_empty()) else {
        return (None, true);
    };
    const AVAILABLE: [&str; 2] = ["br", "gzip"];
    let mut explicit: Vec<(String, f64)> = Vec::new();
    let mut wildcard: Option<f64> = None;
    for part in header.split(',') {
        let trimmed = crate::jscompat_local::js_trim(part);
        if trimmed.is_empty() {
            continue;
        }
        let lowered = trimmed.to_lowercase();
        let mut pieces = lowered.split(';');
        let enc_raw = crate::jscompat_local::js_trim(pieces.next().unwrap_or(""));
        let enc = if enc_raw == "x-gzip" { "gzip" } else { enc_raw };
        if enc.is_empty() {
            continue;
        }
        let mut q = 1.0f64;
        let mut valid_q = true;
        for param in pieces {
            let Some(eq) = param.find('=').filter(|i| *i > 0) else {
                continue;
            };
            let k = crate::jscompat_local::js_trim(&param[..eq]);
            let v = crate::jscompat_local::js_trim(&param[eq + 1..]);
            if k == "q" {
                if !is_rfc_qvalue(v) {
                    valid_q = false;
                    break;
                }
                q = v.parse().unwrap_or(0.0);
            }
        }
        if !valid_q {
            continue;
        }
        if enc == "*" {
            if wildcard.is_none_or(|w| q > w) {
                wildcard = Some(q);
            }
        } else if enc == "identity" || AVAILABLE.contains(&enc) {
            match explicit.iter_mut().find(|(e, _)| e == enc) {
                Some((_, prev)) => {
                    if q > *prev {
                        *prev = q;
                    }
                }
                None => explicit.push((enc.to_owned(), q)),
            }
        }
    }
    let get = |e: &str| explicit.iter().find(|(k, _)| k == e).map(|(_, q)| *q);
    let mut best: Option<&'static str> = None;
    let mut best_q = 0.0;
    for candidate in AVAILABLE {
        let q = get(candidate).unwrap_or(wildcard.unwrap_or(0.0));
        if q > best_q {
            best = Some(candidate);
            best_q = q;
        }
    }
    let identity = get("identity");
    if identity.is_some_and(|q| q > best_q) {
        best = None;
    }
    (best, identity.or(wildcard) != Some(0.0))
}

/// `/^(?:0(?:\.\d+)?|1(?:\.0+)?)$/`.
fn is_rfc_qvalue(v: &str) -> bool {
    let b = v.as_bytes();
    match b.first() {
        Some(b'0') => {
            b.len() == 1 || (b.len() > 2 && b[1] == b'.' && b[2..].iter().all(u8::is_ascii_digit))
        }
        Some(b'1') => {
            b.len() == 1 || (b.len() > 2 && b[1] == b'.' && b[2..].iter().all(|c| *c == b'0'))
        }
        _ => false,
    }
}
