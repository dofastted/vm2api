//! 风控审计 group: refusal fingerprints, device / session bans, policy cooldowns (the routes Sub2's
//! lift / mirror calls), JEV config + usage + per-key health.
//!
//! Ports `src/lib/admin/panel-routes.mjs:11219-11426` (+ `refusalGuardSnapshot` :1785,
//! `jevScopeInventory` :1816, `jevInterceptSnapshot` :1850) and
//! `db/repos/refusal-evidence-logs-repo.mjs:392` (`pruneOrphanedRefusalEvidence`, PG statement).
//! Writes go through the process-wide `RiskWriter`, so the request path's `RiskIndex` sees a
//! lift at once (Node: `invalidateRiskBanCache` after the write).

use super::RequestMeta;
use crate::auth::AuthContext;
use crate::body::read_json_body_or_empty;
use crate::p5::{P5Deps, from_js, to_js, unavailable};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_review::jev::config::{
    JEV_SETTING, JevConfig, PatchOutcome, apply_jev_patch, decision_url, public_jev_config,
    read_jev_config,
};
use vm2_review::jev::health::{JudgeTarget, TargetSnapshot, TargetState};
use vm2_risk::policy as rp;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/refusal-guards", get(guards_get)),
        (Method::Put, "/api/panel/refusal-guards", put(guards_put)),
        (
            Method::Delete,
            "/api/panel/refusal-guards",
            delete(guards_clear),
        ),
        (
            Method::Delete,
            "/api/panel/refusal-guards/:id",
            delete(guard_remove),
        ),
        (
            Method::Delete,
            "/api/panel/refusal-session-blocks",
            delete(session_blocks_delete),
        ),
        (
            Method::Delete,
            "/api/panel/refusal-device-blocks",
            delete(device_blocks_delete),
        ),
        (
            Method::Get,
            "/api/panel/policy-devices/:id",
            get(policy_device_get),
        ),
        (
            Method::Delete,
            "/api/panel/policy-device-cooldowns",
            delete(policy_cooldown_delete),
        ),
        (Method::Get, "/api/panel/jev-usage", get(jev_usage)),
        (Method::Get, "/api/panel/jev-intercept", get(jev_get)),
        (Method::Put, "/api/panel/jev-intercept", put(jev_put)),
        (
            Method::Post,
            "/api/panel/jev-intercept/models",
            post(jev_models),
        ),
        (
            Method::Get,
            "/api/panel/jev-intercept/health",
            get(jev_health),
        ),
        (Method::Get, "/api/panel/distill", get(distill_get)),
        (
            Method::Get,
            "/api/panel/protocol-entry",
            get(protocol_entry),
        ),
        (
            Method::Get,
            "/api/panel/protocol-entry/events",
            get(protocol_entry_events),
        ),
        (Method::Get, "/api/panel/evidence", get(evidence_list)),
        (Method::Get, "/api/panel/evidence/:id", get(evidence_read)),
        (
            Method::Post,
            "/api/panel/evidence/:id/pin",
            post(evidence_pin),
        ),
        (
            Method::Post,
            "/api/panel/evidence/unpin",
            post(evidence_unpin),
        ),
        (Method::Put, "/api/panel/distill", put(distill_put)),
    ]
}

pub(crate) fn deps(state: &PanelState) -> Option<Arc<P5Deps>> {
    state.p5.clone()
}

pub(crate) fn store_failed(e: &impl std::fmt::Display) -> Response {
    tracing::warn!(error = %e, "panel risk route store failure");
    crate::response::internal_error()
}

fn err(status: StatusCode, kind: Option<&str>, code: &str, message: &str) -> Response {
    let mut e = Map::new();
    if let Some(k) = kind {
        e.insert("type".into(), json!(k));
    }
    e.insert("code".into(), json!(code));
    e.insert("message".into(), json!(message));
    json(status, &json!({ "ok": false, "error": e }))
}

/// `String(body?.[key] || '').trim()`.
pub(crate) fn body_text(body: &Value, key: &str) -> String {
    let s = crate::jscompat_local::body_field(body, &[key]);
    crate::jscompat_local::js_trim(&s).to_owned()
}

/// `Number(v)` of a JSON value.
pub(crate) fn js_to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => crate::config::js_number(s),
        Some(a @ Value::Array(_)) => {
            crate::config::js_number(&crate::jscompat_local::js_string(Some(a)))
        }
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `body?.confirm === true`.
fn confirmed(body: &Value) -> bool {
    matches!(body.get("confirm"), Some(Value::Bool(true)))
}

// ------------------------------------------------------------------------------ snapshot

/// The six refusal settings `refusalGuardPolicy(read)` reads.
async fn policy_settings(d: &P5Deps) -> vm2_store::Result<Vec<(&'static str, Option<Value>)>> {
    let repo = d.store.settings();
    let mut out = Vec::new();
    for k in [
        rp::REFUSAL_GUARD_SETTING,
        rp::REFUSAL_SIMILARITY_SETTING,
        rp::REFUSAL_SIMILARITY_VALUE_SETTING,
        rp::REFUSAL_DEVICE_BLOCK_SETTING,
        rp::RISK_AUDIT_SETTING,
        rp::REFUSAL_SESSION_BLOCK_SETTING,
    ] {
        out.push((k, repo.get(k).await?));
    }
    Ok(out)
}

const REFUSAL_UPSTREAM_400_BLOCK_SETTING: &str = "refusal_upstream_400_block_enabled";

/// `refusalGuardPolicy(read)` as the Node object.
pub async fn refusal_policy_value(d: &P5Deps) -> vm2_store::Result<Value> {
    let stored = policy_settings(d).await?;
    let read = |key: &str| -> Option<vm2_jscompat::json::Value> {
        stored
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.as_ref().map(to_js))
    };
    let pol = rp::refusal_guard_policy(d.refusal_env_flag.as_deref(), &read);
    let mut val = from_js(&pol.to_value());
    let upstream_400_block = match d
        .store
        .settings()
        .get(REFUSAL_UPSTREAM_400_BLOCK_SETTING)
        .await?
    {
        Some(Value::Bool(b)) => b,
        Some(Value::String(s)) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "off" | "no"
        ),
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0),
        _ => true,
    };
    if let Some(o) = val.as_object_mut() {
        o.insert(
            "upstream_400_block_enabled".into(),
            json!(upstream_400_block),
        );
    }
    Ok(val)
}

/// `refusalGuardSnapshot()` (panel-routes.mjs:1785-1810).
pub async fn refusal_guard_snapshot(d: &P5Deps) -> vm2_store::Result<Value> {
    let s = &d.store;
    let mut out = match refusal_policy_value(d).await? {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let guards = s.refusal_guards();
    let devices = s.refusal_device_blocks();
    let sessions = s.refusal_session_blocks();
    out.insert("count".into(), json!(guards.count().await?));
    out.insert(
        "items".into(),
        serde_json::to_value(guards.list(None).await?).unwrap_or(Value::Null),
    );
    out.insert("device_count".into(), json!(devices.count().await?));
    out.insert(
        "devices".into(),
        serde_json::to_value(devices.list_all(None).await?).unwrap_or(Value::Null),
    );
    let cooldowns: Vec<Value> = s
        .policy_device_cooldowns()
        .list_active(None)
        .await?
        .into_iter()
        .map(|rec| {
            let reason = rec
                .last_reason
                .clone()
                .filter(|r| !r.is_empty())
                .or_else(|| rec.last_category.clone().filter(|r| !r.is_empty()));
            json!({
                "device_id": rec.device_id,
                "expires_at": rec.cooldown_expires_at,
                "last_seen_at": rec.last_seen_at,
                "hit_count": rec.hit_count,
                "strike_count": rec.strike_count,
                "reason": reason,
            })
        })
        .collect();
    out.insert("cooldowns".into(), Value::Array(cooldowns));
    out.insert("session_count".into(), json!(sessions.count().await?));
    out.insert(
        "sessions".into(),
        serde_json::to_value(sessions.list(None).await?).unwrap_or(Value::Null),
    );
    Ok(Value::Object(out))
}

/// `pruneOrphanedRefusalEvidence(db)`: drop evidence snapshots no ban / fingerprint points at,
/// keeping the ones an account event still pins (refusal-evidence-logs-repo.mjs:178-197).
pub async fn prune_orphaned_refusal_evidence(d: &P5Deps) -> vm2_store::Result<u64> {
    const SQL: &str = "DELETE FROM refusal_evidence_logs
WHERE request_id NOT IN (
  SELECT source_request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
)
AND request_id NOT IN (
  SELECT request_id FROM evidence_files
    WHERE pinned_until IS NOT NULL
      AND pinned_until > $1
      AND request_id IS NOT NULL
      AND request_id <> ''
)";
    let now = d.store.now_iso();
    let c = d.store.db().write().await?;
    match c.execute(SQL, &[&now]).await {
        Ok(n) => Ok(n),
        // `isMissingTableError` -> 0 (partial schemas).
        Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE) => Ok(0),
        Err(e) => Err(e.into()),
    }
}

