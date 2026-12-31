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
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_review::jev::client::saved_keys_for_base_url;
use vm2_review::jev::config::{
    JEV_SETTING, JevConfig, PatchOutcome, SAFE_JEV_DEFAULT_BASE_URL, SAFE_JEV_DEFAULT_MODEL,
    SAFE_JEV_PROVIDER, apply_jev_patch, decision_url, is_safe_jev_url, known_provider_id,
    provider_profiles_from_normalized, public_jev_config, read_jev_config, split_key_line,
    validate_provider_target_url,
};
use vm2_review::jev::health::{JudgeTarget, TargetSnapshot, TargetState};
use vm2_risk::policy as rp;
use vm2_store::jscompat_local::{iso_from_ms, parse_date_ms};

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
            Method::Post,
            "/api/panel/refusal-session-blocks",
            post(session_blocks_post),
        ),
        (
            Method::Delete,
            "/api/panel/refusal-device-blocks",
            delete(device_blocks_delete),
        ),
        (
            Method::Post,
            "/api/panel/refusal-device-blocks",
            post(device_blocks_post),
        ),
        (
            Method::Get,
            "/api/panel/risk/aggregated-logs",
            get(aggregated_logs_get),
        ),
        (
            Method::Post,
            "/api/panel/risk/dynamic-rules",
            post(dynamic_rules_post),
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
    if let Some(Value::Object(ra)) = out.get_mut("risk_audit") {
        ra.entry("auto_backfill_enabled")
            .or_insert_with(|| json!(true));
        ra.entry("upstream_400_similarity_enabled")
            .or_insert_with(|| json!(false));
        ra.entry("upstream_400_similarity_threshold")
            .or_insert_with(|| json!(95));
    }
    let dynamic_rules = load_dynamic_rules_json(d).await?;
    out.insert("dynamic_rules_count".into(), json!(dynamic_rules.len()));
    out.insert("dynamic_rules".into(), Value::Array(dynamic_rules));
    let mut config_warnings: Vec<Value> = Vec::new();
    let sim_enabled = out.get("similarity_enabled").and_then(Value::as_bool) != Some(false);
    if !sim_enabled {
        config_warnings.push(json!({
            "code": "refusal_similarity_disabled",
            "severity": "critical",
            "message": "高危：refusal_similarity_enabled 已关闭，相似违规拒答将无法被本地拦截，账号可能反复命中上游风控。"
        }));
    }
    let hard_rules_on = out
        .get("risk_audit")
        .and_then(|v| v.get("hard_rules_enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    if !hard_rules_on {
        config_warnings.push(json!({
            "code": "hard_rules_disabled",
            "severity": "critical",
            "message": "高危：risk_audit_policy.hard_rules_enabled 已关闭，蒸馏/违规硬规则拦截未生效。"
        }));
    }
    out.insert(
        "risk_guard_degraded".into(),
        json!(!config_warnings.is_empty()),
    );
    out.insert("config_warnings".into(), Value::Array(config_warnings));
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
    let body = read_json_body_or_empty(body, 32 * 1024).await;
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
        let removed_session = match d.risk.session_remove(&session_id).await {
            Ok(v) => v,
            Err(e) => return store_failed(&e),
        };
        let removed_scoped = match delete_session_subject_device_blocks(&d, Some(&session_id)).await
        {
            Ok(n) => n > 0,
            Err(e) => return store_failed(&e),
        };
        if removed_session || removed_scoped {
            d.store
                .cache()
                .on_tables_mutated(&["refusal_session_blocks", "refusal_device_blocks"]);
            return prune_then_snapshot(&d).await;
        }
        return err(
            StatusCode::NOT_FOUND,
            Some("not_found_error"),
            "refusal_session_not_found",
            "会话不存在",
        );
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
    if let Err(e) = delete_session_subject_device_blocks(&d, None).await {
        return store_failed(&e);
    }
    d.store
        .cache()
        .on_tables_mutated(&["refusal_session_blocks", "refusal_device_blocks"]);
    prune_then_snapshot(&d).await
}

// ------------------------------------------------------------------------------ Phase 3 risk helpers & handlers

const SHANGHAI_OFFSET_MS: i64 = 8 * 3_600_000;
const DAY_MS: i64 = 86_400_000;
const MAX_MANUAL_BAN_MINUTES: i64 = 525_600;
const AGGREGATED_LOGS_ROW_CAP: i64 = 5_000;

fn is_undefined_table(e: &tokio_postgres::Error) -> bool {
    e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE)
}

fn shanghai_today_start_iso(now_ms: i64) -> String {
    let shanghai_day_start_utc_ms =
        (now_ms + SHANGHAI_OFFSET_MS).div_euclid(DAY_MS) * DAY_MS - SHANGHAI_OFFSET_MS;
    iso_from_ms(shanghai_day_start_utc_ms)
}

fn risk_subject_key_for(principal: &str, kind: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let payload = serde_json::to_string(&(principal, kind, trimmed)).ok()?;
    let digest = Sha256::digest(payload.as_bytes());
    Some(format!("risk:{}", hex::encode(digest)))
}

fn canonical_principal_from_ids(user_id: Option<&str>, api_key_id: Option<&str>) -> String {
    if let Some(uid) = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__platform__")
    {
        if uid.starts_with("user:") || uid.starts_with("key:") || uid == "platform" {
            return uid.to_owned();
        }
        return format!("user:{uid}");
    }
    if let Some(kid) = api_key_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__platform__")
    {
        if kid.starts_with("key:") || kid.starts_with("user:") || kid == "platform" {
            return kid.to_owned();
        }
        return format!("key:{kid}");
    }
    "platform".to_owned()
}

fn parse_duration_minutes(v: Option<&Value>) -> Result<Option<i64>, &'static str> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let Some(f) = n.as_f64() else {
                return Err("duration_minutes 必须是有效数字");
            };
            if !f.is_finite() || f < 0.0 {
                return Err("duration_minutes 不能为负数");
            }
            if f == 0.0 {
                Ok(None)
            } else {
                Ok(Some((f.round() as i64).clamp(1, MAX_MANUAL_BAN_MINUTES)))
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            let f = t
                .parse::<f64>()
                .map_err(|_| "duration_minutes 必须是有效数字")?;
            if !f.is_finite() || f < 0.0 {
                return Err("duration_minutes 不能为负数");
            }
            if f == 0.0 {
                Ok(None)
            } else {
                Ok(Some((f.round() as i64).clamp(1, MAX_MANUAL_BAN_MINUTES)))
            }
        }
        Some(_) => Err("duration_minutes 必须是数字或 null"),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

async fn delete_session_subject_device_blocks(
    d: &P5Deps,
    session_id: Option<&str>,
) -> vm2_store::Result<u64> {
    let c = d.store.db().write().await?;
    let res = match session_id {
        Some(sid) => {
            c.execute(
                "DELETE FROM refusal_device_blocks
                 WHERE subject_kind = 'session'
                   AND (session_id = $1 OR identity_value = $1 OR device_id = $1)",
                &[&sid],
            )
            .await
        }
        None => {
            c.execute(
                "DELETE FROM refusal_device_blocks WHERE subject_kind = 'session'",
                &[],
            )
            .await
        }
    };
    match res {
        Ok(n) => Ok(n),
        Err(e) if is_undefined_table(&e) => Ok(0),
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone, Debug, Serialize)]
struct DynamicRuleView {
    rule_id: String,
    category: String,
    source_kind: String,
    status: String,
    phrases: Vec<String>,
    confidence: f64,
    distinct_principals: i64,
    source_request_id: Option<String>,
    upstream_error_preview: Option<String>,
    sample_preview: Option<String>,
    hit_count: i64,
    shadow_hit_count: i64,
    created_at: String,
    updated_at: String,
    promoted_at: Option<String>,
    expires_at: Option<String>,
}

fn dynamic_rule_from_pg_row(r: &tokio_postgres::Row) -> DynamicRuleView {
    let phrases_json: String = r.get(4);
    let phrases: Vec<String> = serde_json::from_str(&phrases_json).unwrap_or_default();
    DynamicRuleView {
        rule_id: r.get(0),
        category: r.get(1),
        source_kind: r.get(2),
        status: r.get(3),
        phrases,
        confidence: r.get(5),
        distinct_principals: i64::from(r.get::<_, i32>(6)),
        source_request_id: r.get(7),
        upstream_error_preview: r.get(8),
        sample_preview: r.get(9),
        hit_count: r.get(10),
        shadow_hit_count: r.get(11),
        created_at: r.get(12),
        updated_at: r.get(13),
        promoted_at: r.get(14),
        expires_at: r.get(15),
    }
}

async fn load_dynamic_rules(d: &P5Deps) -> vm2_store::Result<Vec<DynamicRuleView>> {
    let c = d.store.db().hot().await?;
    let rows = match c
        .query(
            "SELECT rule_id, category, source_kind, status, phrases_json,
                    confidence, distinct_principals, source_request_id,
                    upstream_error_preview, sample_preview,
                    hit_count, shadow_hit_count,
                    created_at, updated_at, promoted_at, expires_at
             FROM risk_dynamic_rules
             ORDER BY CASE status
                        WHEN 'active' THEN 0
                        WHEN 'shadow' THEN 1
                        WHEN 'circuit_broken' THEN 2
                        ELSE 3
                      END,
                      updated_at DESC,
                      rule_id ASC
             LIMIT 500",
            &[],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) if is_undefined_table(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    Ok(rows.iter().map(dynamic_rule_from_pg_row).collect())
}

async fn load_dynamic_rules_json(d: &P5Deps) -> vm2_store::Result<Vec<Value>> {
    let rules = load_dynamic_rules(d).await?;
    Ok(rules
        .into_iter()
        .filter_map(|r| serde_json::to_value(r).ok())
        .collect())
}

/// `POST /api/panel/refusal-device-blocks` `{ device_id, duration_minutes?, reason? }`.
async fn device_blocks_post(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let dev = body_text(&body, "device_id");
    if dev.is_empty() || dev.encode_utf16().count() > 256 {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_device_id",
            "device_id 不能为空且长度不能超过 256",
        );
    }
    let duration_mins = match parse_duration_minutes(body.get("duration_minutes")) {
        Ok(v) => v,
        Err(msg) => {
            return err(
                StatusCode::BAD_REQUEST,
                Some("invalid_request_error"),
                "invalid_duration_minutes",
                msg,
            );
        }
    };
    let raw_reason = body_text(&body, "reason");
    let reason = if raw_reason.is_empty() {
        "manual_ban".to_owned()
    } else {
        truncate_chars(&raw_reason, 160)
    };
    let request_id = {
        let r = body_text(&body, "request_id");
        (!r.is_empty()).then_some(r)
    };

    let now_ms = d.store.now_ms();
    let now_iso = iso_from_ms(now_ms);
    let expires_at: Option<String> = duration_mins.map(|m| iso_from_ms(now_ms + m * 60_000));

    let c = match d.store.db().write().await {
        Ok(c) => c,
        Err(e) => return store_failed(&e),
    };

    let existing_key: Option<String> = match c
        .query_opt(
            "SELECT device_id
             FROM refusal_device_blocks
             WHERE device_id = $1
                OR (subject_kind = 'device' AND identity_value = $1)
             ORDER BY last_seen_at DESC
             LIMIT 1",
            &[&dev],
        )
        .await
    {
        Ok(row) => row.map(|r| r.get::<_, String>(0)),
        Err(e) => return store_failed(&e),
    };

    let device_key = existing_key.unwrap_or_else(|| dev.clone());
    if let Err(e) = c
        .execute(
            "INSERT INTO refusal_device_blocks (
                device_id, first_seen_at, last_seen_at, hit_count,
                source_request_id, fingerprint, reason,
                subject_kind, identity_value, session_id, violations, expires_at
             ) VALUES ($1, $2, $2, 0, $3, NULL, $4, 'device', $5, NULL, 1, $6)
             ON CONFLICT(device_id) DO UPDATE SET
                last_seen_at = EXCLUDED.last_seen_at,
                source_request_id = COALESCE(EXCLUDED.source_request_id, refusal_device_blocks.source_request_id),
                reason = EXCLUDED.reason,
                expires_at = EXCLUDED.expires_at",
            &[&device_key, &now_iso, &request_id, &reason, &dev, &expires_at],
        )
        .await
    {
        return store_failed(&e);
    }

    d.store
        .cache()
        .on_tables_mutated(&["refusal_device_blocks", "refusal_session_blocks"]);
    snapshot_reply(&d).await
}

