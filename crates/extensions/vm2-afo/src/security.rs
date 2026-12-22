use sha2::{Digest, Sha256};
use vm2_panel::jscompat_local::encode_uri_component;
pub use vm2_panel::security::{PANEL_COOKIE, PANEL_TOKEN_PREFIX, hash_key, panel_cookie_secure};
/// Stored sessions of read-only panel roles (`gemini_viewer`, `pool_viewer`) carry this prefix
/// and are keyed by a domain-separated SHA-256 hash so the data-plane gateway can never spend a
/// viewer session as an API key (`core/security.mjs:READ_ONLY_PANEL_TOKEN_PREFIX`).
pub const READ_ONLY_PANEL_TOKEN_PREFIX: &str = "kin-panel-ro-";
pub const READ_ONLY_SESSION_HASH_DOMAIN: &str = "vm2api-panel-ro-session/v1:";
/// Stateless HMAC-SHA256 signed panel session for `pool_viewer` (`core/security.mjs:STATELESS_PANEL_TOKEN_PREFIX`).
pub const STATELESS_PANEL_TOKEN_PREFIX: &str = "kin-panel-pv.";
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
