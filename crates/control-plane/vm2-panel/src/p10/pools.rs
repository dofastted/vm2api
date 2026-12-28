//! Scheduler pools: `GET|POST /api/panel/pools`, `GET|PATCH /api/panel/pools/:id`,
//! `PUT /api/panel/pools/:id/members` (the P7 leftovers; DELETE / keys / sticky are P7's).
//!
//! Ports admin/scheduler-pools-routes.mjs: validation (:62-170 `badRequest`, `parseIntInRange`,
//! `normalizeStringListField`, `validatePromptPolicy`; :368-573 `validateAndNormalizePoolInput`;
//! :575-644 `normalizeMemberListInput`), :171-252 `validateFallbackChain`, :254-340
//! `runtimeKindOfVm` + `evaluatePoolMemberConflicts`, :646-1070 the live member view
//! (`resolveMemberTwoState`, `buildEnrichedMember`, `enrichPoolView`), :1365-1897 the routes
//! (`loadPoolsBaseline` SWR + ETag, `assembleLiveContext`), panel-api.mjs:3219-3289
//! (`findAccount`), pool/credential-weight.mjs (`resolveCredentialScheduleLevel`) and
//! vm-registry.mjs:174 (`effectiveSlotWeight`).
//!
//! Rows go through vm2-store (`SchedulerPoolsRepo`, P7's store) and `api_endpoints()` for real
//! `epById` metadata; live state (scheduler snapshot, Gemini environments / preferences, slot
//! capacity, slot identities, config sync) through the [`super::PoolLive`] port.

use super::{P10Deps, PoolLive};
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::send_cached_json;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get, patch, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_store::error::StoreError;
use vm2_store::jscompat_local::{js_trim, number_value, to_js_string, to_number, truthy};
use vm2_store::repos::scheduler_pools::{
    SchedulerPool, default_system_prompt_mode_for_provider, is_prompt_locked_provider,
    slugify_pool_name,
};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/pools", get(pools_list)),
        (Method::Post, "/api/panel/pools", post(pool_create)),
        (
            Method::Post,
            "/api/panel/pools/presets/reset",
            post(pool_presets_reset),
        ),
        (Method::Get, "/api/panel/pools/:id", get(pool_get)),
        (Method::Patch, "/api/panel/pools/:id", patch(pool_patch)),
        (
            Method::Put,
            "/api/panel/pools/:id/members",
            put(pool_members),
        ),
    ]
}

// ------------------------------------------------------------------------- JS helpers

/// `Number(x)` of an optional property (`undefined` → NaN).
fn num(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, to_number)
}

/// `a ?? b` over optional properties.
fn nn(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

/// `Number(x) || fallback`.
fn num_or(v: Option<&Value>, fallback: f64) -> f64 {
    let x = num(v);
    if x == 0.0 || x.is_nan() { fallback } else { x }
}

fn n(x: f64) -> Value {
    number_value(x)
}

/// `obj?.a?.b` on serde values.
fn at<'a>(v: Option<&'a Value>, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v?;
    for k in path {
        cur = cur.as_object()?.get(*k)?;
    }
    Some(cur)
}

/// `a || b || ... || null` (first truthy).
fn first_truthy(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .flatten()
        .find(|v| truthy(v))
        .map(|v| (*v).clone())
        .unwrap_or(Value::Null)
}

/// `String(x)` (JS conversion of any value; objects `[object Object]`).
fn js_str(v: &Value) -> String {
    match v {
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_str(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        other => to_js_string(other),
    }
}

// ------------------------------------------------------------------------- errors

/// A thrown pool error (`{ code, status?, conflicting_pools? }`).
#[derive(Clone, Debug)]
pub struct PoolErr {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
    pub conflicting_pools: Option<Box<Value>>,
}

fn bad(code: &str, message: impl Into<String>) -> PoolErr {
    PoolErr {
        status: Some(400),
        code: code.into(),
        message: message.into(),
        conflicting_pools: None,
    }
}

impl From<StoreError> for PoolErr {
    fn from(e: StoreError) -> Self {
        PoolErr {
            status: None,
            code: e.code().unwrap_or("").to_owned(),
            message: e.to_string(),
            conflicting_pools: None,
        }
    }
}

/// `httpStatusForPoolError(err)` + the route's error body.
fn pool_failure(e: &PoolErr, fallback: &str) -> Response {
    let status = e.status.unwrap_or(match e.code.as_str() {
        "pool_not_found" | "vm_pool_not_found" => 404,
        "scheduler_pool_name_taken" | "scheduler_pool_slug_taken" | "scheduler_pool_in_use" => 409,
        _ => 400,
    });
    let mut err = Map::new();
    err.insert("message".into(), json!(e.message));
    err.insert(
        "code".into(),
        json!(if e.code.is_empty() { fallback } else { &e.code }),
    );
    if let Some(c) = &e.conflicting_pools {
        err.insert("conflicting_pools".into(), (**c).clone());
    }
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        &json!({ "ok": false, "error": err }),
    )
}

fn pool_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "code": "pool_not_found", "message": "分组池不存在" } }),
    )
}

// ------------------------------------------------------------------------- validation

const NAME_MAX: usize = 64;
const SLUG_MAX: usize = 64;
const SYSTEM_PROMPT_MAX_BYTES: usize = 64 * 1024;
const MAX_FALLBACK_DEPTH: usize = 3;
const VALID_PROVIDER_SCOPES: [&str; 5] = ["anthropic", "openai", "google", "api", "mixed"];
const VALID_POOL_ROLES: [&str; 5] = ["primary", "standard", "overflow", "downgrade", "dedicated"];
const VALID_INTRA_TIER: [&str; 6] = [
    "least_inflight_swrr",
    "balanced",
    "fill",
    "cache_first",
    "ordered",
    "inherit",
];
const VALID_OVERFLOW_POLICIES: [&str; 3] = ["spill_immediately", "wait_then_spill", "strict"];
const VALID_PROMPT_MODES: [&str; 6] = [
    "official",
    "zero_inject",
    "override",
    "append",
    "passthrough",
    "inherit_global",
];
const VALID_PROMPT_PRESETS: [&str; 3] = ["official_full", "official", "official_303"];
const VALID_CLIENT_SYSTEM_POLICIES: [&str; 3] = ["prepend_pool", "append_pool", "replace_client"];
const VALID_JEV_PROFILES: [&str; 4] = [
    "inherit_global",
    "enforce",
    "downgrade_only",
    "bypass_trusted",
];
const VALID_NODE_TYPES: [&str; 4] = ["claude_vm", "codex_vm", "gemini_env", "api_endpoint"];

/// `SCHEDULER_POOL_DEFAULTS` (scheduler-pools-repo.mjs:20).
fn default_of(k: &str) -> Value {
    match k {
        "description" | "system_prompt_text" => json!(""),
        "enabled" | "machine_sticky_enabled" | "session_sticky_enabled" => json!(true),
        "exclusive_members" | "allow_cross_prompt_fallback" => json!(false),
        "provider_scope" => json!("mixed"),
        "pool_role" => json!("standard"),
        "sort_order" => json!(0),
        "session_busy_wait_ms" => json!(5000),
        "intra_tier_strategy" => json!("inherit"),
        "session_queue_max" => json!(16),
        "session_queue_timeout_ms" => json!(60000),
        "queue_wait_ms" => json!(15000),
        "queue_max" => json!(50),
        "machine_ttl_seconds" => json!(604800),
        "session_ttl_seconds" => json!(86400),
        "session_overflow_policy" => json!("wait_then_spill"),
        "system_prompt_preset" => json!("official_full"),
        "client_system_policy" => json!("prepend_pool"),
        "jev_profile" => json!("inherit_global"),
        _ => Value::Null,
    }
}

/// `parseIntInRange(value, min, max, field)`.
fn parse_int_in_range(v: &Value, min: f64, max: f64, field: &str) -> Result<f64, PoolErr> {
    let x = to_number(v);
    if !x.is_finite() || x.fract() != 0.0 || x < min || x > max {
        return Err(bad(
            &format!("invalid_{field}"),
            format!(
                "{field} 必须是 {}–{} 之间的整数",
                to_js_string(&n(min)),
                to_js_string(&n(max))
            ),
        ));
    }
    Ok(x)
}

/// `/^[a-z0-9_.:-]{1,64}$/i`.
fn runtime_capability_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}

/// An item pattern and its message.
type Pattern<'a> = Option<(fn(&str) -> bool, &'a str)>;

/// `normalizeStringListField(raw, { code, invalidMessage, pattern, invalidItemMessage })`.
fn string_list(
    raw: &Value,
    code: &str,
    invalid: &str,
    pattern: Pattern<'_>,
) -> Result<Vec<Value>, PoolErr> {
    match raw {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => {
            let mut out: Vec<Value> = Vec::new();
            let mut seen = HashSet::new();
            for item in items {
                if pattern.is_some() && !item.is_string() {
                    return Err(bad(code, pattern.map_or(invalid, |p| p.1)));
                }
                let s = if item.is_null() {
                    String::new()
                } else {
                    js_str(item)
                };
                let t = js_trim(&s).to_owned();
                if t.is_empty() {
                    if let Some((_, m)) = pattern {
                        return Err(bad(code, m));
                    }
                    continue;
                }
                if let Some((f, m)) = pattern {
                    if !f(&t) {
                        return Err(bad(code, m));
                    }
                }
                if !seen.insert(t.clone()) {
                    continue;
                }
                out.push(Value::String(t));
                if out.len() >= 32 {
                    break;
                }
            }
            Ok(out)
        }
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                return Ok(Vec::new());
            }
            if t.starts_with('[') {
                let parsed =
                    vm2_core::jscompat_local::json::parse(t).map_err(|_| bad(code, invalid))?;
                if !parsed.is_array() {
                    return Err(bad(code, invalid));
                }
                return string_list(&parsed, code, invalid, pattern);
            }
            let parts: Vec<Value> = t
                .split(',')
                .map(|p| js_trim(p).to_owned())
                .filter(|p| !p.is_empty())
                .map(Value::String)
                .collect();
            string_list(&Value::Array(parts), code, invalid, pattern)
        }
        _ => Err(bad(code, invalid)),
    }
}

/// `validatePromptPolicy({ provider_scope, system_prompt_mode, system_prompt_text })`.
fn validate_prompt_policy(scope: &str, mode: &str, text: &str) -> Result<(), PoolErr> {
    if !VALID_PROMPT_MODES.contains(&mode) {
        return Err(bad(
            "invalid_system_prompt_mode",
            format!("不支持的 system_prompt_mode: {mode}"),
        ));
    }
    if is_prompt_locked_provider(scope) && mode != "passthrough" {
        return Err(bad(
            "pool_prompt_unsupported_provider",
            format!("provider_scope={scope} 不支持池级 System Prompt 注入，必须锁定为 passthrough"),
        ));
    }
    if mode == "override" || mode == "append" {
        if js_trim(text).is_empty() {
            return Err(bad(
                "prompt_empty",
                "override / append 模式下 system_prompt_text 不能为空",
            ));
        }
        let bytes = text.len();
        if bytes > SYSTEM_PROMPT_MAX_BYTES {
            return Err(bad(
                "prompt_too_large",
                format!("提示词正文超出 64 KiB 上限（当前 {bytes} 字节）"),
            ));
        }
    }
    Ok(())
}

/// `clampDefaultInt(raw, min, max, fallback)`.
fn clamp_default_int(raw: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    match raw {
        None | Some(Value::Null) | Some(Value::Bool(_)) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        Some(v) => {
            let x = to_number(v);
            if !x.is_finite() {
                fallback
            } else {
                x.trunc().clamp(min, max)
            }
        }
    }
}

/// `validateAndNormalizePoolInput` helper for `intra_tier_strategy`: new pools default to
/// `"inherit"`, PATCH preserves existing values when omitted, and `null`/`""`/case-insensitive
/// `"inherit"` normalize to `"inherit"`.
fn normalize_intra_tier_strategy_input(
    raw: Option<&Value>,
    existing: Option<&Value>,
) -> Result<String, PoolErr> {
    if let Some(v) = raw {
        if v.is_null() {
            return Ok("inherit".to_owned());
        }
        let Some(raw_str) = v.as_str() else {
            let shown = js_str(v);
            return Err(bad(
                "invalid_intra_tier_strategy",
                format!("不支持的 intra_tier_strategy: {shown}"),
            ));
        };
        let trimmed = js_trim(raw_str);
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
            return Ok("inherit".to_owned());
        }
        if VALID_INTRA_TIER.contains(&trimmed) {
            return Ok(trimmed.to_owned());
        }
        return Err(bad(
            "invalid_intra_tier_strategy",
            format!("不支持的 intra_tier_strategy: {trimmed}"),
        ));
    }
    let fallback = nn(existing)
        .map(to_js_string)
        .unwrap_or_else(|| "inherit".to_owned());
    let trimmed = js_trim(&fallback);
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        return Ok("inherit".to_owned());
    }
    if VALID_INTRA_TIER.contains(&trimmed) {
        return Ok(trimmed.to_owned());
    }
    Err(bad(
        "invalid_intra_tier_strategy",
        format!("不支持的 intra_tier_strategy: {trimmed}"),
    ))
}

