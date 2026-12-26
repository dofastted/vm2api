//! 密钥 / 集成: admin management of the external Integration API (`/api/panel/integration/*`).
//!
//! Ports `src/lib/admin/integration-routes.mjs:775-865` (`handleIntegrationAdminRoute`) and the
//! store half of `src/lib/admin/integration-tokens.mjs` (`IntegrationTokenStore.getConfig`,
//! `updateConfig`, `listTokens`, `createToken`, `updateToken`, `deleteToken`, `normalizeScopes`,
//! `normalizeAllowedIps`, `normalizeCustomAuthHeader`, `publicIntegrationTokenView`). State lives
//! in `settings` (`integration_api_config`, `integration_api_tokens`, JSON); tokens are stored as
//! HMAC-SHA256 hashes only. Not reachable through integration delegation (Node dispatches it only
//! for `!delegated`; the gate's delegated path falls through to the 404/ACL like Node).

use super::jsval::{is_nullish, js_len};
use crate::auth::{AuthContext, AuthKind};
use crate::jscompat_local::{js_string, js_trim, truthy};
use crate::response::json;
use crate::routes::spec::Method;
use crate::services::{NoData, PanelData};
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use hmac::{Hmac, Mac};
use http::StatusCode;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::LazyLock;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Get,
            "/api/panel/integration/config",
            get(get_config),
        ),
        (
            Method::Put,
            "/api/panel/integration/config",
            put(put_config),
        ),
        (
            Method::Get,
            "/api/panel/integration/tokens",
            get(list_tokens),
        ),
        (
            Method::Post,
            "/api/panel/integration/tokens",
            post(create_token),
        ),
        (
            Method::Patch,
            "/api/panel/integration/tokens/:id",
            patch(update_token),
        ),
        (
            Method::Delete,
            "/api/panel/integration/tokens/:id",
            delete(delete_token),
        ),
    ]
}

pub const INTEGRATION_TOKEN_PREFIX: &str = "sk-int-";
pub const INTEGRATION_CONFIG_KEY: &str = "integration_api_config";
pub const INTEGRATION_TOKENS_KEY: &str = "integration_api_tokens";
const ENV_TOKEN_ID: &str = "itok_env_default";

pub const INTEGRATION_SCOPES: &[&str] = &[
    "overview:read",
    "analytics:read",
    "vms:read",
    "vms:write",
    "proxies:read",
    "proxies:write",
    "credentials:write",
    "endpoints:read",
    "endpoints:write",
    "keys:read",
    "keys:write",
    "keys:global",
];
pub const DEFAULT_SCOPES: &[&str] = &[
    "overview:read",
    "vms:read",
    "vms:write",
    "proxies:read",
    "proxies:write",
    "credentials:write",
    "endpoints:read",
    "endpoints:write",
    "keys:read",
    "keys:write",
];

static HEADER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").expect("header regex"));
static SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s,]+").expect("split regex"));

/// `Object.assign(new Error(message), { code })`.
#[derive(Debug)]
struct IntError {
    code: &'static str,
    message: String,
}

fn err(code: &'static str, message: impl Into<String>) -> IntError {
    IntError {
        code,
        message: message.into(),
    }
}

