use super::js::{at, coalesce, num, number, present, string_or_empty, trim, truthy};
use super::lifecycle::js_body;
use super::list::{service, unavailable};
use super::summary::valid_timezone;
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::{SlotCmd, SlotLifecycle, StepError};
use vm2_slot::vm_file::Patch;

#[async_trait]
pub trait SlotPatchRuntime: Send + Sync {
    fn routing(&self) -> Value;
    fn account_limits_changed(&self, vm: &Value);
    fn resolve_model(&self, model: &str) -> Option<String>;
    async fn sync_auth_scheme(&self, vm: &Value, scheme: &str) -> Result<(), String>;
    async fn project_kernel_config(&self, vm: &Value) -> bool;
    async fn sync_account_warm(&self, _id: &str) -> Value {
        json!({"status":"unsupported"})
    }
    async fn push_live_timezone(&self, vm: &Value);
    async fn timezone_from_exit(
        &self,
        vm_id: &str,
        persist: bool,
    ) -> Result<(String, bool), String>;
    async fn raise_memory(&self, vm: &Value, memory: &Value) -> Value;
    fn proxy_row(&self, proxy_id: &str) -> Option<Value>;
    /// Explicit exit rebind; `degraded_switch` checks `degraded_pool_ids` under the bind lock.
    async fn rebind_exit(
        &self,
        vm_id: &str,
        proxy_id: Option<&str>,
        degraded_switch: bool,
    ) -> Result<(), String>;
    fn user_exists(&self, id: &str) -> bool;
    fn afo_config(&self) -> Value;
    fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>);
    fn scheduler_changed(&self);
}

fn fail(code: StatusCode, body: Value) -> Response {
    json(code, &body)
}

fn bad(msg: &str) -> Response {
    fail(
        StatusCode::BAD_REQUEST,
        json!({ "ok": false, "error": { "message": msg } }),
    )
}

fn has(body: &Map<String, Value>, k: &str) -> bool {
    body.contains_key(k)
}

pub(crate) fn strict_integer(v: &Value, min: f64, max: f64, label: &str) -> Result<(), String> {
    let n = match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        _ => return Err(format!("{label} must be an integer")),
    };
    if !n.is_finite() || n.fract() != 0.0 {
        return Err(format!("{label} must be an integer"));
    }
    if n < min || n > max {
        return Err(format!(
            "{label} must be between {} and {}",
            super::js::num_to_string(min),
            super::js::num_to_string(max)
        ));
    }
    Ok(())
}

fn hhmm_ok(v: Option<&Value>) -> Option<u32> {
    let s = trim(&string_or_empty(v)).to_owned();
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' || !b[0..2].iter().chain(&b[3..5]).all(u8::is_ascii_digit) {
        return None;
    }
    let h: u32 = s[0..2].parse().ok()?;
    let m: u32 = s[3..5].parse().ok()?;
    (h <= 23 && m <= 59).then_some(h * 60 + m)
}

pub(crate) fn parse_active_hours(raw: &Value) -> Result<Value, String> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    if !raw.is_object() {
        return Err("active_hours must be an object or null".into());
    }
    let (Some(s), Some(e)) = (hhmm_ok(raw.get("start")), hhmm_ok(raw.get("end"))) else {
        return Err("active_hours.start and active_hours.end must be \"HH:MM\"".into());
    };
    if s == e {
        return Err("active_hours.start and active_hours.end must differ".into());
    }
    let mut o = Map::new();
    o.insert(
        "start".into(),
        json!(format!("{:02}:{:02}", s / 60, s % 60)),
    );
    o.insert("end".into(), json!(format!("{:02}:{:02}", e / 60, e % 60)));
    if present(raw.get("timezone")) && !trim(&super::js::string(raw.get("timezone"))).is_empty() {
        match valid_timezone(raw.get("timezone")) {
            Some(z) => {
                o.insert("timezone".into(), json!(z));
            }
            None => return Err("active_hours.timezone must be a valid IANA name".into()),
        }
    }
    if present(raw.get("days")) {
        let days = match raw.get("days") {
            Some(Value::Array(a)) => {
                let mut out: Vec<i64> = Vec::new();
                for d in a {
                    let n = number(Some(d));
                    if n.fract() == 0.0 && (0.0..=6.0).contains(&n) && !out.contains(&(n as i64)) {
                        out.push(n as i64);
                    }
                }
                out.sort_unstable();
                out
            }
            _ => Vec::new(),
        };
        if days.is_empty() {
            return Err(
                "active_hours.days must be a non-empty array of weekday numbers 0–6".into(),
            );
        }
        o.insert("days".into(), json!(days));
    }
    Ok(Value::Object(o))
}

pub(crate) fn parse_schedule_level(v: &Value, _is_codex: bool) -> Result<Value, String> {
    if v.is_null() || trim(&super::js::string(Some(v))).to_lowercase() == "auto" {
        return Ok(Value::Null);
    }
    if !matches!(v, Value::Number(_) | Value::String(_)) {
        return Err("schedule_level must be an integer from 1 to 10, null, or \"auto\"".into());
    }
    if matches!(v, Value::String(s) if trim(s).is_empty()) {
        return Err("schedule_level must be an integer from 1 to 10, null, or \"auto\"".into());
    }
    let n = number(Some(v));
    if !n.is_finite() || n.fract() != 0.0 || !(1.0..=10.0).contains(&n) {
        return Err("schedule_level must be an integer from 1 to 10, null, or \"auto\"".into());
    }
    Ok(num(n))
}

#[test]
fn single_slot_priorities_accept_manual_and_auto_and_reject_invalid() {
    for is_codex in [true, false] {
        for (raw, expected) in [
            (json!(1), json!(1)),
            (json!(7), json!(7)),
            (json!(10), json!(10)),
            (json!("10"), json!(10)),
            (Value::Null, Value::Null),
            (json!("auto"), Value::Null),
        ] {
            assert_eq!(parse_schedule_level(&raw, is_codex), Ok(expected));
        }
        for invalid in [
            json!(0),
            json!(11),
            json!(5.5),
            json!("5.5"),
            json!(""),
            json!(true),
        ] {
            assert!(
                parse_schedule_level(&invalid, is_codex).is_err(),
                "{invalid:?}"
            );
        }
    }
    assert!(crate::acl::authorize_panel_route("PATCH", "/api/panel/vms/vm-c1", Some("admin")).ok);
    assert!(
        crate::acl::authorize_panel_route("POST", "/api/panel/vms/pool-policy", Some("admin")).ok
    );
    for role in [Some("user"), Some("super"), None] {
        assert!(!crate::acl::authorize_panel_route("PATCH", "/api/panel/vms/vm-c1", role).ok);
        assert!(!crate::acl::authorize_panel_route("POST", "/api/panel/vms/pool-policy", role).ok);
    }
}

