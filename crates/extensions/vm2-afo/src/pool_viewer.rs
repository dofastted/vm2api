//! Read-only pool viewer (`pool_viewer` panel role), ported 1:1 from `pool-viewer.mjs`.
//!
//! - Routes: GET only, the same allowlist as the Gemini viewer's stock pages (`vms`, `gemini`,
//!   `pool/stream`, `usage-logs`, `request-logs` detail/attempts/stats, `onboarding`).
//! - Stateless session token: `kin-panel-pv.<b64u {u, uid, iat, exp, n}>.<b64u HMAC-SHA256>`
//!   signed with `HMAC-SHA256(share_secret, "pool-viewer-session/v1")`. Never stored in
//!   `panel_sessions`, so `/v1` cannot spend it as an API key and it has a fixed 1h expiry.
//! - Payloads: `sanitize_viewer_payload(..., keep_plan: true)` -> strip secrets (+ infra keys on
//!   `/vms` and `/gemini`) -> mask emails -> filter `/vms` and `/gemini` to the pool's 7-day scope.

use crate::gemini_viewer::{mask_email, sanitize_viewer_payload, viewer_panel_route_allowed};
use crate::security::STATELESS_PANEL_TOKEN_PREFIX;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::HashSet;
use std::sync::LazyLock;
use subtle::ConstantTimeEq;
use vm2_panel::session::SessionEntry;

type HmacSha256 = Hmac<Sha256>;

pub const POOL_VIEWER_ROLE: &str = "pool_viewer";
pub const POOL_VIEWER_DEFAULT_USER: &str = "heyroute-pool";
pub const POOL_VIEWER_USER_KEY: &str = "pool_viewer.user";
pub const POOL_VIEWER_TOKEN_PREFIX: &str = STATELESS_PANEL_TOKEN_PREFIX;

/// `derivePoolViewerKey(shareSecret)`: `HMAC-SHA256(shareSecret, "pool-viewer-session/v1")`.
pub fn derive_pool_viewer_key(share_secret: &str) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(share_secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(b"pool-viewer-session/v1");
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// `signPoolViewerToken(claims, key)`.
pub fn sign_pool_viewer_token(claims: &Value, key: &[u8]) -> String {
    let json_bytes = serde_json::to_vec(claims).unwrap_or_default();
    let body = URL_SAFE_NO_PAD.encode(json_bytes);
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(body.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{POOL_VIEWER_TOKEN_PREFIX}{body}.{sig}")
}

/// `verifyPoolViewerToken(token, { key, now, notBefore })`.
pub fn verify_pool_viewer_token(
    token: &str,
    key: &[u8],
    now_ms: i64,
    not_before_ms: i64,
) -> Option<SessionEntry> {
    if key.is_empty() {
        return None;
    }
    let rest = token.strip_prefix(POOL_VIEWER_TOKEN_PREFIX)?;
    let dot = rest.find('.')?;
    if dot == 0 {
        return None;
    }
    let body = &rest[..dot];
    let sig_b64 = &rest[dot + 1..];
    let sig = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(body.as_bytes());
    let want = mac.finalize().into_bytes();
    if sig.len() != want.len() || !bool::from(sig.as_slice().ct_eq(want.as_slice())) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(body).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let obj = claims.as_object()?;
    let u = obj.get("u")?.as_str()?;
    if u.is_empty() {
        return None;
    }
    let exp_s = obj.get("exp")?.as_f64()?;
    let iat_s = obj.get("iat")?.as_f64()?;
    if !exp_s.is_finite() || !iat_s.is_finite() {
        return None;
    }
    let exp_ms = (exp_s * 1000.0) as i64;
    let iat_ms = (iat_s * 1000.0) as i64;
    if now_ms >= exp_ms {
        return None;
    }
    // Same second as the cutoff counts as before it: revoke-all never misses a session.
    if not_before_ms > 0 && iat_ms <= not_before_ms {
        return None;
    }
    // Reject tokens with malformed restriction claims at verification time (fail closed).
    parse_claims_restrictions(obj).ok()?;
    let user_id = obj
        .get("uid")
        .filter(|v| !v.is_null())
        .and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    Some(SessionEntry {
        user: u.to_owned(),
        role: Some(POOL_VIEWER_ROLE.to_owned()),
        buyer: None,
        exp: exp_ms,
        user_id,
    })
}

/// Verified scope restrictions carried inside a stateless `kin-panel-pv.<b64u>.<sig>` token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolViewerRestrictions {
    pub platforms: Option<HashSet<String>>,
    pub hide_logs: bool,
}

fn parse_claims_restrictions(
    obj: &Map<String, Value>,
) -> Result<PoolViewerRestrictions, &'static str> {
    let hide_logs = match obj.get("nl") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("invalid_pool_viewer_nl"),
    };
    let platforms = match obj.get("pl") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Array(_)) => {
            // Normalize platform aliases (e.g. codex -> openai, anthropic -> claude, google -> gemini).
            // When `pl` is explicitly present as an array, an empty or unrecognized list stays
            // `Some(empty)` (deny all platforms, fail closed) rather than `None` (unrestricted).
            let norm = crate::pool_share::normalize_platforms(Some(v)).unwrap_or_default();
            Some(norm.into_iter().collect::<HashSet<String>>())
        }
        Some(_) => return Err("invalid_pool_viewer_pl"),
    };
    Ok(PoolViewerRestrictions {
        platforms,
        hide_logs,
    })
}

