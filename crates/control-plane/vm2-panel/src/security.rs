//! Credential extraction and cookies, ported from `src/lib/core/security.mjs`
//! (`hashKey` :8, `extractApiKey` :28-61, `parseCookie`/`extractPanelToken` :1342-1378,
//! `panelCookieSecure` :1381-1395, `panelSessionCookie`/`clearPanelSessionCookie` :1398-1414).

use crate::config::Env;
use crate::jscompat_local::{decode_uri_component, encode_uri_component, js_trim};
use crate::node_headers::NodeHeaders;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub const PANEL_TOKEN_PREFIX: &str = "kin-panel-";
/// Stored sessions of read-only panel roles (`gemini_viewer`, `pool_viewer`) carry this prefix
/// and are keyed by a domain-separated SHA-256 hash so the data-plane gateway can never spend a
/// viewer session as an API key (`core/security.mjs:READ_ONLY_PANEL_TOKEN_PREFIX`).
pub const READ_ONLY_PANEL_TOKEN_PREFIX: &str = "kin-panel-ro-";
pub const READ_ONLY_SESSION_HASH_DOMAIN: &str = "vm2api-panel-ro-session/v1:";
/// Stateless HMAC-SHA256 signed panel session for `pool_viewer` (`core/security.mjs:STATELESS_PANEL_TOKEN_PREFIX`).
pub const STATELESS_PANEL_TOKEN_PREFIX: &str = "kin-panel-pv.";
pub const PANEL_COOKIE: &str = "kin_panel_token";
pub const LEGACY_PANEL_COOKIE: &str = "kin_console_token";
pub const SESSION_TTL_SECS: u64 = 7 * 24 * 3600;

/// `hashKey(key)`: lowercase hex SHA-256.
pub fn hash_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// `panelSessionKey(token)`: domain-separated SHA-256 for `kin-panel-ro-*`, plain SHA-256 otherwise.
pub fn panel_session_key(token: &str) -> String {
    if token.starts_with(READ_ONLY_PANEL_TOKEN_PREFIX) {
        let mut h = Sha256::new();
        h.update(READ_ONLY_SESSION_HASH_DOMAIN.as_bytes());
        h.update(token.as_bytes());
        hex::encode(h.finalize())
    } else {
        hash_key(token)
    }
}

/// True when `role` is a read-only panel role (`gemini_viewer` / `pool_viewer`).
pub fn is_read_only_panel_role(role: &str) -> bool {
    matches!(role, "gemini_viewer" | "pool_viewer")
}

/// `auth.toLowerCase().startsWith('bearer ') ? auth.slice(7).trim() : None`.
fn bearer(auth: &str) -> Option<&str> {
    let head = auth.get(..7)?;
    if head.eq_ignore_ascii_case("bearer ") {
        Some(js_trim(&auth[7..]))
    } else {
        None
    }
}

/// `parseCookie(header)`: later duplicates win; values go through a forgiving `decodeURIComponent`.
pub fn parse_cookie(header: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(header) = header.filter(|h| !h.is_empty()) else {
        return out;
    };
    for part in header.split(';') {
        let Some(i) = part.find('=') else { continue };
        let k = js_trim(&part[..i]);
        let v = js_trim(&part[i + 1..]);
        if !k.is_empty() {
            out.insert(
                k.to_owned(),
                decode_uri_component(v).unwrap_or_else(|| v.to_owned()),
            );
        }
    }
    out
}