async fn snapshot_reply(d: &P5Deps) -> Response {
    match refusal_guard_snapshot(d).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => store_failed(&e),
    }
}

async fn prune_then_snapshot(d: &P5Deps) -> Response {
    if let Err(e) = prune_orphaned_refusal_evidence(d).await {
        return store_failed(&e);
    }
    snapshot_reply(d).await
}

// ------------------------------------------------------------------------------ handlers

/// `GET /api/panel/refusal-guards`.
async fn guards_get(State(state): State<PanelState>) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    snapshot_reply(&d).await
}

/// `PUT /api/panel/refusal-guards` (`applyRefusalGuardPatch`, refusal-guard.mjs:1192).
async fn guards_put(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8 * 1024).await;
    let body = if crate::jscompat_local::truthy(Some(&body)) {
        body
    } else {
        json!({})
    };
    let upstream_400_patch = match body.get("upstream_400_block_enabled") {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err("upstream_400_block_enabled 必须是布尔值"),
    };
    if let Err(msg) = upstream_400_patch {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_refusal_guard",
            msg,
        );
    }
    match rp::apply_refusal_guard_patch(&to_js(&body)) {
        Err(problems) => err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_refusal_guard",
            &problems.join("；"),
        ),
        Ok(writes) => {
            let repo = d.store.settings();
            for (key, v) in writes {
                if let Err(e) = repo.set(key, &from_js(&v)).await {
                    return store_failed(&e);
                }
            }
            if let Ok(Some(enabled)) = upstream_400_patch {
                if let Err(e) = repo
                    .set(REFUSAL_UPSTREAM_400_BLOCK_SETTING, &json!(enabled))
                    .await
                {
                    return store_failed(&e);
                }
            }
            snapshot_reply(&d).await
        }
    }
}

/// `DELETE /api/panel/refusal-guards/:fingerprint` (64 hex, any case).
async fn guard_remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let fp = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
        // Node's regex does not match: the request falls through to the panel 404.
        return crate::response::panel_route_not_found();
    }
    match d.risk.guard_remove(&fp).await {
        Ok(true) => prune_then_snapshot(&d).await,
        Ok(false) => err(
            StatusCode::NOT_FOUND,
            Some("not_found_error"),
            "refusal_guard_not_found",
            "指纹不存在",
        ),
        Err(e) => store_failed(&e),
    }
}

/// `DELETE /api/panel/refusal-guards` `{ confirm: true }`.
async fn guards_clear(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8 * 1024).await;
    if !confirmed(&body) {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "confirm_required",
            "清空拒答缓存须 confirm: true",
        );
    }
    if let Err(e) = d.risk.guard_clear().await {
        return store_failed(&e);
    }
    prune_then_snapshot(&d).await
}

/// `DELETE /api/panel/refusal-session-blocks` `{ session_id }` or `{ confirm: true }`.
async fn session_blocks_delete(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8 * 1024).await;
    let session_id = body_text(&body, "session_id");
    if !session_id.is_empty() {
        return match d.risk.session_remove(&session_id).await {
            Ok(true) => prune_then_snapshot(&d).await,
            Ok(false) => err(
                StatusCode::NOT_FOUND,
                Some("not_found_error"),
                "refusal_session_not_found",
                "会话不存在",
            ),
            Err(e) => store_failed(&e),
        };
    }
    if !confirmed(&body) {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "confirm_required",
            "清空会话封锁须 confirm: true，或传 session_id",
        );
    }
    if let Err(e) = d.risk.session_clear().await {
        return store_failed(&e);
    }
    prune_then_snapshot(&d).await
}

/// `DELETE /api/panel/refusal-device-blocks` `{ device_id }` or `{ confirm: true }`. Lifting a
/// session-subject ban also lifts its session block.
async fn device_blocks_delete(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8 * 1024).await;
    let device_id = body_text(&body, "device_id");
    if !device_id.is_empty() {
        let existing = match d.store.refusal_device_blocks().get_raw(&device_id).await {
            Ok(v) => v,
            Err(e) => return store_failed(&e),
        };
        match d.risk.device_remove(&device_id).await {
            Ok(true) => {}
            Ok(false) => {
                return err(
                    StatusCode::NOT_FOUND,
                    Some("not_found_error"),
                    "refusal_device_not_found",
                    "device 不存在",
                );
            }
            Err(e) => return store_failed(&e),
        }
        if let Some(rec) = existing {
            if rec.subject_kind == "session" {
                if let Some(sid) = rec.session_id.as_deref().filter(|s| !s.is_empty()) {
                    if let Err(e) = d.risk.session_remove(sid).await {
                        return store_failed(&e);
                    }
                }
            }
        }
        return prune_then_snapshot(&d).await;
    }
    if !confirmed(&body) {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "confirm_required",
            "清空 device 封禁须 confirm: true，或传 device_id",
        );
    }
    if let Err(e) = d.risk.device_clear().await {
        return store_failed(&e);
    }
    if let Err(e) = d.risk.session_clear().await {
        return store_failed(&e);
    }
    prune_then_snapshot(&d).await
}

/// `GET /api/panel/policy-devices/:id`: one device's live punishment, for a gateway (Sub2)
/// that mirrors it onto its users.
async fn policy_device_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let raw = meta
        .path
        .strip_prefix("/api/panel/policy-devices/")
        .unwrap_or("");
    let device_id = crate::jscompat_local::decode_uri_component(raw)
        .map(|s| crate::jscompat_local::js_trim(&s).to_owned())
        .unwrap_or_default();
    if device_id.is_empty() || device_id.encode_utf16().count() > 200 {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_device_id",
            "device_id 无效",
        );
    }
    let ban = match d.store.refusal_device_blocks().get(&device_id).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let cooldown = match d.store.policy_device_cooldowns().get(&device_id).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let ban = ban.map(|b| {
        json!({
            "first_seen_at": b.first_seen_at,
            "source_request_id": b.source_request_id.filter(|s| !s.is_empty()),
            "reason": b.reason.filter(|s| !s.is_empty()),
        })
    });
    let cooldown = cooldown
        .map(|c| json!({ "expires_at": c.cooldown_expires_at, "strike_count": c.strike_count }));
    json(
        StatusCode::OK,
        &ok(json!({ "device_id": device_id, "ban": ban, "cooldown": cooldown })),
    )
}

/// `DELETE /api/panel/policy-device-cooldowns` `{ device_id }` (Sub2's lift deletes the vm2
/// cooldown through this).
async fn policy_cooldown_delete(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8 * 1024).await;
    let device_id = body_text(&body, "device_id");
    if device_id.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "device_id_required",
            "须传 device_id",
        );
    }
    let active = match d.store.policy_device_cooldowns().get(&device_id).await {
        Ok(v) => v.is_some(),
        Err(e) => return store_failed(&e),
    };
    let removed = if active {
        match d.risk.cooldown_remove(&device_id).await {
            Ok(v) => v,
            Err(e) => return store_failed(&e),
        }
    } else {
        false
    };
    if !removed {
        return err(
            StatusCode::NOT_FOUND,
            Some("not_found_error"),
            "policy_cooldown_not_found",
            "该设备没有生效中的冷却",
        );
    }
    json(
        StatusCode::OK,
        &ok(json!({ "device_id": device_id, "cooldown": null })),
    )
}

// ------------------------------------------------------------------------------ JEV

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfiguredJevKey {
    number: usize,
    masked_key: String,
    key_fingerprint: String,
    retired: bool,
    paused_reason: Option<&'static str>,
    seconds_left: Option<i64>,
}

