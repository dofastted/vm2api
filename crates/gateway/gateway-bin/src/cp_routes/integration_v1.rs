//! Native Rust Integration API (`/api/integration/v1/*`, strict allowlist).
//!
//! All routes execute strictly in-process against the mounted `vm2-panel` / `vm2-gemini-admin` /
//! `cp_routes` Axum router (`IntegrationDelegated` + `IntegrationTokenId`), sharing the single
//! PostgreSQL pool (`vm2_store::Store::from_gateway`), single `Arc<SchedulerEngine>`, and
//! `AfoBackendModeStore` — zero HTTP loopback and zero Node child fallback.

use crate::cp_routes::other_routes::apply_cors_headers;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method as HttpMethod, Request, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use gateway_store::constant_time_eq as constant_time_token_eq;
use http_body_util::BodyExt;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use tower::ServiceExt as _;
use vm2_crag::artifacts::sha256_hex;
use vm2_hostports::stores::AfoBackendModeStore;
use vm2_panel::Env as PanelEnv;
use vm2_panel::app::{IntegrationDelegated, IntegrationPermissions, IntegrationTokenId};
use vm2_panel::ext::{BodySanitizer, IntegrationExt, SanitizeError};
use vm2_panel::handlers::integration::{
    DEFAULT_SCOPES, INTEGRATION_CONFIG_KEY, INTEGRATION_SCOPES, INTEGRATION_TOKEN_PREFIX,
    INTEGRATION_TOKENS_KEY, hash_secret, hmac_hex, is_ip, is_loopback, normalize_remote_ip,
};
use vm2_panel::handlers::keyscope::{
    key_tier_policy_from_record, normalize_group_type, normalize_key_category,
    normalize_key_owner_id, normalize_owner_id, normalize_permission_tier, parse_allowed_vms,
};
use vm2_panel::response::negotiate_encoding_with_identity;
use vm2_store::Store as Vm2Store;
use vm2_store::repos::api_keys::{ApiKeyRecord, KeyScopeGuard, KeyScopePhase};

const MAX_JSON_BODY: usize = 2 * 1024 * 1024;
const LAST_USED_TOUCH_INTERVAL_MS: i64 = 60_000;
const READ_CACHE_FRESH_MS: i64 = 10_000;
const READ_CACHE_STALE_MS: i64 = 120_000;
/// One budget from dispatch through authentication, loading, projection and compression.
/// Stay under the 30 s client timeout, so a slow build never leaves
/// requests parked behind the proxy (HAProxy keeps the backend request when the client leaves).
const READ_CACHE_WAIT_MS: u64 = 25_000;
/// How long one shared list build may run: past it the delegated panel request is dropped and
/// the build unregistered, so a hung build never pins its key for later callers.
const READ_CACHE_BUILD_MS: u64 = 30_000;
/// Cached lists kept at once (least recently used evicted first).
const READ_CACHE_MAX_ENTRIES: usize = 32;
/// Active panel builds. One more wave of distinct cold keys can wait for admission.
const READ_CACHE_MAX_INFLIGHT: usize = 16;
/// Separate admission pool for lightweight non-list delegated GETs (single VM/Gemini/stats reads)
/// so heavy list builds cannot starve point reads into immediate 503 `list_busy`.
const ITEM_READ_MAX_INFLIGHT: usize = 32;
const ITEM_READ_WAIT_MS: u64 = 3_000;
/// `?fields=` variants kept per cached list (least recently used evicted first).
const READ_CACHE_MAX_VARIANTS: usize = 8;
/// Retained source and wire variants of one cached list.
const READ_CACHE_MAX_ENTRY_BYTES: usize = 16 << 20;
/// Total retained source and wire bytes across the cache.
const READ_CACHE_MAX_TOTAL_BYTES: usize = 64 << 20;
const COMPRESS_MIN_BYTES: usize = 1024;

const INTEGRATION_PREFIX: &str = "/api/integration/v1";

const CACHED_LIST_PATHS: &[&str] = &[
    "/api/panel/vms",
    "/api/panel/gemini",
    "/api/panel/dashboard",
    "/api/panel/proxies",
];
const LIST_ARRAYS: &[&str] = &["items", "environments", "vms", "proxies"];

const PACKAGE_SECRET_KEYS: &[&str] = &[
    "password",
    "pass",
    "access_token",
    "accessToken",
    "refresh_token",
    "refreshToken",
    "api_key",
    "apiKey",
    "id_token",
    "idToken",
    "session_key",
    "sessionKey",
    "firebase_id_token",
    "client_secret",
];

const VM_CREATE_ALLOWED: &[&str] = &[
    "computer_os",
    "computer_source",
    "computer_db_id",
    "computer_spec_id",
    "node_id",
    "machine_profile_opt_in",
    "proxy_cli_enabled",
    "desktop",
    "activate",
    "geo",
    "zone",
    "id",
    "name",
    "owner_user_id",
    "platform",
    "family",
    "proxy_id",
    "runtime_type",
    "kernel",
    "locale",
    "region",
    "timezone",
    "machine",
    "start",
    "status",
    "max_concurrency",
    "max_rpm",
    "max_sessions",
    "dataplane",
    "auto_allocate_proxy",
    "auto_start",
    "note",
    "weight",
    "rpm_limit",
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "external_source",
];

const VM_PATCH_ALLOWED: &[&str] = &[
    "user_id",
    "session_slots",
    "max_primary_sessions",
    "max_subagents_per_session",
    "quota_override",
    "auth_scheme",
    "inference_engine",
    "persona_preset",
    "prompt_mask_override",
    "dataplane",
    "crag_kernel_version",
    "active_hours",
    "timezone",
    "timezone_follow_proxy",
    "subscription_expires_at",
    "memory",
    "machine",
    "name",
    "note",
    "schedulable",
    "max_concurrency",
    "max_rpm",
    "rpm_limit",
    "max_sessions",
    "weight",
    "schedule_level",
    "allowed_models",
    "proxy_id",
    "owner_user_id",
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "external_source",
];

const SUPPLIER_PATCH_ALLOWED: &[&str] = &[
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "external_source",
    "owner_user_id",
    "user_id",
];

const GEMINI_PATCH_ALLOWED: &[&str] = &[
    "weight",
    "subscription_expires_at",
    "name",
    "schedulable",
    "schedule_level",
    "max_concurrency",
    "proxy_id",
    "telemetry_enabled",
    "egress_ip",
    "request_ip_address",
    "geo",
    "owner_user_id",
    "user_id",
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "external_source",
];

const API_ENDPOINT_WRITE_ALLOWED: &[&str] = &[
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "external_source",
    "name",
    "kind",
    "protocol",
    "base_url",
    "prefix",
    "priority",
    "headers",
    "models",
    "api_key",
    "api_key_entries",
    "key_id",
    "proxy_id",
    "proxy_url",
    "auth_scheme",
    "body_policy",
    "disable_cooling",
    "disabled",
    "risk_review_enabled",
    "owner_user_id",
    "fetched_models",
];

const API_KEY_WRITE_ALLOWED: &[&str] = &[
    "pool_binding_mode",
    "default_pool_id",
    "allowed_pool_ids",
    "vm_pool_id",
    "key_mode",
    "image_billing",
    "device_id_trust",
    "default_concurrency",
    "group_id",
    "access_mode",
    "platforms",
    "name",
    "status",
    "category",
    "permission_tier",
    "owner_id",
    "group_type",
    "allowed_vms",
    "api_endpoint_id",
    "allowed_endpoints",
    "allowed_gemini_envs",
    "allowed_models",
    "max_concurrency",
    "rpm",
    "rate_limit_rpm",
    "quota",
    "quota_usd",
    "quota_requests",
    "rate_limit_5h",
    "rate_limit_1d",
    "rate_limit_7d",
    "expires_at",
    "expires_in_days",
];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn env_bool(raw: Option<&str>) -> Option<bool> {
    let v = raw?.trim().to_ascii_lowercase();
    match v.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_allowed_ip_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for piece in raw.split(|c: char| c.is_whitespace() || c == ',') {
        let ip = normalize_remote_ip(piece);
        if !ip.is_empty() && is_ip(&ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

fn normalize_custom_auth_header(raw: &str) -> Option<String> {
    let name = raw.trim().to_ascii_lowercase();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    let first_ok = name.as_bytes()[0].is_ascii_alphanumeric();
    let rest_ok = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !first_ok || !rest_ok {
        return None;
    }
    if matches!(
        name.as_str(),
        "host" | "content-type" | "content-length" | "connection" | "cookie" | "origin" | "referer"
    ) {
        return None;
    }
    Some(name)
}

fn parse_env_scopes(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw.split(|c: char| c.is_whitespace() || c == ',') {
        let s = item.trim();
        if !s.is_empty() && INTEGRATION_SCOPES.contains(&s) && !out.iter().any(|x| x == s) {
            out.push(s.to_owned());
        }
    }
    if out.is_empty() {
        DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect()
    } else {
        out
    }
}

#[derive(Clone, Debug)]
struct EffectiveConfig {
    enabled: bool,
    allow_remote: bool,
    allowed_ips: Vec<String>,
    custom_auth_header: Option<String>,
}

#[derive(Clone, Debug)]
struct AuthenticatedToken {
    id: String,
    name: String,
    scopes: Vec<String>,
}

impl AuthenticatedToken {
    fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    fn permissions(&self) -> IntegrationPermissions {
        IntegrationPermissions {
            read_endpoints: self.has_scope("endpoints:read"),
            read_keys: self.has_scope("keys:read"),
            manage_all_keys: self.has_scope("keys:write") && self.has_scope("keys:global"),
            key_scope_guard: None,
        }
    }
}

struct EnvTokenRecord {
    raw: String,
    scopes: Vec<String>,
}

fn read_env_token(env: &PanelEnv) -> Option<EnvTokenRecord> {
    let raw = env
        .get("VM2API_INTEGRATION_TOKEN")
        .map(str::trim)
        .filter(|s| s.encode_utf16().count() >= 24)?
        .to_owned();
    let scopes = match env
        .get("VM2API_INTEGRATION_SCOPES")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => parse_env_scopes(s),
        None => DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
    };
    Some(EnvTokenRecord { raw, scopes })
}

fn extract_integration_token(headers: &HeaderMap, custom_header: Option<&str>) -> String {
    if let Some(ch) = custom_header {
        if let Some(v) = headers.get(ch).and_then(|v| v.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                if let Some(rest) = trimmed
                    .strip_prefix("Bearer ")
                    .or_else(|| trimmed.strip_prefix("bearer "))
                {
                    return rest.trim().to_owned();
                }
                if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                    return trimmed[7..].trim().to_owned();
                }
                return trimmed.to_owned();
            }
        }
    }
    if let Some(v) = headers
        .get("x-integration-token")
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = v.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            let tok = trimmed[7..].trim();
            if !tok.is_empty() {
                return tok.to_owned();
            }
        }
    }
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    String::new()
}

fn err_response(
    status: StatusCode,
    code: &str,
    message: &str,
    extra: Option<Map<String, Value>>,
    req_headers: &HeaderMap,
    public_base_url: Option<&str>,
) -> Response {
    let mut err_obj = Map::new();
    err_obj.insert("code".into(), json!(code));
    err_obj.insert("message".into(), json!(message));
    if let Some(ext) = extra {
        for (k, v) in ext {
            err_obj.insert(k, v);
        }
    }
    let body = json!({ "ok": false, "error": Value::Object(err_obj) });
    json_response(status, &body, req_headers, public_base_url)
}

fn json_response(
    status: StatusCode,
    payload: &Value,
    req_headers: &HeaderMap,
    public_base_url: Option<&str>,
) -> Response {
    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    apply_cors_headers(req_headers, h, public_base_url);
    resp
}

// ---------------------------------------------------------------------------
// Sanitization & Projection Helpers