/// `validateAndNormalizePoolInput(body, { existing, routing })` → the normalized input object.
pub fn validate_pool_input(
    body: &Value,
    existing: Option<&Value>,
    routing: &Value,
) -> Result<Map<String, Value>, PoolErr> {
    let empty = Map::new();
    let raw = body.as_object().unwrap_or(&empty);
    let has = |k: &str| raw.contains_key(k);
    let ex = |k: &str| existing.and_then(|e| e.get(k));
    let ex_or_default = |k: &str| nn(ex(k)).cloned().unwrap_or_else(|| default_of(k));
    let s = |v: &Value| js_str(v);

    // String(raw.name || '').trim()
    let name = if has("name") {
        let v = &raw["name"];
        js_trim(&if truthy(v) { s(v) } else { String::new() }).to_owned()
    } else {
        ex("name").map(to_js_string).unwrap_or_default()
    };
    if name.is_empty() || name.encode_utf16().count() > NAME_MAX {
        return Err(bad(
            "invalid_pool_name",
            format!("分组池名称需要 1–{NAME_MAX} 个字符"),
        ));
    }
    let mut slug = match existing {
        Some(e) => e.get("slug").map(to_js_string).unwrap_or_default(),
        None => slugify_pool_name(&name, ""),
    };
    if has("slug") {
        let v = &raw["slug"];
        let t = js_trim(&if truthy(v) { s(v) } else { String::new() }).to_owned();
        if !t.is_empty() {
            slug = js_trim(&s(v)).to_lowercase();
        }
    }
    let slug_ok = !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug.as_bytes()[0].is_ascii_alphanumeric()
        && !slug.as_bytes()[0].is_ascii_uppercase()
        && slug
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
    if !slug_ok {
        return Err(bad(
            "invalid_pool_slug",
            format!("slug 须为 1–{SLUG_MAX} 位小写字母/数字/连字符/下划线"),
        ));
    }

    let raw_scope = if has("provider_scope") {
        js_trim(&s(&raw["provider_scope"])).to_lowercase()
    } else if existing.is_some() {
        ex("provider_scope").map(to_js_string).unwrap_or_default()
    } else {
        "mixed".into()
    };
    let provider_scope = if raw_scope == "gemini" {
        "google".to_owned()
    } else {
        raw_scope
    };
    if !VALID_PROVIDER_SCOPES.contains(&provider_scope.as_str()) {
        let shown = raw.get("provider_scope").map_or("undefined".into(), s);
        return Err(bad(
            "invalid_provider_scope",
            format!("不支持的 provider_scope: {shown}"),
        ));
    }

    let pick_enum = |k: &str, valid: &[&str], code: &str| -> Result<String, PoolErr> {
        let v = if has(k) {
            js_trim(&s(&raw[k])).to_owned()
        } else {
            to_js_string(&ex_or_default(k))
        };
        if !valid.contains(&v.as_str()) {
            return Err(bad(code, format!("不支持的 {k}: {v}")));
        }
        Ok(v)
    };
    let pool_role = pick_enum("pool_role", &VALID_POOL_ROLES, "invalid_pool_role")?;
    let intra_tier_strategy = normalize_intra_tier_strategy_input(
        has("intra_tier_strategy").then(|| &raw["intra_tier_strategy"]),
        ex("intra_tier_strategy"),
    )?;
    let session_overflow_policy = pick_enum(
        "session_overflow_policy",
        &VALID_OVERFLOW_POLICIES,
        "invalid_session_overflow_policy",
    )?;
    let jev_profile = pick_enum("jev_profile", &VALID_JEV_PROFILES, "invalid_jev_profile")?;

    let system_prompt_mode = if has("system_prompt_mode") {
        js_trim(&s(&raw["system_prompt_mode"])).to_lowercase()
    } else if existing.is_some() {
        ex("system_prompt_mode")
            .map(to_js_string)
            .unwrap_or_default()
    } else {
        default_system_prompt_mode_for_provider(&provider_scope).to_owned()
    };
    let lower_of = |k: &str| -> String {
        let v = if has(k) {
            raw[k].clone()
        } else {
            ex_or_default(k)
        };
        // String(undefined) never happens here: the default is a string.
        js_trim(&if v.is_null() && has(k) {
            "null".to_owned()
        } else {
            s(&v)
        })
        .to_lowercase()
    };
    let raw_preset = lower_of("system_prompt_preset");
    if !VALID_PROMPT_PRESETS.contains(&raw_preset.as_str()) {
        return Err(bad(
            "invalid_system_prompt_preset",
            format!("不支持的 system_prompt_preset: {raw_preset}"),
        ));
    }
    let system_prompt_preset = if raw_preset == "official_303" {
        "official_full".to_owned()
    } else {
        raw_preset
    };
    let client_system_policy = lower_of("client_system_policy");
    if !VALID_CLIENT_SYSTEM_POLICIES.contains(&client_system_policy.as_str()) {
        return Err(bad(
            "invalid_client_system_policy",
            format!("不支持的 client_system_policy: {client_system_policy}"),
        ));
    }
    let system_prompt_text = if has("system_prompt_text") {
        match &raw["system_prompt_text"] {
            Value::Null => String::new(),
            v => s(v),
        }
    } else {
        to_js_string(&ex_or_default("system_prompt_text"))
    };
    validate_prompt_policy(&provider_scope, &system_prompt_mode, &system_prompt_text)?;

    // Sticky TTL defaults: the global routing.sticky values for a new pool.
    let sticky = routing.get("sticky").filter(|v| v.is_object());
    let sticky_default = |k: &str| -> Value {
        if existing.is_some() {
            return default_of(k);
        }
        let g = |a: &str, b: &str| nn(at(sticky, &[a])).or_else(|| at(sticky, &[b]));
        match k {
            "machine_ttl_seconds" => n(clamp_default_int(
                g("machine_ttl_seconds", "device_ttl_seconds"),
                60.0,
                2_592_000.0,
                604_800.0,
            )),
            _ => n(clamp_default_int(
                g("session_ttl_seconds", "ttl_seconds"),
                60.0,
                604_800.0,
                86_400.0,
            )),
        }
    };
    let int_field = |k: &str, min: f64, max: f64, sticky_ttl: bool| -> Result<Value, PoolErr> {
        if has(k) {
            return Ok(n(parse_int_in_range(&raw[k], min, max, k)?));
        }
        Ok(nn(ex(k)).cloned().unwrap_or_else(|| {
            if sticky_ttl {
                sticky_default(k)
            } else {
                default_of(k)
            }
        }))
    };
    let machine_ttl_seconds = int_field("machine_ttl_seconds", 60.0, 2_592_000.0, true)?;
    let session_ttl_seconds = int_field("session_ttl_seconds", 60.0, 604_800.0, true)?;
    let session_queue_max = int_field("session_queue_max", 1.0, 128.0, false)?;
    let session_queue_timeout_ms = int_field("session_queue_timeout_ms", 1000.0, 300_000.0, false)?;
    let queue_wait_ms = int_field("queue_wait_ms", 0.0, 600_000.0, false)?;
    let queue_max = int_field("queue_max", 1.0, 999.0, false)?;
    let session_busy_wait_ms = int_field("session_busy_wait_ms", 0.0, 30_000.0, false)?;
    let unbound_idle = if has("unbound_idle_first_window_seconds") {
        let v = &raw["unbound_idle_first_window_seconds"];
        if v.is_null() || js_trim(&s(v)).is_empty() {
            Value::Null
        } else {
            n(parse_int_in_range(
                v,
                0.0,
                86_400.0,
                "unbound_idle_first_window_seconds",
            )?)
        }
    } else {
        nn(ex("unbound_idle_first_window_seconds"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let sort_order = int_field("sort_order", -10_000.0, 10_000.0, false)?;

    let plan_tags = if has("plan_tags") || has("plan_tags_json") {
        let v = raw
            .get("plan_tags")
            .or_else(|| raw.get("plan_tags_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_plan_tags",
            "plan_tags 必须是字符串数组",
            None,
        )?)
    } else {
        nn(ex("plan_tags")).cloned().unwrap_or(json!([]))
    };
    let caps = if has("required_runtime_capabilities") || has("required_runtime_capabilities_json")
    {
        let v = raw
            .get("required_runtime_capabilities")
            .or_else(|| raw.get("required_runtime_capabilities_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_required_runtime_capabilities",
            "required_runtime_capabilities 必须是字符串数组",
            Some((
                runtime_capability_ok,
                "required_runtime_capabilities 项必须是 1–64 位字母/数字/下划线/点/冒号/连字符",
            )),
        )?)
    } else {
        nn(ex("required_runtime_capabilities"))
            .cloned()
            .unwrap_or(json!([]))
    };
    let fallback_pool_id = if has("fallback_pool_id") {
        let v = &raw["fallback_pool_id"];
        if v.is_null() || js_trim(&s(v)).is_empty() {
            Value::Null
        } else {
            json!(js_trim(&s(v)))
        }
    } else {
        nn(ex("fallback_pool_id")).cloned().unwrap_or(Value::Null)
    };
    let flag = |k: &str| -> Value {
        if has(k) {
            Value::Bool(truthy(&raw[k]))
        } else {
            nn(ex(k)).cloned().unwrap_or_else(|| default_of(k))
        }
    };
    let enabled = flag("enabled");
    let exclusive_members = flag("exclusive_members");
    let locked = is_prompt_locked_provider(&provider_scope);
    let allow_cross = if locked {
        Value::Bool(false)
    } else {
        flag("allow_cross_prompt_fallback")
    };
    let description = if has("description") {
        match &raw["description"] {
            Value::Null => String::new(),
            v => s(v),
        }
    } else {
        ex("description").map(to_js_string).unwrap_or_default()
    };

    let mut out = Map::new();
    if existing.is_none() {
        if let Some(id) = raw.get("id").filter(|v| truthy(v)) {
            out.insert("id".into(), json!(js_trim(&s(id))));
        }
    }
    out.insert("name".into(), json!(name));
    out.insert("slug".into(), json!(slug));
    out.insert("description".into(), json!(description));
    out.insert("enabled".into(), enabled);
    out.insert("exclusive_members".into(), exclusive_members);
    out.insert("provider_scope".into(), json!(provider_scope));
    out.insert("plan_tags".into(), plan_tags);
    out.insert("pool_role".into(), json!(pool_role));
    out.insert("sort_order".into(), sort_order);
    out.insert("fallback_pool_id".into(), fallback_pool_id);
    out.insert("allow_cross_prompt_fallback".into(), allow_cross);
    out.insert("intra_tier_strategy".into(), json!(intra_tier_strategy));
    out.insert("session_queue_max".into(), session_queue_max);
    out.insert("session_queue_timeout_ms".into(), session_queue_timeout_ms);
    out.insert("queue_wait_ms".into(), queue_wait_ms);
    out.insert("queue_max".into(), queue_max);
    out.insert(
        "machine_sticky_enabled".into(),
        flag("machine_sticky_enabled"),
    );
    out.insert("machine_ttl_seconds".into(), machine_ttl_seconds);
    out.insert(
        "session_sticky_enabled".into(),
        flag("session_sticky_enabled"),
    );
    out.insert("session_ttl_seconds".into(), session_ttl_seconds);
    out.insert("session_busy_wait_ms".into(), session_busy_wait_ms);
    out.insert(
        "session_overflow_policy".into(),
        json!(session_overflow_policy),
    );
    out.insert("unbound_idle_first_window_seconds".into(), unbound_idle);
    out.insert("system_prompt_mode".into(), json!(system_prompt_mode));
    out.insert("system_prompt_preset".into(), json!(system_prompt_preset));
    out.insert(
        "system_prompt_text".into(),
        json!(if locked {
            String::new()
        } else {
            system_prompt_text
        }),
    );
    out.insert("client_system_policy".into(), json!(client_system_policy));
    out.insert("jev_profile".into(), json!(jev_profile));
    let allowed_models = if has("allowed_models") || has("allowed_models_json") {
        let v = raw
            .get("allowed_models")
            .or_else(|| raw.get("allowed_models_json"))
            .unwrap();
        Value::Array(string_list(
            v,
            "invalid_allowed_models",
            "allowed_models 必须是字符串数组",
            None,
        )?)
    } else {
        nn(ex("allowed_models")).cloned().unwrap_or(json!([]))
    };
    let prompt_mask_mode = if locked {
        "inherit".to_owned()
    } else if has("prompt_mask_mode") {
        let v = &raw["prompt_mask_mode"];
        let s_raw = if v.is_null() {
            String::new()
        } else {
            js_trim(&js_str(v)).to_ascii_lowercase()
        };
        match s_raw.as_str() {
            "" | "inherit" => "inherit".to_owned(),
            "on" => "on".to_owned(),
            "off" => "off".to_owned(),
            other => {
                return Err(bad(
                    "invalid_prompt_mask_mode",
                    format!("不支持的 prompt_mask_mode: {other}"),
                ));
            }
        }
    } else {
        ex("prompt_mask_mode")
            .and_then(Value::as_str)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "on" => "on",
                "off" => "off",
                _ => "inherit",
            })
            .unwrap_or("inherit")
            .to_owned()
    };
    let parsed_thinking_sig_mode = if has("thinking_signature_replace_mode") {
        let v = &raw["thinking_signature_replace_mode"];
        let s_raw = if v.is_null() {
            String::new()
        } else {
            js_trim(&js_str(v)).to_ascii_lowercase()
        };
        match s_raw.as_str() {
            "" | "inherit" => "inherit".to_owned(),
            "on" => "on".to_owned(),
            "off" => "off".to_owned(),
            other => {
                return Err(bad(
                    "invalid_thinking_signature_replace_mode",
                    format!("不支持的 thinking_signature_replace_mode: {other}"),
                ));
            }
        }
    } else {
        ex("thinking_signature_replace_mode")
            .and_then(Value::as_str)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "on" => "on",
                "off" => "off",
                _ => "inherit",
            })
            .unwrap_or("inherit")
            .to_owned()
    };
    let thinking_signature_replace_mode = if locked || system_prompt_mode != "zero_inject" {
        "inherit".to_owned()
    } else {
        parsed_thinking_sig_mode
    };
    let claude_client_policy = if has("claude_client_policy") {
        let v = &raw["claude_client_policy"];
        if v.is_null() {
            Value::Null
        } else {
            let s_raw = js_trim(&js_str(v)).to_ascii_lowercase();
            match s_raw.as_str() {
                "" | "inherit" | "default" => Value::Null,
                "off" | "claude_code" | "claude_code_or_omp" => json!(s_raw),
                other => {
                    return Err(bad(
                        "invalid_claude_client_policy",
                        format!("不支持的 claude_client_policy: {other}"),
                    ));
                }
            }
        }
    } else {
        nn(ex("claude_client_policy"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    out.insert("required_runtime_capabilities".into(), caps);
    out.insert("allowed_models".into(), allowed_models);
    out.insert("prompt_mask_mode".into(), json!(prompt_mask_mode));
    out.insert(
        "thinking_signature_replace_mode".into(),
        json!(thinking_signature_replace_mode),
    );
    out.insert("claude_client_policy".into(), claude_client_policy);
    let foreign = raw
        .get("reject_foreign_session")
        .or_else(|| ex("reject_foreign_session"))
        .cloned()
        .unwrap_or(Value::Null);
    if !foreign.is_null() && !matches!(foreign.as_str(), Some("off" | "observe" | "enforce")) {
        return Err(bad(
            "invalid_reject_foreign_session",
            "外来会话策略必须是 null、off、observe 或 enforce",
        ));
    }
    out.insert("reject_foreign_session".into(), foreign);
    Ok(out)
}

/// `validateFallbackChain({ poolId, nextFallbackId, sourcePool, allPools })` → warnings.
pub fn validate_fallback_chain(
    pool_id: &str,
    next_fallback: Option<&str>,
    source: &Value,
    all: &[Value],
) -> Result<Vec<Value>, PoolErr> {
    let id_of = |p: &Value| p.get("id").map(to_js_string).unwrap_or_default();
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let fb_of = |p: &Value| {
        p.get("fallback_pool_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
    };
    // `simulated`: every pool, the source replaced (or appended) with the next fallback.
    let mut simulated: Vec<(String, Value)> = all.iter().map(|p| (id_of(p), p.clone())).collect();
    let mut src = source.clone();
    if let Some(o) = src.as_object_mut() {
        o.insert("id".into(), json!(pool_id));
        o.insert(
            "fallback_pool_id".into(),
            next_fallback.map_or(Value::Null, |f| json!(f)),
        );
    }
    match simulated.iter_mut().find(|(id, _)| id == pool_id) {
        Some(slot) => slot.1 = src.clone(),
        None => simulated.push((pool_id.to_owned(), src.clone())),
    }
    let get = |id: &str| simulated.iter().find(|(k, _)| k == id).map(|(_, v)| v);
    let check_from = |start: &str| -> Result<(), PoolErr> {
        let Some(st) = get(start) else {
            return Ok(());
        };
        let Some(mut cur) = fb_of(st) else {
            return Ok(());
        };
        let mut seen = vec![start.to_owned()];
        loop {
            if cur == start || seen.contains(&cur) {
                let mut chain = seen.clone();
                chain.push(cur.clone());
                return Err(bad(
                    "fallback_cycle",
                    format!("检测到 Fallback 环形引用：{}", chain.join(" -> ")),
                ));
            }
            let Some(target) = get(&cur) else {
                return Err(bad(
                    "fallback_pool_not_found",
                    format!("Fallback 目标池不存在: {cur}"),
                ));
            };
            seen.push(cur.clone());
            if seen.len() > MAX_FALLBACK_DEPTH {
                return Err(bad(
                    "fallback_depth_exceeded",
                    format!("Fallback 链长度不能超过 {MAX_FALLBACK_DEPTH} 层"),
                ));
            }
            match fb_of(target) {
                Some(f) => cur = f,
                None => return Ok(()),
            }
        }
    };
    let mut warnings = Vec::new();
    let locked = |p: &Value| is_prompt_locked_provider(&str_of(p, "provider_scope"));
    if let Some(next) = next_fallback {
        if next == pool_id {
            return Err(bad("fallback_self", "Fallback 目标不能指向自身"));
        }
        let Some(target) = all.iter().find(|p| id_of(p) == next) else {
            return Err(bad(
                "fallback_pool_not_found",
                format!("Fallback 目标池不存在: {next}"),
            ));
        };
        check_from(pool_id)?;
        let involves = !locked(source) && !locked(target);
        let (sm, tm) = (
            str_of(source, "system_prompt_mode"),
            str_of(target, "system_prompt_mode"),
        );
        if involves && sm != tm {
            if !source
                .get("allow_cross_prompt_fallback")
                .is_some_and(truthy)
            {
                return Err(bad(
                    "fallback_cross_prompt_forbidden",
                    format!(
                        "目标池「{}」的 Prompt 模式（{tm}）与本池（{sm}）不一致；默认禁止跨 Prompt 回落",
                        str_of(target, "name")
                    ),
                ));
            }
            warnings.push(json!({
                "code": "fallback_cross_prompt",
                "target_pool_id": target.get("id").cloned().unwrap_or(Value::Null),
                "message": format!("已开启跨 Prompt 回落：{sm} -> {tm}"),
            }));
        }
    }
    for (pid, p) in &simulated {
        if pid != pool_id && fb_of(p).is_some() {
            check_from(pid)?;
            if fb_of(p).as_deref() == Some(pool_id) {
                let involves = !locked(p) && !locked(source);
                let (pm, sm) = (
                    str_of(p, "system_prompt_mode"),
                    str_of(source, "system_prompt_mode"),
                );
                if involves && pm != sm {
                    if !p.get("allow_cross_prompt_fallback").is_some_and(truthy) {
                        return Err(bad(
                            "fallback_cross_prompt_forbidden",
                            format!(
                                "上游池「{}」的 Fallback 指向本池且未开启跨 Prompt 回落（{pm} -> {sm}）",
                                str_of(p, "name")
                            ),
                        ));
                    }
                    warnings.push(json!({
                        "code": "fallback_cross_prompt",
                        "source_pool_id": p.get("id").cloned().unwrap_or(Value::Null),
                        "target_pool_id": pool_id,
                        "message": format!("上游池「{}」已开启跨 Prompt 回落：{pm} -> {sm}", str_of(p, "name")),
                    }));
                }
            }
        }
    }
    Ok(warnings)
}

fn as_js(v: &Value) -> vm2_slot::jscompat_local::json::JsValue {
    vm2_slot::json_bridge::from_serde(v)
}

/// `isCodexVm(vm)`.
fn is_codex_vm(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&as_js(vm))
}

/// `resolveKernelDataplane(vm, routing)`.
fn kernel_dataplane(vm: &Value, routing: &Value) -> Value {
    vm2_slot::engine::resolve_kernel_dataplane(&as_js(vm), &as_js(routing))
        .map_or(Value::Null, |s| json!(s))
}

/// `runtimeKindOfVm(vm, routing)`.
pub fn runtime_kind_of_vm(vm: Option<&Value>, routing: &Value) -> Value {
    let Some(vm) = vm else {
        return Value::Null;
    };
    if is_codex_vm(vm) {
        return json!("codex");
    }
    if let Some(k) = vm.get("runtime_kind").and_then(Value::as_str) {
        if k == "crag" || k == "cli-node" {
            return json!(k);
        }
    }
    if at(Some(vm), &["kernel_installation", "kernel"]).and_then(Value::as_str) == Some("crag")
        || at(Some(vm), &["runtime", "runtime_variant"]).and_then(Value::as_str) == Some("crag-v2")
    {
        return json!("crag");
    }
    if kernel_dataplane(vm, routing).as_str() == Some("crag") {
        return json!("crag");
    }
    json!("cli-node")
}

/// `evaluatePoolMemberConflicts({ targetPool, members, allPools, vmById, routing })` → warnings.
pub fn evaluate_member_conflicts(
    target: &Value,
    members: &[Value],
    all: &[Value],
    vm_by_id: &HashMap<String, Value>,
    routing: &Value,
) -> Result<Vec<Value>, PoolErr> {
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let not_false = |v: Option<&Value>| v != Some(&Value::Bool(false));
    let target_id = str_of(target, "id");
    let mut warnings = Vec::new();
    for cand in members.iter().filter(|m| not_false(m.get("enabled"))) {
        let (ct, ci) = (str_of(cand, "node_type"), str_of(cand, "node_id"));
        let holders: Vec<&Value> = all
            .iter()
            .filter(|p| {
                str_of(p, "id") != target_id
                    && p.get("members")
                        .and_then(Value::as_array)
                        .is_some_and(|ms| {
                            ms.iter().any(|m| {
                                not_false(m.get("enabled"))
                                    && str_of(m, "node_type") == ct
                                    && str_of(m, "node_id") == ci
                            })
                        })
            })
            .collect();
        if holders.is_empty() {
            continue;
        }
        let names = |ps: &[&Value]| {
            ps.iter()
                .map(|p| str_of(p, "name"))
                .collect::<Vec<_>>()
                .join("、")
        };
        let ids = |ps: &[&Value]| {
            json!(
                ps.iter()
                    .map(|p| p.get("id").cloned().unwrap_or(Value::Null))
                    .collect::<Vec<_>>()
            )
        };
        if target.get("exclusive_members").is_some_and(truthy) {
            let mut e = bad(
                "exclusive_member_conflict",
                format!(
                    "本池已开启成员独占（exclusive_members），节点 {ct}:{ci} 已属于其他池：{}",
                    names(&holders)
                ),
            );
            e.conflicting_pools = Some(Box::new(ids(&holders)));
            return Err(e);
        }
        let exclusive: Vec<&Value> = holders
            .iter()
            .copied()
            .filter(|p| p.get("exclusive_members").is_some_and(truthy))
            .collect();
        if !exclusive.is_empty() {
            let mut e = bad(
                "exclusive_member_conflict",
                format!("节点 {ct}:{ci} 已被独占池占用：{}", names(&exclusive)),
            );
            e.conflicting_pools = Some(Box::new(ids(&exclusive)));
            return Err(e);
        }
        let target_scope = str_of(target, "provider_scope");
        if ct == "claude_vm"
            && not_false(target.get("enabled"))
            && !is_prompt_locked_provider(&target_scope)
        {
            let mode = str_of(target, "system_prompt_mode");
            let conflicts: Vec<&Value> = holders
                .iter()
                .copied()
                .filter(|p| {
                    not_false(p.get("enabled"))
                        && !is_prompt_locked_provider(&str_of(p, "provider_scope"))
                        && str_of(p, "system_prompt_mode") != mode
                })
                .collect();
            if !conflicts.is_empty() {
                let summary: Vec<Value> = conflicts
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p.get("id").cloned().unwrap_or(Value::Null),
                            "name": p.get("name").cloned().unwrap_or(Value::Null),
                            "system_prompt_mode": p.get("system_prompt_mode").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                let kind = runtime_kind_of_vm(vm_by_id.get(&ci), routing);
                if kind.as_str() != Some("crag") {
                    let mut e = bad(
                        "cli_node_prompt_conflict",
                        format!(
                            "旧式 cli-node 槽位 {ci} 禁止同时加入不同 System Prompt 模式的启用池（冲突池：{}）",
                            names(&conflicts)
                        ),
                    );
                    e.conflicting_pools = Some(Box::new(Value::Array(summary)));
                    return Err(e);
                }
                let listed = conflicts
                    .iter()
                    .map(|p| format!("{}:{}", str_of(p, "name"), str_of(p, "system_prompt_mode")))
                    .collect::<Vec<_>>()
                    .join("、");
                warnings.push(json!({
                    "code": "crag_cross_prompt",
                    "node_type": ct,
                    "node_id": ci,
                    "conflicting_pools": summary,
                    "message": format!("风控警告：Anthropic CRAG VM {ci} 同时属于不同 Prompt 模式池（{listed}），已按 D1 允许复用"),
                }));
            }
        }
    }
    Ok(warnings)
}

/// Whether a pool sends its members' requests without the official system prompt.
fn is_zero_inject(pool: &Value) -> bool {
    pool.get("system_prompt_mode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("zero_inject"))
}

/// The Claude slots this write moves into zero-inject: every member when the pool is created with
/// it or switches to it, otherwise only the members it did not have. Disabled members count, so
/// enabling one later needs no second check.
fn slots_entering_zero_inject(
    existing: Option<&Value>,
    target: &Value,
    members: &[Value],
) -> Vec<String> {
    if !is_zero_inject(target) {
        return Vec::new();
    }
    let claude_ids = |list: &[Value]| -> Vec<String> {
        list.iter()
            .filter(|m| m.get("node_type").and_then(Value::as_str) == Some("claude_vm"))
            .filter_map(|m| m.get("node_id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    };
    let known = existing
        .filter(|pool| is_zero_inject(pool))
        .and_then(|pool| pool.get("members").and_then(Value::as_array))
        .map(|list| claude_ids(list))
        .unwrap_or_default();
    let mut entering = claude_ids(members);
    entering.retain(|id| !known.contains(id));
    entering
}

/// Enforce proxy `/24` exclusivity, zero-inject datacenter ISP restriction, and legacy
/// `official_full` -> `zero_inject` account switch guard across active Claude VM members.
///
/// Prefers the in-memory `ProxyService::cached_copy()` snapshot when available to avoid
/// full-table `proxies().load_all()` PG queries on every pool write.
#[allow(clippy::too_many_arguments)]
async fn evaluate_pool_risk_guards(
    p7: &crate::p7::P7Deps,
    existing: Option<&Value>,
    target: &Value,
    members: &[Value],
    vm_by_id: &HashMap<String, Value>,
    routing: &Value,
    now_ms: i64,
    confirm_legacy_persona_switch: bool,
) -> Result<Vec<Value>, PoolErr> {
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let not_false = |v: Option<&Value>| v != Some(&Value::Bool(false));
    let mut warnings = Vec::new();
    let pool_id = str_of(target, "id");
    let pool_name = str_of(target, "name");
    let target_is_zero = is_zero_inject(target);

    if target_is_zero
        && str_of(target, "session_overflow_policy").eq_ignore_ascii_case("spill_immediately")
    {
        warnings.push(json!({
            "code": "zero_inject_spill_immediately",
            "message": "风险提示：零注入池建议将 session_overflow_policy 设为 wait_then_spill 且 session_busy_wait_ms >= 5000，避免高并发会话瞬间横向扩散。"
        }));
    }

    let entering = slots_entering_zero_inject(existing, target, members);
    if !entering.is_empty() {
        let routing_js = vm2_slot::json_bridge::from_serde(routing);
        for vm_id in &entering {
            let Some(vm) = vm_by_id.get(vm_id) else {
                continue;
            };
            let prev_persona = vm2_slot::kernel_config::resolve_slot_persona_preset(
                &vm2_slot::json_bridge::from_serde(vm),
                &routing_js,
            );
            let created_ms = vm2_slot::proxy_risk::parse_timestamp_ms(vm.get("created_at"));
            if let Some(check) = vm2_slot::proxy_risk::check_legacy_persona_zero_switch(
                vm_id,
                created_ms,
                now_ms,
                prev_persona,
                true,
                confirm_legacy_persona_switch,
            ) {
                if check.blocked {
                    return Err(PoolErr {
                        status: Some(StatusCode::CONFLICT.as_u16()),
                        code: "legacy_persona_switch_blocked".into(),
                        message: check.message,
                        conflicting_pools: None,
                    });
                }
                warnings.push(json!({
                    "code": "legacy_persona_switch_confirmed",
                    "node_id": vm_id,
                    "age_days": check.age_days,
                    "message": check.message,
                }));
            }
        }
    }

    let claude_ids: Vec<String> = members
        .iter()
        .filter(|m| not_false(m.get("enabled")) && str_of(m, "node_type") == "claude_vm")
        .map(|m| str_of(m, "node_id"))
        .filter(|id| !id.is_empty())
        .collect();
    if claude_ids.is_empty() {
        return Ok(warnings);
    }

    let rows: Option<Vec<Map<String, Value>>> = if let Some(svc) = p7.proxies.as_deref() {
        let snap = svc.cached_copy();
        Some(
            snap.rows
                .iter()
                .map(|p| {
                    let mut m = vm2_slot::json_bridge::obj_to_serde(p);
                    let ids = vm2_slot::exit::bound_vm_ids_of(p);
                    m.insert(
                        "bound_vm_id".into(),
                        vm2_slot::exit::encode_bound_vm_ids(&ids)
                            .map_or(Value::Null, Value::String),
                    );
                    m
                })
                .collect(),
        )
    } else {
        p7.store.proxies().load_all().await.ok()
    };
    if let Some(rows) = rows {
        let enforce = crate::handlers::proxies::proxy_risk_enforce_enabled();
        warnings.extend(evaluate_pool_proxy_risk(
            &pool_id,
            &pool_name,
            target_is_zero,
            &claude_ids,
            &rows,
            enforce,
        )?);
    }

    Ok(warnings)
}

/// Evaluate same-pool `/24` subnet collision and zero-inject datacenter ISP risk over loaded
/// proxy rows. Defaults to warn-only (`enforce == false`): logs structured warnings and returns
/// them in `Ok(warnings)` so downstream UIs can highlight risk in red; returns 409 CONFLICT only
/// when `KIN_PROXY_RISK_ENFORCE` is explicitly enabled (`enforce == true`).
fn evaluate_pool_proxy_risk(
    pool_id: &str,
    pool_name: &str,
    target_is_zero: bool,
    claude_ids: &[String],
    rows: &[Map<String, Value>],
    enforce: bool,
) -> Result<Vec<Value>, PoolErr> {
    let mut warnings = Vec::new();
    let mut vm_subnets: HashMap<String, (Option<String>, String)> = HashMap::new();
    let mut vm_dc_isp: HashMap<String, (Option<String>, &'static str)> = HashMap::new();
    for row in rows {
        let rv = Value::Object(row.clone());
        let pid = rv.get("id").and_then(Value::as_str).map(str::to_owned);
        let subnet = vm2_slot::proxy_risk::proxy_slash24(&rv);
        let (tier, matched_isp) = vm2_slot::proxy_risk::classify_proxy_value(&rv);
        let bound = vm2_slot::exit::parse_bound_vm_ids(
            rv.get("bound_vm_id")
                .map(vm2_slot::json_bridge::from_serde)
                .as_ref(),
        );
        for vm_id in bound {
            if let Some(ref s) = subnet {
                vm_subnets.insert(vm_id.clone(), (pid.clone(), s.clone()));
            }
            if tier == vm2_slot::proxy_risk::ProxyIspTier::DatacenterHighRisk {
                vm_dc_isp.insert(vm_id, (pid.clone(), matched_isp.unwrap_or("datacenter")));
            }
        }
    }
    let conflicts = vm2_slot::proxy_risk::audit_pool_member_subnets(
        pool_id,
        pool_name,
        &vm_subnets,
        claude_ids,
    );
    if enforce {
        if let Some(first) = conflicts.first() {
            return Err(PoolErr {
                status: Some(StatusCode::CONFLICT.as_u16()),
                code: "proxy_subnet_conflict".into(),
                message: format!(
                    "同池 /24 子网互斥：活跃账号 {} 与 {} 共用 {}，禁止同池绑定以免连坐封号。",
                    first.vm_id, first.peer_vm_id, first.subnet
                ),
                conflicting_pools: None,
            });
        }
    } else {
        for c in &conflicts {
            let msg = format!(
                "同池 /24 子网风控告警：活跃账号 {} 与 {} 共用 {}，存在连坐封号风险。",
                c.vm_id, c.peer_vm_id, c.subnet
            );
            tracing::warn!(
                target: "proxy_risk_warn",
                code = "proxy_subnet_conflict",
                severity = "danger",
                pool_id = %c.pool_id,
                pool_name = %c.pool_name,
                subnet = %c.subnet,
                vm_id = %c.vm_id,
                peer_vm_id = %c.peer_vm_id,
                "[proxy-risk-warn] {msg}"
            );
            warnings.push(json!({
                "code": "proxy_subnet_conflict",
                "severity": "danger",
                "message": msg,
                "details": {
                    "pool_id": c.pool_id,
                    "pool_name": c.pool_name,
                    "subnet": c.subnet,
                    "vm_id": c.vm_id,
                    "peer_vm_id": c.peer_vm_id,
                    "proxy_id": c.proxy_id,
                    "peer_proxy_id": c.peer_proxy_id,
                }
            }));
        }
    }
    if target_is_zero {
        for vm_id in claude_ids {
            if let Some((pid, isp)) = vm_dc_isp.get(vm_id) {
                if enforce {
                    return Err(PoolErr {
                        status: Some(StatusCode::CONFLICT.as_u16()),
                        code: "proxy_datacenter_isp_forbidden".into(),
                        message: format!(
                            "零注入池禁止加入使用高危机房代理（{isp}）的账号 {vm_id}，请先换绑家宽 ISP 代理。"
                        ),
                        conflicting_pools: None,
                    });
                }
                let msg = format!(
                    "零注入池机房代理风控告警：账号 {vm_id} 使用高危机房代理（{isp}），建议换绑家宽 ISP 代理。"
                );
                tracing::warn!(
                    target: "proxy_risk_warn",
                    code = "proxy_datacenter_isp_risk",
                    severity = "danger",
                    pool_id,
                    pool_name,
                    vm_id = %vm_id,
                    proxy_id = ?pid,
                    matched_isp = isp,
                    "[proxy-risk-warn] {msg}"
                );
                warnings.push(json!({
                    "code": "proxy_datacenter_isp_risk",
                    "severity": "danger",
                    "message": msg,
                    "details": {
                        "pool_id": pool_id,
                        "pool_name": pool_name,
                        "vm_id": vm_id,
                        "proxy_id": pid,
                        "matched_isp": isp,
                    }
                }));
            }
        }
    }
    Ok(warnings)
}

/// `normalizeMemberListInput(rawMembers, { vmById, epById })`.
pub fn normalize_member_list(
    raw: Option<&Value>,
    vm_by_id: &HashMap<String, Value>,
    ep_by_id: &HashMap<String, Value>,
) -> Result<Vec<Value>, PoolErr> {
    let Some(Value::Array(items)) = raw else {
        return Err(bad("invalid_pool_members", "members 必须是数组"));
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        if !item.is_object() && !item.is_array() || !truthy(item) {
            return Err(bad("invalid_pool_members", "成员项必须是对象"));
        }
        let field = |k: &str| {
            let v = item.get(k).filter(|v| truthy(v));
            js_trim(&v.map(js_str).unwrap_or_default()).to_owned()
        };
        let node_type = field("node_type");
        let node_id = field("node_id");
        if !VALID_NODE_TYPES.contains(&node_type.as_str()) {
            return Err(bad(
                "invalid_node_type",
                format!("不支持的节点类型: {node_type}"),
            ));
        }
        if node_id.is_empty() {
            return Err(bad("invalid_node_id", "node_id 不能为空"));
        }
        if !seen.insert(format!("{node_type}:{node_id}")) {
            continue;
        }
        if node_type == "claude_vm" || node_type == "codex_vm" {
            match vm_by_id.get(&node_id) {
                Some(vm) => {
                    let expected = if is_codex_vm(vm) {
                        "codex_vm"
                    } else {
                        "claude_vm"
                    };
                    if expected != node_type {
                        return Err(bad(
                            "member_type_mismatch",
                            format!("槽位 {node_id} 实际类型为 {expected}，与 {node_type} 不符"),
                        ));
                    }
                }
                None if !vm_by_id.is_empty() => {
                    return Err(bad("member_not_found", format!("槽位 {node_id} 不存在")));
                }
                None => {}
            }
        }
        if node_type == "api_endpoint" && !ep_by_id.is_empty() && !ep_by_id.contains_key(&node_id) {
            return Err(bad(
                "member_not_found",
                format!("API 渠道 {node_id} 不存在"),
            ));
        }
        let role = match item.get("member_role") {
            None | Some(Value::Null) => "active".to_owned(),
            Some(v) => js_trim(&js_str(v)).to_owned(),
        };
        if role != "active" && role != "standby" {
            return Err(bad(
                "invalid_member_role",
                "member_role 只能是 active 或 standby",
            ));
        }
        let present = |k: &str| {
            item.get(k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        };
        let wt = match present("weight_tier_override") {
            _ if node_type == "codex_vm" => Value::Null,
            Some(v) => n(parse_int_in_range(v, 1.0, 10.0, "weight_tier_override")?),
            None => Value::Null,
        };
        let sw = match present("sub_weight_override") {
            Some(v) => n(parse_int_in_range(v, 1.0, 1000.0, "sub_weight_override")?),
            None => Value::Null,
        };
        let order = match present("member_order") {
            Some(v) => n(parse_int_in_range(v, 0.0, 100_000.0, "member_order")?),
            None => json!(i),
        };
        let prompt_mask_override = match item.get("prompt_mask_override") {
            None | Some(Value::Null) => Value::Null,
            Some(v) => {
                let t = js_trim(&js_str(v)).to_ascii_lowercase();
                match t.as_str() {
                    "" | "inherit" => Value::Null,
                    "on" => json!("on"),
                    "off" => json!("off"),
                    other => {
                        return Err(bad(
                            "invalid_prompt_mask_override",
                            format!("不支持的 prompt_mask_override: {other}"),
                        ));
                    }
                }
            }
        };
        out.push(json!({
            "node_type": node_type,
            "node_id": node_id,
            "enabled": item.get("enabled") != Some(&Value::Bool(false)),
            "member_role": role,
            "weight_tier_override": wt,
            "sub_weight_override": sw,
            "member_order": order,
            "prompt_mask_override": prompt_mask_override,
        }));
    }
    Ok(out)
}

// ------------------------------------------------------------------------- live member view

/// `assembleLiveContext(...)` result.
pub struct LiveCtx {
    pub routing: Value,
    pub vms: Vec<Value>,
    pub vm_by_id: HashMap<String, Value>,
    pub ep_by_id: HashMap<String, Value>,
    pub account_snap: Option<Value>,
    pub pool_snap: Option<Value>,
    pub live_snap: Option<Value>,
    pub live_nodes: HashMap<String, Value>,
    pub gemini_by_id: HashMap<String, Value>,
    pub gemini_prefs: Value,
    /// node key → `(cooldown_until_ms, reason)` of the longest active penalty.
    pub penalties: HashMap<String, (i64, String)>,
    /// PG 034 `scheduler_credential_health_states` keyed by `node_key`.
    pub credential_health: HashMap<String, Value>,
    /// `slotIdentitiesByKey` (`None` = no slot registry).
    pub slot_identities: Option<HashMap<String, Value>>,
    pub now_ms: i64,
}

/// `buildLiveContextAsync(repo, db, { bypass })` / `buildLiveContext(repo)`.
pub async fn build_live_ctx(
    d: &P10Deps,
    store: &vm2_store::Store,
    now_ms: i64,
) -> Result<LiveCtx, PoolErr> {
    let routing = d
        .routing
        .as_ref()
        .map(|r| (*r.current()).clone())
        .unwrap_or_else(|| json!({}));
    // The slot list, endpoints, account snapshot, Gemini prefs and the two scheduler tables are
    // independent reads: run them at once (the pools page used to pay their sum).
    let live = &d.pool_live;
    let pools_repo = store.scheduler_pools();
    let endpoints_repo = store.api_endpoints();
    let (vms, endpoints, account_snap, gemini_prefs, active_penalties, health_states) = tokio::join!(
        d.slots.list(),
        endpoints_repo.list_hydrated(),
        d.accounts.snapshot(),
        live.gemini_prefs(),
        pools_repo.list_active_node_penalties(Some(now_ms)),
        pools_repo.list_credential_health_states(Some(now_ms)),
    );
    let mut vm_by_id = HashMap::new();
    for v in &vms {
        if let Some(id) = v.get("id") {
            vm_by_id.insert(to_js_string(id), v.clone());
        }
    }
    let mut ep_by_id = HashMap::new();
    if let Ok(endpoints) = endpoints {
        for ep in endpoints {
            let id = ep.id.clone();
            if let Ok(v) = serde_json::to_value(&ep) {
                ep_by_id.insert(id, v);
            }
        }
    }
    let account_snap = Some(account_snap).filter(|v| !v.is_null());
    let live_snap = live.live_snapshot();
    let mut live_nodes = HashMap::new();
    if let Some(Value::Array(nodes)) = live_snap.as_ref().and_then(|l| l.get("nodes")) {
        for node in nodes {
            if let Some(k) = node.get("node_key").filter(|k| truthy(k)) {
                live_nodes.insert(to_js_string(k), node.clone());
            }
        }
    }
    let pool_snap = live.pool_snapshot(live_snap.as_ref());
    let mut gemini_by_id = HashMap::new();
    for env in live.gemini_envs() {
        let id = ["id", "env_id", "name"]
            .iter()
            .find_map(|k| nn(env.get(*k)))
            .map(to_js_string)
            .unwrap_or_default();
        let id = js_trim(&id).to_owned();
        if !id.is_empty() {
            gemini_by_id.insert(id, env);
        }
    }
    let mut penalties: HashMap<String, (i64, String)> = HashMap::new();
    for p in active_penalties? {
        let k = format!("{}:{}", p.node_type, p.node_id);
        if penalties
            .get(&k)
            .is_none_or(|cur| p.cooldown_until_ms > cur.0)
        {
            penalties.insert(k, (p.cooldown_until_ms, p.reason));
        }
    }
    let mut credential_health: HashMap<String, Value> = HashMap::new();
    if let Ok(states) = health_states {
        for st in states {
            let key = st.node_key.clone();
            if let Ok(v) = serde_json::to_value(&st) {
                credential_health.insert(key, v);
            }
        }
    }
    Ok(LiveCtx {
        routing,
        vms,
        vm_by_id,
        ep_by_id,
        account_snap,
        pool_snap,
        live_snap,
        live_nodes,
        gemini_by_id,
        gemini_prefs,
        penalties,
        credential_health,
        slot_identities: None,
        now_ms,
    })
}

/// `loadSlotIdentitiesForPoolsAsync(pools)` (+ the `gemini:` aliases of Gemini members).
async fn load_slot_identities(
    live: &dyn PoolLive,
    pools: &[Value],
) -> Option<HashMap<String, Value>> {
    let mut ids = Vec::new();
    for p in pools {
        for m in p
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let t = m.get("node_type").map(to_js_string).unwrap_or_default();
            let Some(nid) = m.get("node_id").filter(|v| truthy(v)) else {
                continue;
            };
            if t == "api_endpoint" {
                continue;
            }
            let nid = js_trim(&to_js_string(nid)).to_owned();
            if nid.is_empty() {
                continue;
            }
            ids.push(nid.clone());
            if t == "gemini_env" {
                ids.push(match nid.strip_prefix("gemini:") {
                    Some(rest) => rest.to_owned(),
                    None => format!("gemini:{nid}"),
                });
            }
        }
    }
    live.slot_identities(&ids).await
}

/// `isSeedAccountRow(account)`.
fn is_seed_account_row(a: &Value) -> bool {
    let unified = a.get("unified").cloned().unwrap_or(json!({}));
    let probe = nn(a.get("last_probe")).or_else(|| nn(unified.get("last_probe")));
    if let Some(p) = probe.filter(|p| truthy(p)) {
        if p.get("ok").is_some_and(Value::is_boolean) || p.get("at").is_some_and(truthy) {
            return false;
        }
    }
    for w in ["5h", "7d"] {
        let x = at(Some(&unified), &["headers", w]);
        if nn(at(x, &["utilization"])).is_some()
            || at(x, &["status"]).is_some_and(truthy)
            || at(x, &["reset"]).is_some_and(truthy)
        {
            return false;
        }
    }
    let w5 = at(Some(&unified), &["official", "5h"])
        .filter(|v| truthy(v))
        .or_else(|| unified.get("5h").filter(|v| truthy(v)));
    let util = num_or(at(w5, &["utilization"]).filter(|v| truthy(v)), 0.0);
    let status_raw = at(w5, &["status"]).filter(|v| truthy(v));
    let status = status_raw.map_or("active".to_owned(), |v| to_js_string(v).to_lowercase());
    util == 0.0
        && (status == "active" || status_raw.is_none())
        && !unified.get("official").is_some_and(truthy)
}

/// `findAccount(accountQuota, vm, snap)`.
pub fn find_account_in<'a>(snap: &'a Value, vm: &Value) -> Option<&'a Value> {
    find_account(snap, vm)
}

fn find_account<'a>(snap: &'a Value, vm: &Value) -> Option<&'a Value> {
    let accounts = snap.get("accounts").and_then(Value::as_array)?;
    let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
    if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
        return crate::handlers::slots::view::find_account(accounts, vm);
    }
    let uuid = first_truthy(&[
        vm.get("account_uuid"),
        at(Some(vm), &["claude", "account_uuid"]),
    ]);
    let id = vm.get("id").cloned().unwrap_or(Value::Null);
    if !uuid.is_null() {
        if let Some(a) = accounts.iter().find(|a| a.get("account_id") == Some(&uuid)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
    }
    let leftover = |a: &Value| {
        !uuid.is_null()
            && a.get("account_id") == Some(&id)
            && a.get("account_id") != Some(&uuid)
            && !a.get("email").is_some_and(truthy)
    };
    accounts
        .iter()
        .find(|a| {
            (a.get("vm_id") == Some(&id) || a.get("account_id") == Some(&id))
                && !leftover(a)
                && !is_seed_account_row(a)
        })
        .or_else(|| {
            if uuid.is_null() {
                None
            } else {
                accounts.iter().find(|a| a.get("account_id") == Some(&uuid))
            }
        })
}

/// `normalizedManualLevel(value)`.
fn manual_level(v: Option<&Value>) -> Option<f64> {
    let v = nn(v)?;
    if v.as_str()
        .is_some_and(|s| s.is_empty() || js_trim(s).eq_ignore_ascii_case("auto"))
    {
        return None;
    }
    let x = to_number(v);
    (x.is_finite() && x.fract() == 0.0 && (1.0..=10.0).contains(&x)).then_some(x)
}

/// `weeklyResetAt(unified, now)` → the reset value (`> now`) or `None`.
fn weekly_reset_at(unified: &Value, now: i64) -> Option<Value> {
    let has_data = |w: Option<&Value>| {
        w.is_some_and(|w| {
            w.is_object()
                && (nn(w.get("utilization")).is_some()
                    || w.get("status").is_some_and(truthy)
                    || w.get("reset").is_some_and(truthy)
                    || w.get("resets_at").is_some_and(truthy))
        })
    };
    let parse = |v: Option<&Value>| vm2_sched_helpers::dataplane::parse_reset_ms(v);
    let header = at(Some(unified), &["headers", "7d"]).filter(|w| has_data(Some(w)));
    if let Some(h) = header {
        // headerWindowOrEmpty keeps `reset` only (no `resets_at`).
        let r = nn(h.get("reset"));
        if parse(r) > now as f64 {
            return r.cloned();
        }
    }
    let official = at(Some(unified), &["official", "7d"])
        .filter(|w| has_data(Some(w)))
        .or_else(|| {
            let src = |v: Option<&Value>| {
                matches!(
                    v.map(js_str).as_deref(),
                    Some("vm-oauth-usage" | "official-cc-usage")
                )
            };
            let legacy =
                src(unified.get("source")) || src(at(Some(unified), &["last_probe", "source"]));
            unified.get("7d").filter(|w| legacy && has_data(Some(w)))
        });
    let r = official.and_then(|o| nn(o.get("reset")).or_else(|| nn(o.get("resets_at"))));
    (parse(r) > now as f64).then(|| r.cloned()).flatten()
}

/// `resolveCredentialScheduleLevel({ vm, manualLevel, unified, resetPriority })` → (level, auto).
fn schedule_level(
    vm: Option<&Value>,
    unified: &Value,
    reset_priority: bool,
    now: i64,
) -> (f64, bool) {
    let manual = nn(at(vm, &["policy", "priority"])).or_else(|| at(vm, &["schedule_level_manual"]));
    if let Some(l) = manual_level(manual) {
        return (l, false);
    }
    if !reset_priority {
        return (1.0, true);
    }
    let reset =
        vm2_sched_helpers::dataplane::parse_reset_ms(weekly_reset_at(unified, now).as_ref());
    if !reset.is_finite() || reset <= now as f64 {
        return (1.0, true);
    }
    let days = ((reset - now as f64) / 86_400_000.0).floor();
    (1.0_f64.max(7.0_f64.min(7.0 - days)), true)
}

/// Non-negative finite number extraction (`saturation.mjs` `count(value)`).
fn saturation_count(v: Option<&Value>) -> Option<f64> {
    let v = v.filter(|x| !x.is_null())?;
    let n = to_number(v);
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// First usable number among `node`'s own fields (`saturation.mjs` `nodeCount`).
fn saturation_node_count(node: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(n) = saturation_count(node.get(*key)) {
            return Some(n);
        }
    }
    None
}

/// `attributeSaturation(reasons, node)` (`src/lib/pool/saturation.mjs:33-54`, #4167).
///
/// Renames the kernel's `seats_full` to `concurrency_full` only when the evidence is complete:
/// both the seat book (`active_sessions < max_sessions`) and primary-session book
/// (`active_primary_sessions < max_primary_sessions`, when bounded) are demonstrably below
/// their caps while in-flight requests have reached the enforced concurrency cap.
///
/// Since the scheduler saturation split (per-condition restrict reasons), a live node that
/// is concurrency-saturated already reports `concurrency_full` itself and never reports the
/// collapsed `seats_full`; the rewrite below only fires on legacy single-reason snapshots.
pub fn attribute_saturation(reasons: Option<&Value>, node: Option<&Value>) -> Vec<String> {
    let mut list: Vec<String> = reasons
        .and_then(Value::as_array)
        .map(|a| a.iter().map(to_js_string).collect())
        .unwrap_or_default();
    let Some(idx) = list.iter().position(|r| r == "seats_full") else {
        return list;
    };
    // Split-cause snapshot: the kernel already names its saturation causes; keep them as-is.
    if list.iter().any(|r| {
        r == "concurrency_full" || r == "sessions_full" || r == "rpm_full" || r == "kernel_busy"
    }) {
        return list;
    }
    let Some(node) = node else {
        return list;
    };

    let (Some(sessions), Some(session_cap)) = (
        saturation_count(node.get("active_sessions")),
        saturation_count(node.get("max_sessions")),
    ) else {
        return list;
    };
    if session_cap <= 0.0 || sessions >= session_cap {
        return list;
    }

    if let (Some(primary), Some(primary_cap)) = (
        saturation_count(node.get("active_primary_sessions")),
        saturation_count(node.get("max_primary_sessions")),
    ) {
        if primary_cap > 0.0 && primary >= primary_cap {
            return list;
        }
    }

    let (Some(inflight), Some(concurrency_cap)) = (
        saturation_node_count(node, &["effective_in_flight", "in_flight"]),
        saturation_node_count(node, &["effective_max_concurrency", "max_concurrency"]),
    ) else {
        return list;
    };
    if concurrency_cap <= 0.0 || inflight < concurrency_cap {
        return list;
    }

    list[idx] = "concurrency_full".to_owned();
    list
}

fn session_limit_val(v: Option<&Value>, min: f64) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= min && *f <= 20.0),
        _ => None,
    }
}