fn jev_endpoint_base(raw: &str) -> String {
    raw.trim().trim_end_matches('/').chars().take(300).collect()
}

/// `splitKeyLine(line)` (`jev-intercept.mjs:2894`): `https://host/... <key>` binds that host,
/// a lone URL is keyless, and a bare token uses the configured base URL.
fn split_jev_key_line(line: &str) -> (String, String) {
    let text = line.trim();
    if let Some((first, rest)) = text.split_once(char::is_whitespace) {
        let key = rest.trim();
        if (first.starts_with("http://") || first.starts_with("https://"))
            && !key.is_empty()
            && !key.contains(char::is_whitespace)
        {
            return (first.to_owned(), key.to_owned());
        }
    }
    if (text.starts_with("http://") || text.starts_with("https://"))
        && !text.contains(char::is_whitespace)
    {
        return (text.to_owned(), String::new());
    }
    (String::new(), text.to_owned())
}

/// `maskKey(apiKey)` (`jev-intercept.mjs:2881`): expose at most the first/last 4 characters.
fn mask_jev_key(api_key: &str) -> String {
    let chars: Vec<char> = api_key.chars().collect();
    if chars.len() >= 12 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}********{tail}")
    } else {
        "********".to_owned()
    }
}

/// `publicJevKeys(config)` (`jev-intercept.mjs:2934-2973`) paired with live `JudgeHealth` state.
fn configured_jev_keys(cfg: &JevConfig, health: &[TargetSnapshot]) -> Vec<ConfiguredJevKey> {
    let primary_base = String::from_utf16_lossy(&cfg.base_url);
    let mut groups: Vec<Vec<ConfiguredJevKey>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    let touch = |base: &str,
                 groups: &mut Vec<Vec<ConfiguredJevKey>>,
                 index: &mut HashMap<String, usize>|
     -> Option<(usize, String)> {
        let shown = jev_endpoint_base(base);
        let u16_shown: Vec<u16> = shown.encode_utf16().collect();
        let decision = String::from_utf16_lossy(&decision_url(&u16_shown));
        if decision.is_empty() {
            return None;
        }
        let idx = if let Some(&existing) = index.get(&decision) {
            existing
        } else {
            let next = groups.len();
            groups.push(Vec::new());
            index.insert(decision.clone(), next);
            next
        };
        Some((idx, decision))
    };

    let _ = touch(&primary_base, &mut groups, &mut index);
    let mut number = 0usize;
    for raw_line in &cfg.api_keys {
        let line = String::from_utf16_lossy(raw_line);
        let (bound_base, api_key) = split_jev_key_line(&line);
        let source_base = if bound_base.is_empty() {
            primary_base.as_str()
        } else {
            bound_base.as_str()
        };
        let Some((group_idx, decision)) = touch(source_base, &mut groups, &mut index) else {
            continue;
        };
        if api_key.is_empty() {
            continue;
        }
        number += 1;
        let target = JudgeTarget {
            url: decision,
            api_key: api_key.clone(),
        };
        let fp = target.fingerprint();
        let label = target.label();
        let snap = health
            .iter()
            .find(|s| s.fingerprint == fp && s.label == label)
            .or_else(|| health.iter().find(|s| s.fingerprint == fp));
        let retired = snap.is_some_and(|s| s.state == TargetState::Retired);
        let paused_reason = if retired {
            Some(match snap.and_then(|s| s.retired_reason) {
                Some(429) => "rate_limited",
                Some(529) => "overloaded",
                _ => "auth",
            })
        } else {
            None
        };
        groups[group_idx].push(ConfiguredJevKey {
            number,
            masked_key: mask_jev_key(&api_key),
            key_fingerprint: fp,
            retired,
            paused_reason,
            seconds_left: None,
        });
    }
    groups.into_iter().flatten().collect()
}

/// `latestKeyStatus(last, key)` (`jev-usage-repo.mjs:110-119`).
fn latest_jev_key_status(
    last: Option<&vm2_store::repos::jev_usage::JevKeyLatest>,
    paused_reason: Option<&str>,
    retired: bool,
) -> &'static str {
    if paused_reason == Some("auth") {
        return "paused";
    }
    if paused_reason.is_some() {
        return "cooling";
    }
    if let Some(last) = last {
        if last.http_status == Some(402) {
            return "insufficient_balance";
        }
        if last.outcome == "success" {
            return "normal";
        }
        if matches!(last.http_status, Some(401 | 403)) {
            return "auth_error";
        }
        if last.http_status == Some(429) {
            return "rate_limited";
        }
        return "request_error";
    }
    if retired { "paused" } else { "unrequested" }
}

fn merge_jev_key_usage(
    configured: &[ConfiguredJevKey],
    stats: &vm2_store::repos::jev_usage::JevKeyUsageStats,
) -> Vec<Value> {
    configured
        .iter()
        .map(|k| {
            let t = stats.totals.get(&k.key_fingerprint);
            let last = stats.latest.get(&k.key_fingerprint);
            let status = latest_jev_key_status(last, k.paused_reason, k.retired);
            json!({
                "number": k.number,
                "masked_key": k.masked_key,
                "key_fingerprint": k.key_fingerprint,
                "retired": k.retired,
                "paused_reason": k.paused_reason,
                "seconds_left": k.seconds_left,
                "requests": t.map_or(0, |v| v.requests),
                "successful": t.map_or(0, |v| v.successful),
                "estimated_cost_nano_usd": t.map_or(0, |v| v.estimated_cost_nano_usd),
                "unknown_cost_requests": t.map_or(0, |v| v.unknown_cost_requests),
                "status": status,
                "last_request_at": last.map(|v| v.created_at.as_str()),
                "last_http_status": last.and_then(|v| v.http_status),
            })
        })
        .collect()
}

/// `GET /api/panel/jev-usage` (admin only).
async fn jev_usage(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    if auth.identity().role != crate::acl::PanelRole::Admin {
        return json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": "仅管理员可查看审核用量" } }),
        );
    }
    // `Object.fromEntries(url.searchParams)`: the last value of a repeated key wins.
    let last = |k: &str| -> Option<String> {
        url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
            .filter(|(key, _)| key == k)
            .last()
            .map(|(_, v)| v.into_owned())
    };
    // `Math.min(100, Math.max(1, Math.trunc(Number(limit) || 50)))`.
    let limit = {
        let n = last("limit")
            .map(|s| crate::config::js_number(&s))
            .unwrap_or(50.0);
        let n = if n.is_nan() || n == 0.0 { 50.0 } else { n };
        n.trunc().clamp(1.0, 100.0) as i64
    };
    let lq = vm2_store::repos::jev_usage::JevListQuery {
        limit: Some(limit),
        cursor_created_at: last("cursor_created_at"),
        cursor_id: last("cursor_id"),
        key_fingerprint: last("key_fingerprint"),
    };
    let repo = d.store.jev_usage();
    let page = match repo.list(&lq).await {
        Ok(p) => p,
        Err(vm2_store::StoreError::Invalid(_)) => {
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "code": "invalid_jev_usage_query", "message": "用量查询参数不正确" } }),
            );
        }
        Err(e) => return store_failed(&e),
    };
    let overview = match repo.overview().await {
        Ok(o) => o,
        Err(e) => return store_failed(&e),
    };
    let stored = match stored_jev(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let normalized = read_jev_config(&d.jev_builtins, stored.as_ref());
    let cfg = JevConfig::from_normalized(&normalized);
    let health = d.jev.as_ref().map(|j| j.health()).unwrap_or_default();
    let configured = configured_jev_keys(&cfg, &health);
    let mut seen_fps = HashSet::new();
    let fps: Vec<String> = configured
        .iter()
        .map(|k| k.key_fingerprint.clone())
        .filter(|fp| !fp.is_empty() && seen_fps.insert(fp.clone()))
        .collect();
    let key_stats = match repo.key_usage_stats(&fps).await {
        Ok(s) => s,
        Err(e) => return store_failed(&e),
    };
    let keys = merge_jev_key_usage(&configured, &key_stats);
    let mut out = match serde_json::to_value(&overview) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    if let Ok(Value::Object(p)) = serde_json::to_value(&page) {
        out.extend(p);
    }
    out.insert("keys".into(), Value::Array(keys));
    let errors = d.jev.as_ref().map_or(0, |j| j.usage_storage_errors());
    out.insert("storage_errors_since_start".into(), json!(errors));
    json(StatusCode::OK, &ok(Value::Object(out)))
}