fn pick_allowed(body: &Value, allowed: &[&str], extra: &[&str]) -> Value {
    let mut out = Map::new();
    if let Some(obj) = body.as_object() {
        for &key in allowed.iter().chain(extra) {
            if let Some(val) = obj.get(key) {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    Value::Object(out)
}

fn strip_package_response_secrets(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(strip_package_response_secrets),
        Value::Object(map) => {
            map.retain(|k, v| {
                if PACKAGE_SECRET_KEYS
                    .iter()
                    .any(|secret| k.eq_ignore_ascii_case(secret))
                {
                    return false;
                }
                strip_package_response_secrets(v);
                true
            });
        }
        _ => {}
    }
}

fn package_body_has_inline_proxy(raw_body: &Value) -> bool {
    let Some(obj) = raw_body.as_object() else {
        return false;
    };
    let is_envelope = obj.get("package").is_some_and(Value::is_object);
    if is_envelope {
        if obj
            .get("proxy_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return false;
        }
        if obj.get("auto_allocate_proxy").and_then(Value::as_bool) == Some(true) {
            return false;
        }
    }
    let pkg = if is_envelope {
        obj.get("package").unwrap_or(raw_body)
    } else {
        raw_body
    };
    let Some(proxy) = pkg.get("proxy").and_then(Value::as_object) else {
        return false;
    };
    let kind = proxy
        .get("kind")
        .or_else(|| proxy.get("scheme"))
        .or_else(|| proxy.get("protocol"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let host = proxy
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if host.is_empty() || kind == "local" || host.eq_ignore_ascii_case("local") {
        return false;
    }
    true
}

/// Scrub before projection, replay comparison or retention. Panel error and write envelopes can
/// contain the same nested rows as lists. A generated key on key creation is a separate field.
fn redact_integration(value: &mut Value, read_keys: bool, proxy: bool, supplier: bool) {
    match value {
        Value::Array(items) => {
            for item in items {
                redact_integration(item, read_keys, proxy, supplier);
            }
        }
        Value::Object(map) => {
            map.retain(|key, val| {
                let lower;
                let k = if key.bytes().any(|b| b.is_ascii_uppercase()) {
                    lower = key.to_ascii_lowercase();
                    lower.as_str()
                } else {
                    key.as_str()
                };
                if matches!(
                    k,
                    "api_key"
                        | "apikey"
                        | "key_suffix"
                        | "keysuffix"
                        | "headers"
                        | "custom_headers"
                        | "customheaders"
                        | "proxy_url"
                        | "proxyurl"
                        | "proxy_user"
                        | "proxy_username"
                        | "proxyusername"
                        | "proxyuser"
                        | "proxy_pass"
                        | "proxy_password"
                        | "proxypassword"
                        | "proxypass"
                        | "supplier_email"
                        | "supplieremail"
                ) || (!read_keys && matches!(k, "bound_keys" | "boundkeys"))
                    || (supplier && k == "email")
                    || (proxy
                        && matches!(
                            k,
                            "username"
                                | "user"
                                | "pass"
                                | "password"
                                | "auth"
                                | "url"
                                | "uri"
                                | "credentials"
                        ))
                    || (k == "proxy" && val.is_string())
                {
                    return false;
                }
                redact_integration(
                    val,
                    read_keys,
                    proxy || matches!(k, "proxy" | "proxies" | "proxy_pool" | "proxypool"),
                    supplier || matches!(k, "supplier" | "suppliers"),
                );
                true
            });
        }
        _ => {}
    }
}

fn placement_nodes(data: &Value) -> Value {
    let items: Vec<_> = data["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|node| {
            let mut row = Map::new();
            for key in [
                "id", "name", "status", "platform", "enabled", "online", "region", "zone",
            ] {
                if let Some(v) = node
                    .get(key)
                    .filter(|v| v.is_string() || v.is_boolean() || v.is_number())
                {
                    row.insert(key.to_owned(), v.clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    json!({"items":items})
}

fn project_lifecycle(vm: &Value) -> Value {
    let lifecycle = &vm["lifecycle"];
    if let Some(state) = lifecycle["state"].as_str() {
        return json!({"state":state,"since":lifecycle["since"],"reason":lifecycle["reason"]});
    }
    // format_lifecycle_summary exposes status, loaded_at and the last/end reasons. Keep the
    // overview shape narrow: the credential record also carries identity and billing details.
    let credential = &vm["credential_lifecycle"];
    let Some(state) = credential["status"]
        .as_str()
        .or_else(|| credential["state"].as_str())
    else {
        return Value::Null;
    };
    let field = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| credential.get(*name).filter(|v| !v.is_null()))
    };
    json!({
        "state":state,
        "since":field(&["since", "ended_at", "active_since", "loaded_at"]),
        "reason":field(&["reason", "end_reason", "last_reason"]),
    })
}

fn project_overview(raw: &Value, backend_mode_view: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return raw.clone();
    };
    let vms: Vec<Value> = obj
        .get("vms")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    let supplier = v.get("supplier").cloned().unwrap_or(Value::Null);
                    let supplier_id = v
                        .get("supplier_id")
                        .filter(|x| !x.is_null())
                        .or_else(|| supplier.get("supplier_id"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let supplier_name = v
                        .get("supplier_name")
                        .filter(|x| !x.is_null())
                        .or_else(|| supplier.get("supplier_name"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let proxy = v
                        .get("proxy")
                        .and_then(Value::as_object)
                        .map(|p| {
                            json!({
                                "id": p.get("id").cloned().unwrap_or(Value::Null),
                                "host": p.get("host").cloned().unwrap_or(Value::Null),
                                "port": p.get("port").cloned().unwrap_or(Value::Null),
                                "status": p.get("status").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .unwrap_or(Value::Null);
                    json!({
                        "id": v.get("id").cloned().unwrap_or(Value::Null),
                        "name": v.get("name").cloned().unwrap_or(Value::Null),
                        "owner_user_id": v.get("owner_user_id").cloned().unwrap_or(Value::Null),
                        "supplier": supplier,
                        "supplier_id": supplier_id,
                        "supplier_name": supplier_name,
                        "platform": v.get("platform").cloned().unwrap_or(Value::Null),
                        "family": v.get("family").cloned().unwrap_or(Value::Null),
                        "kernel": v.get("kernel").cloned().unwrap_or(Value::Null),
                        "runtime_type": v.get("runtime_type").cloned().unwrap_or(Value::Null),
                        "status": v.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                        "schedulable": v.get("schedulable").and_then(Value::as_bool) != Some(false),
                        "availability_state": v.get("availability_state").cloned().unwrap_or(Value::Null),
                        "unavailable_reasons": v
                            .get("unavailable_reasons")
                            .filter(|x| x.is_array())
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                        "schedule_state": v.get("schedule_state").cloned().unwrap_or(Value::Null),
                        "schedule_disabled_reason": v.get("schedule_disabled_reason").cloned().unwrap_or(Value::Null),
                        "lifecycle": project_lifecycle(v),
                        "has_token": v.get("has_token").and_then(Value::as_bool).unwrap_or(false),
                        "has_refresh": v.get("has_refresh").and_then(Value::as_bool).unwrap_or(false),
                        "inflight": v.get("inflight").and_then(Value::as_i64).unwrap_or(0),
                        "active_requests": v.get("active_requests").and_then(Value::as_i64).unwrap_or(0),
                        "fable_inflight": v.get("fable_inflight").and_then(Value::as_i64).unwrap_or(0),
                        "queue_depth": v.get("queue_depth").and_then(Value::as_i64).unwrap_or(0),
                        "proxy_configured": v.get("proxy_configured").and_then(Value::as_bool).unwrap_or(false),
                        "proxy": proxy,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let billing = obj
        .get("billing")
        .and_then(Value::as_object)
        .map(|b| {
            json!({
                "today": b.get("today").cloned().unwrap_or(Value::Null),
                "total": b.get("total").cloned().unwrap_or(Value::Null),
            })
        })
        .unwrap_or(Value::Null);

    let health = obj
        .get("health")
        .and_then(Value::as_object)
        .map(|h| {
            json!({
                "status": h.get("status").and_then(Value::as_str).unwrap_or("ok"),
                "service": h.get("service").and_then(Value::as_str).unwrap_or("vm2api"),
            })
        })
        .unwrap_or_else(|| json!({ "status": "ok", "service": "vm2api" }));

    let mut out = Map::new();
    if let Some(bm) = backend_mode_view.as_object() {
        for (k, v) in bm {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("health".into(), health);
    out.insert(
        "summary".into(),
        obj.get("summary").cloned().unwrap_or_else(|| json!({})),
    );
    let proxy_pool = obj
        .get("proxy_pool")
        .and_then(Value::as_object)
        .map(|pp| {
            let mut m = pp.clone();
            if !m.contains_key("enabled") || m.get("enabled").is_some_and(Value::is_null) {
                m.insert(
                    "enabled".into(),
                    pp.get("total").cloned().unwrap_or_else(|| json!(0)),
                );
            }
            if !m.contains_key("online") || m.get("online").is_some_and(Value::is_null) {
                m.insert(
                    "online".into(),
                    pp.get("ok").cloned().unwrap_or_else(|| json!(0)),
                );
            }
            if !m.contains_key("offline") || m.get("offline").is_some_and(Value::is_null) {
                m.insert(
                    "offline".into(),
                    pp.get("dead").cloned().unwrap_or_else(|| json!(0)),
                );
            }
            if !m.contains_key("bound_vms") || m.get("bound_vms").is_some_and(Value::is_null) {
                m.insert(
                    "bound_vms".into(),
                    pp.get("bound").cloned().unwrap_or_else(|| json!(0)),
                );
            }
            Value::Object(m)
        })
        .unwrap_or(Value::Null);
    out.insert("proxy_pool".into(), proxy_pool);
    out.insert("vms".into(), Value::Array(vms));
    out.insert("billing".into(), billing);
    out.insert("ops".into(), obj.get("ops").cloned().unwrap_or(Value::Null));
    // Published shape. `requests` and `errors` are the usage-log totals (null when they could not
    // be read); the other counters have no source and stay at their constant.
    let total = |k: &str| {
        obj.get("billing")
            .and_then(|b| b.get("total"))
            .and_then(|t| t.get(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    out.insert(
        "gateway_stats".into(),
        json!({
            "requests": total("requests"), "passthrough": 0, "convert": 0, "rewrite": 0,
            "stream": 0, "errors": total("errors"), "by_route": {},
        }),
    );
    Value::Object(out)
}

fn project_proxy_pool(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return raw.clone();
    };
    let mut out = obj.clone();
    if let Some(Value::Object(mut cfg)) = out.get("config").cloned() {
        cfg.remove("dns_primary");
        cfg.remove("dns_disable_svcb_https");
        cfg.remove("degraded_pool_ids");
        out.insert("config".into(), Value::Object(cfg));
    }
    Value::Object(out)
}

fn parse_allowed_ids(v: Option<&Value>) -> Vec<String> {
    parse_allowed_vms(v)
}

fn key_write_error(status: StatusCode, code: &'static str, message: &'static str) -> SanitizeError {
    SanitizeError {
        status,
        code,
        message,
    }
}

fn key_has_pool_pin(rec: &Value) -> bool {
    normalize_owner_id(rec.get("default_pool_id").or_else(|| rec.get("vm_pool_id"))).is_some()
        || !parse_allowed_vms(rec.get("allowed_pool_ids")).is_empty()
}

fn validate_owner(record: &Value) -> Result<(), SanitizeError> {
    validate_owner_id(record.get("owner_id"))
}

fn validate_owner_id(owner: Option<&Value>) -> Result<(), SanitizeError> {
    if normalize_owner_id(owner)
        .as_deref()
        .is_some_and(gateway_store::is_reserved_key_owner)
    {
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "Reserved owner_id",
        ));
    }
    Ok(())
}

fn key_scope_record(rec: &ApiKeyRecord, pools: &[String]) -> Value {
    let mut scope = json!({
        "status":rec.status, "allowed_models":rec.allowed_models,
        "id":rec.id, "owner_id":rec.owner_id, "user_id":rec.user_id, "permission_tier":rec.permission_tier,
        "category":rec.category, "group_type":rec.group_type, "key_mode":rec.key_mode,
        "access_mode":rec.access_mode, "platforms":rec.platforms, "allowed_pool_ids":pools,
        "default_pool_id":rec.default_pool_id, "vm_pool_id":rec.vm_pool_id, "pool_binding_mode":rec.pool_binding_mode,
        "allowed_vms":rec.allowed_vms, "allowed_endpoints":rec.allowed_endpoints,
        "api_endpoint_id":rec.api_endpoint_id, "allowed_gemini_envs":rec.allowed_gemini_envs,
    });
    if rec.default_pool_id.is_none() && rec.access_mode.is_none() {
        scope["default_pool_id"] = json!(rec.vm_pool_id);
    }
    scope
}

fn scope_guard(approved: Option<Value>) -> KeyScopeGuard {
    Arc::new(move |phase, key, pools| {
        let scope = key_scope_record(key, pools);
        match phase {
            KeyScopePhase::Locked => approved.as_ref() == Some(&scope),
            KeyScopePhase::Final => assert_scoped_key_record(&scope).is_ok(),
        }
    })
}

/// New resource policies can store `group_type=all` even for a scoped key.
fn is_global_platform_key(rec: &Value) -> bool {
    let policy = key_tier_policy_from_record(Some(rec));
    policy.permission_tier == "platform"
        && match rec["access_mode"].as_str() {
            Some("scoped") => false,
            Some(_) => true,
            None => policy.group_type == "all" && !key_has_pool_pin(rec),
        }
}

/// Effective-scope rules a token without `keys:global` must satisfy, checked on the final key
/// (the create body, or the stored key merged with the patch):
/// - `resource` keeps at least one non-empty pin;
/// - `platform` keeps an effective pin for its service.
fn assert_scoped_key_record(rec: &Value) -> Result<(), SanitizeError> {
    validate_owner(rec)?;
    let policy = key_tier_policy_from_record(Some(rec));
    // Resource mode replaces legacy pins. Never let an old VM or default pool justify `all`.
    if let Some(mode) = rec["access_mode"].as_str() {
        if mode == "scoped"
            && ["platforms", "allowed_pool_ids"].iter().any(|field| {
                rec[*field].as_array().is_some_and(|ids| {
                    ids.iter()
                        .any(|id| id.as_str().is_some_and(|s| !s.trim().is_empty()))
                })
            })
        {
            return Ok(());
        }
        if mode == "all" && policy.owner_id.is_some() {
            return Ok(());
        }
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "A scoped key requires platforms or allowed_pool_ids",
        ));
    }
    let pool_pin = key_has_pool_pin(rec);
    if rec["key_mode"] == "image_only" {
        if policy.owner_id.is_some() || (rec["pool_binding_mode"] == "strict_pool" && pool_pin) {
            return Ok(());
        }
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "Unscoped image keys require keys:global",
        ));
    }
    if policy.permission_tier == "resource" {
        let pinned = pool_pin
            || !policy.allowed_vms.is_empty()
            || !policy.allowed_endpoints.is_empty()
            || policy.api_endpoint_id.is_some()
            || !policy.allowed_gemini_envs.is_empty();
        if !pinned {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "key_resources_required",
                "resource permission_tier requires at least one pinned VM, API endpoint, or Gemini environment",
            ));
        }
        return Ok(());
    }
    if policy.permission_tier != "platform" {
        return Ok(());
    }
    if policy.group_type == "all" && !(pool_pin && policy.category == "oauth") {
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "Global unscoped platform API keys require the keys:global integration scope; specify permission_tier/owner_id or group_type and allowed_vms",
        ));
    }
    if policy.group_type == "gemini" {
        if policy.allowed_gemini_envs.is_empty() {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "key_resources_required",
                "allowed_gemini_envs is required for scoped platform gemini keys",
            ));
        }
    } else if policy.category == "api" {
        if policy.allowed_endpoints.is_empty() && policy.api_endpoint_id.is_none() {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "key_resources_required",
                "allowed_endpoints or api_endpoint_id is required for scoped api keys",
            ));
        }
    } else if policy.allowed_vms.is_empty() && !pool_pin {
        return Err(key_write_error(
            StatusCode::BAD_REQUEST,
            "key_vms_required",
            "allowed_vms must be a non-empty list of VM IDs",
        ));
    }
    Ok(())
}

/// PATCH by a token without `keys:global`: judge the stored key merged with the patch, not the patch alone.
fn assert_scoped_key_patch(
    existing: &Value,
    patch: &Map<String, Value>,
    tier: Option<&str>,
    group_type: Option<&str>,
    category: Option<&str>,
) -> Result<(), SanitizeError> {
    if is_global_platform_key(existing) {
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "Global unscoped platform API keys can only be modified with the keys:global integration scope",
        ));
    }
    validate_owner(existing)?;
    let current_owner = normalize_key_owner_id(existing.get("owner_id"));
    if patch.contains_key("owner_id")
        && normalize_key_owner_id(patch.get("owner_id")) != current_owner
    {
        return Err(key_write_error(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "owner_id of an existing API key can only be changed with the keys:global integration scope",
        ));
    }
    if tier == Some("platform") && current_owner.is_some() {
        return Err(key_write_error(
            StatusCode::BAD_REQUEST,
            "invalid_permission_tier",
            "platform permission_tier cannot bind a tenant owner_id",
        ));
    }
    let mut merged = existing.as_object().cloned().unwrap_or_default();
    merged.insert("owner_id".into(), json!(current_owner));
    if let Some(t) = tier {
        merged.insert("permission_tier".into(), json!(t));
    }
    if let Some(g) = group_type {
        merged.insert("group_type".into(), json!(g));
    }
    if let Some(c) = category {
        merged.insert("category".into(), json!(c));
    }
    for key in [
        "allowed_vms",
        "allowed_endpoints",
        "allowed_gemini_envs",
        "api_endpoint_id",
        "pool_binding_mode",
        "default_pool_id",
        "allowed_pool_ids",
        "vm_pool_id",
        "access_mode",
        "platforms",
        "key_mode",
    ] {
        if let Some(v) = patch.get(key) {
            merged.insert(key.into(), v.clone());
        }
    }
    if existing["key_mode"] != "image_only"
        && existing["access_mode"].is_null()
        && merged.get("access_mode").is_none_or(Value::is_null)
    {
        // Reuse the panel's precedence and strict -> legacy reset, including implicit clears.
        let bindings = parse_allowed_vms(existing.get("allowed_pool_ids"));
        let binding = vm2_panel::handlers::keyscope::normalize_key_pool_binding_input(
            &Value::Object(patch.clone()),
            Some(existing),
            &bindings,
            true,
            &|_| true,
        )
        .map_err(|_| {
            key_write_error(
                StatusCode::BAD_REQUEST,
                "invalid_pool_binding",
                "Invalid or empty pool binding",
            )
        })?;
        if let Some(binding) = binding {
            merged.insert("default_pool_id".into(), json!(binding.default_pool_id));
            merged.insert("vm_pool_id".into(), json!(binding.default_pool_id));
            merged.insert("allowed_pool_ids".into(), json!(binding.allowed_pool_ids));
        }
    }
    let merged = Value::Object(merged);
    let policy = key_tier_policy_from_record(Some(&merged));
    if policy.permission_tier == "tenant"
        && policy.owner_id.is_none()
        && normalize_owner_id(existing.get("user_id")).is_none()
    {
        return Err(key_write_error(
            StatusCode::BAD_REQUEST,
            "key_owner_required",
            "tenant permission_tier requires a non-empty owner_id",
        ));
    }
    assert_scoped_key_record(&merged)
}

/// The body of a sanitized write route: empty is `{}`; anything but a JSON object is `invalid_json`.
fn parse_write_body(raw: &[u8]) -> Result<Value, String> {
    if raw.is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(v @ Value::Object(_)) => Ok(v),
        Ok(_) => Err("Request body must be a JSON object".to_owned()),
        Err(e) => Err(format!("Invalid JSON body: {e}")),
    }
}

#[cfg(test)]
fn sanitize_api_key_write_body(
    body: &Value,
    is_create: bool,
    allow_global: bool,
    existing: Option<&Value>,
) -> Result<Value, SanitizeError> {
    sanitize_key(body, is_create, allow_global, existing, None, &[])
}

fn sanitize_key(
    body: &Value,
    is_create: bool,
    allow_global: bool,
    existing: Option<&Value>,
    ext: Option<&dyn IntegrationExt>,
    extra: &[&str],
) -> Result<Value, SanitizeError> {
    validate_owner(body)?;
    if body.get("note").is_some() {
        return Err(key_write_error(
            StatusCode::BAD_REQUEST,
            "unsupported_field",
            "note is not writable",
        ));
    }
    if body.get("key").is_some() || body.get("custom_key").is_some() {
        return Err(key_write_error(
            StatusCode::BAD_REQUEST,
            "custom_key_forbidden",
            "Integration keys must use generated credentials",
        ));
    }
    let mut out = match pick_allowed(body, API_KEY_WRITE_ALLOWED, extra) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Some(ext) = ext {
        ext.sanitize_key_write(body, &mut out, is_create)?;
        validate_owner_id(out.get("owner_id"))?;
        if out.contains_key("key") || out.contains_key("custom_key") {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "custom_key_forbidden",
                "Integration keys must use generated credentials",
            ));
        }
    }
    if let Some(owner) = out.get_mut("owner_id") {
        *owner = json!(normalize_key_owner_id(Some(owner)));
    }
    if let Some(value) = out.remove("default_concurrency")
        && !out.contains_key("max_concurrency")
    {
        if !value.as_u64().is_some_and(|n| n <= 128) {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "invalid_concurrency",
                "default_concurrency must be an integer from 0 to 128",
            ));
        }
        out.insert("max_concurrency".into(), value);
    }

    let has_non_empty = |k: &str| {
        out.get(k).is_some_and(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        })
    };

    let has_type = has_non_empty("group_type");
    let group_type = if has_type {
        normalize_group_type(out.get("group_type"), None)
    } else if is_create {
        Some("all".to_owned())
    } else {
        None
    };
    if has_type && group_type.is_none() {
        return Err(SanitizeError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_group_type",
            message: "group_type must be one of all, anthropic, openai, gemini",
        });
    }

    let has_cat = has_non_empty("category");
    let category = if has_cat {
        normalize_key_category(out.get("category"), None)
    } else if is_create {
        Some("oauth".to_owned())
    } else {
        None
    };
    if has_cat && category.is_none() {
        return Err(SanitizeError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_key_category",
            message: "category must be one of oauth, api, all",
        });
    }

    let owner_id = normalize_key_owner_id(out.get("owner_id"));
    let has_tier = has_non_empty("permission_tier");
    let tier = if has_tier {
        normalize_permission_tier(out.get("permission_tier"), None)
    } else if owner_id.is_some() {
        Some("tenant".to_owned())
    } else {
        Some("platform".to_owned())
    };
    if has_tier && tier.is_none() {
        return Err(SanitizeError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_permission_tier",
            message: "permission_tier must be one of platform, tenant, resource",
        });
    }
    let tier_s = tier.as_deref().unwrap_or("platform");
    // A guarded PATCH judges tier and owner on the stored key merged with the patch (below), not on the patch alone.
    let guarded_patch = !is_create && !allow_global;
    if guarded_patch && existing.is_none() {
        return Err(key_write_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "api key not found",
        ));
    }
    if !guarded_patch {
        if tier_s == "tenant" && owner_id.is_none() {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "key_owner_required",
                "tenant permission_tier requires a non-empty owner_id",
            ));
        }
        if tier_s == "platform" && owner_id.is_some() {
            return Err(key_write_error(
                StatusCode::BAD_REQUEST,
                "invalid_permission_tier",
                "platform permission_tier cannot bind a tenant owner_id",
            ));
        }
    }

    let vms = parse_allowed_vms(out.get("allowed_vms"));
    let endpoints = parse_allowed_ids(out.get("allowed_endpoints"));
    let gemini_envs = parse_allowed_ids(out.get("allowed_gemini_envs"));
    let pinned_endpoint_id = normalize_owner_id(out.get("api_endpoint_id"));

    // Without `keys:global` the final key must stay inside a tenant owner or a non-empty pin set:
    // - create: the body itself is the final key;
    // - patch: the stored key merged with the patch, so clearing pins, widening group_type/category,
    //   moving owner_id, or touching a global key cannot widen an existing scoped key.
    if !allow_global {
        if is_create {
            let mut record = Value::Object(out.clone());
            record["permission_tier"] = json!(tier_s);
            record["owner_id"] = json!(owner_id);
            record["group_type"] = json!(group_type);
            record["category"] = json!(category);
            record["allowed_vms"] = json!(vms);
            record["allowed_endpoints"] = json!(endpoints);
            record["allowed_gemini_envs"] = json!(gemini_envs);
            record["api_endpoint_id"] = json!(pinned_endpoint_id);
            assert_scoped_key_record(&record)?;
        } else if let Some(existing) = existing {
            assert_scoped_key_patch(
                existing,
                &out,
                has_tier.then_some(tier_s),
                group_type.as_deref(),
                category.as_deref(),
            )?;
        }
    }

    if out.contains_key("allowed_vms") {
        out.insert("allowed_vms".into(), json!(vms));
    }
    if out.contains_key("allowed_endpoints") {
        out.insert("allowed_endpoints".into(), json!(endpoints));
    }
    if out.contains_key("allowed_gemini_envs") {
        out.insert("allowed_gemini_envs".into(), json!(gemini_envs));
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------------------
// Strict Route Allowlist (`matchIntegrationRoute` + `matchAfoIntegrationRoute`)

#[derive(Clone, Copy)]
enum ResponseProjector {
    Overview,
    PackageSecrets,
    EndpointList,
    EndpointItem,
    EndpointKey,
    ProxyPool,
    ApiKeyList,
}

enum MatchedRoute {
    Ping,
    Delegate {
        scopes: &'static [&'static str],
        panel_path: String,
        require_proxy_write_when_inline: bool,
        unwrap_item: bool,
        sanitizer: Option<BodySanitizer>,
        projector: Option<ResponseProjector>,
    },
    DelegateAnyScope {
        any_of_scopes: &'static [&'static str],
        panel_path: String,
    },
}

/// The routes the dispatcher serves: the core table, then those an extension adds under it.
fn match_route(
    method: &HttpMethod,
    path: &str,
    extension: Option<&dyn IntegrationExt>,
) -> Option<MatchedRoute> {
    match_integration_route(method, path).or_else(|| {
        let rest = path.strip_prefix("/api/integration/v1/")?;
        let segs = rest.split('/').collect::<Vec<_>>();
        let route = extension?.match_route(method, &segs)?;
        if !route.panel_path.starts_with("/api/panel/") || route.scopes.is_empty() {
            return None;
        }
        Some(MatchedRoute::Delegate {
            scopes: route.scopes,
            panel_path: route.panel_path,
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: route.sanitizer,
            projector: None,
        })
    })
}