/// `errBody(code, message)`.
fn err_body(status: StatusCode, code: &str, message: &str) -> Response {
    json(
        status,
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

// ------------------------------------------------------------------------------- normalizers

/// `String(s).split(/[\s,]+/).map(trim).filter(Boolean)` for a string, the array as-is, else None.
fn raw_list(input: &Value) -> Option<Vec<Value>> {
    match input {
        Value::Array(items) => Some(items.clone()),
        Value::String(s) => Some(
            SPLIT_RE
                .split(s)
                .map(js_trim)
                .filter(|x| !x.is_empty())
                .map(|x| json!(x))
                .collect(),
        ),
        _ => None,
    }
}

/// `String(item || '').trim()`.
fn item_text(v: &Value) -> String {
    if truthy(Some(v)) {
        js_trim(&js_string(Some(v))).to_owned()
    } else {
        String::new()
    }
}

/// `normalizeScopes(input, { fallback })`.
fn normalize_scopes(input: Option<&Value>) -> Result<Vec<String>, IntError> {
    let Some(input) = input.filter(|v| !v.is_null()) else {
        return Ok(DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect());
    };
    let Some(list) = raw_list(input) else {
        return Err(err(
            "invalid_scopes",
            "scopes must be an array of scope strings",
        ));
    };
    let mut out: Vec<String> = Vec::new();
    for item in &list {
        let s = item_text(item);
        if s.is_empty() {
            continue;
        }
        if !INTEGRATION_SCOPES.contains(&s.as_str()) {
            return Err(err(
                "invalid_scopes",
                format!("unsupported integration scope: {s}"),
            ));
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    if out.is_empty() {
        return Err(err(
            "invalid_scopes",
            "at least one integration scope is required",
        ));
    }
    Ok(out)
}

/// `normalizeRemoteIp(raw)`: whitespace, `[...]` and `%zone` removed, every IPv4-mapped IPv6
/// spelling back to dotted IPv4, other IPv6 in RFC 5952 form (`Ipv6Addr` display). Non-IP input is
/// lowercased.
pub fn normalize_remote_ip(raw: &str) -> String {
    let mut addr = js_trim(raw);
    if let Some(inner) = addr.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
        addr = js_trim(inner);
    }
    if let Some(i) = addr.find('%') {
        addr = &addr[..i];
    }
    if addr.is_empty() {
        return String::new();
    }
    if !addr.contains(':') {
        return addr.to_lowercase();
    }
    match addr.parse::<Ipv6Addr>() {
        Ok(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        Err(_) => addr.to_lowercase(),
    }
}

/// `net.isIP(s) === 4` (dotted quad, no leading zeros beyond a single 0).
pub fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
                && p.parse::<u16>().is_ok_and(|n| n <= 255)
        })
}

/// `net.isIP(s) !== 0`.
pub fn is_ip(s: &str) -> bool {
    is_ipv4(s) || (s.contains(':') && s.parse::<IpAddr>().is_ok())
}

/// `normalizeAllowedIps(input)`.
fn normalize_allowed_ips(input: Option<&Value>) -> Result<Vec<String>, IntError> {
    let Some(input) = input.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(list) = raw_list(input) else {
        return Err(err(
            "invalid_allowed_ips",
            "allowed_ips must be an array of IP addresses",
        ));
    };
    let mut out: Vec<String> = Vec::new();
    for raw in &list {
        let text = if truthy(Some(raw)) {
            js_string(Some(raw))
        } else {
            String::new()
        };
        let ip = normalize_remote_ip(&text);
        if ip.is_empty() {
            continue;
        }
        if !is_ip(&ip) {
            return Err(err(
                "invalid_allowed_ips",
                format!(
                    "invalid IP address in allowed_ips: {}",
                    js_string(Some(raw))
                ),
            ));
        }
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    Ok(out)
}

/// `normalizeCustomAuthHeader(value)`.
fn normalize_custom_auth_header(v: Option<&Value>) -> Result<Option<String>, IntError> {
    if is_nullish(v) || js_trim(&js_string(v)).is_empty() {
        return Ok(None);
    }
    let name = js_trim(&js_string(v)).to_lowercase();
    if !HEADER_NAME_RE.is_match(&name) || name.ends_with('\n') {
        return Err(err(
            "invalid_auth_header",
            "invalid custom_auth_header name",
        ));
    }
    if matches!(
        name.as_str(),
        "host" | "content-type" | "content-length" | "connection" | "cookie" | "origin" | "referer"
    ) {
        return Err(err(
            "invalid_auth_header",
            format!("disallowed custom_auth_header: {name}"),
        ));
    }
    Ok(Some(name))
}

/// `envBool(raw)`.
fn env_bool(raw: Option<&str>) -> Option<bool> {
    let v = js_trim(raw?).to_lowercase();
    match v.as_str() {
        "" => None,
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

// ------------------------------------------------------------------------------- store

struct Store<'a> {
    data: &'a PanelData,
    env: &'a crate::config::Env,
}

/// The token hash secret (`IntegrationTokenStore` constructor, integration-tokens.mjs:211-223).
pub fn hash_secret(env: &crate::config::Env) -> String {
    for k in [
        "VM2API_INTEGRATION_HASH_SECRET",
        "VM2API_API_KEY_HASH_SECRET",
        "KIN_API_KEY_HASH_SECRET",
        "VM2API_DB_SECRET",
        "KIN_DB_SECRET",
        "VM2API_API_KEY",
        "KIN_API_KEY",
    ] {
        if let Some(v) = env.get(k).filter(|v| !v.is_empty()) {
            return v.to_owned();
        }
    }
    "vm2api-integration-token-hash-secret".to_owned()
}

/// `_hash(token)`: HMAC-SHA256 hex.
pub fn hmac_hex(secret: &str, token: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC accepts keys of any length"));
    mac.update(token.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// `_envTokenRecord()`.
fn env_token_record(env: &crate::config::Env) -> Option<Value> {
    let raw = js_trim(env.get("VM2API_INTEGRATION_TOKEN").unwrap_or("")).to_owned();
    if raw.is_empty() || js_len(&raw) < 24 {
        return None;
    }
    let scopes = match env
        .get("VM2API_INTEGRATION_SCOPES")
        .filter(|s| !s.is_empty())
    {
        Some(s) => normalize_scopes(Some(&json!(s)))
            .unwrap_or_else(|_| DEFAULT_SCOPES.iter().map(|x| (*x).to_owned()).collect()),
        None => DEFAULT_SCOPES.iter().map(|x| (*x).to_owned()).collect(),
    };
    let units: Vec<u16> = raw.encode_utf16().collect();
    let prefix = String::from_utf16_lossy(&units[..10.min(units.len())]);
    let suffix = String::from_utf16_lossy(&units[units.len().saturating_sub(4)..]);
    Some(json!({
        "id": ENV_TOKEN_ID,
        "name": "env-token",
        "token_prefix": prefix,
        "token_suffix": suffix,
        "scopes": scopes,
        "enabled": true,
        "expires_at": null,
        "created_at": null,
        "updated_at": null,
        "last_used_at": null,
        "source": "env",
    }))
}

/// `{ ...DEFAULT_CONFIG, ...stored }` (no database: the defaults, as Node's `catch`).
async fn base_config_of(data: Option<&PanelData>) -> Map<String, Value> {
    let mut base = Map::new();
    base.insert("enabled".into(), json!(true));
    base.insert("allow_remote".into(), json!(false));
    base.insert("allowed_ips".into(), json!([]));
    base.insert("custom_auth_header".into(), Value::Null);
    if let Some(d) = data {
        if let Ok(Some(Value::Object(stored))) =
            d.store.settings().get(INTEGRATION_CONFIG_KEY).await
        {
            for (k, v) in stored {
                base.insert(k, v);
            }
        }
    }
    base
}

/// `getConfig()`.
async fn config_view(data: Option<&PanelData>, env: &crate::config::Env) -> Value {
    let base = base_config_of(data).await;
    let env_enabled = env_bool(env.get("VM2API_INTEGRATION_ENABLED"));
    let env_remote = env_bool(env.get("VM2API_INTEGRATION_ALLOW_REMOTE"));
    let env_ips = js_trim(env.get("VM2API_INTEGRATION_ALLOWED_IPS").unwrap_or("")).to_owned();
    let env_header = js_trim(env.get("VM2API_INTEGRATION_AUTH_HEADER").unwrap_or("")).to_owned();
    let mut allowed = match base.get("allowed_ips") {
        Some(a @ Value::Array(_)) => a.clone(),
        _ => json!([]),
    };
    if !env_ips.is_empty() {
        if let Ok(ips) = normalize_allowed_ips(Some(&json!(env_ips))) {
            allowed = json!(ips);
        }
    }
    let mut header = base
        .get("custom_auth_header")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    if !env_header.is_empty() {
        if let Ok(h) = normalize_custom_auth_header(Some(&json!(env_header))) {
            header = json!(h);
        }
    }
    json!({
        "enabled": env_enabled.unwrap_or(base.get("enabled") != Some(&Value::Bool(false))),
        "allow_remote": env_remote.unwrap_or(base.get("allow_remote") == Some(&Value::Bool(true))),
        "allowed_ips": allowed,
        "custom_auth_header": header,
        "env_token_configured": env_token_record(env).is_some(),
        "available_scopes": INTEGRATION_SCOPES,
    })
}

impl Store<'_> {
    fn hash(&self, token: &str) -> String {
        hmac_hex(&hash_secret(self.env), token)
    }

    /// `_envTokenRecord()`.
    fn env_token(&self) -> Option<Value> {
        env_token_record(self.env)
    }

    /// `{ ...DEFAULT_CONFIG, ...stored }`.
    async fn base_config(&self) -> Map<String, Value> {
        base_config_of(Some(self.data)).await
    }

    /// `getConfig()`.
    async fn get_config(&self) -> Value {
        config_view(Some(self.data), self.env).await
    }

    /// `updateConfig(patch)`.
    async fn update_config(&self, patch: &Value) -> Result<Value, IntError> {
        let Some(p) = patch.as_object() else {
            return Err(err("invalid_config", "config patch must be an object"));
        };
        let mut next = self.base_config().await;
        if let Some(v) = p.get("enabled") {
            let Some(b) = v.as_bool() else {
                return Err(err("invalid_config", "enabled must be boolean"));
            };
            next.insert("enabled".into(), json!(b));
        }
        if let Some(v) = p.get("allow_remote") {
            let Some(b) = v.as_bool() else {
                return Err(err("invalid_config", "allow_remote must be boolean"));
            };
            next.insert("allow_remote".into(), json!(b));
        }
        if p.contains_key("allowed_ips") {
            next.insert(
                "allowed_ips".into(),
                json!(normalize_allowed_ips(p.get("allowed_ips"))?),
            );
        }
        if p.contains_key("custom_auth_header") {
            next.insert(
                "custom_auth_header".into(),
                json!(normalize_custom_auth_header(p.get("custom_auth_header"))?),
            );
        }
        self.data
            .store
            .settings()
            .set(INTEGRATION_CONFIG_KEY, &Value::Object(next))
            .await
            .map_err(|e| err("invalid_config", e.to_string()))?;
        Ok(self.get_config().await)
    }

    /// `_readRecords()`.
    async fn records(&self) -> Vec<Value> {
        match self.data.store.settings().get(INTEGRATION_TOKENS_KEY).await {
            Ok(Some(Value::Array(list))) => list,
            _ => Vec::new(),
        }
    }

    async fn write_records(&self, records: Vec<Value>) -> Result<(), IntError> {
        self.data
            .store
            .settings()
            .set(INTEGRATION_TOKENS_KEY, &Value::Array(records))
            .await
            .map(|_| ())
            .map_err(|e| err("update_failed", e.to_string()))
    }
}

// ------------------------------------------------------------------- /api/integration/* gate

/// `isLoopbackAddress(raw)` (integration-tokens.mjs): judged on the normalized address only.
pub fn is_loopback(raw: &str) -> bool {
    let ip = normalize_remote_ip(raw);
    ip == "::1" || (is_ipv4(&ip) && ip.starts_with("127."))
}

/// `extractIntegrationToken(req, { customHeader })` (integration-tokens.mjs:184).
fn presented_token(headers: &crate::node_headers::NodeHeaders, custom: Option<&str>) -> String {
    if let Some(name) = custom {
        let v = js_trim(headers.get(&name.to_ascii_lowercase()).unwrap_or(""));
        if !v.is_empty() {
            // `v.slice(7)`: the 7 bytes matched the ASCII `bearer ` prefix, so 7 is a char boundary.
            return if v
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                js_trim(&v[7..]).to_owned()
            } else {
                v.to_owned()
            };
        }
    }
    let explicit = js_trim(headers.get("x-integration-token").unwrap_or(""));
    if !explicit.is_empty() {
        return explicit.to_owned();
    }
    let auth = headers.get("authorization").unwrap_or("");
    if auth
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
    {
        let t = js_trim(&auth[7..]);
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    js_trim(headers.get("x-api-key").unwrap_or("")).to_owned()
}

/// What the external Integration API (`/api/integration/*`, integration-routes.mjs:626
/// `handleIntegration`) answers. The API itself (scoped delegation into the panel handlers) is not
/// ported: production has neither `integration_api_config` nor `integration_api_tokens` (plan §6.2
/// R-10), so Node never gets past `tokenStore.authenticate(req)` there. This ports that refusal
/// path exactly — `checkNetworkAccess` (disabled 404, loopback-only / IP allowlist 403), then
/// `hasAnyActiveToken` (503 `integration_unconfigured`), the token extraction (401 missing) and
/// the env / stored token match (401 invalid, 403 disabled / expired). A request Node would accept
/// (a valid token) gets 501 `integration_not_ported` instead of being executed (DIFFERENCES P9-03).
///
/// `remote_addr` is the socket peer (`req.socket.remoteAddress`); proxy headers are ignored like
/// Node. Returns `(status, body)`; the caller adds `Cache-Control: no-store` and the JSON headers.
pub async fn integration_api_answer(
    data: Option<&PanelData>,
    env: &crate::config::Env,
    headers: &crate::node_headers::NodeHeaders,
    remote_addr: Option<&str>,
    now_ms: i64,
) -> (StatusCode, Value) {
    let refuse = |status: StatusCode, code: &str, message: &str| {
        (
            status,
            json!({ "ok": false, "error": { "code": code, "message": message } }),
        )
    };
    // Without a database Node's `_repo().get(...)` throws and `getConfig` / `_readRecords` fall
    // back to the defaults / `[]`; the read helpers here do the same through `Option`.
    let cfg = config_view(data, env).await;
    if cfg["enabled"] != Value::Bool(true) {
        return refuse(
            StatusCode::NOT_FOUND,
            "integration_disabled",
            "Integration API is disabled",
        );
    }
    let remote = normalize_remote_ip(remote_addr.unwrap_or(""));
    if !is_loopback(&remote) {
        if cfg["allow_remote"] != Value::Bool(true) {
            return refuse(
                StatusCode::FORBIDDEN,
                "loopback_only",
                "Integration API only accepts loopback connections unless allow_remote is enabled",
            );
        }
        let allowed = cfg["allowed_ips"].as_array().cloned().unwrap_or_default();
        // Entries stored before RFC 5952 normalization are compared in canonical form too.
        if !allowed.is_empty()
            && !allowed
                .iter()
                .filter_map(Value::as_str)
                .any(|ip| normalize_remote_ip(ip) == remote)
        {
            return refuse(
                StatusCode::FORBIDDEN,
                "ip_not_allowed",
                "Caller IP is not in the integration API allowlist",
            );
        }
    }
    let records = match data {
        Some(d) => Store { data: d, env }.records().await,
        None => Vec::new(),
    };
    let env_token = js_trim(env.get("VM2API_INTEGRATION_TOKEN").unwrap_or("")).to_owned();
    let env_ok = env_token_record(env).is_some();
    let any_active = env_ok
        || records.iter().any(|r| {
            truthy(Some(r))
                && r.get("enabled") != Some(&Value::Bool(false))
                && !r
                    .get("expires_at")
                    .filter(|v| truthy(Some(v)))
                    .and_then(date_parse)
                    .is_some_and(|t| t <= now_ms)
        });
    if !any_active {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "integration_unconfigured",
            "No active integration token configured",
        );
    }
    let presented = presented_token(headers, cfg["custom_auth_header"].as_str());
    if presented.is_empty() {
        return (
            crate::auth::INTEGRATION_REJECTED_STATUS,
            json!({ "ok": false, "error": { "code": "missing_integration_token", "message": "Missing integration token" } }),
        );
    }
    let matched = if env_ok && crate::security::timing_safe_equal_str(&presented, &env_token) {
        Some(json!({ "enabled": true }))
    } else {
        let hash = hmac_hex(&hash_secret(env), &presented);
        records.into_iter().find(|r| {
            r.get("token_hash")
                .and_then(Value::as_str)
                .is_some_and(|h| crate::security::timing_safe_equal_str(&hash, h))
        })
    };
    let Some(rec) = matched else {
        return (
            crate::auth::INTEGRATION_REJECTED_STATUS,
            json!({ "ok": false, "error": { "code": "invalid_integration_token", "message": "Invalid integration token" } }),
        );
    };
    if rec.get("enabled") == Some(&Value::Bool(false)) {
        return refuse(
            StatusCode::FORBIDDEN,
            "integration_token_disabled",
            "Integration token is disabled",
        );
    }
    if rec
        .get("expires_at")
        .filter(|v| truthy(Some(v)))
        .and_then(date_parse)
        .is_some_and(|t| t <= now_ms)
    {
        return refuse(
            StatusCode::FORBIDDEN,
            "integration_token_expired",
            "Integration token has expired",
        );
    }
    refuse(
        StatusCode::NOT_IMPLEMENTED,
        "integration_not_ported",
        "The Integration API is not available in this build",
    )
}

/// The whole `/api/integration/*` response as Node sends it: `Cache-Control: no-store` (set before
/// authentication, integration-routes.mjs:633), then `json()` (CORS headers incl. `vary`,
/// `content-type`, `x-kin-rewrite`). The baseline security headers are the server's (vm2d).
pub async fn integration_response(
    state: &PanelState,
    headers: &crate::node_headers::NodeHeaders,
    raw_url: &str,
    remote_addr: Option<&str>,
) -> Response {
    let (status, body) = integration_api_answer(
        state.data.as_ref(),
        &state.config.env,
        headers,
        remote_addr,
        state.now(),
    )
    .await;
    let mut res = if status == crate::auth::INTEGRATION_REJECTED_STATUS {
        crate::auth::integration_rejected(&body)
    } else {
        json(status, &body)
    };
    let h = res.headers_mut();
    h.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    h.insert(
        "x-kin-rewrite",
        http::HeaderValue::from_static(if state.config.rewrite_enabled {
            "on"
        } else {
            "off"
        }),
    );
    for (name, value) in state.cors.headers_for(headers, raw_url) {
        if let Ok(v) = http::HeaderValue::from_str(&value) {
            h.insert(http::HeaderName::from_static(name), v);
        }
    }
    res
}

/// `publicIntegrationTokenView(rec)`.
fn public_view(rec: &Value) -> Value {
    if is_nullish(Some(rec)) || !truthy(Some(rec)) {
        return Value::Null;
    }
    let g = |k: &str| rec.as_object().and_then(|o| o.get(k));
    let or_null = |k: &str| {
        let v = g(k);
        if truthy(v) {
            v.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    };
    let prefix = if truthy(g("token_prefix")) {
        js_string(g("token_prefix"))
    } else {
        INTEGRATION_TOKEN_PREFIX.to_owned()
    };
    let suffix = if truthy(g("token_suffix")) {
        js_string(g("token_suffix"))
    } else {
        "****".to_owned()
    };
    json!({
        "id": g("id").cloned().unwrap_or(Value::Null),
        "name": g("name").cloned().unwrap_or(Value::Null),
        "prefix": prefix,
        "masked": format!("{prefix}…{suffix}"),
        "scopes": match g("scopes") { Some(a @ Value::Array(_)) => a.clone(), _ => json!([]) },
        "enabled": g("enabled") != Some(&Value::Bool(false)),
        "expires_at": or_null("expires_at"),
        "created_at": or_null("created_at"),
        "updated_at": or_null("updated_at"),
        "last_used_at": or_null("last_used_at"),
        "source": if truthy(g("source")) { g("source").cloned().unwrap_or(Value::Null) } else { json!("db") },
    })
}

/// `Date.parse(String(v))` -> ms.
fn date_parse(v: &Value) -> Option<i64> {
    vm2_store::jscompat_local::parse_date_ms(js_trim(&js_string(Some(v))))
}

fn iso(ms: i64) -> Option<String> {
    vm2_store::jscompat_local::try_iso_from_ms(ms)
}

/// `expires_at`: null / blank string is "none"; otherwise it must be a timestamp string (no
/// booleans, numbers, arrays or objects coerced through `String(v)`).
fn expires_at_input(v: Option<&Value>) -> Result<Option<i64>, IntError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if js_trim(s).is_empty() => Ok(None),
        Some(Value::String(s)) => date_parse(&json!(js_trim(s)))
            .map(Some)
            .ok_or_else(|| err("invalid_expires_at", "invalid expires_at")),
        Some(_) => Err(err(
            "invalid_expires_at",
            "expires_at must be an ISO timestamp string",
        )),
    }
}

/// `expires_in_days`: a finite number or a plain decimal string, 0 < days <= 3650.
fn expires_in_days_input(v: Option<&Value>) -> Result<f64, IntError> {
    let days = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = js_trim(s);
            let plain = {
                let mut parts = t.splitn(2, '.');
                let int = parts.next().unwrap_or("");
                let frac = parts.next();
                !int.is_empty()
                    && int.bytes().all(|b| b.is_ascii_digit())
                    && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
            };
            if plain { t.parse::<f64>().ok() } else { None }
        }
        _ => None,
    };
    match days {
        Some(d) if d.is_finite() && d > 0.0 && d <= 3650.0 => Ok(d),
        _ => Err(err(
            "invalid_expires_at",
            "expires_in_days must be a number greater than 0 and at most 3650",
        )),
    }
}