/// `jevScopeInventory(selectedKeys)` (panel-routes.mjs:1816-1843).
async fn jev_scope_inventory(d: &P5Deps, selected: &Value) -> Value {
    let vms: Vec<vm2_jscompat::json::Value> = d
        .scope_vms
        .vms_with_quota()
        .await
        .iter()
        .map(to_js)
        .collect();
    let selected: Vec<vm2_jscompat::json::Value> = match to_js(selected) {
        vm2_jscompat::json::Value::Array(a) => a,
        _ => Vec::new(),
    };
    let inv = vm2_review::jev::scope::build_scope_inventory(&vms, &selected);
    let mut out = match from_js(&inv) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    out.insert("account_type_options".into(), json!([]));
    out.insert("account_plan_type_options".into(), json!([]));
    Value::Object(out)
}

/// The stored `jev_intercept` setting (`None` = missing).
async fn stored_jev(d: &P5Deps) -> vm2_store::Result<Option<vm2_jscompat::json::Value>> {
    Ok(d.store
        .settings()
        .get(JEV_SETTING)
        .await?
        .map(|v| to_js(&v)))
}

/// `jevInterceptSnapshot()`.
pub async fn jev_intercept_snapshot(d: &P5Deps) -> vm2_store::Result<Value> {
    let stored = stored_jev(d).await?;
    let cfg = read_jev_config(&d.jev_builtins, stored.as_ref());
    let public = from_js(&public_jev_config(&d.jev_builtins, Some(&cfg)));
    let mut out = match public {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let selected = out
        .get("account_platform_plans")
        .cloned()
        .unwrap_or(Value::Null);
    out.insert(
        "account_scope".into(),
        jev_scope_inventory(d, &selected).await,
    );
    Ok(Value::Object(out))
}

/// `GET /api/panel/jev-intercept`.
async fn jev_get(State(state): State<PanelState>) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    match jev_intercept_snapshot(&d).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => store_failed(&e),
    }
}

/// `applyRefusalGuardPatch(settings, patch)` for the usage profile (P3-07): `Err` = the
/// problems (`{ ok: false, problems }`).
pub(crate) async fn apply_refusal_settings(d: &P5Deps, patch: &Value) -> Result<(), Vec<String>> {
    let writes = rp::apply_refusal_guard_patch(&to_js(patch))?;
    let repo = d.store.settings();
    for (key, v) in writes {
        repo.set(key, &from_js(&v))
            .await
            .map_err(|e| vec![e.to_string()])?;
    }
    Ok(())
}

/// `applyJevPatch(settings, patch)` for the usage profile (P3-07): store + reconfigure the
/// client like `PUT /jev-intercept`; `Err` = the problems.
pub(crate) async fn apply_jev_settings(d: &P5Deps, patch: &Value) -> Result<(), Vec<String>> {
    let stored = stored_jev(d).await.map_err(|e| vec![e.to_string()])?;
    match apply_jev_patch(&d.jev_builtins, stored.as_ref(), &to_js(patch)) {
        PatchOutcome::Invalid(problems) => Err(problems
            .iter()
            .map(|p| String::from_utf16_lossy(p))
            .collect()),
        PatchOutcome::Applied {
            stored,
            api_keys_changed,
            ..
        } => {
            d.store
                .settings()
                .set(JEV_SETTING, &from_js(&stored))
                .await
                .map_err(|e| vec![e.to_string()])?;
            if let Some(j) = &d.jev {
                j.configure(&JevConfig::from_normalized(&stored), api_keys_changed);
            }
            Ok(())
        }
    }
}

