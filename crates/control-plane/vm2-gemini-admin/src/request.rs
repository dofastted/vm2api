//! The request as a Gemini panel handler sees it (after the panel gate: auth, ACL, tenant).

use crate::error::PanelError;
use crate::gemini_host::GeminiError;
use serde_json::{Map, Value};

/// `panelIdentity(req)` (admin/panel-acl.mjs): role + user name, plus `req.panelUserId`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelIdentity {
    /// `admin` | `integration` | `user` (tenant) | `buyer`.
    pub role: String,
    /// Panel user name (`ident.user`).
    pub user: Option<String>,
    /// `req.panelUserId || req.auth?.userId`.
    pub user_id: Option<String>,
}

impl PanelIdentity {
    pub fn admin() -> Self {
        Self {
            role: "admin".into(),
            user: Some("admin".into()),
            user_id: None,
        }
    }

    /// `actorFromReq(req)` = `ident.user || ident.role || 'operator'`.
    pub fn actor(&self) -> String {
        match (&self.user, self.role.as_str()) {
            (Some(u), _) if !u.is_empty() => u.clone(),
            (_, r) if !r.is_empty() => r.to_owned(),
            _ => "operator".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PanelRequest {
    pub method: String,
    /// Normalized pathname the router matched.
    pub path: String,
    /// `req.url` exactly as received (path + query).
    pub raw_url: String,
    /// Lower-case header names.
    pub headers: Vec<(String, String)>,
    /// The whole request body (the panel layer buffers it; limits are applied per route here).
    pub body: Vec<u8>,
    pub identity: PanelIdentity,
    /// `req.apiKeyKind === 'master'` (master key or integration delegation).
    pub api_key_master: bool,
    /// Integration readers must distinguish a failed refresh from ordinary SWR.
    pub integration: bool,
    /// `sameOriginPost(req, publicBaseUrl)`, evaluated by the panel gate.
    pub same_origin: bool,
}

impl PanelRequest {
    pub fn new(method: &str, raw_url: &str) -> Self {
        let path = raw_url.split(['?', '#']).next().unwrap_or("").to_owned();
        Self {
            method: method.to_owned(),
            path,
            raw_url: raw_url.to_owned(),
            identity: PanelIdentity::admin(),
            ..Self::default()
        }
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `new URL(req.url || PANEL_PATH, 'http://127.0.0.1').searchParams.get(name)`.
    pub fn query(&self, name: &str) -> Option<String> {
        query_param(&self.raw_url, name)
    }

    /// `readBody(req, maxBytes)` (http/respond.mjs:265): over the limit -> 413, empty -> `{}`,
    /// bad JSON -> 400.
    pub fn read_body(&self, max_bytes: usize) -> Result<Value, PanelError> {
        if self.body.len() > max_bytes {
            return Err(GeminiError::with_message(
                "body_too_large",
                413,
                &format!("Request body exceeds limit of {max_bytes} bytes"),
            )
            .into());
        }
        let raw = String::from_utf8_lossy(&self.body);
        if raw.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        // V8's `JSON.parse` semantics and SyntaxError text (P9: same reader as the panel gate).
        vm2_panel::body::js_json_parse(&raw).map_err(|e| {
            GeminiError::with_message(
                "invalid_json",
                400,
                &format!("Request body is not valid JSON: {e}"),
            )
            .into()
        })
    }
}

/// `URLSearchParams#get` on the query of a request target.
pub fn query_param(raw_url: &str, name: &str) -> Option<String> {
    let without_fragment = raw_url.split('#').next().unwrap_or("");
    let query = without_fragment.split_once('?').map(|(_, q)| q)?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}