/// Family-mode seat cap (`familyLimitsOf(vm, routing)`): returns `Some(limits.seats)` when
/// family mode (`max_subagents_per_session != null`) is active, so physical live `seats_max`
/// never overrides the primary-session cap (#4167).
fn family_primary_seat_cap(vm: &Value, routing: &Value) -> Option<f64> {
    let pool = routing.get("pool");
    let child_ov = nn(at(Some(vm), &["policy", "maxSubagentsPerSessionOverride"]))
        .or_else(|| nn(vm.get("max_subagents_per_session_override")));
    let inherited_sub = session_limit_val(at(pool, &["max_subagents_per_session"]), 0.0);
    let subagents = if child_ov.is_some_and(truthy) {
        session_limit_val(
            nn(at(Some(vm), &["policy", "maxSubagentsPerSession"]))
                .or_else(|| nn(vm.get("max_subagents_per_session"))),
            0.0,
        )
    } else {
        None
    }
    .or(inherited_sub);
    subagents?;

    let default_slots = at(Some(routing), &["inference", "session_slots"]);
    let vm_slots =
        nn(at(Some(vm), &["policy", "sessionSlots"])).or_else(|| nn(vm.get("session_slots")));
    let jv = as_js(vm);
    let physical = vm2_slot::engine::normalize_session_slots(
        vm_slots.map(as_js).as_ref(),
        default_slots.map(as_js).as_ref(),
    )
    .min(vm2_slot::capacity::effective_slot_count(
        &jv,
        &vm2_slot::jscompat_local::json::JsValue::Null,
        &vm2_slot::engine::CragOpts::none(),
        &vm2_slot::env::SlotEnv::empty(),
    ));
    let primary_ov = nn(at(Some(vm), &["policy", "maxPrimarySessionsOverride"]))
        .or_else(|| nn(vm.get("max_primary_sessions_override")));
    let inherited_primary =
        session_limit_val(at(pool, &["max_primary_sessions"]), 1.0).or(Some(physical));
    let primary = if primary_ov.is_some_and(truthy) {
        session_limit_val(
            nn(at(Some(vm), &["policy", "maxPrimarySessions"]))
                .or_else(|| nn(vm.get("max_primary_sessions"))),
            1.0,
        )
    } else {
        None
    }
    .or(inherited_primary);
    primary.or(Some(physical))
}