/// `String(x || '').trim().slice(0, 80)`.
fn token_name(v: Option<&Value>) -> String {
    let s = if truthy(v) {
        js_string(v)
    } else {
        String::new()
    };
    crate::jscompat_local::js_slice_utf16(js_trim(&s), 80).to_owned()
}

// ------------------------------------------------------------------------------- handlers

/// Node dispatches these routes only when the request is not integration-delegated
/// (panel-routes.mjs:3180); delegated calls fall through to the panel 404.
fn ctx<'a>(state: &'a PanelState, auth: &AuthContext) -> Result<Store<'a>, Box<Response>> {
    if matches!(auth.kind, AuthKind::Integration) {
        return Err(Box::new(crate::response::panel_route_not_found()));
    }
    Ok(Store {
        data: state
            .data
            .as_ref()
            .ok_or(NoData)
            .map_err(IntoResponse::into_response)?,
        env: &state.config.env,
    })
}

/// `readBody(req, 16 KiB).catch(() => null)` + the object check (arrays and scalars are refused).
async fn object_body(body: Body) -> Option<Value> {
    match crate::body::read_json_body(body, 16 * 1024).await {
        Ok(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

fn invalid_json() -> Response {
    err_body(
        StatusCode::BAD_REQUEST,
        "invalid_json",
        "Request body must be a JSON object",
    )
}

/// `GET /api/panel/integration/config`.
async fn get_config(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": s.get_config().await }),
    )
}

/// `PUT /api/panel/integration/config`.
async fn put_config(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let Some(body) = object_body(body).await else {
        return invalid_json();
    };
    match s.update_config(&body).await {
        Ok(v) => json(StatusCode::OK, &json!({ "ok": true, "data": v })),
        Err(e) => err_body(StatusCode::BAD_REQUEST, e.code, &e.message),
    }
}

/// `GET /api/panel/integration/tokens`.
async fn list_tokens(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let mut items: Vec<Value> = s.records().await.iter().map(public_view).collect();
    if let Some(env) = s.env_token() {
        items.insert(0, public_view(&env));
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "items": items, "available_scopes": INTEGRATION_SCOPES } }),
    )
}