/// `POST /api/panel/refusal-session-blocks` `{ session_id, duration_minutes?, reason? }`.
async fn session_blocks_post(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let sess = body_text(&body, "session_id");
    if sess.is_empty() || sess.encode_utf16().count() > 256 {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_session_id",
            "session_id 不能为空且长度不能超过 256",
        );
    }
    let duration_mins = match parse_duration_minutes(body.get("duration_minutes")) {
        Ok(v) => v,
        Err(msg) => {
            return err(
                StatusCode::BAD_REQUEST,
                Some("invalid_request_error"),
                "invalid_duration_minutes",
                msg,
            );
        }
    };
    let raw_reason = body_text(&body, "reason");
    let reason = if raw_reason.is_empty() {
        "manual_session_ban".to_owned()
    } else {
        truncate_chars(&raw_reason, 160)
    };
    let request_id = {
        let r = body_text(&body, "request_id");
        (!r.is_empty()).then_some(r)
    };

    let now_ms = d.store.now_ms();
    let now_iso = iso_from_ms(now_ms);
    let expires_at: Option<String> = duration_mins.map(|m| iso_from_ms(now_ms + m * 60_000));

    let subject_key = if sess.starts_with("risk:") {
        sess.clone()
    } else {
        let c = match d.store.db().hot().await {
            Ok(c) => c,
            Err(e) => return store_failed(&e),
        };
        let existing: Option<String> = match c
            .query_opt(
                "SELECT device_id
                 FROM refusal_device_blocks
                 WHERE subject_kind = 'session'
                   AND (session_id = $1 OR identity_value = $1 OR device_id = $1)
                 ORDER BY last_seen_at DESC
                 LIMIT 1",
                &[&sess],
            )
            .await
        {
            Ok(row) => row.map(|r| r.get::<_, String>(0)),
            Err(e) => return store_failed(&e),
        };
        if let Some(k) = existing {
            k
        } else {
            let usage_row = match c
                .query_opt(
                    "SELECT user_id, api_key_id
                     FROM usage_logs
                     WHERE session_id = $1 OR scheduler_session_id = $1
                     ORDER BY created_at DESC
                     LIMIT 1",
                    &[&sess],
                )
                .await
            {
                Ok(r) => r,
                Err(e) => return store_failed(&e),
            };
            let principal = match usage_row {
                Some(r) => {
                    let uid: Option<String> = r.get(0);
                    let kid: Option<String> = r.get(1);
                    canonical_principal_from_ids(uid.as_deref(), kid.as_deref())
                }
                None => "platform".to_owned(),
            };
            risk_subject_key_for(&principal, "session", &sess).unwrap_or_else(|| sess.clone())
        }
    };

    {
        let c = match d.store.db().write().await {
            Ok(c) => c,
            Err(e) => return store_failed(&e),
        };
        if let Err(e) = c
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, fingerprint, reason,
                    subject_kind, identity_value, session_id, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, $3, NULL, $4, 'session', $5, $5, 1, $6)
                 ON CONFLICT(device_id) DO UPDATE SET
                    last_seen_at = EXCLUDED.last_seen_at,
                    source_request_id = COALESCE(EXCLUDED.source_request_id, refusal_device_blocks.source_request_id),
                    reason = EXCLUDED.reason,
                    expires_at = EXCLUDED.expires_at",
                &[&subject_key, &now_iso, &request_id, &reason, &sess, &expires_at],
            )
            .await
        {
            return store_failed(&e);
        }
    }

    if expires_at.is_none() && !sess.starts_with("risk:") {
        let c = match d.store.db().write().await {
            Ok(c) => c,
            Err(e) => return store_failed(&e),
        };
        if let Err(e) = c
            .execute(
                "INSERT INTO refusal_session_blocks (
                    session_id, first_seen_at, last_seen_at, hit_count, source_request_id, reason
                 ) VALUES ($1, $2, $2, 0, $3, $4)
                 ON CONFLICT(session_id) DO UPDATE SET
                    last_seen_at = EXCLUDED.last_seen_at,
                    source_request_id = COALESCE(EXCLUDED.source_request_id, refusal_session_blocks.source_request_id),
                    reason = EXCLUDED.reason",
                &[&subject_key, &now_iso, &request_id, &reason],
            )
            .await
        {
            return store_failed(&e);
        }
    } else if expires_at.is_some() && !sess.starts_with("risk:") {
        if let Err(e) = d.risk.session_remove(&subject_key).await {
            return store_failed(&e);
        }
        if subject_key != sess {
            if let Err(e) = d.risk.session_remove(&sess).await {
                return store_failed(&e);
            }
        }
    }

    d.store
        .cache()
        .on_tables_mutated(&["refusal_device_blocks", "refusal_session_blocks"]);
    snapshot_reply(&d).await
}

fn normalize_manual_rule_phrases(raw: &[Value]) -> Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in raw {
        let Some(s) = item.as_str() else {
            return Err("phrases 必须全部是字符串");
        };
        let trimmed = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().filter(|c| !c.is_whitespace()).count() < 2 {
            return Err("每条规则短语至少需要 2 个非空白字符");
        }
        let lower = trimmed.to_lowercase();
        if seen.insert(lower) {
            out.push(trimmed);
        }
    }
    if out.is_empty() {
        return Err("phrases 不能为空");
    }
    if out.len() > 32 {
        return Err("单条动态规则最多包含 32 个短语");
    }
    Ok(out)
}

fn make_manual_rule_id(category: &str, phrases: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(category.as_bytes());
    hasher.update(b"\n");
    for p in phrases {
        hasher.update(p.to_lowercase().as_bytes());
        hasher.update(b"\n");
    }
    let hex_digest = hex::encode(hasher.finalize());
    format!("dyn_manual_{}", &hex_digest[..16])
}

/// `POST /api/panel/risk/dynamic-rules`:
/// `set_status` / `delete` / `clear` / `create`.
async fn dynamic_rules_post(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let op = body_text(&body, "op");
    let now_iso = iso_from_ms(d.store.now_ms());

    match op.as_str() {
        "set_status" => {
            let rule_id = body_text(&body, "rule_id");
            let status = body_text(&body, "status");
            if rule_id.is_empty() {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_rule_id",
                    "rule_id 不能为空",
                );
            }
            if !matches!(status.as_str(), "active" | "shadow" | "disabled") {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_status",
                    "status 必须是 active、shadow 或 disabled",
                );
            }
            let c = match d.store.db().write().await {
                Ok(c) => c,
                Err(e) => return store_failed(&e),
            };
            let affected = match c
                .execute(
                    "UPDATE risk_dynamic_rules
                     SET status = $2,
                         updated_at = $3,
                         promoted_at = CASE
                             WHEN $2 = 'active' AND promoted_at IS NULL THEN $3
                             ELSE promoted_at
                         END
                     WHERE rule_id = $1",
                    &[&rule_id, &status, &now_iso],
                )
                .await
            {
                Ok(n) => n,
                Err(e) if is_undefined_table(&e) => 0,
                Err(e) => return store_failed(&e),
            };
            if affected == 0 {
                return err(
                    StatusCode::NOT_FOUND,
                    Some("not_found_error"),
                    "dynamic_rule_not_found",
                    "动态规则不存在",
                );
            }
        }
        "delete" => {
            let rule_id = body_text(&body, "rule_id");
            if rule_id.is_empty() {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_rule_id",
                    "rule_id 不能为空",
                );
            }
            let c = match d.store.db().write().await {
                Ok(c) => c,
                Err(e) => return store_failed(&e),
            };
            let affected = match c
                .execute(
                    "DELETE FROM risk_dynamic_rules WHERE rule_id = $1",
                    &[&rule_id],
                )
                .await
            {
                Ok(n) => n,
                Err(e) if is_undefined_table(&e) => 0,
                Err(e) => return store_failed(&e),
            };
            if affected == 0 {
                return err(
                    StatusCode::NOT_FOUND,
                    Some("not_found_error"),
                    "dynamic_rule_not_found",
                    "动态规则不存在",
                );
            }
        }
        "clear" => {
            if !confirmed(&body) {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "confirm_required",
                    "清空动态规则须 confirm: true",
                );
            }
            let c = match d.store.db().write().await {
                Ok(c) => c,
                Err(e) => return store_failed(&e),
            };
            if let Err(e) = c.execute("DELETE FROM risk_dynamic_rules", &[]).await {
                if !is_undefined_table(&e) {
                    return store_failed(&e);
                }
            }
        }
        "create" => {
            let category = body_text(&body, "category");
            if !matches!(category.as_str(), "distill" | "nsfw" | "malicious") {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_category",
                    "category 必须是 distill、nsfw 或 malicious",
                );
            }
            let status = {
                let s = body_text(&body, "status");
                if s.is_empty() {
                    "active".to_owned()
                } else if matches!(s.as_str(), "active" | "shadow") {
                    s
                } else {
                    return err(
                        StatusCode::BAD_REQUEST,
                        Some("invalid_request_error"),
                        "invalid_status",
                        "新建规则 status 必须是 active 或 shadow",
                    );
                }
            };
            let Some(raw_phrases) = body.get("phrases").and_then(Value::as_array) else {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_phrases",
                    "phrases 必须是非空字符串数组",
                );
            };
            let phrases = match normalize_manual_rule_phrases(raw_phrases) {
                Ok(v) => v,
                Err(msg) => {
                    return err(
                        StatusCode::BAD_REQUEST,
                        Some("invalid_request_error"),
                        "invalid_phrases",
                        msg,
                    );
                }
            };
            let rule_id = make_manual_rule_id(&category, &phrases);
            let phrases_json = serde_json::to_string(&phrases).unwrap_or_else(|_| "[]".to_owned());
            let sample_preview = truncate_chars(&phrases.join(" | "), 160);
            let promoted_at = (status == "active").then(|| now_iso.clone());
            let c = match d.store.db().write().await {
                Ok(c) => c,
                Err(e) => return store_failed(&e),
            };
            if let Err(e) = c
                .execute(
                    "INSERT INTO risk_dynamic_rules (
                        rule_id, category, source_kind, status, phrases_json,
                        confidence, distinct_principals, sample_preview,
                        created_at, updated_at, promoted_at
                     ) VALUES ($1, $2, 'manual', $3, $4, 1.0, 1, $5, $6, $6, $7)
                     ON CONFLICT(rule_id) DO UPDATE SET
                        status = EXCLUDED.status,
                        phrases_json = EXCLUDED.phrases_json,
                        sample_preview = EXCLUDED.sample_preview,
                        updated_at = EXCLUDED.updated_at,
                        promoted_at = COALESCE(risk_dynamic_rules.promoted_at, EXCLUDED.promoted_at)",
                    &[
                        &rule_id,
                        &category,
                        &status,
                        &phrases_json,
                        &sample_preview,
                        &now_iso,
                        &promoted_at,
                    ],
                )
                .await
            {
                return store_failed(&e);
            }
        }
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                Some("invalid_request_error"),
                "invalid_op",
                "op 必须是 set_status、delete、clear 或 create",
            );
        }
    }

    d.store
        .cache()
        .on_tables_mutated(&["refusal_guards", "settings"]);
    let dynamic_rules = match load_dynamic_rules_json(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    json(
        StatusCode::OK,
        &ok(json!({
            "dynamic_rules_count": dynamic_rules.len(),
            "dynamic_rules": dynamic_rules,
        })),
    )
}

