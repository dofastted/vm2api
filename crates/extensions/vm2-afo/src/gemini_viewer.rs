//! Read-only Gemini audit for external customers (`gemini_viewer` panel role) and shared stock
//! page payload sanitizer (`sanitize_viewer_payload`), ported 1:1 from `gemini-viewer.mjs`.
//!
//! Routes under `/api/panel/gv/*`:
//! - `GET  /api/panel/gv/accounts` (?refresh=1)
//! - `GET  /api/panel/gv/logs` (?range=24h|7d|30d&limit=&cursor_created_at=&cursor_id=)
//! - `GET  /api/panel/gv/logs/:requestId/attempts`
//! - `GET  /api/panel/gv/stats` (?range=24h|7d|30d)
//! - `GET  /api/panel/gv/live` (?minutes=&limit=)
//! - `GET  /api/panel/gv/bindings` (admin only)
//! - `PUT  /api/panel/gv/bindings` (admin only)

use crate::state::PanelState;
use crate::state::State;
use axum::Extension;
use axum::body::Body;
use axum::extract::Path;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use vm2_panel::acl::PanelRole;
use vm2_panel::auth::AuthContext;
use vm2_panel::body::read_json_body;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::jscompat_local::{iso_from_ms, js_trim, parse_iso_ms};
use vm2_panel::response::{json, ok as ok_body};
use vm2_panel::routes::spec::Method;
use vm2_panel::usage::Query;

pub const GEMINI_VIEWER_ROLE: &str = "gemini_viewer";
pub const GEMINI_VIEWER_BINDINGS_KEY: &str = "gemini_viewer.bindings";

const GEMINI_VIA: &[&str] = &["craggemini", "gemini_api_key", "gemini-images"];
const GEMINI_PROTOCOLS: &[&str] = &["google.gemini", "gemini"];
const LOG_LIMIT_MAX: i64 = 200;
const LIVE_LIMIT_MAX: i64 = 300;
const LIVE_MINUTES_MAX: i64 = 60;
const DAY_MS: i64 = 86_400_000;

static KEY_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_\-:.]{1,128}$").unwrap());
static GV_ROUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/api/panel/gv/(accounts|logs|stats|live|bindings|logs/([^/]+)/attempts)$")
        .unwrap()
});
static USAGE_SUBPATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/usage-logs/([^/]+)$").unwrap());
static REQUEST_LOG_DETAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/request-logs/([^/]+)(/attempts)?$").unwrap());
static VM_COST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)cost|_usd$|^usd_|price|multiplier").unwrap());

const VIEWER_LOG_SUBPATHS: &[&str] = &[
    "summary",
    "filter-options",
    "active-sessions",
    "overview",
    "session-suggestions",
];

const VM_DENY_KEYS: &[&str] = &[
    "estimate_5h",
    "estimate_7d",
    "estimate_fable",
    "extra_usage",
    "plan",
    "plan_id",
    "plan_type",
    "chatgpt_plan_type",
    "chatgpt_subscription_active_until",
    "verified_subscription",
    "subscription_type",
    "subscription_expires_at",
    "subscription_expires_source",
    "subscription_expires_account",
    "rate_limit_tier",
    "account_tier",
    "account_tier_source",
    "seat_tier",
    "fable_requires_max",
    "plan_denied",
    "supplier",
    "supplier_id",
    "supplier_name",
    "supplier_email",
    "supplier_tier",
    "owner_user_id",
    "vm_owner_user_id",
    "computer_profile",
    "fingerprint",
    "physical_features",
    "node_id",
    "node_name",
    "node_platform",
    "node_key",
    "credential_key",
    "oauth_client_id",
    "oauth_registration",
    "crag_license",
    "crag_subscription",
    "main_pools",
    "proxy_pool",
    "credential_history",
];

const VM_PLAN_KEYS: &[&str] = &[
    "plan",
    "plan_id",
    "plan_type",
    "chatgpt_plan_type",
    "verified_subscription",
    "subscription_type",
    "subscription_expires_at",
    "rate_limit_tier",
    "account_tier",
    "seat_tier",
];

const LOG_DENY_KEYS: &[&str] = &[
    "userId",
    "userName",
    "keyId",
    "keyName",
    "clientIp",
    "userAgent",
    "inboundDeviceId",
    "apiKeyPresented",
    "providerName",
    "user_id",
    "user_name",
    "username",
    "api_key_id",
    "api_key_name",
    "api_key_kind",
    "api_key_presented",
    "key_id",
    "key_name",
    "client_ip",
    "ip_address",
    "user_agent",
    "inbound_device_id",
    "owner_user_id",
    "vm_owner_user_id",
    "headers",
    "inbound_body",
    "inbound_summary",
    "outbound_body",
    "outbound_body_source",
    "outbound_body_truncated",
    "outbound_headers",
    "outbound_headers_source",
    "request_body_snapshot",
    "response",
    "worker_envelope_headers",
    "hop_meta",
    "workspace",
    "group_id",
    "supplier",
    "supplier_id",
    "supplier_name",
];

const PROXY_VIEW_KEYS: &[&str] = &[
    "id",
    "host",
    "port",
    "label",
    "scheme",
    "status",
    "enabled",
    "blocked_reason",
    "latency_ms",
    "last_probe_at",
    "geo",
];

// ---------------------------------------------------------------------------
// ACL helpers

pub fn is_gemini_viewer_path(path: &str) -> bool {
    GV_ROUTE_RE.is_match(path)
}

pub fn gemini_viewer_route_allowed(method: &str, path: &str, role: PanelRole) -> bool {
    let m = method.to_ascii_uppercase();
    let Some(caps) = GV_ROUTE_RE.captures(path) else {
        return false;
    };
    if caps.get(1).map(|c| c.as_str()) == Some("bindings") {
        return role == PanelRole::Admin && (m == "GET" || m == "PUT");
    }
    m == "GET" && (role == PanelRole::Admin || role == crate::GEMINI)
}

pub fn viewer_panel_route_allowed(method: &str, path: &str) -> bool {
    let m = method.to_ascii_uppercase();
    if path == "/api/panel/onboarding" {
        return m == "GET" || m == "PUT";
    }
    if m != "GET" {
        return false;
    }
    if matches!(
        path,
        "/api/panel/vms"
            | "/api/panel/gemini"
            | "/api/panel/pool/stream"
            | "/api/panel/usage-logs"
            | "/api/panel/request-logs/stats"
    ) {
        return true;
    }
    if let Some(c) = USAGE_SUBPATH_RE.captures(path) {
        return VIEWER_LOG_SUBPATHS.contains(&&c[1]);
    }
    if let Some(c) = REQUEST_LOG_DETAIL_RE.captures(path) {
        return &c[1] != "export" && &c[1] != "stats";
    }
    false
}

// ---------------------------------------------------------------------------
// Bindings & pure projections