/// `POST /api/panel/integration/tokens`.
async fn create_token(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let Some(input) = object_body(body).await else {
        return invalid_json();
    };
    match create(&s, &input).await {
        Ok((item, token)) => json(
            StatusCode::CREATED,
            &json!({
                "ok": true,
                "data": { "item": item, "token": token },
                "note": "Plaintext integration token is shown only once; store it securely.",
            }),
        ),
        Err(e) => err_body(StatusCode::BAD_REQUEST, e.code, &e.message),
    }
}

async fn create(s: &Store<'_>, input: &Value) -> Result<(Value, String), IntError> {
    let g = |k: &str| input.as_object().and_then(|o| o.get(k));
    let name = token_name(g("name"));
    if name.is_empty() {
        return Err(err("invalid_token_name", "token name is required"));
    }
    let scopes = normalize_scopes(g("scopes"))?;
    let now_ms = s.data.store.now_ms();
    let mut expires_at: Option<String> = None;
    let expires_ts = expires_at_input(g("expires_at"))?;
    let days = match g("expires_in_days") {
        v if is_nullish(v) => None,
        v => Some(expires_in_days_input(v)?),
    };
    if let Some(ts) = expires_ts {
        if ts <= now_ms {
            return Err(err(
                "invalid_expires_at",
                "expires_at must be a valid future ISO timestamp",
            ));
        }
        expires_at = iso(ts);
    } else if let Some(days) = days {
        expires_at = iso((now_ms as f64 + days * 86_400_000.0) as i64);
    }
    let plaintext = format!(
        "{INTEGRATION_TOKEN_PREFIX}{}",
        hex::encode(crate::jscompat_local::random_bytes::<32>())
    );
    let now = s.data.store.now_iso();
    let rec = json!({
        "id": format!("itok_{}", hex::encode(crate::jscompat_local::random_bytes::<6>())),
        "name": name,
        "token_hash": s.hash(&plaintext),
        "token_prefix": &plaintext[..12],
        "token_suffix": &plaintext[plaintext.len() - 4..],
        "scopes": scopes,
        "enabled": g("enabled") != Some(&Value::Bool(false)),
        "expires_at": expires_at,
        "created_at": now,
        "updated_at": now,
        "last_used_at": null,
        "source": "db",
    });
    let mut records = s.records().await;
    records.push(rec.clone());
    s.write_records(records)
        .await
        .map_err(|e| err("create_failed", e.message))?;
    Ok((public_view(&rec), plaintext))
}