#[derive(Clone, Debug)]
struct UsageRiskRow {
    request_id: Option<String>,
    created_at: String,
    model: Option<String>,
    status: Option<i32>,
    upstream_status: Option<i32>,
    attempt_count: Option<i32>,
    via: Option<String>,
    final_state: Option<String>,
    stop_reason: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
    upstream_400_message: Option<String>,
    intercept: Option<String>,
    jev_state: Option<String>,
    device_id: Option<String>,
    session_id: Option<String>,
    user_id: Option<String>,
    api_key_id: Option<String>,
}

#[derive(Clone, Debug)]
struct ClassifiedRiskRow {
    stage: &'static str,
    category: String,
    category_label: String,
    auto_rule_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct AggregatedDeviceBanState {
    active: bool,
    subject_key: Option<String>,
    violations: i64,
    tier_label: Option<String>,
    expires_at: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct AggregatedSessionBanState {
    active: bool,
    expires_at: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct AggregatedRiskCluster {
    cluster_id: String,
    stage: &'static str,
    category: String,
    category_label: String,
    hit_count: u64,
    first_seen_at: String,
    last_seen_at: String,
    sample_request_id: Option<String>,
    ban_reason: Option<String>,
    content_preview: Option<String>,
    upstream_error_message: Option<String>,
    device_id: Option<String>,
    device_ban: Option<AggregatedDeviceBanState>,
    session_id: Option<String>,
    session_ban: Option<AggregatedSessionBanState>,
    auto_rule_id: Option<String>,
    auto_rule_status: Option<String>,
    model: Option<String>,
    user_label: Option<String>,
}

struct EnrichedRiskEvent {
    row: UsageRiskRow,
    classified: ClassifiedRiskRow,
    ban_reason: Option<String>,
    upstream_error_message: Option<String>,
    content_preview: Option<String>,
    device_ban: Option<AggregatedDeviceBanState>,
    session_ban: Option<AggregatedSessionBanState>,
    auto_rule_status: Option<String>,
    user_label: Option<String>,
}

fn category_label_for(cat: &str) -> &'static str {
    match cat {
        "session_block" => "会话封禁",
        "device_block" => "设备封禁",
        "refusal_similar" => "相似内容拦截",
        "refusal_guard" => "拒答指纹",
        "distill" => "模型蒸馏",
        "nsfw" => "NSFW 内容",
        "malicious" => "恶意攻击",
        "auto_rule" => "动态规则",
        "hard_rule" => "硬规则拦截",
        "jev" => "JEV 语义审核",
        "upstream_refusal" => "上游拒答",
        "upstream_400_exempt" => "上游 400（已豁免）",
        _ => "风控拦截",
    }
}

fn extract_auto_rule_tag(msg: &str) -> Option<(String, Option<String>)> {
    let idx = msg.find(": auto_")?;
    let rest = &msg[idx + 2..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(rest.len());
    let tag = &rest[..end];
    let category = tag
        .strip_prefix("auto_")
        .unwrap_or(tag)
        .trim()
        .to_ascii_lowercase();
    let cat = if category.is_empty() {
        "auto_rule".to_owned()
    } else {
        category
    };
    let rule_id = rest[end..]
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.split(')').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Some((cat, rule_id))
}

fn extract_colon_category(msg: &str) -> Option<String> {
    let (_, rhs) = msg.split_once(':')?;
    let trimmed = rhs.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed
        .split(['。', '（', '(', '\n'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    if first.is_empty() {
        None
    } else {
        Some(truncate_chars(first, 48))
    }
}

fn classify_risk_usage_row(row: &UsageRiskRow) -> Option<ClassifiedRiskRow> {
    let via = row.via.as_deref().unwrap_or("");
    let err_code = row.error_code.as_deref().unwrap_or("");
    let err_msg = row.error_message.as_deref().unwrap_or("");
    let final_state = row.final_state.as_deref().unwrap_or("");
    let stop_reason = row.stop_reason.as_deref().unwrap_or("");
    let intercept = row.intercept.as_deref().unwrap_or("");
    let jev_state = row.jev_state.as_deref().unwrap_or("");

    if via == "traffic-guard" {
        return None;
    }

    if via == "refusal-guard"
        || err_code == "refusal_guard"
        || intercept == "refusal_guard"
        || matches!(
            final_state,
            "refusal_guard" | "refusal_device" | "refusal_session" | "refusal_similar"
        )
    {
        let category = if final_state == "refusal_session" || err_msg.contains("会话") {
            "session_block"
        } else if final_state == "refusal_device" || err_msg.contains("设备") {
            "device_block"
        } else if final_state == "refusal_similar" || err_msg.contains("相似") {
            "refusal_similar"
        } else {
            "refusal_guard"
        };
        return Some(ClassifiedRiskRow {
            stage: "tier1_refusal",
            category: category.to_owned(),
            category_label: category_label_for(category).to_owned(),
            auto_rule_id: None,
        });
    }

    if matches!(err_code, "policy_blocked" | "distill_blocked") && err_msg.contains(": auto_") {
        let (cat, rule_id) =
            extract_auto_rule_tag(err_msg).unwrap_or_else(|| ("auto_rule".to_owned(), None));
        let label = format!("自动规则 · {}", category_label_for(&cat));
        return Some(ClassifiedRiskRow {
            stage: "tier2_auto",
            category: cat,
            category_label: label,
            auto_rule_id: rule_id,
        });
    }

    let is_jev_msg = err_msg.contains("决策模型")
        || err_msg.starts_with("请求被协议拦截: distill")
        || err_msg.starts_with("请求被协议拦截: nsfw")
        || err_msg.starts_with("请求被协议拦截: malicious")
        || err_msg.starts_with("请求被协议拦截: jailbreak")
        || err_msg.starts_with("请求被协议拦截: abuse")
        || err_msg.starts_with("请求被协议拦截: self_harm");
    if via == "jev"
        || (matches!(err_code, "policy_blocked" | "distill_blocked") && is_jev_msg)
        || (jev_state == "blocked"
            && !matches!(via, "hard-regex" | "distill-detect" | "refusal-guard"))
    {
        let raw_cat = extract_colon_category(err_msg).unwrap_or_else(|| "jev".to_owned());
        let cat_lower = raw_cat.to_ascii_lowercase();
        let (cat, label) = if cat_lower.contains("distill") {
            (
                "distill".to_owned(),
                category_label_for("distill").to_owned(),
            )
        } else if cat_lower.contains("nsfw") {
            ("nsfw".to_owned(), category_label_for("nsfw").to_owned())
        } else if cat_lower.contains("malicious") {
            (
                "malicious".to_owned(),
                category_label_for("malicious").to_owned(),
            )
        } else if raw_cat.starts_with("决策模型") {
            ("jev".to_owned(), "JEV 决策模型".to_owned())
        } else {
            (cat_lower, raw_cat)
        };
        return Some(ClassifiedRiskRow {
            stage: "tier3_jev",
            category: cat,
            category_label: label,
            auto_rule_id: None,
        });
    }

    if matches!(via, "hard-regex" | "distill-detect")
        || matches!(err_code, "policy_blocked" | "distill_blocked")
        || matches!(final_state, "policy_blocked" | "distill_blocked")
    {
        let (cat, label) = if via == "distill-detect" || err_code == "distill_blocked" {
            (
                "distill".to_owned(),
                category_label_for("distill").to_owned(),
            )
        } else {
            let sub = extract_colon_category(err_msg).unwrap_or_else(|| "hard_rule".to_owned());
            let label = if sub == "hard_rule" {
                category_label_for("hard_rule").to_owned()
            } else {
                sub.clone()
            };
            (sub, label)
        };
        return Some(ClassifiedRiskRow {
            stage: "tier2_hard",
            category: cat,
            category_label: label,
            auto_rule_id: None,
        });
    }

    let is_local_non_upstream = matches!(
        via,
        "pre-dispatch"
            | "warmup-intercept"
            | "health-probe"
            | "refusal-guard"
            | "hard-regex"
            | "distill-detect"
            | "jev"
    );
    if !is_local_non_upstream && (final_state == "refusal" || stop_reason == "refusal") {
        return Some(ClassifiedRiskRow {
            stage: "upstream_400_refusal",
            category: "upstream_refusal".to_owned(),
            category_label: category_label_for("upstream_refusal").to_owned(),
            auto_rule_id: None,
        });
    }

    if !is_local_non_upstream
        && (row.status == Some(400) || row.upstream_status == Some(400))
        && (row.upstream_400_message.is_some()
            || row.attempt_count.unwrap_or(0) > 0
            || final_state == "rejected")
    {
        return Some(ClassifiedRiskRow {
            stage: "upstream_400_exempt",
            category: "upstream_400_exempt".to_owned(),
            category_label: category_label_for("upstream_400_exempt").to_owned(),
            auto_rule_id: None,
        });
    }

    None
}

fn matches_risk_source(stage: &str, source: &str) -> bool {
    match source {
        "" | "all" => true,
        "upstream_400_refusal" => stage == "upstream_400_refusal",
        "upstream_400_other" => stage == "upstream_400_exempt",
        "tier1" => stage == "tier1_refusal",
        "tier2" => matches!(stage, "tier2_hard" | "tier2_auto"),
        "tier3" => stage == "tier3_jev",
        _ => false,
    }
}

fn normalize_cluster_reason(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    for word in trimmed.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let clean = word.trim_matches(|c: char| c == ',' || c == '.');
        if clean.starts_with("req_") && clean.len() >= 10 {
            out.push_str("{req}");
        } else {
            out.push_str(&word.to_lowercase());
        }
    }
    out
}

fn event_matches_query(ev: &EnrichedRiskEvent, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    let fields: [Option<&str>; 13] = [
        ev.row.device_id.as_deref(),
        ev.row.session_id.as_deref(),
        ev.row.user_id.as_deref(),
        ev.row.api_key_id.as_deref(),
        ev.user_label.as_deref(),
        Some(ev.classified.category.as_str()),
        Some(ev.classified.category_label.as_str()),
        ev.classified.auto_rule_id.as_deref(),
        ev.ban_reason.as_deref(),
        ev.upstream_error_message.as_deref(),
        ev.content_preview.as_deref(),
        ev.row.model.as_deref(),
        ev.row.request_id.as_deref(),
    ];
    fields
        .into_iter()
        .flatten()
        .any(|f| f.to_lowercase().contains(q_lower))
}

fn extract_evidence_preview(
    summary_json: Option<&str>,
    debug_json: Option<&str>,
) -> Option<String> {
    for raw in [summary_json, debug_json].into_iter().flatten() {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            for key in [
                "preview",
                "content_preview",
                "prompt_preview",
                "text",
                "error_message",
            ] {
                if let Some(s) = v
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(truncate_chars(s, 160));
                }
            }
        }
    }
    None
}

fn aggregate_risk_clusters(
    events: Vec<EnrichedRiskEvent>,
    limit: usize,
    raw_cap_hit: bool,
) -> (u64, bool, Vec<AggregatedRiskCluster>) {
    let mut map: HashMap<(String, String, String, String), AggregatedRiskCluster> = HashMap::new();
    for ev in events {
        let reason_raw = ev
            .upstream_error_message
            .as_deref()
            .or(ev.ban_reason.as_deref())
            .unwrap_or("");
        let norm_reason = normalize_cluster_reason(reason_raw);
        let subject = ev
            .row
            .device_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| ev.row.session_id.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("")
            .to_owned();
        let key = (
            ev.classified.stage.to_owned(),
            ev.classified.category.clone(),
            norm_reason,
            subject,
        );
        match map.get_mut(&key) {
            Some(c) => {
                c.hit_count += 1;
                if ev.row.created_at < c.first_seen_at {
                    c.first_seen_at = ev.row.created_at.clone();
                }
                if ev.row.created_at >= c.last_seen_at {
                    c.last_seen_at = ev.row.created_at.clone();
                    if ev.row.request_id.is_some() {
                        c.sample_request_id = ev.row.request_id;
                    }
                    if ev.ban_reason.is_some() {
                        c.ban_reason = ev.ban_reason;
                    }
                    if ev.upstream_error_message.is_some() {
                        c.upstream_error_message = ev.upstream_error_message;
                    }
                    if ev.content_preview.is_some() {
                        c.content_preview = ev.content_preview;
                    }
                    if ev.device_ban.is_some() {
                        c.device_ban = ev.device_ban;
                    }
                    if ev.session_ban.is_some() {
                        c.session_ban = ev.session_ban;
                    }
                    if ev.classified.auto_rule_id.is_some() {
                        c.auto_rule_id = ev.classified.auto_rule_id;
                    }
                    if ev.auto_rule_status.is_some() {
                        c.auto_rule_status = ev.auto_rule_status;
                    }
                    if ev.row.model.is_some() {
                        c.model = ev.row.model;
                    }
                    if ev.user_label.is_some() {
                        c.user_label = ev.user_label;
                    }
                } else {
                    if c.content_preview.is_none() {
                        c.content_preview = ev.content_preview;
                    }
                    if c.upstream_error_message.is_none() {
                        c.upstream_error_message = ev.upstream_error_message;
                    }
                    if c.device_ban.is_none() {
                        c.device_ban = ev.device_ban;
                    }
                    if c.session_ban.is_none() {
                        c.session_ban = ev.session_ban;
                    }
                    if c.auto_rule_status.is_none() {
                        c.auto_rule_status = ev.auto_rule_status;
                    }
                    if c.user_label.is_none() {
                        c.user_label = ev.user_label;
                    }
                }
            }
            None => {
                let mut hasher = Sha256::new();
                for part in [&key.0, &key.1, &key.2, &key.3] {
                    hasher.update(part.as_bytes());
                    hasher.update(b"\x1f");
                }
                let cluster_id = format!("clu_{}", &hex::encode(hasher.finalize())[..16]);
                map.insert(
                    key,
                    AggregatedRiskCluster {
                        cluster_id,
                        stage: ev.classified.stage,
                        category: ev.classified.category,
                        category_label: ev.classified.category_label,
                        hit_count: 1,
                        first_seen_at: ev.row.created_at.clone(),
                        last_seen_at: ev.row.created_at,
                        sample_request_id: ev.row.request_id,
                        ban_reason: ev.ban_reason,
                        content_preview: ev.content_preview,
                        upstream_error_message: ev.upstream_error_message,
                        device_id: ev.row.device_id,
                        device_ban: ev.device_ban,
                        session_id: ev.row.session_id,
                        session_ban: ev.session_ban,
                        auto_rule_id: ev.classified.auto_rule_id,
                        auto_rule_status: ev.auto_rule_status,
                        model: ev.row.model,
                        user_label: ev.user_label,
                    },
                );
            }
        }
    }

    let mut clusters: Vec<AggregatedRiskCluster> = map.into_values().collect();
    clusters.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| b.hit_count.cmp(&a.hit_count))
            .then_with(|| a.cluster_id.cmp(&b.cluster_id))
    });
    let total_events: u64 = clusters.iter().map(|c| c.hit_count).sum();
    let truncated = raw_cap_hit || clusters.len() > limit;
    clusters.truncate(limit);
    (total_events, truncated, clusters)
}