/// `extractPanelToken(req)`: Bearer `kin-panel-*` -> `x-panel-token` -> cookie `kin_panel_token` -> `kin_console_token`.
pub fn extract_panel_token(headers: &NodeHeaders) -> String {
    if let Some(t) = bearer(headers.get_or_empty("authorization")) {
        if t.starts_with(PANEL_TOKEN_PREFIX) {
            return t.to_owned();
        }
    }
    if let Some(raw) = headers.get("x-panel-token").filter(|v| !v.is_empty()) {
        let t = js_trim(raw);
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    let cookies = parse_cookie(headers.get("cookie"));
    for name in [PANEL_COOKIE, LEGACY_PANEL_COOKIE] {
        if let Some(v) = cookies.get(name).filter(|v| !v.is_empty()) {
            return v.clone();
        }
    }
    String::new()
}

/// True when [`extract_panel_token`] takes the token from a cookie (no Bearer `kin-panel-*`, no
/// `x-panel-token`). A browser attaches cookies by itself; it never adds those headers on its own.
/// Used by the cross-site write gate (SECURITY.md S-1).
pub fn panel_token_from_cookie(headers: &NodeHeaders) -> bool {
    if bearer(headers.get_or_empty("authorization"))
        .is_some_and(|t| t.starts_with(PANEL_TOKEN_PREFIX))
    {
        return false;
    }
    if headers
        .get("x-panel-token")
        .is_some_and(|v| !js_trim(v).is_empty())
    {
        return false;
    }
    let cookies = parse_cookie(headers.get("cookie"));
    [PANEL_COOKIE, LEGACY_PANEL_COOKIE]
        .iter()
        .any(|name| cookies.get(*name).is_some_and(|v| !v.is_empty()))
}

fn is_google_gemini_api_path(raw_url: &str) -> bool {
    let pathname = raw_url.split('?').next().unwrap_or("");
    pathname == "/v1beta/models"
        || pathname.starts_with("/v1beta/models/")
        || pathname == "/v1/models"
        || pathname.starts_with("/v1/models/")
}

/// `extractApiKey(req)` (`raw_url` is the request target as received).
pub fn extract_api_key(headers: &NodeHeaders, raw_url: &str) -> String {
    if let Some(t) = bearer(headers.get_or_empty("authorization")) {
        if t.starts_with(PANEL_TOKEN_PREFIX) {
            return String::new();
        }
        return t.to_owned();
    }
    if let Some(v) = headers.get("x-api-key").filter(|v| !v.is_empty()) {
        return js_trim(v).to_owned();
    }
    if let Some(v) = headers.get("x-goog-api-key").filter(|v| !v.is_empty()) {
        let t = js_trim(v);
        return if t.starts_with(PANEL_TOKEN_PREFIX) {
            String::new()
        } else {
            t.to_owned()
        };
    }
    if is_google_gemini_api_path(raw_url) {
        let parsed = url::Url::parse("http://127.0.0.1").and_then(|base| base.join(raw_url));
        if let Ok(u) = parsed {
            if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "key") {
                let t = js_trim(&v);
                if !t.is_empty() && !t.starts_with(PANEL_TOKEN_PREFIX) {
                    return t.to_owned();
                }
            }
        }
    }
    String::new()
}

/// `panelCookieSecure(req, env)`: `PUBLIC_SCHEME` -> `X-Forwarded-Proto` -> TLS socket.
pub fn panel_cookie_secure(headers: &NodeHeaders, encrypted: bool, env: &Env) -> bool {
    let scheme = js_trim(env.get("PUBLIC_SCHEME").unwrap_or("")).to_lowercase();
    if scheme == "https" {
        return true;
    }
    if scheme == "http" {
        return false;
    }
    let xf = headers.get_or_empty("x-forwarded-proto");
    let first = js_trim(xf.split(',').next().unwrap_or("")).to_lowercase();
    if first == "https" {
        return true;
    }
    if first == "http" {
        return false;
    }
    encrypted
}

/// `panelSessionCookie(token, { secure })` (7 days).
pub fn panel_session_cookie(token: &str, secure: bool) -> String {
    panel_session_cookie_with_max_age(token, secure, SESSION_TTL_SECS)
}

/// `panelSessionCookie(token, { secure, maxAgeSec })`.
pub fn panel_session_cookie_with_max_age(token: &str, secure: bool, max_age_secs: u64) -> String {
    let mut parts = vec![
        format!("{PANEL_COOKIE}={}", encode_uri_component(token)),
        "Path=/".to_owned(),
        format!("Max-Age={max_age_secs}"),
        "HttpOnly".to_owned(),
        "SameSite=Lax".to_owned(),
    ];
    if secure {
        parts.push("Secure".to_owned());
    }
    parts.join("; ")
}

/// `clearPanelSessionCookie({ secure })`.
pub fn clear_panel_session_cookie(secure: bool) -> String {
    let mut s = format!("{PANEL_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax");
    if secure {
        s.push_str("; Secure");
    }
    s
}

/// `timingSafeEqualStr(a, b)`.
pub fn timing_safe_equal_str(a: &str, b: &str) -> bool {
    crate::jscompat_local::timing_safe_eq(a.as_bytes(), b.as_bytes())
}