pub fn normalize_bindings(raw: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    let parsed_storage;
    let val = match raw {
        Some(Value::String(s)) => {
            parsed_storage = serde_json::from_str::<Value>(s).ok();
            parsed_storage.as_ref()
        }
        other => other,
    };
    let mut out = BTreeMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return out;
    };
    for (user, keys) in obj {
        let name = js_trim(user);
        let Some(arr) = keys.as_array() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for k in arr {
            let s = match k {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if KEY_ID_RE.is_match(&s) && seen.insert(s.clone()) {
                ids.push(s);
            }
        }
        out.insert(name.to_owned(), ids);
    }
    out
}

pub fn bound_key_ids(
    bindings: &BTreeMap<String, Vec<String>>,
    username: Option<&str>,
) -> Vec<String> {
    let Some(name) = username.map(js_trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    bindings.get(name).cloned().unwrap_or_default()
}

/// Natural numeric string ordering matching JS `a.localeCompare(b, 'en', { numeric: true })`.
pub fn numeric_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        an.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        bn.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let av = an.parse::<u128>().unwrap_or(0);
                let bv = bn.parse::<u128>().unwrap_or(0);
                let ord = av.cmp(&bv).then_with(|| an.len().cmp(&bn.len()));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ac), Some(&bc)) => {
                let ord = ac
                    .to_ascii_lowercase()
                    .cmp(&bc.to_ascii_lowercase())
                    .then_with(|| ac.cmp(&bc));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// `maskEmail(email)`.
pub fn mask_email(email: &str) -> Option<String> {
    let s = js_trim(email);
    if s.is_empty() {
        return None;
    }
    match s.rfind('@') {
        Some(at) if at > 0 => {
            let local = &s[..at];
            let domain = &s[at + 1..];
            let chars: Vec<char> = local.chars().collect();
            let head: String = if chars.len() <= 2 {
                chars.iter().take(1).collect()
            } else {
                chars.iter().take(2).collect()
            };
            Some(format!("{head}***@{domain}"))
        }
        _ => {
            let head: String = s.chars().take(1).collect();
            Some(format!("{head}***"))
        }
    }
}

fn iso_or_null(v: Option<&Value>) -> Value {
    let Some(v) = v else {
        return Value::Null;
    };
    match v {
        Value::Null => Value::Null,
        Value::Number(n) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(|x| Value::String(iso_from_ms(x as i64)))
            .unwrap_or(Value::Null),
        Value::String(s) => {
            if s.is_empty() {
                Value::Null
            } else {
                parse_iso_ms(s)
                    .map(|ms| Value::String(iso_from_ms(ms)))
                    .unwrap_or(Value::Null)
            }
        }
        _ => Value::Null,
    }
}

fn num_val(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) if !s.trim().is_empty() => {
            s.trim().parse::<f64>().ok().filter(|x| x.is_finite())
        }
        _ => None,
    }
}

fn num_json(v: Option<&Value>) -> Value {
    match num_val(v) {
        Some(n) if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 => {
            Value::from(n as i64)
        }
        Some(n) => Value::from(n),
        None => Value::Null,
    }
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|x| match x {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

fn time_of(v: Option<&Value>) -> Value {
    let Some(v) = v else {
        return Value::Null;
    };
    if let Some(obj) = v.as_object() {
        for k in ["at", "finished_at", "completed_at", "ts", "started_at"] {
            if let Some(val) = obj.get(k) {
                let iso = iso_or_null(Some(val));
                if !iso.is_null() {
                    return iso;
                }
            }
        }
        Value::Null
    } else {
        iso_or_null(Some(v))
    }
}

fn project_cooldowns(v: Option<&Value>) -> Vec<Value> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|c| {
            let obj = c.as_object()?;
            let model = obj
                .get("model")
                .or_else(|| obj.get("model_id"))
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)?;
            if model.is_empty() {
                return None;
            }
            let until = obj
                .get("until")
                .or_else(|| obj.get("cooldown_until"))
                .or_else(|| obj.get("reset_at"))
                .or_else(|| obj.get("expires_at"));
            Some(json!({
                "model": model,
                "until": iso_or_null(until),
            }))
        })
        .collect()
}

pub fn project_quota(v: Option<&Value>) -> Value {
    let Some(q) = v.and_then(Value::as_object) else {
        return Value::Null;
    };
    json!({
        "state": q.get("state").cloned().unwrap_or(Value::Null),
        "model_count": num_json(q.get("model_count")),
        "available_count": num_json(q.get("available_count")),
        "exhausted_models": str_list(q.get("exhausted_models")),
        "reset_at": iso_or_null(q.get("reset_at")),
        "checked_at": iso_or_null(q.get("checked_at")),
    })
}

pub fn slot_key_of_env(env: &Value) -> Option<String> {
    let id = env.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    Some(format!(
        "gemini:{}",
        id.strip_prefix("gemini:").unwrap_or(id)
    ))
}

pub fn canonical_slot_key(vm_id: Option<&str>, via: Option<&str>) -> Option<String> {
    let id = js_trim(vm_id.unwrap_or(""));
    if id.is_empty() {
        return None;
    }
    if id.starts_with("gemini:") {
        return Some(id.to_owned());
    }
    let via_l = via.unwrap_or("").to_ascii_lowercase();
    if GEMINI_VIA.contains(&via_l.as_str()) || id.starts_with("gemini-") {
        return Some(format!("gemini:{id}"));
    }
    Some(id.to_owned())
}