fn match_integration_route(method: &HttpMethod, pathname: &str) -> Option<MatchedRoute> {
    let sub = pathname.strip_prefix(INTEGRATION_PREFIX)?;
    let sub = if sub.is_empty() { "/" } else { sub };

    // 0. Ping / Meta
    if *method == HttpMethod::GET && (sub == "/ping" || sub == "/meta") {
        return Some(MatchedRoute::Ping);
    }

    // 1. Overview / Dashboard & read-only Analytics
    if *method == HttpMethod::GET && (sub == "/overview" || sub == "/dashboard") {
        return Some(MatchedRoute::Delegate {
            scopes: &["overview:read"],
            panel_path: "/api/panel/dashboard".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::Overview),
        });
    }
    if *method == HttpMethod::GET && sub == "/analytics/pool-mortality" {
        return Some(MatchedRoute::DelegateAnyScope {
            any_of_scopes: &["overview:read", "analytics:read"],
            panel_path: "/api/panel/analytics/pool-mortality".to_owned(),
        });
    }

    let segs: Vec<&str> = sub.split('/').filter(|s| !s.is_empty()).collect();

    let pool_scopes: Option<&'static [&'static str]> = match (method.as_str(), segs.as_slice()) {
        ("GET", ["pools"] | ["pools", _] | ["cluster", "nodes"]) => Some(&["vms:read"]),
        (
            "POST",
            ["pools"] | ["pools", "presets", "reset"] | ["pools", _, "reset-machine-sticky"],
        )
        | ("PATCH" | "DELETE", ["pools", _])
        | ("PUT", ["pools", _, "members"]) => Some(&["vms:write"]),
        ("GET", ["pools", _, "keys"]) => Some(&["vms:read", "keys:read"]),
        // These handlers change arbitrary key bindings outside the guarded key PATCH path.
        ("POST", ["pools", _, "keys"]) | ("DELETE", ["pools", _, "keys", _]) => {
            Some(&["vms:write", "keys:write", "keys:global"])
        }
        _ => None,
    };
    if let Some(scopes) = pool_scopes {
        return Some(MatchedRoute::Delegate {
            scopes,
            panel_path: format!("/api/panel/{}", segs.join("/")),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        });
    }

    match segs.as_slice() {
        // 2. VMs
        ["vms"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: "/api/panel/vms".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: "/api/panel/vms/create".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: Some(BodySanitizer::VmCreate),
            projector: None,
        }),
        ["vms", "import"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["credentials:write"],
            panel_path: "/api/panel/vms/import".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", "package"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write", "credentials:write"],
            panel_path: "/api/panel/vms/package".to_owned(),
            require_proxy_write_when_inline: true,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::PackageSecrets),
        }),
        ["vms", "create-options"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: "/api/panel/vms/create-options".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: format!("/api/panel/vms/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id] if *method == HttpMethod::DELETE => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: format!("/api/panel/vms/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id] if *method == HttpMethod::PATCH => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: format!("/api/panel/vms/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: Some(BodySanitizer::VmPatch),
            projector: None,
        }),
        [
            "vms",
            id,
            action @ ("start" | "stop" | "restart" | "schedulable" | "recover" | "test-chat"),
        ] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: format!("/api/panel/vms/{id}/{action}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id, "probe"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: format!("/api/panel/vms/{id}/probe"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id, "supplier"] if *method == HttpMethod::PATCH || *method == HttpMethod::PUT => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/vms/{id}/supplier"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: Some(BodySanitizer::SupplierPatch),
                projector: None,
            })
        }
        ["vms", id, "owner"] if *method == HttpMethod::PATCH => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: format!("/api/panel/vms/{id}/owner"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["vms", id, "cooldown", "clear"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/vms/{id}/cooldown/clear"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["vms", id, "credential", "clear"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["credentials:write"],
                panel_path: format!("/api/panel/vms/{id}/credential/clear"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["vms", id, "oauth", "auth-url"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["credentials:write"],
                panel_path: format!("/api/panel/vms/{id}/oauth/generate-auth-url"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["vms", id, "oauth", "exchange"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["credentials:write"],
                panel_path: format!("/api/panel/vms/{id}/oauth/exchange-code"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }

        // 3. Gemini
        ["gemini", "package"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write", "credentials:write"],
            panel_path: "/api/panel/gemini/package".to_owned(),
            require_proxy_write_when_inline: true,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::PackageSecrets),
        }),
        ["gemini", "environments"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: "/api/panel/gemini".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["gemini", "environments"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: "/api/panel/gemini/environments".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["gemini", "environments", id] if *method == HttpMethod::GET => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:read"],
                panel_path: format!("/api/panel/gemini/environments/{id}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id] if *method == HttpMethod::DELETE => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id] if *method == HttpMethod::PATCH => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: Some(BodySanitizer::GeminiPatch),
                projector: None,
            })
        }
        ["gemini", "environments", id, "stats"] if *method == HttpMethod::GET => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:read"],
                panel_path: format!("/api/panel/gemini/environments/{id}/stats"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "authorization"]
            if *method == HttpMethod::POST || *method == HttpMethod::PUT =>
        {
            Some(MatchedRoute::Delegate {
                scopes: &["credentials:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/authorization"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "supplier"]
            if *method == HttpMethod::PATCH || *method == HttpMethod::PUT =>
        {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/supplier"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: Some(BodySanitizer::SupplierPatch),
                projector: None,
            })
        }
        ["gemini", "environments", id, "owner"] if *method == HttpMethod::PATCH => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/owner"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "import"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["credentials:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/import"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "proxy"] if *method == HttpMethod::PUT => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/proxy"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "proxy", "probe"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:read"],
                panel_path: format!("/api/panel/gemini/environments/{id}/proxy/probe"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["gemini", "environments", id, "fingerprint", "reset"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: format!("/api/panel/gemini/environments/{id}/fingerprint/reset"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        [
            "gemini",
            "environments",
            id,
            action @ ("models" | "refresh" | "schedulable" | "recover" | "test-chat"),
        ] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["vms:write"],
            panel_path: format!("/api/panel/gemini/environments/{id}/{action}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["gemini", "environments", id, "test-chat", run_id]
            if *method == HttpMethod::GET || *method == HttpMethod::DELETE =>
        {
            Some(MatchedRoute::Delegate {
                scopes: if *method == HttpMethod::GET {
                    &["vms:read"]
                } else {
                    &["vms:write"]
                },
                panel_path: format!("/api/panel/gemini/environments/{id}/test-chat/{run_id}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }

        // 4. API Endpoints
        ["api-endpoints"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["endpoints:read"],
            panel_path: "/api/panel/api-endpoints".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::EndpointList),
        }),
        ["api-endpoints"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["endpoints:write"],
            panel_path: "/api/panel/api-endpoints".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: true,
            sanitizer: Some(BodySanitizer::ApiEndpointWrite),
            projector: Some(ResponseProjector::EndpointItem),
        }),
        ["api-endpoints", id] if *method == HttpMethod::PATCH => Some(MatchedRoute::Delegate {
            scopes: &["endpoints:write"],
            panel_path: format!("/api/panel/api-endpoints/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: true,
            sanitizer: Some(BodySanitizer::ApiEndpointWrite),
            projector: Some(ResponseProjector::EndpointItem),
        }),
        ["api-endpoints", id] if *method == HttpMethod::DELETE => Some(MatchedRoute::Delegate {
            scopes: &["endpoints:write"],
            panel_path: format!("/api/panel/api-endpoints/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["api-endpoints", id, "keys"] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["endpoints:write"],
                panel_path: format!("/api/panel/api-endpoints/{id}/keys"),
                require_proxy_write_when_inline: false,
                unwrap_item: true,
                sanitizer: None,
                projector: Some(ResponseProjector::EndpointKey),
            })
        }
        ["api-endpoints", id, "keys", key_id] if *method == HttpMethod::DELETE => {
            Some(MatchedRoute::Delegate {
                scopes: &["endpoints:write"],
                panel_path: format!("/api/panel/api-endpoints/{id}/keys/{key_id}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }

        // 5. Proxies
        ["proxies"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["proxies:read"],
            panel_path: "/api/panel/proxies".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::ProxyPool),
        }),
        ["proxies", "import"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["proxies:write"],
            panel_path: "/api/panel/proxies/import".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["proxies", id, action @ ("probe" | "bind" | "unbind")] if *method == HttpMethod::POST => {
            Some(MatchedRoute::Delegate {
                scopes: &["proxies:write"],
                panel_path: format!("/api/panel/proxies/{id}/{action}"),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["proxies", id] if *method == HttpMethod::DELETE => Some(MatchedRoute::Delegate {
            scopes: &["proxies:write"],
            panel_path: format!("/api/panel/proxies/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),

        // 6. API Keys
        ["api-keys"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["keys:read"],
            panel_path: "/api/panel/api-keys".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: Some(ResponseProjector::ApiKeyList),
        }),
        ["api-keys"] if *method == HttpMethod::POST => Some(MatchedRoute::Delegate {
            scopes: &["keys:write"],
            panel_path: "/api/panel/api-keys".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: true,
            sanitizer: Some(BodySanitizer::ApiKeyCreate),
            projector: None,
        }),
        ["api-keys", id] if *method == HttpMethod::PATCH => Some(MatchedRoute::Delegate {
            scopes: &["keys:write"],
            panel_path: format!("/api/panel/api-keys/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: true,
            sanitizer: Some(BodySanitizer::ApiKeyPatch((*id).to_owned())),
            projector: None,
        }),
        ["api-keys", id] if *method == HttpMethod::DELETE => Some(MatchedRoute::Delegate {
            scopes: &["keys:write"],
            panel_path: format!("/api/panel/api-keys/{id}"),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),

        // 7. AFO & Suppliers
        ["afo", "mode"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["overview:read"],
            panel_path: "/api/panel/afo/mode".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),
        ["afo", "mode"] if *method == HttpMethod::PATCH || *method == HttpMethod::PUT => {
            Some(MatchedRoute::Delegate {
                scopes: &["vms:write"],
                panel_path: "/api/panel/afo/mode".to_owned(),
                require_proxy_write_when_inline: false,
                unwrap_item: false,
                sanitizer: None,
                projector: None,
            })
        }
        ["suppliers"] if *method == HttpMethod::GET => Some(MatchedRoute::Delegate {
            scopes: &["vms:read"],
            panel_path: "/api/panel/suppliers".to_owned(),
            require_proxy_write_when_inline: false,
            unwrap_item: false,
            sanitizer: None,
            projector: None,
        }),

        _ => None,
    }
}

fn apply_projection(
    projector: Option<ResponseProjector>,
    data: Value,
    afo: &AfoBackendModeStore,
) -> Value {
    match projector {
        None => data,
        Some(ResponseProjector::Overview) => project_overview(&data, &afo.get_view()),
        Some(ResponseProjector::PackageSecrets) => {
            let mut data = data;
            strip_package_response_secrets(&mut data);
            data
        }
        Some(ResponseProjector::EndpointList) => {
            json!({"items":data["items"].as_array().cloned().unwrap_or_default()})
        }
        Some(ResponseProjector::EndpointItem | ResponseProjector::EndpointKey) => data,
        Some(ResponseProjector::ProxyPool) => project_proxy_pool(&data),
        Some(ResponseProjector::ApiKeyList) => {
            let items = data
                .get("keys")
                .or_else(|| data.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total = data.get("total").and_then(Value::as_i64).unwrap_or(0);
            let active = data.get("active").and_then(Value::as_i64).unwrap_or(0);
            json!({ "items": items, "total": total, "active": active })
        }
    }
}

fn normalize_envelope(
    status: StatusCode,
    payload: Value,
    projector: Option<ResponseProjector>,
    unwrap_item: bool,
    afo: &AfoBackendModeStore,
) -> (StatusCode, Value) {
    // Proxy and upstream diagnostics can echo full URLs and headers. Keep only machine codes.
    if status.as_u16() >= 400 || payload["ok"] == false {
        let code = payload["error"]["code"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 80
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .unwrap_or("request_failed");
        return (
            status,
            json!({"ok":false,"error":{"code":code,"message":"Request failed"}}),
        );
    }
    // A Gemini list is several MiB. Move its values across the delegated response boundary.
    let data = match payload {
        Value::Object(mut obj) => {
            if let Some(data) = obj.remove("data") {
                data
            } else if unwrap_item && obj.contains_key("item") {
                obj.remove("item").unwrap_or(Value::Null)
            } else {
                if obj.get("ok") == Some(&Value::Bool(true)) {
                    obj.remove("ok");
                }
                Value::Object(obj)
            }
        }
        other => other,
    };
    let projected = apply_projection(projector, data, afo);
    let mut envelope = json!({"ok":true});
    envelope["data"] = projected;
    (status, envelope)
}

// ---------------------------------------------------------------------------
// Shared List Read Cache (`?fields=`, `If-None-Match` 304, `br`/`gzip`)

/// One delegated list answer (`{ status, body }`).
type ListAnswer = (StatusCode, Arc<Value>);
/// The one shared build of a key (`inflight` of Node's `rebuild`).
type ListLoad = futures_util::future::Shared<futures_util::future::BoxFuture<'static, ListAnswer>>;

struct WirePool {
    active: Arc<Semaphore>,
    outstanding: Arc<Semaphore>,
}

impl WirePool {
    fn new() -> Self {
        Self {
            active: Arc::new(Semaphore::new(READ_CACHE_MAX_INFLIGHT)),
            // Bound detached initializers before spawning, including one wave waiting for CPU.
            outstanding: Arc::new(Semaphore::new(2 * READ_CACHE_MAX_INFLIGHT)),
        }
    }

    fn start<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(
        &self,
        deadline: Instant,
        build: F,
    ) -> Result<impl Future<Output = Result<T, WireError>> + Send + use<T, F>, WireError> {
        if Instant::now() >= deadline {
            return Err(WireError::Timeout);
        }
        let admission = self
            .outstanding
            .clone()
            .try_acquire_owned()
            .map_err(|_| WireError::Busy)?;
        let active = self.active.clone();
        Ok(async move {
            let permit = timeout_at(deadline, active.acquire_owned())
                .await
                .map_err(|_| WireError::Timeout)?
                .map_err(|_| WireError::Failed)?;
            if Instant::now() >= deadline {
                return Err(WireError::Timeout);
            }
            tokio::task::spawn_blocking(move || {
                let _permits = (admission, permit);
                build()
            })
            .await
            .map_err(|_| WireError::Failed)
        })
    }
}

static WIRE_POOL: LazyLock<WirePool> = LazyLock::new(WirePool::new);

#[derive(Clone, Copy)]
struct ListBudget<'a> {
    deadline: Instant,
    pool: &'a WirePool,
}

impl<'a> ListBudget<'a> {
    fn new(pool: &'a WirePool) -> Self {
        Self {
            deadline: Instant::now() + std::time::Duration::from_millis(READ_CACHE_WAIT_MS),
            pool,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum WireError {
    Busy,
    Timeout,
    Failed,
}

type WireJob<T> =
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, Result<T, WireError>>>;

struct WireCell<T> {
    job: Arc<Mutex<Option<WireJob<T>>>>,
}

impl<T> Default for WireCell<T> {
    fn default() -> Self {
        Self {
            job: Arc::default(),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> WireCell<T> {
    async fn get_or_build(
        &self,
        budget: ListBudget<'_>,
        build: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, WireError> {
        use futures_util::FutureExt as _;
        let deadline = budget.deadline;
        let job = {
            let mut slot = self.job.lock();
            if let Some(job) = slot.as_ref() {
                job.clone()
            } else {
                let init = budget.pool.start(deadline, build)?;
                let registration = Arc::downgrade(&self.job);
                // Only this task queues for execution. Every caller, including the first,
                // waits on the same result with its own remaining request time.
                let task = tokio::spawn(async move {
                    let result = init.await;
                    // Clear failures even if the last waiter already disconnected.
                    if result.is_err()
                        && let Some(slot) = registration.upgrade()
                    {
                        slot.lock().take();
                    }
                    result
                });
                let job = task
                    .map(|r| r.unwrap_or(Err(WireError::Failed)))
                    .boxed()
                    .shared();
                *slot = Some(job.clone());
                job
            }
        };
        if Instant::now() >= deadline {
            return job.now_or_never().unwrap_or(Err(WireError::Timeout));
        }
        timeout_at(deadline, job)
            .await
            .map_err(|_| WireError::Timeout)?
    }
}

/// One cached answer as it goes on the wire, per `?fields=` list (`integrationListVariant`):
/// projected once, serialized once, ETag'd once, and compressed once per encoding, all off the
/// async workers (lists run to hundreds of rows).
struct ListVariant {
    raw: Bytes,
    etag: String,
    br: WireCell<Option<Bytes>>,
    gzip: WireCell<Option<Bytes>>,
    registration: Option<VariantRegistration>,
    #[cfg(test)]
    compressions: Arc<AtomicUsize>,
}

impl ListVariant {
    fn build(body: &Value, fields: &[String]) -> Self {
        let projected = (!fields.is_empty()).then(|| project_list_fields(body, fields));
        let raw = Bytes::from(
            serde_json::to_vec(projected.as_ref().unwrap_or(body))
                .unwrap_or_default()
                .into_boxed_slice(),
        );
        let hash = sha256_hex(&raw);
        let etag = format!("W/\"{}\"", &hash[..22.min(hash.len())]);
        Self {
            raw,
            etag,
            br: WireCell::default(),
            gzip: WireCell::default(),
            registration: None,
            #[cfg(test)]
            compressions: Arc::default(),
        }
    }

    /// A private result needs no detached initializer. Cancellation can release its queue slot
    /// immediately, but a submitted blocking job still owns both permits until exit.
    async fn build_blocking(
        body: Arc<Value>,
        fields: Vec<String>,
        budget: ListBudget<'_>,
    ) -> Result<Arc<Self>, WireError> {
        let init = budget.pool.start(budget.deadline, move || {
            Arc::new(Self::build(&body, &fields))
        })?;
        timeout_at(budget.deadline, init)
            .await
            .map_err(|_| WireError::Timeout)?
    }

    /// The body compressed with `enc` (`None` = failed): compressed once per
    /// encoding on the blocking pool, however many callers ask at once.
    async fn encoded(
        &self,
        enc: &'static str,
        budget: ListBudget<'_>,
    ) -> Result<Option<Bytes>, WireError> {
        let cell = match enc {
            "br" => &self.br,
            "gzip" => &self.gzip,
            _ => return Ok(None),
        };
        let raw = self.raw.clone();
        let registration = self.registration.clone();
        #[cfg(test)]
        let compressions = self.compressions.clone();
        cell.get_or_build(budget, move || {
            #[cfg(test)]
            compressions.fetch_add(1, Ordering::SeqCst);
            let payload = compress_body(&raw, enc)?;
            if let Some(registration) = registration {
                registration.charge(payload.len());
            }
            Some(payload)
        })
        .await
    }
}

fn compress_body(payload: &[u8], enc: &str) -> Option<Bytes> {
    let out = match enc {
        "br" => {
            let mut out = Vec::with_capacity(payload.len() / 4);
            let ok = {
                let mut w = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
                w.write_all(payload).and_then(|_| w.flush()).is_ok()
            };
            ok.then_some(out)?
        }
        "gzip" => {
            let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
            enc.write_all(payload).ok()?;
            enc.finish().ok()?
        }
        _ => return None,
    };
    (!out.is_empty()).then(|| Bytes::from(out.into_boxed_slice()))
}

/// The item keys of a list body (`None` = no list array, so `?fields=` leaves it whole).
fn list_item_fields(body: &Value) -> Option<BTreeSet<String>> {
    let data = body.get("data")?.as_object()?;
    let mut out: Option<BTreeSet<String>> = None;
    for &arr_key in LIST_ARRAYS {
        let Some(Value::Array(items)) = data.get(arr_key) else {
            continue;
        };
        let set = out.get_or_insert_with(BTreeSet::new);
        for m in items.iter().filter_map(Value::as_object) {
            for k in m.keys() {
                if !set.contains(k) {
                    set.insert(k.clone());
                }
            }
        }
    }
    out
}

/// A `?fields=` list reduced to the fields the body can answer: fields no item has project to
/// nothing, so `?fields=a,zz1` and `?fields=a,zz2` share one variant, and a body without a list
/// array shares the whole-body variant. The projected bytes are the same as for `requested`.
fn canonical_fields(requested: &[String], known: Option<&BTreeSet<String>>) -> Vec<String> {
    match known {
        Some(known) if !requested.is_empty() => requested
            .iter()
            .filter(|f| *f == "id" || known.contains(*f))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

type VariantSlot = Arc<WireCell<Arc<ListVariant>>>;

/// Weak identities keep a late compression from charging a replacement with the same fields.
#[derive(Clone)]
struct VariantRegistration {
    table: std::sync::Weak<VariantTable>,
    slot: std::sync::Weak<WireCell<Arc<ListVariant>>>,
    key: Arc<str>,
}

impl VariantRegistration {
    fn charge(&self, bytes: usize) {
        if let (Some(table), Some(slot)) = (self.table.upgrade(), self.slot.upgrade()) {
            table.charge(&self.key, &slot, bytes);
        }
    }
}

struct VariantRec {
    slot: VariantSlot,
    /// Actual serialized bytes, plus each encoding as its single-flight job finishes.
    charged: usize,
    used: u64,
}

#[derive(Default)]
struct VariantSet {
    recs: HashMap<String, VariantRec>,
    bytes: usize,
    clock: u64,
}

/// The `?fields=` variants of one cached list: at most [`READ_CACHE_MAX_VARIANTS`] and
/// [`READ_CACHE_MAX_ENTRY_BYTES`], least recently used evicted first, and every table together
/// at most [`READ_CACHE_MAX_TOTAL_BYTES`] (`total`, shared by the whole cache).
struct VariantTable {
    set: Mutex<VariantSet>,
    total: Arc<AtomicUsize>,
    fields: std::sync::OnceLock<Option<BTreeSet<String>>>,
    #[cfg(test)]
    builds: AtomicUsize,
}

impl Drop for VariantTable {
    fn drop(&mut self) {
        self.total
            .fetch_sub(self.set.get_mut().bytes, Ordering::Relaxed);
    }
}

impl VariantTable {
    fn new(total: Arc<AtomicUsize>) -> Self {
        Self {
            set: Mutex::new(VariantSet::default()),
            total,
            fields: std::sync::OnceLock::new(),
            #[cfg(test)]
            builds: AtomicUsize::new(0),
        }
    }

    /// The shared job of variant `key`, registered (and the variant count bounded) if missing.
    fn slot(&self, key: &str, budget: ListBudget<'_>) -> Result<VariantSlot, WireError> {
        let mut set = self.set.lock();
        set.clock += 1;
        let clock = set.clock;
        if let Some(rec) = set.recs.get_mut(key) {
            rec.used = clock;
            return Ok(Arc::clone(&rec.slot));
        }
        if Instant::now() >= budget.deadline {
            return Err(WireError::Timeout);
        }
        if budget.pool.outstanding.available_permits() == 0
            || (set.recs.len() >= READ_CACHE_MAX_VARIANTS && !self.evict_lru(&mut set, key))
        {
            return Err(WireError::Busy);
        }
        let slot = VariantSlot::default();
        set.recs.insert(
            key.to_owned(),
            VariantRec {
                slot: Arc::clone(&slot),
                charged: 0,
                used: clock,
            },
        );
        Ok(slot)
    }

    fn evict_lru(&self, set: &mut VariantSet, keep: &str) -> bool {
        let Some(victim) = set
            .recs
            .iter()
            // Evicting a pending projection would let the next reader submit it twice.
            .filter(|(k, r)| k.as_str() != keep && Arc::strong_count(&r.slot) == 1)
            .min_by_key(|(_, r)| r.used)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        self.remove(set, &victim);
        true
    }

    fn remove(&self, set: &mut VariantSet, key: &str) {
        if let Some(rec) = set.recs.remove(key) {
            set.bytes -= rec.charged;
            self.total.fetch_sub(rec.charged, Ordering::Relaxed);
        }
    }

    /// Each wire job charges its output exactly once. Reject the entire variant on overflow.
    fn charge(&self, key: &str, slot: &VariantSlot, bytes: usize) {
        let mut set = self.set.lock();
        if !set
            .recs
            .get(key)
            .is_some_and(|r| Arc::ptr_eq(&r.slot, slot))
        {
            return;
        }
        if bytes > READ_CACHE_MAX_ENTRY_BYTES {
            self.remove(&mut set, key);
            return;
        }
        while (set.bytes + bytes > READ_CACHE_MAX_ENTRY_BYTES
            || self.total.load(Ordering::Relaxed) + bytes > READ_CACHE_MAX_TOTAL_BYTES)
            && self.evict_lru(&mut set, key)
        {}
        if set.bytes + bytes > READ_CACHE_MAX_ENTRY_BYTES {
            self.remove(&mut set, key);
            return;
        }
        let fits = self
            .total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                (cur + bytes <= READ_CACHE_MAX_TOTAL_BYTES).then_some(cur + bytes)
            })
            .is_ok();
        if !fits {
            self.remove(&mut set, key);
            return;
        }
        set.bytes += bytes;
        if let Some(rec) = set.recs.get_mut(key) {
            rec.charged += bytes;
        }
    }
}

#[derive(Clone)]
struct CachedListEntry {
    /// The build that produced it: a later build only replaces it with a higher `seq`.
    seq: u64,
    at_ms: i64,
    /// The last rebuild saw panel SWR. Check its outcome before serving this copy again.
    revalidate: bool,
    used: u64,
    status: StatusCode,
    body: Arc<Value>,
    /// Wire variants by canonical `?fields=` list, dropped with the entry.
    variants: Arc<VariantTable>,
}

impl CachedListEntry {
    /// The wire variant for `requested` fields, shared by all readers of this entry.
    async fn variant(
        &self,
        requested: &[String],
        budget: ListBudget<'_>,
    ) -> Result<Arc<ListVariant>, WireError> {
        let table = &self.variants;
        let known = table.fields.get_or_init(|| list_item_fields(&self.body));
        let fields = canonical_fields(requested, known.as_ref());
        let key = fields.join(",");
        let slot = table.slot(&key, budget)?;
        let (table, body, registered) = (table.clone(), self.body.clone(), slot.clone());
        slot.get_or_build(budget, move || {
            #[cfg(test)]
            table.builds.fetch_add(1, Ordering::SeqCst);
            let mut variant = ListVariant::build(&body, &fields);
            let registration = VariantRegistration {
                table: Arc::downgrade(&table),
                slot: Arc::downgrade(&registered),
                key: Arc::from(key),
            };
            let overhead = size_of::<ListVariant>()
                + size_of::<VariantRec>()
                + size_of::<String>()
                + registration.key.len() * 2
                + variant.etag.capacity();
            registration.charge(variant.raw.len() + overhead);
            variant.registration = Some(registration);
            Arc::new(variant)
        })
        .await
    }
}

/// One registered build of a key.
struct InflightBuild {
    seq: u64,
    /// Registered by `refresh=1`: only such a build answers another `refresh=1`.
    forced: bool,
    fut: ListLoad,
}

/// Shared copies of the integration list reads (`createIntegrationReadCache`, int-read-cache-v2):
/// - younger than [`READ_CACHE_FRESH_MS`]: answered as is;
/// - younger than [`READ_CACHE_STALE_MS`]: answered as is, and one background rebuild started;
/// - older or missing: the caller waits for the rebuild, and concurrent callers share it.
///
/// There is at most one build per key at a time (foreground and background alike; `refresh=1`
/// replaces a build registered before it), so N pollers never fan out into N panel builds. A
/// build runs as its own task under [`READ_CACHE_BUILD_MS`]: a caller that gives up does not
/// cancel it for the others, and it unregisters itself on every exit (answer, deadline, panic).
///
/// Memory is bounded: [`READ_CACHE_MAX_ENTRIES`] lists (least recently used evicted, expired ones
/// swept on every read and insert), [`READ_CACHE_MAX_INFLIGHT`] active and as many queued, and the
/// variant caps of [`VariantTable`].
struct IntegrationReadCache {
    enabled: bool,
    generation: u64,
    entries: HashMap<String, CachedListEntry>,
    inflight: HashMap<String, InflightBuild>,
    // A write or refresh may remove a registration before its task finishes.
    permits: Arc<tokio::sync::Semaphore>,
    queue: Arc<tokio::sync::Semaphore>,
    next_seq: u64,
    clock: u64,
    retained_bytes: Arc<AtomicUsize>,
}

/// Count allocations, not just JSON text. Include Vec spare capacity, map slots, hash index
/// and a second copy of field names for the lazily populated projection index.
fn retained_json_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.capacity() + 16,
        Value::Array(a) => {
            a.capacity() * size_of::<Value>() + a.iter().map(retained_json_bytes).sum::<usize>()
        }
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| {
                2 * (size_of::<(String, Value)>() + k.capacity() + 32) + retained_json_bytes(v)
            })
            .sum(),
        _ => 0,
    }
}

impl IntegrationReadCache {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            generation: 0,
            entries: HashMap::new(),
            inflight: HashMap::new(),
            permits: Arc::new(tokio::sync::Semaphore::new(READ_CACHE_MAX_INFLIGHT)),
            queue: Arc::new(tokio::sync::Semaphore::new(READ_CACHE_MAX_INFLIGHT)),
            next_seq: 0,
            clock: 0,
            retained_bytes: Arc::default(),
        }
    }

    fn covers(&self, panel_path: &str) -> bool {
        self.enabled && CACHED_LIST_PATHS.contains(&panel_path)
    }

    /// A write: every list shows the change on its next read, and no build that started before
    /// the write can publish its (older) answer.
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
        self.inflight.clear();
    }

    /// Scoped write invalidation: clear only cached entries and inflight registrations belonging
    /// to `paths`, leaving unrelated list domains warm. Removing a key from `inflight` prevents
    /// any pre-write build for that key from committing (`commit()` requires matching `inflight`).
    fn clear_paths(&mut self, paths: &[&str]) {
        let matches = |key: &str| {
            paths.iter().any(|p| {
                key == *p || (key.starts_with(*p) && key.as_bytes().get(p.len()) == Some(&b'?'))
            })
        };
        self.entries.retain(|k, _| !matches(k));
        self.inflight.retain(|k, _| !matches(k));
    }

    fn sweep(&mut self, now: i64) {
        self.entries
            .retain(|_, e| now.saturating_sub(e.at_ms) < READ_CACHE_STALE_MS);
    }

    /// The servable copy of `key` (expired copies are swept first), marked recently used.
    fn lookup(&mut self, key: &str, now: i64) -> Option<CachedListEntry> {
        self.sweep(now);
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.used = clock;
        Some(entry.clone())
    }

    /// A finished build `seq` that started at `generation`: publish its answer only when it
    /// succeeded and still owns the registration, even if a newer answer was already evicted.
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        key: &str,
        seq: u64,
        generation: u64,
        at_ms: i64,
        status: StatusCode,
        body: Arc<Value>,
        bytes: usize,
    ) -> bool {
        if self.generation != generation
            || self.inflight.get(key).is_none_or(|b| b.seq != seq)
            || self.entries.get(key).is_some_and(|e| e.seq >= seq)
        {
            return false;
        }
        if !status.is_success() {
            if body["error"]["code"] == "snapshot_unavailable" {
                self.entries.remove(key);
            }
            return false;
        }
        self.sweep(at_ms);
        self.entries.remove(key);
        if bytes > READ_CACHE_MAX_ENTRY_BYTES {
            return false;
        }
        while self.entries.len() >= READ_CACHE_MAX_ENTRIES
            || self
                .retained_bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    (used + bytes <= READ_CACHE_MAX_TOTAL_BYTES).then_some(used + bytes)
                })
                .is_err()
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                return false;
            };
            self.entries.remove(&victim);
        }
        let mut variants = VariantTable::new(self.retained_bytes.clone());
        variants.set.get_mut().bytes = bytes;
        self.clock += 1;
        self.entries.insert(
            key.to_owned(),
            CachedListEntry {
                seq,
                at_ms,
                revalidate: false,
                used: self.clock,
                status,
                body,
                variants: Arc::new(variants),
            },
        );
        true
    }
}

/// Unregisters build `seq` of `key` when its task ends however it ends (answer, deadline, panic
/// unwind, runtime shutdown); a newer registration of the key is left alone.
struct BuildRegistration {
    cache: Arc<Mutex<IntegrationReadCache>>,
    key: String,
    seq: u64,
}

impl Drop for BuildRegistration {
    fn drop(&mut self) {
        let mut g = self.cache.lock();
        if g.inflight.get(&self.key).is_some_and(|b| b.seq == self.seq) {
            g.inflight.remove(&self.key);
        }
    }
}

struct DelegatedResponse {
    answer: (StatusCode, Value),
    panel_swr: bool,
}

#[cfg(test)]
fn rebuild_list(
    cache: &Arc<Mutex<IntegrationReadCache>>,
    key: &str,
    forced: bool,
    load: impl FnOnce() -> futures_util::future::BoxFuture<'static, (StatusCode, Value)>,
) -> Option<ListLoad> {
    schedule_list(cache, key, forced, false, || {
        let fut = load();
        Box::pin(async move {
            DelegatedResponse {
                answer: fut.await,
                panel_swr: false,
            }
        })
    })
}

/// `forced` (`refresh=1`) joins only a build that was itself forced, so it never answers from
/// a build registered before the refresh. Background work never queues behind a full panel.
fn schedule_list(
    cache: &Arc<Mutex<IntegrationReadCache>>,
    key: &str,
    forced: bool,
    foreground: bool,
    load: impl FnOnce() -> futures_util::future::BoxFuture<'static, DelegatedResponse>,
) -> Option<ListLoad> {
    use futures_util::FutureExt as _;
    let mut g = cache.lock();
    if let Some(b) = g.inflight.get(key)
        && (b.forced || !forced)
    {
        return Some(b.fut.clone());
    }
    // A build may have finished between the caller's lookup and admission.
    if foreground
        && !forced
        && let Some(entry) = g.entries.get(key)
        && !entry.revalidate
        && now_ms().saturating_sub(entry.at_ms) < READ_CACHE_FRESH_MS
    {
        return Some(
            futures_util::future::ready((entry.status, entry.body.clone()))
                .boxed()
                .shared(),
        );
    }
    enum Admission {
        Active(tokio::sync::OwnedSemaphorePermit),
        Queued(tokio::sync::OwnedSemaphorePermit),
    }
    let permits = g.permits.clone();
    let admission = match permits.clone().try_acquire_owned() {
        Ok(permit) => Admission::Active(permit),
        Err(_) if foreground => Admission::Queued(g.queue.clone().try_acquire_owned().ok()?),
        Err(_) => return None,
    };
    g.next_seq = g.next_seq.wrapping_add(1);
    let (seq, generation) = (g.next_seq, g.generation);
    let fut = load();
    let (c, k) = (Arc::clone(cache), key.to_owned());
    // Registered below before this lock is released, so the guard always finds its own entry.
    let task = tokio::spawn(async move {
        let _registration = BuildRegistration {
            cache: Arc::clone(&c),
            key: k.clone(),
            seq,
        };
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(READ_CACHE_BUILD_MS);
        let permit = match admission {
            Admission::Active(permit) => permit,
            Admission::Queued(queued) => {
                let wait = std::time::Duration::from_millis(READ_CACHE_WAIT_MS);
                let Ok(Ok(permit)) = tokio::time::timeout(wait, permits.acquire_owned()).await
                else {
                    return (StatusCode::GATEWAY_TIMEOUT, Arc::new(list_timeout_body()));
                };
                drop(queued);
                permit
            }
        };
        vm2_panel::swr::admitted_build(permit, async move {
            match tokio::time::timeout_at(deadline, fut).await {
                Ok(DelegatedResponse {
                    answer: (status, body),
                    panel_swr,
                }) => {
                    // SWR is valid for this read only. Giving it a new integration TTL would
                    // hide a failed background refresh and extend the panel's usable window.
                    if panel_swr {
                        let mut cache = c.lock();
                        if cache.inflight.get(&k).is_some_and(|build| build.seq == seq)
                            && let Some(entry) = cache.entries.get_mut(&k)
                        {
                            entry.revalidate = true;
                        }
                        return (status, Arc::new(body));
                    }
                    let bytes = size_of::<CachedListEntry>()
                        + size_of::<Value>()
                        + k.len()
                        + retained_json_bytes(&body);
                    let body = Arc::new(body);
                    c.lock().commit(
                        &k,
                        seq,
                        generation,
                        now_ms(),
                        status,
                        Arc::clone(&body),
                        bytes,
                    );
                    (status, body)
                }
                Err(_) => (StatusCode::GATEWAY_TIMEOUT, Arc::new(list_timeout_body())),
            }
        })
        .await
    });
    let shared = async move {
        task.await.unwrap_or_else(|_| {
            (
                StatusCode::BAD_GATEWAY,
                Arc::new(json!({ "ok": false, "error": { "code": "request_failed", "message": "Request failed" } })),
            )
        })
    }
    .boxed()
    .shared();
    g.inflight.insert(
        key.to_owned(),
        InflightBuild {
            seq,
            forced,
            fut: shared.clone(),
        },
    );
    Some(shared)
}

fn list_timeout_body() -> Value {
    json!({ "ok": false, "error": { "code": "upstream_timeout", "message": "列表仍在生成，请稍后重试" } })
}

fn cache_key_for(panel_path: &str, query: Option<&str>) -> String {
    let Some(q) = query.filter(|s| !s.is_empty()) else {
        return panel_path.to_owned();
    };
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(q.as_bytes())
        .filter(|(k, _)| k != "refresh" && k != "fields")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        return panel_path.to_owned();
    }
    // Stable sort by key ONLY so duplicate parameter value order (`?a=2&a=1` vs `?a=1&a=2`) is preserved.
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(&k, &v);
    }
    format!("{panel_path}?{}", ser.finish())
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn integration_fields_param(query: Option<&str>) -> Vec<String> {
    let Some(raw) = query_param(query, "fields") else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for piece in raw.split(',') {
        let f = piece.trim();
        if !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            set.insert(f.to_owned());
        }
    }
    if set.is_empty() {
        return Vec::new();
    }
    set.insert("id".to_owned());
    set.into_iter().collect()
}

fn project_list_fields(body: &Value, fields: &[String]) -> Value {
    if fields.is_empty() {
        return body.clone();
    }
    let Some(root_obj) = body.as_object() else {
        return body.clone();
    };
    let Some(data_obj) = root_obj.get("data").and_then(Value::as_object) else {
        return body.clone();
    };
    let mut data = Map::new();
    for (key, value) in data_obj {
        let Some(items) = value
            .as_array()
            .filter(|_| LIST_ARRAYS.contains(&key.as_str()))
        else {
            data.insert(key.clone(), value.clone());
            continue;
        };
        let projected: Vec<Value> = items
            .iter()
            .map(|it| {
                if let Some(m) = it.as_object() {
                    let mut out = Map::new();
                    for f in fields {
                        if let Some(v) = m.get(f) {
                            out.insert(f.clone(), v.clone());
                        }
                    }
                    Value::Object(out)
                } else {
                    it.clone()
                }
            })
            .collect();
        data.insert(key.clone(), Value::Array(projected));
    }
    let mut out = Map::new();
    for (key, value) in root_obj {
        if key == "data" {
            out.insert(key.clone(), Value::Object(std::mem::take(&mut data)));
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

fn etag_matches(header_val: Option<&str>, etag: &str) -> bool {
    let Some(raw) = header_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let bare = etag.strip_prefix("W/").unwrap_or(etag);
    raw.split(',').any(|t| {
        let x = t.trim();
        x == "*" || x.strip_prefix("W/").unwrap_or(x) == bare
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_delegated_on(
    panel_router: Router,
    afo: &AfoBackendModeStore,
    method: &HttpMethod,
    panel_path: &str,
    query: Option<&str>,
    host_header: Option<&str>,
    if_match: Option<&HeaderValue>,
    token_id: &str,
    permissions: IntegrationPermissions,
    body_bytes: Bytes,
    projector: Option<ResponseProjector>,
    unwrap_item: bool,
) -> DelegatedResponse {
    let target_uri = match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{panel_path}?{q}"),
        None => panel_path.to_owned(),
    };
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(&target_uri)
        .header(header::ACCEPT, "application/json")
        .header("x-no-compression", "1");
    if let Some(h) = host_header.filter(|s| !s.is_empty()) {
        builder = builder.header(header::HOST, h);
    }
    if let Some(version) = if_match {
        builder = builder.header(header::IF_MATCH, version);
    }
    if !body_bytes.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let Ok(mut delegated_req) = builder.body(Body::from(body_bytes)) else {
        return DelegatedResponse {
            answer: (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": { "code": "request_failed", "message": "failed to build delegated request" } }),
            ),
            panel_swr: false,
        };
    };
    delegated_req.extensions_mut().insert(IntegrationDelegated);
    let read_keys = permissions.read_keys && panel_path.starts_with("/api/panel/pools");
    delegated_req.extensions_mut().insert(permissions);
    delegated_req
        .extensions_mut()
        .insert(IntegrationTokenId(token_id.to_owned()));

    let resp = match panel_router.oneshot(delegated_req).await {
        Ok(r) => r,
        Err(infallible) => match infallible {},
    };
    let status = resp.status();
    let snapshot = resp
        .headers()
        .get("x-snapshot-cache")
        .and_then(|v| v.to_str().ok());
    let stale = snapshot.is_some_and(|s| s.starts_with("stale"));
    let plain_stale = snapshot == Some("stale");
    let raw_bytes = match resp.into_body().collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => Bytes::new(),
    };
    let mut payload: Value = serde_json::from_slice(&raw_bytes).unwrap_or_else(|_| {
        if status.is_success() && *method != HttpMethod::GET { json!({}) } else {
            json!({ "ok": false, "error": { "code": "request_failed", "message": "Request failed" } })
        }
    });
    let mut panel_swr = false;
    if *method == HttpMethod::GET && status.is_success() {
        let inventory = matches!(panel_path, "/api/panel/vms" | "/api/panel/gemini");
        let data = payload.get("data").unwrap_or(&payload);
        // Same-token replay always requests refresh=1. Only ordinary inventory reads can
        // use a bounded SWR snapshot, never stale-error or other degraded responses.
        panel_swr = plain_stale
            && if_match.is_none()
            && query_param(query, "refresh").as_deref() != Some("1")
            && match panel_path {
                "/api/panel/vms" => data["items"].is_array(),
                "/api/panel/gemini" => data["environments"].is_array(),
                _ => false,
            };
        let degraded = (stale && !panel_swr)
            || payload["ok"] == false
            || data["stale"] == true
            || (inventory && (data["available"] == false || !data["host_error"].is_null()));
        if degraded {
            return DelegatedResponse {
                answer: (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"ok":false,"error":{"code":"snapshot_unavailable","message":"A fresh snapshot is unavailable"}}),
                ),
                panel_swr: false,
            };
        }
    }
    redact_integration(
        &mut payload,
        read_keys,
        panel_path.starts_with("/api/panel/proxies"),
        false,
    );
    let (status, mut envelope) = normalize_envelope(status, payload, projector, unwrap_item, afo);
    if panel_path == "/api/panel/cluster/nodes" && status.is_success() {
        envelope["data"] = placement_nodes(&envelope["data"]);
    }
    DelegatedResponse {
        answer: (status, envelope),
        panel_swr,
    }
}

// ---------------------------------------------------------------------------
// IntegrationRuntime

/// Self-contained native Rust `/api/integration/v1/*` dispatcher mounted inside
/// `ControlPlaneRuntime`.
pub struct IntegrationRuntime {
    pub(crate) extension: Option<Arc<dyn IntegrationExt>>,
    store: Vm2Store,
    afo: Arc<AfoBackendModeStore>,
    panel_router: Router,
    public_base_url: Option<String>,
    env: PanelEnv,
    last_touch_ms: Mutex<HashMap<String, i64>>,
    read_cache: Arc<Mutex<IntegrationReadCache>>,
    item_read_permits: Arc<tokio::sync::Semaphore>,
}

impl IntegrationRuntime {
    pub fn new(
        store: Vm2Store,
        afo: Arc<AfoBackendModeStore>,
        panel_router: Router,
        public_base_url: Option<String>,
    ) -> Self {
        let env = PanelEnv::from_process();
        let cache_enabled = env
            .get("KIN_INTEGRATION_READ_CACHE")
            .map(str::trim)
            .is_none_or(|v| v != "0");
        Self {
            extension: None,
            store,
            afo,
            panel_router,
            public_base_url,
            env,
            last_touch_ms: Mutex::new(HashMap::new()),
            read_cache: Arc::new(Mutex::new(IntegrationReadCache::new(cache_enabled))),
            item_read_permits: Arc::new(tokio::sync::Semaphore::new(ITEM_READ_MAX_INFLIGHT)),
        }
    }

    /// Invalidate the shared integration list read cache (called on panel and integration writes).
    pub fn invalidate_read_cache(&self) {
        self.read_cache.lock().clear();
    }

    /// Scoped cache invalidation for an integration write to `panel_path` so mutations in one
    /// resource domain do not needlessly evict unrelated heavy list caches.
    pub fn invalidate_read_cache_for(&self, panel_path: &str) {
        if panel_path.starts_with("/api/panel/proxies") {
            if panel_path.ends_with("/bind") || panel_path.ends_with("/unbind") {
                self.read_cache.lock().clear_paths(&[
                    "/api/panel/proxies",
                    "/api/panel/vms",
                    "/api/panel/gemini",
                ]);
            } else {
                self.read_cache.lock().clear_paths(&["/api/panel/proxies"]);
            }
        } else if panel_path.starts_with("/api/panel/gemini") {
            self.read_cache.lock().clear_paths(&[
                "/api/panel/gemini",
                "/api/panel/dashboard",
                "/api/panel/proxies",
            ]);
        } else if panel_path.starts_with("/api/panel/vms") {
            if panel_path.ends_with("/allocate-proxy") {
                self.read_cache.lock().clear_paths(&[
                    "/api/panel/vms",
                    "/api/panel/dashboard",
                    "/api/panel/proxies",
                ]);
            } else {
                self.read_cache
                    .lock()
                    .clear_paths(&["/api/panel/vms", "/api/panel/dashboard"]);
            }
        } else {
            self.read_cache.lock().clear();
        }
    }

    /// Cheap handle allowing [`MutationObserver`] to clear the integration read cache on panel writes.
    pub fn read_cache_invalidator(&self) -> Arc<dyn Fn() + Send + Sync> {
        let cache = Arc::clone(&self.read_cache);
        Arc::new(move || cache.lock().clear())
    }

    async fn read_effective_config(&self) -> EffectiveConfig {
        let stored = self
            .store
            .settings()
            .get(INTEGRATION_CONFIG_KEY)
            .await
            .ok()
            .flatten();
        let stored_obj = stored.as_ref().and_then(Value::as_object);

        let base_enabled = stored_obj
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let base_allow_remote = stored_obj
            .and_then(|o| o.get("allow_remote"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut allowed_ips: Vec<String> = stored_obj
            .and_then(|o| o.get("allowed_ips"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(normalize_remote_ip)
                    .filter(|ip| !ip.is_empty() && is_ip(ip))
                    .collect()
            })
            .unwrap_or_default();
        let mut custom_auth_header = stored_obj
            .and_then(|o| o.get("custom_auth_header"))
            .and_then(Value::as_str)
            .and_then(normalize_custom_auth_header);

        let enabled = env_bool(self.env.get("VM2API_INTEGRATION_ENABLED")).unwrap_or(base_enabled);
        let allow_remote =
            env_bool(self.env.get("VM2API_INTEGRATION_ALLOW_REMOTE")).unwrap_or(base_allow_remote);
        if let Some(raw_ips) = self
            .env
            .get("VM2API_INTEGRATION_ALLOWED_IPS")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            allowed_ips = parse_allowed_ip_list(raw_ips);
        }
        if let Some(raw_hdr) = self
            .env
            .get("VM2API_INTEGRATION_AUTH_HEADER")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(h) = normalize_custom_auth_header(raw_hdr) {
                custom_auth_header = Some(h);
            }
        }

        EffectiveConfig {
            enabled,
            allow_remote,
            allowed_ips,
            custom_auth_header,
        }
    }

    async fn read_db_tokens(&self) -> Vec<Value> {
        match self.store.settings().get(INTEGRATION_TOKENS_KEY).await {
            Ok(Some(Value::Array(items))) => items,
            _ => Vec::new(),
        }
    }

    async fn authenticate(
        &self,
        headers: &HeaderMap,
        remote_ip: &str,
    ) -> Result<(EffectiveConfig, AuthenticatedToken), (StatusCode, &'static str, &'static str)>
    {
        let cfg = self.read_effective_config().await;
        if !cfg.enabled {
            return Err((
                StatusCode::NOT_FOUND,
                "integration_disabled",
                "Integration API is disabled",
            ));
        }

        let norm_ip = normalize_remote_ip(remote_ip);
        if !is_loopback(&norm_ip) {
            if !cfg.allow_remote {
                return Err((
                    StatusCode::FORBIDDEN,
                    "loopback_only",
                    "Integration API only accepts loopback connections unless allow_remote is enabled",
                ));
            }
            if !cfg.allowed_ips.is_empty() && !cfg.allowed_ips.iter().any(|ip| ip == &norm_ip) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "ip_not_allowed",
                    "Caller IP is not in the integration API allowlist",
                ));
            }
        }

        let env_rec = read_env_token(&self.env);
        let records = self.read_db_tokens().await;
        let now = now_ms();
        let has_active_db = records.iter().any(|rec| {
            if rec.get("enabled") == Some(&Value::Bool(false)) {
                return false;
            }
            if let Some(exp) = rec.get("expires_at").and_then(Value::as_str) {
                if vm2_core::jscompat_local::time::date_parse(exp)
                    .is_some_and(|ms| ms.is_finite() && (ms as i64) <= now)
                {
                    return false;
                }
            }
            rec.is_object()
        });
        if env_rec.is_none() && !has_active_db {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "integration_unconfigured",
                "No active integration token configured",
            ));
        }

        let presented = extract_integration_token(headers, cfg.custom_auth_header.as_deref());
        if presented.is_empty() {
            return Err((
                StatusCode::UNAUTHORIZED,
                "missing_integration_token",
                "Missing integration token",
            ));
        }

        if let Some(er) = env_rec {
            if constant_time_token_eq(&presented, &er.raw) {
                return Ok((
                    cfg,
                    AuthenticatedToken {
                        id: "itok_env_default".to_owned(),
                        name: "env-token".to_owned(),
                        scopes: er.scopes,
                    },
                ));
            }
        }

        let secret = hash_secret(&self.env);
        let presented_hash = hmac_hex(&secret, &presented);
        let matched_idx = records.iter().position(|r| {
            r.get("token_hash")
                .and_then(Value::as_str)
                .is_some_and(|h| constant_time_token_eq(&presented_hash, h))
        });
        let Some(idx) = matched_idx else {
            return Err((
                StatusCode::UNAUTHORIZED,
                "invalid_integration_token",
                "Invalid integration token",
            ));
        };

        let matched = &records[idx];
        if matched.get("enabled") == Some(&Value::Bool(false)) {
            return Err((
                StatusCode::FORBIDDEN,
                "integration_token_disabled",
                "Integration token is disabled",
            ));
        }
        if let Some(exp) = matched.get("expires_at").and_then(Value::as_str) {
            if vm2_core::jscompat_local::time::date_parse(exp)
                .is_some_and(|ms| ms.is_finite() && (ms as i64) <= now)
            {
                return Err((
                    StatusCode::FORBIDDEN,
                    "integration_token_expired",
                    "Integration token has expired",
                ));
            }
        }

        let token_id = matched
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let token_name = matched
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let token_scopes: Vec<String> = matched
            .get("scopes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        // Rate-limited `last_used_at` touch (60s window).
        let should_touch = {
            let mut touches = self.last_touch_ms.lock();
            let prev = touches.get(&token_id).copied().unwrap_or(0);
            if now.saturating_sub(prev) >= LAST_USED_TOUCH_INTERVAL_MS {
                touches.insert(token_id.clone(), now);
                true
            } else {
                false
            }
        };
        if should_touch && let Ok(index) = i32::try_from(idx) {
            let store = self.store.clone();
            let timestamp = vm2_store::jscompat_local::iso_from_ms(now);
            tokio::spawn(async move {
                if store
                    .settings()
                    .touch_integration_token(
                        INTEGRATION_TOKENS_KEY,
                        index,
                        &presented_hash,
                        &timestamp,
                    )
                    .await
                    .is_err()
                {
                    tracing::warn!("failed to update integration token usage timestamp");
                }
            });
        }

        let _ = INTEGRATION_TOKEN_PREFIX;
        Ok((
            cfg,
            AuthenticatedToken {
                id: token_id,
                name: token_name,
                scopes: token_scopes,
            },
        ))
    }

    /// The stored key a guarded PATCH would change, as the JSON row the panel handlers see.
    /// The `:id` segment is decoded the way the panel router decodes its `Path`.
    async fn load_existing_api_key(&self, raw_id: &str) -> Result<Option<Value>, ()> {
        let id = vm2_panel::jscompat_local::decode_uri_component(raw_id)
            .unwrap_or_else(|| raw_id.to_owned());
        Ok(self
            .store
            .api_keys()
            .panel_keys(Some(&id))
            .await
            .map_err(|_| ())?
            .pop()
            .map(|(rec, pools)| key_scope_record(&rec, &pools)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_delegated(
        &self,
        method: &HttpMethod,
        panel_path: &str,
        query: Option<&str>,
        host_header: Option<&str>,
        if_match: Option<&HeaderValue>,
        token_id: &str,
        permissions: IntegrationPermissions,
        body_bytes: Bytes,
        projector: Option<ResponseProjector>,
        unwrap_item: bool,
    ) -> (StatusCode, Value) {
        use futures_util::FutureExt as _;
        let delegated = run_delegated_on(
            self.panel_router.clone(),
            &self.afo,
            method,
            panel_path,
            query,
            host_header,
            if_match,
            token_id,
            permissions,
            body_bytes,
            projector,
            unwrap_item,
        )
        .map(|response| response.answer);
        if *method != HttpMethod::GET {
            return delegated.await;
        }
        // Owner-specific lists and replay reads on cached list paths share list-build admission.
        // Lightweight single-item GETs use their own bounded-wait pool so heavy list builds
        // cannot starve point reads into immediate 503 `list_busy`.
        let permit = if CACHED_LIST_PATHS.contains(&panel_path) {
            let permits = self.read_cache.lock().permits.clone();
            match permits.try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"ok":false,"error":{"code":"list_busy","message":"List builder is busy"}}),
                    );
                }
            }
        } else {
            match tokio::time::timeout(
                std::time::Duration::from_millis(ITEM_READ_WAIT_MS),
                self.item_read_permits.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                _ => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"ok":false,"error":{"code":"list_busy","message":"List builder is busy"}}),
                    );
                }
            }
        };
        tokio::time::timeout(
            std::time::Duration::from_millis(READ_CACHE_BUILD_MS),
            vm2_panel::swr::admitted_build(permit, delegated),
        )
        .await
        .unwrap_or_else(|_| (StatusCode::GATEWAY_TIMEOUT, list_timeout_body()))
    }

    // A list row includes derived defaults, masked credentials and live counters. Replaying it
    // through a PATCH handler can reset policy or replace credentials. Compare the writable
    // projection with a fresh, authorized read only for full rows carrying their own id.
    async fn unchanged_row(
        &self,
        token: &AuthenticatedToken,
        path: &str,
        body: &Value,
        host: Option<&str>,
        if_match: Option<&HeaderValue>,
        extra: &[&str],
    ) -> Option<(StatusCode, Value)> {
        let id = body.get("id")?.as_str()?;
        let (collection, raw_id) = path.rsplit_once('/')?;
        if vm2_panel::jscompat_local::decode_uri_component(raw_id).as_deref() != Some(id) {
            return None;
        }
        let (scope, panel, projector, writable) = match collection {
            "/api/panel/api-keys" => (
                "keys:read",
                collection,
                Some(ResponseProjector::ApiKeyList),
                API_KEY_WRITE_ALLOWED,
            ),
            "/api/panel/api-endpoints" => (
                "endpoints:read",
                collection,
                Some(ResponseProjector::EndpointList),
                API_ENDPOINT_WRITE_ALLOWED,
            ),
            "/api/panel/vms" => ("vms:read", collection, None, VM_PATCH_ALLOWED),
            "/api/panel/gemini/environments" => {
                ("vms:read", "/api/panel/gemini", None, GEMINI_PATCH_ALLOWED)
            }
            _ => return None,
        };
        if !token.has_scope(scope) || body.get("custom_key").is_some() {
            return None;
        }
        let (status, data) = self
            .run_delegated(
                &HttpMethod::GET,
                panel,
                Some("refresh=1"),
                host,
                None,
                &token.id,
                token.permissions(),
                Bytes::new(),
                projector,
                false,
            )
            .await;
        if !status.is_success() {
            // Replay refreshes bypass commit(). A failed source invalidates every query
            // variant and supersedes builds already in flight. Local overload read no data.
            if status == StatusCode::SERVICE_UNAVAILABLE
                && data["error"]["code"] != "list_busy"
                && CACHED_LIST_PATHS.contains(&panel)
            {
                self.invalidate_read_cache();
            }
            return Some((status, data));
        }
        let Some(row) = LIST_ARRAYS
            .iter()
            .filter_map(|key| data["data"][*key].as_array())
            .flatten()
            .find(|row| row["id"] == id)
        else {
            return Some((
                StatusCode::NOT_FOUND,
                json!({"ok":false,"error":{"code":"not_found","message":"Resource missing from current snapshot"}}),
            ));
        };
        if body.get("key") != row.get("key")
            || writable
                .iter()
                .chain(extra)
                .any(|k| body.get(*k) != row.get(*k))
            || (collection == "/api/panel/gemini/environments"
                && body.get("computer_profile") != row.get("computer_profile"))
            || (collection == "/api/panel/api-keys" && body.get("note") != row.get("note"))
        {
            return None;
        }
        if collection == "/api/panel/api-keys" && row["key_mode"] == "image_only" {
            if body.get("image_config_version") != row.get("image_config_version") {
                return Some((
                    StatusCode::CONFLICT,
                    json!({"ok":false,"error":{"code":"image_config_conflict"}}),
                ));
            }
            return Some(
                self.run_delegated(
                    &HttpMethod::PATCH,
                    path,
                    None,
                    host,
                    if_match,
                    &token.id,
                    token.permissions(),
                    Bytes::from_static(b"{}"),
                    None,
                    true,
                )
                .await,
            );
        }
        Some((StatusCode::OK, json!({"ok":true, "data":row})))
    }

    /// Dispatch an `/api/integration/*` request end-to-end.
    pub async fn dispatch(&self, req: Request<Body>) -> Response {
        let budget = ListBudget::new(&WIRE_POOL);
        let route = match_route(req.method(), req.uri().path(), self.extension.as_deref());
        if req.method() == HttpMethod::GET
            && matches!(&route, Some(MatchedRoute::Delegate {panel_path, ..}) if CACHED_LIST_PATHS.contains(&panel_path.as_str()))
        {
            let headers = req.headers().clone();
            return timeout_at(budget.deadline, self.dispatch_inner(req, route, budget))
                .await
                .unwrap_or_else(|_| self.wire_error(WireError::Timeout, &headers));
        }
        self.dispatch_inner(req, route, budget).await
    }

    async fn dispatch_inner(
        &self,
        req: Request<Body>,
        route: Option<MatchedRoute>,
        budget: ListBudget<'_>,
    ) -> Response {
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query = req.uri().query().map(str::to_owned);
        let req_headers = req.headers().clone();
        let host_header = req_headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let remote_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip().to_string())
            .unwrap_or_else(|| "127.0.0.1".to_owned());

        // Drain body upfront if non-GET (prevents TCP RST on early auth/scope/404 rejects).
        let raw_body_bytes = if method == HttpMethod::GET || method == HttpMethod::HEAD {
            drop(req);
            Bytes::new()
        } else {
            match axum::body::to_bytes(req.into_body(), MAX_JSON_BODY).await {
                Ok(b) => b,
                Err(_) => {
                    return err_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "body_too_large",
                        "Request body exceeds limit",
                        None,
                        &req_headers,
                        self.public_base_url.as_deref(),
                    );
                }
            }
        };

        // 1. Network boundary + Integration token auth
        let (cfg, token) = match self.authenticate(&req_headers, &remote_ip).await {
            Ok(v) => v,
            Err((status, code, msg)) => {
                return err_response(
                    status,
                    code,
                    msg,
                    None,
                    &req_headers,
                    self.public_base_url.as_deref(),
                );
            }
        };

        // 2. Strict allowlist matching
        let Some(route) = route else {
            return err_response(
                StatusCode::NOT_FOUND,
                "not_found",
                &format!("integration endpoint not found: {method} {path}"),
                None,
                &req_headers,
                self.public_base_url.as_deref(),
            );
        };

        match route {
            MatchedRoute::Ping => {
                let mut data = Map::new();
                data.insert("service".into(), json!("vm2api"));
                data.insert("api_version".into(), json!("v1"));
                if let Some(bm) = self.afo.get_view().as_object() {
                    for (k, v) in bm {
                        data.insert(k.clone(), v.clone());
                    }
                }
                data.insert(
                    "token".into(),
                    json!({
                        "id": token.id,
                        "name": token.name,
                        "scopes": token.scopes,
                    }),
                );
                data.insert("available_scopes".into(), json!(INTEGRATION_SCOPES));
                data.insert("policy".into(), json!({ "allow_remote": cfg.allow_remote }));
                json_response(
                    StatusCode::OK,
                    &json!({ "ok": true, "data": Value::Object(data) }),
                    &req_headers,
                    self.public_base_url.as_deref(),
                )
            }
            MatchedRoute::DelegateAnyScope {
                any_of_scopes,
                panel_path,
            } => {
                if !any_of_scopes.iter().any(|scope| token.has_scope(scope)) {
                    let mut extra = Map::new();
                    extra.insert("required_any_scope".into(), json!(any_of_scopes));
                    return err_response(
                        StatusCode::FORBIDDEN,
                        "scope_denied",
                        &format!(
                            "Integration token lacks any required scope ({})",
                            any_of_scopes.join(" | ")
                        ),
                        Some(extra),
                        &req_headers,
                        self.public_base_url.as_deref(),
                    );
                }
                let (status, body) = self
                    .run_delegated(
                        &method,
                        &panel_path,
                        query.as_deref(),
                        host_header.as_deref(),
                        req_headers.get(header::IF_MATCH),
                        &token.id,
                        token.permissions(),
                        Bytes::new(),
                        None,
                        false,
                    )
                    .await;
                json_response(status, &body, &req_headers, self.public_base_url.as_deref())
            }
            MatchedRoute::Delegate {
                scopes,
                panel_path,
                require_proxy_write_when_inline,
                unwrap_item,
                sanitizer,
                projector,
            } => {
                // 3. Scope check
                for &scope in scopes {
                    if !token.has_scope(scope) {
                        let mut extra = Map::new();
                        extra.insert("required_scope".into(), json!(scope));
                        return err_response(
                            StatusCode::FORBIDDEN,
                            "scope_denied",
                            &format!("Integration token lacks required scope '{scope}'"),
                            Some(extra),
                            &req_headers,
                            self.public_base_url.as_deref(),
                        );
                    }
                }

                // 4. Shared read cache for heavy list GETs (`/vms`, `/gemini/environments`, `/overview`, `/dashboard`).
                // Keep caller-specific requests (explicit `owner_user_id` or `x-owner-id`) out of the shared cache.
                let is_caller_scoped = query_param(query.as_deref(), "owner_user_id").is_some()
                    || req_headers.contains_key("x-owner-id");
                if method == HttpMethod::GET
                    && !is_caller_scoped
                    && !req_headers.contains_key(header::IF_MATCH)
                    && self.read_cache.lock().covers(&panel_path)
                {
                    return self
                        .serve_cached_list(
                            &panel_path,
                            query.as_deref(),
                            host_header.as_deref(),
                            &token.id,
                            projector,
                            unwrap_item,
                            &req_headers,
                            budget,
                        )
                        .await;
                }
                let mut permissions = token.permissions();
                if method == HttpMethod::DELETE
                    && panel_path.starts_with("/api/panel/pools/")
                    && !permissions.manage_all_keys
                {
                    let body = match parse_write_body(&raw_body_bytes) {
                        Ok(body) => body,
                        Err(message) => {
                            return err_response(
                                StatusCode::BAD_REQUEST,
                                "invalid_json",
                                &message,
                                None,
                                &req_headers,
                                self.public_base_url.as_deref(),
                            );
                        }
                    };
                    if ["force", "migrate_to_pool_id"].iter().any(|k| {
                        body.get(*k).is_some() || query_param(query.as_deref(), k).is_some()
                    }) {
                        return err_response(
                            StatusCode::FORBIDDEN,
                            "scope_denied",
                            "Changing pool bindings requires keys:write and keys:global",
                            None,
                            &req_headers,
                            self.public_base_url.as_deref(),
                        );
                    }
                }

                // 5. Optional write-boundary body parsing, inline-proxy scope check, and field filtering
                let forwarded_body = if sanitizer.is_some() || require_proxy_write_when_inline {
                    let parsed = match parse_write_body(&raw_body_bytes) {
                        Ok(v) => v,
                        Err(message) => {
                            return err_response(
                                StatusCode::BAD_REQUEST,
                                "invalid_json",
                                &message,
                                None,
                                &req_headers,
                                self.public_base_url.as_deref(),
                            );
                        }
                    };
                    if require_proxy_write_when_inline
                        && package_body_has_inline_proxy(&parsed)
                        && !token.has_scope("proxies:write")
                    {
                        let mut extra = Map::new();
                        extra.insert("required_scope".into(), json!("proxies:write"));
                        return err_response(
                            StatusCode::FORBIDDEN,
                            "scope_denied",
                            "Integration token lacks required scope 'proxies:write'",
                            Some(extra),
                            &req_headers,
                            self.public_base_url.as_deref(),
                        );
                    }
                    let extra = self
                        .extension
                        .as_ref()
                        .zip(sanitizer.as_ref())
                        .map_or(&[][..], |(e, kind)| e.extra_allowed(kind));
                    if method == HttpMethod::PATCH
                        && let Some((status, unchanged)) = self
                            .unchanged_row(
                                &token,
                                &panel_path,
                                &parsed,
                                host_header.as_deref(),
                                req_headers.get(header::IF_MATCH),
                                extra,
                            )
                            .await
                    {
                        return json_response(
                            status,
                            &unchanged,
                            &req_headers,
                            self.public_base_url.as_deref(),
                        );
                    }
                    let next_val = match sanitizer {
                        None => parsed,
                        Some(BodySanitizer::VmCreate) => {
                            let mut picked = pick_allowed(&parsed, VM_CREATE_ALLOWED, extra);
                            if let Some(obj) = picked.as_object_mut() {
                                if let Some(coerced) = obj
                                    .get("computer_os")
                                    .and_then(Value::as_str)
                                    .and_then(|s| {
                                        vm2_slot::machine_spec::coerce_legacy_computer_os(Some(s))
                                    })
                                {
                                    obj.insert("computer_os".into(), Value::String(coerced.into()));
                                }
                            }
                            picked
                        }
                        Some(BodySanitizer::VmPatch) => {
                            pick_allowed(&parsed, VM_PATCH_ALLOWED, extra)
                        }
                        Some(BodySanitizer::SupplierPatch) => {
                            pick_allowed(&parsed, SUPPLIER_PATCH_ALLOWED, extra)
                        }
                        Some(BodySanitizer::GeminiPatch) => {
                            if parsed.get("computer_profile").is_some() {
                                return err_response(
                                    StatusCode::BAD_REQUEST,
                                    "unsupported_field",
                                    "computer_profile is not writable",
                                    None,
                                    &req_headers,
                                    self.public_base_url.as_deref(),
                                );
                            }
                            pick_allowed(&parsed, GEMINI_PATCH_ALLOWED, extra)
                        }
                        Some(BodySanitizer::ApiEndpointWrite) => {
                            pick_allowed(&parsed, API_ENDPOINT_WRITE_ALLOWED, extra)
                        }
                        Some(BodySanitizer::ApiKeyCreate) => match sanitize_key(
                            &parsed,
                            true,
                            token.has_scope("keys:global"),
                            None,
                            self.extension.as_deref(),
                            extra,
                        ) {
                            Ok(v) => {
                                if !permissions.manage_all_keys {
                                    permissions.key_scope_guard = Some(scope_guard(None));
                                }
                                v
                            }
                            Err(e) => {
                                return err_response(
                                    e.status,
                                    e.code,
                                    e.message,
                                    None,
                                    &req_headers,
                                    self.public_base_url.as_deref(),
                                );
                            }
                        },
                        Some(BodySanitizer::ApiKeyPatch(key_id)) => {
                            // A PATCH by a token without keys:global is judged against the stored key it would change.
                            let allow_global = token.has_scope("keys:global");
                            let existing = if allow_global {
                                None
                            } else {
                                match self.load_existing_api_key(&key_id).await {
                                    Ok(Some(rec)) => Some(rec),
                                    Ok(None) => {
                                        // Same answer the delegated panel PATCH gives for an unknown key.
                                        return json_response(
                                            StatusCode::NOT_FOUND,
                                            &json!({ "ok": false, "error": { "message": "api key not found" } }),
                                            &req_headers,
                                            self.public_base_url.as_deref(),
                                        );
                                    }
                                    Err(()) => {
                                        return err_response(
                                            StatusCode::INTERNAL_SERVER_ERROR,
                                            "request_failed",
                                            "Request failed",
                                            None,
                                            &req_headers,
                                            self.public_base_url.as_deref(),
                                        );
                                    }
                                }
                            };
                            match sanitize_key(
                                &parsed,
                                false,
                                allow_global,
                                existing.as_ref(),
                                self.extension.as_deref(),
                                extra,
                            ) {
                                Ok(v) => {
                                    if !allow_global {
                                        permissions.key_scope_guard = Some(scope_guard(existing));
                                    }
                                    v
                                }
                                Err(e) => {
                                    return err_response(
                                        e.status,
                                        e.code,
                                        e.message,
                                        None,
                                        &req_headers,
                                        self.public_base_url.as_deref(),
                                    );
                                }
                            }
                        }
                    };
                    Bytes::from(serde_json::to_vec(&next_val).unwrap_or_default())
                } else {
                    raw_body_bytes
                };

                // 6. Execute in-process delegation to `vm2-panel` router
                let (status, body) = self
                    .run_delegated(
                        &method,
                        &panel_path,
                        query.as_deref(),
                        host_header.as_deref(),
                        req_headers.get(header::IF_MATCH),
                        &token.id,
                        permissions,
                        forwarded_body,
                        projector,
                        unwrap_item,
                    )
                    .await;

                if method != HttpMethod::GET {
                    self.invalidate_read_cache_for(&panel_path);
                }

                // P2-3: Uncached owner-scoped GETs on covered list routes MUST still share the
                // exact `?fields=...` projection, weak ETag, `If-None-Match` (304), and gzip/br
                // renderer used by cached list GETs.
                if method == HttpMethod::GET && CACHED_LIST_PATHS.contains(&panel_path.as_str()) {
                    return self
                        .render_projected_list_response(
                            status,
                            Arc::new(body),
                            query.as_deref(),
                            &req_headers,
                            Some("bypass"),
                            None,
                            budget,
                        )
                        .await;
                }

                json_response(status, &body, &req_headers, self.public_base_url.as_deref())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_cached_list(
        &self,
        panel_path: &str,
        query: Option<&str>,
        host_header: Option<&str>,
        token_id: &str,
        projector: Option<ResponseProjector>,
        unwrap_item: bool,
        req_headers: &HeaderMap,
        budget: ListBudget<'_>,
    ) -> Response {
        let key = cache_key_for(panel_path, query);
        let force = query_param(query, "refresh") == Some("1".to_owned());
        let now = now_ms();
        let existing = self.read_cache.lock().lookup(&key, now);
        let age_ms = existing.as_ref().map(|e| now.saturating_sub(e.at_ms));
        let load = || {
            let panel_router = self.panel_router.clone();
            let afo = Arc::clone(&self.afo);
            let path = panel_path.to_owned();
            let q = query.map(str::to_owned);
            let host = host_header.map(str::to_owned);
            let token = token_id.to_owned();
            let fut: futures_util::future::BoxFuture<'static, DelegatedResponse> =
                Box::pin(async move {
                    run_delegated_on(
                        panel_router,
                        &afo,
                        &HttpMethod::GET,
                        &path,
                        q.as_deref(),
                        host.as_deref(),
                        None,
                        &token,
                        IntegrationPermissions::default(),
                        Bytes::new(),
                        projector,
                        unwrap_item,
                    )
                    .await
                });
            fut
        };
        if let (Some(hit), Some(age)) = (&existing, age_ms)
            && !force
            && !hit.revalidate
            && age < READ_CACHE_STALE_MS
        {
            let label = if age < READ_CACHE_FRESH_MS {
                "hit"
            } else {
                // Stale-while-revalidate: at most one background rebuild per key.
                drop(schedule_list(&self.read_cache, &key, false, false, load));
                "stale"
            };
            return self
                .render_list_entry(hit, query, req_headers, label, Some(age), budget)
                .await;
        }

        let waited = match schedule_list(&self.read_cache, &key, force, true, load) {
            Some(shared) => timeout_at(budget.deadline, shared).await,
            None => Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Arc::new(json!({
                    "ok": false, "error": {"code": "list_busy", "message": "列表生成繁忙，请稍后重试"}
                })),
            )),
        };
        let label = if force { "bypass" } else { "miss" };
        match waited {
            Ok((status, body)) if status.is_success() => {
                let entry = self
                    .read_cache
                    .lock()
                    .entries
                    .get(&key)
                    .filter(|e| Arc::ptr_eq(&e.body, &body))
                    .cloned()
                    .unwrap_or_else(|| CachedListEntry {
                        seq: 0,
                        at_ms: now_ms(),
                        revalidate: false,
                        used: 0,
                        status,
                        body,
                        variants: Arc::new(VariantTable::new(Arc::default())),
                    });
                let response = self
                    .render_list_entry(&entry, query, req_headers, label, None, budget)
                    .await;
                if matches!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
                ) && let Some(hit) = &existing
                    && now_ms().saturating_sub(hit.at_ms) < READ_CACHE_STALE_MS
                {
                    // A refreshed body may be cold on the wire. Only use an already prepared
                    // variant of the same fields, without giving the fallback another budget.
                    return self
                        .render_list_entry(
                            hit,
                            query,
                            req_headers,
                            "stale-error",
                            age_ms,
                            ListBudget {
                                deadline: Instant::now(),
                                ..budget
                            },
                        )
                        .await;
                }
                response
            }
            Ok((status, body)) if body["error"]["code"] == "snapshot_unavailable" => {
                json_response(status, &body, req_headers, self.public_base_url.as_deref())
            }
            outcome => {
                // A failed or still-running build keeps the last copy until it is stale-old.
                if let (Some(hit), Some(age)) = (&existing, age_ms)
                    && now_ms().saturating_sub(hit.at_ms) < READ_CACHE_STALE_MS
                {
                    return self
                        .render_list_entry(
                            hit,
                            query,
                            req_headers,
                            "stale-error",
                            Some(age),
                            budget,
                        )
                        .await;
                }
                let (status, body) = match outcome {
                    Ok(answer) => answer,
                    Err(_) => (StatusCode::GATEWAY_TIMEOUT, Arc::new(list_timeout_body())),
                };
                self.render_projected_list_response(
                    status,
                    body,
                    query,
                    req_headers,
                    Some(label),
                    None,
                    budget,
                )
                .await
            }
        }
    }

    /// A cached list entry on the wire through its memoized `?fields=` variant.
    async fn render_list_entry(
        &self,
        entry: &CachedListEntry,
        query: Option<&str>,
        req_headers: &HeaderMap,
        cache_label: &'static str,
        reported_age: Option<i64>,
        budget: ListBudget<'_>,
    ) -> Response {
        if !entry.status.is_success() {
            return self
                .render_projected_list_response(
                    entry.status,
                    Arc::clone(&entry.body),
                    query,
                    req_headers,
                    Some(cache_label),
                    reported_age,
                    budget,
                )
                .await;
        }
        let variant = match entry
            .variant(&integration_fields_param(query), budget)
            .await
        {
            Ok(variant) => variant,
            Err(error) => return self.wire_error(error, req_headers),
        };
        self.render_variant(
            entry.status,
            &variant,
            req_headers,
            Some(cache_label),
            reported_age,
            budget,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn render_projected_list_response(
        &self,
        status: StatusCode,
        body: Arc<Value>,
        query: Option<&str>,
        req_headers: &HeaderMap,
        cache_label: Option<&'static str>,
        reported_age: Option<i64>,
        budget: ListBudget<'_>,
    ) -> Response {
        if !status.is_success() {
            let mut resp =
                json_response(status, &body, req_headers, self.public_base_url.as_deref());
            if let Some(label) = cache_label {
                resp.headers_mut()
                    .insert("x-integration-cache", HeaderValue::from_static(label));
            }
            return resp;
        }
        // Apply `?fields=...` projection, compute weak ETag, honor `If-None-Match` -> 304, compress >1KB.
        let variant = match ListVariant::build_blocking(
            body,
            integration_fields_param(query),
            budget,
        )
        .await
        {
            Ok(variant) => variant,
            Err(error) => return self.wire_error(error, req_headers),
        };
        self.render_variant(
            status,
            &variant,
            req_headers,
            cache_label,
            reported_age,
            budget,
        )
        .await
    }

    fn wire_error(&self, error: WireError, req_headers: &HeaderMap) -> Response {
        let (status, code, message) = match error {
            WireError::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "list_busy",
                "列表生成繁忙，请稍后重试",
            ),
            WireError::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_timeout",
                "列表仍在生成，请稍后重试",
            ),
            WireError::Failed => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "request_failed",
                "Request failed",
            ),
        };
        err_response(
            status,
            code,
            message,
            None,
            req_headers,
            self.public_base_url.as_deref(),
        )
    }

    async fn render_variant(
        &self,
        status: StatusCode,
        variant: &ListVariant,
        req_headers: &HeaderMap,
        cache_label: Option<&'static str>,
        reported_age: Option<i64>,
        budget: ListBudget<'_>,
    ) -> Response {
        let etag = variant.etag.as_str();
        let inm = req_headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        let not_modified = etag_matches(inm, etag);
        let mut payload = Bytes::new();
        let mut content_encoding: Option<&'static str> = None;
        if !not_modified {
            payload = variant.raw.clone();
            let ae = req_headers
                .get(header::ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok());
            let (preferred, identity) = negotiate_encoding_with_identity(ae);
            if !identity && preferred.is_none() {
                return err_response(
                    StatusCode::NOT_ACCEPTABLE,
                    "not_acceptable",
                    "No acceptable encoding",
                    None,
                    req_headers,
                    self.public_base_url.as_deref(),
                );
            }
            if let Some(enc) = preferred
                && (payload.len() > COMPRESS_MIN_BYTES || !identity)
            {
                let mut encoding = budget;
                if identity && budget.pool.active.available_permits() == 0 {
                    encoding.deadline = Instant::now();
                }
                match variant.encoded(enc, encoding).await {
                    Ok(Some(out)) if !identity || out.len() < payload.len() => {
                        payload = out;
                        content_encoding = Some(enc);
                    }
                    _ if identity => {}
                    Ok(_) => return self.wire_error(WireError::Busy, req_headers),
                    Err(error) => return self.wire_error(error, req_headers),
                }
            }
        }
        let len = payload.len();
        let mut resp = Response::new(Body::from(payload));
        *resp.status_mut() = if not_modified {
            StatusCode::NOT_MODIFIED
        } else {
            status
        };
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        if let Ok(ev) = HeaderValue::from_str(etag) {
            h.insert(header::ETAG, ev);
        }
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if let Some(enc) = content_encoding {
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
        }
        if !not_modified && let Ok(lv) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, lv);
        }
        if let Some(label) = cache_label {
            h.insert("x-integration-cache", HeaderValue::from_static(label));
        }
        if let Some(age) = reported_age
            && let Ok(av) = HeaderValue::from_str(&((age + 500) / 1000).to_string())
        {
            h.insert("x-integration-cache-age", av);
        }
        apply_cors_headers(req_headers, h, self.public_base_url.as_deref());
        resp
    }
}

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn golden() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../test/fixtures/integration-guard-golden.json"
        ))
        .expect("integration guard golden fixture")
    }

    #[test]
    fn api_key_write_guard_judges_the_stored_key_merged_with_the_patch() {
        let g = golden();
        for c in g["key_scope_cases"].as_array().expect("key_scope_cases") {
            let name = c["name"].as_str().expect("name");
            let is_create = c["op"] == "create";
            let allow_global = c["allow_global"].as_bool().unwrap_or(false);
            let existing = c["existing"].as_str().map(|k| g["stored_keys"][k].clone());
            let res =
                sanitize_api_key_write_body(&c["body"], is_create, allow_global, existing.as_ref());
            match c["code"].as_str() {
                Some(code) => {
                    let e = res.expect_err(name);
                    assert_eq!(e.code, code, "{name}");
                    assert_eq!(
                        u64::from(e.status.as_u16()),
                        c["status"].as_u64().expect("status"),
                        "{name}"
                    );
                }
                None => {
                    let out = res.unwrap_or_else(|e| panic!("{name}: {} {}", e.code, e.message));
                    assert!(out.is_object(), "{name}");
                }
            }
        }
    }

    #[test]
    fn guarded_patch_without_a_stored_key_fails_closed() {
        let e = sanitize_api_key_write_body(&json!({ "name": "x" }), false, false, None)
            .expect_err("no stored key");
        assert_eq!(e.status, StatusCode::NOT_FOUND);
        // keys:global does not need the stored key
        assert!(sanitize_api_key_write_body(&json!({ "name": "x" }), false, true, None).is_ok());
    }

    #[test]
    fn write_body_parse_rejects_non_objects_and_keeps_empty_as_object() {
        for raw in golden()["non_object_bodies"].as_array().expect("bodies") {
            let text = raw.as_str().expect("body text");
            assert!(
                parse_write_body(text.as_bytes()).is_err(),
                "{text} must be invalid_json"
            );
        }
        assert_eq!(parse_write_body(b"").ok(), Some(json!({})));
        assert!(parse_write_body(b"{not json").is_err());
        assert_eq!(
            parse_write_body(br#"{"a":1}"#).ok(),
            Some(json!({ "a": 1 }))
        );
    }

    pub(in crate::cp_routes) use gateway_store::test_pg_url;

    pub(super) const DISPATCH_TOKEN: &str = "sk-int-it3351-scoped-token-0123456789abcdef";

    pub(in crate::cp_routes) async fn dispatch_store(
        base_url: &str,
        case: &str,
    ) -> (
        Vm2Store,
        gateway_store::db::PgPool,
        impl Future<Output = ()> + use<>,
    ) {
        let schema = format!(
            "it3351_{case}_{}_{}",
            std::process::id(),
            now_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let store_cfg = gateway_store::StoreConfig {
            database_url: Some(url.clone()),
            ..Default::default()
        };
        let opts = vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        };
        vm2_store::migrations::apply_migrations(&store_cfg, &opts)
            .await
            .expect("migrate test schema");
        let pool = gateway_store::build_pg_pool(&url, 4).expect("schema pool");
        let store = Vm2Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let tokens = json!([{
            "id": "itok_scoped",
            "name": "scoped",
            "token_hash": hmac_hex(&hash_secret(&PanelEnv::from_process()), DISPATCH_TOKEN),
            "scopes": DEFAULT_SCOPES,
            "enabled": true,
            "expires_at": null,
        }]);
        store
            .settings()
            .set(INTEGRATION_TOKENS_KEY, &tokens)
            .await
            .expect("seed integration token");
        let cleanup = async move {
            admin
                .get()
                .await
                .expect("admin conn")
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await
                .expect("drop schema");
            admin.close();
        };
        (store, pool, cleanup)
    }

    /// Production entry (`IntegrationRuntime::dispatch`) over a real migrated PG schema: a scoped
    /// PATCH reads the stored key before delegating, and only non-scope edits reach the panel.
    #[tokio::test]
    async fn dispatch_reads_the_stored_key_before_a_scoped_patch() {
        let Some(base_url) = test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let (store, pool, cleanup) = dispatch_store(&base_url, "patch").await;
        let g = golden();
        let conn = pool.get().await.expect("seed conn");
        for key in ["platform_vm", "tenant", "global_platform"] {
            let k = &g["stored_keys"][key];
            conn.execute(
                "INSERT INTO api_keys (id, name, key, permission_tier, owner_id, category, group_type, allowed_vms, allowed_endpoints, allowed_gemini_envs, api_endpoint_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                &[
                    &k["id"].as_str(),
                    &k["name"].as_str(),
                    &format!("sk-vm-test-{key}"),
                    &k["permission_tier"].as_str(),
                    &k["owner_id"].as_str(),
                    &k["category"].as_str(),
                    &k["group_type"].as_str(),
                    &k["allowed_vms"].as_str(),
                    &k["allowed_endpoints"].as_str(),
                    &k["allowed_gemini_envs"].as_str(),
                    &k["api_endpoint_id"].as_str(),
                ],
            )
            .await
            .expect("seed api key");
        }
        let delegated: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let seen = Arc::clone(&delegated);
        let panel = Router::new().fallback(move |req: Request<Body>| {
            let seen = Arc::clone(&seen);
            async move {
                let path = req.uri().path().to_owned();
                let bytes = axum::body::to_bytes(req.into_body(), MAX_JSON_BODY)
                    .await
                    .unwrap_or_default();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                seen.lock().push((path, body.clone()));
                axum::Json(json!({ "ok": true, "item": body }))
            }
        });
        let afo = Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|_| None),
            Arc::new(now_ms),
        ));
        let rt = IntegrationRuntime::new(store, afo, panel, None);
        let patch = |id: &str, body: Value| {
            Request::builder()
                .method(HttpMethod::PATCH)
                .uri(format!("/api/integration/v1/api-keys/{id}"))
                .header("x-integration-token", DISPATCH_TOKEN)
                .body(Body::from(body.to_string()))
                .expect("request")
        };
        let status_of = |res: Response| res.status();

        let cases = [
            (
                "key_pvm",
                json!({ "allowed_vms": [] }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "key_pvm",
                json!({ "group_type": "all" }),
                StatusCode::FORBIDDEN,
            ),
            (
                "key_ten",
                json!({ "owner_id": "supplier-b" }),
                StatusCode::FORBIDDEN,
            ),
            ("key_global", json!({ "name": "x" }), StatusCode::FORBIDDEN),
            ("key_missing", json!({ "name": "x" }), StatusCode::NOT_FOUND),
            ("key_pvm", json!([]), StatusCode::BAD_REQUEST),
        ];
        for (id, body, want) in cases {
            let res = rt.dispatch(patch(id, body.clone())).await;
            assert_eq!(status_of(res), want, "PATCH {id} {body}");
        }
        assert!(
            delegated.lock().is_empty(),
            "denied PATCHes must not reach the panel"
        );

        let ok = rt
            .dispatch(patch(
                "key_pvm",
                json!({ "name": "renamed", "status": "active", "rpm": 30 }),
            ))
            .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let ok = rt
            .dispatch(patch("key_ten", json!({ "name": "t2", "rpm": 5 })))
            .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let calls = delegated.lock().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "/api/panel/api-keys/key_pvm");
        assert_eq!(
            calls[0].1,
            json!({ "name": "renamed", "status": "active", "rpm": 30 })
        );

        pool.close();
        cleanup.await;
    }

    #[tokio::test]
    async fn r26_p1_1_dispatch_caps_panel_and_coalesces_the_seventeenth_key() {
        let Some(url) = test_pg_url() else { return };
        let (store, pool, cleanup) = dispatch_store(&url, "lists").await;
        #[derive(Default)]
        struct Calls {
            active: usize,
            peak: usize,
            counts: HashMap<String, usize>,
        }
        let calls = Arc::new(Mutex::new(Calls::default()));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (seen, pause) = (calls.clone(), gate.clone());
        let panel = Router::new().fallback(move |req: Request<Body>| {
            let (seen, pause) = (seen.clone(), pause.clone());
            async move {
                {
                    let mut log = seen.lock();
                    log.active += 1;
                    log.peak = log.peak.max(log.active);
                    *log.counts
                        .entry(req.uri().query().unwrap().to_owned())
                        .or_default() += 1;
                }
                pause.acquire().await.unwrap().forget();
                seen.lock().active -= 1;
                axum::Json(json!({"ok": true, "vms": []}))
            }
        });
        let afo = Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|_| None),
            Arc::new(now_ms),
        ));
        let rt = Arc::new(IntegrationRuntime::new(store, afo, panel, None));
        let dispatch = |i| {
            let rt = rt.clone();
            tokio::spawn(async move {
                rt.dispatch(
                    Request::builder()
                        .uri(format!("/api/integration/v1/vms?x={i}"))
                        .header("x-integration-token", DISPATCH_TOKEN)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .status()
            })
        };
        let mut requests: Vec<_> = (0..READ_CACHE_MAX_INFLIGHT).map(dispatch).collect();
        let filled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while calls.lock().active < READ_CACHE_MAX_INFLIGHT {
                tokio::task::yield_now().await;
            }
        })
        .await;
        requests.extend((0..48).map(|_| dispatch(READ_CACHE_MAX_INFLIGHT)));
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let key = format!("/api/panel/vms?x={READ_CACHE_MAX_INFLIGHT}");
            // One registration plus all 48 waiting dispatch calls.
            while rt
                .read_cache
                .lock()
                .inflight
                .get(&key)
                .is_none_or(|b| b.fut.strong_count() != Some(49))
            {
                tokio::task::yield_now().await;
            }
        })
        .await;
        gate.add_permits(requests.len());
        let statuses = futures_util::future::join_all(requests).await;
        pool.close();
        cleanup.await;
        filled.expect("first wave reached panel");
        for status in statuses {
            assert_eq!(status.unwrap(), StatusCode::OK);
        }
        let log = calls.lock();
        assert_eq!(log.peak, READ_CACHE_MAX_INFLIGHT);
        joined.expect("all overflow callers joined before releasing the panel");
        assert_eq!(log.counts.len(), READ_CACHE_MAX_INFLIGHT + 1);
        assert!(log.counts.values().all(|&n| n == 1), "{:?}", log.counts);
        assert_eq!(log.active, 0);
        let cache = rt.read_cache.lock();
        assert!(cache.inflight.is_empty());
        assert_eq!(cache.permits.available_permits(), READ_CACHE_MAX_INFLIGHT);
        assert_eq!(cache.queue.available_permits(), READ_CACHE_MAX_INFLIGHT);
    }

    #[test]
    fn patch_route_carries_the_key_id_and_create_does_not() {
        let Some(MatchedRoute::Delegate { sanitizer, .. }) =
            match_integration_route(&HttpMethod::PATCH, "/api/integration/v1/api-keys/key%5F1")
        else {
            panic!("PATCH api-keys/:id must match");
        };
        assert!(matches!(sanitizer, Some(BodySanitizer::ApiKeyPatch(id)) if id == "key%5F1"));
        let Some(MatchedRoute::Delegate { sanitizer, .. }) =
            match_integration_route(&HttpMethod::POST, "/api/integration/v1/api-keys")
        else {
            panic!("POST api-keys must match");
        };
        assert!(matches!(sanitizer, Some(BodySanitizer::ApiKeyCreate)));
    }

    #[test]
    fn overview_projects_lifecycle_availability_and_proxy_pool_aliases() {
        let out = project_overview(
            &json!({
                "vms": [{
                    "id": "vm-1",
                    "status": "running",
                    "schedulable": true,
                    "availability_state": "unavailable",
                    "unavailable_reasons": ["ban_suspected"],
                    "lifecycle": { "state": "quarantined", "since": "2026-01-01T00:00:00Z", "reason": "manual", "extra": "ignored" }
                }],
                "proxy_pool": { "total": 12, "ok": 10, "dead": 2, "bound": 8 },
                "billing": { "total": { "requests": 12, "errors": 2 } }
            }),
            &json!({ "backend_mode": "standard" }),
        );
        assert_eq!(out["vms"][0]["availability_state"], json!("unavailable"));
        assert_eq!(
            out["vms"][0]["unavailable_reasons"],
            json!(["ban_suspected"])
        );
        assert_eq!(out["vms"][0]["lifecycle"]["state"], json!("quarantined"));
        assert!(out["vms"][0]["lifecycle"].get("extra").is_none());
        assert_eq!(out["proxy_pool"]["enabled"], json!(12));
        assert_eq!(out["proxy_pool"]["online"], json!(10));
        assert_eq!(out["proxy_pool"]["offline"], json!(2));
        assert_eq!(out["proxy_pool"]["bound_vms"], json!(8));
        assert_eq!(out["gateway_stats"]["requests"], json!(12));
        assert_eq!(out["gateway_stats"]["errors"], json!(2));
        for key in ["passthrough", "convert", "rewrite", "stream", "by_route"] {
            assert!(out["gateway_stats"].get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn proxy_pool_projection_hides_the_degraded_pool_list() {
        let out = project_proxy_pool(&json!({
            "proxies": [{ "id": "px-a" }],
            "config": { "bind_limit": 5, "degraded_pool_ids": ["px-a"] }
        }));
        assert_eq!(
            out,
            json!({ "proxies": [{ "id": "px-a" }], "config": { "bind_limit": 5 } })
        );
    }

    #[test]
    fn p2_1_cache_key_preserves_duplicate_param_value_order() {
        // Distinct keys sort deterministically.
        assert_eq!(
            cache_key_for("/api/panel/vms", Some("b=1&a=2")),
            cache_key_for("/api/panel/vms", Some("a=2&b=1"))
        );
        // Duplicate keys MUST preserve value order (`?a=2&a=1` != `?a=1&a=2`).
        let k1 = cache_key_for("/api/panel/vms", Some("a=2&a=1"));
        let k2 = cache_key_for("/api/panel/vms", Some("a=1&a=2"));
        assert_ne!(k1, k2, "duplicate parameter order must not be erased");
        assert_eq!(k1, "/api/panel/vms?a=2&a=1");
        assert_eq!(k2, "/api/panel/vms?a=1&a=2");
        // `refresh` and `fields` remain excluded.
        assert_eq!(
            cache_key_for("/api/panel/vms", Some("refresh=1&fields=id&a=2&a=1")),
            "/api/panel/vms?a=2&a=1"
        );
    }

    /// Blocker 1 (int-read-cache-v2 single flight): N concurrent callers of one list key, with
    /// any mix of `?fields=` projections, share ONE delegated build; a caller that gives up does
    /// not cancel it; and a write (`clear`) during a build keeps that older answer out of the cache.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn int_read_cache_v2_single_flight_collapses_concurrent_builds() {
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let builds = Arc::new(AtomicUsize::new(0));
        let key = cache_key_for("/api/panel/gemini", Some("fields=id,status"));
        assert_eq!(
            key,
            cache_key_for("/api/panel/gemini", Some("fields=id,auth_state&refresh=1")),
            "every ?fields= projection shares the one cached base list"
        );
        let make = |builds: Arc<AtomicUsize>| {
            move || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
                Box::pin(async move {
                    builds.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    (
                        StatusCode::OK,
                        json!({ "ok": true, "data": { "environments": [] } }),
                    )
                })
            }
        };
        let mut joins = Vec::new();
        for i in 0..64 {
            let (c, b, k) = (cache.clone(), builds.clone(), key.clone());
            let load = make(b);
            joins.push(tokio::spawn(async move {
                let f = rebuild_list(&c, &k, false, load).expect("registered");
                if i % 8 == 0 {
                    // A caller that gives up early (client timeout / disconnect).
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(5), f).await;
                    None
                } else {
                    Some(f.await)
                }
            }));
        }
        let mut answered = 0;
        for j in joins {
            if let Some((st, _)) = j.await.unwrap() {
                assert_eq!(st, StatusCode::OK);
                answered += 1;
            }
        }
        assert_eq!(answered, 56);
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "64 callers => exactly 1 build"
        );
        assert!(
            cache.lock().inflight.is_empty(),
            "finished build unregistered"
        );
        assert!(
            cache.lock().entries.contains_key(&key),
            "the build filled the cache"
        );

        // A write while a build runs: the (older) answer must not be published.
        let slow = make(builds.clone());
        let f = rebuild_list(&cache, &key, false, slow).expect("registered");
        cache.lock().clear();
        let (st, _) = f.await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            !cache.lock().entries.contains_key(&key),
            "a build that started before a write must not publish after it"
        );
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    fn test_entry(body: Value) -> CachedListEntry {
        CachedListEntry {
            seq: 1,
            at_ms: 0,
            revalidate: false,
            used: 0,
            status: StatusCode::OK,
            body: Arc::new(body),
            variants: Arc::new(VariantTable::new(Arc::default())),
        }
    }

    fn big_env_list(n: usize) -> Value {
        let envs: Vec<Value> = (0..n)
            .map(|i| json!({ "id": format!("gemini-{i}"), "status": "ready", "blob": "x".repeat(400) }))
            .collect();
        json!({ "ok": true, "data": { "environments": envs } })
    }

    #[tokio::test]
    async fn r27_wire_fifo_wakes_all_readers_before_unrelated_jobs_finish() {
        use futures_util::FutureExt as _;
        let entry = test_entry(big_env_list(126));
        let wire = WirePool::new();
        let budget = ListBudget::new(&wire);
        let held = wire
            .active
            .acquire_many(READ_CACHE_MAX_INFLIGHT as u32)
            .await
            .unwrap();
        let mut first = Box::pin(entry.variant(&[], budget));
        assert!(futures_util::poll!(&mut first).is_pending());
        tokio::task::yield_now().await;
        let cells: Vec<_> = (0..READ_CACHE_MAX_INFLIGHT)
            .map(|_| WireCell::default())
            .collect();
        let mut releases = Vec::new();
        let mut blockers = Vec::new();
        for cell in &cells {
            let (release, rx) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let mut job = Box::pin(cell.get_or_build(budget, move || {
                let _ = rx.recv();
            }));
            assert!(futures_util::poll!(&mut job).is_pending());
            blockers.push(job);
        }
        tokio::task::yield_now().await;
        let mut readers = Vec::new();
        for _ in 0..128 {
            let mut read = Box::pin(entry.variant(&[], budget));
            assert!(futures_util::poll!(&mut read).is_pending());
            readers.push(read);
        }
        drop(held);
        let ready = first.await.unwrap();
        assert_eq!(wire.active.available_permits(), 0);
        let immediate = readers
            .into_iter()
            .filter_map(|r| r.now_or_never())
            .filter(|r| r.as_ref().is_ok_and(|v| Arc::ptr_eq(v, &ready)))
            .count();
        let late = entry.variant(&[], budget).now_or_never().unwrap().unwrap();
        drop(releases);
        futures_util::future::join_all(blockers).await;
        assert!(Arc::ptr_eq(&late, &ready));
        assert_eq!(immediate, 128);
        assert_eq!(entry.variants.builds.load(Ordering::SeqCst), 1);
        assert_eq!(wire.active.available_permits(), READ_CACHE_MAX_INFLIGHT);
        assert_eq!(
            wire.outstanding.available_permits(),
            2 * READ_CACHE_MAX_INFLIGHT
        );
        let retry = WireCell::default();
        assert!(matches!(
            retry
                .get_or_build(budget, || panic!("failed initializer"))
                .await,
            Err(WireError::Failed)
        ));
        assert_eq!(retry.get_or_build(budget, || 42).await.unwrap(), 42);
    }

    #[test]
    fn r27_full_stale_wire_finishes_within_the_original_read_budget() {
        let Some(url) = test_pg_url() else { return };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(check_stale_wire_budget(&url));
    }

    async fn check_stale_wire_budget(url: &str) {
        let (store, pool, cleanup) = dispatch_store(url, "wire").await;
        let afo = Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|_| None),
            Arc::new(now_ms),
        ));
        let rt = IntegrationRuntime::new(store, afo, Router::new(), None);
        let path = "/api/panel/gemini";
        let mut entry = test_entry(big_env_list(126));
        let wire = WirePool::new();
        let warm = integration_fields_param(Some("fields=id"));
        let ready = entry.variant(&warm, ListBudget::new(&wire)).await.unwrap();
        entry.at_ms = now_ms() - 15_000;
        rt.read_cache
            .lock()
            .entries
            .insert(path.into(), entry.clone());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || held.recv());
        tokio::time::pause();
        let budget = ListBudget::new(&wire);
        let mut panels = Vec::new();
        for i in 0..2 * READ_CACHE_MAX_INFLIGHT {
            panels.push(
                schedule_list(&rt.read_cache, &i.to_string(), false, true, || {
                    Box::pin(std::future::pending())
                })
                .unwrap(),
            );
        }
        let mut jobs = Vec::new();
        for _ in 0..READ_CACHE_MAX_INFLIGHT {
            let mut job = Box::pin(ListVariant::build_blocking(
                entry.body.clone(),
                vec![],
                budget,
            ));
            assert!(futures_util::poll!(&mut job).is_pending());
            jobs.push(job);
        }
        tokio::task::yield_now().await;
        assert_eq!(wire.active.available_permits(), 0);
        // Leave only one second for projection, compression and private rendering.
        tokio::time::advance(std::time::Duration::from_millis(READ_CACHE_WAIT_MS - 1_000)).await;
        let mut gzip = HeaderMap::new();
        gzip.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let fallback = rt
            .serve_cached_list(
                path,
                Some("refresh=1&fields=id"),
                None,
                "test",
                None,
                false,
                &gzip,
                budget,
            )
            .await;
        assert_eq!(fallback.status(), StatusCode::OK);
        assert_eq!(fallback.headers()["x-integration-cache"], "stale-error");
        assert!(!fallback.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(
            axum::body::to_bytes(fallback.into_body(), MAX_JSON_BODY)
                .await
                .unwrap(),
            ready.raw
        );
        gzip.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, identity;q=0"),
        );
        let mut required =
            Box::pin(rt.render_variant(StatusCode::OK, &ready, &gzip, None, None, budget));
        assert!(futures_util::poll!(&mut required).is_pending());
        let headers = HeaderMap::new();
        let mut private = Box::pin(rt.render_projected_list_response(
            StatusCode::OK,
            entry.body.clone(),
            None,
            &headers,
            Some("bypass"),
            None,
            budget,
        ));
        assert!(futures_util::poll!(&mut private).is_pending());
        let mut requests = Box::pin(futures_util::future::join_all((0..128).map(|_| {
            rt.serve_cached_list(
                path,
                Some("refresh=1&fields=status"),
                None,
                "test",
                None,
                false,
                &headers,
                budget,
            )
        })));
        assert!(futures_util::poll!(&mut requests).is_pending());
        tokio::task::yield_now().await;
        // Two private/encoding jobs and exactly one shared projection are in the queue.
        assert_eq!(
            wire.outstanding.available_permits(),
            READ_CACHE_MAX_INFLIGHT - 3
        );
        let rest = wire
            .outstanding
            .try_acquire_many((READ_CACHE_MAX_INFLIGHT - 3) as u32)
            .unwrap();
        assert!(matches!(
            ListVariant::build_blocking(entry.body.clone(), vec![], budget).await,
            Err(WireError::Busy)
        ));
        drop(rest);
        tokio::time::advance(std::time::Duration::from_millis(1_001)).await;
        assert!(
            matches!(futures_util::poll!(&mut private), std::task::Poll::Ready(r) if r.status() == StatusCode::GATEWAY_TIMEOUT)
        );
        assert!(
            matches!(futures_util::poll!(&mut required), std::task::Poll::Ready(r) if r.status() == StatusCode::GATEWAY_TIMEOUT)
        );
        // Poll all 128 timers in one tick, independent of the test task's Tokio coop quota.
        let result = futures_util::poll!(tokio::task::unconstrained(&mut requests));
        let held_permits = wire.active.available_permits();
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        futures_util::future::join_all(jobs).await;
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        futures_util::future::join_all(panels).await;
        tokio::time::resume();
        pool.close();
        cleanup.await;
        let std::task::Poll::Ready(responses) = result else {
            panic!("stale readers exceeded the list budget")
        };
        assert_eq!(responses.len(), 128);
        assert!(responses.iter().all(|r| matches!(
            r.status(),
            StatusCode::GATEWAY_TIMEOUT | StatusCode::SERVICE_UNAVAILABLE
        )));
        assert_eq!(held_permits, 0);
        assert_eq!(wire.active.available_permits(), READ_CACHE_MAX_INFLIGHT);
        assert_eq!(
            wire.outstanding.available_permits(),
            2 * READ_CACHE_MAX_INFLIGHT
        );
        let cache = rt.read_cache.lock();
        assert_eq!(cache.permits.available_permits(), READ_CACHE_MAX_INFLIGHT);
        assert_eq!(cache.queue.available_permits(), READ_CACHE_MAX_INFLIGHT);
    }

    #[tokio::test]
    async fn int_read_cache_v2_variant_is_projected_and_compressed_once() {
        let entry = test_entry(big_env_list(126));
        let fields = integration_fields_param(Some("fields=status"));
        let a = entry
            .variant(&fields, ListBudget::new(&WIRE_POOL))
            .await
            .unwrap();
        let b = entry
            .variant(&fields, ListBudget::new(&WIRE_POOL))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b), "one projection per ?fields= list");
        let full = entry
            .variant(&[], ListBudget::new(&WIRE_POOL))
            .await
            .unwrap();
        assert!(
            a.raw.len() * 10 < full.raw.len(),
            "projection drops the unrequested fields"
        );
        let gz1 = full
            .encoded("gzip", ListBudget::new(&WIRE_POOL))
            .await
            .unwrap()
            .expect("gzip smaller");
        let gz2 = full
            .encoded("gzip", ListBudget::new(&WIRE_POOL))
            .await
            .unwrap()
            .expect("memoized");
        assert_eq!(gz1.as_ptr(), gz2.as_ptr(), "compressed once per encoding");
        assert!(
            full.encoded("br", ListBudget::new(&WIRE_POOL))
                .await
                .unwrap()
                .is_some()
        );
    }

    /// R25 P2-1: synchronized cold callers of one `?fields=` variant (and of one encoding) on a
    /// multi-thread runtime project, serialize and compress exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r25_p2_1_concurrent_cold_callers_build_each_variant_and_encoding_once() {
        let entry = test_entry(big_env_list(400));
        let start = Arc::new(tokio::sync::Barrier::new(32));
        let mut joins = Vec::new();
        for i in 0..32 {
            let (e, start) = (entry.clone(), Arc::clone(&start));
            joins.push(tokio::spawn(async move {
                start.wait().await;
                // Same canonical variant: `zz_*` are unknown, so they project to nothing.
                let q = format!("fields=status,zz_{i}");
                let v = e
                    .variant(
                        &integration_fields_param(Some(&q)),
                        ListBudget::new(&WIRE_POOL),
                    )
                    .await
                    .unwrap();
                let gz = v
                    .encoded("gzip", ListBudget::new(&WIRE_POOL))
                    .await
                    .unwrap()
                    .expect("gzip smaller");
                (v, gz)
            }));
        }
        let mut outs = Vec::new();
        for j in joins {
            outs.push(j.await.unwrap());
        }
        assert_eq!(
            entry.variants.builds.load(Ordering::SeqCst),
            1,
            "32 cold callers => exactly 1 projection"
        );
        let (v0, gz0) = &outs[0];
        assert_eq!(v0.compressions.load(Ordering::SeqCst), 1, "1 gzip pass");
        for (v, gz) in &outs {
            assert!(Arc::ptr_eq(v, v0));
            assert_eq!(gz.as_ptr(), gz0.as_ptr());
        }
        assert_eq!(entry.variants.set.lock().recs.len(), 1);
    }

    #[test]
    fn r26_p2_3_cancelled_waiters_share_projection_and_encoding() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let entry = test_entry(big_env_list(126));
            let fields = integration_fields_param(Some("fields=status"));
            let (release, held) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            for _ in 0..12 {
                assert!(
                    futures_util::poll!(Box::pin(
                        entry.variant(&fields, ListBudget::new(&WIRE_POOL))
                    ))
                    .is_pending()
                );
                tokio::task::yield_now().await;
            }
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let variant = entry
                .variant(&fields, ListBudget::new(&WIRE_POOL))
                .await
                .unwrap();
            let (release, held) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            for _ in 0..12 {
                assert!(
                    futures_util::poll!(Box::pin(
                        variant.encoded("gzip", ListBudget::new(&WIRE_POOL))
                    ))
                    .is_pending()
                );
                tokio::task::yield_now().await;
            }
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            assert!(
                variant
                    .encoded("gzip", ListBudget::new(&WIRE_POOL))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                (
                    entry.variants.builds.load(Ordering::SeqCst),
                    variant.compressions.load(Ordering::SeqCst)
                ),
                (1, 1)
            );
        });
    }

    /// R25 P1-3: `?fields=` is canonicalized against the fields the list has, variants are capped
    /// per list, and arbitrary query pairs cannot grow the cache past its entry cap; expired lists
    /// are swept.
    #[tokio::test]
    async fn r25_p1_3_thousand_distinct_queries_and_field_sets_stay_bounded() {
        let known = Some(BTreeSet::from(["id".to_owned(), "status".to_owned()]));
        assert_eq!(
            canonical_fields(
                &integration_fields_param(Some("fields=status,nope")),
                known.as_ref()
            ),
            vec!["id".to_owned(), "status".to_owned()],
            "unknown fields canonicalize away"
        );
        assert!(canonical_fields(&["id".to_owned()], None).is_empty());

        let entry = test_entry(big_env_list(20));
        for i in 0..1000 {
            let q = format!("fields=status,zz{i}");
            entry
                .variant(
                    &integration_fields_param(Some(&q)),
                    ListBudget::new(&WIRE_POOL),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            entry.variants.builds.load(Ordering::SeqCst),
            1,
            "1,000 unknown-field combos share one variant"
        );
        // Distinct real field sets: count-capped (LRU).
        let entry = test_entry(json!({ "ok": true, "data": { "items": (0..40).map(|i| {
            let mut m = Map::new();
            for k in 0..12 { m.insert(format!("f{k}"), json!(i)); }
            m.insert("id".into(), json!(i));
            Value::Object(m)
        }).collect::<Vec<_>>() } }));
        for mask in 1u32..1000 {
            let fs: Vec<String> = (0..12)
                .filter(|k| mask & (1 << k) != 0)
                .map(|k| format!("f{k}"))
                .collect();
            let q = format!("fields={}", fs.join(","));
            entry
                .variant(
                    &integration_fields_param(Some(&q)),
                    ListBudget::new(&WIRE_POOL),
                )
                .await
                .unwrap();
        }
        {
            let set = entry.variants.set.lock();
            assert!(
                set.recs.len() <= READ_CACHE_MAX_VARIANTS,
                "{}",
                set.recs.len()
            );
            assert!(set.bytes <= READ_CACHE_MAX_ENTRY_BYTES);
            assert_eq!(
                entry.variants.total.load(Ordering::Relaxed),
                set.bytes,
                "the shared byte budget follows evictions"
            );
        }

        // Distinct query pairs: entry count capped (LRU), expired lists swept.
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        for i in 0..1000u64 {
            let key = cache_key_for("/api/panel/vms", Some(&format!("x={i}")));
            rebuild_list(&cache, &key, false, || Box::pin(async { ok_list("x") }))
                .unwrap()
                .await;
            assert!(cache.lock().entries.len() <= READ_CACHE_MAX_ENTRIES);
        }
        let mut cache = cache.lock();
        let now = now_ms();
        assert_eq!(cache.entries.len(), READ_CACHE_MAX_ENTRIES);
        assert!(
            cache
                .lookup(&cache_key_for("/api/panel/vms", Some("x=999")), now)
                .is_some(),
            "the most recent list survives"
        );
        assert!(
            cache.lookup("/api/panel/vms?x=0", now).is_none(),
            "LRU evicted"
        );
        assert!(
            cache
                .lookup("/api/panel/vms?x=999", now + READ_CACHE_STALE_MS)
                .is_none()
        );
        assert!(cache.entries.is_empty(), "expired lists are swept on read");
    }

    /// R25 P1-3: a variant larger than one list's byte budget is answered but not kept.
    #[tokio::test]
    async fn r25_p1_3_oversized_variant_is_served_but_not_retained() {
        let entry = test_entry(Value::String("x".repeat(READ_CACHE_MAX_ENTRY_BYTES)));
        let v = entry
            .variant(&[], ListBudget::new(&WIRE_POOL))
            .await
            .unwrap();
        assert!(v.raw.len() > READ_CACHE_MAX_ENTRY_BYTES);
        let set = entry.variants.set.lock();
        assert!(set.recs.is_empty());
        assert_eq!(set.bytes, 0);
        assert_eq!(entry.variants.total.load(Ordering::Relaxed), 0);
    }

    fn ok_list(tag: &str) -> (StatusCode, Value) {
        (
            StatusCode::OK,
            json!({ "ok": true, "data": { "vms": [ { "id": tag } ] } }),
        )
    }

    /// R25 P1-2: a build that panics unregisters itself on unwind; the next caller rebuilds.
    #[tokio::test]
    async fn r25_p1_2_panicking_build_unregisters_and_the_retry_succeeds() {
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let key = "/api/panel/vms".to_owned();
        let boom = || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
            Box::pin(async { panic!("builder panicked") })
        };
        let (st, _) = rebuild_list(&cache, &key, false, boom).unwrap().await;
        assert_eq!(st, StatusCode::BAD_GATEWAY);
        assert!(
            cache.lock().inflight.is_empty(),
            "panicked build unregistered"
        );
        let ok = || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
            Box::pin(async { ok_list("v2") })
        };
        let (st, body) = rebuild_list(&cache, &key, false, ok).unwrap().await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["data"]["vms"][0]["id"], "v2");
        assert!(cache.lock().entries.contains_key(&key));
    }

    /// R25 P1-2: a hung build is bounded by its own deadline (not only its waiters'), drops the
    /// delegated future, unregisters, and the retry succeeds.
    #[tokio::test(start_paused = true)]
    async fn r25_p1_2_hung_build_times_out_internally_and_the_retry_succeeds() {
        struct Dropped(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let key = "/api/panel/gemini".to_owned();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = Arc::clone(&dropped);
        let hang = move || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
            Box::pin(async move {
                let _held = Dropped(d);
                std::future::pending::<()>().await;
                unreachable!()
            })
        };
        // The only waiter gives up early; nobody else ever polls the shared future.
        let f = rebuild_list(&cache, &key, false, hang).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), f)
                .await
                .is_err()
        );
        tokio::time::sleep(std::time::Duration::from_millis(
            READ_CACHE_BUILD_MS + 1_000,
        ))
        .await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "the hung delegated build was dropped"
        );
        assert!(cache.lock().inflight.is_empty(), "hung build unregistered");
        let ok = || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
            Box::pin(async { ok_list("fresh") })
        };
        let (st, body) = rebuild_list(&cache, &key, false, ok).unwrap().await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["data"]["vms"][0]["id"], "fresh");
    }

    /// R25 P1-2: `refresh=1` never joins a build registered before it, a late pre-refresh build
    /// cannot overwrite the refreshed copy, and concurrent refreshes share one build.
    #[tokio::test(start_paused = true)]
    async fn r25_p1_2_refresh_does_not_join_or_get_overwritten_by_a_pre_refresh_build() {
        use std::sync::atomic::AtomicUsize;
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let key = "/api/panel/vms".to_owned();
        let builds = Arc::new(AtomicUsize::new(0));
        let slow = |tag: &'static str, ms: u64, builds: Arc<AtomicUsize>| {
            move || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
                Box::pin(async move {
                    builds.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    ok_list(tag)
                })
            }
        };
        let old = rebuild_list(&cache, &key, false, slow("old", 5_000, builds.clone())).unwrap();
        let old_task = tokio::spawn(old);
        tokio::task::yield_now().await;
        let r1 = rebuild_list(&cache, &key, true, slow("new", 100, builds.clone())).unwrap();
        let r2 = rebuild_list(&cache, &key, true, slow("dup", 100, builds.clone())).unwrap();
        let plain = rebuild_list(&cache, &key, false, slow("dup", 100, builds.clone())).unwrap();
        assert!(r1.ptr_eq(&r2), "concurrent refreshes coalesce");
        assert!(r1.ptr_eq(&plain), "a plain read joins the refresh");
        let (_, body) = r1.await;
        assert_eq!(
            body["data"]["vms"][0]["id"], "new",
            "refresh=1 is not the old build"
        );
        let (_, late) = old_task.await.unwrap();
        assert_eq!(late["data"]["vms"][0]["id"], "old");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        let now = now_ms();
        let kept = cache.lock().lookup(&key, now).unwrap();
        assert_eq!(
            kept.body["data"]["vms"][0]["id"], "new",
            "the late pre-refresh build must not overwrite the refreshed copy"
        );
        assert!(cache.lock().inflight.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn r26_p2_1_eviction_does_not_republish_a_superseded_build() {
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let old = rebuild_list(&cache, "key", false, || {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                ok_list("old")
            })
        })
        .unwrap();
        let fresh = || -> futures_util::future::BoxFuture<'static, _> {
            Box::pin(async { ok_list("new") })
        };
        rebuild_list(&cache, "key", true, fresh).unwrap().await;
        for i in 0..READ_CACHE_MAX_ENTRIES {
            rebuild_list(&cache, &i.to_string(), false, fresh)
                .unwrap()
                .await;
        }
        assert!(!cache.lock().entries.contains_key("key"));
        assert_eq!(old.await.1["data"]["vms"][0]["id"], "old");
        assert!(cache.lock().lookup("key", now_ms()).is_none());
    }

    /// R25 P1-3: at most [`READ_CACHE_MAX_INFLIGHT`] distinct keys build at once.
    #[tokio::test(start_paused = true)]
    async fn r25_p1_3_concurrent_distinct_loads_are_capped() {
        let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
        let mut held = Vec::new();
        for i in 0..READ_CACHE_MAX_INFLIGHT + 5 {
            let key = format!("/api/panel/vms?x={i}");
            let wait = || -> futures_util::future::BoxFuture<'static, (StatusCode, Value)> {
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    ok_list("x")
                })
            };
            match rebuild_list(&cache, &key, false, wait) {
                Some(f) => held.push(f),
                None => assert!(i >= READ_CACHE_MAX_INFLIGHT),
            }
        }
        assert_eq!(held.len(), READ_CACHE_MAX_INFLIGHT);
        assert_eq!(cache.lock().inflight.len(), READ_CACHE_MAX_INFLIGHT);
        let extra = || -> futures_util::future::BoxFuture<'static, _> {
            Box::pin(async { ok_list("extra") })
        };
        assert!(rebuild_list(&cache, "/api/panel/vms?x=0", true, extra).is_none());
        cache.lock().clear();
        assert!(rebuild_list(&cache, "after-write", false, extra).is_none());
        for f in held {
            f.await;
        }
        assert!(cache.lock().inflight.is_empty());
        assert_eq!(
            cache.lock().permits.available_permits(),
            READ_CACHE_MAX_INFLIGHT
        );
    }

    #[tokio::test]
    async fn p2_3_owner_scoped_list_shares_fields_projection_and_etag_304() {
        let body = json!({
            "ok": true,
            "data": {
                "vms": [
                    { "id": "vm-1", "name": "alpha", "secret_extra": "drop-me" },
                    { "id": "vm-2", "name": "beta", "secret_extra": "drop-me" }
                ]
            }
        });
        let fields = integration_fields_param(Some("owner_user_id=sup-1&fields=id"));
        assert_eq!(fields, vec!["id".to_owned()]);
        let projected = project_list_fields(&body, &fields);
        let items = projected["data"]["vms"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], json!({ "id": "vm-1" }));
        assert_eq!(items[1], json!({ "id": "vm-2" }));

        // Verify weak ETag + If-None-Match 304 parity using the shared renderer.
        let raw_bytes = serde_json::to_vec(&projected).unwrap();
        let hash = sha256_hex(&raw_bytes);
        let etag = format!("W/\"{}\"", &hash[..22.min(hash.len())]);
        assert!(etag_matches(Some(&etag), &etag));
        assert!(!etag_matches(Some("W/\"different\""), &etag));
    }

    #[test]
    fn proxies_list_is_cached_and_scoped_clear_preserves_unrelated_domains() {
        let mut cache = IntegrationReadCache::new(true);
        assert!(cache.covers("/api/panel/proxies"));
        assert!(cache.covers("/api/panel/vms"));
        assert!(cache.covers("/api/panel/gemini"));

        let now = now_ms();
        for key in [
            "/api/panel/proxies",
            "/api/panel/proxies?limit=50",
            "/api/panel/vms",
            "/api/panel/gemini",
        ] {
            cache.entries.insert(
                key.to_owned(),
                CachedListEntry {
                    seq: 1,
                    at_ms: now,
                    revalidate: false,
                    used: 1,
                    status: StatusCode::OK,
                    body: Arc::new(json!({"ok": true, "data": {}})),
                    variants: Arc::new(VariantTable::new(cache.retained_bytes.clone())),
                },
            );
        }

        cache.clear_paths(&["/api/panel/proxies"]);
        assert!(!cache.entries.contains_key("/api/panel/proxies"));
        assert!(!cache.entries.contains_key("/api/panel/proxies?limit=50"));
        assert!(cache.entries.contains_key("/api/panel/vms"));
        assert!(cache.entries.contains_key("/api/panel/gemini"));
    }
}