fn positive_int_val(v: Option<&Value>) -> Option<f64> {
    let n = num(v);
    (n.is_finite() && n.fract() == 0.0 && n > 0.0).then_some(n)
}

/// `resolveMemberTwoState(...)` → (availability_state, restricted, restrict_reasons, unavailable_reasons).
fn two_state(
    live: Option<&Value>,
    schedulable: bool,
    penalty: Option<&(i64, String)>,
    unsched_reason: &Value,
    inflight: f64,
    max_concurrency: f64,
) -> (Value, bool, Value, Value) {
    if let Some(l) = live {
        let st = l.get("availability_state").and_then(Value::as_str);
        if st == Some("available") || st == Some("unavailable") {
            let unavailable = st == Some("unavailable");
            let arr = |k: &str| {
                l.get(k)
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or(json!([]))
            };
            let reasons = if unavailable {
                json!([])
            } else {
                json!(attribute_saturation(l.get("restrict_reasons"), Some(l)))
            };
            return (
                json!(st),
                !unavailable && l.get("restricted").is_some_and(truthy),
                reasons,
                if unavailable {
                    arr("unavailable_reasons")
                } else {
                    json!([])
                },
            );
        }
    }
    if !schedulable {
        let r = if truthy(unsched_reason) {
            js_str(unsched_reason).to_lowercase()
        } else {
            "disabled".into()
        };
        let mapped = if r.contains("ban") || r.contains("suspend") {
            "permanent_ban"
        } else if r.contains("auth") || r.contains("oauth") || r.contains("cred") {
            "auth_dead"
        } else if r.contains("proxy") {
            "proxy_not_ready"
        } else if r.contains("license") {
            "license_invalid"
        } else if r.contains("missing")
            || r.contains("stop")
            || r.contains("dead")
            || r.contains("offline")
        {
            "offline"
        } else {
            "disabled"
        };
        return (json!("unavailable"), false, json!([]), json!([mapped]));
    }
    let mut reasons = Vec::new();
    if let Some((_, reason)) = penalty {
        let r = reason.to_lowercase();
        // Upstream overload (529 / "no capacity" 503) is provider-level, not a per-account
        // rate limit: badge it as upstream overload so the panel does not read 429 限流.
        reasons.push(if r.contains("quota") {
            "quota_gate_reached"
        } else if r.contains("overloaded") || r.contains("529") {
            "upstream_overloaded"
        } else {
            "rate_limited_429"
        });
    }
    if max_concurrency > 0.0 && inflight >= max_concurrency {
        // In-flight requests saturating the concurrency cap is not a seat-book condition (#4167).
        reasons.push("concurrency_full");
    }
    (
        json!("available"),
        !reasons.is_empty(),
        json!(reasons),
        json!([]),
    )
}

/// `mainPoolForNodeType(nodeType, provider)`.
fn main_pool_for_node_type(t: &str, provider: &str) -> Value {
    match t {
        "claude_vm" => json!("anthropic"),
        "codex_vm" => json!("openai"),
        "gemini_env" => json!("google"),
        _ if matches!(provider, "anthropic" | "openai" | "google") => json!(provider),
        _ => Value::Null,
    }
}