/// Parse optional scope restrictions `(platforms, hide_logs)` from the exact token that passed
/// panel authentication.
///
/// Non-stateless tokens (e.g., stored `kin-panel-ro-...` sessions) have no embedded claims and
/// return unrestricted defaults. Any malformed `kin-panel-pv.` token fails closed (`Err`).
pub fn parse_pool_viewer_restrictions(token: &str) -> Result<PoolViewerRestrictions, &'static str> {
    let token = token.trim();
    let Some(rest) = token.strip_prefix(POOL_VIEWER_TOKEN_PREFIX) else {
        return Ok(PoolViewerRestrictions::default());
    };
    let Some(dot) = rest.find('.') else {
        return Err("malformed_pool_viewer_token");
    };
    if dot == 0 || dot + 1 >= rest.len() {
        return Err("malformed_pool_viewer_token");
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(&rest[..dot])
        .map_err(|_| "malformed_pool_viewer_token")?;
    let claims =
        serde_json::from_slice::<Value>(&decoded).map_err(|_| "malformed_pool_viewer_token")?;
    let obj = claims.as_object().ok_or("malformed_pool_viewer_token")?;
    parse_claims_restrictions(obj)
}

/// Extract optional scope restrictions `(platforms, hide_logs)` from request headers using the
/// exact same token precedence as panel authentication (`vm2_panel::security::extract_panel_token`:
/// `Bearer kin-panel-*` -> `x-panel-token` -> `kin_panel_token` / `kin_console_token` cookie).
///
/// Malformed `kin-panel-pv.` tokens fail closed (`Err`) instead of being treated as unrestricted.
pub fn extract_pool_viewer_restrictions(
    headers: &vm2_panel::node_headers::NodeHeaders,
) -> Result<(Option<HashSet<String>>, bool), &'static str> {
    let token = vm2_panel::security::extract_panel_token(headers);
    let r = parse_pool_viewer_restrictions(&token)?;
    Ok((r.platforms, r.hide_logs))
}

/// `poolViewerRouteAllowed(method, path)`.
pub fn pool_viewer_route_allowed(method: &str, path: &str) -> bool {
    viewer_panel_route_allowed(method, path)
}

/// `poolViewerLogsOwner(req)`: `"keys:<id1>,<id2>"`.
pub fn pool_viewer_logs_owner(keys: &[String]) -> String {
    format!("keys:{}", keys.join(","))
}

static EMAIL_KEY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|_)email$|Email$").unwrap());
static SECRET_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|_)(token|tokens|secret|password|passwd|cookie|cookies|api_key|private_key|session_key|access_token|refresh_token)$").unwrap()
});
const INFRA_KEYS: &[&str] = &[
    "proxy",
    "proxy_id",
    "ip",
    "container",
    "machine",
    "ssh",
    "host_ip",
    "public_ip",
    "computer_profile",
    "codex_kernel",
    "physical_features",
    "fingerprint",
    "account_uuid",
    "org_uuid",
    "supplier",
    "supplier_id",
    "supplier_name",
    "owner_user_id",
    "node_id",
    "openai_degradation",
];