fn usage_risk_row_from_pg_row(r: &tokio_postgres::Row) -> UsageRiskRow {
    UsageRiskRow {
        request_id: r.get(0),
        created_at: r.get(1),
        model: r.get(2),
        status: r.get(3),
        upstream_status: r.get(4),
        attempt_count: r.get(5),
        via: r.get(6),
        final_state: r.get(7),
        stop_reason: r.get(8),
        error_code: r.get(9),
        error_message: r.get(10),
        upstream_400_message: r.get(11),
        intercept: r.get(12),
        jev_state: r.get(13),
        device_id: r.get(14),
        session_id: r.get(15),
        user_id: r.get(16),
        api_key_id: r.get(17),
    }
}

/// `GET /api/panel/risk/aggregated-logs?since=...&source=...&q=...&limit=...`.
async fn aggregated_logs_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let query = crate::usage::Query::from_meta(&meta);
    let now_ms = d.store.now_ms();
    let now_iso = iso_from_ms(now_ms);

    let since_iso = match query.non_empty("since") {
        Some(raw) => match parse_date_ms(raw) {
            Some(ms) => iso_from_ms(ms),
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_since",
                    "since 参数必须是有效 ISO 时间或时间戳",
                );
            }
        },
        None => shanghai_today_start_iso(now_ms),
    };

    let source = query.non_empty("source").unwrap_or("all");
    if !matches!(
        source,
        "all" | "upstream_400_refusal" | "upstream_400_other" | "tier1" | "tier2" | "tier3"
    ) {
        return err(
            StatusCode::BAD_REQUEST,
            Some("invalid_request_error"),
            "invalid_source",
            "source 参数无效",
        );
    }

    let limit = match query.non_empty("limit") {
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if n > 0 => (n as usize).clamp(1, 300),
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_request_error"),
                    "invalid_limit",
                    "limit 必须是正整数",
                );
            }
        },
        None => 100,
    };
    let q_lower = query
        .non_empty("q")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    let start = std::time::Instant::now();
    let heavy = match d.store.db().heavy().await {
        Ok(c) => c,
        Err(e) => return store_failed(&e),
    };
    let acquired = std::time::Instant::now();
    let pg_rows = match heavy
        .query(
            "SELECT request_id, created_at,
                    COALESCE(NULLIF(requested_model, ''), NULLIF(model, '')) AS model,
                    status, upstream_status, attempt_count, via, final_state,
                    stop_reason, error_code, error_message, upstream_400_message,
                    intercept, jev_state,
                    NULLIF(inbound_device_id, '') AS device_id,
                    COALESCE(NULLIF(session_id, ''), NULLIF(scheduler_session_id, '')) AS session_id,
                    NULLIF(user_id, '') AS user_id,
                    NULLIF(api_key_id, '') AS api_key_id
             FROM usage_logs
             WHERE created_at >= $1
               AND (
                    status = 400
                 OR upstream_status = 400
                 OR via IN ('refusal-guard', 'hard-regex', 'distill-detect', 'jev')
                 OR error_code IN ('refusal_guard', 'policy_blocked', 'distill_blocked')
                 OR jev_state = 'blocked'
                 OR final_state IN ('refusal', 'refusal_guard', 'refusal_device', 'refusal_session', 'refusal_similar', 'policy_blocked', 'distill_blocked')
                 OR stop_reason = 'refusal'
               )
             ORDER BY created_at DESC
             LIMIT $2",
            &[&since_iso, &AGGREGATED_LOGS_ROW_CAP],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => return store_failed(&e),
    };

    let fetched = std::time::Instant::now();
    let row_count = pg_rows.len();
    let raw_cap_hit = row_count as i64 >= AGGREGATED_LOGS_ROW_CAP;
    let mut candidates: Vec<(UsageRiskRow, ClassifiedRiskRow)> = Vec::new();
    let mut user_ids: HashSet<String> = HashSet::new();
    let mut key_ids: HashSet<String> = HashSet::new();
    let mut req_ids: HashSet<String> = HashSet::new();

    for r in pg_rows {
        let row = usage_risk_row_from_pg_row(&r);
        let Some(classified) = classify_risk_usage_row(&row) else {
            continue;
        };
        if !matches_risk_source(classified.stage, source) {
            continue;
        }
        if let Some(uid) = row.user_id.as_deref() {
            user_ids.insert(uid.to_owned());
        }
        if let Some(kid) = row.api_key_id.as_deref() {
            key_ids.insert(kid.to_owned());
        }
        if let Some(rid) = row.request_id.as_deref() {
            req_ids.insert(rid.to_owned());
        }
        candidates.push((row, classified));
    }

    tracing::debug!(
        target: "panel_read",
        operation = "risk_usage_logs",
        rows = row_count,
        matched = candidates.len(),
        pool_us = (acquired - start).as_micros() as u64,
        query_us = (fetched - acquired).as_micros() as u64,
        projection_us = fetched.elapsed().as_micros() as u64,
        "panel read phases"
    );
    if candidates.is_empty() {
        drop(heavy);
        return json(
            StatusCode::OK,
            &ok(json!({
                "since": since_iso,
                "total_events": 0,
                "truncated": false,
                "clusters": [],
            })),
        );
    }

    let enrichment_started = std::time::Instant::now();
    let mut user_names: HashMap<String, String> = HashMap::new();
    if !user_ids.is_empty() {
        let uids: Vec<String> = user_ids.into_iter().collect();
        if let Ok(rows) = heavy
            .query(
                "SELECT id, COALESCE(NULLIF(username, ''), NULLIF(email, ''), id) FROM users WHERE id = ANY($1::text[])",
                &[&uids],
            )
            .await
        {
            for r in rows {
                user_names.insert(r.get(0), r.get(1));
            }
        }
    }

    let mut key_names: HashMap<String, String> = HashMap::new();
    if !key_ids.is_empty() {
        let kids: Vec<String> = key_ids.into_iter().collect();
        if let Ok(rows) = heavy
            .query(
                "SELECT id, COALESCE(NULLIF(name, ''), id) FROM api_keys WHERE id = ANY($1::text[])",
                &[&kids],
            )
            .await
        {
            for r in rows {
                key_names.insert(r.get(0), r.get(1));
            }
        }
    }

    let mut evidence_previews: HashMap<String, String> = HashMap::new();
    if !req_ids.is_empty() {
        let rids: Vec<String> = req_ids.into_iter().collect();
        if let Ok(rows) = heavy
            .query(
                "SELECT request_id, summary_json, debug_json FROM refusal_evidence_logs WHERE request_id = ANY($1::text[])",
                &[&rids],
            )
            .await
        {
            for r in rows {
                let rid: String = r.get(0);
                let s: Option<String> = r.get(1);
                let dbg: Option<String> = r.get(2);
                if let Some(p) = extract_evidence_preview(s.as_deref(), dbg.as_deref()) {
                    evidence_previews.insert(rid, p);
                }
            }
        }
    }
    drop(heavy);

    let device_blocks = match d.store.refusal_device_blocks().list(None).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let session_blocks = match d.store.refusal_session_blocks().list(None).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let guards = match d.store.refusal_guards().list(None).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let cooldowns = d
        .store
        .policy_device_cooldowns()
        .list_active(None)
        .await
        .unwrap_or_default();
    let dynamic_rules = match load_dynamic_rules(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };

    let projection_started = std::time::Instant::now();
    let mut device_ban_by_key = HashMap::new();
    let mut session_ban_by_key = HashMap::new();
    for rec in device_blocks {
        if rec.subject_kind == "session" {
            let k1 = rec.device_id.clone();
            let k2 = rec.session_id.clone().unwrap_or_default();
            let k3 = rec.identity_value.clone();
            session_ban_by_key.insert(k1, rec.clone());
            if !k2.is_empty() {
                session_ban_by_key.insert(k2, rec.clone());
            }
            if !k3.is_empty() {
                session_ban_by_key.insert(k3, rec);
            }
        } else {
            let k1 = rec.device_id.clone();
            let k2 = rec.identity_value.clone();
            device_ban_by_key.insert(k1, rec.clone());
            if !k2.is_empty() {
                device_ban_by_key.insert(k2, rec);
            }
        }
    }
    let mut perm_session_by_id = HashMap::new();
    for rec in session_blocks {
        perm_session_by_id.insert(rec.session_id.clone(), rec);
    }
    let mut guard_preview_by_req = HashMap::new();
    for g in guards {
        if let (Some(rid), Some(prev)) = (g.source_request_id, g.preview) {
            if !rid.is_empty() && !prev.is_empty() {
                guard_preview_by_req.insert(rid, truncate_chars(&prev, 160));
            }
        }
    }
    let mut cooldown_by_dev = HashMap::new();
    for cd in cooldowns {
        cooldown_by_dev.insert(cd.device_id.clone(), cd);
    }
    let mut dyn_by_id = HashMap::new();
    for dr in dynamic_rules {
        dyn_by_id.insert(dr.rule_id.clone(), dr);
    }

    let mut enriched = Vec::with_capacity(candidates.len());
    for (row, classified) in candidates {
        let principal =
            canonical_principal_from_ids(row.user_id.as_deref(), row.api_key_id.as_deref());

        let user_label = row
            .user_id
            .as_deref()
            .and_then(|uid| user_names.get(uid).cloned())
            .or_else(|| {
                row.api_key_id
                    .as_deref()
                    .and_then(|kid| key_names.get(kid).cloned())
            })
            .or_else(|| row.user_id.clone())
            .or_else(|| row.api_key_id.clone());

        let device_ban = row.device_id.as_deref().and_then(|dev| {
            let hashed = risk_subject_key_for(&principal, "device", dev);
            if let Some(rec) = hashed
                .as_deref()
                .and_then(|k| device_ban_by_key.get(k))
                .or_else(|| device_ban_by_key.get(dev))
            {
                let exp = rec
                    .expires_at
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let active = exp.as_deref().is_none_or(|e| e > now_iso.as_str());
                let tier_label = if exp.is_none() {
                    Some("永久封禁".to_owned())
                } else {
                    Some(format!("L{}", rec.violations.max(1)))
                };
                return Some(AggregatedDeviceBanState {
                    active,
                    subject_key: Some(rec.device_id.clone()),
                    violations: rec.violations,
                    tier_label,
                    expires_at: exp,
                    reason: rec.reason.clone(),
                });
            }
            if let Some(cd) = hashed
                .as_deref()
                .and_then(|k| cooldown_by_dev.get(k))
                .or_else(|| cooldown_by_dev.get(dev))
            {
                let active = cd.cooldown_expires_at.as_str() > now_iso.as_str();
                return Some(AggregatedDeviceBanState {
                    active,
                    subject_key: Some(cd.device_id.clone()),
                    violations: cd.strike_count.max(1),
                    tier_label: Some("冷却中".to_owned()),
                    expires_at: Some(cd.cooldown_expires_at.clone()),
                    reason: cd.last_reason.clone().or_else(|| cd.last_category.clone()),
                });
            }
            None
        });

        let session_ban = row.session_id.as_deref().and_then(|sess| {
            if let Some(perm) = perm_session_by_id.get(sess) {
                return Some(AggregatedSessionBanState {
                    active: true,
                    expires_at: None,
                    reason: perm.reason.clone(),
                });
            }
            let hashed = risk_subject_key_for(&principal, "session", sess);
            if let Some(rec) = hashed
                .as_deref()
                .and_then(|k| session_ban_by_key.get(k))
                .or_else(|| session_ban_by_key.get(sess))
            {
                let exp = rec
                    .expires_at
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let active = exp.as_deref().is_none_or(|e| e > now_iso.as_str());
                return Some(AggregatedSessionBanState {
                    active,
                    expires_at: exp,
                    reason: rec.reason.clone(),
                });
            }
            None
        });

        let dyn_rule = classified
            .auto_rule_id
            .as_deref()
            .and_then(|rid| dyn_by_id.get(rid));
        let auto_rule_status = dyn_rule.map(|dr| dr.status.clone());

        let content_preview = row
            .request_id
            .as_deref()
            .and_then(|rid| guard_preview_by_req.get(rid).cloned())
            .or_else(|| {
                row.session_id
                    .as_deref()
                    .and_then(|sid| perm_session_by_id.get(sid))
                    .and_then(|sb| sb.preview.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, 160))
            })
            .or_else(|| {
                dyn_rule
                    .and_then(|dr| dr.sample_preview.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, 160))
            })
            .or_else(|| {
                row.request_id
                    .as_deref()
                    .and_then(|rid| evidence_previews.get(rid).cloned())
            });

        let upstream_error_message = row
            .upstream_400_message
            .clone()
            .filter(|s| !s.trim().is_empty());
        let ban_reason = row
            .error_message
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| upstream_error_message.clone());

        let ev = EnrichedRiskEvent {
            row,
            classified,
            ban_reason,
            upstream_error_message,
            content_preview,
            device_ban,
            session_ban,
            auto_rule_status,
            user_label,
        };
        if event_matches_query(&ev, &q_lower) {
            enriched.push(ev);
        }
    }

    let cluster_started = std::time::Instant::now();
    let (total_events, truncated, clusters) = aggregate_risk_clusters(enriched, limit, raw_cap_hit);
    tracing::debug!(
        target: "panel_read",
        operation = "risk_clusters",
        enrichment_us = (projection_started - enrichment_started).as_micros() as u64,
        projection_us = (cluster_started - projection_started).as_micros() as u64,
        cluster_us = cluster_started.elapsed().as_micros() as u64,
        "panel read phases"
    );
    json(
        StatusCode::OK,
        &ok(json!({
            "since": since_iso,
            "total_events": total_events,
            "truncated": truncated,
            "clusters": clusters,
        })),
    )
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