pub(crate) fn parse_quota_override(raw: &Value) -> Result<Value, String> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let Value::Object(m) = raw else {
        return Err("quota_override must be an object or null".into());
    };
    let mut out = Map::new();
    for (k, v) in m {
        let known = [
            "limit_5h",
            "limit_7d",
            "block_on_5h",
            "block_on_7d",
            "weekly_split",
            "daily_session_limit",
            "daily_image_limit",
        ];
        if !known.contains(&k.as_str()) {
            return Err(format!("quota_override.{k} is not supported"));
        }
        if v.is_null() {
            continue;
        }
        match k.as_str() {
            "block_on_5h" | "block_on_7d" | "weekly_split" => {
                if !v.is_boolean() {
                    return Err(format!("quota_override.{k} must be a boolean"));
                }
            }
            "daily_session_limit" | "daily_image_limit" => {
                let ok = matches!(v, Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0 && (0.0..=100_000.0).contains(&f)));
                if !ok {
                    return Err(format!(
                        "quota_override.{k} must be an integer from 0 to 100000"
                    ));
                }
            }
            _ => {
                let ok = matches!(v, Value::Number(n) if n.as_f64().is_some_and(|f| f.is_finite() && (0.3..=1.0).contains(&f)));
                if !ok {
                    return Err(format!("quota_override.{k} must be a ratio from 0.3 to 1"));
                }
            }
        }
        out.insert(k.clone(), v.clone());
    }
    Ok(if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    })
}

pub(crate) fn parse_subscription_expires_at(v: &Value) -> Result<Value, &'static str> {
    const ERR: &str = "订阅到期时间必须是 YYYY-MM-DD 或有效的 ISO 时间戳";
    const MIN: f64 = 946_684_800_000.0; // 2000-01-01
    const MAX: f64 = 4_133_980_799_999.0; // 2100-12-31T23:59:59.999Z
    let cal = |s: &str| -> Option<String> {
        let b = s.as_bytes();
        if b.len() < 10
            || b[4] != b'-'
            || b[7] != b'-'
            || !b[..4]
                .iter()
                .chain(&b[5..7])
                .chain(&b[8..10])
                .all(u8::is_ascii_digit)
        {
            return None;
        }
        let (y, m, d): (i64, u32, u32) = (
            s[..4].parse().ok()?,
            s[5..7].parse().ok()?,
            s[8..10].parse().ok()?,
        );
        if !(2000..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let ms = vm2_slot::lifecycle::parse_iso_ms(&format!("{:04}-{:02}-{:02}", y, m, d))?;
        let back = vm2_slot::util::iso_from_ms(ms);
        (back[..10] == format!("{:04}-{:02}-{:02}", y, m, d)).then(|| back[..10].to_owned())
    };
    match v {
        Value::Null => Ok(Value::Null),
        Value::String(s) => {
            let t = trim(s);
            if t.is_empty() {
                return Ok(Value::Null);
            }
            if t.len() == 10 {
                return cal(t).map(Value::String).ok_or(ERR);
            }
            let b = t.as_bytes();
            if b.len() < 11 || !matches!(b[10], b'T' | b' ') || cal(&t[..10]).is_none() {
                return Err(ERR);
            }
            let ms = super::js::date_parse(t).ok_or(ERR)?;
            if !(MIN..=MAX).contains(&ms) {
                return Err(ERR);
            }
            Ok(json!(super::js::iso(ms)))
        }
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if !f.is_finite() {
                return Err(ERR);
            }
            let ms = if f < 1e12 { f * 1000.0 } else { f };
            if !(MIN..=MAX).contains(&ms) {
                return Err(ERR);
            }
            Ok(json!(super::js::iso(ms)))
        }
        _ => Err(ERR),
    }
}

pub(crate) fn normalize_auth_scheme(raw: &str) -> &'static str {
    match trim(raw).to_lowercase().replace('-', "_").as_str() {
        "authorization_bearer" | "bearer" | "authorization" | "oauth" => "authorization_bearer",
        "x_goog_api_key" | "goog_api_key" | "gemini_api_key" => "x_goog_api_key",
        "x_api_key" | "apikey" | "api_key" => "x_api_key",
        _ => "",
    }
}

const REQUIRED_MSG: &str = "max_concurrency, max_rpm, max_sessions, session_slots, quota_override, allowed_models, auth_scheme, inference_engine, persona_preset, prompt_mask_override, dataplane, crag_kernel_version, schedule_level, active_hours, timezone, weight, name, subscription_expires_at, machine.memory or timezone_follow_proxy required";

static CREDENTIAL_FAILURE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)oauth_revoked|oauth_invalid_grant|invalid_grant|refresh_token_missing|token has been revoked|token_revoked|invalidated oauth token").expect("re")
});

fn obj_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn policy_patch(lc: &SlotLifecycle, id: &str, f: impl FnOnce(&mut JsObject)) -> Option<JsObject> {
    lc.deps
        .store
        .patch(id, |r| {
            let mut policy = r
                .get("policy")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            f(&mut policy);
            r.set("policy", policy);
            Patch::Mutated
        })
        .ok()
        .flatten()
}

pub async fn patch_vm(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(svc) = service(&state) else {
        return unavailable();
    };
    let Some(lc) = svc.lifecycle.clone() else {
        return super::lifecycle::no_lifecycle();
    };
    let id = super::detail::last_segment(&meta.path).to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let rt = svc.patch_runtime.clone();
    let role = auth.identity().role;
    let svc2 = svc.clone();
    let lc2 = lc.clone();
    let id2 = id.clone();
    let meta2 = meta.clone();
    let auth2 = auth.clone();
    let state2 = state.clone();
    let out = lc
        .exec
        .run(&id, move || async move {
            run_patch(
                &state2,
                &svc2,
                &lc2,
                rt.as_deref(),
                &id2,
                body,
                role,
                &meta2,
                &auth2,
            )
            .await
        })
        .await;
    match out {
        Ok(r) => r,
        Err(e) => json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "code": "migration_busy", "message": e.to_string() } }),
        ),
    }
}

/// Invalidates lower caches on drop if an error or cancellation interrupts multi-write apply.
struct PartialPatch<'a> {
    state: &'a PanelState,
    meta: &'a RequestMeta,
    finished: bool,
}