/// `buildEnrichedMember(member, liveCtx)`.
pub fn enrich_member(member: &Value, ctx: &LiveCtx, live: &dyn PoolLive) -> Value {
    let t = member
        .get("node_type")
        .map(to_js_string)
        .unwrap_or_default();
    let id = member.get("node_id").map(to_js_string).unwrap_or_default();
    let node_key = format!("{t}:{id}");
    let penalty = ctx.penalties.get(&node_key);
    let ln = ctx.live_nodes.get(&node_key);
    let lnv = |k: &str| ln.and_then(|l| l.get(k));
    let slot_ident: Option<Value> = if t == "api_endpoint" {
        None
    } else {
        ctx.slot_identities.as_ref().and_then(|m| {
            let nid = js_trim(&id).to_owned();
            m.get(&nid).cloned().or_else(|| {
                if t == "gemini_env" {
                    let alias = match nid.strip_prefix("gemini:") {
                        Some(r) => r.to_owned(),
                        None => format!("gemini:{nid}"),
                    };
                    m.get(&alias).cloned()
                } else {
                    None
                }
            })
        })
    };
    let si = slot_ident.as_ref();
    let provider = match t.as_str() {
        "codex_vm" => "openai",
        "gemini_env" => "google",
        _ => "anthropic",
    };
    let reset_priority = vm2_core::routing::vendors::scheduler(&ctx.routing, provider)
        .and_then(|p| p.get("reset_priority"))
        != Some(&Value::Bool(false));
    let mut out = member.as_object().cloned().unwrap_or_default();
    let mut put = |k: &str, v: Value| {
        out.insert(k.into(), v);
    };
    let wt_override = nn(member.get("weight_tier_override")).cloned();
    let sw_override = nn(member.get("sub_weight_override")).cloned();
    let live_sub = num(lnv("effective_sub_weight"));
    let cooldown_until = penalty.map_or_else(
        || {
            let x = num(lnv("node_cooldown_until_ms"));
            if x == 0.0 || x.is_nan() {
                Value::Null
            } else {
                n(x)
            }
        },
        |p| json!(p.0),
    );
    let cooldown_reason = penalty.map_or_else(
        || {
            nn(lnv("node_cooldown_reason"))
                .cloned()
                .unwrap_or(Value::Null)
        },
        |p| json!(p.1),
    );

    if t == "claude_vm" || t == "codex_vm" {
        let vm = ctx.vm_by_id.get(&id);
        let acct = match (vm, &ctx.account_snap) {
            (Some(vm), Some(snap)) => find_account(snap, vm),
            _ => None,
        };
        let live_reset_7d_ms = lnv("quota_reset_7d_at_ms")
            .and_then(Value::as_f64)
            .filter(|ms| ms.is_finite() && *ms > 0.0);
        let live_weight_tier = lnv("weight_tier")
            .and_then(Value::as_f64)
            .filter(|wt| wt.is_finite() && (1.0..=7.0).contains(wt));
        let unified = if t == "codex_vm" {
            json!({})
        } else {
            match acct.and_then(|a| a.get("unified")).filter(|u| truthy(u)) {
                Some(u) if weekly_reset_at(u, ctx.now_ms).is_some() => u.clone(),
                _ => {
                    let reset_7d = vm
                        .and_then(|v| v.get("reset_7d"))
                        .filter(|r| truthy(r))
                        .cloned()
                        .or_else(|| live_reset_7d_ms.map(n));
                    match reset_7d {
                        Some(r) => json!({ "official": { "7d": { "resets_at": r } } }),
                        None => json!({}),
                    }
                }
            }
        };
        let (base_tier, mode, effective_tier) = if t == "codex_vm" {
            let (tier, mode) = crate::handlers::slots::quota::codex_weight(
                vm,
                vm.and_then(|v| v.get("openai_degradation")),
                ln,
                ctx.now_ms as f64,
            );
            put("weight_tier_override", Value::Null);
            (
                tier,
                if mode == "fixed" {
                    "fixed"
                } else {
                    "auto_7d_reset"
                },
                n(tier),
            )
        } else {
            let (mut tier, auto) = schedule_level(vm, &unified, reset_priority, ctx.now_ms);
            if auto && reset_priority && weekly_reset_at(&unified, ctx.now_ms).is_none() {
                if let Some(wt) = live_weight_tier {
                    tier = wt;
                }
            }
            (
                tier,
                if auto { "auto_7d_reset" } else { "manual" },
                wt_override.clone().unwrap_or_else(|| n(tier)),
            )
        };
        let policy = vm.and_then(|v| v.get("policy")).filter(|p| truthy(p));
        let raw_weight = if policy.is_some_and(|p| nn(p.get("weight")).is_some()) {
            // effectiveSlotWeight(policy)
            let p = policy.unwrap();
            let w = p.get("weight").unwrap();
            if w.as_f64() == Some(1.0) && p.get("weightPinned") != Some(&Value::Bool(true)) {
                10.0
            } else {
                to_number(w)
            }
        } else {
            num(vm.and_then(|v| v.get("weight")))
        };
        let base_sub = if raw_weight > 0.0 { raw_weight } else { 10.0 };
        let sub = sw_override
            .clone()
            .unwrap_or_else(|| n(if live_sub > 0.0 { live_sub } else { base_sub }));
        let ps = ctx.pool_snap.as_ref();
        let seat = if t == "codex_vm" {
            at(ps, &["codex_seats", &id]).filter(|v| truthy(v))
        } else {
            at(ps, &["seats", &id]).filter(|v| truthy(v))
        }
        .or_else(|| at(ps, &["seats", &id]).filter(|v| truthy(v)));
        let find_in = |k: &str, keys: &[&str]| {
            at(ps, &[k]).and_then(Value::as_array).and_then(|a| {
                a.iter().find(|s| {
                    keys.iter()
                        .any(|kk| s.get(*kk).is_some_and(|v| v.as_str() == Some(id.as_str())))
                })
            })
        };
        let slot = seat
            .or_else(|| find_in("slots", &["id", "vm_id"]))
            .or_else(|| find_in("vms", &["id"]));
        let sv = |k: &str| slot.and_then(|s| s.get(k));
        let chain = |vals: &[Option<&Value>]| {
            vals.iter()
                .copied()
                .flatten()
                .find(|v| !v.is_null())
                .cloned()
        };
        let inflight = num_or(
            chain(&[lnv("in_flight"), sv("inflight"), sv("in_flight")]).as_ref(),
            0.0,
        );
        let vp = |path: &[&str]| at(vm, path);
        let max_conc = num_or(
            Some(
                &chain(&[
                    lnv("max_concurrency"),
                    sv("max_concurrency"),
                    vp(&["policy", "max_concurrency"]),
                    vp(&["policy", "maxConcurrency"]),
                    vp(&["max_concurrency"]),
                ])
                .unwrap_or(json!(4)),
            ),
            4.0,
        );
        let family_seats = if t == "claude_vm" {
            vm.and_then(|v| family_primary_seat_cap(v, &ctx.routing))
        } else {
            None
        };
        let active_sessions = if family_seats.is_some() {
            if let Some(primary) = saturation_count(lnv("active_primary_sessions")) {
                primary
            } else {
                num_or(
                    chain(&[
                        sv("seats_used"),
                        lnv("active_sessions"),
                        sv("active_sessions"),
                    ])
                    .as_ref(),
                    0.0,
                )
            }
        } else {
            num_or(
                chain(&[
                    lnv("active_sessions"),
                    sv("active_sessions"),
                    sv("seats_used"),
                ])
                .as_ref(),
                0.0,
            )
        };
        let slot_count = vm.and_then(|v| live.slot_count(v, &ctx.routing)).map(n);
        let live_seats_max = positive_int_val(sv("seats_max"))
            .or_else(|| positive_int_val(lnv("max_sessions")))
            .or_else(|| positive_int_val(sv("max_sessions")));
        let max_sessions = if let Some(seats_cap) = family_seats {
            seats_cap
        } else if let Some(live_cap) = live_seats_max {
            live_cap
        } else {
            num_or(
                Some(
                    &chain(&[
                        slot_count.as_ref(),
                        vp(&["policy", "session_slots"]),
                        vp(&["policy", "sessionSlots"]),
                        vp(&["session_slots"]),
                        vp(&["max_sessions"]),
                    ])
                    .unwrap_or_else(|| n(max_conc)),
                ),
                4.0,
            )
        };
        let schedulable = vm.is_some_and(|v| {
            v.get("schedulable") != Some(&Value::Bool(false))
                && !v.get("unschedulable").is_some_and(truthy)
                && v.get("status").and_then(Value::as_str) != Some("stopped")
        });
        let unsched_reason = match vm {
            None => json!("missing_vm"),
            Some(v) => match v.get("unschedulable").filter(|u| truthy(u)) {
                Some(u) if u.is_object() => {
                    let r = first_truthy(&[u.get("reason"), u.get("code")]);
                    json!(if r.is_null() {
                        "unschedulable".to_owned()
                    } else {
                        js_str(&r)
                    })
                }
                Some(u) => json!(js_str(u)),
                None if v.get("schedulable") == Some(&Value::Bool(false)) => {
                    json!("schedulable_false")
                }
                None => Value::Null,
            },
        };
        let (state, restricted, rr, ur) = two_state(
            ln,
            schedulable,
            penalty,
            &unsched_reason,
            inflight,
            max_conc,
        );
        let healthy = state == "available" && !restricted;
        let provider = if t == "codex_vm" {
            "openai"
        } else {
            "anthropic"
        };
        put("node_key", json!(node_key));
        put(
            "main_pool",
            lnv("main_pool")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| main_pool_for_node_type(&t, provider)),
        );
        put(
            "slot_code",
            first_truthy(&[si.and_then(|s| s.get("slot_code")), vp(&["slot_code"])]),
        );
        put(
            "slot_seq",
            chain(&[si.and_then(|s| s.get("slot_seq")), vp(&["slot_seq"])]).unwrap_or(Value::Null),
        );
        put(
            "name",
            vp(&["name"])
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| json!(id)),
        );
        put(
            "email",
            first_truthy(&[
                vp(&["email"]),
                vp(&["claude", "email"]),
                vp(&["codex", "email"]),
                acct.and_then(|a| a.get("email")),
                si.and_then(|s| s.get("email")),
            ]),
        );
        put("provider", json!(provider));
        put(
            "plan_tier",
            first_truthy(&[
                vp(&["claude", "account_tier"]),
                vp(&["account_tier"]),
                vp(&["codex", "plan_type"]),
                vp(&["plan_type"]),
            ]),
        );
        put("protocol", json!(provider));
        put(
            "dataplane",
            vm.map_or(Value::Null, |v| kernel_dataplane(v, &ctx.routing)),
        );
        put("runtime_kind", runtime_kind_of_vm(vm, &ctx.routing));
        put("weight_tier_mode", json!(mode));
        put("base_weight_tier", n(base_tier));
        put("effective_weight_tier", effective_tier);
        put("effective_sub_weight", sub);
        put("inflight", n(inflight));
        put("max_concurrency", n(max_conc));
        put("active_sessions", n(active_sessions));
        put("max_sessions", n(max_sessions));
        let pct = |w: &str| {
            vm2_sched_helpers::dataplane::to_percent_used(at(Some(&unified), &[w, "utilization"]))
                .map_or(Value::Null, n)
        };
        put("quota_util_5h_pct", pct("5h"));
        put("quota_util_7d_pct", pct("7d"));
        put("healthy", json!(healthy));
        put("schedulable", json!(schedulable));
        put("availability_state", state);
        put("restricted", json!(restricted));
        put("restrict_reasons", rr);
        put("unavailable_reasons", ur);
        put("unschedulable_reason", unsched_reason);
        put("cooldown_until_ms", cooldown_until);
        put("cooldown_reason", cooldown_reason);
        put(
            "slot_prompt_mask_override",
            if t == "claude_vm" {
                vm.and_then(|v| v.get("prompt_mask_override"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            },
        );
        put(
            "credential_health",
            ctx.credential_health
                .get(&node_key)
                .cloned()
                .unwrap_or(Value::Null),
        );
        put("sink_seq", json!(0));
        return Value::Object(out);
    }

    if t == "gemini_env" {
        let env = ctx.gemini_by_id.get(&id);
        let pref = ctx.gemini_prefs.get(&id).filter(|p| truthy(p));
        let ev = |k: &str| env.and_then(|e| e.get(k));
        let pv = |k: &str| pref.and_then(|p| p.get(k));
        let groute = vm2_core::routing::normalize::normalize_gemini_routing(
            ctx.routing.get("gemini").filter(|g| truthy(g)),
        );
        let gp = |k: &str| at(Some(&groute), &["pool", k]);
        let chain = |vals: &[Option<&Value>]| {
            vals.iter()
                .copied()
                .flatten()
                .find(|v| !v.is_null())
                .cloned()
        };
        let pref_mode = pv("schedule_level_mode").and_then(Value::as_str);
        let manual_pref = if pref_mode == Some("auto") {
            None
        } else {
            manual_level(pv("schedule_level"))
        };
        let env_manual = if pref_mode == Some("auto")
            || ev("schedule_level_mode").and_then(Value::as_str) == Some("auto")
        {
            None
        } else {
            manual_level(ev("schedule_level"))
        };
        let (base_tier, gemini_auto) = if let Some(m) = manual_pref.or(env_manual) {
            (m, false)
        } else if !reset_priority {
            (1.0, true)
        } else {
            let live_wt = lnv("weight_tier")
                .and_then(Value::as_f64)
                .filter(|wt| wt.is_finite() && (1.0..=7.0).contains(wt));
            let live_reset = lnv("quota_reset_7d_at_ms")
                .and_then(Value::as_f64)
                .filter(|ms| ms.is_finite() && *ms > ctx.now_ms as f64);
            let env_reset = env.and_then(|e| {
                crate::handlers::slots::quota::gemini_auto_reset_ms(e, ctx.now_ms as f64)
            });
            let computed = crate::handlers::slots::quota::automatic_schedule_level_from_ms(
                env_reset.or(live_reset),
                reset_priority,
                ctx.now_ms as f64,
            );
            let tier = if env_reset.is_some() || live_reset.is_some() {
                computed
            } else {
                live_wt.unwrap_or(computed)
            };
            (tier, true)
        };
        let effective_tier = wt_override.clone().unwrap_or_else(|| n(base_tier));
        let raw_w = num(chain(&[pv("weight"), ev("weight")]).as_ref());
        let base_sub = if raw_w > 0.0 { raw_w } else { 10.0 };
        let sub = sw_override
            .clone()
            .unwrap_or_else(|| n(if live_sub > 0.0 { live_sub } else { base_sub }));
        let inflight = num_or(
            chain(&[lnv("in_flight"), ev("inflight"), ev("in_flight")]).as_ref(),
            0.0,
        );
        let max_conc = num_or(
            Some(
                &chain(&[
                    lnv("max_concurrency"),
                    ev("max_concurrency"),
                    pv("max_concurrency"),
                    gp("max_concurrency_per_account"),
                ])
                .unwrap_or(json!(20)),
            ),
            20.0,
        );
        let max_sessions = num_or(
            Some(
                &chain(&[
                    lnv("max_sessions"),
                    ev("max_sessions"),
                    pv("max_sessions"),
                    gp("max_sessions_per_account"),
                ])
                .unwrap_or_else(|| n(max_conc)),
            ),
            max_conc,
        );
        // Host inventories can outlive a binding. Only a live verdict can open a
        // host slot. Standalone AI Plan members have no host inventory entry.
        let has_verdict = lnv("health_verdict").is_some_and(|v| v["gemini"].is_object());
        let schedulable = if has_verdict {
            lnv("schedulable") == Some(&Value::Bool(true))
                && lnv("availability_state").and_then(Value::as_str) == Some("available")
        } else {
            env.is_none()
        };
        let unsched_reason = if schedulable {
            Value::Null
        } else {
            resolve_pool_gemini_unschedulable_reason(ln, env, ctx.credential_health.get(&node_key))
        };
        let (state, restricted, rr, ur) = two_state(
            ln,
            schedulable,
            penalty,
            &unsched_reason,
            inflight,
            max_conc,
        );
        let healthy = state == "available" && !restricted;
        let email = first_truthy(&[
            ev("email"),
            at(env, &["account", "email"]),
            at(env, &["account", "principal_email"]),
            at(env, &["computer_profile", "account", "principal_email"]),
            si.and_then(|s| s.get("email")),
        ]);
        put("node_key", json!(node_key));
        put(
            "main_pool",
            lnv("main_pool")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("google")),
        );
        put(
            "slot_code",
            first_truthy(&[
                si.and_then(|s| s.get("slot_code")),
                ev("slot_code"),
                pv("slot_code"),
            ]),
        );
        put(
            "slot_seq",
            chain(&[si.and_then(|s| s.get("slot_seq")), ev("slot_seq")]).unwrap_or(Value::Null),
        );
        let name = first_truthy(&[pv("display_name"), ev("name"), Some(&email)]);
        put("name", if name.is_null() { json!(id) } else { name });
        put("email", email);
        put("provider", json!("google"));
        put("plan_tier", first_truthy(&[ev("plan_tier"), ev("tier")]));
        put("protocol", json!("google"));
        put("dataplane", json!("crag-gemini"));
        put("runtime_kind", json!("gemini"));
        put(
            "weight_tier_mode",
            json!(if gemini_auto && reset_priority {
                "auto_7d_reset"
            } else {
                "manual"
            }),
        );
        put("base_weight_tier", n(base_tier));
        put("effective_weight_tier", effective_tier);
        put("effective_sub_weight", sub);
        put("inflight", n(inflight));
        put("max_concurrency", n(max_conc));
        put(
            "active_sessions",
            n(num_or(
                chain(&[lnv("active_sessions"), ev("active_sessions")]).as_ref(),
                0.0,
            )),
        );
        put("max_sessions", n(max_sessions));
        put("quota_util_5h_pct", Value::Null);
        put("quota_util_7d_pct", Value::Null);
        put("healthy", json!(healthy));
        put("schedulable", json!(schedulable));
        put("availability_state", state);
        put("restricted", json!(restricted));
        put("restrict_reasons", rr);
        put("unavailable_reasons", ur);
        put("unschedulable_reason", unsched_reason);
        put("cooldown_until_ms", cooldown_until);
        put("cooldown_reason", cooldown_reason);
        put("slot_prompt_mask_override", Value::Null);
        put(
            "credential_health",
            ctx.credential_health
                .get(&node_key)
                .cloned()
                .unwrap_or(Value::Null),
        );
        put("sink_seq", json!(0));
        return Value::Object(out);
    }

    // api_endpoint
    let ep = ctx.ep_by_id.get(&id);
    let ev = |k: &str| ep.and_then(|e| e.get(k));
    let chain = |vals: &[Option<&Value>]| {
        vals.iter()
            .copied()
            .flatten()
            .find(|v| !v.is_null())
            .cloned()
    };
    let prio = num(ev("priority"));
    let base_tier = if prio > 0.0 {
        prio.clamp(1.0, 10.0)
    } else {
        5.0
    };
    let effective_tier = wt_override.unwrap_or_else(|| n(base_tier));
    let raw_w = num(ev("weight"));
    let base_sub = if raw_w > 0.0 { raw_w } else { 10.0 };
    let sub = sw_override.unwrap_or_else(|| n(base_sub));
    let ep_disabled = ev("disabled").is_some_and(truthy);
    let schedulable = ep.is_some() && !ep_disabled;
    let unsched_reason = match ep {
        None => json!("missing_endpoint"),
        Some(_) if ep_disabled => json!("disabled"),
        Some(_) => Value::Null,
    };
    let inflight = num_or(nn(lnv("in_flight")), 0.0);
    let mc_raw = chain(&[lnv("max_concurrency"), ev("max_concurrency")]).unwrap_or(json!(20));
    let max_conc = num_or(Some(&mc_raw), 20.0);
    let (state, restricted, rr, ur) = two_state(
        ln,
        schedulable,
        penalty,
        &unsched_reason,
        inflight,
        max_conc,
    );
    let healthy = state == "available" && !restricted;
    let ep_protocol = ev("protocol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let provider = match ep_protocol {
        Some("anthropic") => "anthropic",
        Some("openai") => "openai",
        Some("google") => "google",
        _ => "api_custom",
    };
    let protocol = ep_protocol.unwrap_or("anthropic");
    let ep_name = ev("name")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!(id));
    let ms_raw = chain(&[lnv("max_sessions"), ev("max_concurrency")]).unwrap_or(json!(20));
    let max_sessions = num_or(Some(&ms_raw), 20.0);
    put("node_key", json!(node_key));
    put(
        "main_pool",
        lnv("main_pool")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| main_pool_for_node_type("api_endpoint", provider)),
    );
    put("name", ep_name);
    put("email", Value::Null);
    put("provider", json!(provider));
    put("plan_tier", json!("payg"));
    put("protocol", json!(protocol));
    put("dataplane", json!("api"));
    put("runtime_kind", json!("api"));
    put("weight_tier_mode", json!("manual"));
    put("base_weight_tier", n(base_tier));
    put("effective_weight_tier", effective_tier);
    put("effective_sub_weight", sub);
    put("inflight", n(inflight));
    put("max_concurrency", n(max_conc));
    put(
        "active_sessions",
        n(num_or(nn(lnv("active_sessions")), 0.0)),
    );
    put("max_sessions", n(max_sessions));
    put("quota_util_5h_pct", Value::Null);
    put("quota_util_7d_pct", Value::Null);
    put("healthy", json!(healthy));
    put("schedulable", json!(schedulable));
    put("availability_state", state);
    put("restricted", json!(restricted));
    put("restrict_reasons", rr);
    put("unavailable_reasons", ur);
    put("unschedulable_reason", unsched_reason);
    put("cooldown_until_ms", cooldown_until);
    put("cooldown_reason", cooldown_reason);
    put("sink_seq", json!(0));
    Value::Object(out)
}