fn configured_jev_keys(
    cfg: &JevConfig,
    health: &[TargetSnapshot],
    builtin_safe_jev_key: Option<&str>,
) -> Vec<ConfiguredJevKey> {
    if cfg.provider == SAFE_JEV_PROVIDER {
        let Some(key) = builtin_safe_jev_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            return Vec::new();
        };
        let u16_base: Vec<u16> = SAFE_JEV_DEFAULT_BASE_URL.encode_utf16().collect();
        let target = JudgeTarget {
            url: String::from_utf16_lossy(&decision_url(&u16_base)),
            api_key: key.to_owned(),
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
        return vec![ConfiguredJevKey {
            number: 1,
            masked_key: "内置密钥".to_owned(),
            key_fingerprint: fp,
            retired,
            paused_reason,
            seconds_left: snap.and_then(|s| s.seconds_left),
        }];
    }
    configured_jev_endpoints(cfg, health)
        .into_iter()
        .flat_map(|(_, keys)| keys)
        .collect()
}

fn configured_jev_endpoints(
    cfg: &JevConfig,
    health: &[TargetSnapshot],
) -> Vec<(String, Vec<ConfiguredJevKey>)> {
    if cfg.provider == SAFE_JEV_PROVIDER {
        return Vec::new();
    }
    configured_jev_endpoints_for(&cfg.base_url, &cfg.api_keys, health)
}

fn configured_jev_endpoints_for(
    base_url: &[u16],
    api_keys: &[Vec<u16>],
    health: &[TargetSnapshot],
) -> Vec<(String, Vec<ConfiguredJevKey>)> {
    let primary_base = String::from_utf16_lossy(base_url);
    let mut groups: Vec<(String, Vec<ConfiguredJevKey>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    let touch = |base: &str,
                 groups: &mut Vec<(String, Vec<ConfiguredJevKey>)>,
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
            groups.push((shown, Vec::new()));
            index.insert(decision.clone(), next);
            next
        };
        Some((idx, decision))
    };

    let _ = touch(&primary_base, &mut groups, &mut index);
    let mut number = 0usize;
    for raw_line in api_keys {
        let (bound_base, api_key) = split_key_line(raw_line);
        let bound_base = String::from_utf16_lossy(&bound_base);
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
        let api_key = String::from_utf16_lossy(&api_key);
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
        groups[group_idx].1.push(ConfiguredJevKey {
            number,
            masked_key: mask_jev_key(&api_key),
            key_fingerprint: fp,
            retired,
            paused_reason,
            seconds_left: snap.and_then(|s| s.seconds_left),
        });
    }
    groups
}

/// `withJevEndpointStatus(publicJevConfig(config)).endpoints` (panel-routes.mjs:1827): the
/// settings page's per-address saved keys with their live pause and latest usage status.
fn jev_endpoints_value(
    endpoints: &[(String, Vec<ConfiguredJevKey>)],
    stats: &vm2_store::repos::jev_usage::JevKeyUsageStats,
) -> Value {
    Value::Array(
        endpoints
            .iter()
            .map(|(base_url, keys)| {
                let keys: Vec<Value> = keys
                    .iter()
                    .map(|k| {
                        let last = stats.latest.get(&k.key_fingerprint);
                        json!({
                            "number": k.number,
                            "masked_key": k.masked_key,
                            "key_fingerprint": k.key_fingerprint,
                            "retired": k.retired,
                            "paused_reason": k.paused_reason,
                            "seconds_left": k.seconds_left,
                            "status": latest_jev_key_status(last, k.paused_reason, k.retired),
                            "last_http_status": last.and_then(|v| v.http_status),
                        })
                    })
                    .collect();
                json!({ "base_url": base_url, "keys": keys })
            })
            .collect(),
    )
}