impl Drop for PartialPatch<'_> {
    fn drop(&mut self) {
        if !self.finished {
            crate::app::invalidate_mutation(self.state, &self.meta.method, &self.meta.path);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_patch(
    state: &PanelState,
    svc: &Arc<super::list::SlotsService>,
    lc: &Arc<SlotLifecycle>,
    rt: Option<&dyn SlotPatchRuntime>,
    id: &str,
    body: Value,
    role: PanelRole,
    meta: &RequestMeta,
    auth: &AuthContext,
) -> Response {
    let Some(current) = lc.deps.store.read(id).ok().flatten() else {
        return fail(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": { "message": "vm not found" } }),
        );
    };
    let cur = obj_value(&current);
    let is_codex = super::summary::is_codex_vm_val(&cur);
    let b = match &body {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    if let Some(v) = b.get("id") {
        let requested = if v.is_null() {
            String::new()
        } else {
            trim(&super::js::string(Some(v))).to_owned()
        };
        if !requested.is_empty() && requested != id {
            return fail(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": { "code": vm2_slot::slot_code::SLOT_ID_IMMUTABLE, "message": vm2_slot::slot_code::SLOT_ID_IMMUTABLE_MESSAGE } }),
            );
        }
    }
    let routing = rt.map(|r| r.routing()).unwrap_or(Value::Null);
    let has_conc = has(&b, "max_concurrency") || has(&b, "maxConcurrency");
    let has_rpm = has(&b, "max_rpm") || has(&b, "maxRpm") || has(&b, "rpm_limit");
    let next_conc = if has(&b, "max_concurrency") {
        b.get("max_concurrency")
    } else {
        b.get("maxConcurrency")
    }
    .cloned()
    .unwrap_or(Value::Null);
    let next_rpm = if has(&b, "max_rpm") {
        b.get("max_rpm")
    } else if has(&b, "maxRpm") {
        b.get("maxRpm")
    } else {
        b.get("rpm_limit")
    }
    .cloned()
    .unwrap_or(Value::Null);
    let has_conc_null = has_conc
        && !b
            .get("max_concurrency")
            .or(b.get("maxConcurrency"))
            .is_some_and(|v| !v.is_null());
    let has_max_sessions = has(&b, "max_sessions");
    let has_warm = has(&b, "ws_warm_target");
    if has_warm && !is_codex {
        return bad("WS 预热仅支持 OpenAI 账号");
    }
    let has_primary = has(&b, "max_primary_sessions");
    let has_sub = has(&b, "max_subagents_per_session");
    let inherit_conc = b.get("max_concurrency") == Some(&Value::Null);
    let inherit_rpm =
        b.get("max_rpm") == Some(&Value::Null) || b.get("rpm_limit") == Some(&Value::Null);
    let has_slots = has(&b, "session_slots");
    let has_quota = has(&b, "quota_override");
    let has_models = has(&b, "allowed_models");
    let has_auth = present(b.get("auth_scheme")) || present(b.get("authScheme"));
    let has_level = has(&b, "schedule_level");
    let has_hours = has(&b, "active_hours");
    let has_tz = has(&b, "timezone");
    let has_weight = has(&b, "weight");
    let has_name = has(&b, "name");
    let has_expiry = has(&b, "subscription_expires_at");
    let has_memory = has(&b, "memory")
        || matches!(b.get("machine"), Some(Value::Object(m)) if m.contains_key("memory"));
    let follow_tz = b.get("timezone_follow_proxy") == Some(&Value::Bool(true))
        || b.get("timezoneFollowProxy") == Some(&Value::Bool(true));
    let has_policy = [
        "inference_engine",
        "persona_preset",
        "prompt_mask_override",
        "dataplane",
        "crag_kernel_version",
    ]
    .iter()
    .any(|k| has(&b, k));
    let _ = has_conc_null;
    let afo = match validate_afo(&b, &cur, role, rt) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if !has_conc
        && !has_rpm
        && !inherit_conc
        && !inherit_rpm
        && !has_slots
        && !has_max_sessions
        && !has_warm
        && !has_primary
        && !has_sub
        && !has_quota
        && !has_models
        && !has_auth
        && !has_policy
        && !has_level
        && !has_hours
        && !has_tz
        && !has_weight
        && !has_name
        && !has_expiry
        && !has_memory
        && !follow_tz
        && !afo.any
    {
        return bad(REQUIRED_MSG);
    }
    if has_name {
        if let Err(msg) = vm2_slot::slot_code::parse_vm_display_name(&from_serde(
            b.get("name").unwrap_or(&Value::Null),
        )) {
            return fail(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_name", "message": msg, "param": "name" } }),
            );
        }
    }
    let parsed_expiry = if has_expiry {
        match parse_subscription_expires_at(
            b.get("subscription_expires_at").unwrap_or(&Value::Null),
        ) {
            Ok(v) => Some(v),
            Err(msg) => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_subscription_expires_at", "message": msg, "param": "subscription_expires_at" } }),
                );
            }
        }
    } else {
        None
    };
    let vendor = if is_codex { "openai" } else { "anthropic" };
    let session_max = vm2_core::routing::capacity::session_limit_max(vendor) as f64;
    let checks: Vec<(bool, &Value, f64, f64, &str)> = vec![
        (
            has_warm && !b["ws_warm_target"].is_null(),
            b.get("ws_warm_target").unwrap_or(&Value::Null),
            0.,
            128.,
            "ws_warm_target",
        ),
        (
            has_conc && !next_conc.is_null(),
            &next_conc,
            1.0,
            256.0,
            "max_concurrency",
        ),
        (
            has_rpm && !next_rpm.is_null(),
            &next_rpm,
            0.0,
            1_000_000.0,
            "max_rpm",
        ),
        (
            has_slots && !b["session_slots"].is_null(),
            b.get("session_slots").unwrap_or(&Value::Null),
            1.0,
            20.0,
            "session_slots",
        ),
        (
            has_max_sessions && !b["max_sessions"].is_null(),
            b.get("max_sessions").unwrap_or(&Value::Null),
            0.0,
            256.0,
            "max_sessions",
        ),
        (
            has_primary && !b["max_primary_sessions"].is_null(),
            b.get("max_primary_sessions").unwrap_or(&Value::Null),
            1.0,
            session_max,
            "max_primary_sessions",
        ),
        (
            has_sub && !b["max_subagents_per_session"].is_null(),
            b.get("max_subagents_per_session").unwrap_or(&Value::Null),
            0.0,
            session_max,
            "max_subagents_per_session",
        ),
        (
            has_weight && !b["weight"].is_null(),
            b.get("weight").unwrap_or(&Value::Null),
            1.0,
            100.0,
            "weight",
        ),
    ];
    for (on, v, min, max, label) in checks {
        if on {
            if let Err(msg) = strict_integer(v, min, max, label) {
                return fail(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": { "code": "invalid_scheduling_value", "message": msg } }),
                );
            }
        }
    }
    let level = if has_level {
        match parse_schedule_level(b.get("schedule_level").unwrap_or(&Value::Null), is_codex) {
            Ok(v) => Some(v),
            Err(m) => return bad(&m),
        }
    } else {
        None
    };
    let hours = if has_hours {
        match parse_active_hours(b.get("active_hours").unwrap_or(&Value::Null)) {
            Ok(v) => Some(v),
            Err(m) => return bad(&m),
        }
    } else {
        None
    };
    let quota = if has_quota {
        match parse_quota_override(b.get("quota_override").unwrap_or(&Value::Null)) {
            Ok(v) => Some(v),
            Err(m) => return bad(&m),
        }
    } else {
        None
    };
    if is_codex {
        if let Some(Value::Object(map)) = quota.as_ref() {
            if map
                .keys()
                .any(|k| k != "limit_5h" && k != "limit_7d" && k != "daily_image_limit")
            {
                return fail(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": { "code": "gpt_quota_override_forbidden", "message": "GPT slots do not use Claude quota tiers" } }),
                );
            }
        }
    } else if let Some(Value::Object(map)) = quota.as_ref() {
        if map.contains_key("daily_image_limit") {
            return fail(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": { "code": "claude_image_limit_forbidden", "message": "Claude slots do not use OpenAI daily image limits" } }),
            );
        }
    }
    if has_max_sessions && !is_codex {
        return fail(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": { "code": "claude_max_sessions_forbidden", "message": "Claude 槽不使用 OpenAI 会话容量上限" } }),
        );
    }
    let models = if has_models {
        match parse_allowed_models(b.get("allowed_models").unwrap_or(&Value::Null), rt) {
            Ok(v) => Some(v),
            Err(m) => return bad(&m),
        }
    } else {
        None
    };
    let policy_patch_obj = if has_policy {
        match vm2_slot::lifecycle::kernel_switch::parse_slot_engine_policy_patch(&js_body(&body)) {
            Ok(p) => Some(p),
            Err(m) => return bad(&m),
        }
    } else {
        None
    };
    if let Some(ref p) = policy_patch_obj {
        let target_is_zero = p
            .get("persona_preset")
            .and_then(JsValue::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("zero"));
        if target_is_zero {
            let confirmed = b.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
            let prev_persona = vm2_slot::kernel_config::resolve_slot_persona_preset(
                &from_serde(&cur),
                &from_serde(&routing),
            );
            let created_at_ms = vm2_slot::proxy_risk::parse_timestamp_ms(cur.get("created_at"));
            let now_ms = vm2_jscompat::time::now_millis() as i64;
            if let Some(check) = vm2_slot::proxy_risk::check_legacy_persona_zero_switch(
                id,
                created_at_ms,
                now_ms,
                prev_persona,
                true,
                confirmed,
            ) {
                if check.blocked {
                    return fail(
                        StatusCode::CONFLICT,
                        json!({
                            "ok": false,
                            "error": {
                                "type": "invalid_request_error",
                                "code": "legacy_persona_switch_blocked",
                                "message": check.message,
                                "details": {
                                    "vm_id": check.vm_id,
                                    "age_days": check.age_days,
                                    "previous_persona": check.previous_persona,
                                    "target_persona": check.target_persona,
                                    "confirm_field": "confirm_legacy_persona_switch"
                                }
                            }
                        }),
                    );
                }
            }
        }
    }
    let mut timezone_sync: Option<Map<String, Value>> = None;
    if has_tz {
        match valid_timezone(b.get("timezone")) {
            Some(z) => {
                let mut m = Map::new();
                m.insert("timezone".into(), json!(z));
                m.insert("source".into(), json!("manual"));
                timezone_sync = Some(m);
            }
            None => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "invalid_timezone", "message": "时区必须是有效的 IANA 名称，如 Asia/Tokyo", "param": "timezone" } }),
                );
            }
        }
    } else if follow_tz {
        let r = match rt {
            Some(r) => r.timezone_from_exit(id, false).await,
            None => Err("proxy_timezone_unknown".into()),
        };
        match r {
            Ok((zone, _)) => {
                let mut m = Map::new();
                m.insert("applied".into(), json!(false));
                m.insert("timezone".into(), json!(zone));
                m.insert("source".into(), json!("proxy_geo"));
                timezone_sync = Some(m);
            }
            Err(reason) => {
                return fail(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": { "type": "invalid_request_error", "code": reason, "message": "未能从代理节点取到时区，请先检测代理地理位置" } }),
                );
            }
        }
    }
    let mut changes = PartialPatch {
        state,
        meta,
        finished: false,
    };
    let notify = |rt: Option<&dyn SlotPatchRuntime>, lc: &SlotLifecycle| {
        if let (Some(r), Some(v)) = (rt, lc.deps.store.read(id).ok().flatten()) {
            r.account_limits_changed(&obj_value(&v));
        }
    };
    let tiers = resolve_inherit(&routing, &cur);
    if has_conc || has_slots || has_sub || has_primary || has_warm || has_max_sessions {
        let Some(record) = policy_patch(lc, id, |p| {
            if let Some(value) = b.get("ws_warm_target") {
                if value.is_null() {
                    p.remove("wsWarmTarget");
                } else {
                    p.set("wsWarmTarget", from_serde(value));
                }
            }
            if let Some(value) = b.get("max_sessions") {
                p.set("sessionsOverride", !value.is_null());
                if value.is_null() {
                    let pol = super::summary::normalize_openai_quota_policy(path_v(
                        &routing,
                        &["codex", "quota"],
                    ));
                    if let Some(v) = pol.get("max_sessions").filter(|v| !v.is_null()) {
                        p.set("maxSessions", from_serde(v));
                    } else {
                        p.remove("maxSessions");
                    }
                } else {
                    p.set("maxSessions", from_serde(value));
                }
            }
            if has_conc {
                p.set(
                    "maxConcurrency",
                    if next_conc.is_null() {
                        tiers.0
                    } else {
                        number(Some(&next_conc))
                    },
                );
                p.set("concurrencyOverride", !next_conc.is_null());
            }
            for (key, field, marker) in [
                ("session_slots", "sessionSlots", "sessionSlotsOverride"),
                (
                    "max_primary_sessions",
                    "maxPrimarySessions",
                    "maxPrimarySessionsOverride",
                ),
                (
                    "max_subagents_per_session",
                    "maxSubagentsPerSession",
                    "maxSubagentsPerSessionOverride",
                ),
            ] {
                if let Some(value) = b.get(key) {
                    p.set(marker, !value.is_null());
                    p.set(field, from_serde(value));
                }
            }
        }) else {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok":false,"error":{"code":"slot_capacity_write_failed","message":"保存槽位容量失败"}}),
            );
        };
        if has_conc
            && !is_codex
            && let Some(ops) = &svc.ops_runtime
        {
            ops.account_limits(&obj_value(&record), true, false);
        }
        if let Some(runtime) = rt {
            // Codex kernel enforces the account's request limit itself, so project config on concurrency changes.
            if has_slots || (has_conc && is_codex) {
                runtime.project_kernel_config(&obj_value(&record)).await;
            }
            runtime.scheduler_changed();
        }
    }
    if has_rpm && !next_rpm.is_null() {
        let v = number(Some(&next_rpm)).clamp(0.0, 1e6);
        policy_patch(lc, id, |p| {
            p.set("maxRpm", v);
            p.set("rpmOverride", true);
        });
    }
    if has_rpm && next_rpm.is_null() {
        let v = tiers.1;
        policy_patch(lc, id, |p| {
            p.set("maxRpm", v);
            p.set("rpmOverride", false);
        });
    }
    if has_conc || has_rpm || has_max_sessions {
        notify(rt, lc);
    }
    let warm_reload =
        if is_codex && (has_warm || has_max_sessions || has_primary || has_conc || has_slots) {
            Some(match rt {
                Some(runtime) => runtime.sync_account_warm(id).await,
                None => json!({"status":"unsupported"}),
            })
        } else {
            None
        };
    if let Some(q) = &quota {
        let q = q.clone();
        policy_patch(lc, id, |p| {
            if q.is_null() {
                p.remove("quota");
            } else {
                p.set("quota", from_serde(&q));
            }
        });
        notify(rt, lc);
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if let Some(ms) = &models {
        let ms = ms.clone();
        policy_patch(lc, id, |p| {
            if ms.is_empty() {
                p.remove("allowed_models");
            } else {
                p.set(
                    "allowed_models",
                    JsValue::Array(ms.into_iter().map(JsValue::from).collect()),
                );
            }
        });
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if has(&b, "prompt_mask_override") {
        let raw_pmo = b.get("prompt_mask_override");
        let parsed_pmo = match raw_pmo {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let t = trim(s);
                if t.is_empty() || t.eq_ignore_ascii_case("inherit") {
                    Ok(None)
                } else if t.eq_ignore_ascii_case("on") {
                    Ok(Some("on"))
                } else if t.eq_ignore_ascii_case("off") {
                    Ok(Some("off"))
                } else {
                    Err(format!("invalid prompt_mask_override: {t}"))
                }
            }
            Some(_) => Err("prompt_mask_override must be 'on', 'off', or null".to_owned()),
        };
        let pmo = match parsed_pmo {
            Ok(v) => v,
            Err(msg) => {
                return json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": { "code": "invalid_prompt_mask_override", "message": msg } }),
                );
            }
        };
        let _ = lc.deps.store.patch(id, |r| {
            match pmo {
                Some(v) => r.set("prompt_mask_override", v),
                None => {
                    r.remove("prompt_mask_override");
                }
            }
            Patch::Mutated
        });
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if has_auth {
        let raw = string_or_empty(super::js::or(&[b.get("auth_scheme"), b.get("authScheme")]));
        let mode = string_or_empty(path_v(&cur, &["claude", "mode"]));
        let scheme = match normalize_auth_scheme(&raw) {
            "" => {
                if trim(&mode).to_lowercase().replace('_', "-") == "apikey" {
                    "x_api_key"
                } else {
                    "authorization_bearer"
                }
            }
            s => s,
        };
        let updated = lc.deps.store.patch(id, |r| {
            let mut c = r
                .get("claude")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            c.set("auth_scheme", scheme);
            r.set("claude", c);
            Patch::Mutated
        });
        let Some(vm) = updated.ok().flatten() else {
            return fail(
                StatusCode::NOT_FOUND,
                json!({ "ok": false, "error": { "message": "vm not found" } }),
            );
        };
        if let Some(r) = rt {
            if let Err(msg) = r.sync_auth_scheme(&obj_value(&vm), scheme).await {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    json!({ "ok": false, "error": { "code": "credential_sync_failed", "message": msg } }),
                );
            }
        }
    }
    let mut engine_switch = None;
    if let (Some(p), Some(ctx)) = (&policy_patch_obj, svc.switch_ctx(meta, auth, state)) {
        let r = lc.apply_slot_policy(id, p, &ctx).await;
        if !r.ok {
            let code = r.code.clone().unwrap_or_default();
            let status = if code == "vm_not_found" {
                StatusCode::NOT_FOUND
            } else if code.starts_with("license_") {
                StatusCode::FORBIDDEN
            } else if code == "gpt_engine_forbidden" || code == "crag_debian13_crag_only" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            return fail(
                status,
                json!({ "ok": false, "error": { "code": code, "message": r.error.clone().unwrap_or_else(|| "inference engine switch failed".into()) } }),
            );
        }
        engine_switch = Some(r);
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if let Some(l) = level {
        policy_patch(lc, id, |p| {
            if l.is_null() {
                p.remove("priority");
                p.remove("priorityPinned");
            } else {
                p.set("priority", from_serde(&l));
                if is_codex {
                    p.set("priorityPinned", true);
                }
            }
        });
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if let Some(h) = hours {
        policy_patch(lc, id, |p| {
            if h.is_null() {
                p.remove("active_hours");
            } else {
                p.set("active_hours", from_serde(&h));
            }
        });
        if let Some(r) = rt {
            r.scheduler_changed();
        }
    }
    if has_tz {
        if let Some(ts) = timezone_sync.as_mut() {
            let zone = ts["timezone"].as_str().unwrap_or("UTC").to_owned();
            let prev = string_or_empty(cur.get("timezone"));
            let z2 = zone.clone();
            let vm = lc.deps.store.patch(id, move |r| {
                r.set("timezone", z2.clone());
                r.set("timezone_source", "manual");
                if let Some(JsValue::Object(fp)) = r.get_mut("fingerprint") {
                    fp.set("timezone", z2.clone());
                }
                let loc = r.get("locale").cloned();
                if let Some(JsValue::Object(mp)) = r.get_mut("machine_profile") {
                    mp.set("timezone", z2);
                    if let Some(l) = loc.filter(JsValue::truthy) {
                        mp.set("locale", l);
                    }
                }
                Patch::Mutated
            });
            let Some(vm) = vm.ok().flatten() else {
                return fail(
                    StatusCode::NOT_FOUND,
                    json!({ "ok": false, "error": { "message": "vm not found" } }),
                );
            };
            let vmv = obj_value(&vm);
            let hot = match rt {
                Some(r) => r.project_kernel_config(&vmv).await,
                None => false,
            };
            ts.insert("applied".into(), json!(true));
            ts.insert("kernel_hot".into(), json!(hot));
            if vmv.get("status").and_then(Value::as_str) == Some("running") {
                if path_v(&vmv, &["runtime", "type"]).and_then(Value::as_str) == Some("kvm") {
                    if let Some(r) = rt {
                        r.push_live_timezone(&vmv).await;
                    }
                } else if prev != zone {
                    ts.insert("restart_recommended_for_tz".into(), json!(true));
                }
            }
            if let Some(r) = rt {
                r.scheduler_changed();
            }
        }
    } else if follow_tz {
        if let Some(r) = rt {
            if let Ok((zone, applied)) = r.timezone_from_exit(id, true).await {
                let mut m = Map::new();
                m.insert("applied".into(), json!(applied));
                m.insert("timezone".into(), json!(zone));
                m.insert("source".into(), json!("proxy_geo"));
                if applied {
                    let vm = lc
                        .deps
                        .store
                        .read(id)
                        .ok()
                        .flatten()
                        .map(|v| obj_value(&v))
                        .unwrap_or(Value::Null);
                    m.insert(
                        "kernel_hot".into(),
                        json!(r.project_kernel_config(&vm).await),
                    );
                    if vm.get("status").and_then(Value::as_str) == Some("running")
                        && path_v(&vm, &["runtime", "type"]).and_then(Value::as_str) != Some("kvm")
                    {
                        m.insert("restart_recommended_for_tz".into(), json!(true));
                    }
                    r.scheduler_changed();
                }
                timezone_sync = Some(m);
            }
        }
    }
    // Already holding the slot queue; run name/weight patch inline.
    if has_name || has_weight {
        let mut sub = JsObject::new();
        for k in ["name", "weight"] {
            if let Some(v) = b.get(k) {
                sub.set(k, from_serde(v));
            }
        }
        if let Err(e) = lc.run(id, SlotCmd::Patch { body: sub }).await {
            return step_error(&e);
        }
        if has_weight {
            if let Some(r) = rt {
                r.scheduler_changed();
            }
        }
    }
    if let Some(exp) = parsed_expiry {
        let account_key = [
            path_v(&cur, &["claude", "account_uuid"]),
            path_v(&cur, &["claude", "email"]),
            cur.get("email"),
        ]
        .into_iter()
        .find_map(|v| match v {
            Some(Value::String(s))
                if !trim(s).is_empty() && trim(s).encode_utf16().count() <= 254 =>
            {
                let t = trim(s);
                Some(if t.contains('@') {
                    t.to_lowercase()
                } else {
                    t.to_owned()
                })
            }
            _ => None,
        });
        lc.deps
            .store
            .patch(id, move |r| {
                if exp.is_null() {
                    r.remove("subscription_expires_at");
                    r.remove("subscription_expires_account");
                } else {
                    r.set("subscription_expires_at", from_serde(&exp));
                    match &account_key {
                        Some(k) => r.set("subscription_expires_account", k.clone()),
                        None => {
                            r.remove("subscription_expires_account");
                        }
                    }
                }
                Patch::Mutated
            })
            .ok();
    }
    let mut memory_raise = None;
    if has_memory {
        let requested = match b.get("machine") {
            Some(Value::Object(m)) => m.get("memory").cloned().unwrap_or(Value::Null),
            _ => b.get("memory").cloned().unwrap_or(Value::Null),
        };
        let live = lc
            .deps
            .store
            .read(id)
            .ok()
            .flatten()
            .map(|v| obj_value(&v))
            .unwrap_or_else(|| cur.clone());
        let raised = match rt {
            Some(r) => r.raise_memory(&live, &requested).await,
            None => {
                json!({ "ok": false, "code": "memory_raise_unavailable", "message": "memory raise not configured" })
            }
        };
        if raised.get("ok") != Some(&Value::Bool(true)) {
            let code = raised.get("code").and_then(Value::as_str).unwrap_or("");
            let status = match code {
                "vm_not_found" => StatusCode::NOT_FOUND,
                "invalid_memory" | "memory_not_increased" | "kvm_memory_raise_forbidden" => {
                    StatusCode::BAD_REQUEST
                }
                _ => StatusCode::BAD_GATEWAY,
            };
            let g = |k: &str| super::js::coalesce_null(&[raised.get(k)]);
            return fail(
                status,
                json!({ "ok": false, "error": {
                    "code": raised.get("code"),
                    "message": raised.get("message"),
                    "requested": coalesce(&[raised.get("requested"), Some(&requested)]).cloned().unwrap_or(Value::Null),
                    "container_memory": g("container_memory"),
                    "current": g("current"),
                    "application_state": g("application_state"),
                    "config_unchanged": g("config_unchanged"),
                    "rollback_attempted": coalesce(&[raised.get("rollback_attempted")]).cloned().unwrap_or(json!(false)),
                    "rollback_succeeded": coalesce(&[raised.get("rollback_succeeded")]).cloned().unwrap_or(json!(false)),
                    "before_memory": g("before_memory"),
                    "before_swap_bytes": g("before_swap_bytes"),
                    "observed_memory_swap": g("observed_memory_swap"),
                }}),
            );
        }
        memory_raise = Some(
            json!({ "previous": raised.get("previous"), "memory": raised.get("memory"), "container_memory": raised.get("container_memory") }),
        );
    }
    if afo.any {
        if let Err(resp) = apply_afo(lc, rt, id, &cur, &afo, &b).await {
            return resp;
        }
        if afo.schedulable == Some(true)
            && let Some(r) = svc.sched_runtime.as_ref()
        {
            r.manual_enabled(id).await;
        }
    }
    let resp = super::list::detail_response(state, svc, id, role, auth).await;
    let Ok((code, mut detail)) = resp else {
        return crate::response::internal_error();
    };
    if let Some(d) = detail.get_mut("data").and_then(Value::as_object_mut) {
        if let Some(reload) = warm_reload {
            d.insert("ws_warm_reload".into(), reload);
        }
        if let Some(r) = &engine_switch {
            if r.reclaim_pending {
                d.insert("reclaim_pending".into(), json!(true));
            }
            if r.deferred_start {
                d.insert("deferred_start".into(), json!(true));
                d.insert(
                    "deferred_reason".into(),
                    r.deferred_reason
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                d.insert(
                    "start_error".into(),
                    r.start_error
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
            let vm = r.vm.as_ref().map(obj_value).unwrap_or(Value::Null);
            d.insert(
                "engine_switch".into(),
                json!({
                    "configured_engine": super::js::or_null(&[vm.get("inference_engine")]),
                    "resolved_engine": "rust",
                    "active_engine": "rust",
                    "runtime": vm.get("runtime").cloned().unwrap_or(Value::Null),
                }),
            );
        }
        if let Some(ts) = timezone_sync {
            d.insert("timezone_sync".into(), Value::Object(ts));
        }
        if let Some(m) = memory_raise {
            d.insert("memory_raise".into(), m);
        }
    }
    changes.finished = code.is_success();
    json(code, &detail)
}

fn step_error(e: &StepError) -> Response {
    let mut err = Map::new();
    if e.code == "invalid_name" {
        err.insert("type".into(), json!("invalid_request_error"));
        err.insert("code".into(), json!(e.code));
        err.insert("message".into(), json!(e.message));
        err.insert("param".into(), json!("name"));
    } else {
        err.insert("code".into(), json!(e.code));
        err.insert("message".into(), json!(e.message));
    }
    json(
        StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
        &json!({ "ok": false, "error": Value::Object(err) }),
    )
}

fn path_v<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    super::js::path(Some(v), keys)
}

pub(crate) fn resolve_inherit(routing: &Value, vm: &Value) -> (f64, f64) {
    if super::summary::is_codex_vm_val(vm) {
        let p = super::summary::normalize_openai_quota_policy(path_v(routing, &["codex", "quota"]));
        return (
            number(
                vm2_core::routing::capacity::row(
                    routing,
                    vm2_core::routing::capacity::openai_key(vm),
                )
                .get("max_concurrency"),
            ),
            number(p.get("max_rpm")).max(0.0),
        );
    }
    let summary = super::summary::summarize_vm(vm, 0.0);
    let tier = super::quota::infer_claude_tier(&summary, &json!({}));
    let known = truthy(path_v(vm, &["claude", "account_tier"]))
        || truthy(vm.get("account_tier"))
        || truthy(path_v(vm, &["claude", "has_access"]))
        || truthy(vm.get("has_token"));
    let tier = if known { tier } else { "default" };
    let p = super::quota::resolve_tier_policy(routing.get("tiers"), tier);
    (
        number(
            vm2_core::routing::capacity::row(
                routing,
                vm2_core::routing::capacity::claude_key(vm, None),
            )
            .get("max_concurrency"),
        ),
        number(p.get("max_rpm")),
    )
}

fn parse_allowed_models(
    raw: &Value,
    rt: Option<&dyn SlotPatchRuntime>,
) -> Result<Vec<String>, String> {
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Value::Array(items) = raw else {
        return Err("allowed_models must be an array".into());
    };
    let mut ids: Vec<String> = Vec::new();
    for it in items {
        let v = trim(&string_or_empty(Some(it))).to_owned();
        if v.is_empty() {
            continue;
        }
        let resolved = match rt {
            Some(r) => r.resolve_model(&v),
            None => Some(v.clone()),
        };
        let Some(id) = resolved else {
            return Err(format!("unknown model: {v}"));
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

#[derive(Default)]
struct Afo {
    any: bool,
    note: Option<String>,
    schedulable: Option<bool>,
    owner: Option<Option<String>>,
    proxy: Option<Option<String>>,
    supplier: bool,
}

fn validate_afo(
    b: &Map<String, Value>,
    cur: &Value,
    role: PanelRole,
    rt: Option<&dyn SlotPatchRuntime>,
) -> Result<Afo, Response> {
    let has_note = b.contains_key("note");
    let has_sched = b.contains_key("schedulable");
    let has_proxy = b.contains_key("proxy_id");
    let has_owner = b.contains_key("owner_user_id") || b.contains_key("user_id");
    let has_sup = [
        "supplier",
        "supplier_id",
        "supplier_name",
        "supplier_email",
        "supplier_tier",
        "external_source",
    ]
    .iter()
    .any(|k| b.contains_key(*k));
    let mut a = Afo {
        any: has_note || has_sched || has_proxy || has_owner || has_sup,
        supplier: has_sup,
        ..Afo::default()
    };
    if !a.any {
        return Ok(a);
    }
    let err = |s: StatusCode, code: &str, msg: &str| {
        fail(
            s,
            json!({ "ok": false, "error": { "code": code, "message": msg } }),
        )
    };
    let forbidden = || {
        err(
            StatusCode::FORBIDDEN,
            "forbidden",
            crate::acl::MSG_FORBIDDEN_DEFAULT,
        )
    };
    if has_note {
        match b.get("note") {
            Some(Value::Null) => a.note = Some(String::new()),
            Some(Value::String(s)) => {
                a.note = Some(String::from_utf16_lossy(
                    &trim(s).encode_utf16().take(500).collect::<Vec<u16>>(),
                ))
            }
            _ => {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "invalid_note",
                    "note must be a string or null",
                ));
            }
        }
    }
    if has_sched {
        let Some(Value::Bool(on)) = b.get("schedulable") else {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "schedulable must be a boolean",
            ));
        };
        let refresh_err = if super::summary::is_codex_vm_val(cur) {
            super::js::or(&[
                cur.get("refresh_error"),
                path_v(cur, &["codex", "refresh_error"]),
            ])
        } else {
            super::js::or(&[
                path_v(cur, &["claude", "refresh_error"]),
                cur.get("refresh_error"),
            ])
        };
        let blob = format!(
            "{} {}",
            string_or_empty(refresh_err),
            string_or_empty(cur.get("schedule_disabled_reason"))
        );
        if *on && CREDENTIAL_FAILURE.is_match(&blob) {
            return Err(err(
                StatusCode::CONFLICT,
                "credential_unavailable",
                "凭证已失效或吊销，请重新导入凭证后再开启调度",
            ));
        }
        a.schedulable = Some(*on);
    }
    let mut next_owner = super::summary::normalize_owner(cur.get("owner_user_id"));
    if has_owner {
        if role != PanelRole::Admin {
            return Err(forbidden());
        }
        let raw = if b.contains_key("user_id") {
            b.get("user_id")
        } else {
            b.get("owner_user_id")
        };
        next_owner = match raw {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            other => super::summary::normalize_owner(other),
        };
        let allow_external = rt
            .map(|r| r.afo_config())
            .and_then(|c| c.get("allow_external_owner_ids").cloned())
            == Some(Value::Bool(true));
        if let (Some(o), Some(r)) = (&next_owner, rt) {
            if !allow_external && !r.user_exists(o) {
                return Err(err(
                    StatusCode::NOT_FOUND,
                    "user_not_found",
                    "user not found",
                ));
            }
        }
        let origin = super::js::or(&[cur.get("origin")])
            .filter(|v| truthy(Some(v)))
            .and_then(Value::as_str)
            .unwrap_or("platform");
        if next_owner.is_none() && origin == "user_created" {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "cannot_unassign_user_created",
                "自建 VM 不能收回进平台池，请删除",
            ));
        }
        a.owner = Some(next_owner.clone());
    }
    if has_proxy {
        if role != PanelRole::Admin {
            return Err(forbidden());
        }
        match b.get("proxy_id") {
            Some(Value::Null) => a.proxy = Some(None),
            Some(Value::String(s)) if s.is_empty() => a.proxy = Some(None),
            Some(Value::String(s)) => {
                let pid = trim(s).to_owned();
                let row = rt.and_then(|r| r.proxy_row(&pid));
                let owner_ok = row.as_ref().is_some_and(|r| {
                    let po = super::summary::normalize_owner(r.get("owner_user_id"));
                    po.is_none() || po == next_owner
                });
                let Some(row) = row.filter(|_| owner_ok) else {
                    return Err(err(
                        StatusCode::NOT_FOUND,
                        "proxy_not_found",
                        "所选出口不存在或不能绑到此槽位",
                    ));
                };
                let bound: Vec<String> = row
                    .get("bound_vm_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|x| string_or_empty(Some(x))).collect())
                    .unwrap_or_default();
                let vid = string_or_empty(cur.get("id"));
                let already = bound.contains(&vid);
                if !already
                    && (vm2_slot::exit::ProxyState::from_public(&row)
                        .check(true)
                        .is_err()
                        || vm2_slot::exit::public_vm_seats(&row).remaining() == 0)
                {
                    return Err(err(
                        StatusCode::CONFLICT,
                        "proxy_unavailable",
                        "所选出口已失效或已绑满",
                    ));
                }
                a.proxy = Some(Some(pid));
            }
            _ => {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "invalid_proxy_id",
                    "proxy_id must be a string or null",
                ));
            }
        }
    }
    if has_sup && role != PanelRole::Admin {
        return Err(forbidden());
    }
    Ok(a)
}