#[derive(Clone, Debug, Default)]
pub struct SlotTraffic24h {
    pub requests: i64,
    pub success: i64,
    pub avg_first_token_ms: Option<i64>,
    pub last_success_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SlotIndexEntry {
    pub slot: Option<String>,
    pub email: Option<String>,
    pub retired: bool,
}

pub fn project_account(env: &Value, traffic: Option<&SlotTraffic24h>) -> Value {
    let geo = env
        .pointer("/computer_profile/egress/geo")
        .and_then(Value::as_object);
    let acct = env.get("account").and_then(Value::as_object);
    let lifetime = env.get("lifetime_usage").and_then(Value::as_object);
    let raw_email = env
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            acct.and_then(|a| a.get("email"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            acct.and_then(|a| a.get("principal_email"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let mut reasons = Vec::new();
    let mut seen = HashSet::new();
    for r in str_list(env.get("unavailable_reasons"))
        .into_iter()
        .chain(str_list(env.get("restrict_reasons")))
    {
        if seen.insert(r.clone()) {
            reasons.push(r);
        }
    }
    let last_success = match time_of(env.get("last_business_success")) {
        Value::Null => traffic
            .and_then(|t| t.last_success_at.clone())
            .map(Value::String)
            .unwrap_or(Value::Null),
        v => v,
    };
    let traffic_json = if let Some(t) = traffic {
        let rate = if t.requests > 0 {
            Value::from(t.success as f64 / t.requests as f64)
        } else {
            Value::Null
        };
        json!({
            "requests": t.requests,
            "success": t.success,
            "success_rate": rate,
            "avg_first_token_ms": t.avg_first_token_ms,
        })
    } else {
        json!({
            "requests": 0,
            "success": 0,
            "success_rate": null,
            "avg_first_token_ms": null,
        })
    };
    json!({
        "slot": env.get("slot_code").cloned().unwrap_or(Value::Null),
        "email": raw_email.and_then(mask_email),
        "plan": acct.and_then(|a| a.get("plan")).cloned().unwrap_or(Value::Null),
        "status": env.get("status").cloned().unwrap_or(Value::Null),
        "reasons": reasons,
        "quota": project_quota(env.get("quota_status")),
        "model_cooldowns": project_cooldowns(env.get("model_cooldowns")),
        "models": str_list(env.get("models")),
        "egress_country": geo.and_then(|g| g.get("iso3166")).cloned().unwrap_or(Value::Null),
        "egress_country_name": geo.and_then(|g| g.get("country")).cloned().unwrap_or(Value::Null),
        "loaded_at": iso_or_null(env.get("created_at")),
        "last_success_at": last_success,
        "lifetime_requests": num_json(lifetime.and_then(|l| l.get("requests"))),
        "traffic_24h": traffic_json,
    })
}

pub fn project_proxy(p: Option<&Value>) -> Value {
    let Some(obj) = p.and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut out = Map::new();
    for k in PROXY_VIEW_KEYS {
        if let Some(v) = obj.get(*k) {
            out.insert((*k).to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

fn drop_vm_key(k: &str, keep_plan: bool) -> bool {
    if keep_plan && VM_PLAN_KEYS.contains(&k) {
        return false;
    }
    VM_DENY_KEYS.contains(&k) || VM_COST_RE.is_match(k)
}

fn drop_log_key(k: &str) -> bool {
    LOG_DENY_KEYS.contains(&k)
}

fn strip_deep<F>(value: Value, drop: &F, depth: usize) -> Value
where
    F: Fn(&str) -> bool,
{
    if depth > 12 {
        return value;
    }
    match value {
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| strip_deep(v, drop, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if drop(&k) {
                    continue;
                }
                out.insert(k, strip_deep(v, drop, depth + 1));
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// `sanitizeViewerPayload(path, payload, { viewerUsage, proxyById, keepPlan })`.
pub fn sanitize_viewer_payload(
    path: &str,
    payload: Value,
    viewer_usage: Option<Value>,
    proxy_by_id: Option<&HashMap<String, Value>>,
    keep_plan: bool,
) -> Value {
    if !payload.is_object() {
        return payload;
    }
    let plan_hidden = !keep_plan;
    if path == "/api/panel/vms" {
        let mut out = strip_deep(payload, &|k| drop_vm_key(k, keep_plan), 0);
        let data = if out.get("data").is_some_and(Value::is_object) {
            out.get_mut("data").and_then(Value::as_object_mut)
        } else {
            out.as_object_mut()
        };
        if let Some(d) = data {
            if let Some(Value::Array(items)) = d.get_mut("items") {
                for item in items.iter_mut() {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("plan_hidden".to_owned(), Value::Bool(plan_hidden));
                    }
                }
            }
            d.insert(
                "viewer_usage".to_owned(),
                viewer_usage.unwrap_or(Value::Null),
            );
        }
        return out;
    }
    if path == "/api/panel/gemini" {
        let mut out = strip_deep(payload, &|k| drop_vm_key(k, keep_plan), 0);
        let data = if out.get("data").is_some_and(Value::is_object) {
            out.get_mut("data").and_then(Value::as_object_mut)
        } else {
            out.as_object_mut()
        };
        if let Some(d) = data {
            if let Some(Value::Array(envs)) = d.get_mut("environments") {
                for env in envs.iter_mut() {
                    if let Some(obj) = env.as_object_mut() {
                        let pid = obj.get("proxy_id").and_then(Value::as_str);
                        let pview = pid
                            .and_then(|id| proxy_by_id.and_then(|m| m.get(id)))
                            .map(|p| project_proxy(Some(p)))
                            .unwrap_or(Value::Null);
                        obj.insert("plan_hidden".to_owned(), Value::Bool(plan_hidden));
                        obj.insert("proxy_view".to_owned(), pview);
                    }
                }
            }
        }
        return out;
    }
    if path.starts_with("/api/panel/usage-logs") || path.starts_with("/api/panel/request-logs") {
        let mut out = strip_deep(payload, &drop_log_key, 0);
        let data = if out.get("data").is_some_and(Value::is_object) {
            out.get_mut("data").and_then(Value::as_object_mut)
        } else {
            out.as_object_mut()
        };
        if let Some(d) = data {
            if path == "/api/panel/usage-logs/filter-options" {
                if d.get("users").is_some_and(Value::is_array) {
                    d.insert("users".to_owned(), Value::Array(Vec::new()));
                }
                if d.get("keys").is_some_and(Value::is_array) {
                    d.insert("keys".to_owned(), Value::Array(Vec::new()));
                }
            }
            if path == "/api/panel/request-logs/stats" && d.contains_key("config") {
                d.insert("config".to_owned(), Value::Null);
            }
        }
        return out;
    }
    payload
}

// ---------------------------------------------------------------------------
// State / caches for /api/panel/gv/* & viewer_usage

#[derive(Clone)]
struct CachedAccounts {
    at_ms: i64,
    list: Vec<Value>,
    index: HashMap<String, SlotIndexEntry>,
}

#[derive(Default)]
pub struct GeminiViewerState {
    account_cache: Mutex<Option<CachedAccounts>>,
    usage_cache: Mutex<HashMap<String, (i64, Value)>>,
}

impl GeminiViewerState {
    pub fn new() -> Self {
        Self::default()
    }
}

fn range_ms(raw: Option<&str>) -> Option<(&'static str, i64)> {
    match js_trim(raw.unwrap_or("24h")) {
        "24h" => Some(("24h", DAY_MS)),
        "7d" => Some(("7d", 7 * DAY_MS)),
        "30d" => Some(("30d", 30 * DAY_MS)),
        _ => None,
    }
}

pub(crate) async fn load_bindings(state: &PanelState) -> BTreeMap<String, Vec<String>> {
    let raw = state
        .plugin
        .settings
        .get(GEMINI_VIEWER_BINDINGS_KEY)
        .await
        .ok()
        .flatten();
    normalize_bindings(raw.as_ref())
}

async fn load_environments(state: &PanelState) -> Vec<Value> {
    if let Some(loader) = state.plugin.gemini_panel_envs.as_ref() {
        return loader.load_environments().await;
    }
    if let Some(slots) = state.slots.as_ref() {
        if let Some(ops) = slots.ops_runtime.as_ref() {
            return ops.gemini_envs().await;
        }
    }
    Vec::new()
}

async fn traffic_by_slot(state: &PanelState) -> HashMap<String, SlotTraffic24h> {
    let mut out: HashMap<String, (i64, i64, f64, i64, Option<String>)> = HashMap::new();
    let Some(usage) = state.usage.as_ref() else {
        return HashMap::new();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return HashMap::new();
    };
    let since_iso = iso_from_ms(state.now() - DAY_MS);
    let rows = c
        .query(
            "SELECT vm_id, MAX(via) AS via, COUNT(*)::bigint AS requests, \
               SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END)::bigint AS success, \
               AVG(CASE WHEN status = 200 THEN first_token_ms::double precision END) AS avg_first_token_ms, \
               MAX(CASE WHEN status = 200 THEN created_at END) AS last_success_at \
             FROM usage_logs \
             WHERE (LOWER(COALESCE(via, '')) = ANY($1::text[]) OR protocol = ANY($2::text[]) OR vm_id LIKE 'gemini:%') \
               AND created_at >= $3 \
             GROUP BY vm_id",
            &[&GEMINI_VIA, &GEMINI_PROTOCOLS, &since_iso],
        )
        .await
        .unwrap_or_default();
    for r in rows {
        let vm_id: Option<String> = r.try_get("vm_id").ok().flatten();
        let via: Option<String> = r.try_get("via").ok().flatten();
        let Some(key) = canonical_slot_key(vm_id.as_deref(), via.as_deref()) else {
            continue;
        };
        let req: i64 = r.try_get("requests").unwrap_or(0);
        let ok: i64 = r.try_get("success").unwrap_or(0);
        let avg: Option<f64> = r.try_get("avg_first_token_ms").ok().flatten();
        let last_raw: Option<String> = r.try_get("last_success_at").ok().flatten();
        let last = last_raw.as_deref().and_then(parse_iso_ms).map(iso_from_ms);
        let entry = out.entry(key).or_insert((0, 0, 0.0, 0, None));
        entry.0 += req;
        entry.1 += ok;
        if let Some(a) = avg.filter(|x| x.is_finite()) {
            if ok > 0 {
                entry.2 += a * ok as f64;
                entry.3 += ok;
            }
        }
        if let Some(l) = last {
            if entry.4.as_deref().is_none_or(|prev| l.as_str() > prev) {
                entry.4 = Some(l);
            }
        }
    }
    out.into_iter()
        .map(
            |(k, (requests, success, ttft_sum, ttft_n, last_success_at))| {
                (
                    k,
                    SlotTraffic24h {
                        requests,
                        success,
                        avg_first_token_ms: (ttft_n > 0)
                            .then(|| (ttft_sum / ttft_n as f64).round() as i64),
                        last_success_at,
                    },
                )
            },
        )
        .collect()
}

async fn accounts_snapshot(
    state: &PanelState,
    fresh: bool,
) -> (Vec<Value>, HashMap<String, SlotIndexEntry>) {
    let now = state.now();
    if !fresh {
        if let Some(hit) = state.plugin.gemini_viewer.account_cache.lock().clone() {
            if now - hit.at_ms < 30_000 {
                return (hit.list, hit.index);
            }
        }
    }
    let (envs, traffic) = tokio::join!(load_environments(state), traffic_by_slot(state));
    let mut index: HashMap<String, SlotIndexEntry> = HashMap::new();
    // Retired Gemini accounts first so a live env with the same slot wins below.
    if let Some(usage) = state.usage.as_ref() {
        if let Ok(c) = usage.store.db().heavy().await {
            if let Ok(rows) = c
                .query(
                    "SELECT slot_id, slot_code, email FROM credential_lifecycles \
                     WHERE provider = 'gemini' AND slot_id IS NOT NULL AND slot_code IS NOT NULL \
                     ORDER BY loaded_at ASC",
                    &[],
                )
                .await
            {
                for r in rows {
                    let slot_id: Option<String> = r.try_get("slot_id").ok().flatten();
                    let slot_code: Option<String> = r.try_get("slot_code").ok().flatten();
                    let email: Option<String> = r.try_get("email").ok().flatten();
                    if let Some(key) = canonical_slot_key(slot_id.as_deref(), Some("craggemini")) {
                        index.insert(
                            key,
                            SlotIndexEntry {
                                slot: slot_code,
                                email: email.as_deref().and_then(mask_email),
                                retired: true,
                            },
                        );
                    }
                }
            }
        }
    }
    let mut list = Vec::with_capacity(envs.len());
    for env in &envs {
        let key = slot_key_of_env(env);
        let view = project_account(env, key.as_deref().and_then(|k| traffic.get(k)));
        if let Some(k) = key {
            index.insert(
                k,
                SlotIndexEntry {
                    slot: view.get("slot").and_then(Value::as_str).map(str::to_owned),
                    email: view.get("email").and_then(Value::as_str).map(str::to_owned),
                    retired: false,
                },
            );
        }
        list.push(view);
    }
    list.sort_by(|a, b| {
        let sa = a.get("slot").and_then(Value::as_str).unwrap_or("");
        let sb = b.get("slot").and_then(Value::as_str).unwrap_or("");
        numeric_compare(sa, sb)
    });
    *state.plugin.gemini_viewer.account_cache.lock() = Some(CachedAccounts {
        at_ms: now,
        list: list.clone(),
        index: index.clone(),
    });
    (list, index)
}

/// `geminiViewer.viewerUsage(identity)`: spend of the viewer's bound keys (today Beijing + 7d).
pub async fn viewer_usage(state: &PanelState, username: Option<&str>) -> Value {
    let bindings = load_bindings(state).await;
    let key_ids = bound_key_ids(&bindings, username);
    if key_ids.is_empty() {
        return json!({
            "keys": 0,
            "today_cost": 0,
            "today_requests": 0,
            "today_tokens": 0,
            "week_cost": 0,
            "week_requests": 0,
            "week_success": 0,
            "week_errors": 0,
        });
    }
    let now = state.now();
    let cache_key = key_ids.join(",");
    if let Some((at, val)) = state
        .plugin
        .gemini_viewer
        .usage_cache
        .lock()
        .get(&cache_key)
        .cloned()
    {
        if now - at < 15_000 {
            return val;
        }
    }
    let Some(usage) = state.usage.as_ref() else {
        return Value::Null;
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return Value::Null;
    };
    const BJ: i64 = 8 * 3_600_000;
    let day_start = ((now + BJ).div_euclid(DAY_MS)) * DAY_MS - BJ;
    let day_start_iso = iso_from_ms(day_start);
    let week_start_iso = iso_from_ms(now - 7 * DAY_MS);
    let row = c
        .query_opt(
            "SELECT \
               COALESCE(SUM(CASE WHEN created_at >= $2 THEN 1 ELSE 0 END), 0)::bigint AS today_requests, \
               COALESCE(SUM(CASE WHEN created_at >= $2 THEN COALESCE(actual_cost, 0) ELSE 0 END), 0)::double precision AS today_cost, \
               COALESCE(SUM(CASE WHEN created_at >= $2 THEN COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0) ELSE 0 END), 0)::bigint AS today_tokens, \
               COUNT(*)::bigint AS week_requests, \
               COALESCE(SUM(COALESCE(actual_cost, 0)), 0)::double precision AS week_cost, \
               COALESCE(SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END), 0)::bigint AS week_success \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) AND created_at >= $3 \
               AND LOWER(COALESCE(via, '')) <> 'health-cache'",
            &[&key_ids, &day_start_iso, &week_start_iso],
        )
        .await
        .ok()
        .flatten();
    let (today_requests, today_cost, today_tokens, week_requests, week_cost, week_success) =
        if let Some(r) = row {
            (
                r.try_get::<_, i64>("today_requests").unwrap_or(0),
                r.try_get::<_, f64>("today_cost").unwrap_or(0.0),
                r.try_get::<_, i64>("today_tokens").unwrap_or(0),
                r.try_get::<_, i64>("week_requests").unwrap_or(0),
                r.try_get::<_, f64>("week_cost").unwrap_or(0.0),
                r.try_get::<_, i64>("week_success").unwrap_or(0),
            )
        } else {
            (0, 0.0, 0, 0, 0.0, 0)
        };
    let value = json!({
        "keys": key_ids.len(),
        "today_cost": today_cost,
        "today_requests": today_requests,
        "today_tokens": today_tokens,
        "week_cost": week_cost,
        "week_requests": week_requests,
        "week_success": week_success,
        "week_errors": (week_requests - week_success).max(0),
    });
    state
        .plugin
        .gemini_viewer
        .usage_cache
        .lock()
        .insert(cache_key, (now, value.clone()));
    value
}

async fn keys_for(state: &PanelState, meta: &RequestMeta, auth: &AuthContext) -> Vec<String> {
    let bindings = load_bindings(state).await;
    let ident = auth.identity();
    if ident.role == PanelRole::Admin {
        let q = Query::from_meta(meta);
        return q
            .non_empty("as")
            .map(|u| bound_key_ids(&bindings, Some(u)))
            .unwrap_or_default();
    }
    bound_key_ids(&bindings, ident.user.as_deref())
}

fn bad(status: StatusCode, code: &str, message: &str) -> Response {
    json(
        status,
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

fn project_pg_log_row(r: &tokio_postgres::Row, index: &HashMap<String, SlotIndexEntry>) -> Value {
    let vm_id: Option<String> = r.try_get("vm_id").ok().flatten();
    let via: Option<String> = r.try_get("via").ok().flatten();
    let slot = canonical_slot_key(vm_id.as_deref(), via.as_deref()).and_then(|k| index.get(&k));
    let model: Option<String> = r.try_get("model").ok().flatten();
    let requested_model: Option<String> = r.try_get("requested_model").ok().flatten();
    let requested = requested_model
        .filter(|s| !s.is_empty())
        .or_else(|| model.filter(|s| !s.is_empty()));
    let upstream: Option<String> = r.try_get("upstream_model").ok().flatten();
    let created_raw: Option<String> = r.try_get("created_at").ok().flatten();
    let created_at = created_raw
        .as_deref()
        .and_then(parse_iso_ms)
        .map(iso_from_ms);
    let model_mismatch = r
        .try_get::<_, Option<i32>>("model_mismatch")
        .ok()
        .flatten()
        .map(|v| v == 1)
        .or_else(|| {
            r.try_get::<_, Option<bool>>("model_mismatch")
                .ok()
                .flatten()
        })
        .unwrap_or(false);
    let stream: Option<bool> = r
        .try_get::<_, Option<i32>>("stream")
        .ok()
        .flatten()
        .map(|v| v == 1)
        .or_else(|| r.try_get::<_, Option<bool>>("stream").ok().flatten());
    let actual_re: Option<String> = r.try_get("actual_reasoning_effort").ok().flatten();
    let req_re: Option<String> = r.try_get("reasoning_effort").ok().flatten();
    let reasoning = actual_re.filter(|s| !s.is_empty()).or(req_re);
    let request_id: Option<String> = r.try_get("request_id").ok().flatten();
    let status: Option<i32> = r.try_get("status").ok().flatten();
    let final_state: Option<String> = r.try_get("final_state").ok().flatten();
    let error_code: Option<String> = r.try_get("error_code").ok().flatten();
    let attempts: Option<i32> = r.try_get("attempt_count").ok().flatten();
    let input_tokens: i64 = r
        .try_get::<_, Option<i64>>("input_tokens")
        .ok()
        .flatten()
        .unwrap_or(0);
    let output_tokens: i64 = r
        .try_get::<_, Option<i64>>("output_tokens")
        .ok()
        .flatten()
        .unwrap_or(0);
    let cache_read: i64 = r
        .try_get::<_, Option<i64>>("cache_read_tokens")
        .ok()
        .flatten()
        .unwrap_or(0);
    let first_token_ms: Option<i64> = r
        .try_get::<_, Option<i64>>("first_token_ms")
        .ok()
        .flatten()
        .or_else(|| {
            r.try_get::<_, Option<i32>>("first_token_ms")
                .ok()
                .flatten()
                .map(i64::from)
        });
    let duration_ms: Option<i64> = r
        .try_get::<_, Option<i64>>("duration_ms")
        .ok()
        .flatten()
        .or_else(|| {
            r.try_get::<_, Option<i32>>("duration_ms")
                .ok()
                .flatten()
                .map(i64::from)
        });
    let cost_usd: Option<f64> = r.try_get("actual_cost").ok().flatten();
    let session_id: Option<String> = r.try_get("session_id").ok().flatten();
    json!({
        "request_id": request_id,
        "created_at": created_at,
        "requested_model": requested,
        "upstream_model": upstream,
        "model_mismatch": model_mismatch,
        "slot": slot.and_then(|s| s.slot.clone()),
        "account": slot.and_then(|s| s.email.clone()),
        "account_retired": slot.is_some_and(|s| s.retired),
        "status": status,
        "final_state": final_state,
        "error_code": error_code,
        "attempts": attempts,
        "stream": stream,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_read_tokens": cache_read,
        "reasoning_effort": reasoning,
        "first_token_ms": first_token_ms,
        "duration_ms": duration_ms,
        "cost_usd": cost_usd,
        "session_id": session_id,
    })
}

// ---------------------------------------------------------------------------
// Axum handlers for /api/panel/gv/*

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<vm2_panel::PanelState>)> {
    vec![
        (Method::Get, "/api/panel/gv/accounts", get(gv_accounts)),
        (Method::Get, "/api/panel/gv/logs", get(gv_logs)),
        (
            Method::Get,
            "/api/panel/gv/logs/:requestId/attempts",
            get(gv_log_attempts),
        ),
        (Method::Get, "/api/panel/gv/stats", get(gv_stats)),
        (Method::Get, "/api/panel/gv/live", get(gv_live)),
        (Method::Get, "/api/panel/gv/bindings", get(gv_bindings_get)),
        (
            Method::Put,
            "/api/panel/gv/bindings",
            axum::routing::put(gv_bindings_put),
        ),
    ]
}

fn ok(data: Value) -> Response {
    json(StatusCode::OK, &ok_body(data))
}

async fn gv_bindings_get(State(state): State<PanelState>) -> Response {
    let bindings = load_bindings(&state).await;
    ok(json!({ "bindings": bindings }))
}

async fn gv_bindings_put(State(state): State<PanelState>, body: Body) -> Response {
    // Node's `.catch(() => null)` turned an unreadable body (413 / 400) into an empty table and
    // saved it; an unreadable body must fail without writing. `{}` is still an explicit clear.
    let parsed = match read_json_body(body, 64 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let next = normalize_bindings(parsed.get("bindings").or(Some(&parsed)));
    let val = serde_json::to_value(&next).unwrap_or_else(|_| json!({}));
    let now_iso = iso_from_ms(state.now());
    if let Err(e) = state
        .plugin
        .settings
        .set(GEMINI_VIEWER_BINDINGS_KEY, &val, &now_iso)
        .await
    {
        tracing::warn!(error = %e, "failed to save gemini_viewer.bindings");
        return vm2_panel::response::internal_error();
    }
    ok(json!({ "bindings": next }))
}

async fn gv_accounts(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let q = Query::from_meta(&meta);
    let fresh = q.flag("refresh");
    let (list, _) = accounts_snapshot(&state, fresh).await;
    ok(json!({
        "accounts": list,
        "generated_at": iso_from_ms(state.now()),
    }))
}

async fn gv_live(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let q = Query::from_meta(&meta);
    let minutes = q
        .get("minutes")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, LIVE_MINUTES_MAX);
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, LIVE_LIMIT_MAX);
    let since_iso = iso_from_ms(state.now() - minutes * 60_000);
    let Some(usage) = state.usage.as_ref() else {
        return vm2_panel::usage::unavailable();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return vm2_panel::response::internal_error();
    };
    let rows = c
        .query(
            "SELECT id, request_id, created_at, model, requested_model, upstream_model, model_mismatch, vm_id, via, \
               status, final_state, error_code, attempt_count, stream, input_tokens, output_tokens, cache_read_tokens, \
               reasoning_effort, actual_reasoning_effort, first_token_ms, duration_ms, NULL::double precision AS actual_cost, NULL::text AS session_id \
             FROM usage_logs \
             WHERE (LOWER(COALESCE(via, '')) = ANY($1::text[]) OR protocol = ANY($2::text[]) OR vm_id LIKE 'gemini:%') \
               AND LOWER(COALESCE(via, '')) <> 'health-cache' \
               AND created_at >= $3 \
             ORDER BY created_at DESC, id DESC LIMIT $4",
            &[&GEMINI_VIA, &GEMINI_PROTOCOLS, &since_iso, &limit],
        )
        .await
        .unwrap_or_default();
    let sum = c
        .query_opt(
            "SELECT COUNT(*)::bigint AS requests, \
               COALESCE(SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END), 0)::bigint AS success, \
               COUNT(DISTINCT vm_id)::bigint AS accounts, \
               COALESCE(SUM(CASE WHEN model_mismatch = 1 THEN 1 ELSE 0 END), 0)::bigint AS model_mismatch \
             FROM usage_logs \
             WHERE (LOWER(COALESCE(via, '')) = ANY($1::text[]) OR protocol = ANY($2::text[]) OR vm_id LIKE 'gemini:%') \
               AND LOWER(COALESCE(via, '')) <> 'health-cache' \
               AND created_at >= $3",
            &[&GEMINI_VIA, &GEMINI_PROTOCOLS, &since_iso],
        )
        .await
        .ok()
        .flatten();
    drop(c);
    let (_, index) = accounts_snapshot(&state, false).await;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = project_pg_log_row(r, &index);
            if let Some(o) = v.as_object_mut() {
                o.remove("request_id");
                o.remove("session_id");
                o.remove("cost_usd");
            }
            v
        })
        .collect();
    let (requests, success, accounts_n, mismatch) = if let Some(s) = sum {
        (
            s.try_get::<_, i64>("requests").unwrap_or(0),
            s.try_get::<_, i64>("success").unwrap_or(0),
            s.try_get::<_, i64>("accounts").unwrap_or(0),
            s.try_get::<_, i64>("model_mismatch").unwrap_or(0),
        )
    } else {
        (0, 0, 0, 0)
    };
    ok(json!({
        "minutes": minutes,
        "generated_at": iso_from_ms(state.now()),
        "items": items,
        "summary": {
            "requests": requests,
            "success": success,
            "accounts": accounts_n,
            "model_mismatch": mismatch,
        }
    }))
}

async fn gv_logs(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let q = Query::from_meta(&meta);
    let Some((_, span_ms)) = range_ms(q.non_empty("range").or(Some("7d"))) else {
        return bad(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "range must be 24h, 7d or 30d",
        );
    };
    let key_ids = keys_for(&state, &meta, &auth).await;
    if key_ids.is_empty() {
        return ok(json!({ "items": [], "next_cursor": null, "bound_keys": 0 }));
    }
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, LOG_LIMIT_MAX);
    let fetch_limit = limit + 1;
    let since_iso = iso_from_ms(state.now() - span_ms);
    let cursor_at = q.non_empty("cursor_created_at").map(str::to_owned);
    let cursor_id = q
        .non_empty("cursor_id")
        .filter(|id| KEY_ID_RE.is_match(id))
        .and_then(|id| id.parse::<i64>().ok());
    let Some(usage) = state.usage.as_ref() else {
        return vm2_panel::usage::unavailable();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return vm2_panel::response::internal_error();
    };
    let rows = if let (Some(cat), Some(cid)) = (cursor_at.as_ref(), cursor_id) {
        c.query(
            "SELECT id, request_id, created_at, model, requested_model, upstream_model, model_mismatch, vm_id, via, \
               status, final_state, error_code, attempt_count, stream, input_tokens, output_tokens, cache_read_tokens, \
               reasoning_effort, actual_reasoning_effort, first_token_ms, duration_ms, actual_cost, session_id \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) \
               AND (LOWER(COALESCE(via, '')) = ANY($2::text[]) OR protocol = ANY($3::text[]) OR vm_id LIKE 'gemini:%') \
               AND created_at >= $4 \
               AND (created_at < $5 OR (created_at = $5 AND id < $6)) \
             ORDER BY created_at DESC, id DESC LIMIT $7",
            &[
                &key_ids,
                &GEMINI_VIA,
                &GEMINI_PROTOCOLS,
                &since_iso,
                cat,
                &cid,
                &fetch_limit,
            ],
        )
        .await
        .unwrap_or_default()
    } else {
        c.query(
            "SELECT id, request_id, created_at, model, requested_model, upstream_model, model_mismatch, vm_id, via, \
               status, final_state, error_code, attempt_count, stream, input_tokens, output_tokens, cache_read_tokens, \
               reasoning_effort, actual_reasoning_effort, first_token_ms, duration_ms, actual_cost, session_id \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) \
               AND (LOWER(COALESCE(via, '')) = ANY($2::text[]) OR protocol = ANY($3::text[]) OR vm_id LIKE 'gemini:%') \
               AND created_at >= $4 \
             ORDER BY created_at DESC, id DESC LIMIT $5",
            &[
                &key_ids,
                &GEMINI_VIA,
                &GEMINI_PROTOCOLS,
                &since_iso,
                &fetch_limit,
            ],
        )
        .await
        .unwrap_or_default()
    };
    drop(c);
    let has_more = rows.len() as i64 > limit;
    let page = &rows[..(rows.len().min(limit as usize))];
    let (_, index) = accounts_snapshot(&state, false).await;
    let next_cursor = if has_more {
        page.last().map(|r| {
            let ca: String = r.try_get("created_at").unwrap_or_default();
            let id: i64 = r.try_get("id").unwrap_or(0);
            json!({ "created_at": ca, "id": id.to_string() })
        })
    } else {
        None
    };
    let items: Vec<Value> = page.iter().map(|r| project_pg_log_row(r, &index)).collect();
    ok(json!({
        "items": items,
        "next_cursor": next_cursor,
        "bound_keys": key_ids.len(),
    }))
}

async fn gv_log_attempts(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    Path(request_id): Path<String>,
) -> Response {
    let key_ids = keys_for(&state, &meta, &auth).await;
    if key_ids.is_empty() {
        return bad(StatusCode::NOT_FOUND, "not_found", "request not found");
    }
    let Some(usage) = state.usage.as_ref() else {
        return vm2_panel::usage::unavailable();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return vm2_panel::response::internal_error();
    };
    let own = c
        .query_opt(
            "SELECT 1 AS ok FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) \
               AND (LOWER(COALESCE(via, '')) = ANY($2::text[]) OR protocol = ANY($3::text[]) OR vm_id LIKE 'gemini:%') \
               AND request_id = $4 LIMIT 1",
            &[&key_ids, &GEMINI_VIA, &GEMINI_PROTOCOLS, &request_id],
        )
        .await
        .ok()
        .flatten();
    if own.is_none() {
        return bad(StatusCode::NOT_FOUND, "not_found", "request not found");
    }
    let rows = c
        .query(
            "SELECT attempt_no, vm_id, model, upstream_status, terminal_state, action, ttft_ms, latency_ms, started_at \
             FROM request_attempts WHERE request_id = $1 ORDER BY attempt_no ASC LIMIT 50",
            &[&request_id],
        )
        .await
        .unwrap_or_default();
    drop(c);
    let (_, index) = accounts_snapshot(&state, false).await;
    let attempts: Vec<Value> = rows
        .iter()
        .map(|a| {
            let vm_id: Option<String> = a.try_get("vm_id").ok().flatten();
            let slot = canonical_slot_key(vm_id.as_deref(), Some("craggemini"))
                .and_then(|k| index.get(&k));
            let terminal: Option<String> = a.try_get("terminal_state").ok().flatten();
            let action: Option<String> = a.try_get("action").ok().flatten();
            let started: Option<String> = a.try_get("started_at").ok().flatten();
            let attempt_no: Option<i32> = a.try_get("attempt_no").ok().flatten();
            let upstream_status: Option<i32> = a.try_get("upstream_status").ok().flatten();
            let ttft_ms: Option<i64> = a
                .try_get::<_, Option<i64>>("ttft_ms")
                .ok()
                .flatten()
                .or_else(|| {
                    a.try_get::<_, Option<i32>>("ttft_ms")
                        .ok()
                        .flatten()
                        .map(i64::from)
                });
            let latency_ms: Option<i64> = a
                .try_get::<_, Option<i64>>("latency_ms")
                .ok()
                .flatten()
                .or_else(|| {
                    a.try_get::<_, Option<i32>>("latency_ms")
                        .ok()
                        .flatten()
                        .map(i64::from)
                });
            let model: Option<String> = a.try_get("model").ok().flatten();
            json!({
                "attempt_no": attempt_no,
                "slot": slot.and_then(|s| s.slot.clone()),
                "account": slot.and_then(|s| s.email.clone()),
                "model": model,
                "upstream_status": upstream_status,
                "result": terminal.filter(|s| !s.is_empty()).or(action),
                "first_token_ms": ttft_ms,
                "latency_ms": latency_ms,
                "started_at": started.as_deref().and_then(parse_iso_ms).map(iso_from_ms),
            })
        })
        .collect();
    ok(json!({
        "request_id": request_id,
        "attempts": attempts,
    }))
}

async fn gv_stats(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let q = Query::from_meta(&meta);
    let Some((range, span_ms)) = range_ms(q.non_empty("range").or(Some("24h"))) else {
        return bad(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "range must be 24h, 7d or 30d",
        );
    };
    let key_ids = keys_for(&state, &meta, &auth).await;
    if key_ids.is_empty() {
        return ok(json!({ "range": range, "by_model": [], "by_slot": [], "bound_keys": 0 }));
    }
    let since_iso = iso_from_ms(state.now() - span_ms);
    let Some(usage) = state.usage.as_ref() else {
        return vm2_panel::usage::unavailable();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return vm2_panel::response::internal_error();
    };
    let by_model_rows = c
        .query(
            "SELECT COALESCE(NULLIF(requested_model, ''), model) AS model, \
               COUNT(*)::bigint AS requests, \
               COALESCE(SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END), 0)::bigint AS success, \
               COALESCE(SUM(COALESCE(input_tokens, 0)), 0)::bigint AS input_tokens, \
               COALESCE(SUM(COALESCE(output_tokens, 0)), 0)::bigint AS output_tokens, \
               COALESCE(SUM(COALESCE(cache_read_tokens, 0)), 0)::bigint AS cache_read_tokens, \
               COALESCE(SUM(COALESCE(actual_cost, 0)), 0)::double precision AS cost_usd, \
               COALESCE(SUM(CASE WHEN model_mismatch = 1 THEN 1 ELSE 0 END), 0)::bigint AS model_mismatch \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) \
               AND (LOWER(COALESCE(via, '')) = ANY($2::text[]) OR protocol = ANY($3::text[]) OR vm_id LIKE 'gemini:%') \
               AND created_at >= $4 \
             GROUP BY COALESCE(NULLIF(requested_model, ''), model) \
             ORDER BY requests DESC LIMIT 500",
            &[&key_ids, &GEMINI_VIA, &GEMINI_PROTOCOLS, &since_iso],
        )
        .await
        .unwrap_or_default();
    let by_slot_rows = c
        .query(
            "SELECT vm_id, MAX(via) AS via, \
               COUNT(*)::bigint AS requests, \
               COALESCE(SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END), 0)::bigint AS success, \
               COALESCE(SUM(COALESCE(input_tokens, 0)), 0)::bigint AS input_tokens, \
               COALESCE(SUM(COALESCE(output_tokens, 0)), 0)::bigint AS output_tokens, \
               COALESCE(SUM(COALESCE(cache_read_tokens, 0)), 0)::bigint AS cache_read_tokens, \
               COALESCE(SUM(COALESCE(actual_cost, 0)), 0)::double precision AS cost_usd, \
               COALESCE(SUM(CASE WHEN model_mismatch = 1 THEN 1 ELSE 0 END), 0)::bigint AS model_mismatch \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) \
               AND (LOWER(COALESCE(via, '')) = ANY($2::text[]) OR protocol = ANY($3::text[]) OR vm_id LIKE 'gemini:%') \
               AND created_at >= $4 \
             GROUP BY vm_id \
             ORDER BY requests DESC LIMIT 500",
            &[&key_ids, &GEMINI_VIA, &GEMINI_PROTOCOLS, &since_iso],
        )
        .await
        .unwrap_or_default();
    drop(c);
    let (_, index) = accounts_snapshot(&state, false).await;

    let by_model: Vec<Value> = by_model_rows
        .iter()
        .map(|r| {
            let model: Option<String> = r.try_get("model").ok().flatten();
            json!({
                "model": model,
                "requests": r.try_get::<_, i64>("requests").unwrap_or(0),
                "success": r.try_get::<_, i64>("success").unwrap_or(0),
                "input_tokens": r.try_get::<_, i64>("input_tokens").unwrap_or(0),
                "output_tokens": r.try_get::<_, i64>("output_tokens").unwrap_or(0),
                "cache_read_tokens": r.try_get::<_, i64>("cache_read_tokens").unwrap_or(0),
                "cost_usd": r.try_get::<_, f64>("cost_usd").unwrap_or(0.0),
                "model_mismatch": r.try_get::<_, i64>("model_mismatch").unwrap_or(0),
            })
        })
        .collect();

    struct SlotAgg {
        slot: Option<String>,
        account: Option<String>,
        requests: i64,
        success: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cost_usd: f64,
        model_mismatch: i64,
    }
    let mut slot_map: HashMap<String, SlotAgg> = HashMap::new();
    for r in &by_slot_rows {
        let vm_id: Option<String> = r.try_get("vm_id").ok().flatten();
        let via: Option<String> = r.try_get("via").ok().flatten();
        let s = canonical_slot_key(vm_id.as_deref(), via.as_deref()).and_then(|k| index.get(&k));
        let name = s
            .and_then(|e| e.slot.clone())
            .unwrap_or_else(|| "未分配".to_owned());
        let entry = slot_map.entry(name).or_insert_with(|| SlotAgg {
            slot: s.and_then(|e| e.slot.clone()),
            account: s.and_then(|e| e.email.clone()),
            requests: 0,
            success: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cost_usd: 0.0,
            model_mismatch: 0,
        });
        entry.requests += r.try_get::<_, i64>("requests").unwrap_or(0);
        entry.success += r.try_get::<_, i64>("success").unwrap_or(0);
        entry.input_tokens += r.try_get::<_, i64>("input_tokens").unwrap_or(0);
        entry.output_tokens += r.try_get::<_, i64>("output_tokens").unwrap_or(0);
        entry.cache_read_tokens += r.try_get::<_, i64>("cache_read_tokens").unwrap_or(0);
        entry.cost_usd += r.try_get::<_, f64>("cost_usd").unwrap_or(0.0);
        entry.model_mismatch += r.try_get::<_, i64>("model_mismatch").unwrap_or(0);
    }
    let mut by_slot_vec: Vec<SlotAgg> = slot_map.into_values().collect();
    by_slot_vec.sort_by(|a, b| b.requests.cmp(&a.requests));
    let by_slot: Vec<Value> = by_slot_vec
        .into_iter()
        .map(|s| {
            json!({
                "slot": s.slot,
                "account": s.account,
                "requests": s.requests,
                "success": s.success,
                "input_tokens": s.input_tokens,
                "output_tokens": s.output_tokens,
                "cache_read_tokens": s.cache_read_tokens,
                "cost_usd": s.cost_usd,
                "model_mismatch": s.model_mismatch,
            })
        })
        .collect();

    ok(json!({
        "range": range,
        "bound_keys": key_ids.len(),
        "by_model": by_model,
        "by_slot": by_slot,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_email_matches_node() {
        assert_eq!(
            mask_email("alice@example.com").as_deref(),
            Some("al***@example.com")
        );
        assert_eq!(mask_email("ab@x.io").as_deref(), Some("a***@x.io"));
        assert_eq!(mask_email("a@x.io").as_deref(), Some("a***@x.io"));
        assert_eq!(mask_email("plain").as_deref(), Some("p***"));
        assert_eq!(mask_email("  "), None);
    }

    #[test]
    fn gv_route_acl_matches_node() {
        assert!(gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/accounts",
            crate::GEMINI
        ));
        assert!(gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/logs",
            PanelRole::Admin
        ));
        assert!(!gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/bindings",
            crate::GEMINI
        ));
        assert!(gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/bindings",
            PanelRole::Admin
        ));
        assert!(gemini_viewer_route_allowed(
            "PUT",
            "/api/panel/gv/bindings",
            PanelRole::Admin
        ));
        assert!(!gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/accounts",
            crate::POOL
        ));
        assert!(!gemini_viewer_route_allowed(
            "GET",
            "/api/panel/gv/accounts",
            PanelRole::User
        ));
    }

    #[test]
    fn sanitize_viewer_payload_drops_plan_cost_and_supplier() {
        let payload = json!({
            "ok": true,
            "data": {
                "items": [{
                    "id": "vm-1",
                    "plan": "Claude Max 20x",
                    "supplier_id": "s1",
                    "estimate_5h": 10.0,
                    "actual_cost": 5.0,
                    "slot_code": "A1"
                }]
            }
        });
        let out = sanitize_viewer_payload(
            "/api/panel/vms",
            payload,
            Some(json!({"keys": 1})),
            None,
            false,
        );
        let item = &out["data"]["items"][0];
        assert_eq!(item["slot_code"], "A1");
        assert_eq!(item["plan_hidden"], true);
        assert!(item.get("plan").is_none());
        assert!(item.get("supplier_id").is_none());
        assert!(item.get("estimate_5h").is_none());
        assert!(item.get("actual_cost").is_none());
        assert_eq!(out["data"]["viewer_usage"]["keys"], 1);
    }

    #[tokio::test]
    async fn r26_gv_bindings_put_rejects_unreadable_bodies_without_writing() {
        use axum::body::to_bytes;
        use std::sync::Arc;
        use vm2_panel::PanelStateBuilder;
        use vm2_panel::config::PanelConfig;
        use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers};

        let settings = Arc::new(MemorySettings::new());
        let seeded = r#"{"alice":["key_alice"],"bob":["key_bob"]}"#;
        settings.put_raw(GEMINI_VIEWER_BINDINGS_KEY, seeded);
        let state = PanelStateBuilder::new(
            PanelConfig::default(),
            settings.clone(),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .build();
        let state = PanelState::new(state, settings.clone(), None);
        let before = settings.snapshot();

        // A valid bindings table just over the 64 KiB read limit (the R2 repro: 1,300 users).
        let users: Map<String, Value> = (0..1300)
            .map(|i| {
                (
                    format!("customer-{i:04}@example.com"),
                    json!([format!("key_{i:06}_abcdefgh")]),
                )
            })
            .collect();
        let oversized = serde_json::to_string(&json!({ "bindings": users })).unwrap();
        assert!(oversized.len() > 64 * 1024, "{}", oversized.len());

        for (raw, status, code) in [
            (oversized, StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"),
            (
                r#"{"bindings":"#.to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_json",
            ),
        ] {
            let res = gv_bindings_put(State(state.clone()), Body::from(raw)).await;
            assert_eq!(res.status(), status);
            let body: Value =
                serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"]["code"], code);
            assert_eq!(
                settings.snapshot(),
                before,
                "{code} must not write the table"
            );
        }

        // A readable empty object is an explicit clear, as in Node.
        let res = gv_bindings_put(State(state.clone()), Body::from(r#"{"bindings":{}}"#)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            settings
                .snapshot()
                .get(GEMINI_VIEWER_BINDINGS_KEY)
                .map(String::as_str),
            Some("{}")
        );
    }
}
