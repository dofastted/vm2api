//! CRAG Authority wire protocol (`vm/crag-subscription.mjs:1561` `authority`): one
//! `POST <origin>/v1/host-subscriptions/<action>` per call, JSON `{host_id, ...extra}` (for
//! `migrate` just `extra`), `Authorization: Bearer <credential>` when the host has one, 8 s,
//! redirects refused, `{ok, data}` / `{ok:false, error:{code}}` envelopes.
//!
//! This module is the transport + envelope reading only; the `auth_forbidden` credential
//! recovery (which needs the host's stored entitlement) lives in
//! [`crate::subscription::HostSubscription::authority`].

use crate::error::CragError;
use crate::fetch::{Fetch, FetchRequest};
use crate::js;
use serde_json::{Map, Value};
use std::sync::Arc;
use std::time::Duration;

pub const AUTHORITY: &str = "https://www.vm2api.org";
/// `MAX_CRAG_HOST_ENTITLEMENT_BYTES` (crag-license.mjs).
pub const MAX_CRAG_HOST_ENTITLEMENT_BYTES: usize = 1536 * 1024;
const MAX_REPLY: usize = MAX_CRAG_HOST_ENTITLEMENT_BYTES + 32768;
const TIMEOUT: Duration = Duration::from_millis(8000);

/// `authorityErrors`: codes the Authority may answer with, and the status each must come with.
pub fn authority_error_status(code: &str) -> Option<u16> {
    Some(match code {
        "redeem_unavailable" => 404,
        "host_redeem_conflict" => 409,
        "issuer_mismatch" => 409,
        "payload_key_unknown" => 400,
        "host_binding_conflict" => 409,
        "host_subscription_inactive" => 403,
        "auth_forbidden" => 403,
        "not_found" => 404,
        "slot_limit_reached" => 409,
        "renewal_unavailable" => 409,
        "request_conflict" => 409,
        "payload_key_conflict" => 409,
        "host_transfer_cooldown" => 409,
        "invalid_request" => 400,
        _ => return None,
    })
}

/// `/^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i`.
pub fn is_authority_request_id(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => *c == b'4',
            19 => matches!(c.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Origin allowed for the Authority: the real one, or `http://127.0.0.1:<port>` (tests/mocks).
pub fn valid_origin(origin: &str) -> bool {
    if origin == AUTHORITY {
        return true;
    }
    let Some(port) = origin.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let b = port.as_bytes();
    !b.is_empty() && b.len() <= 5 && b[0] != b'0' && b.iter().all(u8::is_ascii_digit)
}

/// The Authority transport.
#[derive(Clone)]
pub struct AuthorityClient {
    origin: String,
    fetch: Arc<dyn Fetch>,
}

impl std::fmt::Debug for AuthorityClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityClient")
            .field("origin", &self.origin)
            .finish()
    }
}

impl AuthorityClient {
    pub fn new(origin: &str, fetch: Arc<dyn Fetch>) -> Result<Self, CragError> {
        if !valid_origin(origin) {
            return Err(CragError::unavailable());
        }
        Ok(Self {
            origin: origin.to_string(),
            fetch,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The request `authority(action, hostId, key, extra)` sends.
    pub fn request(
        &self,
        action: &str,
        host_id: &str,
        key: Option<&str>,
        extra: Option<&Map<String, Value>>,
    ) -> FetchRequest {
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("accept".to_string(), "application/json".to_string()),
        ];
        if let Some(k) = key.filter(|k| !k.is_empty()) {
            headers.push(("authorization".to_string(), format!("Bearer {k}")));
        }
        let body = if action == "migrate" {
            extra.map(|e| js::stringify(&Value::Object(e.clone())).into_bytes())
        } else {
            let mut m = Map::new();
            m.insert("host_id".into(), Value::String(host_id.to_string()));
            if let Some(e) = extra {
                for (k, v) in e {
                    m.insert(k.clone(), v.clone());
                }
            }
            Some(js::stringify(&Value::Object(m)).into_bytes())
        };
        FetchRequest {
            method: "POST".into(),
            url: format!("{}/v1/host-subscriptions/{action}", self.origin),
            headers,
            body,
            cache_no_store: true,
            timeout: TIMEOUT,
            max_body: MAX_REPLY,
        }
    }

    /// One call without credential recovery: the envelope's `data`, or the mapped failure.
    pub async fn call(
        &self,
        action: &str,
        host_id: &str,
        key: Option<&str>,
        extra: Option<&Map<String, Value>>,
    ) -> Result<Value, CragError> {
        let req = self.request(action, host_id, key, extra);
        let mut request_id: Option<String> = None;
        let mut code: Option<(String, u16)> = None;
        if let Ok(resp) = self.fetch.fetch(req).await {
            if let Some(id) = resp.header("x-request-id") {
                if is_authority_request_id(&id) {
                    request_id = Some(id);
                }
            }
            let status = resp.status;
            if let Some(envelope) = response_json(&resp) {
                let data = envelope
                    .get("data")
                    .filter(|d| d.is_object() || d.is_array());
                if resp.ok() && envelope.get("ok") == Some(&Value::Bool(true)) {
                    if let Some(data) = data {
                        return Ok(data.clone());
                    }
                }
                if envelope.get("ok") == Some(&Value::Bool(false)) {
                    let c = envelope
                        .get("error")
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str);
                    if let Some(c) = c {
                        if authority_error_status(c) == Some(status) {
                            code = Some((c.to_string(), status));
                        }
                    }
                }
            }
        }
        let mut err = match code {
            Some((c, s)) => CragError::new(&c, s),
            None => CragError::new("crag_subscription_authority_unavailable", 502),
        };
        err.authority_request_id = request_id;
        Err(err)
    }
}

/// `responseJson(response)`: JSON content type, a body, ≤ the entitlement cap + 32 KiB, strict
/// UTF-8 (leading BOM dropped), `JSON.parse`. `None` on any failure.
pub fn response_json(resp: &crate::fetch::FetchResponse) -> Option<Value> {
    let ct = resp.header("content-type").unwrap_or_default();
    if !js::is_json_content_type(&ct) {
        return None;
    }
    // A null-body status has no stream (`!response.body`).
    if matches!(resp.status, 101 | 204 | 205 | 304) {
        return None;
    }
    if resp.body.len() > MAX_REPLY {
        return None;
    }
    let text = crate::fsx::decode_utf8_fatal(&resp.body)?;
    js::parse(&text)
}
