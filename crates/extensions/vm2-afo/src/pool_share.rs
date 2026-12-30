//! Read-only pool share links & panel-mode entry, ported 1:1 from `pool-share.mjs`.
//!
//! Public / X-Pool-Share routes (no panel session):
//! - `GET/HEAD /cc/pool-share`
//! - `GET/HEAD /cc/pool-enter`
//! - `GET  /api/panel/pool-share/data` (`X-Pool-Share`)
//! - `GET  /api/panel/pool-share/request?id=` (`X-Pool-Share`)
//! - `POST /api/panel/pool-share/session` (`X-Pool-Share`, mode=panel, single-use nonce)
//!
//! Authenticated routes (admin / super / master):
//! - `POST /api/panel/pool-share` (mint)
//! - `GET  /api/panel/pool-share/slots/:code`
//!
//! Admin-only routes (admin / master):
//! - `POST /api/panel/pool-share/revoke-all`
//! - `GET  /api/panel/pool-share/config`
//! - `PUT  /api/panel/pool-share/config`

use crate::gemini_viewer::numeric_compare;
use crate::pool_share_page::{POOL_ENTER_PAGE_HTML, POOL_SHARE_PAGE_HTML};
use crate::pool_viewer::{
    POOL_VIEWER_DEFAULT_USER, POOL_VIEWER_ROLE, POOL_VIEWER_USER_KEY, derive_pool_viewer_key,
    sign_pool_viewer_token,
};
use crate::security::{panel_cookie_secure, panel_session_cookie_with_max_age};
use crate::state::PanelState;
use axum::body::Body;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use http::{HeaderValue, StatusCode, header};
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex as AsyncMutex;
use vm2_panel::acl::PanelRole;
use vm2_panel::auth::{AuthContext, AuthMode, AuthOutcome, AuthRequest, authenticate};
use vm2_panel::body::read_json_body;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::jscompat_local::{iso_from_ms, js_trim, parse_iso_ms, random_bytes};
use vm2_panel::response::json;
use vm2_panel::usage::Query;

type HmacSha256 = Hmac<Sha256>;

pub const POOL_SHARE_PAGE_PATH: &str = "/cc/pool-share";
pub const POOL_ENTER_PAGE_PATH: &str = "/cc/pool-enter";
pub const POOL_SHARE_API: &str = "/api/panel/pool-share";
pub const POOL_VIEWER_SESSION_TTL_MS: i64 = 60 * 60_000;
const SCOPE_CACHE_MS: i64 = 60_000;
const POOL_CACHE_MS: i64 = 20_000;
/// Slot traffic aggregates 7 days of `usage_logs` (~4s on the production pool), so it is cached
/// apart from the 20s view: fresh for 1 min, then served stale while one background task reloads.
const TRAFFIC_FRESH_MS: i64 = 60_000;
const TRAFFIC_STALE_MS: i64 = 5 * 60_000;
/// After a failed load, wait before querying again so waiting callers do not retry one by one.
const TRAFFIC_RETRY_MS: i64 = 10_000;
pub const POOL_SHARE_TOKEN_HEADER: &str = "x-pool-share";
pub const POOL_SHARE_SECRET_KEY: &str = "pool_share.secret";
pub const POOL_SHARE_NOT_BEFORE_KEY: &str = "pool_share.not_before";
pub const POOL_SHARE_KEYS_KEY: &str = "pool_share.keys";
pub const POOL_SHARE_PUBLIC_BASE_KEY: &str = "pool_share.public_base";

const TOKEN_PREFIX: &str = "ps1";
const DEFAULT_TTL_S: i64 = 3600;
const MAX_TTL_S: i64 = 30 * 86_400;
const DEFAULT_PUBLIC_BASE: &str = "https://h1.claudify.top";
pub const DEFAULT_POOL_KEYS: &[&str] = &[
    "key_36b709b64ec7",
    "key_ced9ddfd1ffc",
    "key_1db5a2431987",
    "key_0097f3523ef3",
];
const DAY_MS: i64 = 86_400_000;
const MAX_GATEWAY_HOPS: usize = 6;
const TRACE_LIMIT: u32 = 60;
const TRACE_WINDOW_MS: i64 = 10 * 60_000;

static SLOT_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$").unwrap());
static KEY_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_\-:.]{1,128}$").unwrap());
static REQUEST_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.:-]{7,127}$").unwrap());
static PUBLIC_BASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://[^\s/]+$").unwrap());
static HOP_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-(\d{1,3})$").unwrap());
static SLOT_ROUTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/pool-share/slots/([^/]+)$").unwrap());

pub fn is_pool_share_path(path: &str) -> bool {
    path == POOL_SHARE_PAGE_PATH
        || path == POOL_ENTER_PAGE_PATH
        || path == POOL_SHARE_API
        || path.starts_with("/api/panel/pool-share/")
}

// ---------------------------------------------------------------------------
// Token signing & verification (`ps1.<b64u>.<b64u hmac-sha256>`)

fn hmac_bytes(secret: &str, data: &str) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(data.as_bytes());
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

pub fn sign_share_token(payload: &Value, secret: &str) -> String {
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default());
    let sig = URL_SAFE_NO_PAD.encode(hmac_bytes(secret, &format!("{TOKEN_PREFIX}.{body}")));
    format!("{TOKEN_PREFIX}.{body}.{sig}")
}

#[derive(Debug)]
pub enum ShareVerifyResult {
    Ok(Value),
    Err(&'static str),
}

pub fn verify_share_token(
    token: &str,
    secret: &str,
    now_ms: i64,
    not_before_ms: i64,
) -> ShareVerifyResult {
    if secret.is_empty() {
        return ShareVerifyResult::Err("invalid");
    }
    let parts: Vec<&str> = js_trim(token).split('.').collect();
    if parts.len() != 3 || parts[0] != TOKEN_PREFIX {
        return ShareVerifyResult::Err("invalid");
    }
    let want = hmac_bytes(secret, &format!("{}.{}", parts[0], parts[1]));
    let Ok(got) = URL_SAFE_NO_PAD.decode(parts[2]) else {
        return ShareVerifyResult::Err("invalid");
    };
    if got.len() != want.len() || !bool::from(got.as_slice().ct_eq(want.as_slice())) {
        return ShareVerifyResult::Err("invalid");
    }
    let Ok(raw_body) = URL_SAFE_NO_PAD.decode(parts[1]) else {
        return ShareVerifyResult::Err("invalid");
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&raw_body) else {
        return ShareVerifyResult::Err("invalid");
    };
    let Some(obj) = payload.as_object() else {
        return ShareVerifyResult::Err("invalid");
    };
    if obj.get("v").and_then(Value::as_i64) != Some(1) {
        return ShareVerifyResult::Err("invalid");
    }
    let Some(exp) = obj
        .get("exp")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
    else {
        return ShareVerifyResult::Err("invalid");
    };
    let Some(iat) = obj
        .get("iat")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
    else {
        return ShareVerifyResult::Err("invalid");
    };
    if (exp * 1000.0) as i64 <= now_ms {
        return ShareVerifyResult::Err("expired");
    }
    if not_before_ms > 0 && ((iat * 1000.0) as i64) < not_before_ms {
        return ShareVerifyResult::Err("revoked");
    }
    ShareVerifyResult::Ok(payload)
}

// ---------------------------------------------------------------------------
// Projections

fn num_opt(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) if !s.trim().is_empty() => {
            s.trim().parse::<f64>().ok().filter(|x| x.is_finite())
        }
        _ => None,
    }
}

fn num_json(v: Option<&Value>) -> Value {
    match num_opt(v) {
        Some(n) if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 => {
            Value::from(n as i64)
        }
        Some(n) => Value::from(n),
        None => Value::Null,
    }
}