/// `enrichPoolView(pool, boundKeys, liveCtx)`.
pub fn enrich_pool_view(
    pool: &Value,
    bound_keys: Vec<Value>,
    ctx: &LiveCtx,
    live: &dyn PoolLive,
) -> Value {
    let members: Vec<Value> = pool
        .get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| enrich_member(m, ctx, live))
        .collect();
    let on = |m: &&Value| m.get("enabled") != Some(&Value::Bool(false));
    let state = |m: &Value, s: &str| m.get("availability_state").and_then(Value::as_str) == Some(s);
    let total = members.len();
    let active = members
        .iter()
        .filter(on)
        .filter(|m| m.get("member_role").and_then(Value::as_str) == Some("active"))
        .count();
    let available = members
        .iter()
        .filter(on)
        .filter(|m| state(m, "available"))
        .count();
    let restricted = members
        .iter()
        .filter(on)
        .filter(|m| state(m, "available") && m.get("restricted") == Some(&Value::Bool(true)))
        .count();
    let unavailable = members
        .iter()
        .filter(|m| !on(m) || state(m, "unavailable"))
        .count();
    let healthy = members
        .iter()
        .filter(on)
        .filter(|m| m.get("healthy").is_some_and(truthy))
        .count();
    let sum = |it: &mut dyn Iterator<Item = &Value>, k: &str| -> f64 {
        it.map(|m| num_or(m.get(k), 0.0)).sum()
    };
    let inflight = sum(&mut members.iter(), "inflight");
    let max_conc = sum(&mut members.iter().filter(on), "max_concurrency");
    let active_sessions = sum(&mut members.iter(), "active_sessions");
    let max_sessions = sum(&mut members.iter().filter(on), "max_sessions");
    let bound_count = bound_keys.len();
    let active_bound = bound_keys
        .iter()
        .filter(|k| k.get("status").and_then(Value::as_str) == Some("active"))
        .count();
    let vm_ids: Vec<Value> = members
        .iter()
        .filter(|m| {
            matches!(
                m.get("node_type").and_then(Value::as_str),
                Some("claude_vm" | "codex_vm")
            )
        })
        .map(|m| m.get("node_id").cloned().unwrap_or(Value::Null))
        .collect();
    let scope = pool
        .get("provider_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let main_pool = if matches!(scope, "anthropic" | "openai" | "google") {
        json!(scope)
    } else {
        Value::Null
    };
    let mut out = pool.as_object().cloned().unwrap_or_default();
    out.insert("main_pool".into(), main_pool);
    out.insert("members".into(), Value::Array(members));
    out.insert("bound_keys".into(), Value::Array(bound_keys));
    out.insert("vm_ids".into(), Value::Array(vm_ids));
    for (k, v) in [
        ("total_members", total),
        ("healthy_members", healthy),
        ("available_members", available),
        ("restricted_members", restricted),
        ("unavailable_members", unavailable),
    ] {
        out.insert(k.into(), json!(v));
    }
    out.insert("inflight".into(), n(inflight));
    out.insert("max_concurrency".into(), n(max_conc));
    out.insert("bound_keys_count".into(), json!(bound_count));
    out.insert("active_bound_keys_count".into(), json!(active_bound));
    out.insert(
        "metrics".into(),
        json!({
            "total_members": total,
            "healthy_members": healthy,
            "available_members": available,
            "restricted_members": restricted,
            "unavailable_members": unavailable,
            "active_members": active,
            "inflight": n(inflight),
            "max_concurrency": n(max_conc),
            "active_sessions": n(active_sessions),
            "max_sessions": n(max_sessions),
            "machine_sticky_hit_rate_1h": null,
            "session_sticky_hit_rate_1h": null,
            "spill_rate_1h": null,
            "bound_keys_count": bound_count,
            "active_bound_keys_count": active_bound,
        }),
    );
    Value::Object(out)
}

// ------------------------------------------------------------------------- routes

/// Both deps: the store (P7) and the live ports (P10).
fn both(state: &PanelState) -> Result<(Arc<crate::p7::P7Deps>, Arc<P10Deps>), Box<Response>> {
    match (state.p7.clone(), state.p10.clone()) {
        (Some(a), Some(b)) => Ok((a, b)),
        _ => Err(Box::new(crate::response::internal_error())),
    }
}

macro_rules! both_or_return {
    ($state:expr) => {
        match both(&$state) {
            Ok(x) => x,
            Err(r) => return *r,
        }
    };
}

fn to_value(p: &SchedulerPool) -> Value {
    serde_json::to_value(p).unwrap_or(Value::Null)
}

async fn all_pools(store: &vm2_store::Store) -> Result<Vec<Value>, PoolErr> {
    Ok(store
        .scheduler_pools()
        .list()
        .await?
        .iter()
        .map(to_value)
        .collect())
}

async fn bound_by_pool(store: &vm2_store::Store, id: &str) -> Result<Vec<Value>, PoolErr> {
    Ok(store
        .scheduler_pools()
        .list_bound_key_summaries_by_pool(id)
        .await?
        .iter()
        .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
        .collect())
}

fn query(meta: &RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `decodeURIComponent(seg)`; `None` = URIError (the server's 500).
fn seg(meta: &RequestMeta, idx: usize) -> Option<String> {
    crate::jscompat_local::decode_uri_component(meta.path.split('/').nth(idx).unwrap_or(""))
}

/// `deriveEtag(baseEtag, tag, parts)`.
pub fn derive_etag(base: &str, tag: &str, parts: &Value) -> Option<String> {
    use sha2::Digest;
    if !base.ends_with('"') {
        return None;
    }
    let digest = sha2::Sha256::digest(vm2_core::jscompat_local::json::stringify(parts).as_bytes());
    Some(format!(
        "{}-{tag}:{}\"",
        &base[..base.len() - 1],
        &hex::encode(digest)[..12]
    ))
}

/// `loadPoolsBaseline(repo, db, { bypass })`: the shared SWR baseline of `GET /pools[/:id]`.
async fn pools_baseline(
    p7: &Arc<crate::p7::P7Deps>,
    d: &Arc<P10Deps>,
    now_ms: i64,
    bypass: bool,
) -> Result<crate::swr::Entry, String> {
    let (store, deps) = (p7.store.clone(), d.clone());
    let loader: crate::swr::Loader = Arc::new(move || {
        let (store, deps) = (store.clone(), deps.clone());
        Box::pin(async move {
            let repo = store.scheduler_pools();
            // Pools, bound keys and the live context are independent: load them together.
            let (raw, bound, ctx) = tokio::join!(
                repo.list(),
                repo.list_all_bound_key_summaries(),
                build_live_ctx(&deps, &store, now_ms),
            );
            let raw: Vec<Value> = raw
                .map_err(|e| e.to_string())?
                .iter()
                .map(to_value)
                .collect();
            let bound = bound.map_err(|e| e.to_string())?;
            let mut ctx = ctx.map_err(|e| e.message)?;
            ctx.slot_identities = load_slot_identities(deps.pool_live.as_ref(), &raw).await;
            let mut by_pool: HashMap<String, Vec<Value>> = HashMap::new();
            for b in &bound {
                by_pool
                    .entry(b.pool_id.clone())
                    .or_default()
                    .push(serde_json::to_value(b).unwrap_or(Value::Null));
            }
            let pools: Vec<Value> = raw
                .iter()
                .map(|p| {
                    let id = p.get("id").map(to_js_string).unwrap_or_default();
                    enrich_pool_view(
                        p,
                        by_pool.get(&id).cloned().unwrap_or_default(),
                        &ctx,
                        deps.pool_live.as_ref(),
                    )
                })
                .collect();
            let main = at(ctx.live_snap.as_ref(), &["main_pools"])
                .filter(|v| truthy(v))
                .or_else(|| at(ctx.pool_snap.as_ref(), &["main_pools"]).filter(|v| truthy(v)))
                .cloned();
            let mut data = Map::new();
            data.insert("pools".into(), Value::Array(pools));
            if let Some(m) = main {
                data.insert("main_pools".into(), m);
            }
            Ok(ok(Value::Object(data)))
        })
    });
    d.pool_cache
        .swr(
            "panel",
            &json!({ "ep": "pools" }),
            loader,
            5_000,
            15_000,
            bypass,
        )
        .await
}

/// `GET /api/panel/pools` (filters `provider_scope`, `pool_role`, `system_prompt_mode`,
/// `plan_tag`, `enabled`; `refresh=1` bypasses the cache).
async fn pools_list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let q = |k: &str| query(&meta, k).filter(|s| !s.is_empty());
    let (scope, role, prompt, tag, enabled) = (
        q("provider_scope"),
        q("pool_role"),
        q("system_prompt_mode"),
        q("plan_tag"),
        q("enabled"),
    );
    let bypass = query(&meta, "refresh").as_deref() == Some("1");
    let base = match pools_baseline(&p7, &d, state.now(), bypass).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "pools baseline failed");
            return crate::response::internal_error();
        }
    };
    let norm_scope = scope
        .as_ref()
        .map(|s| vm2_store::repos::scheduler_pools::normalize_provider_scope(Some(&json!(s))));
    if norm_scope.is_none()
        && role.is_none()
        && prompt.is_none()
        && tag.is_none()
        && enabled.is_none()
    {
        return send_cached_json(
            &meta,
            StatusCode::OK,
            &base.value,
            Some(&base.etag),
            Some(base.cache_status),
        );
    }
    let field = |p: &Value, k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let pools: Vec<Value> = base.value["data"]["pools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            norm_scope
                .as_ref()
                .is_none_or(|s| field(p, "provider_scope") == json!(s))
        })
        .filter(|p| {
            role.as_ref()
                .is_none_or(|r| field(p, "pool_role") == json!(r))
        })
        .filter(|p| {
            prompt
                .as_ref()
                .is_none_or(|m| field(p, "system_prompt_mode") == json!(m))
        })
        .filter(|p| {
            tag.as_ref().is_none_or(|t| {
                p.get("plan_tags")
                    .and_then(Value::as_array)
                    .is_some_and(|tags| tags.iter().any(|x| x.as_str() == Some(t.as_str())))
            })
        })
        .filter(|p| match enabled.as_deref() {
            Some("1" | "true") => p.get("enabled").is_some_and(truthy),
            Some("0" | "false") => !p.get("enabled").is_some_and(truthy),
            _ => true,
        })
        .collect();
    let mut data = Map::new();
    data.insert("pools".into(), Value::Array(pools));
    if let Some(m) = base.value["data"].get("main_pools").filter(|v| truthy(v)) {
        data.insert("main_pools".into(), m.clone());
    }
    let parts = json!([
        norm_scope.unwrap_or_default(),
        role.unwrap_or_default(),
        prompt.unwrap_or_default(),
        tag.unwrap_or_default(),
        enabled.unwrap_or_default(),
    ]);
    let etag = derive_etag(&base.etag, "f", &parts);
    send_cached_json(
        &meta,
        StatusCode::OK,
        &ok(Value::Object(data)),
        etag.as_deref(),
        Some(base.cache_status),
    )
}

/// `GET /api/panel/pools/:id`.
async fn pool_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let bypass = query(&meta, "refresh").as_deref() == Some("1");
    let now = state.now();
    let base = match pools_baseline(&p7, &d, now, bypass).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "pools baseline failed");
            return crate::response::internal_error();
        }
    };
    if let Some(p) = base.value["data"]["pools"].as_array().and_then(|a| {
        a.iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()))
    }) {
        let etag = derive_etag(&base.etag, "id", &json!(id));
        return send_cached_json(
            &meta,
            StatusCode::OK,
            &ok(json!({ "pool": p })),
            etag.as_deref(),
            Some(base.cache_status),
        );
    }
    if base.cache_status != "miss" && base.cache_status != "bypass" {
        match p7.store.scheduler_pools().get(&id).await {
            Ok(Some(pool)) => {
                let pool = to_value(&pool);
                let built = async {
                    let mut ctx = build_live_ctx(&d, &p7.store, now).await?;
                    ctx.slot_identities =
                        load_slot_identities(d.pool_live.as_ref(), std::slice::from_ref(&pool))
                            .await;
                    let bound = bound_by_pool(&p7.store, &id).await?;
                    Ok::<_, PoolErr>(enrich_pool_view(&pool, bound, &ctx, d.pool_live.as_ref()))
                }
                .await;
                return match built {
                    Ok(v) => send_cached_json(
                        &meta,
                        StatusCode::OK,
                        &ok(json!({ "pool": v })),
                        None,
                        None,
                    ),
                    Err(_) => crate::response::internal_error(),
                };
            }
            Ok(None) => {}
            Err(_) => return crate::response::internal_error(),
        }
    }
    pool_not_found()
}

/// `invalidatePoolsCache(...)` + `syncRuntimeConfig(reason)`.
async fn after_write(d: &P10Deps, reason: &str) {
    d.pool_cache.invalidate_namespace("panel");
    d.pool_live.sync_config(reason).await;
}