/// `PATCH /api/panel/integration/tokens/:id`.
async fn update_token(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let Some(patch) = object_body(body).await else {
        return invalid_json();
    };
    let id = crate::jscompat_local::decode_uri_component(&id).unwrap_or(id);
    match update(&s, &id, &patch).await {
        Ok(Some(item)) => json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "item": item } }),
        ),
        Ok(None) => err_body(
            StatusCode::NOT_FOUND,
            "not_found",
            "Integration token not found",
        ),
        Err(e) => {
            let status = if e.code == "env_token_immutable" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            err_body(status, e.code, &e.message)
        }
    }
}

async fn update(s: &Store<'_>, id: &str, patch: &Value) -> Result<Option<Value>, IntError> {
    if id.is_empty() || id == ENV_TOKEN_ID {
        return Err(err(
            "env_token_immutable",
            "env token cannot be edited via API",
        ));
    }
    let mut records = s.records().await;
    let Some(idx) = records
        .iter()
        .position(|r| r.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Ok(None);
    };
    let mut rec = records[idx].as_object().cloned().unwrap_or_default();
    let p = patch.as_object().cloned().unwrap_or_default();
    if p.contains_key("name") {
        let name = token_name(p.get("name"));
        if name.is_empty() {
            return Err(err("invalid_token_name", "token name is required"));
        }
        rec.insert("name".into(), json!(name));
    }
    if p.contains_key("scopes") {
        rec.insert("scopes".into(), json!(normalize_scopes(p.get("scopes"))?));
    }
    if let Some(v) = p.get("enabled") {
        let Some(b) = v.as_bool() else {
            return Err(err("invalid_enabled", "enabled must be boolean"));
        };
        rec.insert("enabled".into(), json!(b));
    }
    if p.contains_key("expires_at") {
        let next = match expires_at_input(p.get("expires_at"))? {
            None => Value::Null,
            Some(ts) => match iso(ts) {
                Some(t) => json!(t),
                None => return Err(err("invalid_expires_at", "invalid expires_at")),
            },
        };
        rec.insert("expires_at".into(), next);
    }
    rec.insert("updated_at".into(), json!(s.data.store.now_iso()));
    let view = public_view(&Value::Object(rec.clone()));
    records[idx] = Value::Object(rec);
    s.write_records(records).await?;
    Ok(Some(view))
}