fn iso_opt(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(|x| Value::String(iso_from_ms(x as i64)))
            .unwrap_or(Value::Null),
        Some(Value::String(s)) if !s.is_empty() => parse_iso_ms(s)
            .map(|ms| Value::String(iso_from_ms(ms)))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| match x {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pct(v: Option<&Value>) -> Value {
    let Some(n) = num_opt(v) else {
        return Value::Null;
    };
    let p = ((n * 1000.0).round() / 10.0).clamp(0.0, 100.0);
    if p.fract() == 0.0 {
        Value::from(p as i64)
    } else {
        Value::from(p)
    }
}

pub fn claude_plan_label(vm: &Value) -> Option<&'static str> {
    let tier = vm
        .get("rate_limit_tier")
        .or_else(|| vm.pointer("/verified_subscription/rate_limit_tier"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if tier.contains("max_20x") {
        return Some("Claude Max 20x");
    }
    if tier.contains("max_5x") {
        return Some("Claude Max 5x");
    }
    let sub = vm
        .get("subscription_type")
        .or_else(|| vm.pointer("/verified_subscription/subscription_type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match sub.as_str() {
        "max" => return Some("Claude Max"),
        "pro" => return Some("Claude Pro"),
        "team" => return Some("Claude Team"),
        "enterprise" => return Some("Claude Enterprise"),
        _ => {}
    }
    let acct = vm
        .get("account_tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match acct.as_str() {
        "max" => Some("Claude Max"),
        "pro" => Some("Claude Pro"),
        _ => None,
    }
}

const DEAD_REASONS: &[&str] = &[
    "auth_dead",
    "permanent_ban",
    "oauth_revoked",
    "revoked",
    "banned",
];
const OFFLINE_REASONS: &[&str] = &["offline", "disabled"];

pub fn claude_state(vm: &Value, now_ms: i64) -> &'static str {
    let reasons = str_list(vm.get("unavailable_reasons"));
    if reasons.iter().any(|r| DEAD_REASONS.contains(&r.as_str()))
        || vm.pointer("/lifecycle/state").and_then(Value::as_str) == Some("quarantined")
    {
        return "invalid";
    }
    if reasons
        .iter()
        .any(|r| OFFLINE_REASONS.contains(&r.as_str()))
    {
        return "offline";
    }
    let limited = vm.get("status_5h").and_then(Value::as_str) == Some("rejected")
        || vm.get("status_7d").and_then(Value::as_str) == Some("rejected")
        || num_opt(vm.get("utilization_5h")).unwrap_or(0.0) >= 1.0
        || num_opt(vm.get("utilization_7d")).unwrap_or(0.0) >= 1.0;
    let cooldown = vm
        .get("cooldown_until")
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
        .is_some_and(|t| t > now_ms);
    if vm.get("availability_state").and_then(Value::as_str) == Some("available")
        && vm.get("schedulable").and_then(Value::as_bool) != Some(false)
    {
        return if limited { "limited" } else { "available" };
    }
    if limited || cooldown {
        return "limited";
    }
    if vm.get("schedule_state").and_then(Value::as_str) == Some("off") {
        return "paused";
    }
    "unavailable"
}

pub fn gemini_state(env: &Value) -> &'static str {
    let reasons = str_list(env.get("unavailable_reasons"));
    let status = env.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "banned" || reasons.iter().any(|r| DEAD_REASONS.contains(&r.as_str())) {
        return "invalid";
    }
    if status == "disabled"
        || reasons
            .iter()
            .any(|r| OFFLINE_REASONS.contains(&r.as_str()))
    {
        return "offline";
    }
    if env.pointer("/quota_status/state").and_then(Value::as_str) == Some("exhausted") {
        return "limited";
    }
    if env.get("availability_state").and_then(Value::as_str) == Some("available")
        || status == "ready"
    {
        return if env.get("schedulable").and_then(Value::as_bool) == Some(false) {
            "paused"
        } else {
            "available"
        };
    }
    "unavailable"
}

#[derive(Clone, Debug, Default)]
pub struct SlotTraffic {
    pub requests_24h: i64,
    pub success_24h: i64,
    pub requests_7d: i64,
    pub last_success_at: Option<String>,
    pub hourly: [i64; 24],
    pub hourly_ok: [i64; 24],
}

impl SlotTraffic {
    fn to_json(&self) -> Value {
        json!({
            "requests_24h": self.requests_24h,
            "success_24h": self.success_24h,
            "requests_7d": self.requests_7d,
            "last_success_at": self.last_success_at,
            "hourly": self.hourly,
            "hourly_ok": self.hourly_ok,
        })
    }
}

pub fn codex_plan_label(vm: &Value) -> Option<&'static str> {
    let plan = vm
        .get("chatgpt_plan_type")
        .or_else(|| vm.get("plan_type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match plan.as_str() {
        "pro" => Some("ChatGPT Pro"),
        "plus" => Some("ChatGPT Plus"),
        "team" => Some("ChatGPT Team"),
        "enterprise" => Some("ChatGPT Enterprise"),
        "free" => Some("ChatGPT Free"),
        _ => None,
    }
}

pub fn project_codex_slot(vm: &Value, traffic: &SlotTraffic, now_ms: i64) -> Value {
    json!({
        "slot": vm.get("slot_code").cloned().unwrap_or(Value::Null),
        "platform": "openai",
        "plan": codex_plan_label(vm),
        "state": claude_state(vm, now_ms),
        "usage": {
            "h5": { "pct": pct(vm.get("utilization_5h")), "reset_at": iso_opt(vm.get("reset_5h")) },
            "d7": { "pct": pct(vm.get("utilization_7d")), "reset_at": iso_opt(vm.get("reset_7d")) },
        },
        "quota": null,
        "loaded_at": iso_opt(vm.get("created_at")),
        "traffic": traffic.to_json(),
    })
}

pub fn project_claude_slot(vm: &Value, traffic: &SlotTraffic, now_ms: i64) -> Value {
    json!({
        "slot": vm.get("slot_code").cloned().unwrap_or(Value::Null),
        "platform": "claude",
        "plan": claude_plan_label(vm),
        "state": claude_state(vm, now_ms),
        "usage": {
            "h5": { "pct": pct(vm.get("utilization_5h")), "reset_at": iso_opt(vm.get("reset_5h")) },
            "d7": { "pct": pct(vm.get("utilization_7d")), "reset_at": iso_opt(vm.get("reset_7d")) },
        },
        "quota": null,
        "loaded_at": iso_opt(vm.get("created_at")),
        "traffic": traffic.to_json(),
    })
}

pub fn project_gemini_env(env: &Value, traffic: &SlotTraffic) -> Value {
    let q = env.get("quota_status").and_then(Value::as_object);
    let plan = env
        .pointer("/account/plan")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let quota_json = match q {
        Some(qo) => json!({
            "state": qo.get("state").cloned().unwrap_or(Value::Null),
            "model_count": num_json(qo.get("model_count")),
            "available_count": num_json(qo.get("available_count")),
            "reset_at": iso_opt(qo.get("reset_at")),
        }),
        None => Value::Null,
    };
    json!({
        "slot": env.get("slot_code").cloned().unwrap_or(Value::Null),
        "platform": "gemini",
        "plan": plan,
        "state": gemini_state(env),
        "usage": null,
        "quota": quota_json,
        "loaded_at": iso_opt(env.get("created_at")),
        "traffic": traffic.to_json(),
    })
}

fn state_order(s: &str) -> u8 {
    match s {
        "available" => 0,
        "limited" => 1,
        "paused" => 2,
        "unavailable" => 3,
        "offline" => 4,
        "invalid" => 5,
        _ => 9,
    }
}

fn sort_slots(list: &mut [Value]) {
    list.sort_by(|a, b| {
        let sa = state_order(a.get("state").and_then(Value::as_str).unwrap_or(""));
        let sb = state_order(b.get("state").and_then(Value::as_str).unwrap_or(""));
        sa.cmp(&sb)
            .then_with(|| {
                let ta = a
                    .pointer("/traffic/requests_24h")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tb = b
                    .pointer("/traffic/requests_24h")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                tb.cmp(&ta)
            })
            .then_with(|| {
                let ca = a.get("slot").and_then(Value::as_str).unwrap_or("");
                let cb = b.get("slot").and_then(Value::as_str).unwrap_or("");
                numeric_compare(ca, cb)
            })
    });
}

fn summarize(list: &[Value]) -> Value {
    let mut counts: HashMap<&str, i64> = HashMap::new();
    let mut req_24h = 0i64;
    let mut ok_24h = 0i64;
    for s in list {
        if let Some(st) = s.get("state").and_then(Value::as_str) {
            *counts.entry(st).or_insert(0) += 1;
        }
        req_24h += s
            .pointer("/traffic/requests_24h")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        ok_24h += s
            .pointer("/traffic/success_24h")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }
    json!({
        "total": list.len(),
        "available": counts.get("available").copied().unwrap_or(0),
        "limited": counts.get("limited").copied().unwrap_or(0),
        "paused": counts.get("paused").copied().unwrap_or(0),
        "unavailable": counts.get("unavailable").copied().unwrap_or(0),
        "offline": counts.get("offline").copied().unwrap_or(0),
        "invalid": counts.get("invalid").copied().unwrap_or(0),
        "requests_24h": req_24h,
        "success_24h": ok_24h,
    })
}

pub fn build_pool_view(
    vms: &[Value],
    envs: &[Value],
    traffic: &HashMap<String, SlotTraffic>,
    now_ms: i64,
) -> Value {
    let mut claude = Vec::new();
    let mut codex = Vec::new();
    for vm in vms {
        let Some(id) = vm
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if vm
            .get("slot_code")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
        {
            continue;
        }
        let Some(t) = traffic.get(id) else {
            continue;
        };
        match vm.get("platform").and_then(Value::as_str).unwrap_or("") {
            "" | "anthropic" => claude.push(project_claude_slot(vm, t, now_ms)),
            "openai" => codex.push(project_codex_slot(vm, t, now_ms)),
            _ => continue,
        }
    }
    let mut gemini = Vec::new();
    for env in envs {
        let Some(raw_id) = env
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if env
            .get("slot_code")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
        {
            continue;
        }
        let id = format!(
            "gemini:{}",
            raw_id.strip_prefix("gemini:").unwrap_or(raw_id)
        );
        let Some(t) = traffic.get(&id) else {
            continue;
        };
        gemini.push(project_gemini_env(env, t));
    }
    sort_slots(&mut claude);
    sort_slots(&mut codex);
    sort_slots(&mut gemini);
    let claude_summary = summarize(&claude);
    let codex_summary = summarize(&codex);
    let gemini_summary = summarize(&gemini);
    json!({
        "generated_at": iso_from_ms(now_ms),
        "window": { "traffic": "24h", "membership": "7d" },
        "summary": { "claude": claude_summary, "codex": codex_summary, "gemini": gemini_summary },
        "claude": claude,
        "codex": codex,
        "gemini": gemini,
    })
}

pub fn normalize_platforms(raw: Option<&Value>) -> Option<Vec<String>> {
    let arr = raw?.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for v in arr {
        let Some(s) = v.as_str() else {
            continue;
        };
        let norm = match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => "claude",
            "openai" | "codex" | "gpt" => "openai",
            "gemini" | "google" => "gemini",
            _ => continue,
        };
        if seen.insert(norm) {
            out.push(norm.to_owned());
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

pub fn normalize_key_ids(raw: Option<&Value>) -> Vec<String> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for v in arr {
        let s = match v {
            Value::String(s) => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if KEY_ID_RE.is_match(&s) && seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

pub fn request_id_candidates(raw: Option<&str>) -> Vec<String> {
    let id = js_trim(raw.unwrap_or(""));
    if !REQUEST_ID_RE.is_match(id) {
        return Vec::new();
    }
    let base = HOP_SUFFIX_RE.replace(id, "").to_string();
    let mut out = vec![id.to_owned()];
    if REQUEST_ID_RE.is_match(&base) {
        if !out.contains(&base) {
            out.push(base.clone());
        }
        for n in 2..=MAX_GATEWAY_HOPS {
            let cand = format!("{base}-{n}");
            if !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    out
}

fn hop_number(request_id: &str) -> i64 {
    HOP_SUFFIX_RE
        .captures(request_id)
        .and_then(|c| c[1].parse::<i64>().ok())
        .unwrap_or(1)
}

fn attempt_outcome(action: Option<&str>, terminal: Option<&str>) -> &'static str {
    if action == Some("complete") || terminal == Some("verified") {
        return "answered";
    }
    if action == Some("switch") || terminal == Some("switch") {
        return "switched";
    }
    "failed"
}

pub fn project_trace_hop(row: &Value) -> Value {
    let request_id = row.get("requestId").and_then(Value::as_str).unwrap_or("");
    let chain = row
        .get("providerChain")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let attempts: Vec<Value> = chain
        .iter()
        .enumerate()
        .map(|(i, a)| {
            json!({
                "attempt": num_opt(a.get("attemptNumber")).map(|n| n as i64).unwrap_or((i + 1) as i64),
                "slot": a.get("vmCode").and_then(Value::as_str).filter(|s| !s.is_empty()),
                "status": num_json(a.get("upstreamStatus")),
                "outcome": attempt_outcome(
                    a.get("action").and_then(Value::as_str),
                    a.get("terminalState").and_then(Value::as_str),
                ),
            })
        })
        .collect();
    json!({
        "request_id": request_id,
        "hop": hop_number(request_id),
        "created_at": iso_opt(row.get("createdAt")),
        "model": row.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()),
        "response_model": row.get("actualResponseModel").and_then(Value::as_str).filter(|s| !s.is_empty()),
        "status": num_json(row.get("statusCode")),
        "duration_ms": num_json(row.get("durationMs")),
        "first_token_ms": num_json(row.get("ttftMs")),
        "slot": row.get("vmCode").and_then(Value::as_str).filter(|s| !s.is_empty()),
        "usage": {
            "input": num_opt(row.get("inputTokens")).map(|n| n as i64).unwrap_or(0),
            "output": num_opt(row.get("outputTokens")).map(|n| n as i64).unwrap_or(0),
            "cache_read": num_opt(row.get("cacheReadInputTokens")).map(|n| n as i64).unwrap_or(0),
            "cache_write": num_opt(row.get("cacheCreationInputTokens")).map(|n| n as i64).unwrap_or(0),
        },
        "attempts": attempts,
    })
}

// ---------------------------------------------------------------------------
// PoolShareState (in-process caches, single-use nonces, trace budgets)

#[derive(Clone, Default)]
pub struct PoolViewerScope {
    pub keys: Vec<String>,
    pub vm_ids: HashSet<String>,
    /// Canonical platform (`claude` | `openai` | `gemini`) per visible slot/env ID so live
    /// `/api/panel/pool/stream` SSE filtering can enforce token `pl` restrictions synchronously.
    pub vm_platforms: HashMap<String, String>,
}

type InvCacheEntry = (i64, Vec<Value>, Vec<Value>);
type TrafficMap = Arc<HashMap<String, SlotTraffic>>;

struct TrafficSnapshot {
    at_ms: i64,
    keys: Vec<String>,
    map: TrafficMap,
}

#[derive(Debug)]
enum TrafficLookup {
    Fresh(TrafficMap),
    Stale(TrafficMap),
    Miss,
}

#[derive(Default)]
pub struct PoolShareState {
    pool_cache: Mutex<Option<(i64, Value)>>,
    /// Lets one caller build an expired pool view while the others wait for its result.
    pool_build_lock: AsyncMutex<()>,
    traffic_cache: Mutex<Option<TrafficSnapshot>>,
    traffic_failed_at_ms: AtomicI64,
    /// Single-flight guard for the slot traffic aggregate.
    traffic_load_lock: AsyncMutex<()>,
    inv_cache: Mutex<Option<InvCacheEntry>>,
    scope_cache: Mutex<Option<(i64, u64, PoolViewerScope)>>,
    used_nonces: Mutex<HashMap<String, i64>>,
    trace_budget: Mutex<HashMap<String, (i64, u32)>>,
    not_before_ms: AtomicI64,
    /// Monotonic epoch bumped on every config change/invalidation so a slow scope query started
    /// before config narrowing can NEVER overwrite the newer scope/cache (`P1-6`).
    scope_epoch: AtomicU64,
    /// Timestamp of the last committed live viewer scope snapshot so SSE detects staleness.
    scope_loaded_at_ms: AtomicI64,
    /// Single-flight flag preventing concurrent background SSE scope refreshes.
    scope_refreshing: AtomicBool,
    /// Consecutive scope refresh failure count for bounded exponential backoff (`P1-7 / N3`).
    scope_fail_streak: AtomicU32,
    /// Earliest timestamp (`ms`) when the next background scope refresh may run after failure (`P1-7 / N3`).
    scope_next_retry_at_ms: AtomicI64,
    /// `true` while a peer/local scope invalidation has not yet committed a fresh reload (`P1-J`).
    /// While `true`, viewer SSE streams are suspended fail-closed (never serving old live IDs).
    scope_dirty: AtomicBool,
    /// Monotonic cutoff invalidation generation (`P1-5 / P1-J`): bumped on every peer `revoke-all`
    /// notification or failed cutoff DB read. A cutoff read started at `gen_before` may ONLY
    /// clear suspension when `cutoff_clean_gen` catches up to `cutoff_gen`!
    cutoff_gen: AtomicU64,
    /// Highest `cutoff_gen` for which a cutoff DB read has succeeded (`cutoff_clean_gen < cutoff_gen`
    /// means cutoff is dirty/suspended fail-closed).
    cutoff_clean_gen: AtomicU64,
    /// Single-flight flag preventing overlapping cutoff retry loops (`P1-J`).
    cutoff_retrying: AtomicBool,
    /// Live visible VM IDs for active `pool_viewer` SSE subscribers (updated on scope load &
    /// `PUT /api/panel/pool-share/config` so open SSE streams reflect narrowed scope immediately).
    live_viewer_vm_ids: RwLock<Arc<HashSet<String>>>,
    /// Canonical platform (`claude` | `openai` | `gemini`) per VM/env ID for SSE `pl` filtering.
    live_viewer_vm_platforms: RwLock<Arc<HashMap<String, String>>>,
    /// Serializes concurrent `revoke-all` writes in-process (complementing PG `GREATEST` upsert).
    revoke_lock: AsyncMutex<()>,
}

impl PoolShareState {
    pub fn new() -> Self {
        Self::default()
    }

    fn cached_pool_view(&self, now_ms: i64) -> Option<Value> {
        let cache = self.pool_cache.lock();
        let (at, view) = cache.as_ref()?;
        (now_ms - at < POOL_CACHE_MS).then(|| view.clone())
    }

    /// A snapshot only answers for the exact key set it was loaded with, so narrowing the pool
    /// keys never serves traffic of the removed ones.
    fn lookup_traffic(&self, keys: &[String], now_ms: i64) -> TrafficLookup {
        let cache = self.traffic_cache.lock();
        let Some(snap) = cache.as_ref().filter(|s| s.keys == keys) else {
            return TrafficLookup::Miss;
        };
        match now_ms - snap.at_ms {
            age if age < TRAFFIC_FRESH_MS => TrafficLookup::Fresh(snap.map.clone()),
            age if age < TRAFFIC_STALE_MS => TrafficLookup::Stale(snap.map.clone()),
            _ => TrafficLookup::Miss,
        }
    }

    /// Record a load result. A failure keeps the previous snapshot and starts the retry delay.
    fn store_traffic(
        &self,
        keys: &[String],
        now_ms: i64,
        loaded: Option<HashMap<String, SlotTraffic>>,
    ) -> TrafficMap {
        let Some(map) = loaded.map(Arc::new) else {
            self.traffic_failed_at_ms.store(now_ms, Ordering::Release);
            return TrafficMap::default();
        };
        self.traffic_failed_at_ms.store(0, Ordering::Release);
        *self.traffic_cache.lock() = Some(TrafficSnapshot {
            at_ms: now_ms,
            keys: keys.to_vec(),
            map: map.clone(),
        });
        map
    }

    fn traffic_retry_blocked(&self, now_ms: i64) -> bool {
        now_ms - self.traffic_failed_at_ms.load(Ordering::Acquire) < TRAFFIC_RETRY_MS
    }

    pub fn current_not_before_ms(&self) -> i64 {
        self.not_before_ms.load(Ordering::Acquire)
    }

    pub fn advance_not_before_ms(&self, ms: i64) {
        self.not_before_ms.fetch_max(ms, Ordering::AcqRel);
    }

    pub fn current_scope_epoch(&self) -> u64 {
        self.scope_epoch.load(Ordering::Acquire)
    }

    pub fn is_scope_dirty(&self) -> bool {
        self.scope_dirty.load(Ordering::Acquire)
    }

    pub fn current_cutoff_gen(&self) -> u64 {
        self.cutoff_gen.load(Ordering::Acquire)
    }

    pub fn is_cutoff_dirty(&self) -> bool {
        self.cutoff_clean_gen.load(Ordering::Acquire) < self.cutoff_gen.load(Ordering::Acquire)
    }

    /// Bump `cutoff_gen` so `is_cutoff_dirty()` immediately becomes `true` and any in-flight
    /// earlier cutoff read (`gen_before < returned_gen`) CANNOT clear suspension (`P1-5 / P1-J`).
    pub fn mark_cutoff_dirty(&self) -> u64 {
        self.cutoff_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Attempt to clear cutoff suspension using a DB read started at `gen_before` (`P1-5 / P1-J`).
    /// Returns `true` ONLY if `gen_before` still matches the current `cutoff_gen` (meaning no
    /// newer peer revoke/invalidation arrived while the read was in flight).
    pub fn try_clear_cutoff_dirty(&self, gen_before: u64) -> bool {
        let cur = self.cutoff_gen.load(Ordering::Acquire);
        if gen_before < cur {
            return false;
        }
        self.cutoff_clean_gen
            .fetch_max(gen_before, Ordering::AcqRel);
        self.cutoff_clean_gen.load(Ordering::Acquire) >= self.cutoff_gen.load(Ordering::Acquire)
    }

    pub fn try_begin_cutoff_retry(&self) -> bool {
        !self.cutoff_retrying.swap(true, Ordering::AcqRel)
    }

    pub fn end_cutoff_retry(&self) {
        self.cutoff_retrying.store(false, Ordering::Release);
    }

    /// Bump scope epoch, mark live scope dirty, clear `live_viewer_vm_ids`, and clear cached
    /// pool/scope snapshots atomically so any in-flight slower scope query started at an earlier
    /// epoch is rejected on completion AND open SSE streams immediately stop serving old IDs
    /// (`P1-6` / `P1-J`).
    pub fn bump_scope_epoch(&self) -> u64 {
        let next = self.scope_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.scope_dirty.store(true, Ordering::Release);
        self.scope_fail_streak.store(0, Ordering::Release);
        self.scope_next_retry_at_ms.store(0, Ordering::Release);
        *self.live_viewer_vm_ids.write() = Arc::new(HashSet::new());
        *self.live_viewer_vm_platforms.write() = Arc::new(HashMap::new());
        *self.pool_cache.lock() = None;
        *self.scope_cache.lock() = None;
        self.scope_loaded_at_ms.store(0, Ordering::Release);
        next
    }

    pub fn is_scope_expired(&self, now_ms: i64) -> bool {
        let loaded = self.scope_loaded_at_ms.load(Ordering::Acquire);
        loaded <= 0 || now_ms - loaded >= SCOPE_CACHE_MS
    }

    /// Single-flight + bounded backoff gate for background SSE scope refresh (`P1-7 / N3`).
    pub fn try_begin_bg_refresh(&self, now_ms: i64) -> bool {
        let next_at = self.scope_next_retry_at_ms.load(Ordering::Acquire);
        if next_at > 0 && now_ms < next_at {
            return false;
        }
        !self.scope_refreshing.swap(true, Ordering::AcqRel)
    }

    pub fn end_bg_refresh(&self) {
        self.scope_refreshing.store(false, Ordering::Release);
    }

    /// Record a failed scope reload and compute bounded exponential backoff (`200ms..10_000ms`,
    /// `P1-7 / N3`) so consecutive failures with a connected viewer never spin in a tight loop.
    pub fn record_scope_refresh_failure(&self, now_ms: i64) -> i64 {
        let streak = self.scope_fail_streak.fetch_add(1, Ordering::AcqRel);
        let delay_ms = (200_i64 << streak.min(6)).min(10_000);
        self.scope_next_retry_at_ms
            .store(now_ms.saturating_add(delay_ms), Ordering::Release);
        delay_ms
    }

    pub fn scope_next_retry_at_ms(&self) -> i64 {
        self.scope_next_retry_at_ms.load(Ordering::Acquire)
    }

    /// Commit a loaded scope ONLY if `scope_epoch` still equals `start_epoch` (`P1-6`).
    /// Returns `true` if committed, `false` if a newer config change invalidated `start_epoch`.
    pub fn try_commit_scope(&self, start_epoch: u64, now_ms: i64, scope: PoolViewerScope) -> bool {
        let mut cache = self.scope_cache.lock();
        if self.scope_epoch.load(Ordering::Acquire) != start_epoch {
            return false;
        }
        *self.live_viewer_vm_ids.write() = Arc::new(scope.vm_ids.clone());
        *self.live_viewer_vm_platforms.write() = Arc::new(scope.vm_platforms.clone());
        self.scope_loaded_at_ms.store(now_ms, Ordering::Release);
        self.scope_dirty.store(false, Ordering::Release);
        self.scope_fail_streak.store(0, Ordering::Release);
        self.scope_next_retry_at_ms.store(0, Ordering::Release);
        *cache = Some((now_ms, start_epoch, scope));
        true
    }

    pub fn current_live_viewer_vm_ids(&self) -> Arc<HashSet<String>> {
        Arc::clone(&*self.live_viewer_vm_ids.read())
    }

    pub fn set_live_viewer_vm_ids(&self, ids: HashSet<String>) {
        *self.live_viewer_vm_ids.write() = Arc::new(ids);
    }

    pub fn current_live_viewer_vm_platforms(&self) -> Arc<HashMap<String, String>> {
        Arc::clone(&*self.live_viewer_vm_platforms.read())
    }

    pub fn set_live_viewer_vm_platforms(&self, map: HashMap<String, String>) {
        *self.live_viewer_vm_platforms.write() = Arc::new(map);
    }

    fn consume_nonce(&self, nonce: &str, exp_s: i64, now_ms: i64) -> bool {
        if nonce.is_empty() {
            return false;
        }
        let mut guard = self.used_nonces.lock();
        guard.retain(|_, exp| *exp * 1000 >= now_ms);
        if guard.contains_key(nonce) {
            return false;
        }
        guard.insert(nonce.to_owned(), exp_s);
        true
    }

    fn trace_allowed(&self, nonce: &str, now_ms: i64) -> bool {
        let mut guard = self.trace_budget.lock();
        guard.retain(|_, (start, _)| now_ms - *start <= TRACE_WINDOW_MS);
        let entry = guard.entry(nonce.to_owned()).or_insert((now_ms, 0));
        entry.1 += 1;
        entry.1 <= TRACE_LIMIT
    }
}

// ---------------------------------------------------------------------------
// Settings / DB helpers

pub async fn get_or_create_secret(state: &PanelState) -> Option<String> {
    if let Ok(Some(Value::String(s))) = state.plugin.settings.get(POOL_SHARE_SECRET_KEY).await {
        if s.len() >= 32 {
            return Some(s);
        }
    }
    let fresh = URL_SAFE_NO_PAD.encode(random_bytes::<32>());
    let now_iso = iso_from_ms(state.now());
    let _ = state
        .plugin
        .settings
        .set(
            POOL_SHARE_SECRET_KEY,
            &Value::String(fresh.clone()),
            &now_iso,
        )
        .await;
    // Re-read in case another instance raced us.
    match state.plugin.settings.get(POOL_SHARE_SECRET_KEY).await {
        Ok(Some(Value::String(s))) if s.len() >= 32 => Some(s),
        _ => Some(fresh),
    }
}

/// Read `pool_share.not_before` from durable settings, propagating DB read errors (`P1-5 / P1-J`).
///
/// Captures `gen_before = current_cutoff_gen()` BEFORE issuing the DB read; a read started before
/// a peer revoke invalidation (`gen_before < current_cutoff_gen()`) can NEVER clear suspension or
/// stop retry! On DB error, bumps `cutoff_gen`, suspends stateless SSE viewers fail-closed, and
/// schedules bounded retries until a post-invalidation read succeeds.
pub async fn get_not_before_ms_checked(state: &PanelState) -> Result<i64, String> {
    let gen_before = state.plugin.pool_share.current_cutoff_gen();
    match state.plugin.settings.get(POOL_SHARE_NOT_BEFORE_KEY).await {
        Ok(val) => {
            let db = match val {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            };
            if db > 0 {
                state.plugin.pool_share.advance_not_before_ms(db);
            }
            if !state.plugin.pool_share.try_clear_cutoff_dirty(gen_before) {
                // P1-5: A peer revoke arrived while this read was in flight! Keep suspension
                // active and ensure retry continues for the newer generation.
                spawn_cutoff_retry(state.clone());
                return Err("pool_share_cutoff_superseded_by_invalidation".to_owned());
            }
            Ok(db.max(
                state
                    .plugin
                    .pool_share
                    .not_before_ms
                    .load(Ordering::Acquire),
            ))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "[pool-share] failed to read pool_share.not_before; marking cutoff dirty and failing closed"
            );
            state.plugin.pool_share.mark_cutoff_dirty();
            state.pool_stream.notify_seat_change();
            spawn_cutoff_retry(state.clone());
            Err(format!("pool_share_cutoff_read_failed: {e}"))
        }
    }
}

/// Schedule a bounded single-flight retry loop to recover `pool_share.not_before` after a DB read
/// failure or superseded read (`P1-5 / P1-J`). Leaves cutoff dirty if all attempts fail so viewers
/// remain suspended fail-closed until a later post-invalidation read succeeds.
pub fn spawn_cutoff_retry(state: PanelState) {
    if !state.plugin.pool_share.try_begin_cutoff_retry() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        state.plugin.pool_share.end_cutoff_retry();
        return;
    };
    handle.spawn(async move {
        struct RetryGuard(PanelState);
        impl Drop for RetryGuard {
            fn drop(&mut self) {
                self.0.plugin.pool_share.end_cutoff_retry();
            }
        }
        let _guard = RetryGuard(state.clone());
        let delays_ms = [50u64, 150, 300, 750, 1500, 3000];
        for delay in delays_ms {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            if !state.plugin.pool_share.is_cutoff_dirty() {
                break;
            }
            if get_not_before_ms_checked(&state).await.is_ok() {
                state.pool_stream.notify_seat_change();
                if !state.plugin.pool_share.is_cutoff_dirty() {
                    break;
                }
            }
        }
    });
}

/// Schedule a single-flight background SSE scope refresh with bounded exponential backoff on
/// failures (`P1-7 / N3`). Enforces viewer policies BEFORE releasing the single-flight flag so
/// consecutive DB failures can NEVER recursively spin with zero delay!
pub fn schedule_viewer_scope_refresh(state: &PanelState) -> bool {
    let now = state.now();
    if !state.plugin.pool_share.try_begin_bg_refresh(now) {
        return false;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        state.plugin.pool_share.end_bg_refresh();
        return false;
    };
    let st = state.clone();
    handle.spawn(async move {
        struct BgGuard(PanelState);
        impl Drop for BgGuard {
            fn drop(&mut self) {
                self.0.plugin.pool_share.end_bg_refresh();
            }
        }
        let _guard = BgGuard(st.clone());
        let _ = pool_viewer_scope(&st).await;
        // P1-7 / N3: Enforce policies BEFORE dropping `_guard` (which clears `scope_refreshing`),
        // so synchronous policy re-evaluation during enforcement cannot immediately respawn!
        st.pool_stream.notify_seat_change();
        if !st.plugin.pool_share.is_scope_dirty() {
            st.pool_stream.notify_seat_change();
        }
    });
    true
}

pub async fn get_not_before_ms(state: &PanelState) -> i64 {
    get_not_before_ms_checked(state).await.unwrap_or_else(|_| {
        state
            .plugin
            .pool_share
            .not_before_ms
            .load(Ordering::Acquire)
    })
}

pub async fn get_pool_keys(state: &PanelState) -> Vec<String> {
    if let Ok(Some(raw)) = state.plugin.settings.get(POOL_SHARE_KEYS_KEY).await {
        let keys = normalize_key_ids(Some(&raw));
        if !keys.is_empty() {
            return keys;
        }
    }
    DEFAULT_POOL_KEYS.iter().map(|s| (*s).to_owned()).collect()
}

async fn get_public_base(state: &PanelState) -> String {
    if let Ok(Some(Value::String(v))) = state.plugin.settings.get(POOL_SHARE_PUBLIC_BASE_KEY).await
    {
        let s = v.trim().trim_end_matches('/');
        if PUBLIC_BASE_RE.is_match(s) {
            return s.to_owned();
        }
    }
    DEFAULT_PUBLIC_BASE.to_owned()
}

/// `poolViewerScope()`: cached 60s scope of keys + 7-day vm_ids that answered them.
///
/// P1-6: Versioned by `PoolShareState::scope_epoch` so a slow PG scope query started before
/// `PUT /api/panel/pool-share/config` narrows the keys can NEVER overwrite the newer scope or
/// cache when it finishes later.
pub async fn pool_viewer_scope(state: &PanelState) -> PoolViewerScope {
    for _attempt in 0..2 {
        let now = state.now();
        let start_epoch = state.plugin.pool_share.current_scope_epoch();
        // P1-7 / N3: Never serve a cached snapshot while `scope_dirty` is true (prevents
        // cache-only spin loop when a dirty write races a cached read!).
        if !state.plugin.pool_share.is_scope_dirty()
            && let Some((at, ep, scope)) = state.plugin.pool_share.scope_cache.lock().clone()
        {
            if ep == start_epoch && now - at < SCOPE_CACHE_MS {
                return scope;
            }
        }
        let (keys, keys_ok) = match state.plugin.settings.get(POOL_SHARE_KEYS_KEY).await {
            Ok(Some(raw)) => {
                let k = normalize_key_ids(Some(&raw));
                if k.is_empty() {
                    (
                        DEFAULT_POOL_KEYS.iter().map(|s| (*s).to_owned()).collect(),
                        true,
                    )
                } else {
                    (k, true)
                }
            }
            Ok(None) => (
                DEFAULT_POOL_KEYS.iter().map(|s| (*s).to_owned()).collect(),
                true,
            ),
            Err(e) => {
                tracing::warn!(error = %e, "[pool-share] pool_share.keys read failed; keeping scope dirty");
                (Vec::new(), false)
            }
        };
        let mut vm_ids = HashSet::new();
        let mut usage_ok = true;
        if keys_ok && !keys.is_empty() {
            if let Some(usage) = state.usage.as_ref() {
                match usage.store.db().heavy().await {
                    Ok(c) => {
                        let since = iso_from_ms(now - 7 * DAY_MS);
                        match c
                            .query(
                                "SELECT DISTINCT vm_id FROM usage_logs \
                                 WHERE api_key_id = ANY($1::text[]) AND created_at >= $2 \
                                   AND vm_id IS NOT NULL AND vm_id <> ''",
                                &[&keys, &since],
                            )
                            .await
                        {
                            Ok(rows) => {
                                for r in rows {
                                    if let Ok(Some(id)) = r.try_get::<_, Option<String>>("vm_id") {
                                        if !id.is_empty() {
                                            vm_ids.insert(id);
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "[pool-share] usage_logs scope query failed; keeping scope dirty");
                                usage_ok = false;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "[pool-share] pg connect failed for viewer scope; keeping scope dirty");
                        usage_ok = false;
                    }
                }
            }
        }
        let mut vm_platforms = HashMap::new();
        if let Some(slots) = state.slots.as_ref() {
            let (records, _) = slots.data.records_snapshot().await;
            for vm in records {
                let Some(id) = vm
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let plat = match vm
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "" | "anthropic" | "claude" => "claude".to_owned(),
                    "openai" | "codex" | "gpt" => "openai".to_owned(),
                    "gemini" | "google" => "gemini".to_owned(),
                    other => other.to_owned(),
                };
                vm_platforms.insert(id.to_owned(), plat);
            }
        }
        if let Some(loader) = state.plugin.gemini_panel_envs.as_ref() {
            for env in loader.load_environments().await {
                if let Some(raw_id) = env
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let gid = format!(
                        "gemini:{}",
                        raw_id.strip_prefix("gemini:").unwrap_or(raw_id)
                    );
                    vm_platforms.insert(gid, "gemini".to_owned());
                    vm_platforms.insert(raw_id.to_owned(), "gemini".to_owned());
                }
            }
        }
        let scope = PoolViewerScope {
            keys,
            vm_ids,
            vm_platforms,
        };
        if !keys_ok || !usage_ok {
            // P1-J / P1-7: Do NOT commit a broken scope or clear `scope_dirty` on DB read failure,
            // and record bounded exponential backoff so connected viewers never spin!
            state
                .plugin
                .pool_share
                .scope_dirty
                .store(true, Ordering::Release);
            state.plugin.pool_share.record_scope_refresh_failure(now);
            return scope;
        }
        if state
            .plugin
            .pool_share
            .try_commit_scope(start_epoch, now, scope.clone())
        {
            return scope;
        }
        // Epoch advanced while our query ran (config narrowed concurrently): retry once with the
        // newer epoch instead of returning or caching the stale snapshot.
    }
    let keys = get_pool_keys(state).await;
    PoolViewerScope {
        keys,
        vm_ids: state
            .plugin
            .pool_share
            .current_live_viewer_vm_ids()
            .as_ref()
            .clone(),
        vm_platforms: state
            .plugin
            .pool_share
            .current_live_viewer_vm_platforms()
            .as_ref()
            .clone(),
    }
}

/// Handle a local or cross-process `pool_share` setting invalidation (`P1-12` / `P1-J`):
/// 1. SYNCHRONOUSLY marks policy/cutoff dirty, clears `live_viewer_vm_ids` on scope invalidation,
///    bumps `policy_gen`, and flushes/suspends affected SSE streams BEFORE any async DB reload.
/// 2. Spawns async reload (with bounded retry on cutoff read failure) and re-enforces policies.
pub fn handle_pool_share_invalidation(state: &PanelState, prefixes: &[String]) {
    let nb_key = format!(
        "{}{POOL_SHARE_NOT_BEFORE_KEY}",
        vm2_store::cache::SETTING_PREFIX
    );
    let keys_key = format!("{}{POOL_SHARE_KEYS_KEY}", vm2_store::cache::SETTING_PREFIX);
    let nb_hit = prefixes
        .iter()
        .any(|p| p == &nb_key || nb_key.starts_with(p.as_str()));
    let keys_hit = prefixes
        .iter()
        .any(|p| p == &keys_key || keys_key.starts_with(p.as_str()));
    if !nb_hit && !keys_hit {
        return;
    }
    if nb_hit {
        // P1-J: Immediately mark cutoff dirty and suspend/flush stateless SSE streams BEFORE
        // the async DB query completes so revoked peers cannot leak frames in the interim.
        state.plugin.pool_share.mark_cutoff_dirty();
        state.pool_stream.notify_seat_change();
    }
    if keys_hit {
        // P1-J: `bump_scope_epoch()` immediately clears `live_viewer_vm_ids` and sets
        // `scope_dirty = true`; `enforce_viewer_policies()` bumps `policy_gen` and flushes queues.
        state.plugin.pool_share.bump_scope_epoch();
        state.pool_stream.invalidate_visible_cache();
        state.pool_stream.notify_seat_change();
    }
    let st2 = state.clone();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if nb_hit {
                if get_not_before_ms_checked(&st2).await.is_ok() {
                    st2.pool_stream.notify_seat_change();
                }
            }
            if keys_hit {
                let _ = pool_viewer_scope(&st2).await;
                st2.pool_stream.notify_seat_change();
            }
        });
    }
}

/// Register a cache invalidation listener on `vm2_store::CacheHub` so cross-process `revoke-all`
/// (`entity:setting:pool_share.not_before`) or `PUT /config` (`entity:setting:pool_share.keys`)
/// updates immediately invalidate/suspend local SSE streams and reload cutoff/scope (`P1-12` / `P1-J`).
pub fn wire_pool_share_cache_listener(state: &PanelState) {
    let Some(data) = state.data.as_ref() else {
        return;
    };
    let core = Arc::downgrade(&state.core.0);
    let plugin = Arc::downgrade(&state.plugin);
    data.store.cache().register_listener(move |prefixes, _| {
        if let (Some(core), Some(plugin)) = (core.upgrade(), plugin.upgrade()) {
            handle_pool_share_invalidation(
                &PanelState {
                    core: vm2_panel::PanelState(core),
                    plugin,
                },
                prefixes,
            );
        }
    });
}

/// Parse `(iat_ms, exp_ms)` from a stateless `kin-panel-pv.<b64u>.<sig>` token so open SSE
/// streams can re-verify against live `pool_share.not_before_ms` and expiration on every event.
pub fn parse_stateless_pv_claims_ms(token: &str) -> Option<(i64, i64)> {
    let rest = token.strip_prefix("kin-panel-pv.")?;
    let (body, _sig) = rest.split_once('.')?;
    let bytes = URL_SAFE_NO_PAD.decode(body).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let iat_s = doc.get("iat").and_then(Value::as_f64)?;
    let exp_s = doc.get("exp").and_then(Value::as_f64)?;
    if !iat_s.is_finite() || !exp_s.is_finite() {
        return None;
    }
    Some(((iat_s * 1000.0) as i64, (exp_s * 1000.0) as i64))
}

/// Persist a strictly monotonic `pool_share.not_before` cutoff (P2-4):
/// - On PG, executes an atomic `INSERT ... ON CONFLICT (key) DO UPDATE SET value = GREATEST(...) RETURNING`
///   so concurrent revokes across requests or processes can never regress `not_before`.
/// - On non-PG `SettingsStore` (unit tests), serializes RMW under `revoke_lock`.
pub async fn persist_monotonic_not_before(
    state: &PanelState,
    candidate_ms: i64,
) -> Result<i64, String> {
    let _guard = state.plugin.pool_share.revoke_lock.lock().await;
    let at_iso = iso_from_ms(candidate_ms);
    if let Some(data) = state.data.as_ref() {
        let client = data
            .store
            .db()
            .heavy()
            .await
            .map_err(|e| format!("pg_connect_failed: {e}"))?;
        let candidate_str = candidate_ms.to_string();
        let row = client
            .query_one(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) \
                 ON CONFLICT (key) DO UPDATE SET \
                   value = GREATEST(\
                     COALESCE(NULLIF(TRIM(BOTH '\"' FROM settings.value), '')::bigint, 0), \
                     EXCLUDED.value::bigint\
                   )::text, \
                   updated_at = CASE \
                     WHEN EXCLUDED.value::bigint >= COALESCE(NULLIF(TRIM(BOTH '\"' FROM settings.value), '')::bigint, 0) \
                     THEN EXCLUDED.updated_at \
                     ELSE settings.updated_at \
                   END \
                 RETURNING COALESCE(NULLIF(TRIM(BOTH '\"' FROM value), '')::bigint, 0) AS committed",
                &[&POOL_SHARE_NOT_BEFORE_KEY, &candidate_str, &at_iso],
            )
            .await
            .map_err(|e| format!("pg_revoke_monotonic_failed: {e}"))?;
        let committed: i64 = row.get("committed");
        // P1-12: Raw monotonic SQL bypasses SettingsRepo::set, so explicitly invalidate the
        // settings cache key AND emit its prefix so `register_listener` (including peer processes
        // via `NOTIFY vm2api_cache_invalidate`) fires immediately!
        let nb_key = format!(
            "{}{POOL_SHARE_NOT_BEFORE_KEY}",
            vm2_store::cache::SETTING_PREFIX
        );
        data.store
            .cache()
            .invalidate(vm2_store::cache::Invalidation {
                keys: vec![nb_key.clone()],
                prefixes: vec![nb_key],
            });
        return Ok(committed);
    }

    let existing = match state.plugin.settings.get(POOL_SHARE_NOT_BEFORE_KEY).await {
        Ok(Some(Value::Number(n))) => n.as_i64().unwrap_or(0),
        Ok(Some(Value::String(s))) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| parse_iso_ms(&s))
            .unwrap_or(0),
        Ok(_) => 0,
        Err(e) => return Err(e.to_string()),
    };
    let committed = existing.max(candidate_ms);
    let committed_iso = iso_from_ms(committed);
    state
        .plugin
        .settings
        .set(
            POOL_SHARE_NOT_BEFORE_KEY,
            &Value::from(committed),
            &committed_iso,
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(committed)
}

/// `None` means the query failed; the caller must not treat it as "no traffic".
async fn load_traffic(
    state: &PanelState,
    keys: &[String],
    now_ms: i64,
) -> Option<HashMap<String, SlotTraffic>> {
    let mut map: HashMap<String, SlotTraffic> = HashMap::new();
    if keys.is_empty() {
        return Some(map);
    }
    let Some(usage) = state.usage.as_ref() else {
        return Some(map);
    };
    let c = usage.store.db().heavy().await.ok()?;
    let since_7d = iso_from_ms(now_ms - 7 * DAY_MS);
    let since_24h = iso_from_ms(now_ms - DAY_MS);
    let rows = c
        .query(
            "SELECT vm_id, COUNT(*)::bigint AS requests_7d, \
               COALESCE(SUM(CASE WHEN created_at >= $3 THEN 1 ELSE 0 END), 0)::bigint AS requests_24h, \
               COALESCE(SUM(CASE WHEN created_at >= $3 AND status = 200 THEN 1 ELSE 0 END), 0)::bigint AS success_24h, \
               MAX(CASE WHEN status = 200 THEN created_at END) AS last_success_at \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) AND created_at >= $2 \
               AND vm_id IS NOT NULL AND vm_id <> '' \
             GROUP BY vm_id",
            &[&keys, &since_7d, &since_24h],
        )
        .await
        .ok()?;
    for r in rows {
        let Ok(Some(vm_id)) = r.try_get::<_, Option<String>>("vm_id") else {
            continue;
        };
        if vm_id.is_empty() {
            continue;
        }
        let last_raw: Option<String> = r.try_get("last_success_at").ok().flatten();
        let t = SlotTraffic {
            requests_7d: r.try_get::<_, i64>("requests_7d").unwrap_or(0),
            requests_24h: r.try_get::<_, i64>("requests_24h").unwrap_or(0),
            success_24h: r.try_get::<_, i64>("success_24h").unwrap_or(0),
            last_success_at: last_raw.as_deref().and_then(parse_iso_ms).map(iso_from_ms),
            hourly: [0; 24],
            hourly_ok: [0; 24],
        };
        map.insert(vm_id, t);
    }
    let current_hour = now_ms.div_euclid(3_600_000);
    let since_hour = iso_from_ms((current_hour - 23) * 3_600_000);
    let rows = c
        .query(
            "SELECT vm_id, SUBSTR(created_at, 1, 13) AS hour, COUNT(*)::bigint AS requests, \
               COALESCE(SUM(CASE WHEN status = 200 THEN 1 ELSE 0 END), 0)::bigint AS success \
             FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) AND created_at >= $2 \
               AND vm_id IS NOT NULL AND vm_id <> '' \
             GROUP BY vm_id, SUBSTR(created_at, 1, 13)",
            &[&keys, &since_hour],
        )
        .await
        .ok()?;
    for r in rows {
        let Ok(Some(vm_id)) = r.try_get::<_, Option<String>>("vm_id") else {
            continue;
        };
        let Some(t) = map.get_mut(&vm_id) else {
            continue;
        };
        let Ok(Some(hour_str)) = r.try_get::<_, Option<String>>("hour") else {
            continue;
        };
        let Some(h_ms) = parse_iso_ms(&format!("{hour_str}:00:00.000Z")) else {
            continue;
        };
        let idx = 23 - (current_hour - h_ms.div_euclid(3_600_000));
        if (0..=23).contains(&idx) {
            t.hourly[idx as usize] += r.try_get::<_, i64>("requests").unwrap_or(0);
            t.hourly_ok[idx as usize] += r.try_get::<_, i64>("success").unwrap_or(0);
        }
    }
    Some(map)
}

async fn traffic_cached(state: &PanelState, keys: &[String]) -> TrafficMap {
    let share = &state.plugin.pool_share;
    match share.lookup_traffic(keys, state.now()) {
        TrafficLookup::Fresh(map) => return map,
        TrafficLookup::Stale(map) => {
            if !share.traffic_retry_blocked(state.now()) {
                let (state, keys) = (state.clone(), keys.to_vec());
                tokio::spawn(async move {
                    let share = &state.plugin.pool_share;
                    let Ok(_guard) = share.traffic_load_lock.try_lock() else {
                        return;
                    };
                    let now = state.now();
                    if !matches!(share.lookup_traffic(&keys, now), TrafficLookup::Fresh(_)) {
                        share.store_traffic(&keys, now, load_traffic(&state, &keys, now).await);
                    }
                });
            }
            return map;
        }
        TrafficLookup::Miss => {}
    }
    let _guard = share.traffic_load_lock.lock().await;
    let now = state.now();
    match share.lookup_traffic(keys, now) {
        TrafficLookup::Fresh(map) | TrafficLookup::Stale(map) => map,
        TrafficLookup::Miss if share.traffic_retry_blocked(now) => TrafficMap::default(),
        TrafficLookup::Miss => share.store_traffic(keys, now, load_traffic(state, keys, now).await),
    }
}

async fn load_slot_requests(
    state: &PanelState,
    keys: &[String],
    vm_id: &str,
    now_ms: i64,
) -> Vec<Value> {
    if keys.is_empty() || vm_id.is_empty() {
        return Vec::new();
    }
    let Some(usage) = state.usage.as_ref() else {
        return Vec::new();
    };
    let Ok(c) = usage.store.db().heavy().await else {
        return Vec::new();
    };
    let since = iso_from_ms(now_ms - DAY_MS);
    let rows = c
        .query(
            "SELECT request_id, created_at, model, status FROM usage_logs \
             WHERE api_key_id = ANY($1::text[]) AND vm_id = $2 AND created_at >= $3 \
               AND request_id IS NOT NULL \
             ORDER BY created_at DESC LIMIT 200",
            &[&keys, &vm_id, &since],
        )
        .await
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|r| {
            let rid = r
                .try_get::<_, Option<String>>("request_id")
                .ok()
                .flatten()?;
            if rid.is_empty() {
                return None;
            }
            let created_raw: Option<String> = r.try_get("created_at").ok().flatten();
            let model: Option<String> = r.try_get("model").ok().flatten();
            let status: Option<i32> = r.try_get("status").ok().flatten();
            Some(json!({
                "request_id": rid,
                "created_at": created_raw.as_deref().and_then(parse_iso_ms).map(iso_from_ms),
                "model": model.filter(|s| !s.is_empty()),
                "status": status,
            }))
        })
        .collect()
}

async fn read_inventory(state: &PanelState) -> (Vec<Value>, Vec<Value>) {
    let now = state.now();
    if let Some((at, vms, envs)) = state.plugin.pool_share.inv_cache.lock().clone() {
        if now - at < POOL_CACHE_MS {
            return (vms, envs);
        }
    }
    let vms = if let Some(slots) = state.slots.as_ref() {
        crate::load_admin_vms_snapshot(slots).await
    } else {
        Vec::new()
    };
    let envs = if let Some(loader) = state.plugin.gemini_panel_envs.as_ref() {
        loader.load_environments().await
    } else if let Some(slots) = state.slots.as_ref() {
        if let Some(ops) = slots.ops_runtime.as_ref() {
            ops.gemini_envs().await
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    *state.plugin.pool_share.inv_cache.lock() = Some((now, vms.clone(), envs.clone()));
    (vms, envs)
}

async fn pool_view_cached(state: &PanelState) -> Value {
    let share = &state.plugin.pool_share;
    if let Some(view) = share.cached_pool_view(state.now()) {
        return view;
    }
    let _guard = share.pool_build_lock.lock().await;
    let now = state.now();
    if let Some(view) = share.cached_pool_view(now) {
        return view;
    }
    let epoch = share.current_scope_epoch();
    let keys = get_pool_keys(state).await;
    let ((vms, envs), traffic) = tokio::join!(read_inventory(state), traffic_cached(state, &keys));
    let view = build_pool_view(&vms, &envs, &traffic, now);
    // A config change during the build cleared the cache; do not put the old view back.
    let mut cache = share.pool_cache.lock();
    if share.current_scope_epoch() == epoch {
        *cache = Some((now, view.clone()));
    }
    view
}

// ---------------------------------------------------------------------------
// Response helpers & entrypoint (called from vm2-panel `gate` / router)

fn html_response(body: &'static str, csp: &'static str, head_only: bool) -> Response {
    let bytes = body.as_bytes();
    let mut res = if head_only {
        Response::new(Body::empty())
    } else {
        Response::new(Body::from(bytes))
    };
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(&bytes.len().to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("content-security-policy", HeaderValue::from_static(csp));
    res
}

fn no_store_json(status: StatusCode, body: &Value) -> Response {
    let mut res = json(status, body);
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn err_msg_for_code(code: &'static str) -> &'static str {
    match code {
        "expired" => "链接已过期，请向分享人重新索取",
        "revoked" => "链接已失效，请向分享人重新索取",
        "missing" => "缺少链接令牌",
        _ => "链接无效",
    }
}

async fn verify_header_share_token(
    state: &PanelState,
    meta: &RequestMeta,
) -> Result<Value, Response> {
    let token = meta
        .headers
        .get(POOL_SHARE_TOKEN_HEADER)
        .map(js_trim)
        .unwrap_or("");
    if token.is_empty() {
        let msg = err_msg_for_code("missing");
        return Err(vm2_panel::auth::integration_rejected(
            &json!({ "ok": false, "error": { "code": "missing", "message": msg } }),
        ));
    }
    let secret = get_or_create_secret(state).await.unwrap_or_default();
    let not_before = match get_not_before_ms_checked(state).await {
        Ok(nb) => nb,
        Err(_) => {
            return Err(no_store_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "cutoff_unavailable",
                        "message": "分享撤销状态校验失败，请稍后重试",
                    }
                }),
            ));
        }
    };
    match verify_share_token(token, &secret, state.now(), not_before) {
        ShareVerifyResult::Ok(payload) => Ok(payload),
        ShareVerifyResult::Err(code) => {
            let msg = err_msg_for_code(code);
            Err(vm2_panel::auth::integration_rejected(
                &json!({ "ok": false, "error": { "code": code, "message": msg } }),
            ))
        }
    }
}

fn can_mint(auth: &AuthContext) -> bool {
    if auth.is_master_kind() {
        return true;
    }
    let ident = auth.identity();
    auth.user.as_deref().is_some_and(|u| !u.is_empty())
        && matches!(ident.role, PanelRole::Admin | PanelRole::Super)
}

fn is_admin(auth: &AuthContext) -> bool {
    if auth.is_master_kind() {
        return true;
    }
    let ident = auth.identity();
    auth.user.as_deref().is_some_and(|u| !u.is_empty()) && ident.role == PanelRole::Admin
}

/// Dispatch any `/cc/pool-share`, `/cc/pool-enter`, or `/api/panel/pool-share*` request.
pub async fn handle_pool_share(
    state: &PanelState,
    meta: &RequestMeta,
    delegated: bool,
    body: Body,
) -> Response {
    let p = meta.path.as_str();
    let m = meta.method.as_str();

    // 1. Public HTML pages
    if p == POOL_SHARE_PAGE_PATH {
        if m != "GET" && m != "HEAD" {
            return no_store_json(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({ "ok": false, "error": { "code": "method_not_allowed" } }),
            );
        }
        return html_response(
            POOL_SHARE_PAGE_HTML,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            m == "HEAD",
        );
    }
    if p == POOL_ENTER_PAGE_PATH {
        if m != "GET" && m != "HEAD" {
            return no_store_json(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({ "ok": false, "error": { "code": "method_not_allowed" } }),
            );
        }
        return html_response(
            POOL_ENTER_PAGE_HTML,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            m == "HEAD",
        );
    }

    // 2. X-Pool-Share public data / trace / panel-mode session swap
    if p == "/api/panel/pool-share/data" {
        if m != "GET" {
            return no_store_json(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({ "ok": false, "error": { "code": "method_not_allowed" } }),
            );
        }
        let payload = match verify_header_share_token(state, meta).await {
            Ok(p) => p,
            Err(res) => return res,
        };
        let mut view = pool_view_cached(state).await;
        if payload.get("pl").is_some_and(Value::is_array) {
            let allowed = normalize_platforms(payload.get("pl")).unwrap_or_default();
            let set: HashSet<&str> = allowed.iter().map(String::as_str).collect();
            if let Some(obj) = view.as_object_mut() {
                for (field, plat_key) in [
                    ("claude", "claude"),
                    ("codex", "openai"),
                    ("gemini", "gemini"),
                ] {
                    if !set.contains(plat_key) {
                        obj.insert(field.to_owned(), json!([]));
                        if let Some(sum) = obj.get_mut("summary").and_then(Value::as_object_mut) {
                            sum.insert(field.to_owned(), summarize(&[]));
                        }
                    }
                }
            }
        }
        if let Some(obj) = view.as_object_mut() {
            obj.insert(
                "highlight".to_owned(),
                payload.get("hl").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "request".to_owned(),
                payload.get("rq").cloned().unwrap_or(Value::Null),
            );
            let exp_ms =
                (payload.get("exp").and_then(Value::as_f64).unwrap_or(0.0) * 1000.0) as i64;
            obj.insert("expires_at".to_owned(), Value::String(iso_from_ms(exp_ms)));
        }
        return no_store_json(StatusCode::OK, &json!({ "ok": true, "data": view }));
    }

    if p == "/api/panel/pool-share/request" {
        if m != "GET" {
            return no_store_json(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({ "ok": false, "error": { "code": "method_not_allowed" } }),
            );
        }
        let payload = match verify_header_share_token(state, meta).await {
            Ok(p) => p,
            Err(res) => return res,
        };
        if payload.get("nl").and_then(Value::as_bool) == Some(true) {
            return no_store_json(
                StatusCode::FORBIDDEN,
                &json!({ "ok": false, "error": { "code": "forbidden", "message": "当前分享链接仅允许查看号池状态" } }),
            );
        }
        let q = Query::from_meta(meta);
        let ids = request_id_candidates(q.get("id"));
        if ids.is_empty() {
            return no_store_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "code": "bad_request_id", "message": "请求号格式不对，请粘贴完整的请求号" } }),
            );
        }
        let nonce = payload.get("n").and_then(Value::as_str).unwrap_or("");
        if !state.plugin.pool_share.trace_allowed(nonce, state.now()) {
            return no_store_json(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({ "ok": false, "error": { "code": "too_many", "message": "查询太频繁，请稍后再试" } }),
            );
        }
        let keys = get_pool_keys(state).await;
        let Some(usage) = state.usage.as_ref() else {
            return no_store_json(
                StatusCode::BAD_GATEWAY,
                &json!({ "ok": false, "error": { "code": "unavailable", "message": "号池数据暂时取不到，请稍后刷新" } }),
            );
        };
        let Ok(c) = usage.store.db().heavy().await else {
            return no_store_json(
                StatusCode::BAD_GATEWAY,
                &json!({ "ok": false, "error": { "code": "unavailable", "message": "号池数据暂时取不到，请稍后刷新" } }),
            );
        };
        let found = c
            .query(
                "SELECT request_id FROM usage_logs \
                 WHERE request_id = ANY($1::text[]) AND api_key_id = ANY($2::text[]) \
                 ORDER BY created_at ASC LIMIT 7",
                &[&ids, &keys],
            )
            .await
            .unwrap_or_default();
        drop(c);
        let mut hops = Vec::new();
        for r in found {
            let Ok(Some(rid)) = r.try_get::<_, Option<String>>("request_id") else {
                continue;
            };
            if rid.is_empty() {
                continue;
            }
            let mut fl = Map::new();
            fl.insert("request_id".to_owned(), Value::String(rid.clone()));
            fl.insert("limit".to_owned(), Value::from(1));
            if let Ok(page) = usage
                .store
                .usage_logs_view(Some(usage.muted()))
                .list_batch(&fl)
                .await
            {
                if let Some(row) = page.rows.into_iter().find(|l| {
                    l.get("request_id")
                        .or_else(|| l.get("requestId"))
                        .and_then(Value::as_str)
                        == Some(rid.as_str())
                }) {
                    hops.push(project_trace_hop(&row));
                }
            }
        }
        if hops.is_empty() {
            return no_store_json(
                StatusCode::NOT_FOUND,
                &json!({ "ok": false, "error": { "code": "not_found", "message": "没查到这条请求" } }),
            );
        }
        hops.sort_by_key(|h| h.get("hop").and_then(Value::as_i64).unwrap_or(1));
        let view = pool_view_cached(state).await;
        let allowed_platforms: Option<HashSet<String>> =
            payload.get("pl").filter(|v| v.is_array()).map(|v| {
                normalize_platforms(Some(v))
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            });
        let mut by_slot: HashMap<String, Value> = HashMap::new();
        for (key, plat_key) in [
            ("claude", "claude"),
            ("codex", "openai"),
            ("gemini", "gemini"),
        ] {
            if let Some(ref allowed) = allowed_platforms
                && !allowed.contains(plat_key)
            {
                continue;
            }
            if let Some(arr) = view.get(key).and_then(Value::as_array) {
                for s in arr {
                    if let Some(code) = s.get("slot").and_then(Value::as_str) {
                        by_slot.insert(
                            code.to_owned(),
                            json!({
                                "platform": s.get("platform"),
                                "plan": s.get("plan"),
                                "state": s.get("state"),
                            }),
                        );
                    }
                }
            }
        }
        let mut accounts = Map::new();
        for h in &hops {
            if let Some(code) = h.get("slot").and_then(Value::as_str) {
                if let Some(a) = by_slot.get(code) {
                    accounts.entry(code.to_owned()).or_insert_with(|| a.clone());
                }
            }
            if let Some(atts) = h.get("attempts").and_then(Value::as_array) {
                for att in atts {
                    if let Some(code) = att.get("slot").and_then(Value::as_str) {
                        if let Some(a) = by_slot.get(code) {
                            accounts.entry(code.to_owned()).or_insert_with(|| a.clone());
                        }
                    }
                }
            }
        }
        return no_store_json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "query": ids[0], "hops": hops, "accounts": accounts } }),
        );
    }

    if p == "/api/panel/pool-share/session" {
        if m != "POST" {
            return no_store_json(
                StatusCode::METHOD_NOT_ALLOWED,
                &json!({ "ok": false, "error": { "code": "method_not_allowed" } }),
            );
        }
        let payload = match verify_header_share_token(state, meta).await {
            Ok(p) => p,
            Err(res) => return res,
        };
        if payload.get("m").and_then(Value::as_str) != Some("panel") {
            return no_store_json(
                StatusCode::FORBIDDEN,
                &json!({ "ok": false, "error": { "code": "not_panel_link", "message": "这个链接只能看号池页，不能进入后台" } }),
            );
        }
        let configured = match state.plugin.settings.get(POOL_VIEWER_USER_KEY).await {
            Ok(Some(Value::String(s))) if !s.trim().is_empty() => s.trim().to_owned(),
            _ => POOL_VIEWER_DEFAULT_USER.to_owned(),
        };
        let rec = match state.users.get_by_username(&configured).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                // Auto-create the pool_viewer account with random unusable password, matching Node.
                let rand_pw = URL_SAFE_NO_PAD.encode(random_bytes::<32>());
                let id = format!("usr_{}", hex::encode(random_bytes::<6>()));
                let pw_hash = vm2_panel::password::hash_password(&rand_pw);
                if let Some(data) = state.data.as_ref() {
                    let _ = data
                        .store
                        .users()
                        .insert(&vm2_store::repos::users::UserInput {
                            id,
                            email: None,
                            username: configured.clone(),
                            password_hash: Some(pw_hash),
                            role: Some(POOL_VIEWER_ROLE.to_owned()),
                            balance: None,
                            concurrency: None,
                            vm_create_quota: Some(0),
                            status: Some("active".to_owned()),
                            enabled: Some(true),
                            notes: None,
                            ..Default::default()
                        })
                        .await;
                }
                match state.users.get_by_username(&configured).await {
                    Ok(Some(r)) => r,
                    _ => {
                        return no_store_json(
                            StatusCode::FORBIDDEN,
                            &json!({ "ok": false, "error": { "code": "viewer_unavailable", "message": "后台入口暂时不可用，请稍后再试" } }),
                        );
                    }
                }
            }
            Err(_) => {
                return no_store_json(
                    StatusCode::FORBIDDEN,
                    &json!({ "ok": false, "error": { "code": "viewer_unavailable", "message": "后台入口暂时不可用，请稍后再试" } }),
                );
            }
        };
        if rec.role != POOL_VIEWER_ROLE {
            return no_store_json(
                StatusCode::FORBIDDEN,
                &json!({ "ok": false, "error": { "code": "viewer_role", "message": "后台入口暂时不可用，请稍后再试" } }),
            );
        }
        if !rec.enabled {
            return no_store_json(
                StatusCode::FORBIDDEN,
                &json!({ "ok": false, "error": { "code": "viewer_disabled", "message": "只读入口已停用" } }),
            );
        }
        let nonce = payload.get("n").and_then(Value::as_str).unwrap_or("");
        let exp_s = payload.get("exp").and_then(Value::as_i64).unwrap_or(0);
        let now = state.now();
        if !state.plugin.pool_share.consume_nonce(nonce, exp_s, now) {
            return no_store_json(
                StatusCode::CONFLICT,
                &json!({ "ok": false, "error": { "code": "used", "message": "这个链接已经用过了，请回商务站重新打开" } }),
            );
        }
        let secret = get_or_create_secret(state).await.unwrap_or_default();
        let key = derive_pool_viewer_key(&secret);
        let iat = now.div_euclid(1000);
        let ttl_s = POOL_VIEWER_SESSION_TTL_MS / 1000;
        let mut claims_map = Map::new();
        claims_map.insert("u".to_owned(), Value::String(rec.username.clone()));
        claims_map.insert("uid".to_owned(), Value::String(rec.id.clone()));
        claims_map.insert("iat".to_owned(), Value::from(iat));
        claims_map.insert("exp".to_owned(), Value::from(iat + ttl_s));
        claims_map.insert("n".to_owned(), Value::String(nonce.to_owned()));
        if let Some(pl_raw) = payload.get("pl").filter(|v| v.is_array()) {
            let normalized = normalize_platforms(Some(pl_raw)).unwrap_or_default();
            claims_map.insert(
                "pl".to_owned(),
                Value::Array(normalized.into_iter().map(Value::String).collect()),
            );
        }
        if payload.get("nl").and_then(Value::as_bool) == Some(true) {
            claims_map.insert("nl".to_owned(), Value::Bool(true));
        }
        let claims = Value::Object(claims_map);
        let token = sign_pool_viewer_token(&claims, &key);
        let next = enter_target(state, &payload).await;
        let secure = panel_cookie_secure(&meta.headers, meta.encrypted, &state.config.env);
        let mut res = no_store_json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "data": {
                    "token": token,
                    "user": rec.username,
                    "role": POOL_VIEWER_ROLE,
                    "expires_in": ttl_s,
                    "next": next,
                }
            }),
        );
        if let Ok(v) = HeaderValue::from_str(&panel_session_cookie_with_max_age(
            &token,
            secure,
            ttl_s as u64,
        )) {
            res.headers_mut().insert(header::SET_COOKIE, v);
        }
        return res;
    }

    // 3. Authenticated endpoints (admin / super / master)
    let auth = if delegated {
        AuthContext::integration()
    } else {
        let areq = AuthRequest {
            headers: &meta.headers,
            raw_url: &meta.raw_url,
            method: m,
            path: p,
        };
        match authenticate(state, &areq, AuthMode::Standard, state.now()).await {
            AuthOutcome::Authenticated(ctx) => ctx,
            AuthOutcome::Anonymous => return vm2_panel::auth::missing_credentials(),
            AuthOutcome::Rejected(r) => return r,
        }
    };
    if !can_mint(&auth) {
        return no_store_json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": "当前权限无法分享号池" } }),
        );
    }

    if p == POOL_SHARE_API && m == "POST" {
        let parsed = read_json_body(body, 4096)
            .await
            .unwrap_or_else(|_| json!({}));
        let ttl_raw = parsed
            .get("ttl_seconds")
            .and_then(|v| num_opt(Some(v)))
            .map(|x| x.floor() as i64)
            .filter(|&x| x > 0)
            .unwrap_or(DEFAULT_TTL_S);
        let ttl = ttl_raw.min(MAX_TTL_S);
        let now = state.now();
        let iat = now.div_euclid(1000);
        let by: String = auth
            .user
            .as_deref()
            .unwrap_or("master")
            .chars()
            .take(64)
            .collect();
        let nonce = URL_SAFE_NO_PAD.encode(random_bytes::<6>());
        let mut payload = Map::new();
        payload.insert("v".to_owned(), Value::from(1));
        payload.insert("iat".to_owned(), Value::from(iat));
        payload.insert("exp".to_owned(), Value::from(iat + ttl));
        payload.insert("by".to_owned(), Value::String(by));
        payload.insert("n".to_owned(), Value::String(nonce));
        if let Some(hl) = parsed
            .get("highlight")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            if SLOT_CODE_RE.is_match(hl) {
                payload.insert("hl".to_owned(), Value::String(hl.to_owned()));
            }
        }
        if let Some(rq) = parsed.get("request").and_then(Value::as_str).map(str::trim) {
            if REQUEST_ID_RE.is_match(rq) {
                payload.insert("rq".to_owned(), Value::String(rq.to_owned()));
            }
        }
        let panel_mode = parsed.get("mode").and_then(Value::as_str) == Some("panel");
        if panel_mode {
            payload.insert("m".to_owned(), Value::String("panel".to_owned()));
        }
        if let Some(platforms) = normalize_platforms(parsed.get("platforms")) {
            payload.insert(
                "pl".to_owned(),
                Value::Array(platforms.into_iter().map(Value::String).collect()),
            );
        }
        if parsed.get("hide_logs").and_then(Value::as_bool) == Some(true) {
            payload.insert("nl".to_owned(), Value::Bool(true));
        }
        let secret = get_or_create_secret(state).await.unwrap_or_default();
        let token = sign_share_token(&Value::Object(payload), &secret);
        let base = get_public_base(state).await;
        let path_part = if panel_mode {
            POOL_ENTER_PAGE_PATH
        } else {
            POOL_SHARE_PAGE_PATH
        };
        let url = format!("{base}{path_part}#{token}");
        return no_store_json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "data": {
                    "url": url,
                    "expires_at": iso_from_ms((iat + ttl) * 1000),
                    "ttl_seconds": ttl,
                }
            }),
        );
    }

    if let Some(caps) = SLOT_ROUTE_RE.captures(p) {
        if m == "GET" {
            let code = vm2_panel::jscompat_local::decode_uri_component(&caps[1])
                .unwrap_or_else(|| caps[1].to_owned());
            if !SLOT_CODE_RE.is_match(&code) {
                return no_store_json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": { "code": "bad_slot", "message": "账号代号不正确" } }),
                );
            }
            let now = state.now();
            let keys = get_pool_keys(state).await;
            let (vms, envs) = read_inventory(state).await;
            let vm = vms
                .iter()
                .find(|v| v.get("slot_code").and_then(Value::as_str) == Some(code.as_str()));
            let env = if vm.is_none() {
                envs.iter()
                    .find(|e| e.get("slot_code").and_then(Value::as_str) == Some(code.as_str()))
            } else {
                None
            };
            if vm.is_none() && env.is_none() {
                return no_store_json(
                    StatusCode::NOT_FOUND,
                    &json!({ "ok": false, "error": { "code": "not_found", "message": "没有这个账号" } }),
                );
            }
            let vm_id = if let Some(v) = vm {
                v.get("id").and_then(Value::as_str).unwrap_or("").to_owned()
            } else {
                let raw = env
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!("gemini:{}", raw.strip_prefix("gemini:").unwrap_or(raw))
            };
            let traffic = traffic_cached(state, &keys).await;
            let empty = SlotTraffic::default();
            let tr = traffic.get(&vm_id).unwrap_or(&empty);
            let account = if let Some(v) = vm {
                if v.get("platform").and_then(Value::as_str) == Some("openai") {
                    project_codex_slot(v, tr, now)
                } else {
                    project_claude_slot(v, tr, now)
                }
            } else {
                project_gemini_env(env.unwrap(), tr)
            };
            let requests = load_slot_requests(state, &keys, &vm_id, now).await;
            return no_store_json(
                StatusCode::OK,
                &json!({ "ok": true, "data": { "account": account, "requests": requests } }),
            );
        }
    }

    // 4. Admin-only config & revoke-all
    if !is_admin(&auth) {
        return no_store_json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": "只有管理员可以修改分享设置" } }),
        );
    }

    if p == "/api/panel/pool-share/revoke-all" && m == "POST" {
        let at = state.now();
        let committed = match persist_monotonic_not_before(state, at).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "[pool-share] revoke-all persistence failed");
                return no_store_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "ok": false,
                        "error": {
                            "code": "revoke_failed",
                            "message": "撤销链接失败，请稍后重试",
                        }
                    }),
                );
            }
        };
        let committed_iso = iso_from_ms(committed);
        state
            .plugin
            .pool_share
            .not_before_ms
            .fetch_max(committed, Ordering::AcqRel);
        // P1-F: Immediately disconnect any open viewer SSE streams revoked by this cutoff.
        state.pool_stream.notify_seat_change();
        tracing::warn!(by = %auth.user.as_deref().unwrap_or("master"), not_before = %committed_iso, "[pool-share] all links revoked");
        return no_store_json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "not_before": committed_iso } }),
        );
    }

    if p == "/api/panel/pool-share/config" && m == "GET" {
        let nb = get_not_before_ms(state).await;
        let keys = get_pool_keys(state).await;
        let public_base = get_public_base(state).await;
        return no_store_json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "data": {
                    "keys": keys,
                    "not_before": (nb > 0).then(|| iso_from_ms(nb)),
                    "public_base": public_base,
                }
            }),
        );
    }

    if p == "/api/panel/pool-share/config" && m == "PUT" {
        let parsed = read_json_body(body, 16 * 1024)
            .await
            .unwrap_or_else(|_| json!({}));
        let keys = normalize_key_ids(parsed.get("keys"));
        if keys.is_empty() {
            return no_store_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "code": "bad_keys", "message": "keys 不能为空" } }),
            );
        }
        let val = Value::Array(keys.iter().cloned().map(Value::String).collect());
        let now_iso = iso_from_ms(state.now());
        if let Err(e) = state
            .plugin
            .settings
            .set(POOL_SHARE_KEYS_KEY, &val, &now_iso)
            .await
        {
            tracing::error!(error = %e, "[pool-share] config persistence failed");
            return no_store_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "ok": false,
                    "error": {
                        "code": "config_save_failed",
                        "message": "保存分享配置失败，请稍后重试",
                    }
                }),
            );
        }
        // P1-6: Bump scope_epoch FIRST so any slow in-flight scope query from before this config
        // narrowing cannot overwrite the new narrowed scope/cache on completion.
        state.plugin.pool_share.bump_scope_epoch();
        if let Some(data) = state.data.as_ref() {
            let keys_key = format!("{}{POOL_SHARE_KEYS_KEY}", vm2_store::cache::SETTING_PREFIX);
            data.store
                .cache()
                .invalidate(vm2_store::cache::Invalidation {
                    keys: vec![keys_key.clone()],
                    prefixes: vec![keys_key],
                });
        }
        // Clear live viewer set immediately before refreshing so no wider-scope frame can slip out.
        state
            .plugin
            .pool_share
            .set_live_viewer_vm_ids(HashSet::new());
        state.pool_stream.invalidate_visible_cache();
        state.pool_stream.notify_seat_change();
        let _ = pool_viewer_scope(state).await;
        state.pool_stream.notify_seat_change();
        return no_store_json(
            StatusCode::OK,
            &json!({ "ok": true, "data": { "keys": keys } }),
        );
    }

    no_store_json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "code": "not_found", "message": "Not found" } }),
    )
}