/// `POST /api/panel/pools/presets/reset` (scheduler-pools-routes.mjs:1785-1820).
async fn pool_presets_reset(State(state): State<PanelState>) -> Response {
    let (p7, d) = both_or_return!(state);
    let now_ms = state.now();
    let now_iso = p7.store.now_iso();
    struct PresetDef {
        id: &'static str,
        slug: &'static str,
        name: &'static str,
        sort_order: i32,
        provider_scope: &'static str,
        system_prompt_mode: &'static str,
        system_prompt_preset: &'static str,
        prompt_mask_mode: &'static str,
        description: &'static str,
    }
    const PRESETS: [PresetDef; 3] = [
        PresetDef {
            id: "preset_anthropic_official_minimal",
            slug: "anthropic-official-minimal",
            name: "官方最简提示词池",
            sort_order: 10,
            provider_scope: "anthropic",
            system_prompt_mode: "official",
            system_prompt_preset: "official",
            prompt_mask_mode: "inherit",
            description: "官方最简提示词（Config 1，仅写入 Claude Code 身份句，池级锁定不受全局子开关影响）",
        },
        PresetDef {
            id: "preset_anthropic_official_full",
            slug: "anthropic-official-full",
            name: "完整官方提示词池",
            sort_order: 20,
            provider_scope: "anthropic",
            system_prompt_mode: "official",
            system_prompt_preset: "official_full",
            prompt_mask_mode: "inherit",
            description: "完整官方提示词（Config 2，含 core_prompt + behavior_guidance + environment，按模型自动匹配 5.5 Lean / 4.x Full）",
        },
        PresetDef {
            id: "preset_anthropic_zero_inject",
            slug: "anthropic-zero-inject",
            name: "零注入池",
            sort_order: 30,
            provider_scope: "anthropic",
            system_prompt_mode: "zero_inject",
            system_prompt_preset: "official_full",
            prompt_mask_mode: "inherit",
            description: "0 注入模式（不注入系统提示词块，原样透传调用方业务 system；可搭配一键选旧模型 <5-5）",
        },
    ];
    let run = async {
        let mut created = 0u64;
        let mut restored = 0u64;
        let client = p7.store.db().write().await?;
        let existing_rows = client
            .query("SELECT id, slug, name FROM scheduler_pools", &[])
            .await
            .map_err(StoreError::from)?;
        let mut existing_ids: HashSet<String> = HashSet::new();
        let mut used_slugs: HashSet<String> = HashSet::new();
        let mut used_names: HashSet<String> = HashSet::new();
        for r in existing_rows {
            let id: String = r.get("id");
            let slug: String = r.get("slug");
            let name: String = r.get("name");
            existing_ids.insert(id);
            used_slugs.insert(slug.to_ascii_lowercase());
            used_names.insert(name.to_ascii_lowercase());
        }
        let alloc_unique = |base: &str, used: &mut HashSet<String>, suffix: &str| -> String {
            let mut cand = base.to_owned();
            if !used.contains(&cand.to_ascii_lowercase()) {
                used.insert(cand.to_ascii_lowercase());
                return cand;
            }
            cand = format!("{base}-{suffix}");
            let mut idx = 2usize;
            while used.contains(&cand.to_ascii_lowercase()) {
                cand = format!("{base}-{suffix}-{idx}");
                idx += 1;
            }
            used.insert(cand.to_ascii_lowercase());
            cand
        };
        let mut seeded_ids: Vec<String> = Vec::new();
        for p in &PRESETS {
            if !existing_ids.contains(p.id) {
                let slug = alloc_unique(p.slug, &mut used_slugs, p.id);
                let name = alloc_unique(p.name, &mut used_names, p.id);
                let n_ins = client
                    .execute(
                        "INSERT INTO scheduler_pools (
                           id, slug, name, description, enabled, provider_scope, sort_order,
                           intra_tier_strategy, system_prompt_mode, system_prompt_preset, system_prompt_text,
                           allowed_models_json, prompt_mask_mode, created_at, updated_at
                         ) VALUES ($1, $2, $3, $4, 1, $5, $6, 'inherit', $7, $8, '', '[]', $9, $10, $11)
                         ON CONFLICT (id) DO NOTHING",
                        &[
                            &p.id,
                            &slug,
                            &name,
                            &p.description,
                            &p.provider_scope,
                            &p.sort_order,
                            &p.system_prompt_mode,
                            &p.system_prompt_preset,
                            &p.prompt_mask_mode,
                            &now_iso,
                            &now_iso,
                        ],
                    )
                    .await
                    .map_err(StoreError::from)?;
                if n_ins > 0 {
                    created += 1;
                    existing_ids.insert(p.id.to_owned());
                }
            } else {
                let n_upd = client
                    .execute(
                        "UPDATE scheduler_pools SET
                           provider_scope = $1,
                           system_prompt_mode = $2,
                           system_prompt_preset = $3,
                           system_prompt_text = '',
                           enabled = 1,
                           config_version = config_version + 1,
                           updated_at = $4
                         WHERE id = $5",
                        &[
                            &p.provider_scope,
                            &p.system_prompt_mode,
                            &p.system_prompt_preset,
                            &now_iso,
                            &p.id,
                        ],
                    )
                    .await
                    .map_err(StoreError::from)?;
                if n_upd > 0 {
                    restored += 1;
                }
            }
            seeded_ids.push(p.id.to_owned());
        }
        let seed_doc = json!({ "seeded_ids": seeded_ids, "updated_at": now_iso }).to_string();
        let _ = client
            .execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES ('scheduler_default_anthropic_pools_seeded_v1', $1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                &[&seed_doc, &now_iso],
            )
            .await;
        drop(client);

        let repo = p7.store.scheduler_pools();
        let ctx = build_live_ctx(&d, &p7.store, now_ms).await?;
        let all_bound = repo.list_all_bound_key_summaries().await?;
        let mut by_pool: HashMap<String, Vec<Value>> = HashMap::new();
        for b in all_bound {
            by_pool
                .entry(b.pool_id.clone())
                .or_default()
                .push(serde_json::to_value(&b).unwrap_or(Value::Null));
        }
        let mut pools = Vec::new();
        for p in &PRESETS {
            if let Some(row) = repo.get(p.id).await? {
                let bound = by_pool.remove(p.id).unwrap_or_default();
                pools.push(enrich_pool_view(
                    &to_value(&row),
                    bound,
                    &ctx,
                    d.pool_live.as_ref(),
                ));
            }
        }
        Ok::<_, PoolErr>((created, restored, pools))
    };
    match run.await {
        Ok((created, restored, pools)) => {
            after_write(&d, "panel_pool_presets_reset").await;
            json(
                StatusCode::OK,
                &ok(json!({ "created": created, "restored": restored, "pools": pools })),
            )
        }
        Err(e) => pool_failure(&e, "reset_preset_pools_failed"),
    }
}

/// `POST /api/panel/pools` (body ≤ 128 KiB, unreadable → `{}`).
async fn pool_create(State(state): State<PanelState>, body: Body) -> Response {
    let (p7, d) = both_or_return!(state);
    let body = read_json_body_or_empty(body, 128 * 1024).await;
    let now = state.now();
    let run = async {
        let routing = d
            .routing
            .as_ref()
            .map(|r| (*r.current()).clone())
            .unwrap_or_else(|| json!({}));
        let normalized = validate_pool_input(&body, None, &routing)?;
        let all = all_pools(&p7.store).await?;
        let norm_v = Value::Object(normalized.clone());
        let tmp_id = normalized
            .get("id")
            .map(to_js_string)
            .unwrap_or_else(|| "__new__".into());
        let mut warnings = Vec::new();
        if let Some(fb) = normalized.get("fallback_pool_id").and_then(Value::as_str) {
            warnings.extend(validate_fallback_chain(&tmp_id, Some(fb), &norm_v, &all)?);
        }
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        let mut members = None;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        if body.as_object().is_some_and(|o| o.contains_key("members")) {
            let list = normalize_member_list(body.get("members"), &ctx.vm_by_id, &ctx.ep_by_id)?;
            let mut target = norm_v.clone();
            target["id"] = json!(tmp_id);
            warnings.extend(evaluate_member_conflicts(
                &target,
                &list,
                &all,
                &ctx.vm_by_id,
                &ctx.routing,
            )?);
            warnings.extend(
                evaluate_pool_risk_guards(
                    &p7,
                    None,
                    &target,
                    &list,
                    &ctx.vm_by_id,
                    &ctx.routing,
                    now,
                    confirm_legacy,
                )
                .await?,
            );
            members = Some(list);
        }
        let repo = p7.store.scheduler_pools();
        let mut created = repo
            .insert(&normalized)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| bad("create_pool_failed", "insert returned no row"))?;
        if let Some(list) = members {
            let maps: Vec<Map<String, Value>> =
                list.iter().filter_map(|m| m.as_object().cloned()).collect();
            match repo.set_members(&created.id, &maps).await {
                Ok(c) => {
                    if let Some(p) = c.publish(p7.store.cache().as_ref()) {
                        created = p;
                    }
                }
                Err(e) => {
                    let _ = repo.remove(&created.id).await;
                    return Err(e.into());
                }
            }
        }
        let bound = bound_by_pool(&p7.store, &created.id).await?;
        let view = enrich_pool_view(&to_value(&created), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_create").await;
            json(
                StatusCode::CREATED,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "create_pool_failed"),
    }
}

/// `PATCH /api/panel/pools/:id`.
async fn pool_patch(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let repo = p7.store.scheduler_pools();
    let existing = match repo.get(&id).await {
        Ok(Some(p)) => to_value(&p),
        Ok(None) => return pool_not_found(),
        Err(_) => return crate::response::internal_error(),
    };
    let body = read_json_body_or_empty(body, 128 * 1024).await;
    let now = state.now();
    let run = async {
        let next = validate_pool_input(&body, Some(&existing), &json!({}))?;
        let next_v = Value::Object(next.clone());
        let all = all_pools(&p7.store).await?;
        let changed = |k: &str| next_v.get(k) != existing.get(k);
        let mut warnings = Vec::new();
        if changed("fallback_pool_id")
            || changed("system_prompt_mode")
            || changed("allow_cross_prompt_fallback")
            || changed("provider_scope")
        {
            warnings.extend(validate_fallback_chain(
                &id,
                next.get("fallback_pool_id").and_then(Value::as_str),
                &next_v,
                &all,
            )?);
        }
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        // PATCH 带 members 时整表替换，冲突和风控都必须检查即将保存的名单。
        let member_list = body
            .get("members")
            .map(|raw| normalize_member_list(Some(raw), &ctx.vm_by_id, &ctx.ep_by_id))
            .transpose()?;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        if member_list.is_some()
            || changed("exclusive_members")
            || changed("system_prompt_mode")
            || changed("provider_scope")
            || changed("enabled")
            || changed("session_overflow_policy")
        {
            let members = member_list
                .as_ref()
                .or_else(|| existing.get("members").and_then(Value::as_array))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut target = next_v.clone();
            target["id"] = json!(id);
            warnings.extend(evaluate_member_conflicts(
                &target,
                members,
                &all,
                &ctx.vm_by_id,
                &ctx.routing,
            )?);
            warnings.extend(
                evaluate_pool_risk_guards(
                    &p7,
                    Some(&existing),
                    &target,
                    members,
                    &ctx.vm_by_id,
                    &ctx.routing,
                    now,
                    confirm_legacy,
                )
                .await?,
            );
        }
        let updated = repo
            .update(&id, &next)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| PoolErr {
                status: None,
                code: "pool_not_found".into(),
                message: "分组池不存在".into(),
                conflicting_pools: None,
            })?;
        let mut updated = updated;
        if let Some(list) = member_list {
            let maps: Vec<Map<String, Value>> =
                list.iter().filter_map(|m| m.as_object().cloned()).collect();
            match repo.set_members(&id, &maps).await {
                Ok(c) => {
                    if let Some(p) = c.publish(p7.store.cache().as_ref()) {
                        updated = p;
                    }
                }
                Err(e) => {
                    // set_members 失败回滚池配置（同 Node 版 update(id, existing)）。
                    let rollback = existing.as_object().cloned().unwrap_or_default();
                    let _ = repo.update(&id, &rollback).await;
                    return Err(e.into());
                }
            }
        }
        // Keep the legacy vm_pools row in sync (errors ignored, like Node).
        if let Ok(c) = p7.store.db().write().await {
            let _ = c
                .execute(
                    "UPDATE vm_pools SET name = $1, enabled = $2, updated_at = $3 WHERE id = $4",
                    &[
                        &updated.name,
                        &(updated.enabled as i32),
                        &updated.updated_at,
                        &id,
                    ],
                )
                .await;
        }
        let bound = bound_by_pool(&p7.store, &id).await?;
        let view = enrich_pool_view(&to_value(&updated), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_update").await;
            json(
                StatusCode::OK,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "update_pool_failed"),
    }
}

/// `PUT /api/panel/pools/:id/members` (body array or `{ members }`, 256 KiB).
async fn pool_members(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let repo = p7.store.scheduler_pools();
    let existing = match repo.get(&id).await {
        Ok(Some(p)) => to_value(&p),
        Ok(None) => return pool_not_found(),
        Err(_) => return crate::response::internal_error(),
    };
    let body = read_json_body_or_empty(body, 256 * 1024).await;
    let now = state.now();
    let run = async {
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        let raw = if body.is_array() {
            Some(&body)
        } else {
            body.get("members")
        };
        let members = normalize_member_list(raw, &ctx.vm_by_id, &ctx.ep_by_id)?;
        let all = all_pools(&p7.store).await?;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        let mut warnings =
            evaluate_member_conflicts(&existing, &members, &all, &ctx.vm_by_id, &ctx.routing)?;
        warnings.extend(
            evaluate_pool_risk_guards(
                &p7,
                Some(&existing),
                &existing,
                &members,
                &ctx.vm_by_id,
                &ctx.routing,
                now,
                confirm_legacy,
            )
            .await?,
        );
        let maps: Vec<Map<String, Value>> = members
            .iter()
            .filter_map(|m| m.as_object().cloned())
            .collect();
        let updated = repo
            .set_members(&id, &maps)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| PoolErr {
                status: None,
                code: "pool_not_found".into(),
                message: "分组池不存在".into(),
                conflicting_pools: None,
            })?;
        let bound = bound_by_pool(&p7.store, &id).await?;
        let view = enrich_pool_view(&to_value(&updated), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_update").await;
            json(
                StatusCode::OK,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "update_members_failed"),
    }
}

fn pool_reason_priority(raw: &str) -> Option<(u8, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "permanent_ban" | "account_banned" | "tos_violation" | "banned" | "accountbanned" => {
            Some((1, "permanent_ban".to_owned()))
        }
        "account_ineligible"
        | "gemini_account_ineligible"
        | "check_eligibility"
        | "checkeligibility"
        | "ineligible" => Some((2, "account_ineligible".to_owned())),
        "verification_required" | "verify_account" | "verifyaccount" => {
            Some((3, "verification_required".to_owned()))
        }
        "reauth_required"
        | "reauth"
        | "oauth_reauth_required"
        | "oauth_revoked"
        | "credential_revoked"
        | "invalid_grant"
        | "host_reauth_required"
        | "revoked"
        | "credentialrevoked"
        | "new_credential"
        | "newcredential" => Some((4, "reauth_required".to_owned())),
        "gemini_proxy_unavailable" | "proxy_unavailable" | "proxy_egress" => {
            Some((5, "gemini_proxy_unavailable".to_owned()))
        }
        "manual_off" => Some((7, "manual_off".to_owned())),
        "model_test_pending" => Some((8, "model_test_pending".to_owned())),
        "ok" | "available" | "ready" | "initializing" | "eligible" | "valid" | "restricted"
        | "unavailable" | "disabled" | "needs_user_action" | "needsuseraction" => None,
        _ => Some((6, trimmed.to_owned())),
    }
}

fn push_pool_health_reasons(val: &Value, out: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        out.push(s.to_owned());
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };
    if let Some(cred) = obj.get("credential") {
        push_pool_health_reasons(cred, out);
    }
    if let (Some(kind), action) = (
        obj.get("kind").and_then(Value::as_str),
        obj.get("action").and_then(Value::as_str),
    ) {
        match (kind, action) {
            ("banned", _) => out.push("permanent_ban".to_owned()),
            ("revoked", _) => out.push("reauth_required".to_owned()),
            ("needs_user_action", Some("verify_account")) => {
                out.push("verification_required".to_owned())
            }
            ("needs_user_action", Some("check_eligibility")) => {
                out.push("account_ineligible".to_owned())
            }
            ("needs_user_action", Some("reauth" | "new_credential")) => {
                out.push("reauth_required".to_owned())
            }
            _ => {}
        }
    }
    if let Some(findings) = obj.get("findings").and_then(Value::as_array) {
        for finding in findings {
            for k in ["code", "reason"] {
                if let Some(s) = finding.get(k).and_then(Value::as_str) {
                    out.push(s.to_owned());
                }
            }
        }
    }
    if let Some(gem) = obj.get("gemini") {
        push_pool_health_reasons(gem, out);
    }
    for k in [
        "reason_code",
        "reason",
        "code",
        "error_code",
        "runtime_fault",
        "status",
    ] {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            out.push(s.to_owned());
        }
    }
}

/// Resolve the highest-priority unschedulable reason for a Gemini pool member so terminal
/// health/remediation reasons never collapse to `model_test_pending`.
fn resolve_pool_gemini_unschedulable_reason(
    ln: Option<&Value>,
    env: Option<&Value>,
    credential_health: Option<&Value>,
) -> Value {
    let mut candidates: Vec<String> = Vec::new();
    for src in [ln, env].into_iter().flatten() {
        for key in [
            "health_verdict",
            "credential_health",
            "account_health",
            "remediation",
        ] {
            if let Some(v) = src.get(key) {
                push_pool_health_reasons(v, &mut candidates);
            }
        }
        for key in ["unschedulable_reason", "disabled_reason"] {
            if let Some(s) = src.get(key).and_then(Value::as_str) {
                candidates.push(s.to_owned());
            }
        }
        if let Some(arr) = src.get("unavailable_reasons").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    candidates.push(s.to_owned());
                }
            }
        }
    }
    if let Some(ch) = credential_health {
        push_pool_health_reasons(ch, &mut candidates);
    }
    let mut best: Option<(u8, String)> = None;
    for raw in candidates {
        let Some((prio, canon)) = pool_reason_priority(&raw) else {
            continue;
        };
        if best.as_ref().is_none_or(|(bp, _)| prio < *bp) {
            best = Some((prio, canon));
        }
    }
    match best {
        Some((_, canon)) => Value::String(canon),
        None => json!("model_test_pending"),
    }
}

#[cfg(test)]
mod saturation_attribute_tests {
    use super::attribute_saturation;
    use serde_json::json;