/// Add `endpoints` (saved keys and their status) to a `publicJevConfig` object. Like Node, the
/// usage lookup is best effort: without it a key's status comes from its pause alone.
async fn with_jev_endpoints(
    d: &P5Deps,
    cfg: &vm2_jscompat::json::Value,
    out: &mut Map<String, Value>,
) {
    let health = d.jev.as_ref().map(|j| j.health()).unwrap_or_default();
    let endpoints = configured_jev_endpoints(&JevConfig::from_normalized(cfg), &health);
    let profiles = provider_profiles_from_normalized(cfg);
    let profile_endpoints: Vec<_> = profiles
        .iter()
        .map(|(pid, prof)| {
            (
                *pid,
                configured_jev_endpoints_for(&prof.base_url, &prof.api_keys, &health),
            )
        })
        .collect();
    let mut seen = HashSet::new();
    let fps: Vec<String> = endpoints
        .iter()
        .chain(profile_endpoints.iter().flat_map(|(_, eps)| eps.iter()))
        .flat_map(|(_, keys)| keys.iter().map(|k| k.key_fingerprint.clone()))
        .filter(|fp| !fp.is_empty() && seen.insert(fp.clone()))
        .collect();
    let stats = d
        .store
        .jev_usage()
        .key_usage_stats(&fps)
        .await
        .unwrap_or_default();
    out.insert("endpoints".into(), jev_endpoints_value(&endpoints, &stats));
    if let Some(Value::Object(prof_map)) = out.get_mut("provider_profiles") {
        for (pid, eps) in profile_endpoints {
            if let Some(Value::Object(entry)) = prof_map.get_mut(pid) {
                entry.insert("endpoints".into(), jev_endpoints_value(&eps, &stats));
            }
        }
    }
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
    let configured = configured_jev_keys(
        &cfg,
        &health,
        d.jev_builtins.safe_jev_builtin_api_key.as_deref(),
    );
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
    let envs: Vec<vm2_jscompat::json::Value> =
        d.scope_vms.gemini_envs().await.iter().map(to_js).collect();
    let inv = vm2_review::jev::scope::build_scope_inventory(&vms, &selected, &envs);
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

async fn with_safe_jev_runtime(d: &P5Deps, out: &mut Map<String, Value>) {
    let stats = d
        .jev
        .as_ref()
        .map(|j| j.safe_jev_feedback_stats())
        .unwrap_or_default();
    let health = d.jev.as_ref().map(|j| j.health()).unwrap_or_default();
    let builtin_fp = d
        .jev_builtins
        .safe_jev_builtin_api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| {
            let u16_base: Vec<u16> = SAFE_JEV_DEFAULT_BASE_URL.encode_utf16().collect();
            JudgeTarget {
                url: String::from_utf16_lossy(&decision_url(&u16_base)),
                api_key: k.to_owned(),
            }
            .fingerprint()
        });
    let mut invalid_status: Option<i32> = None;
    if let Some(snap) = health.iter().find(|s| {
        s.label == "jevtest.tersemind.cn (builtin)"
            || builtin_fp
                .as_deref()
                .is_some_and(|fp| !fp.is_empty() && s.fingerprint == fp)
    }) {
        if snap.state == TargetState::Retired
            && let Some(code @ (401 | 403)) = snap.retired_reason
        {
            invalid_status = Some(i32::from(code));
        }
    }
    if invalid_status.is_none()
        && let Some(fp) = builtin_fp.as_deref().filter(|s| !s.is_empty())
        && let Ok(usage_stats) = d.store.jev_usage().key_usage_stats(&[fp.to_owned()]).await
        && let Some(last) = usage_stats.latest.get(fp)
        && last.outcome != "success"
        && let Some(code @ (401 | 403)) = last.http_status
    {
        invalid_status = Some(code);
    }
    let builtin_key_invalid = invalid_status.is_some();
    let builtin_key_error_message =
        invalid_status.map(|code| format!("Safe-JEV 内置密钥已失效（HTTP {code}），请升级版本"));

    if let Some(Value::Object(sj)) = out.get_mut("safe_jev") {
        sj.insert("builtin_key_invalid".into(), json!(builtin_key_invalid));
        sj.insert("builtin_key_http_status".into(), json!(invalid_status));
        sj.insert(
            "builtin_key_error_message".into(),
            json!(builtin_key_error_message),
        );
        sj.insert(
            "stats".into(),
            json!({
                "sent": stats.sent,
                "failed": stats.failed,
                "dropped": stats.dropped,
                "queued": stats.queued,
            }),
        );
    }
}