/// `PUT /api/panel/jev-intercept` (`applyJevPatch`, jev-intercept.mjs:1033).
async fn jev_put(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let body = if crate::jscompat_local::truthy(Some(&body)) {
        body
    } else {
        json!({})
    };
    let stored = match stored_jev(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    match apply_jev_patch(&d.jev_builtins, stored.as_ref(), &to_js(&body)) {
        PatchOutcome::Invalid(problems) => {
            let msg: Vec<String> = problems
                .iter()
                .map(|p| String::from_utf16_lossy(p))
                .collect();
            err(
                StatusCode::BAD_REQUEST,
                Some("invalid_request_error"),
                "invalid_jev_intercept",
                &msg.join("；"),
            )
        }
        PatchOutcome::Applied {
            stored,
            public,
            api_keys_changed,
        } => {
            if let Err(e) = d.store.settings().set(JEV_SETTING, &from_js(&stored)).await {
                return store_failed(&e);
            }
            if let Some(j) = &d.jev {
                j.configure(&JevConfig::from_normalized(&stored), api_keys_changed);
            }
            let mut out = match from_js(&public) {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            let selected = out
                .get("account_platform_plans")
                .cloned()
                .unwrap_or(Value::Null);
            out.insert(
                "account_scope".into(),
                jev_scope_inventory(&d, &selected).await,
            );
            json(StatusCode::OK, &ok(Value::Object(out)))
        }
    }
}

/// `POST /api/panel/jev-intercept/models`: list the judge's models with the typed or stored key.
async fn jev_models(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let current = match jev_intercept_snapshot(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let base_url = {
        let typed = body_text(&body, "base_url");
        if typed.is_empty() {
            body_text(&current, "base_url")
        } else {
            typed
        }
    };
    let typed_key = body_text(&body, "api_key");
    let api_key = if typed_key.is_empty() {
        let stored = match stored_jev(&d).await {
            Ok(v) => v,
            Err(e) => return store_failed(&e),
        };
        let cfg = JevConfig::from_raw(&d.jev_builtins, stored.as_ref());
        cfg.api_keys
            .first()
            .map(|k| String::from_utf16_lossy(k))
            .unwrap_or_default()
    } else {
        typed_key
    };
    // `Number(body?.timeout_ms) || current.timeout_ms`.
    let timeout = {
        let n = js_to_number(body.get("timeout_ms"));
        if n.is_nan() || n == 0.0 {
            current
                .get("timeout_ms")
                .and_then(Value::as_f64)
                .unwrap_or(4000.0)
        } else {
            n
        }
    };
    match d.jev_models.list_models(&base_url, &api_key, timeout).await {
        Ok((models, url)) => json(StatusCode::OK, &ok(json!({ "models": models, "url": url }))),
        Err((code, message)) => json(
            StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": { "type": "api_error", "code": code, "message": message } }),
        ),
    }
}

/// `GET /api/panel/jev-intercept/health`: per judge key health (user decision 12-10 ②). New in
/// Rust (no Node counterpart); never contains key material — label + fingerprint only.
async fn jev_health(State(state): State<PanelState>) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let keys: Vec<Value> = d
        .jev
        .as_ref()
        .map(|j| j.health())
        .unwrap_or_default()
        .into_iter()
        .map(|t| {
            let w = |s: &vm2_review::jev::health::WindowStats| {
                let total = s.success + s.failure;
                json!({
                    "success": s.success,
                    "failure": s.failure,
                    "success_rate": if total == 0 { Value::Null } else { json!(s.success as f64 / total as f64) },
                    "p50_ms": s.p50_ms,
                    "p90_ms": s.p90_ms,
                })
            };
            let iso = |ms: Option<i64>| ms.map(vm2_store::jscompat_local::iso_from_ms);
            json!({
                "label": t.label,
                "fingerprint": t.fingerprint,
                "state": t.state.as_str(),
                "retired_reason": t.retired_reason,
                "retired_at": iso(t.retired_at_ms),
                "last_success_at": iso(t.last_success_at_ms),
                "last_error_at": iso(t.last_error_at_ms),
                "last_error_class": t.last_error_class,
                "window_15m": w(&t.window_15m),
                "window_60m": w(&t.window_60m),
                "inflight": t.inflight,
            })
        })
        .collect();
    json(StatusCode::OK, &ok(json!({ "keys": keys })))
}

// ------------------------------------------------------------------------------ distill rules

fn distill_file(d: &P5Deps) -> std::path::PathBuf {
    let primary = d.config_root.join("config").join("distill-rules.json");
    if primary.exists() {
        return primary;
    }
    let legacy = d
        .config_root
        .join("src")
        .join("config")
        .join("distill-rules.json");
    if legacy.exists() {
        return legacy;
    }
    primary
}

/// distill-detect.mjs:428 `loadDistillRules(file)` (missing / unreadable → factory defaults).
fn load_distill(d: &P5Deps) -> vm2_review::distill::DistillRules {
    let factory = d
        .distill_factory
        .clone()
        .unwrap_or_else(vm2_review::distill::DistillRules::blank);
    let raw = std::fs::read_to_string(distill_file(d))
        .ok()
        .and_then(|t| vm2_jscompat::json::parse(&t).ok());
    match raw {
        Some(v) => vm2_review::distill::normalize_distill_rules(Some(&v), Some(&factory)),
        None => {
            vm2_review::distill::normalize_distill_rules(Some(&factory.to_value()), Some(&factory))
        }
    }
}

/// `GET /api/panel/distill` (`reloadDistill()`).
async fn distill_get(State(state): State<PanelState>) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    json(StatusCode::OK, &ok(from_js(&load_distill(&d).to_value())))
}

/// `new RegExp(source, 'i')` succeeds.
fn js_regex_ok(source: &str) -> bool {
    vm2_jscompat::regexp::Regex::new(source, "i").is_ok()
}

/// distill-detect.mjs:424 `validateDistillPatch(body)`.
fn validate_distill_patch(body: &Value) -> Vec<String> {
    use crate::routing::js::{
        is_nullish, to_js_string, to_js_string_or_empty, to_number, trim, utf16_len,
    };
    let g = |k: &str| body.get(k);
    let mut p = Vec::new();
    for k in ["enabled", "skip_official", "skip_zero"] {
        if !is_nullish(g(k)) && !g(k).is_some_and(Value::is_boolean) {
            p.push(format!("{k} 必须是布尔"));
        }
    }
    for k in ["hard_needles", "needles", "patterns", "fingerprints"] {
        if !is_nullish(g(k)) && !g(k).is_some_and(Value::is_array) {
            p.push(format!("{k} 必须是数组"));
        }
    }
    let arr = |k: &str| g(k).and_then(Value::as_array);
    if arr("hard_needles").is_some_and(|a| a.len() > 200) {
        p.push("hard_needles 最多 200 条".into());
    }
    if arr("needles").is_some_and(|a| a.len() > 200) {
        p.push("needles 最多 200 条".into());
    }
    if arr("patterns").is_some_and(|a| a.len() > 50) {
        p.push("patterns 最多 50 条".into());
    }
    if let Some(list) = arr("patterns") {
        for item in list {
            let src = trim(&to_js_string_or_empty(Some(item))).to_owned();
            if src.is_empty() {
                continue;
            }
            if utf16_len(&src) > 400 {
                p.push("单条 pattern 最长 400".into());
                break;
            }
            if !js_regex_ok(&src) {
                p.push(format!(
                    "无效正则: {}",
                    crate::routing::js::slice16(&src, 80)
                ));
                break;
            }
        }
    }
    if arr("fingerprints").is_some_and(|a| a.len() > 200) {
        p.push("fingerprints 最多 200 条".into());
    }
    let err = g("error");
    if !is_nullish(err) {
        match err {
            Some(Value::Object(e)) => {
                if !is_nullish(e.get("message")) && trim(&to_js_string(e.get("message"))).is_empty()
                {
                    p.push("error.message 不能为空".into());
                }
                if !is_nullish(e.get("status")) {
                    let s = to_number(e.get("status"));
                    if !s.is_finite() || !(400.0..=599.0).contains(&s) {
                        p.push("error.status 必须是 400–599".into());
                    }
                }
            }
            // `typeof err !== 'object'` (arrays are objects in JS).
            Some(Value::Array(_)) => {}
            _ => p.push("error 必须是对象".into()),
        }
    }
    let st = g("structure");
    if !is_nullish(st) {
        match st {
            Some(Value::Object(m)) => {
                if !is_nullish(m.get("min_max_tokens")) {
                    let n = to_number(m.get("min_max_tokens"));
                    if !n.is_finite() || n <= 0.0 {
                        p.push("min_max_tokens 必须是正数".into());
                    }
                }
                if !is_nullish(m.get("contest_pattern")) {
                    let src = trim(&to_js_string(m.get("contest_pattern"))).to_owned();
                    if utf16_len(&src) > 400 {
                        p.push("contest_pattern 最长 400".into());
                    } else if !src.is_empty() && !js_regex_ok(&src) {
                        p.push("contest_pattern 不是有效正则".into());
                    }
                }
            }
            Some(Value::Array(_)) => {}
            _ => p.push("structure 必须是对象".into()),
        }
    }
    p
}

/// `PUT /api/panel/distill` (`saveDistillRules(file, body)`, distill-detect.mjs:438).
async fn distill_put(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = match crate::body::read_json_body(body, 256 * 1024).await {
        Ok(v) => v,
        Err(e) => return axum::response::IntoResponse::into_response(e),
    };
    let problems = validate_distill_patch(&body);
    if !problems.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": {
                "type": "invalid_request_error", "code": "invalid_distill_rules",
                "message": problems.join("；"), "problems": problems,
            } }),
        );
    }
    match save_distill_rules(&d, &body) {
        Ok(next_v) => json(StatusCode::OK, &ok(next_v)),
        Err(()) => crate::response::internal_error(),
    }
}

/// distill-detect.mjs:438 `saveDistillRules(file, patch)`: merge onto the current rules (nested
/// `error` / `structure`, the legacy `needles` pruning of `hard_needles`), normalize, write
/// atomically; returns the normalized rules.
pub(crate) fn save_distill_rules(d: &P5Deps, body: &Value) -> Result<Value, ()> {
    use crate::routing::js::{lower, to_js_string_or_empty, trim};
    let cur = from_js(&load_distill(d).to_value());
    let src = body.as_object().cloned().unwrap_or_default();
    let mut merged = cur.as_object().cloned().unwrap_or_default();
    for (k, v) in src.iter() {
        merged.insert(k.clone(), v.clone());
    }
    for k in ["error", "structure"] {
        let mut m = cur
            .get(k)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(Value::Object(p)) = src.get(k) {
            for (kk, vv) in p {
                m.insert(kk.clone(), vv.clone());
            }
        }
        merged.insert(k.into(), Value::Object(m));
    }
    if !src.contains_key("hard_needles") {
        if let Some(Value::Array(needles)) = src.get("needles") {
            let submitted: Vec<String> = needles
                .iter()
                .map(|v| lower(trim(&to_js_string_or_empty(Some(v)))))
                .filter(|s| !s.is_empty())
                .collect();
            let kept: Vec<Value> = cur
                .get("hard_needles")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|v| {
                    submitted.contains(&lower(trim(&crate::routing::js::to_js_string(Some(v)))))
                })
                .collect();
            merged.insert("hard_needles".into(), Value::Array(kept));
        }
    }
    let factory = d
        .distill_factory
        .clone()
        .unwrap_or_else(vm2_review::distill::DistillRules::blank);
    let next = vm2_review::distill::normalize_distill_rules(
        Some(&to_js(&Value::Object(merged))),
        Some(&factory),
    );
    let next_v = from_js(&next.to_value());
    let text = crate::backup::json_pretty2(&next_v);
    if let Some(dir) = distill_file(d).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = vm2_core::routing::atomic_write(&distill_file(d), text.as_bytes(), 0o644) {
        tracing::warn!(error = %e, "distill rules write failed");
        return Err(());
    }
    Ok(next_v)
}

// ------------------------------------------------------------------------------ evidence

/// The admin-only gate + store lookup every evidence route starts with (panel-routes.mjs:4660).
fn evidence_gate(
    state: &PanelState,
    auth: &AuthContext,
) -> Result<(Arc<P5Deps>, Arc<crate::p5::EvidenceStore>, String), Box<Response>> {
    let Some(d) = deps(state) else {
        return Err(Box::new(unavailable()));
    };
    if auth.identity().role != crate::acl::PanelRole::Admin {
        return Err(Box::new(json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": "admin only" } }),
        )));
    }
    let Some(store) = d.evidence.clone() else {
        return Err(Box::new(json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "evidence_disabled", "message": "evidence store unavailable" } }),
        )));
    };
    let actor = auth
        .user
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "admin".into());
    let actor = if auth.is_master_kind() {
        "admin".to_owned()
    } else {
        actor
    };
    Ok((d, store, actor))
}