#[test]
fn vm_patch_user_id_alias_wins_over_owner_user_id() {
    let input = json!({"user_id":"new-owner", "owner_user_id":"legacy-owner"});
    let changes = validate_afo(
        input.as_object().unwrap(),
        &json!({}),
        PanelRole::Admin,
        None,
    )
    .unwrap();
    assert_eq!(changes.owner, Some(Some("new-owner".into())));
}

async fn apply_afo(
    lc: &SlotLifecycle,
    rt: Option<&dyn SlotPatchRuntime>,
    id: &str,
    cur: &Value,
    a: &Afo,
    b: &Map<String, Value>,
) -> Result<(), Response> {
    let nf = || {
        fail(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }),
        )
    };
    if let Some(note) = &a.note {
        let note = note.clone();
        lc.deps
            .store
            .patch(id, move |r| {
                r.set("note", note);
                Patch::Mutated
            })
            .ok()
            .flatten()
            .ok_or_else(nf)?;
    }
    if let Some(owner) = &a.owner {
        let prev = super::js::or(&[cur.get("origin")])
            .filter(|v| truthy(Some(v)))
            .and_then(Value::as_str)
            .unwrap_or("platform")
            .to_owned();
        let origin = match owner {
            None => "platform".to_owned(),
            Some(_) if prev == "user_created" => prev,
            Some(_) => "admin_assigned".to_owned(),
        };
        let owner = owner.clone();
        lc.deps
            .store
            .patch(id, move |r| {
                r.set(
                    "owner_user_id",
                    owner.map(JsValue::from).unwrap_or(JsValue::Null),
                );
                r.set("origin", origin);
                Patch::Mutated
            })
            .ok()
            .flatten()
            .ok_or_else(nf)?;
    }
    if let Some(p) = &a.proxy {
        let same =
            p.is_some() && path_v(cur, &["proxy", "id"]).and_then(Value::as_str) == p.as_deref();
        if !same {
            if let Some(r) = rt {
                if let Err(e) = r.rebind_exit(id, p.as_deref(), false).await {
                    return Err(fail(
                        StatusCode::BAD_REQUEST,
                        json!({ "ok": false, "error": { "code": e, "message": e } }),
                    ));
                }
            }
        }
    }
    if let Some(on) = a.schedulable {
        let reason = if on {
            None
        } else {
            Some(
                super::js::or(&[b.get("reason")])
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string_or_empty(Some(v)))
                    .unwrap_or_else(|| "disabled".into()),
            )
        };
        let now = lc.deps.clock.now_ms();
        lc.deps
            .store
            .patch(id, move |r| {
                vm2_slot::schedule_state::migrate_schedule_record(r);
                vm2_slot::schedule_state::apply_schedule_off(r, !on, reason.as_deref(), now, true);
                Patch::Mutated
            })
            .ok();
    }
    if a.supplier {
        if let Some(r) = rt {
            let owner = a
                .owner
                .clone()
                .flatten()
                .or_else(|| super::summary::normalize_owner(cur.get("owner_user_id")));
            r.apply_supplier(id, &Value::Object(b.clone()), owner.as_deref());
        }
    }
    let _ = at;
    Ok(())
}