/// `DELETE /api/panel/integration/tokens/:id`.
async fn delete_token(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let s = match ctx(&state, &auth) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let id = crate::jscompat_local::decode_uri_component(&id).unwrap_or(id);
    if id.is_empty() || id == ENV_TOKEN_ID {
        return err_body(
            StatusCode::CONFLICT,
            "env_token_immutable",
            "env token cannot be deleted via API",
        );
    }
    let records = s.records().await;
    let next: Vec<Value> = records
        .iter()
        .filter(|r| r.get("id").and_then(Value::as_str) != Some(id.as_str()))
        .cloned()
        .collect();
    if next.len() == records.len() {
        return err_body(
            StatusCode::NOT_FOUND,
            "not_found",
            "Integration token not found",
        );
    }
    if let Err(e) = s.write_records(next).await {
        return err_body(StatusCode::BAD_REQUEST, "delete_failed", &e.message);
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "deleted": id } }),
    )
}

#[cfg(test)]
mod tests {
    //! Shared vectors with `legacy/node/test/unit/integration-api.test.mjs`.
    use super::*;

    fn golden() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../test/fixtures/integration-guard-golden.json"
        ))
        .expect("integration guard golden fixture")
    }

    #[test]
    fn remote_ip_normalization_folds_ipv4_mapped_and_rfc5952_forms() {
        for c in golden()["ip_cases"].as_array().expect("ip_cases") {
            let input = c["input"].as_str().expect("input");
            assert_eq!(
                normalize_remote_ip(input),
                c["normalized"].as_str().expect("normalized"),
                "normalize {input}"
            );
            assert_eq!(
                is_loopback(input),
                c["loopback"].as_bool().expect("loopback"),
                "loopback {input}"
            );
        }
        for c in golden()["allowed_ip_cases"].as_array().expect("allowed") {
            let stored = normalize_allowed_ips(Some(&json!([c["allowed"]]))).expect("valid ip");
            let remote = normalize_remote_ip(c["remote"].as_str().expect("remote"));
            assert_eq!(stored, vec![remote], "allowlist entry {}", c["allowed"]);
        }
    }

    #[test]
    fn expiry_inputs_reject_non_string_non_numeric_and_out_of_range_values() {
        for c in golden()["expiry_cases"].as_array().expect("expiry_cases") {
            let v = &c["value"];
            let valid = c["valid"].as_bool().expect("valid");
            let res = match c["field"].as_str().expect("field") {
                "expires_at" => expires_at_input(Some(v)).map(|_| ()),
                _ => expires_in_days_input(Some(v)).map(|_| ()),
            };
            match res {
                Ok(()) => assert!(valid, "{} = {v} must be rejected", c["field"]),
                Err(e) => {
                    assert!(
                        !valid,
                        "{} = {v} must be accepted: {}",
                        c["field"], e.message
                    );
                    assert_eq!(e.code, "invalid_expires_at");
                }
            }
        }
    }

    #[tokio::test]
    async fn admin_routes_reject_non_object_bodies() {
        for raw in golden()["non_object_bodies"].as_array().expect("bodies") {
            let text = raw.as_str().expect("body text").to_owned();
            assert!(
                object_body(Body::from(text.clone())).await.is_none(),
                "{text} must be invalid_json"
            );
        }
        assert_eq!(object_body(Body::empty()).await, Some(json!({})));
        assert_eq!(
            object_body(Body::from(r#"{"name":"x"}"#)).await,
            Some(json!({ "name": "x" }))
        );
    }
}