/// `GET /api/panel/evidence`.
async fn evidence_list(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (d, store, _) = match evidence_gate(&state, &auth) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let q = crate::usage::Query::from_meta(&meta);
    let pinned = match q.get("pinned") {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    };
    let limit = crate::config::js_number(q.get("limit").filter(|s| !s.is_empty()).unwrap_or("50"));
    let f = vm2_store::repos::evidence_files::EvidenceFilter {
        account_id: q.non_empty("account_id").map(str::to_owned),
        vm_id: q.non_empty("vm_id").map(str::to_owned),
        kind: q.non_empty("kind").map(str::to_owned),
        pinned,
        limit: Some(limit),
        now_iso: Some(d.store.now_iso()),
    };
    match d.store.evidence_files().list(&f).await {
        Ok(items) => json(
            StatusCode::OK,
            &ok(json!({ "items": items, "stats": (store.stats)(), "config": store.config })),
        ),
        Err(e) => store_failed(&e),
    }
}

fn evidence_id_of(meta: &RequestMeta, strip_suffix: &str) -> Option<String> {
    let rest = meta.path.strip_prefix("/api/panel/evidence/")?;
    let raw = rest.strip_suffix(strip_suffix).unwrap_or(rest);
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    crate::jscompat_local::decode_uri_component(raw)
}

/// `POST /api/panel/evidence/:id/pin` `{ days? }`.
async fn evidence_pin(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (d, store, actor) = match evidence_gate(&state, &auth) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let body = match crate::body::read_json_body(body, 16 * 1024).await {
        Ok(v) => v,
        Err(e) => {
            let msg = e.body["error"]["message"]
                .as_str()
                .unwrap_or("invalid JSON body")
                .to_owned();
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "code": "invalid_request", "message": msg } }),
            );
        }
    };
    let Some(id) = evidence_id_of(&meta, "/pin") else {
        return crate::response::internal_error();
    };
    let cfg_days = store.config["pin_days"].as_f64().unwrap_or(60.0);
    let raw_days = body.get("days").filter(|v| !v.is_null());
    let n = match raw_days {
        Some(v) => js_to_number(Some(v)),
        None => cfg_days,
    };
    let days = if n.is_finite() {
        n.trunc().clamp(30.0, 90.0)
    } else {
        cfg_days
    };
    let now = d.store.now_ms();
    let until = vm2_store::jscompat_local::iso_from_ms(now + (days * 86_400_000.0) as i64);
    let reason = format!("manual:{actor}");
    match d
        .store
        .evidence_files()
        .pin_one(
            &id,
            &until,
            Some(&reason),
            &vm2_store::jscompat_local::iso_from_ms(now),
        )
        .await
    {
        Ok(c) => {
            let n = c.publish(d.store.cache().as_ref());
            tracing::warn!("[evidence-audit] pin evidence={id} by={actor} changed={n}");
            json(StatusCode::OK, &ok(json!({ "changed": n })))
        }
        Err(e) => store_failed(&e),
    }
}

/// `POST /api/panel/evidence/unpin` `{ evidence_id | account_id | vm_id }`.
async fn evidence_unpin(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (d, _store, actor) = match evidence_gate(&state, &auth) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let body = match crate::body::read_json_body(body, 16 * 1024).await {
        Ok(v) => v,
        Err(e) => {
            let msg = e.body["error"]["message"]
                .as_str()
                .unwrap_or("invalid JSON body")
                .to_owned();
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "code": "invalid_request", "message": msg } }),
            );
        }
    };
    let pick = |k: &str| {
        body.get(k)
            .filter(|v| crate::jscompat_local::truthy(Some(v)))
            .map(|v| crate::jscompat_local::js_string(Some(v)))
    };
    let (e, a, v) = (pick("evidence_id"), pick("account_id"), pick("vm_id"));
    if e.is_none() && a.is_none() && v.is_none() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_request", "message": "evidence_id, account_id or vm_id required" } }),
        );
    }
    match d
        .store
        .evidence_files()
        .unpin(
            e.as_deref(),
            a.as_deref(),
            v.as_deref(),
            Some(&actor),
            &d.store.now_iso(),
        )
        .await
    {
        Ok(c) => {
            let n = c.publish(d.store.cache().as_ref());
            tracing::warn!(
                "[evidence-audit] unpin evidence={} account={} vm={} by={actor} changed={n}",
                e.as_deref().unwrap_or("-"),
                a.as_deref().unwrap_or("-"),
                v.as_deref().unwrap_or("-")
            );
            json(StatusCode::OK, &ok(json!({ "changed": n })))
        }
        Err(err) => store_failed(&err),
    }
}

/// `GET /api/panel/evidence/:id`: the record with an integrity check (`store.read`).
async fn evidence_read(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (d, store, actor) = match evidence_gate(&state, &auth) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(id) = evidence_id_of(&meta, "") else {
        return crate::response::internal_error();
    };
    let row = match d.store.evidence_files().get(&id).await {
        Ok(r) => r,
        Err(e) => return store_failed(&e),
    };
    let Some(row) = row else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "not_found", "message": "evidence not found" } }),
        );
    };
    let unreadable = |m: String| {
        json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "code": "evidence_unreadable", "message": m } }),
        )
    };
    let rel = row.get("path").and_then(Value::as_str).unwrap_or("");
    if rel.trim().is_empty() || std::path::Path::new(rel).is_absolute() {
        return unreadable("invalid evidence relative path".into());
    }
    let abs = store.root.join(rel);
    let ok_root = abs
        .components()
        .all(|c| !matches!(c, std::path::Component::ParentDir));
    if !ok_root {
        return unreadable("evidence path escapes evidence root".into());
    }
    let meta_fs = match tokio::fs::symlink_metadata(&abs).await {
        Ok(m) => m,
        Err(e) => return unreadable(format!("ENOENT: {e}")),
    };
    if meta_fs.file_type().is_symlink() || !meta_fs.is_file() {
        return unreadable("evidence target must be a regular file".into());
    }
    let gz = match tokio::fs::read(&abs).await {
        Ok(b) => b,
        Err(e) => return unreadable(e.to_string()),
    };
    let max = (store.config["max_body_mb"].as_f64().unwrap_or(64.0) * 4.0).max(128.0) as u64
        * 1024
        * 1024;
    let text = {
        use std::io::Read as _;
        let mut out = Vec::new();
        let dec = flate2::read::GzDecoder::new(&gz[..]);
        if let Err(e) = dec.take(max + 1).read_to_end(&mut out) {
            return unreadable(e.to_string());
        }
        if out.len() as u64 > max {
            return unreadable("Cannot create a string longer than the maximum".into());
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    use sha2::Digest as _;
    let sha = hex::encode(sha2::Sha256::digest(text.as_bytes()));
    let record: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return unreadable(e.to_string()),
    };
    tracing::warn!("[evidence-audit] read evidence={id} by={actor}");
    let integrity = row.get("sha256").and_then(Value::as_str) == Some(sha.as_str());
    json(
        StatusCode::OK,
        &ok(json!({ "meta": row, "integrity_ok": integrity, "record": record })),
    )
}

// ------------------------------------------------------------------------------ protocol entry

const GATE_REJECT_CODES: [&str; 7] = [
    "policy_blocked",
    "distill_blocked",
    "refusal_guard",
    "policy_judge_busy",
    "policy_review_incomplete",
    "sensitive_capture_blocked",
    "sensitive_population_blocked",
];
const GATE_REJECT_VIAS: [&str; 4] = ["hard-regex", "jev", "distill-detect", "refusal-guard"];
const GATE_REJECT_STATES: [&str; 6] = [
    "policy_blocked",
    "policy_review_incomplete",
    "distill_blocked",
    "refusal_guard",
    "refusal_similar",
    "refusal_device",
];
const GATE_INCOMPLETE_CODES: [&str; 2] = ["policy_judge_busy", "policy_review_incomplete"];
const GATE_INCOMPLETE_KEYWORDS: [&str; 3] = [
    "unavailable",
    "tool_evidence_incomplete",
    "context_incomplete",
];