fn strip_secrets_deep(value: Value, infra: bool, depth: usize) -> Value {
    if depth > 12 {
        return value;
    }
    match value {
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| strip_secrets_deep(v, infra, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if !k.starts_with("has_") && SECRET_KEY_RE.is_match(&k) {
                    continue;
                }
                if infra && INFRA_KEYS.contains(&k.as_str()) {
                    continue;
                }
                out.insert(k, strip_secrets_deep(v, infra, depth + 1));
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn mask_emails_deep(value: Value, depth: usize) -> Value {
    if depth > 12 {
        return value;
    }
    match value {
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| mask_emails_deep(v, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if EMAIL_KEY_RE.is_match(&k) {
                    if let Value::String(ref s) = v {
                        if s.contains('@') {
                            out.insert(k, mask_email(s).map(Value::String).unwrap_or(Value::Null));
                            continue;
                        }
                    }
                }
                out.insert(k, mask_emails_deep(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn mask_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= 2 {
        let head = chars.first().copied().map(String::from).unwrap_or_default();
        format!("{head}***")
    } else {
        let head: String = chars[..2].iter().collect();
        format!("{head}***")
    }
}

fn slim_proxy_view(view: Option<&Value>) -> Value {
    let Some(obj) = view.and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut out = Map::new();
    for k in [
        "status",
        "enabled",
        "blocked_reason",
        "latency_ms",
        "last_probe_at",
        "geo",
    ] {
        if let Some(v) = obj.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

/// `sanitizePoolViewerPayload(path, payload, { vmIds, proxyById })`.
pub fn sanitize_pool_viewer_payload(
    path: &str,
    payload: Value,
    vm_ids: Option<&HashSet<String>>,
    proxy_by_id: Option<&std::collections::HashMap<String, Value>>,
) -> Value {
    if !payload.is_object() {
        return payload;
    }
    let infra = path == "/api/panel/vms" || path == "/api/panel/gemini";
    let step1 = sanitize_viewer_payload(path, payload, None, proxy_by_id, true);
    let step2 = strip_secrets_deep(step1, infra, 0);
    let mut out = mask_emails_deep(step2, 0);

    let data_obj = if out.get("data").is_some_and(Value::is_object) {
        out.get_mut("data").and_then(Value::as_object_mut)
    } else {
        out.as_object_mut()
    };
    let Some(data) = data_obj else {
        return out;
    };

    if path == "/api/panel/vms" {
        if let Some(Value::Array(items)) = data.get_mut("items") {
            let filtered: Vec<Value> = std::mem::take(items)
                .into_iter()
                .filter(|vm| {
                    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
                    vm_ids.is_some_and(|set| set.contains(id))
                })
                .map(|mut vm| {
                    if let Some(obj) = vm.as_object_mut() {
                        if let Some(name) = obj.get("name").and_then(Value::as_str) {
                            if !name.is_empty() {
                                obj.insert("name".to_owned(), Value::String(mask_name(name)));
                            }
                        }
                    }
                    vm
                })
                .collect();
            let len = filtered.len();
            *items = filtered;
            if data.get("total").is_some_and(Value::is_number) {
                data.insert("total".to_owned(), Value::from(len));
            }
        }
        data.insert("viewer_usage".to_owned(), Value::Null);
    }

    if path == "/api/panel/gemini" {
        if let Some(Value::Array(envs)) = data.get_mut("environments") {
            let filtered: Vec<Value> = std::mem::take(envs)
                .into_iter()
                .filter(|env| {
                    let raw_id = env.get("id").and_then(Value::as_str).unwrap_or("");
                    let key = format!(
                        "gemini:{}",
                        raw_id.strip_prefix("gemini:").unwrap_or(raw_id)
                    );
                    vm_ids.is_some_and(|set| set.contains(&key))
                })
                .map(|mut env| {
                    if let Some(obj) = env.as_object_mut() {
                        let slim = slim_proxy_view(obj.get("proxy_view"));
                        obj.insert("proxy_view".to_owned(), slim);
                    }
                    env
                })
                .collect();
            *envs = filtered;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stateless_token_roundtrip_and_revocation() {
        let key = derive_pool_viewer_key("super-secret-at-least-32-chars-long-value");
        let iat = 1_700_000_000_i64;
        let claims = json!({
            "u": "heyroute-pool",
            "uid": "user-123",
            "iat": iat,
            "exp": iat + 3600,
            "n": "abc123",
        });
        let tok = sign_pool_viewer_token(&claims, &key);
        assert!(tok.starts_with(POOL_VIEWER_TOKEN_PREFIX));
        // Valid before exp and after not_before
        let entry = verify_pool_viewer_token(&tok, &key, (iat + 100) * 1000, (iat - 1) * 1000)
            .expect("should verify");
        assert_eq!(entry.user, "heyroute-pool");
        assert_eq!(entry.role.as_deref(), Some("pool_viewer"));
        assert_eq!(entry.user_id.as_deref(), Some("user-123"));
        // Revoked when iat * 1000 <= not_before
        assert!(verify_pool_viewer_token(&tok, &key, (iat + 100) * 1000, iat * 1000).is_none());
        // Expired
        assert!(verify_pool_viewer_token(&tok, &key, (iat + 3600) * 1000, 0).is_none());
        // Wrong key
        let bad_key = derive_pool_viewer_key("different-secret-at-least-32-chars-long");
        assert!(verify_pool_viewer_token(&tok, &bad_key, (iat + 100) * 1000, 0).is_none());
    }

    #[test]
    fn sanitize_pool_viewer_keeps_plan_masks_email_and_strips_infra() {
        let mut vm_ids = HashSet::new();
        vm_ids.insert("vm-1".to_owned());
        let payload = json!({
            "ok": true,
            "data": {
                "total": 2,
                "items": [
                    {
                        "id": "vm-1",
                        "name": "alice",
                        "email": "alice@example.com",
                        "plan": "Claude Max 20x",
                        "subscription_type": "max",
                        "proxy": { "host": "1.2.3.4" },
                        "access_token": "secret-tok",
                        "has_token": true,
                        "supplier_id": "sup-1",
                        "estimate_5h": 12.3
                    },
                    {
                        "id": "vm-2",
                        "name": "bob",
                        "email": "bob@example.com"
                    }
                ]
            }
        });
        let out = sanitize_pool_viewer_payload("/api/panel/vms", payload, Some(&vm_ids), None);
        let items = out["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(out["data"]["total"], 1);
        assert_eq!(items[0]["email"], "al***@example.com");
        assert_eq!(items[0]["name"], "al***");
        assert_eq!(items[0]["plan"], "Claude Max 20x");
        assert_eq!(items[0]["plan_hidden"], false);
        assert_eq!(items[0]["has_token"], true);
        assert!(items[0].get("proxy").is_none());
        assert!(items[0].get("access_token").is_none());
        assert!(items[0].get("supplier_id").is_none());
        assert!(items[0].get("estimate_5h").is_none());
    }

    #[test]
    fn extract_pool_viewer_restrictions_parses_platforms_and_hide_logs() {
        let key = derive_pool_viewer_key("placeholder-secret-at-least-32-chars-long");
        let claims = json!({
            "u": "demo-viewer",
            "uid": "user-demo-1",
            "iat": 1_700_000_000_i64,
            "exp": 1_700_003_600_i64,
            "pl": ["Anthropic", " codex ", "Google"],
            "nl": true,
        });
        let tok = sign_pool_viewer_token(&claims, &key);
        let headers =
            vm2_panel::node_headers::NodeHeaders::from_pairs([("x-panel-token", tok.as_str())]);
        let (platforms, hide_logs) = extract_pool_viewer_restrictions(&headers).unwrap();
        assert!(hide_logs);
        let platforms = platforms.expect("expected platform set");
        assert!(platforms.contains("claude"));
        assert!(platforms.contains("openai"));
        assert!(platforms.contains("gemini"));

        // Single token via Bearer header and via official panel session cookie.
        let auth_hdr = format!("Bearer {tok}");
        let hdrs_bearer = vm2_panel::node_headers::NodeHeaders::from_pairs([(
            "authorization",
            auth_hdr.as_str(),
        )]);
        assert_eq!(
            extract_pool_viewer_restrictions(&hdrs_bearer).unwrap(),
            (Some(platforms.clone()), true)
        );
        let cookie_hdr = format!("kin_panel_token={tok}");
        let hdrs_cookie =
            vm2_panel::node_headers::NodeHeaders::from_pairs([("cookie", cookie_hdr.as_str())]);
        assert_eq!(
            extract_pool_viewer_restrictions(&hdrs_cookie).unwrap(),
            (Some(platforms), true)
        );

        let empty = vm2_panel::node_headers::NodeHeaders::default();
        assert_eq!(
            extract_pool_viewer_restrictions(&empty).unwrap(),
            (None, false)
        );

        // Fail closed on malformed kin-panel-pv token and on empty/unknown pl arrays.
        let bad_hdrs = vm2_panel::node_headers::NodeHeaders::from_pairs([(
            "x-panel-token",
            "kin-panel-pv.!!!invalid!!!.sig",
        )]);
        assert!(extract_pool_viewer_restrictions(&bad_hdrs).is_err());

        let unknown_pl_tok = sign_pool_viewer_token(
            &json!({
                "u": "demo-viewer",
                "iat": 1_700_000_000_i64,
                "exp": 1_700_003_600_i64,
                "pl": ["unknown_vendor"],
            }),
            &key,
        );
        let unknown_pl = parse_pool_viewer_restrictions(&unknown_pl_tok).unwrap();
        assert_eq!(unknown_pl.platforms, Some(HashSet::new()));
    }

    #[test]
    fn extract_pool_viewer_restrictions_cannot_be_bypassed_by_forged_header_or_cookie() {
        let key = derive_pool_viewer_key("placeholder-secret-at-least-32-chars-long");
        let real_tok = sign_pool_viewer_token(
            &json!({
                "u": "demo-viewer",
                "uid": "user-demo-1",
                "iat": 1_700_000_000_i64,
                "exp": 1_700_003_600_i64,
                "pl": ["claude"],
                "nl": true,
            }),
            &key,
        );
        // Forged unrestricted token (no pl/nl, bogus signature).
        let forged_body = URL_SAFE_NO_PAD.encode(r#"{"u":"demo-viewer","iat":1,"exp":9999999999}"#);
        let forged_tok = format!("{POOL_VIEWER_TOKEN_PREFIX}{forged_body}.forged");

        // Bypass vector 1: real restricted token in Authorization: Bearer + forged x-panel-token.
        // Panel auth takes Bearer first, so restrictions must come from Bearer too.
        let auth_header = format!("Bearer {real_tok}");
        let hdrs_bearer_plus_forged = vm2_panel::node_headers::NodeHeaders::from_pairs([
            ("authorization", auth_header.as_str()),
            ("x-panel-token", forged_tok.as_str()),
        ]);
        let (pl1, nl1) = extract_pool_viewer_restrictions(&hdrs_bearer_plus_forged).unwrap();
        assert!(nl1, "forged x-panel-token must not bypass nl=true");
        let pl1 = pl1.expect("forged x-panel-token must not bypass pl restriction");
        assert!(pl1.contains("claude"));
        assert!(!pl1.contains("openai"));

        // Bypass vector 2: real restricted token in official panel cookie + forged arbitrary cookie.
        let cookie_header = format!("evil={forged_tok}; kin_panel_token={real_tok}");
        let hdrs_cookie_plus_forged =
            vm2_panel::node_headers::NodeHeaders::from_pairs([("cookie", cookie_header.as_str())]);
        let (pl2, nl2) = extract_pool_viewer_restrictions(&hdrs_cookie_plus_forged).unwrap();
        assert!(nl2, "forged arbitrary cookie must not bypass nl=true");
        let pl2 = pl2.expect("forged arbitrary cookie must not bypass pl restriction");
        assert!(pl2.contains("claude"));
        assert!(!pl2.contains("openai"));

        // Bypass vector 3: real restricted token in Bearer + forged arbitrary cookie.
        let evil_cookie = format!("evil={forged_tok}");
        let hdrs_bearer_plus_cookie = vm2_panel::node_headers::NodeHeaders::from_pairs([
            ("authorization", auth_header.as_str()),
            ("cookie", evil_cookie.as_str()),
        ]);
        let (pl3, nl3) = extract_pool_viewer_restrictions(&hdrs_bearer_plus_cookie).unwrap();
        assert!(nl3);
        let pl3 = pl3.expect("forged cookie must not bypass Bearer pl restriction");
        assert!(pl3.contains("claude"));
        assert!(!pl3.contains("openai"));
    }
}