async fn enter_target(state: &PanelState, payload: &Value) -> String {
    if let Some(rq) = payload
        .get("rq")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return format!(
            "/cc#/logs?q={}",
            vm2_panel::jscompat_local::encode_uri_component(rq)
        );
    }
    if let Some(hl) = payload
        .get("hl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let (vms, envs) = read_inventory(state).await;
        if let Some(id) = vms
            .iter()
            .find(|v| v.get("slot_code").and_then(Value::as_str) == Some(hl))
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
        {
            return format!(
                "/cc#/logs?vmId={}",
                vm2_panel::jscompat_local::encode_uri_component(id)
            );
        }
        if let Some(raw) = envs
            .iter()
            .find(|e| e.get("slot_code").and_then(Value::as_str) == Some(hl))
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
        {
            let id = format!("gemini:{}", raw.strip_prefix("gemini:").unwrap_or(raw));
            return format!(
                "/cc#/logs?vmId={}",
                vm2_panel::jscompat_local::encode_uri_component(&id)
            );
        }
    }
    "/cc#/vm/".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_token_hmac_roundtrip_expiry_and_revocation() {
        let secret = "0123456789abcdef0123456789abcdef";
        let iat = 1_700_000_000_i64;
        let payload = json!({
            "v": 1,
            "iat": iat,
            "exp": iat + 3600,
            "by": "admin",
            "n": "nonce1",
            "hl": "A01",
        });
        let tok = sign_share_token(&payload, secret);
        assert!(tok.starts_with("ps1."));
        match verify_share_token(&tok, secret, (iat + 10) * 1000, 0) {
            ShareVerifyResult::Ok(p) => assert_eq!(p["hl"], "A01"),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert!(matches!(
            verify_share_token(&tok, secret, (iat + 3600) * 1000, 0),
            ShareVerifyResult::Err("expired")
        ));
        assert!(matches!(
            verify_share_token(&tok, secret, (iat + 10) * 1000, (iat + 1) * 1000),
            ShareVerifyResult::Err("revoked")
        ));
        assert!(matches!(
            verify_share_token(
                &tok,
                "wrong-secret-0123456789abcdef01234",
                (iat + 10) * 1000,
                0
            ),
            ShareVerifyResult::Err("invalid")
        ));
    }

    #[test]
    fn traffic_cache_serves_stale_and_survives_failed_loads() {
        let share = PoolShareState::new();
        let keys = vec!["key_a".to_owned(), "key_b".to_owned()];
        let t0 = 1_700_000_000_000_i64;
        assert!(matches!(
            share.lookup_traffic(&keys, t0),
            TrafficLookup::Miss
        ));
        assert!(!share.traffic_retry_blocked(t0));

        let loaded = HashMap::from([(
            "vm1".to_owned(),
            SlotTraffic {
                requests_7d: 9,
                ..SlotTraffic::default()
            },
        )]);
        share.store_traffic(&keys, t0, Some(loaded));
        let fresh_until = t0 + TRAFFIC_FRESH_MS;
        match share.lookup_traffic(&keys, fresh_until - 1) {
            TrafficLookup::Fresh(map) => assert_eq!(map["vm1"].requests_7d, 9),
            other => panic!("expected Fresh, got {other:?}"),
        }
        // Narrowed keys must not see the wider snapshot.
        assert!(matches!(
            share.lookup_traffic(&keys[..1], t0),
            TrafficLookup::Miss
        ));

        // A failed reload keeps the old numbers and delays the next attempt.
        assert!(share.store_traffic(&keys, fresh_until, None).is_empty());
        match share.lookup_traffic(&keys, fresh_until) {
            TrafficLookup::Stale(map) => assert_eq!(map["vm1"].requests_7d, 9),
            other => panic!("expected Stale, got {other:?}"),
        }
        assert!(share.traffic_retry_blocked(fresh_until + TRAFFIC_RETRY_MS - 1));
        assert!(!share.traffic_retry_blocked(fresh_until + TRAFFIC_RETRY_MS));
        assert!(matches!(
            share.lookup_traffic(&keys, t0 + TRAFFIC_STALE_MS),
            TrafficLookup::Miss
        ));

        share.store_traffic(&keys, t0 + TRAFFIC_STALE_MS, Some(HashMap::new()));
        assert!(!share.traffic_retry_blocked(t0 + TRAFFIC_STALE_MS));
    }

    #[test]
    fn request_id_candidates_expands_hops() {
        let c = request_id_candidates(Some("req_abcd1234-2"));
        assert_eq!(c[0], "req_abcd1234-2");
        assert!(c.contains(&"req_abcd1234".to_owned()));
        assert!(c.contains(&"req_abcd1234-6".to_owned()));
        assert!(request_id_candidates(Some("short")).is_empty());
    }
}