/// intercept-stats.mjs `GATE_OUTCOME_SQL` / `GATE_STATS_SCOPE_SQL` (PostgreSQL dialect).
fn gate_sql() -> (String, String) {
    let stored = |f: &str| {
        format!(
            "COALESCE(CASE WHEN pg_input_is_valid((intercept)::text, 'jsonb') THEN ((intercept)::jsonb #>> '{{{f}}}') END, '')"
        )
    };
    let list = |v: &[&str]| {
        v.iter()
            .map(|x| format!("'{x}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let reject = format!(
        "({} = 'block' OR COALESCE(error_code, '') IN ({}) OR COALESCE(via, '') IN ({}) OR COALESCE(final_state, '') IN ({}))",
        stored("kind"),
        list(&GATE_REJECT_CODES),
        list(&GATE_REJECT_VIAS),
        list(&GATE_REJECT_STATES)
    );
    let incomplete = format!(
        "(COALESCE(error_code, '') IN ({}) OR ({} = 'block' AND {} = 'jev' AND {} IN ({})))",
        list(&GATE_INCOMPLETE_CODES),
        stored("kind"),
        stored("by"),
        stored("keyword"),
        list(&GATE_INCOMPLETE_KEYWORDS)
    );
    let outcome = format!(
        "CASE WHEN {incomplete} THEN 'incomplete' WHEN {reject} THEN 'block' WHEN {} = 'pass' AND {} != 'scope-wait' THEN 'pass' ELSE 'unreviewed' END",
        stored("kind"),
        stored("by")
    );
    let scope = format!(
        "(path IN ('/v1/messages', '/v1/responses', '/v1/chat/completions', '/v1/completions') OR {reject})"
    );
    (outcome, scope)
}

/// intercept-stats.mjs:2 `keywordFromBlockMessage`.
fn keyword_from_block_message(message: &str) -> String {
    let text = crate::routing::js::trim(message);
    if text.is_empty() {
        return String::new();
    }
    let marker = "请求被协议拦截:";
    let rest = match text.find(marker) {
        Some(at) => &text[at + marker.len()..],
        None => text.rfind(':').map_or(text, |i| &text[i + 1..]),
    };
    let rest = crate::routing::js::trim(rest);
    let parts: Vec<&str> = rest
        .split(':')
        .map(crate::routing::js::trim)
        .filter(|p| !p.is_empty())
        .collect();
    crate::routing::js::slice16(parts.last().copied().unwrap_or(rest), 40)
}

fn parse_verdict(raw: Option<&str>) -> Option<Value> {
    let v: Value = serde_json::from_str(raw?).ok()?;
    match v.get("kind").and_then(Value::as_str) {
        Some("block" | "pass") => Some(v),
        _ => None,
    }
}

/// `String.prototype.localeCompare` under the root locale (what the production image runs with:
/// no `LANG`), for the label / keyword texts these tables hold: ASCII letters and digits compare
/// case-insensitively first (lower before upper on a tie), punctuation and spaces sort before
/// letters, CJK sorts after Latin in code-point order. Not a general ICU collation
/// (DIFFERENCES.md P5-06).
pub(crate) fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn class(c: char) -> u8 {
        if c.is_ascii_whitespace() || c.is_ascii_punctuation() {
            0
        } else if c.is_ascii_digit() {
            1
        } else if c.is_ascii_alphabetic() {
            2
        } else {
            3
        }
    }
    let key = |s: &str| -> Vec<(u8, u32)> {
        s.chars()
            .map(|c| (class(c), c.to_ascii_lowercase() as u32))
            .collect()
    };
    key(a).cmp(&key(b)).then_with(|| {
        // Tertiary: lower case before upper case.
        let t = |s: &str| -> Vec<u8> {
            s.chars()
                .map(|c| u8::from(c.is_ascii_uppercase()))
                .collect()
        };
        t(a).cmp(&t(b))
    })
}

/// intercept-stats.mjs:139 `foldInterceptRows` + :16 `collapseBlockKeywords`.
fn fold_intercept_rows(rows: &[Value]) -> Map<String, Value> {
    let block_label = |by: &str| -> String {
        match by {
            "hard-regex" => "硬正则".into(),
            "jev" => "Jev 模型".into(),
            "distill" => "蒸馏".into(),
            "refusal" => "拒答缓存".into(),
            "sensitive" => "第三方采集".into(),
            "population" => "人口数据保护".into(),
            "" => "其他".into(),
            other => other.into(),
        }
    };
    let pass_label = |by: &str| -> String {
        match by {
            "jev" => "Jev 模型放行".into(),
            "regex" => "正则未命中".into(),
            "fail-open" => "模型故障放行".into(),
            "classifier" => "内置分类器豁免".into(),
            "unchecked" => "未检查".into(),
            "platform" => "OpenAI 平台未接入".into(),
            "scope" => "账号不在范围".into(),
            "scope-wait" => "等待账号判定".into(),
            "unknown" => "未记录".into(),
            "" => "其他".into(),
            other => other.into(),
        }
    };
    let mut buckets: [Vec<(String, Value)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut counts = [0f64; 4];
    let s = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    for row in rows {
        let count = js_to_number(row.get("count"));
        if count == 0.0 || count.is_nan() {
            continue;
        }
        let outcome = s(row, "outcome");
        let idx = match outcome.as_str() {
            "block" => 0,
            "pass" => 1,
            "incomplete" => 2,
            _ => 3,
        };
        counts[idx] += count;
        if idx == 3 {
            continue;
        }
        let verdict = parse_verdict(row.get("intercept").and_then(Value::as_str)).unwrap_or_else(|| {
            if idx == 2 {
                let kw = if s(row, "error_code") == "policy_review_incomplete" { "context_incomplete" } else { "unavailable" };
                json!({ "kind": "block", "by": "jev", "keyword": kw, "rule": "" })
            } else if idx == 0 {
                let by = match s(row, "via").as_str() {
                    "jev" => "jev",
                    "distill-detect" => "distill",
                    "refusal-guard" => "refusal",
                    _ => "hard-regex",
                };
                json!({ "kind": "block", "by": by, "keyword": keyword_from_block_message(&s(row, "message")), "rule": "" })
            } else {
                json!({ "kind": "pass", "by": "unknown", "keyword": "", "rule": "" })
            }
        });
        let by = crate::jscompat_local::js_string(
            verdict
                .get("by")
                .filter(|v| !v.is_null())
                .or(Some(&json!(""))),
        );
        let by = if verdict.get("by").is_none() {
            String::new()
        } else {
            by
        };
        let kw = verdict
            .get("keyword")
            .filter(|v| crate::jscompat_local::truthy(Some(v)))
            .map(|v| crate::jscompat_local::js_string(Some(v)))
            .unwrap_or_default();
        let rule = verdict
            .get("rule")
            .filter(|v| crate::jscompat_local::truthy(Some(v)))
            .map(|v| crate::jscompat_local::js_string(Some(v)))
            .unwrap_or_default();
        let key = format!("{by}:{kw}:{rule}");
        let bucket = &mut buckets[idx];
        if let Some((_, prev)) = bucket.iter_mut().find(|(k, _)| *k == key) {
            let c = prev["count"].as_f64().unwrap_or(0.0) + count;
            prev["count"] = crate::routing::js::num(c);
        } else {
            let label = if idx == 1 {
                pass_label(&by)
            } else {
                block_label(&by)
            };
            bucket.push((
                key,
                json!({ "by": by, "label": label, "keyword": kw, "rule": rule, "count": crate::routing::js::num(count) }),
            ));
        }
    }
    let sorted = |b: &[(String, Value)]| -> Value {
        let mut items: Vec<Value> = b.iter().map(|(_, v)| v.clone()).collect();
        items.sort_by(|a, b| {
            let (ca, cb) = (
                a["count"].as_f64().unwrap_or(0.0),
                b["count"].as_f64().unwrap_or(0.0),
            );
            cb.partial_cmp(&ca)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    locale_cmp(
                        a["label"].as_str().unwrap_or(""),
                        b["label"].as_str().unwrap_or(""),
                    )
                })
        });
        Value::Array(items)
    };
    let mut kw_counts: Vec<(String, f64)> = Vec::new();
    for row in rows.iter().filter(|r| s(r, "outcome") == "block") {
        let k = keyword_from_block_message(&s(row, "message"));
        if k.is_empty() {
            continue;
        }
        let c = js_to_number(row.get("count"));
        let c = if c.is_nan() { 0.0 } else { c };
        match kw_counts.iter_mut().find(|(x, _)| *x == k) {
            Some((_, n)) => *n += c,
            None => kw_counts.push((k, c)),
        }
    }
    kw_counts.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| locale_cmp(&a.0, &b.0))
    });
    kw_counts.truncate(20);
    let mut out = Map::new();
    let n = crate::routing::js::num;
    out.insert("total".into(), n(counts.iter().sum()));
    out.insert("blocked".into(), n(counts[0]));
    out.insert("passed".into(), n(counts[1]));
    out.insert("incomplete".into(), n(counts[2]));
    out.insert("unreviewed".into(), n(counts[3]));
    out.insert("blocks".into(), sorted(&buckets[0]));
    out.insert("passes".into(), sorted(&buckets[1]));
    out.insert("incompletes".into(), sorted(&buckets[2]));
    out.insert(
        "keywords".into(),
        Value::Array(
            kw_counts
                .into_iter()
                .map(|(k, c)| json!({ "keyword": k, "count": n(c) }))
                .collect(),
        ),
    );
    out
}