    /// Legacy collapsed snapshot (pre-split): `seats_full` with full concurrency
    /// evidence still gets renamed to `concurrency_full` (#4167 behavior unchanged).
    #[test]
    fn legacy_single_seats_full_still_renamed() {
        let reasons = json!(["seats_full"]);
        let node = json!({
            "active_sessions": 1, "max_sessions": 20,
            "active_primary_sessions": 1, "max_primary_sessions": 20,
            "in_flight": 8, "max_concurrency": 8
        });
        assert_eq!(
            attribute_saturation(Some(&reasons), Some(&node)),
            vec!["concurrency_full"]
        );
    }

    /// Legacy snapshot with a genuinely full seat book keeps `seats_full`.
    #[test]
    fn legacy_full_seat_book_keeps_seats_full() {
        let reasons = json!(["seats_full"]);
        let node = json!({
            "active_sessions": 20, "max_sessions": 20,
            "in_flight": 1, "max_concurrency": 8
        });
        assert_eq!(
            attribute_saturation(Some(&reasons), Some(&node)),
            vec!["seats_full"]
        );
    }

    /// Split snapshot (post-split): the kernel already names its saturation causes,
    /// so a co-reported `seats_full` is a real seat-book condition and must NOT be
    /// rewritten (would otherwise produce two `concurrency_full` entries).
    #[test]
    fn split_snapshot_is_never_rewritten() {
        let reasons = json!(["concurrency_full", "seats_full"]);
        let node = json!({
            "active_sessions": 1, "max_sessions": 20,
            "active_primary_sessions": 1, "max_primary_sessions": 20,
            "in_flight": 8, "max_concurrency": 8
        });
        assert_eq!(
            attribute_saturation(Some(&reasons), Some(&node)),
            vec!["concurrency_full", "seats_full"]
        );
    }

    /// Split snapshot with kernel_busy / rpm_full / sessions_full passes through as-is.
    #[test]
    fn split_kernel_busy_rpm_pass_through() {
        let reasons = json!(["kernel_busy", "rpm_full"]);
        let node = json!({
            "active_sessions": 1, "max_sessions": 20,
            "in_flight": 1, "max_concurrency": 8
        });
        assert_eq!(
            attribute_saturation(Some(&reasons), Some(&node)),
            vec!["kernel_busy", "rpm_full"]
        );
    }

    #[test]
    fn foreign_session_override_inherits_and_survives_partial_updates() {
        use super::validate_pool_input;
        let pool = json!({"name":"Claude", "slug":"claude", "provider_scope":"anthropic", "system_prompt_mode":"inherit_global", "reject_foreign_session":"observe"});
        let patched =
            validate_pool_input(&json!({"name":"Renamed"}), Some(&pool), &json!({})).unwrap();
        assert_eq!(patched["reject_foreign_session"], "observe");
        for v in [
            json!(null),
            json!("off"),
            json!("observe"),
            json!("enforce"),
        ] {
            let out = validate_pool_input(
                &json!({"reject_foreign_session":v}),
                Some(&pool),
                &json!({}),
            )
            .unwrap();
            assert_eq!(out["reject_foreign_session"], v);
        }
        assert!(
            validate_pool_input(
                &json!({"reject_foreign_session":true}),
                Some(&pool),
                &json!({})
            )
            .is_err()
        );
    }

    #[test]
    fn zero_inject_thinking_signature_replace_mode_validates_and_normalizes() {
        use super::validate_pool_input;

        // Default is inherit.
        let created = validate_pool_input(
            &json!({"name": "ZeroPool", "provider_scope": "anthropic", "system_prompt_mode": "zero_inject"}),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(created["thinking_signature_replace_mode"], "inherit");

        // On / Off / Inherit accepted and preserved on partial updates while in zero_inject mode.
        for mode in ["on", "off", "inherit"] {
            let out = validate_pool_input(
                &json!({
                    "name": "ZeroPool",
                    "provider_scope": "anthropic",
                    "system_prompt_mode": "zero_inject",
                    "thinking_signature_replace_mode": mode
                }),
                None,
                &json!({}),
            )
            .unwrap();
            assert_eq!(out["thinking_signature_replace_mode"], mode);
        }

        let existing_zero = json!({
            "name": "ZeroPool",
            "slug": "zero-pool",
            "provider_scope": "anthropic",
            "system_prompt_mode": "zero_inject",
            "thinking_signature_replace_mode": "on"
        });
        let renamed = validate_pool_input(
            &json!({"name": "ZeroPool2"}),
            Some(&existing_zero),
            &json!({}),
        )
        .unwrap();
        assert_eq!(renamed["thinking_signature_replace_mode"], "on");

        // Switching away from zero_inject normalizes back to inherit so no stale override sticks.
        let switched_official = validate_pool_input(
            &json!({"system_prompt_mode": "official"}),
            Some(&existing_zero),
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            switched_official["thinking_signature_replace_mode"],
            "inherit"
        );

        // Non-zero_inject pool forces inherit even if caller passes "on".
        let official_with_on = validate_pool_input(
            &json!({
                "name": "OfficialPool",
                "provider_scope": "anthropic",
                "system_prompt_mode": "official",
                "thinking_signature_replace_mode": "on"
            }),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            official_with_on["thinking_signature_replace_mode"],
            "inherit"
        );

        // Invalid values are rejected fail-closed regardless of mode.
        let err = validate_pool_input(
            &json!({
                "name": "ZeroPool",
                "provider_scope": "anthropic",
                "system_prompt_mode": "zero_inject",
                "thinking_signature_replace_mode": "bogus"
            }),
            None,
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_thinking_signature_replace_mode");
    }

    #[test]
    fn pool_input_intra_tier_strategy_defaults_to_inherit_preserves_existing_and_validates() {
        use super::validate_pool_input;

        assert_eq!(
            vm2_store::repos::scheduler_pools::DEFAULT_INTRA_TIER_STRATEGY,
            "inherit"
        );
        let created =
            validate_pool_input(&json!({ "name": "New Pool" }), None, &json!({})).unwrap();
        assert_eq!(created.get("intra_tier_strategy"), Some(&json!("inherit")));

        for raw in [json!(null), json!(""), json!("inherit"), json!(" InHeRiT ")] {
            let out = validate_pool_input(
                &json!({ "name": "Inherit Pool", "intra_tier_strategy": raw }),
                None,
                &json!({}),
            )
            .unwrap();
            assert_eq!(
                out.get("intra_tier_strategy"),
                Some(&json!("inherit")),
                "raw={raw}"
            );
        }

        for explicit in [
            "least_inflight_swrr",
            "balanced",
            "fill",
            "cache_first",
            "ordered",
        ] {
            let existing = json!({
                "name": "Existing",
                "slug": "existing",
                "provider_scope": "anthropic",
                "system_prompt_mode": "inherit_global",
                "intra_tier_strategy": explicit,
            });
            let patched = validate_pool_input(
                &json!({ "name": "Existing 2" }),
                Some(&existing),
                &json!({}),
            )
            .unwrap();
            assert_eq!(
                patched.get("intra_tier_strategy"),
                Some(&json!(explicit)),
                "must preserve {explicit} when omitted on PATCH"
            );

            let reset = validate_pool_input(
                &json!({ "intra_tier_strategy": null }),
                Some(&existing),
                &json!({}),
            )
            .unwrap();
            assert_eq!(reset.get("intra_tier_strategy"), Some(&json!("inherit")));
        }

        for invalid in [json!("bogus"), json!(123), json!(true)] {
            let err = validate_pool_input(
                &json!({ "name": "Bad Pool", "intra_tier_strategy": invalid }),
                None,
                &json!({}),
            )
            .unwrap_err();
            assert_eq!(err.code, "invalid_intra_tier_strategy", "invalid={invalid}");
        }
    }

    #[test]
    fn enrich_member_resolves_auto_weight_tier_for_codex_and_gemini() {
        use super::{LiveCtx, enrich_member};
        use crate::p10::NoPoolLive;
        use std::collections::HashMap;

        let now: i64 = 1_800_000_000_000;
        let iso = |delta_ms: f64| -> String {
            vm2_core::jscompat_local::time::iso_millis(now as f64 + delta_ms).unwrap()
        };
        let mut vm_by_id = HashMap::new();
        vm_by_id.insert(
            "vm-c1".into(),
            json!({
                "id": "vm-c1",
                "name": "Codex 1",
                "platform": "openai",
                "schedulable": true,
                "codex_usage": {
                    "limits": { "reset_7d_at": iso(2.5 * 86_400_000.0) }
                }
            }),
        );
        let mut gemini_by_id = HashMap::new();
        gemini_by_id.insert(
            "gem-1".into(),
            json!({
                "id": "gem-1",
                "name": "Gemini 1",
                "enabled": true,
                "schedulable": true,
                "healthy": true,
                "account": {
                    "quota_groups": [{
                        "name": "gemini",
                        "windows": [
                            { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.9, "reset_at": iso(2.0 * 3_600_000.0) },
                            { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.5, "reset_at": iso(3.5 * 86_400_000.0) }
                        ]
                    }]
                }
            }),
        );
        let mut ctx = LiveCtx {
            routing: json!({ "pool": { "reset_priority": true } }),
            vms: vec![],
            vm_by_id,
            ep_by_id: HashMap::new(),
            account_snap: None,
            pool_snap: None,
            live_snap: None,
            live_nodes: HashMap::new(),
            gemini_by_id,
            gemini_prefs: json!({ "gem-1": { "schedule_level": 5, "schedule_level_mode": "auto" } }),
            penalties: HashMap::new(),
            credential_health: HashMap::new(),
            slot_identities: None,
            now_ms: now,
        };
        let codex_m = enrich_member(
            &json!({ "node_type": "codex_vm", "node_id": "vm-c1", "enabled": true }),
            &ctx,
            &NoPoolLive,
        );
        assert_eq!(codex_m["weight_tier_mode"], json!("auto_7d_reset"));
        assert_eq!(codex_m["base_weight_tier"], json!(5));
        assert_eq!(codex_m["effective_weight_tier"], json!(5));
        let overridden = json!({"node_type":"codex_vm","node_id":"vm-c1","weight_tier_override":10,"sub_weight_override":17});
        ctx.vm_by_id.get_mut("vm-c1").unwrap()["policy"] = json!({"priority":9});
        assert_eq!(
            enrich_member(&overridden, &ctx, &NoPoolLive)["effective_weight_tier"],
            5
        );
        ctx.live_nodes.insert(
            "codex_vm:vm-c1".into(),
            json!({"openai_degraded":true,"weight_tier":7}),
        );
        let fixed = enrich_member(&overridden, &ctx, &NoPoolLive);
        assert_eq!(fixed["effective_weight_tier"], 1);
        assert_eq!(fixed["base_weight_tier"], 1);
        assert_eq!(fixed["effective_sub_weight"], 17);

        let gem_m = enrich_member(
            &json!({ "node_type": "gemini_env", "node_id": "gem-1", "enabled": true }),
            &ctx,
            &NoPoolLive,
        );
        assert_eq!(gem_m["weight_tier_mode"], json!("auto_7d_reset"));
        assert_eq!(gem_m["base_weight_tier"], json!(4));
        assert_eq!(gem_m["effective_weight_tier"], json!(4));
        assert_eq!(gem_m["schedulable"], false);

        ctx.live_nodes.insert(
            "gemini_env:gem-1".into(),
            json!({
                "schedulable": false, "availability_state": "unavailable",
                "unschedulable_reason": "reauth_required",
                "health_verdict": {"gemini": {"status": "reauth_required"}}
            }),
        );

        // Manual override on Gemini stays manual.
        ctx.gemini_prefs =
            json!({ "gem-1": { "schedule_level": 8, "schedule_level_mode": "manual" } });
        let gem_man = enrich_member(
            &json!({ "node_type": "gemini_env", "node_id": "gem-1", "enabled": true }),
            &ctx,
            &NoPoolLive,
        );
        assert_eq!(gem_man["weight_tier_mode"], json!("manual"));
        assert_eq!(gem_man["base_weight_tier"], json!(8));
        assert_eq!(gem_man["schedulable"], false);
        assert_eq!(gem_man["unschedulable_reason"], "reauth_required");

        // Genuine 6.5d weekly reset (P1) must NOT be clobbered by a stale live_node weight_tier.
        ctx.vm_by_id.insert(
            "vm-c-p1".into(),
            json!({
                "id": "vm-c-p1",
                "name": "Codex P1",
                "platform": "openai",
                "schedulable": true,
                "codex_usage": {
                    "limits": { "reset_7d_at": iso(6.5 * 86_400_000.0) }
                }
            }),
        );
        ctx.live_nodes
            .insert("codex_vm:vm-c-p1".into(), json!({ "weight_tier": 5 }));
        let codex_p1 = enrich_member(
            &json!({ "node_type": "codex_vm", "node_id": "vm-c-p1", "enabled": true }),
            &ctx,
            &NoPoolLive,
        );
        assert_eq!(codex_p1["weight_tier_mode"], json!("auto_7d_reset"));
        assert_eq!(codex_p1["base_weight_tier"], json!(1));
    }

    #[test]
    fn an_existing_zero_inject_pool_only_checks_the_members_it_gains() {
        let member = |id: &str| json!({"node_type": "claude_vm", "node_id": id, "enabled": true});
        let pool = |mode: &str, ids: &[&str]| {
            let members: Vec<_> = ids.iter().map(|id| member(id)).collect();
            json!({"system_prompt_mode": mode, "enabled": true, "members": members})
        };
        let entering = |existing: Option<&serde_json::Value>, target: &serde_json::Value| {
            let members = target["members"].as_array().unwrap();
            super::slots_entering_zero_inject(existing, target, members)
        };
        let zero = pool("zero_inject", &["vm-a", "vm-b"]);
        let mut disabled = zero.clone();
        disabled["enabled"] = json!(false);
        assert!(entering(Some(&zero), &disabled).is_empty());
        assert!(entering(Some(&disabled), &zero).is_empty());
        assert!(entering(Some(&zero), &pool("zero_inject", &["vm-b"])).is_empty());
        let grown = pool("zero_inject", &["vm-a", "vm-b", "vm-c"]);
        assert_eq!(entering(Some(&zero), &grown), ["vm-c"]);

        let passthrough = pool("passthrough", &["vm-a", "vm-b"]);
        assert_eq!(entering(Some(&passthrough), &zero), ["vm-a", "vm-b"]);
        assert_eq!(entering(None, &zero), ["vm-a", "vm-b"]);
        assert!(entering(Some(&zero), &passthrough).is_empty());
    }

    #[test]
    fn pool_proxy_risk_warns_by_default_and_blocks_only_when_enforced() {
        use serde_json::{Map, Value};
        let rows: Vec<Map<String, Value>> = vec![
            json!({
                "id": "px-1",
                "host": "192.0.2.10",
                "geo_ip": "192.0.2.10",
                "geo_isp": "Cogent Communications",
                "bound_vm_id": "vm-a"
            })
            .as_object()
            .unwrap()
            .clone(),
            json!({
                "id": "px-2",
                "host": "192.0.2.20",
                "geo_ip": "192.0.2.20",
                "geo_isp": "AT&T Enterprises, LLC",
                "bound_vm_id": "vm-b"
            })
            .as_object()
            .unwrap()
            .clone(),
        ];
        let members = vec!["vm-a".to_owned(), "vm-b".to_owned()];

        // Default warn-only mode (enforce=false): allows pool mutation and returns structured warnings.
        let warnings =
            super::evaluate_pool_proxy_risk("pool-zero", "零注入池", true, &members, &rows, false)
                .expect("default warn-only mode must allow /24 conflict and DC ISP with warnings");
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0]["code"], json!("proxy_subnet_conflict"));
        assert_eq!(warnings[0]["severity"], json!("danger"));
        assert_eq!(warnings[1]["code"], json!("proxy_datacenter_isp_risk"));
        assert_eq!(warnings[1]["severity"], json!("danger"));

        // Explicit enforce=true returns 409 CONFLICT.
        let err_subnet =
            super::evaluate_pool_proxy_risk("pool-zero", "零注入池", true, &members, &rows, true)
                .expect_err("enforce=true must reject /24 conflict with 409");
        assert_eq!(err_subnet.status, Some(http::StatusCode::CONFLICT.as_u16()));
        assert_eq!(err_subnet.code, "proxy_subnet_conflict");

        let dc_only_members = vec!["vm-a".to_owned()];
        let err_dc = super::evaluate_pool_proxy_risk(
            "pool-zero",
            "零注入池",
            true,
            &dc_only_members,
            &rows,
            true,
        )
        .expect_err("enforce=true must reject DC ISP in zero_inject pool with 409");
        assert_eq!(err_dc.status, Some(http::StatusCode::CONFLICT.as_u16()));
        assert_eq!(err_dc.code, "proxy_datacenter_isp_forbidden");
    }

    #[test]
    fn pool_gemini_unschedulable_reason_preserves_terminal_root_cause_over_model_test_pending() {
        let ln = json!({
            "unschedulable_reason": "model_test_pending",
            "health_verdict": {
                "gemini": { "status": "initializing", "reason": "model_test_pending" },
                "findings": [{ "code": "account_banned" }]
            }
        });
        assert_eq!(
            super::resolve_pool_gemini_unschedulable_reason(Some(&ln), None, None),
            json!("permanent_ban")
        );

        let ln_pending = json!({ "unschedulable_reason": "model_test_pending" });
        let ch_verify = json!({ "code": "verify_account" });
        assert_eq!(
            super::resolve_pool_gemini_unschedulable_reason(
                Some(&ln_pending),
                None,
                Some(&ch_verify)
            ),
            json!("verification_required")
        );

        let env_reauth = json!({ "remediation": { "reason_code": "oauth_reauth_required" } });
        assert_eq!(
            super::resolve_pool_gemini_unschedulable_reason(
                Some(&ln_pending),
                Some(&env_reauth),
                None
            ),
            json!("reauth_required")
        );

        assert_eq!(
            super::resolve_pool_gemini_unschedulable_reason(Some(&ln_pending), None, None),
            json!("model_test_pending")
        );
    }
}