pub fn inherit_tier_limits(routing: &Value, vm: &Value) -> (f64, f64) {
    resolve_inherit(routing, vm)
}

#[cfg(test)]
mod codex_patch_e2e_tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::handlers::slots::credw::refresh::admin_refresh_tests::{NoopRt, test_lifecycle_on};
    use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DiskSource {
        vms_dir: std::path::PathBuf,
        degraded: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Value>>>,
    }

    #[async_trait]
    impl SlotDataSource for DiskSource {
        async fn records(&self) -> Vec<Value> {
            vm2_slot::vm_file::scan_vm_records(self.vms_dir.to_str().unwrap())
                .0
                .into_iter()
                .map(|(_, o)| obj_value(&o))
                .collect()
        }
        async fn inputs(&self, _: &[Value], _: bool) -> ListInputs {
            ListInputs {
                openai_degradation: self.degraded.lock().unwrap().clone(),
                ..ListInputs::default()
            }
        }
    }

    #[derive(Default)]
    struct StubPatchRt {
        changed: AtomicUsize,
    }

    #[async_trait]
    impl SlotPatchRuntime for StubPatchRt {
        fn routing(&self) -> Value {
            json!({})
        }
        fn account_limits_changed(&self, _: &Value) {}
        fn resolve_model(&self, m: &str) -> Option<String> {
            Some(m.to_owned())
        }
        async fn sync_auth_scheme(&self, _: &Value, _: &str) -> Result<(), String> {
            Ok(())
        }
        async fn project_kernel_config(&self, _: &Value) -> bool {
            false
        }
        async fn push_live_timezone(&self, _: &Value) {}
        async fn timezone_from_exit(&self, _: &str, _: bool) -> Result<(String, bool), String> {
            Err("none".into())
        }
        async fn raise_memory(&self, _: &Value, _: &Value) -> Value {
            json!({"ok": false})
        }
        fn proxy_row(&self, _: &str) -> Option<Value> {
            None
        }
        async fn rebind_exit(&self, _: &str, _: Option<&str>, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn user_exists(&self, _: &str) -> bool {
            true
        }
        fn afo_config(&self) -> Value {
            json!({})
        }
        fn apply_supplier(&self, _: &str, _: &Value, _: Option<&str>) {}
        fn scheduler_changed(&self) {
            self.changed.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn read_resp(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn codex_patch_saves_pinned_priority_during_normal_and_degraded_and_rejects_invalid() {
        let root = std::env::temp_dir().join(vm2_slot::lifecycle::power::uuid_v4());
        let vms_dir = root.join("vms");
        std::fs::create_dir_all(&vms_dir).unwrap();
        std::fs::write(
            vms_dir.join("vm-c1.json"),
            r#"{"id":"vm-c1","platform":"openai","family":"codex","status":"running","codex":{},"policy":{"priority":8}}"#,
        )
        .unwrap();
        let degraded = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let lc = test_lifecycle_on(&root, Arc::new(NoopRt::default()));
        let patch_rt = Arc::new(StubPatchRt::default());
        let slots = Arc::new(
            SlotsService::new(
                Arc::new(DiskSource {
                    vms_dir: vms_dir.clone(),
                    degraded: degraded.clone(),
                }),
                Arc::new(|| 1_800_000_000_000),
            )
            .with_lifecycle(lc.clone())
            .with_patch_runtime(patch_rt.clone()),
        );
        let state = crate::state::PanelStateBuilder::new(
            crate::config::PanelConfig::from_env(crate::config::Env::from_pairs([(
                "VM2API_ADMIN_USER",
                "admin",
            )])),
            Arc::new(crate::store::MemorySettings::new()),
            Arc::new(crate::store::MemoryUsers::new()),
            Arc::new(crate::store::MemorySessions::new()),
        )
        .slots(slots.clone())
        .build();
        let meta = RequestMeta {
            method: "PATCH".into(),
            raw_url: "/api/panel/vms/vm-c1".into(),
            path: "/api/panel/vms/vm-c1".into(),
            search: String::new(),
            headers: crate::node_headers::NodeHeaders::default(),
            remote_addr: None,
            encrypted: true,
        };
        let auth = AuthContext::master();

        let (st, body) = read_resp(
            run_patch(
                &state,
                &slots,
                &lc,
                Some(patch_rt.as_ref()),
                "vm-c1",
                json!({"schedule_level": 10}),
                PanelRole::Admin,
                &meta,
                &auth,
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["data"]["vm"]["schedule_level"], 10);
        assert_eq!(body["data"]["vm"]["schedule_level_mode"], "manual");
        assert_eq!(body["data"]["vm"]["schedule_level_manual"], 10);
        assert_eq!(patch_rt.changed.load(Ordering::SeqCst), 1);
        let stored = obj_value(&lc.deps.store.read("vm-c1").unwrap().unwrap());
        assert_eq!(stored["policy"]["priority"], 10);
        assert_eq!(stored["policy"]["priorityPinned"], true);

        degraded.lock().unwrap().insert(
            "vm-c1".into(),
            json!({"status":"degraded","restricted":false}),
        );
        let (st_deg, body_deg) = read_resp(
            run_patch(
                &state,
                &slots,
                &lc,
                Some(patch_rt.as_ref()),
                "vm-c1",
                json!({"schedule_level": 9}),
                PanelRole::Admin,
                &meta,
                &auth,
            )
            .await,
        )
        .await;
        assert_eq!(st_deg, StatusCode::OK);
        assert_eq!(body_deg["data"]["vm"]["schedule_level"], 1);
        assert_eq!(body_deg["data"]["vm"]["schedule_level_mode"], "fixed");
        assert_eq!(body_deg["data"]["vm"]["schedule_level_manual"], 9);
        assert_eq!(patch_rt.changed.load(Ordering::SeqCst), 2);

        for invalid in [json!(0), json!(11), json!(5.5)] {
            let (st_bad, _) = read_resp(
                run_patch(
                    &state,
                    &slots,
                    &lc,
                    Some(patch_rt.as_ref()),
                    "vm-c1",
                    json!({"schedule_level": invalid}),
                    PanelRole::Admin,
                    &meta,
                    &auth,
                )
                .await,
            )
            .await;
            assert_eq!(st_bad, StatusCode::BAD_REQUEST);
        }
        let still_stored = obj_value(&lc.deps.store.read("vm-c1").unwrap().unwrap());
        assert_eq!(still_stored["policy"]["priority"], 9);
        assert_eq!(still_stored["policy"]["priorityPinned"], true);

        degraded.lock().unwrap().clear();
        let (st_auto, body_auto) = read_resp(
            run_patch(
                &state,
                &slots,
                &lc,
                Some(patch_rt.as_ref()),
                "vm-c1",
                json!({"schedule_level": "auto"}),
                PanelRole::Admin,
                &meta,
                &auth,
            )
            .await,
        )
        .await;
        assert_eq!(st_auto, StatusCode::OK);
        assert_eq!(body_auto["data"]["vm"]["schedule_level_mode"], "auto");
        assert!(body_auto["data"]["vm"]["schedule_level_manual"].is_null());
        let cleared = obj_value(&lc.deps.store.read("vm-c1").unwrap().unwrap());
        assert!(cleared["policy"].get("priority").is_none());
        assert!(cleared["policy"].get("priorityPinned").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