/// `GET /api/panel/protocol-entry` (`requestLog.protocolEntryStats()`, usage-logs-repo.mjs:1992).
async fn protocol_entry(State(state): State<PanelState>) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let now = d.store.now_ms();
    let since = vm2_store::jscompat_local::iso_from_ms(crate::tz::zoned_day_start_ms(
        "Asia/Shanghai",
        now,
        0,
    ));
    let (outcome, scope) = gate_sql();
    let sql = format!(
        "SELECT intercept, via, error_code, error_message AS message, {outcome} AS outcome, COUNT(*)::bigint AS count
         FROM usage_logs WHERE created_at >= $1 AND {scope}
         GROUP BY intercept, via, error_code, error_message, outcome"
    );
    let rows = match d.store.db().heavy().await {
        Ok(c) => match c.query(sql.as_str(), &[&since]).await {
            Ok(r) => r,
            Err(e) => return store_failed(&e),
        },
        Err(e) => return store_failed(&e),
    };
    let rows: Vec<Value> = rows.iter().map(crate::pgrow::row_json).collect();
    let mut out = Map::new();
    out.insert("since".into(), json!(since));
    let folded = fold_intercept_rows(&rows);
    out.extend(folded);
    json(StatusCode::OK, &ok(Value::Object(out)))
}

/// `GET /api/panel/protocol-entry/events` (`usageLogsView().listRiskEvents(...)`).
async fn protocol_entry_events(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = crate::usage::Query::from_meta(&meta);
    let now = d.store.now_ms();
    let start = q
        .get("start_time")
        .filter(|s| !s.is_empty())
        .and_then(vm2_store::jscompat_local::parse_date_ms)
        .unwrap_or_else(|| crate::tz::zoned_day_start_ms("Asia/Shanghai", now, 0));
    let mut f: vm2_store::usage_logs_view::Filters = Map::new();
    for k in ["limit", "cursor_created_at", "cursor_id"] {
        f.insert(k.into(), q.get(k).map_or(Value::Null, |v| json!(v)));
    }
    f.insert(
        "start_time".into(),
        json!(vm2_store::jscompat_local::iso_from_ms(start)),
    );
    f.insert("risk_events".into(), json!(true));
    f.insert("include_muted".into(), json!(true));
    f.insert("error_class".into(), Value::Null);
    f.insert("exclude_error_class".into(), Value::Null);
    let tenant =
        crate::usage::is_tenant(&auth).then(|| crate::usage::tenant_owner_or_sentinel(&auth));
    f.insert(
        "owner_user_id".into(),
        tenant.map_or(Value::Null, Value::String),
    );
    let view = d.store.usage_logs_view(Some(Vec::new()));
    let page = match view.list_batch(&f).await {
        Ok(p) => p,
        Err(e) => return store_failed(&e),
    };
    let ids = crate::logview::page_name_ids(&page.rows, &page.attempts);
    let (names, cont) = tokio::join!(
        crate::logview::lookup_names(&d.store, &ids),
        crate::logview::load_tool_continuations(&d.store, &page.rows)
    );
    let names = match names {
        Ok(n) => n,
        Err(e) => return store_failed(&e),
    };
    let logs = crate::logview::hydrate_with_names(&page.rows, &page.attempts, &names, &cont);
    let cursor = page
        .next_cursor
        .map(|c| json!({ "createdAt": c.created_at, "id": c.id }))
        .unwrap_or(Value::Null);
    json(
        StatusCode::OK,
        &ok(json!({ "logs": logs, "nextCursor": cursor, "hasMore": page.has_more })),
    )
}

#[cfg(test)]
mod jev_usage_key_tests {
    use super::*;
    use vm2_review::jev::builtins::JevBuiltins;
    use vm2_review::jev::health::WindowStats;
    use vm2_store::repos::jev_usage::{JevKeyLatest, JevKeyTotals, JevKeyUsageStats};

    #[test]
    fn mask_jev_key_matches_node_format() {
        assert_eq!(mask_jev_key("demo-ok-key-1234"), "demo********1234");
        assert_eq!(mask_jev_key("short"), "********");
        assert_eq!(mask_jev_key("123456789012"), "1234********9012");
    }

    #[test]
    fn configured_jev_keys_groups_endpoints_and_skips_keyless_urls() {
        let builtins = JevBuiltins::fallback_graceful();
        let raw = to_js(&json!({
            "base_url": "https://api.typesafe.ai",
            "api_keys": [
                "demo-key-alpha-1111",
                "https://judge-2.example demo-key-beta-2222",
                "https://keyless.example",
                "demo-key-gamma-3333"
            ]
        }));
        let cfg = JevConfig::from_normalized(&read_jev_config(&builtins, Some(&raw)));
        let t_beta = JudgeTarget {
            url: "https://judge-2.example/v1/systemone".into(),
            api_key: "demo-key-beta-2222".into(),
        };
        let health = vec![TargetSnapshot {
            label: t_beta.label(),
            fingerprint: t_beta.fingerprint(),
            state: TargetState::Retired,
            retired_reason: Some(529),
            retired_at_ms: Some(1_700_000_000_000),
            last_success_at_ms: None,
            last_error_at_ms: Some(1_700_000_000_000),
            last_error_class: Some("http_529".into()),
            window_15m: WindowStats::default(),
            window_60m: WindowStats::default(),
            inflight: 0,
        }];
        let keys = configured_jev_keys(&cfg, &health);
        // Primary endpoint keys come first (numbers 1 and 3), then judge-2 (number 2); keyless URL omitted.
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].number, 1);
        assert_eq!(keys[0].masked_key, "demo********1111");
        assert!(!keys[0].retired);
        assert_eq!(keys[1].number, 3);
        assert_eq!(keys[1].masked_key, "demo********3333");
        assert_eq!(keys[2].number, 2);
        assert_eq!(keys[2].masked_key, "demo********2222");
        assert!(keys[2].retired);
        assert_eq!(keys[2].paused_reason, Some("overloaded"));

        let mut stats = JevKeyUsageStats::default();
        stats.totals.insert(
            keys[0].key_fingerprint.clone(),
            JevKeyTotals {
                requests: 2,
                successful: 1,
                estimated_cost_nano_usd: 15_000,
                unknown_cost_requests: 1,
            },
        );
        stats.latest.insert(
            keys[0].key_fingerprint.clone(),
            JevKeyLatest {
                created_at: "2026-12-17T10:00:00.000Z".into(),
                http_status: Some(402),
                outcome: "http_error".into(),
            },
        );
        let merged = merge_jev_key_usage(&keys, &stats);
        assert_eq!(merged[0]["status"], "insufficient_balance");
        assert_eq!(merged[0]["requests"], 2);
        assert_eq!(merged[0]["last_http_status"], 402);
        assert_eq!(merged[1]["status"], "unrequested");
        assert_eq!(merged[2]["status"], "cooling");
    }
}