pub async fn jev_intercept_snapshot(d: &P5Deps) -> vm2_store::Result<Value> {
    let stored = stored_jev(d).await?;
    let cfg = read_jev_config(&d.jev_builtins, stored.as_ref());
    let public = from_js(&public_jev_config(&d.jev_builtins, stored.as_ref()));
    let mut out = match public {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    with_safe_jev_runtime(d, &mut out).await;
    with_jev_endpoints(d, &cfg, &mut out).await;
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
            with_safe_jev_runtime(&d, &mut out).await;
            with_jev_endpoints(&d, &stored, &mut out).await;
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

fn resolve_jev_models_key(
    normalized: &vm2_jscompat::json::Value,
    req_provider: &str,
    base_url: &str,
    typed_key: &str,
) -> Result<String, &'static str> {
    let provider_opt = if req_provider.trim().is_empty() {
        None
    } else {
        Some(
            known_provider_id(req_provider)
                .ok_or("provider 只能是 jev、laya、modernbert、safe_jev")?,
        )
    };
    if provider_opt == Some(SAFE_JEV_PROVIDER) {
        return Ok(String::new());
    }
    if let Some(pid) = provider_opt {
        validate_provider_target_url(pid, base_url)?;
    }
    if typed_key.is_empty() {
        return Ok(saved_keys_for_base_url(normalized, provider_opt, base_url)
            .into_iter()
            .next()
            .unwrap_or_default());
    }
    let units: Vec<u16> = typed_key.encode_utf16().collect();
    let (bound, key) = split_key_line(&units);
    if !bound.is_empty() {
        let bound_str = String::from_utf16_lossy(&bound);
        if let Some(pid) = provider_opt {
            validate_provider_target_url(pid, &bound_str)?;
        } else if !base_url.trim().is_empty()
            && is_safe_jev_url(base_url) != is_safe_jev_url(&bound_str)
        {
            return Err("同一组地址不能混用 Safe-JEV 与其他 JEV 服务商，请分开配置");
        }
        return Ok(String::from_utf16_lossy(&key));
    }
    Ok(typed_key.to_owned())
}

async fn jev_models(State(state): State<PanelState>, body: Body) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let current = match jev_intercept_snapshot(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let req_provider = body_text(&body, "provider");
    let effective_provider = if req_provider.is_empty() {
        body_text(&current, "provider")
    } else {
        req_provider.clone()
    };
    if effective_provider == SAFE_JEV_PROVIDER {
        return json(
            StatusCode::OK,
            &ok(json!({
                "models": [SAFE_JEV_DEFAULT_MODEL],
                "url": format!("{SAFE_JEV_DEFAULT_BASE_URL}/v1/models"),
            })),
        );
    }
    let typed_key = body_text(&body, "api_key");
    let stored = match stored_jev(&d).await {
        Ok(v) => v,
        Err(e) => return store_failed(&e),
    };
    let normalized = read_jev_config(&d.jev_builtins, stored.as_ref());
    let base_url = {
        let typed = body_text(&body, "base_url");
        if !typed.is_empty() {
            typed
        } else if let Some(pid) = known_provider_id(&req_provider) {
            let cfg = JevConfig::from_normalized(&normalized);
            if cfg.provider == pid {
                String::from_utf16_lossy(&cfg.base_url)
            } else {
                provider_profiles_from_normalized(&normalized)
                    .into_iter()
                    .find(|(saved_pid, _)| *saved_pid == pid)
                    .map(|(_, p)| String::from_utf16_lossy(&p.base_url))
                    .unwrap_or_default()
            }
        } else {
            body_text(&current, "base_url")
        }
    };
    let api_key = match resolve_jev_models_key(&normalized, &req_provider, &base_url, &typed_key) {
        Ok(k) => k,
        Err(msg) => {
            return err(
                StatusCode::BAD_REQUEST,
                Some("invalid_request_error"),
                "invalid_jev_intercept",
                msg,
            );
        }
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
/// Tries `config/distill-rules.json` then legacy `src/config/distill-rules.json` (skipping
/// unreadable/malformed files so panel matches `Vm2RiskEngine` / `RiskSnapshotStore`).
fn load_distill(d: &P5Deps) -> vm2_review::distill::DistillRules {
    let factory = d
        .distill_factory
        .clone()
        .unwrap_or_else(vm2_review::distill::DistillRules::blank);
    let primary = d.config_root.join("config").join("distill-rules.json");
    let legacy = d
        .config_root
        .join("src")
        .join("config")
        .join("distill-rules.json");
    let raw = [primary, legacy].into_iter().find_map(|path| {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| vm2_jscompat::json::parse(&t).ok())
    });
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
            &ok(
                json!({ "items": items, "stats": (store.stats)(), "config": store.effective_config() }),
            ),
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
    let cfg_days = store.effective_config()["pin_days"]
        .as_f64()
        .unwrap_or(60.0);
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
    let max = (store.effective_config()["max_body_mb"]
        .as_f64()
        .unwrap_or(64.0)
        * 4.0)
        .max(128.0) as u64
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
            "jev-only-key" => "单 Key 仅豁免 JEV".into(),
            "regex" => "正则未命中".into(),
            "fail-open" => "模型故障放行".into(),
            "user-empty" => "无用户输入豁免".into(),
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
    use vm2_review::jev::health::JudgeHealth;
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
        let live = JudgeHealth::new();
        live.configure(std::slice::from_ref(&t_beta), true);
        let start = 1_700_000_000_000;
        live.mark_retired(&t_beta, 529, start);
        let health = live.snapshot_at(start + 1_001);
        let keys = configured_jev_keys(&cfg, &health, None);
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

        // `GET /api/panel/jev-intercept` `endpoints`: the settings page's saved keys per address.
        let endpoints = jev_endpoints_value(
            &configured_jev_endpoints(&cfg, &health),
            &JevKeyUsageStats::default(),
        );
        assert_eq!(endpoints[0]["base_url"], "https://api.typesafe.ai");
        assert_eq!(endpoints[0]["keys"][1]["masked_key"], "demo********3333");
        assert_eq!(endpoints[1]["base_url"], "https://judge-2.example");
        assert_eq!(endpoints[1]["keys"][0]["paused_reason"], "overloaded");
        assert_eq!(endpoints[1]["keys"][0]["status"], "cooling");
        assert_eq!(endpoints[1]["keys"][0]["seconds_left"], 29);
        assert_eq!(endpoints[2]["base_url"], "https://keyless.example");
        assert_eq!(endpoints[2]["keys"], json!([]));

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
        assert_eq!(merged[2]["seconds_left"], 29);
        assert!(merged[0]["seconds_left"].is_null());

        let at = |ms| configured_jev_keys(&cfg, &live.snapshot_at(start + ms), None).remove(2);
        assert_eq!(at(29_999).seconds_left, Some(1));
        assert_eq!(at(30_000).seconds_left, None);
        assert!(!at(30_000).retired);
        live.mark_retired(&t_beta, 429, start + 30_000);
        assert_eq!(at(30_000).seconds_left, Some(60));
        live.mark_retired(&t_beta, 401, start + 30_001);
        assert_eq!(at(30_001).paused_reason, Some("auth"));
        assert_eq!(at(30_001).seconds_left, None);

        // Safe-JEV never exposes builtin key characters in configured_jev_keys or endpoints.
        let sj_builtins = JevBuiltins::fallback_graceful()
            .with_safe_jev_builtin_api_key(Some("sk-fake-builtin-secret-9999"));
        let sj_raw = to_js(&json!({
            "enabled": true,
            "provider": "safe_jev",
            "safe_jev": {
                "consent_accepted": true,
                "consent_version": "safe-jev-test-v2"
            }
        }));
        let sj_cfg = JevConfig::from_normalized(&read_jev_config(&sj_builtins, Some(&sj_raw)));
        assert!(configured_jev_endpoints(&sj_cfg, &[]).is_empty());
        let sj_keys = configured_jev_keys(
            &sj_cfg,
            &[],
            sj_builtins.safe_jev_builtin_api_key.as_deref(),
        );
        assert_eq!(sj_keys.len(), 1);
        assert_eq!(sj_keys[0].masked_key, "内置密钥");
        assert!(!sj_keys[0].masked_key.contains("9999"));

        let mixed_raw = to_js(&json!({
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": [
                "demo-key-alpha-1111",
                "https://jevtest.tersemind.cn sk-safejev-secret-9999"
            ]
        }));
        let mixed_public = from_js(&public_jev_config(&builtins, Some(&mixed_raw)));
        assert_eq!(mixed_public["provider"], "jev");
        assert_eq!(mixed_public["enabled"], true);
        assert_eq!(
            mixed_public["legacy_mixed_notice"]["active_provider"],
            "jev"
        );
        assert_eq!(
            mixed_public["legacy_mixed_notice"]["separated_provider"],
            "safe_jev"
        );
        let mixed_norm = read_jev_config(&builtins, Some(&mixed_raw));
        let profiles = provider_profiles_from_normalized(&mixed_norm);
        assert!(
            profiles.iter().all(|(pid, _)| *pid != "safe_jev"),
            "legacy Safe-JEV keys must be discarded, not kept in provider_profiles"
        );

        let both_saved = to_js(&json!({
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-typesafe-secret"],
            "provider_profiles": {
                "laya": {
                    "base_url": "http://127.0.0.1:8000",
                    "api_keys": ["sk-laya-secret"],
                    "model": ""
                }
            }
        }));
        let both_norm = read_jev_config(&builtins, Some(&both_saved));
        assert_eq!(
            resolve_jev_models_key(&both_norm, "jev", "https://api.typesafe.ai", "").unwrap(),
            "sk-typesafe-secret"
        );
        assert_eq!(
            resolve_jev_models_key(&both_norm, "safe_jev", "https://jevtest.tersemind.cn", "")
                .unwrap(),
            ""
        );
        assert_eq!(
            resolve_jev_models_key(&both_norm, "modernbert", "http://127.0.0.1:8000", "").unwrap(),
            ""
        );
        assert_eq!(
            resolve_jev_models_key(&both_norm, "jev", "https://other.example.com", "").unwrap(),
            ""
        );
        assert!(
            resolve_jev_models_key(&both_norm, "bogus", "https://api.typesafe.ai", "").is_err()
        );
        assert!(
            resolve_jev_models_key(&both_norm, "jev", "https://jevtest.tersemind.cn", "").is_err()
        );
        assert!(
            resolve_jev_models_key(
                &both_norm,
                "jev",
                "https://api.typesafe.ai",
                "https://jevtest.tersemind.cn sk-sj"
            )
            .is_err()
        );
        assert!(
            resolve_jev_models_key(
                &both_norm,
                "",
                "https://api.typesafe.ai",
                "https://jevtest.tersemind.cn sk-sj"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod phase3_risk_panel_tests {
    use super::*;

    fn base_usage_row() -> UsageRiskRow {
        UsageRiskRow {
            request_id: Some("req_test_001".to_owned()),
            created_at: "2026-12-18T10:00:00.000Z".to_owned(),
            model: Some("claude-sonnet-4-6".to_owned()),
            status: Some(400),
            upstream_status: None,
            attempt_count: Some(0),
            via: None,
            final_state: None,
            stop_reason: None,
            error_code: None,
            error_message: None,
            upstream_400_message: None,
            intercept: None,
            jev_state: None,
            device_id: Some("dev_1".to_owned()),
            session_id: Some("sess_1".to_owned()),
            user_id: Some("u_1".to_owned()),
            api_key_id: Some("k_1".to_owned()),
        }
    }

    #[test]
    fn shanghai_today_start_iso_uses_utc_plus_8_midnight() {
        // 2026-12-18T15:00:00Z = 2026-12-18 23:00:00+08:00 -> 2026-12-17T16:00:00.000Z
        let ms_before = parse_date_ms("2026-12-18T15:00:00.000Z").unwrap();
        assert_eq!(
            shanghai_today_start_iso(ms_before),
            "2026-12-17T16:00:00.000Z"
        );
        // 2026-12-18T16:30:00Z = 2026-12-19 00:30:00+08:00 -> 2026-12-18T16:00:00.000Z
        let ms_after = parse_date_ms("2026-12-18T16:30:00.000Z").unwrap();
        assert_eq!(
            shanghai_today_start_iso(ms_after),
            "2026-12-18T16:00:00.000Z"
        );
    }

    #[test]
    fn parse_duration_minutes_handles_permanent_timed_and_invalid() {
        assert_eq!(parse_duration_minutes(None), Ok(None));
        assert_eq!(parse_duration_minutes(Some(&Value::Null)), Ok(None));
        assert_eq!(parse_duration_minutes(Some(&json!(0))), Ok(None));
        assert_eq!(parse_duration_minutes(Some(&json!(15))), Ok(Some(15)));
        assert_eq!(
            parse_duration_minutes(Some(&json!(999_999))),
            Ok(Some(MAX_MANUAL_BAN_MINUTES))
        );
        assert!(parse_duration_minutes(Some(&json!(-5))).is_err());
        assert!(parse_duration_minutes(Some(&json!(true))).is_err());
    }

    #[test]
    fn classify_risk_usage_row_covers_all_six_stages_and_skips_traffic_guard() {
        let mut r1 = base_usage_row();
        r1.via = Some("refusal-guard".to_owned());
        r1.error_code = Some("refusal_guard".to_owned());
        r1.final_state = Some("refusal_device".to_owned());
        let c1 = classify_risk_usage_row(&r1).unwrap();
        assert_eq!(c1.stage, "tier1_refusal");
        assert_eq!(c1.category, "device_block");

        let mut r2 = base_usage_row();
        r2.via = Some("hard-regex".to_owned());
        r2.error_code = Some("policy_blocked".to_owned());
        r2.error_message = Some("请求被协议拦截: 提示词注入".to_owned());
        let c2 = classify_risk_usage_row(&r2).unwrap();
        assert_eq!(c2.stage, "tier2_hard");

        let mut r2_auto = base_usage_row();
        r2_auto.via = Some("distill-detect".to_owned());
        r2_auto.error_code = Some("distill_blocked".to_owned());
        r2_auto.error_message = Some("不允许蒸馏: auto_distill (dyn_abc123)".to_owned());
        let c2a = classify_risk_usage_row(&r2_auto).unwrap();
        assert_eq!(c2a.stage, "tier2_auto");
        assert_eq!(c2a.category, "distill");
        assert_eq!(c2a.auto_rule_id.as_deref(), Some("dyn_abc123"));

        let mut r3 = base_usage_row();
        r3.via = Some("jev".to_owned());
        r3.error_code = Some("policy_blocked".to_owned());
        r3.error_message = Some("请求被协议拦截: malicious".to_owned());
        let c3 = classify_risk_usage_row(&r3).unwrap();
        assert_eq!(c3.stage, "tier3_jev");
        assert_eq!(c3.category, "malicious");

        let mut r4 = base_usage_row();
        r4.via = Some("upstream".to_owned());
        r4.final_state = Some("refusal".to_owned());
        r4.stop_reason = Some("refusal".to_owned());
        r4.upstream_400_message = Some("Usage policy violation".to_owned());
        let c4 = classify_risk_usage_row(&r4).unwrap();
        assert_eq!(c4.stage, "upstream_400_refusal");

        let mut r5 = base_usage_row();
        r5.via = Some("upstream".to_owned());
        r5.final_state = Some("rejected".to_owned());
        r5.attempt_count = Some(1);
        r5.upstream_400_message = Some("Invalid tool_use block".to_owned());
        let c5 = classify_risk_usage_row(&r5).unwrap();
        assert_eq!(c5.stage, "upstream_400_exempt");

        let mut tg = base_usage_row();
        tg.via = Some("traffic-guard".to_owned());
        tg.error_code = Some("duplicate_request_blocked".to_owned());
        tg.stop_reason = Some("refusal".to_owned());
        assert!(classify_risk_usage_row(&tg).is_none());
    }

    #[test]
    fn aggregate_risk_clusters_groups_and_sorts_and_truncates() {
        let mut r_old = base_usage_row();
        r_old.request_id = Some("req_aaaaaaaaaa".to_owned());
        r_old.created_at = "2026-12-18T08:00:00.000Z".to_owned();
        r_old.via = Some("hard-regex".to_owned());
        r_old.error_code = Some("policy_blocked".to_owned());
        r_old.error_message = Some("请求被协议拦截: malicious req_aaaaaaaaaa".to_owned());

        let mut r_new = base_usage_row();
        r_new.request_id = Some("req_bbbbbbbbbb".to_owned());
        r_new.created_at = "2026-12-18T09:00:00.000Z".to_owned();
        r_new.via = Some("hard-regex".to_owned());
        r_new.error_code = Some("policy_blocked".to_owned());
        r_new.error_message = Some("请求被协议拦截: malicious req_bbbbbbbbbb".to_owned());

        let mut r_other = base_usage_row();
        r_other.request_id = Some("req_cccccccccc".to_owned());
        r_other.device_id = Some("dev_2".to_owned());
        r_other.created_at = "2026-12-18T10:00:00.000Z".to_owned();
        r_other.via = Some("jev".to_owned());
        r_other.error_code = Some("policy_blocked".to_owned());
        r_other.error_message = Some("请求被协议拦截: nsfw".to_owned());

        let events = vec![r_old, r_new, r_other]
            .into_iter()
            .map(|row| {
                let classified = classify_risk_usage_row(&row).unwrap();
                let ban_reason = row.error_message.clone();
                EnrichedRiskEvent {
                    row,
                    classified,
                    ban_reason,
                    upstream_error_message: None,
                    content_preview: None,
                    device_ban: None,
                    session_ban: None,
                    auto_rule_status: None,
                    user_label: Some("alice".to_owned()),
                }
            })
            .collect();

        let (total, truncated, clusters) = aggregate_risk_clusters(events, 1, false);
        assert_eq!(total, 3);
        assert!(truncated);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].device_id.as_deref(), Some("dev_2"));
        assert_eq!(clusters[0].stage, "tier3_jev");
    }

    #[test]
    fn normalize_manual_rule_phrases_validates_and_dedups() {
        let ok_phrases = normalize_manual_rule_phrases(&[
            json!("  ignore   previous  "),
            json!("Ignore Previous"),
            json!("越狱"),
        ])
        .unwrap();
        assert_eq!(ok_phrases, vec!["ignore previous", "越狱"]);
        assert!(normalize_manual_rule_phrases(&[json!("a")]).is_err());
        assert!(normalize_manual_rule_phrases(&[]).is_err());
        assert!(make_manual_rule_id("malicious", &ok_phrases).starts_with("dyn_manual_"));
    }

    #[tokio::test]
    async fn pg_dynamic_rules_and_usage_logs_row_deserialization() {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let (client, conn) = tokio_postgres::connect(&base_url, tokio_postgres::NoTls)
            .await
            .expect("connect test pg");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let schema = format!("risk_row_test_{}", std::process::id());
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS \"{schema}\";
                 SET search_path TO \"{schema}\";
                 CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
                     rule_id TEXT PRIMARY KEY,
                     category TEXT NOT NULL,
                     source_kind TEXT NOT NULL,
                     status TEXT NOT NULL DEFAULT 'shadow',
                     phrases_json TEXT NOT NULL,
                     confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
                     distinct_principals INTEGER NOT NULL DEFAULT 1,
                     principal_hashes_json TEXT NOT NULL DEFAULT '[]',
                     source_request_id TEXT,
                     upstream_error_preview TEXT,
                     sample_preview TEXT,
                     hit_count BIGINT NOT NULL DEFAULT 0,
                     shadow_hit_count BIGINT NOT NULL DEFAULT 0,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     promoted_at TEXT,
                     expires_at TEXT
                 );
                 CREATE TABLE IF NOT EXISTS usage_logs (
                     id TEXT PRIMARY KEY,
                     request_id TEXT UNIQUE,
                     created_at TEXT NOT NULL,
                     model TEXT,
                     requested_model TEXT,
                     status INTEGER,
                     upstream_status INTEGER,
                     attempt_count INTEGER,
                     via TEXT,
                     final_state TEXT,
                     stop_reason TEXT,
                     error_code TEXT,
                     error_message TEXT,
                     upstream_400_message TEXT,
                     intercept TEXT,
                     jev_state TEXT,
                     inbound_device_id TEXT,
                     session_id TEXT,
                     scheduler_session_id TEXT,
                     user_id TEXT,
                     api_key_id TEXT
                 );"
            ))
            .await
            .expect("create schema and tables");

        client
            .execute(
                "INSERT INTO risk_dynamic_rules (
                    rule_id, category, source_kind, status, phrases_json,
                    confidence, distinct_principals, hit_count, shadow_hit_count,
                    created_at, updated_at
                 ) VALUES ($1, 'malicious', 'cluster_3a', 'active', '[\"bad phrase\"]', 0.92, 3, 7, 2, '2026-12-18T10:00:00.000Z', '2026-12-18T10:01:00.000Z')",
                &[&"dyn_pg_test_1"],
            )
            .await
            .expect("insert dynamic rule");
        let dyn_row = client
            .query_one(
                "SELECT rule_id, category, source_kind, status, phrases_json,
                        confidence, distinct_principals, source_request_id,
                        upstream_error_preview, sample_preview,
                        hit_count, shadow_hit_count,
                        created_at, updated_at, promoted_at, expires_at
                 FROM risk_dynamic_rules WHERE rule_id = $1",
                &[&"dyn_pg_test_1"],
            )
            .await
            .expect("select dynamic rule");
        let dyn_view = dynamic_rule_from_pg_row(&dyn_row);
        assert_eq!(dyn_view.rule_id, "dyn_pg_test_1");
        assert_eq!(dyn_view.distinct_principals, 3);
        assert_eq!(dyn_view.hit_count, 7);
        assert_eq!(dyn_view.shadow_hit_count, 2);

        client
            .execute(
                "INSERT INTO usage_logs (
                    id, request_id, created_at, model, status, upstream_status, attempt_count,
                    via, final_state, error_code, error_message, inbound_device_id, session_id
                 ) VALUES ('u1', 'req_pg_1', '2026-12-18T10:02:00.000Z', 'claude-sonnet-4-6', 400, 400, 1, 'hard-regex', 'policy_blocked', 'policy_blocked', '请求被协议拦截: auto_malicious (dyn_pg_test_1)', 'dev_pg_1', 'sess_pg_1')",
                &[],
            )
            .await
            .expect("insert usage log");
        let usage_row = client
            .query_one(
                "SELECT request_id, created_at,
                        COALESCE(NULLIF(requested_model, ''), NULLIF(model, '')) AS model,
                        status, upstream_status, attempt_count, via, final_state,
                        stop_reason, error_code, error_message, upstream_400_message,
                        intercept, jev_state,
                        NULLIF(inbound_device_id, '') AS device_id,
                        COALESCE(NULLIF(session_id, ''), NULLIF(scheduler_session_id, '')) AS session_id,
                        NULLIF(user_id, '') AS user_id,
                        NULLIF(api_key_id, '') AS api_key_id
                 FROM usage_logs WHERE request_id = 'req_pg_1'",
                &[],
            )
            .await
            .expect("select usage log");
        let parsed_usage = usage_risk_row_from_pg_row(&usage_row);
        assert_eq!(parsed_usage.status, Some(400));
        assert_eq!(parsed_usage.attempt_count, Some(1));
        assert_eq!(
            classify_risk_usage_row(&parsed_usage).map(|c| c.stage),
            Some("tier2_auto")
        );

        let _ = client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p0_risk_aggregated_logs_and_missing_debug_no_nested_pool_under_cap_4() {
        use crate::config::{Env, PanelConfig};
        use crate::p5::P5Deps;
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use crate::usage::UsageDeps;
        use axum::body::Body;
        use http::{Request, StatusCode};
        use http_body_util::BodyExt as _;
        use std::sync::Arc;
        use std::time::Duration;
        use tower::ServiceExt as _;

        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };

        let schema = format!(
            "p0_conn_panel_{}_{}",
            std::process::id(),
            crate::jscompat_local::now_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!(r#"CREATE SCHEMA "{schema}""#))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(schema_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");

        let opts = gateway_store::PgPoolOptions {
            max_size: 4,
            wait_timeout: Duration::from_secs(2),
            ..gateway_store::PgPoolOptions::default()
        };
        let pool = gateway_store::build_pg_pool_with_options(&schema_url, &opts).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let now_iso = iso_from_ms(store.now_ms());
        {
            let c = pool.get().await.expect("seed conn");
            c.execute(
                "INSERT INTO users (id, email, username, password_hash, role, status)
                 VALUES ('u1', 'u1@test.local', 'u1', 'hash', 'user', 'active')",
                &[],
            )
            .await
            .expect("seed user");
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, user_id, status, created_at)
                 VALUES ('k1', 'key-1', 'sk-test-k1', 'kh-1', 'sk-1', 'u1', 'active', $1)",
                &[&now_iso],
            )
            .await
            .expect("seed key");
            c.execute(
                "INSERT INTO usage_logs (
                    id, request_id, created_at, model, status, upstream_status, attempt_count,
                    via, final_state, error_code, error_message, inbound_device_id, session_id,
                    user_id, api_key_id
                 ) VALUES (
                    'ul-risk-1', 'req-risk-1', $1, 'claude-sonnet-4-6', 400, 400, 1,
                    'hard-regex', 'policy_blocked', 'policy_blocked',
                    '请求被协议拦截: auto_malicious (dyn_test_1)', 'dev-1', 'sess-1', 'u1', 'k1'
                 )",
                &[&now_iso],
            )
            .await
            .expect("seed risk usage log");
            let dbg_json = json!({
                "request_id": "req-ev-dbg-1",
                "created_at": now_iso,
                "status": 400,
                "via": "refusal-guard",
                "api_key_id": "k1",
            })
            .to_string();
            let sum_json = json!({
                "id": "ul-ev-dbg-1",
                "request_id": "req-ev-dbg-1",
                "created_at": now_iso,
                "status": 400,
                "via": "refusal-guard",
                "api_key_id": "k1",
            })
            .to_string();
            c.execute(
                "INSERT INTO refusal_evidence_logs (request_id, summary_json, debug_json, attempts_json, created_at, updated_at)
                 VALUES ('req-ev-dbg-1', $1, $2, '[]', $3, $3)",
                &[&sum_json, &dbg_json, &now_iso],
            )
            .await
            .expect("seed refusal evidence for missing-debug detail");
            c.execute(
                "INSERT INTO refusal_evidence_logs (request_id, summary_json, debug_json, attempts_json, created_at, updated_at)
                 VALUES ('req-risk-1', $1, $2, '[]', $3, $3)",
                &[&sum_json, &dbg_json, &now_iso],
            )
            .await
            .expect("seed refusal evidence for risk row");
        }

        let config = PanelConfig::from_env(Env::from_pairs([
            ("KIN_API_KEY", "sk-p0-conn-master"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-pass-123"),
        ]));
        let usage = Arc::new(UsageDeps::new(store.clone()));
        let risk_store = gateway_store::vm2_risk_repo::Vm2RiskStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            Arc::new(gateway_store::GatewayCache::new(
                gateway_store::GatewayCacheConfig::default(),
            )),
        );
        let risk_index = Arc::new(vm2_risk::index::RiskIndex::default());
        let risk_writer = Arc::new(vm2_risk::writer::RiskWriter::start(risk_store, risk_index));
        let p5 = Arc::new(P5Deps::new(
            store.clone(),
            risk_writer,
            Arc::new(vm2_review::jev::builtins::JevBuiltins::fallback_graceful()),
        ));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .usage(usage)
        .p5(p5)
        .build();
        let app = crate::app::panel_app(state);

        let run_batch = |app: axum::Router, concurrency: usize, since: String| async move {
            let mut set = tokio::task::JoinSet::new();
            for i in 0..concurrency {
                let router = app.clone();
                let uri = if i % 2 == 0 {
                    format!("/api/panel/risk/aggregated-logs?since={since}")
                } else {
                    "/api/panel/request-logs/req-ev-dbg-1".to_owned()
                };
                let is_risk = i % 2 == 0;
                set.spawn(async move {
                    let req = Request::builder()
                        .method("GET")
                        .uri(&uri)
                        .header("authorization", "Bearer sk-p0-conn-master")
                        .body(Body::empty())
                        .unwrap();
                    let res = router.oneshot(req).await.expect("oneshot");
                    let status = res.status();
                    let body = res.into_body().collect().await.unwrap().to_bytes();
                    let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    (is_risk, status, json)
                });
            }
            let mut done = 0usize;
            while let Some(joined) = set.join_next().await {
                let (is_risk, status, json) = joined.expect("task panic");
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "concurrent request (is_risk={is_risk}) failed under pool cap 4: {json}"
                );
                if is_risk {
                    assert_eq!(json["ok"], true);
                    assert_eq!(json["data"]["total_events"], 1);
                } else {
                    assert_eq!(json["ok"], true);
                    assert_eq!(json["item"]["request_id"], "req-ev-dbg-1");
                }
                done += 1;
            }
            assert_eq!(done, concurrency);
        };

        let since = "2020-01-01T00:00:00.000Z".to_owned();
        run_batch(app.clone(), 4, since.clone()).await;
        run_batch(app.clone(), 16, since).await;

        if let Ok(c) = admin.get().await {
            let _ = c
                .batch_execute(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
                .await;
        }
    }
}
