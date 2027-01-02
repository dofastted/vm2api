//! The older offset-paginated log surface: `GET /api/panel/request-logs`, `/request-logs/:id`,
//! `/request-logs/:id/attempts`, `/request-logs/export` (CSV / NDJSON) and `/request-logs/stats`.
//!
//! The export is streamed: rows are fetched in pages of 500 and each page is encoded and sent
//! before the next is read, so memory stays bounded by one page whatever the limit.

use super::RequestMeta;
use super::logs::store_failed;
use super::usage_logs::{PROMPT_TOKENS_SQL, owner_pred_pg};
use crate::auth::AuthContext;
use crate::logview::{self, num, parse_error_details};
use crate::pgrow::{row_json, rows_json};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::{Loader, send_cached_json};
use crate::usage::{
    Query, UsageDeps, is_tenant, logs_owner, tenant_id, unavailable, usage_log_filters,
};
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use bytes::Bytes;
use futures_util::FutureExt;
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio_postgres::types::ToSql;
use vm2_core::errors::class as ec;
use vm2_store::jscompat_local::{
    iso_from_ms, js_trim, json_stringify, math_round, number_value, parse_date_ms,
    string_to_number, to_js_string, to_number, truthy, utf16_prefix,
};
use vm2_store::usage_logs_view::{SessionFilter, build_filter, error_pred};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/request-logs", get(list)),
        (Method::Get, "/api/panel/request-logs/:id", get(detail)),
        (
            Method::Get,
            "/api/panel/request-logs/:id/attempts",
            get(attempts),
        ),
        (Method::Get, "/api/panel/request-logs/export", get(export)),
        (Method::Get, "/api/panel/request-logs/stats", get(stats)),
    ]
}

const EXPORT_PAGE: i64 = 500;
const EXPORT_LIMIT_DEFAULT: i64 = 2000;
const EXPORT_LIMIT_MAX: i64 = 5000;
const EXPORT_SCAN_CAP: i64 = 10_000;
const GEMINI_USAGE_VIA_LIST_SQL: &str = "('craggemini', 'gemini_api_key', 'gemini-images')";

type Params = Vec<Box<dyn ToSql + Sync + Send>>;

fn refs(p: &Params) -> Vec<&(dyn ToSql + Sync)> {
    p.iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

fn deps(state: &PanelState) -> Option<Arc<UsageDeps>> {
    state.usage.clone()
}

/// `Number(v) || fallback`.
fn num_or(v: Option<&str>, fallback: f64) -> f64 {
    let n = v.map(string_to_number).unwrap_or(f64::NAN);
    if n.is_nan() || n == 0.0 { fallback } else { n }
}

/// `new Date(v).toISOString()` (throws on invalid dates: Node answers 500).
fn iso_strict(v: &str) -> Option<String> {
    parse_date_ms(v).map(iso_from_ms)
}

// ------------------------------------------------------------------------------ snapshot

/// `requestLog.snapshot()` (backend fixed to PostgreSQL; no JSONL mirror).
pub async fn snapshot(d: &UsageDeps) -> Value {
    let total_rows = d.total_rows().await;
    let limits = d
        .log_limits
        .get()
        .map(|read| read())
        .unwrap_or_else(|| crate::usage::LogLimits {
            retain_days: 7.0,
            debug_retain_days: 3.0,
            max_mb: 2048.0,
            debug_body_chars: gateway_store::resolve_debug_body_chars(None),
        });
    let pg_log_writer = d
        .pg_log_writer_stats
        .read()
        .as_ref()
        .map(|f| f())
        .unwrap_or(Value::Null);
    json!({
        "mode": d.mode(),
        "retain_days": number_value(limits.retain_days),
        "debug_retain_days": number_value(limits.debug_retain_days),
        "max_mb": number_value(limits.max_mb),
        "debug_body_chars": limits.debug_body_chars,
        "muted_error_classes": d.muted(),
        "recent_normal": 0,
        "backend": "postgres",
        "jsonl_mirror": false,
        "total_rows": total_rows,
        "inflight_count": d.live.inflight_count(d.store.now_ms()),
        "pg_log_writer": pg_log_writer,
    })
}

/// `_mutedExclude(opts)`.
fn muted_exclude(
    d: &UsageDeps,
    error_class: Option<&str>,
    include_muted: bool,
    exclude: Option<&str>,
) -> Option<String> {
    if error_class.is_some_and(|c| !c.is_empty()) || include_muted {
        return None;
    }
    if let Some(e) = exclude.filter(|e| !js_trim(e).is_empty()) {
        return Some(e.to_owned());
    }
    let m = d.muted();
    (!m.is_empty()).then(|| m.join(","))
}

/// `_dropMuted(items, exclude)`.
fn drop_muted(items: Vec<Value>, exclude: Option<&str>) -> Vec<Value> {
    let Some(ex) = exclude else { return items };
    let blocked: Vec<&str> = ex
        .split(',')
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .collect();
    if blocked.is_empty() {
        return items;
    }
    items
        .into_iter()
        .filter(|r| {
            r.get("error_class")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .is_none_or(|c| !blocked.contains(&c))
        })
        .collect()
}

/// `fromRow(row)` + `enrichLogRow`.
pub fn from_row(row: &Value) -> Value {
    let mut o = row.as_object().cloned().unwrap_or_default();
    // `ts: row.created_at` / `ip: row.ip_address`: `undefined` (absent) is dropped by JSON.
    match row.get("created_at") {
        Some(v) => o.insert("ts".into(), v.clone()),
        None => o.shift_remove("ts"),
    };
    match row.get("ip_address") {
        Some(v) => o.insert("ip".into(), v.clone()),
        None => o.shift_remove("ip"),
    };
    o.insert(
        "stream".into(),
        json!(row.get("stream").is_some_and(truthy)),
    );
    let ht = match row.get("has_tools") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => json!(truthy(v)),
    };
    o.insert("has_tools".into(), ht);
    o.insert(
        "upstream_type".into(),
        row.get("upstream_type").cloned().unwrap_or(Value::Null),
    );
    o.insert(
        "error_details".into(),
        parse_error_details(row.get("error_details")),
    );
    ec::enrich_log_row(&Value::Object(o))
}

// ------------------------------------------------------------------------------ list

struct Where {
    parts: Vec<String>,
    params: Params,
}

impl Where {
    fn new() -> Self {
        Self {
            parts: Vec::new(),
            params: Vec::new(),
        }
    }
    fn bind<T: ToSql + Sync + Send + 'static>(&mut self, v: T) -> String {
        self.params.push(Box::new(v));
        format!("${}", self.params.len())
    }
    fn sql(&self) -> String {
        if self.parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.parts.join(" AND "))
        }
    }
    fn owner(&mut self, owner: Option<&str>) {
        if let Some((predicate, id)) = owner_pred_pg(owner, self.params.len() + 1) {
            self.bind(id);
            self.parts.push(predicate);
        }
    }
}

/// `UsageLogsRepo.query(opts)` (PG translation of the SQLite statement).
async fn repo_query(
    d: &UsageDeps,
    q: &Query,
    owner: Option<&str>,
    exclude: Option<&str>,
) -> Result<(Vec<Value>, i64), String> {
    let mut w = Where::new();
    w.owner(owner);
    if let Some(v) = q.non_empty("api_key_id") {
        let p = w.bind(v.to_owned());
        w.parts.push(format!("api_key_id = {p}"));
    }
    if let Some(v) = q.non_empty("vm_id") {
        let s = js_trim(v).to_owned();
        let raw = s
            .strip_prefix("gemini:")
            .map(js_trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        match raw {
            Some(raw) => {
                let a = w.bind(s.clone());
                let b = w.bind(raw);
                w.parts.push(format!(
                    "(vm_id = {a} OR (vm_id = {b} AND LOWER(COALESCE(via, '')) IN {GEMINI_USAGE_VIA_LIST_SQL}))"
                ));
            }
            None => {
                let p = w.bind(s);
                w.parts.push(format!("vm_id = {p}"));
            }
        }
    }
    for (k, col) in [
        ("account_id", "account_id"),
        ("model", "model"),
        ("protocol", "protocol"),
    ] {
        if let Some(v) = q.non_empty(k) {
            let p = w.bind(v.to_owned());
            w.parts.push(format!("{col} = {p}"));
        }
    }
    let error_class = q.non_empty("error_class");
    let mut status = q.non_empty("status").map(str::to_owned);
    if error_class.is_some() && status.is_none() {
        status = Some("error".into());
    }
    if let Some(s) = status {
        if s == "error" {
            w.parts.push(error_pred());
        } else if s == "ok" {
            w.parts.push("(status < 400 AND status IS NOT NULL)".into());
        } else {
            let n = string_to_number(&s);
            let p = if n.is_finite() && n == n.trunc() && n.abs() < 2_147_483_648.0 {
                w.bind(n as i32)
            } else {
                // `Number(status)` is NaN / fractional: never equal to an integer status.
                w.bind(None::<i32>)
            };
            w.parts.push(format!("status = {p}"));
        }
    }
    if error_class.is_none() {
        if let Some(ex) = exclude {
            let sql = ec::exclude_error_class_sql(Some(&json!(ex)));
            if !sql.is_empty() {
                w.parts.push(sql.replace("IFNULL(", "COALESCE("));
            }
        }
    }
    for (k, op) in [("since", ">="), ("until", "<=")] {
        if let Some(v) = q.non_empty(k) {
            let iso = iso_strict(v).ok_or_else(|| "RangeError: Invalid time value".to_owned())?;
            let p = w.bind(iso);
            w.parts.push(format!("created_at {op} {p}"));
        }
    }
    if let Some(v) = q.non_empty("q") {
        let like = format!("%{}%", utf16_prefix(v, 100).to_lowercase());
        let p = w.bind(like);
        w.parts.push(format!(
            "(LOWER(path) LIKE {p} OR LOWER(error_code) LIKE {p} OR LOWER(error_message) LIKE {p} OR LOWER(request_id) LIKE {p} OR LOWER(upstream_type) LIKE {p})"
        ));
    }
    let cond = w.sql();
    let n = num_or(q.get("limit"), 50.0).clamp(1.0, 500.0);
    let off = num_or(q.get("offset"), 0.0).max(0.0);
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    if let Some(ecls) = error_class {
        let scan = 5000f64.min((n + off).max(2000.0)) as i64;
        let pl = w.bind(scan);
        let sql =
            format!("SELECT * FROM usage_logs {cond} ORDER BY created_at DESC, id DESC LIMIT {pl}");
        let rows: Vec<Value> = c
            .query(&sql, &refs(&w.params))
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|r| from_row(&row_json(r)))
            .filter(|r| r.get("error_class").and_then(Value::as_str) == Some(ecls))
            .collect();
        let total = rows.len() as i64;
        let start = (off as usize).min(rows.len());
        let end = (start + n as usize).min(rows.len());
        return Ok((rows[start..end].to_vec(), total));
    }
    let total_sql = format!("SELECT COUNT(*) c FROM usage_logs {cond}");
    let total = c
        .query_one(&total_sql, &refs(&w.params))
        .await
        .map_err(|e| e.to_string())?;
    let total = num(row_json(&total).get("c")) as i64;
    let pn = w.bind(n.trunc() as i64);
    let po = w.bind(off.trunc() as i64);
    let sql = format!(
        "SELECT * FROM usage_logs {cond} ORDER BY created_at DESC, id DESC LIMIT {pn} OFFSET {po}"
    );
    let items = c
        .query(&sql, &refs(&w.params))
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .map(|r| from_row(&row_json(r)))
        .collect();
    Ok((items, total))
}

/// `repo.listDebug({ limit, owner_user_id })`.
async fn repo_list_debug(
    d: &UsageDeps,
    limit: f64,
    owner: Option<&str>,
) -> Result<Vec<Value>, String> {
    let n = num_or(Some(&number_value(limit).to_string()), 20.0).clamp(1.0, 100.0) as i64;
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let rows = match owner.map(js_trim).filter(|id| !id.is_empty()) {
        None => c
            .query("SELECT record_json FROM request_log_debug ORDER BY ts DESC LIMIT $1", &[&n])
            .await,
        Some(id) => {
            if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(id) {
                c.query(
                    "SELECT d.record_json FROM request_log_debug d JOIN usage_logs u ON u.request_id = d.request_id \
                     WHERE u.api_key_id = ANY($1::text[]) \
                     ORDER BY d.ts DESC LIMIT $2",
                    &[&scoped, &n],
                )
                .await
            } else {
                c.query(
                    "SELECT d.record_json FROM request_log_debug d JOIN usage_logs u ON u.request_id = d.request_id \
                     WHERE (u.user_id = $1 OR u.api_key_id IN (SELECT id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL) OR u.vm_owner_user_id = $1) \
                     ORDER BY d.ts DESC LIMIT $2",
                    &[&id, &n],
                )
                .await
            }
        }
    }
    .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<_, Option<String>>(0).ok().flatten())
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| !v.is_null())
        .map(|v| ec::enrich_log_row(&v))
        .collect())
}

async fn list(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let mode = q.non_empty("mode").unwrap_or("normal").to_lowercase();
    let limit_raw = q.non_empty("limit").map(string_to_number).unwrap_or(50.0);
    let owner = logs_owner(&auth, &q);
    let include_muted = q.get("include_muted") == Some("1");
    if mode == "debug" {
        let ecls = q.non_empty("error_class");
        let exclude = muted_exclude(&d, ecls, include_muted, q.non_empty("exclude_error_class"));
        let n = {
            let x = if limit_raw.is_nan() || limit_raw == 0.0 {
                20.0
            } else {
                limit_raw
            };
            x.clamp(1.0, 100.0)
        };
        let fetch = if exclude.is_some() {
            (n * 15.0).min(200.0)
        } else {
            n
        };
        let pool = match repo_list_debug(&d, fetch, owner.as_deref()).await {
            Ok(p) => p,
            Err(e) => return store_failed(&vm2_store::StoreError::Invalid(e)),
        };
        let items: Vec<Value> = match ecls {
            Some(c) => pool
                .into_iter()
                .filter(|r| r.get("error_class").and_then(Value::as_str) == Some(c))
                .collect(),
            None => drop_muted(pool, exclude.as_deref()),
        };
        let items: Vec<Value> = items.into_iter().take(n as usize).collect();
        return json(
            StatusCode::OK,
            &json!({ "ok": true, "mode": "debug", "config": snapshot(&d).await, "items": items }),
        );
    }
    let exclude = muted_exclude(
        &d,
        q.non_empty("error_class"),
        include_muted,
        q.non_empty("exclude_error_class"),
    );
    let (items, total) = match repo_query(&d, &q, owner.as_deref(), exclude.as_deref()).await {
        Ok(r) => r,
        Err(e) => return store_failed(&vm2_store::StoreError::Invalid(e)),
    };
    let items = drop_muted(items, exclude.as_deref());
    let offset_raw = q.non_empty("offset").map(string_to_number).unwrap_or(0.0);
    json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "mode": "normal",
            "config": snapshot(&d).await,
            "items": items,
            "total": total,
            "limit": number_value(limit_raw),
            "offset": number_value(offset_raw),
        }),
    )
}

// ------------------------------------------------------------------------------ detail / attempts

/// `getRefusalEvidence(db, requestId)` → (summary, debug, attempts), reusing an already-checked-out client.
async fn refusal_evidence_on_client(
    c: &tokio_postgres::Client,
    id: &str,
) -> Result<Option<(Value, Value, Vec<Value>)>, String> {
    let row = match c
        .query_opt(
            "SELECT summary_json, debug_json, attempts_json FROM refusal_evidence_logs WHERE request_id = $1",
            &[&id],
        )
        .await
    {
        Ok(r) => r,
        Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let Some(row) = row else { return Ok(None) };
    let parse = |i: usize| -> Value {
        row.try_get::<_, Option<String>>(i)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(Value::Null)
    };
    let obj = |v: Value| {
        if v.is_object() || v.is_array() {
            v
        } else {
            Value::Null
        }
    };
    let attempts = match parse(2) {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    Ok(Some((obj(parse(0)), obj(parse(1)), attempts)))
}

/// `getRefusalEvidence(db, requestId)` → (summary, debug, attempts).
async fn refusal_evidence(
    d: &UsageDeps,
    id: &str,
) -> Result<Option<(Value, Value, Vec<Value>)>, String> {
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    refusal_evidence_on_client(&c, id).await
}

/// `evidenceSummaryBelongsToOwner(db, summaryRow, owner)`, reusing an already-checked-out client.
async fn evidence_belongs_on_client(c: &tokio_postgres::Client, s: &Value, owner: &str) -> bool {
    if !s.is_object() {
        return false;
    }
    let owner = js_trim(owner);
    if owner.is_empty() {
        return true;
    }
    if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(owner) {
        let kid = s
            .get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default();
        return !kid.is_empty() && scoped.iter().any(|k| k == &kid);
    }
    let is = |k: &str| {
        s.get(k)
            .filter(|v| !v.is_null())
            .is_some_and(|v| to_js_string(v) == owner)
    };
    if is("user_id") || is("vm_owner_user_id") {
        return true;
    }
    if let Some(k) = s.get("api_key_id").filter(|v| truthy(v)) {
        if let Ok(Some(_)) = c
            .query_opt(
                "SELECT 1 AS ok FROM api_keys WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL LIMIT 1",
                &[&to_js_string(k), &owner],
            )
            .await
        {
            return true;
        }
    }
    false
}

/// `repo.belongsToOwner(requestId, owner)`, reusing an already-checked-out client.
async fn belongs_to_owner_on_client(
    c: &tokio_postgres::Client,
    id: &str,
    owner: &str,
) -> Result<bool, String> {
    if id.is_empty() {
        return Ok(false);
    }
    let hit = if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(owner) {
        c.query_opt(
            "SELECT 1 AS ok FROM usage_logs WHERE request_id = $1 AND api_key_id = ANY($2::text[]) LIMIT 1",
            &[&id, &scoped],
        )
        .await
        .map_err(|e| e.to_string())?
    } else {
        c.query_opt(
            "SELECT 1 AS ok FROM usage_logs WHERE request_id = $1 AND (user_id = $2 OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = $2 AND deleted_at IS NULL) OR vm_owner_user_id = $2) LIMIT 1",
            &[&id, &owner],
        )
        .await
        .map_err(|e| e.to_string())?
    };
    if hit.is_some() {
        return Ok(true);
    }
    match refusal_evidence_on_client(c, id).await? {
        Some((summary, _, _)) if !summary.is_null() => {
            Ok(evidence_belongs_on_client(c, &summary, owner).await)
        }
        _ => Ok(false),
    }
}

/// `repo.belongsToOwner(requestId, owner)`.
async fn belongs_to_owner(d: &UsageDeps, id: &str, owner: &str) -> Result<bool, String> {
    if id.is_empty() {
        return Ok(false);
    }
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    belongs_to_owner_on_client(&c, id, owner).await
}

/// `requestLog.getDebug(requestId, { owner_user_id })`.
async fn get_debug(d: &UsageDeps, id: &str, owner: Option<&str>) -> Result<Option<Value>, String> {
    if id.is_empty() {
        return Ok(None);
    }
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let mut rec: Option<Value> = None;
    if let Some(r) = c
        .query_opt(
            "SELECT record_json FROM request_log_debug WHERE request_id = $1",
            &[&id],
        )
        .await
        .map_err(|e| e.to_string())?
    {
        let text: Option<String> = r.try_get(0).ok().flatten();
        // `JSON.parse` failure → null (no fallback to the summary row).
        rec = text
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .map(|v| ec::enrich_log_row(&v));
        if rec.is_none() {
            return Ok(None);
        }
    }
    let mut evidence: Option<(Value, Value, Vec<Value>)> = None;
    if rec.is_none() {
        evidence = refusal_evidence_on_client(&c, id).await?;
        if let Some((_, dbg, _)) = &evidence {
            if dbg.is_object() {
                rec = Some(ec::enrich_log_row(dbg));
            }
        }
    }
    if rec.is_none() {
        if let Some(r) = c
            .query_opt("SELECT * FROM usage_logs WHERE request_id = $1", &[&id])
            .await
            .map_err(|e| e.to_string())?
        {
            rec = Some(from_row(&row_json(&r)));
        } else {
            if evidence.is_none() {
                evidence = refusal_evidence_on_client(&c, id).await?;
            }
            if let Some((summary, _, _)) = &evidence {
                if summary.is_object() {
                    rec = Some(from_row(summary));
                }
            }
        }
    }
    let Some(rec) = rec else { return Ok(None) };
    if let Some(o) = owner.filter(|o| !o.is_empty()) {
        if !belongs_to_owner_on_client(&c, id, o).await? {
            return Ok(None);
        }
    }
    Ok(Some(rec))
}

fn not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "message": "debug log not found" } }),
    )
}

/// `p.split('/')[4]` / `.pop()`: the raw (still percent-encoded) path segment.
fn raw_segment(meta: &RequestMeta, idx: usize) -> String {
    meta.path.split('/').nth(idx).unwrap_or("").to_owned()
}

async fn detail(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let owner = tenant_id(&auth);
    match get_debug(&d, &id, owner.as_deref()).await {
        Ok(Some(rec)) => json(StatusCode::OK, &json!({ "ok": true, "item": rec })),
        Ok(None) => not_found(),
        Err(e) => store_failed(&vm2_store::StoreError::Invalid(e)),
    }
}

/// `normalizeAttemptInt(value, { nonNegative })`.
fn attempt_int(v: Option<&Value>, non_negative: bool) -> Value {
    let n = match v {
        None | Some(Value::Null) => return Value::Null,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() => math_round(f),
            _ => return Value::Null,
        },
        Some(Value::String(s)) => {
            let t = js_trim(s);
            let ok = !t.is_empty() && {
                let b = t.strip_prefix('-').unwrap_or(t);
                let (i, f) = b.split_once('.').unwrap_or((b, "0"));
                !i.is_empty()
                    && !f.is_empty()
                    && i.bytes().all(|c| c.is_ascii_digit())
                    && f.bytes().all(|c| c.is_ascii_digit())
            };
            if !ok {
                return Value::Null;
            }
            math_round(string_to_number(t))
        }
        _ => return Value::Null,
    };
    number_value(if non_negative && n < 0.0 { 0.0 } else { n })
}

/// `normalizeCooldownUntilMs(value)`.
fn cooldown_ms(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| number_value(f.trunc()))
            .unwrap_or(Value::Null),
        Some(Value::String(s)) => {
            let t = js_trim(s);
            if t.is_empty() {
                return Value::Null;
            }
            let numeric = {
                let b = t.strip_prefix('-').unwrap_or(t);
                let (i, f) = b.split_once('.').unwrap_or((b, "0"));
                !i.is_empty()
                    && !f.is_empty()
                    && i.bytes().all(|c| c.is_ascii_digit())
                    && f.bytes().all(|c| c.is_ascii_digit())
            };
            if numeric {
                let n = string_to_number(t);
                return if n.is_finite() {
                    number_value(n.trunc())
                } else {
                    Value::Null
                };
            }
            parse_date_ms(t).map(|m| json!(m)).unwrap_or(Value::Null)
        }
        _ => Value::Null,
    }
}

/// `normalizeProviderAttemptId(value)`.
fn provider_attempt_id(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f >= 0.0 && f == f.trunc() && f <= 9_007_199_254_740_991.0 => {
                number_value(f)
            }
            _ => Value::Null,
        },
        Some(Value::String(s)) => {
            let t = js_trim(s);
            if !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit()) {
                let f = string_to_number(t);
                if f <= 9_007_199_254_740_991.0 {
                    return number_value(f);
                }
            }
            Value::Null
        }
        _ => Value::Null,
    }
}

/// `JSON.parse(v)` with `null` on failure / missing.
fn parse_json_text(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(other) => serde_json::from_str(&to_js_string(other)).unwrap_or(Value::Null),
    }
}

/// `rowToAttempt(row)`.
pub fn row_to_attempt(r: &Value) -> Value {
    if r.is_null() {
        return Value::Null;
    }
    let details = parse_json_text(r.get("error_details_json"));
    let upstream_type = match r.get("upstream_type") {
        Some(v) if !v.is_null() => v.clone(),
        _ => details.get("upstream_type").cloned().unwrap_or(Value::Null),
    };
    let committed = match r.get("downstream_committed") {
        Some(Value::Bool(b)) => *b,
        Some(v) => to_number(v) == 1.0,
        None => false,
    };
    let g = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let or_null = |k: &str| {
        r.get(k)
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut o = Map::new();
    o.insert("id".into(), attempt_int(r.get("id"), false));
    o.insert("request_id".into(), g("request_id"));
    o.insert("attempt_no".into(), attempt_int(r.get("attempt_no"), false));
    for k in [
        "vm_id",
        "account_id",
        "model",
        "selection_reason",
        "started_at",
        "completed_at",
    ] {
        o.insert(k.into(), g(k));
    }
    o.insert(
        "upstream_status".into(),
        attempt_int(r.get("upstream_status"), false),
    );
    o.insert("error_scope".into(), g("error_scope"));
    o.insert("error_code".into(), or_null("error_code"));
    o.insert("upstream_type".into(), upstream_type);
    o.insert("error_details".into(), details);
    o.insert("action".into(), g("action"));
    o.insert(
        "cooldown_until".into(),
        cooldown_ms(r.get("cooldown_until")),
    );
    o.insert("downstream_committed".into(), json!(committed));
    o.insert("terminal_state".into(), g("terminal_state"));
    o.insert("usage".into(), parse_json_text(r.get("usage_json")));
    o.insert("hop_request_id".into(), or_null("hop_request_id"));
    o.insert("provider_run_id".into(), or_null("provider_run_id"));
    o.insert("provider_turn_id".into(), or_null("provider_turn_id"));
    o.insert(
        "provider_attempt_id".into(),
        provider_attempt_id(r.get("provider_attempt_id")),
    );
    o.insert("provider_request_id".into(), or_null("provider_request_id"));
    for k in [
        "wait_ms",
        "queue_wait_ms",
        "scheduling_ms",
        "ttft_ms",
        "latency_ms",
    ] {
        o.insert(k.into(), attempt_int(r.get(k), true));
    }
    // Properties JS leaves `undefined` are absent from JSON.stringify.
    o.retain(|k, v| {
        !(v.is_null() && r.get(k).is_none() && UNDEFINED_WHEN_MISSING.contains(&k.as_str()))
    });
    Value::Object(o)
}

/// Fields `rowToAttempt` copies verbatim (`row.x`, no `?? null`): absent → omitted.
const UNDEFINED_WHEN_MISSING: &[&str] = &[
    "request_id",
    "vm_id",
    "account_id",
    "model",
    "selection_reason",
    "started_at",
    "completed_at",
    "error_scope",
    "action",
    "terminal_state",
];

async fn attempts(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let id = raw_segment(&meta, 4);
    if let Some(owner) = tenant_id(&auth) {
        match belongs_to_owner(&d, &id, &owner).await {
            Ok(true) => {}
            Ok(false) => return not_found(),
            Err(e) => return store_failed(&vm2_store::StoreError::Invalid(e)),
        }
    }
    let live: Vec<Value> = match d.store.db().heavy().await {
        Ok(c) => match c
            .query(
                "SELECT * FROM request_attempts WHERE request_id = $1 ORDER BY attempt_no",
                &[&id],
            )
            .await
        {
            Ok(rows) => rows_json(&rows).iter().map(row_to_attempt).collect(),
            Err(e) => return store_failed(&e.into()),
        },
        Err(e) => return store_failed(&e),
    };
    let list = if !live.is_empty() {
        live
    } else {
        match refusal_evidence(&d, &id).await {
            Ok(Some((_, _, a))) => a
                .iter()
                .map(row_to_attempt)
                .filter(|v| !v.is_null())
                .collect(),
            Ok(None) => Vec::new(),
            Err(e) => return store_failed(&vm2_store::StoreError::Invalid(e)),
        }
    };
    json(
        StatusCode::OK,
        &ok(json!({ "request_id": id, "attempts": list })),
    )
}

// ------------------------------------------------------------------------------ export

pub const EXPORT_COLUMNS: [&str; 34] = [
    "ts",
    "request_id",
    "method",
    "path",
    "protocol",
    "status",
    "final_state",
    "via",
    "attempt_count",
    "error_class",
    "error_code",
    "error_message",
    "error_label",
    "upstream_type",
    "error_details",
    "model",
    "vm_id",
    "vm_name",
    "vm_code",
    "account_email",
    "ip",
    "api_key_presented",
    "duration_ms",
    "first_token_ms",
    "first_byte_ms",
    "generation_ms",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "total_cost",
    "actual_cost",
    "api_key_id",
    "api_key_kind",
];

/// `csvCell(v)`.
fn csv_cell(v: Option<&Value>) -> String {
    let s = match v {
        None | Some(Value::Null) => return String::new(),
        Some(Value::String(s)) if s.is_empty() => return String::new(),
        Some(v @ (Value::Object(_) | Value::Array(_))) => json_stringify(v),
        Some(v) => to_js_string(v),
    };
    if s.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn csv_line(row: &Value) -> String {
    EXPORT_COLUMNS
        .iter()
        .map(|k| csv_cell(row.get(*k)))
        .collect::<Vec<_>>()
        .join(",")
}

fn jsonl_line(row: &Value) -> String {
    let mut o = Map::new();
    for k in EXPORT_COLUMNS {
        o.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    json_stringify(&Value::Object(o))
}

/// `exportRow(raw)`.
fn export_row(raw: &Value) -> Value {
    let mut o = raw.as_object().cloned().unwrap_or_default();
    o.insert(
        "model_mismatch".into(),
        logview::effective_model_mismatch(raw),
    );
    o.insert(
        "ts".into(),
        raw.get("created_at").cloned().unwrap_or(Value::Null),
    );
    o.insert(
        "ip".into(),
        raw.get("ip_address").cloned().unwrap_or(Value::Null),
    );
    o.insert(
        "stream".into(),
        json!(raw.get("stream").is_some_and(truthy)),
    );
    let ht = match raw.get("has_tools") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => json!(truthy(v)),
    };
    o.insert("has_tools".into(), ht);
    o.insert(
        "upstream_type".into(),
        raw.get("upstream_type").cloned().unwrap_or(Value::Null),
    );
    o.insert(
        "error_details".into(),
        parse_error_details(raw.get("error_details")),
    );
    ec::enrich_log_row(&Value::Object(o))
}

/// `enrichExportRows(db, items)` for one page.
async fn enrich_export_rows(d: &UsageDeps, items: Vec<Value>) -> Result<Vec<Value>, String> {
    if items.is_empty() {
        return Ok(items);
    }
    let acc = |r: &Value| -> Option<Value> {
        match r.get("final_account_id") {
            Some(v) if truthy(v) => Some(v.clone()),
            _ => r.get("account_id").cloned(),
        }
    };
    let accounts: Vec<Option<Value>> = items.iter().map(acc).collect();
    let ids = logview::NameIds {
        vm_ids: logview::uniq_ids(items.iter().map(|r| r.get("vm_id"))),
        account_ids: logview::uniq_ids(accounts.iter().map(|v| v.as_ref())),
        ..Default::default()
    };
    let names = logview::lookup_names(&d.store, &ids)
        .await
        .map_err(|e| e.to_string())?;
    Ok(items
        .into_iter()
        .zip(accounts)
        .map(|(row, acc)| {
            let acc = acc.filter(truthy).unwrap_or(Value::Null);
            let sv = logview::resolve_log_slot_at(
                row.get("vm_id"),
                Some(&acc),
                &names,
                row.get("created_at"),
            );
            let mut o = row.as_object().cloned().unwrap_or_default();
            o.insert("vm_name".into(), sv.vm_name);
            o.insert("vm_code".into(), sv.vm_code);
            o.insert("account_email".into(), sv.vm_email);
            Value::Object(o)
        })
        .collect())
}

/// One export plan: count, then pages of `SELECT *` that are encoded and streamed.
struct ExportPlan {
    sessions: SessionFilter,
    sql_base: String,
    where_params: Vec<Value>,
    keep_in_rust: bool,
    limit: i64,
    total: i64,
    capped: bool,
}

async fn export(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let csv = q.non_empty("format").unwrap_or("jsonl").to_lowercase() == "csv";
    let mut filters = usage_log_filters(&auth, &q);
    let legacy = |k: &str| q.non_empty(k).map(|s| json!(s)).unwrap_or(Value::Null);
    let legacy_status = q.non_empty("status");
    filters.insert(
        "limit".into(),
        q.non_empty("limit")
            .map(|s| json!(s))
            .unwrap_or(json!(EXPORT_LIMIT_DEFAULT)),
    );
    let pick = |listed: Option<&Value>, fallback: Value| match listed {
        Some(v) if truthy(v) => v.clone(),
        _ => fallback,
    };
    filters.insert(
        "key_id".into(),
        pick(filters.get("key_id"), legacy("api_key_id")),
    );
    filters.insert(
        "start_time".into(),
        pick(filters.get("start_time"), legacy("since")),
    );
    filters.insert(
        "end_time".into(),
        pick(filters.get("end_time"), legacy("until")),
    );
    let numeric_status = legacy_status
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .map(|s| json!(s))
        .unwrap_or(Value::Null);
    filters.insert(
        "status_code".into(),
        pick(filters.get("status_code"), numeric_status),
    );
    filters.insert("errors_only".into(), json!(legacy_status == Some("error")));

    let plan = match plan_export(&d, &filters).await {
        Ok(p) => p,
        Err(e) => return store_failed(&vm2_store::StoreError::Invalid(e)),
    };
    let stamp = {
        let iso = iso_from_ms(d.store.now_ms());
        iso.get(..19).unwrap_or(&iso).replace([':', 'T'], "")
    };
    let ext = if csv { "csv" } else { "jsonl" };
    let filename = format!("vm2api-logs-{stamp}.{ext}");
    let count = plan.total.min(plan.limit).max(0);
    let count = if plan.keep_in_rust {
        plan.total.min(plan.limit)
    } else {
        count
    };
    let truncated = count < plan.total || plan.capped;
    let total = plan.total;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    let d2 = d.clone();
    tokio::spawn(async move {
        if csv {
            let header = EXPORT_COLUMNS.join(",");
            let mut first = header;
            if count > 0 {
                first.push('\n');
            }
            if tx.send(Ok(Bytes::from(first))).await.is_err() {
                return;
            }
        }
        if let Err(e) = stream_export_rows(&d2, &plan, csv, &tx).await {
            tracing::warn!(error = %e, "request-logs export aborted");
            let _ = tx.send(Err(std::io::Error::other(e))).await;
        }
    });
    let body = Body::from_stream(tokio_stream_from(rx));
    let mut res = Response::new(body);
    let h = res.headers_mut();
    let set = |h: &mut http::HeaderMap, k: &'static str, v: String| {
        if let Ok(v) = HeaderValue::from_str(&v) {
            h.insert(k, v);
        }
    };
    set(
        h,
        "content-type",
        if csv {
            "text/csv; charset=utf-8".into()
        } else {
            "application/x-ndjson; charset=utf-8".into()
        },
    );
    set(
        h,
        "content-disposition",
        format!("attachment; filename=\"{filename}\""),
    );
    set(h, "x-kin-export-count", count.to_string());
    set(h, "x-kin-export-total", total.to_string());
    set(
        h,
        "x-kin-export-truncated",
        if truncated { "1".into() } else { "0".into() },
    );
    set(
        h,
        "access-control-expose-headers",
        "content-disposition, x-kin-export-count, x-kin-export-total, x-kin-export-truncated"
            .into(),
    );
    let _ = header::CONTENT_TYPE;
    res
}

fn tokio_stream_from(
    mut rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

/// `UsageLogsView.exportRows(filters)`: decide count / total / capped up front (headers go first).
async fn plan_export(d: &UsageDeps, filters: &Map<String, Value>) -> Result<ExportPlan, String> {
    let limit = {
        let v = filters
            .get("limit")
            .filter(|v| !v.is_null() && v.as_str() != Some(""));
        match v.map(to_number).map(f64::trunc) {
            Some(n) if n.is_finite() => (n as i64).clamp(1, EXPORT_LIMIT_MAX),
            _ => EXPORT_LIMIT_DEFAULT,
        }
    };
    let view = d.store.usage_logs_view(Some(d.muted()));
    let (sessions, _, _) = super::logs::session_context(d, &view, filters, false, d.store.now_ms())
        .await
        .map_err(|e| e.to_string())?;
    let b = build_filter(filters, &d.muted(), false, &sessions);
    let cond = b.where_sql();
    let keep_in_rust = b.has_keep() && !b.sql_only_summary();
    let where_params = filter_params(filters, &d.muted());
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    if !keep_in_rust {
        let total = c
            .query_one(
                &format!("SELECT COUNT(*) AS c FROM usage_logs {cond}"),
                &b.param_refs(),
            )
            .await
            .map_err(|e| e.to_string())?;
        let total = num(row_json(&total).get("c")) as i64;
        return Ok(ExportPlan {
            sessions,
            sql_base: format!("SELECT * FROM usage_logs {cond}"),
            where_params,
            keep_in_rust,
            limit,
            total,
            capped: false,
        });
    }
    // Per-row classes: scan at most EXPORT_SCAN_CAP rows, counting matches without keeping them.
    let mut matched = 0i64;
    let mut scanned = 0i64;
    let mut cursor: Option<(String, String)> = None;
    loop {
        let mut bb = build_filter(filters, &d.muted(), false, &sessions);
        if let Some((ts, id)) = &cursor {
            let pt = bb.bind(ts.clone());
            let pi = bb.bind(id.clone());
            bb.where_.push(format!("(created_at, id) < ({pt}, {pi})"));
        }
        let want = EXPORT_PAGE.min(EXPORT_SCAN_CAP - scanned);
        let pl = bb.bind(want);
        let sql = format!(
            "SELECT * FROM usage_logs {} ORDER BY created_at DESC, id DESC LIMIT {pl}",
            bb.where_sql()
        );
        let rows = c
            .query(&sql, &bb.param_refs())
            .await
            .map_err(|e| e.to_string())?;
        let n = rows.len() as i64;
        scanned += n;
        let mut last = None;
        for r in &rows {
            let raw = row_json(r);
            last = Some((
                raw.get("created_at").map(to_js_string).unwrap_or_default(),
                raw.get("id").map(to_js_string).unwrap_or_default(),
            ));
            if b.keep(&export_row(&raw)) {
                matched += 1;
            }
        }
        if n < want || scanned >= EXPORT_SCAN_CAP || last.is_none() {
            break;
        }
        cursor = last;
    }
    Ok(ExportPlan {
        sessions,
        sql_base: String::new(),
        where_params,
        keep_in_rust,
        limit,
        total: matched,
        capped: scanned >= EXPORT_SCAN_CAP,
    })
}

/// The filters again (the stream task rebuilds the WHERE per page from them).
fn filter_params(filters: &Map<String, Value>, _muted: &[String]) -> Vec<Value> {
    vec![Value::Object(filters.clone())]
}

async fn stream_export_rows(
    d: &UsageDeps,
    plan: &ExportPlan,
    csv: bool,
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<(), String> {
    let filters = plan
        .where_params
        .first()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let muted = d.muted();
    let keep_b = build_filter(&filters, &muted, false, &plan.sessions);
    let mut sent = 0i64;
    let mut scanned = 0i64;
    let mut cursor: Option<(String, String)> = None;
    let _ = &plan.sql_base;
    loop {
        if sent >= plan.limit || (plan.keep_in_rust && scanned >= EXPORT_SCAN_CAP) {
            break;
        }
        let mut bb = build_filter(&filters, &muted, false, &plan.sessions);
        if let Some((ts, id)) = &cursor {
            let pt = bb.bind(ts.clone());
            let pi = bb.bind(id.clone());
            bb.where_.push(format!("(created_at, id) < ({pt}, {pi})"));
        }
        let want = if plan.keep_in_rust {
            EXPORT_PAGE.min(EXPORT_SCAN_CAP - scanned)
        } else {
            EXPORT_PAGE.min(plan.limit - sent)
        };
        let pl = bb.bind(want);
        let sql = format!(
            "SELECT * FROM usage_logs {} ORDER BY created_at DESC, id DESC LIMIT {pl}",
            bb.where_sql()
        );
        let rows = {
            let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
            c.query(&sql, &bb.param_refs())
                .await
                .map_err(|e| e.to_string())?
        };
        let n = rows.len() as i64;
        scanned += n;
        let mut page: Vec<Value> = Vec::with_capacity(rows.len());
        let mut last = None;
        for r in &rows {
            let raw = row_json(r);
            last = Some((
                raw.get("created_at").map(to_js_string).unwrap_or_default(),
                raw.get("id").map(to_js_string).unwrap_or_default(),
            ));
            let row = export_row(&raw);
            if plan.keep_in_rust && !keep_b.keep(&row) {
                continue;
            }
            if sent + page.len() as i64 >= plan.limit {
                break;
            }
            page.push(row);
        }
        drop(rows);
        let page = enrich_export_rows(d, page).await?;
        let mut buf = String::new();
        for row in &page {
            buf.push_str(&if csv { csv_line(row) } else { jsonl_line(row) });
            buf.push('\n');
        }
        sent += page.len() as i64;
        // CSV: the header ended with "\n" only when rows follow; rows are joined by "\n" and the
        // body ends with "\n" — identical to one line + "\n" per row.
        if !buf.is_empty() && tx.send(Ok(Bytes::from(buf))).await.is_err() {
            return Ok(());
        }
        if n < want || last.is_none() {
            break;
        }
        cursor = last;
    }
    Ok(())
}

// ------------------------------------------------------------------------------ stats

/// `cacheHitStats({...})`.
fn cache_hit_stats(input: f64, read: f64, write: f64, prompt: Option<f64>) -> Map<String, Value> {
    let p = prompt.unwrap_or(input + read + write);
    let mut m = Map::new();
    m.insert("input_tokens".into(), number_value(input));
    m.insert("cache_read_tokens".into(), number_value(read));
    m.insert("cache_creation_tokens".into(), number_value(write));
    m.insert("prompt_tokens".into(), number_value(p));
    m.insert(
        "cache_hit_rate".into(),
        if p > 0.0 {
            number_value((read / p).min(1.0))
        } else {
            Value::Null
        },
    );
    m
}

/// `totalsAsync()` (no rollup state in the fixture path: the plain aggregate; see aggregator.rs).
pub async fn totals(d: &UsageDeps) -> Result<Value, String> {
    if let Some(v) = crate::aggregator::totals_from_rollup(d).await? {
        return Ok(v);
    }
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let sql = format!(
        "
          SELECT COUNT(*)::bigint AS requests,
                 COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0)::bigint AS errors,
                 COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                 COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                 COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                 COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                 COALESCE(SUM({PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
                 COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
                 COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
                 COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
                 COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
                 COALESCE(SUM(actual_cost), 0)::double precision AS total_cost
          FROM usage_logs
        ",
        error_pred()
    );
    let r = row_json(&c.query_one(&sql, &[]).await.map_err(|e| e.to_string())?);
    Ok(totals_row(&r))
}

/// The `row` + `cacheHitStats(row)` merge of `totalsAsync`.
pub fn totals_row(r: &Value) -> Value {
    let g = |k: &str| num(r.get(k));
    let mut m = Map::new();
    for k in [
        "requests",
        "errors",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "prompt_tokens",
        "input_cost",
        "output_cost",
        "cache_read_cost",
        "cache_creation_cost",
        "total_cost",
    ] {
        m.insert(k.into(), number_value(g(k)));
    }
    for (k, v) in cache_hit_stats(
        g("input_tokens"),
        g("cache_read_tokens"),
        g("cache_creation_tokens"),
        Some(g("prompt_tokens")),
    ) {
        m.insert(k, v);
    }
    Value::Object(m)
}

/// `aggregateAsync({ since, until, bucket, owner_user_id })`.
async fn aggregate(
    d: &UsageDeps,
    since: Option<&str>,
    until: Option<&str>,
    hour: bool,
    owner: Option<&str>,
) -> Result<Value, String> {
    let mut w = Where::new();
    if let Some(s) = since {
        let p = w.bind(iso_strict(s).ok_or("RangeError: Invalid time value")?);
        w.parts.push(format!("created_at >= {p}"));
    }
    if let Some(u) = until {
        let p = w.bind(iso_strict(u).ok_or("RangeError: Invalid time value")?);
        w.parts.push(format!("created_at <= {p}"));
    }
    w.owner(owner);
    let bucket = if hour {
        "(substr(created_at, 1, 13) || ':00')"
    } else {
        "substr(created_at, 1, 10)"
    };
    let sql = format!(
        "
      SELECT {bucket} AS bucket,
             COUNT(*) AS requests,
             SUM(CASE WHEN {} THEN 1 ELSE 0 END) AS errors,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(actual_cost), 0) AS total_cost,
             TRUNC(AVG(duration_ms))::bigint AS avg_duration_ms,
             TRUNC(AVG(first_token_ms))::bigint AS avg_first_token_ms
      FROM usage_logs {}
      GROUP BY bucket ORDER BY bucket
    ",
        error_pred(),
        w.sql()
    );
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let rows = rows_json(
        &c.query(&sql, &refs(&w.params))
            .await
            .map_err(|e| e.to_string())?,
    );
    Ok(Value::Array(
        rows.iter()
            .map(|r| {
                let g = |k: &str| number_value(num(r.get(k)));
                let t = |k: &str| match r.get(k) {
                    None | Some(Value::Null) => Value::Null,
                    Some(v) => number_value(to_number(v).trunc()),
                };
                json!({
                    "bucket": r.get("bucket").cloned().unwrap_or(Value::Null),
                    "requests": g("requests"),
                    "errors": g("errors"),
                    "input_tokens": g("input_tokens"),
                    "output_tokens": g("output_tokens"),
                    "cache_read_tokens": g("cache_read_tokens"),
                    "cache_creation_tokens": g("cache_creation_tokens"),
                    "prompt_tokens": g("prompt_tokens"),
                    "total_cost": g("total_cost"),
                    "avg_duration_ms": t("avg_duration_ms"),
                    "avg_first_token_ms": t("avg_first_token_ms"),
                })
            })
            .collect(),
    ))
}

async fn run_rows(
    db: &vm2_store::pool::Db,
    sql: &str,
    params: &Params,
) -> Result<Vec<Value>, String> {
    let c = db.heavy().await.map_err(|e| e.to_string())?;
    c.query(sql, &refs(params))
        .await
        .map(|r| rows_json(&r))
        .map_err(|e| e.to_string())
}

const STICKY_SELECTION_REASONS: [&str; 4] = [
    "sticky",
    "session_hit",
    "session_hit_after_wait",
    "session_stand_in_hit",
];

/// `_windowStatsPgAsync(pool, { since, until, owner_user_id })`.
pub async fn window_stats(
    d: &UsageDeps,
    since: Option<&str>,
    until: Option<&str>,
    owner: Option<&str>,
) -> Result<Value, String> {
    let since_iso = since
        .map(|s| iso_strict(s).ok_or("RangeError: Invalid time value"))
        .transpose()?;
    let until_iso = until
        .map(|s| iso_strict(s).ok_or("RangeError: Invalid time value"))
        .transpose()?;
    let owner_id = owner
        .map(js_trim)
        .filter(|o| !o.is_empty())
        .map(str::to_owned);
    let mut w = Where::new();
    if let Some(s) = &since_iso {
        let p = w.bind(s.clone());
        w.parts.push(format!("created_at >= {p}"));
    }
    if let Some(u) = &until_iso {
        let p = w.bind(u.clone());
        w.parts.push(format!("created_at <= {p}"));
    }
    w.owner(owner_id.as_deref());
    let base: Vec<String> = w.parts.clone();
    let where_sql = w.sql();
    let ep = error_pred();
    let err_where = if base.is_empty() {
        format!("WHERE {ep}")
    } else {
        format!("WHERE {} AND {ep}", base.join(" AND "))
    };
    let ingress = ec::ingress_auth_sql().replace("IFNULL(", "COALESCE(");
    let auth_where = if base.is_empty() {
        format!("WHERE {ingress}")
    } else {
        format!("WHERE {} AND {ingress}", base.join(" AND "))
    };
    let mut att = Where::new();
    if let Some(s) = &since_iso {
        let p = att.bind(s.clone());
        att.parts.push(format!("started_at >= {p}"));
    }
    if let Some(u) = &until_iso {
        let p = att.bind(u.clone());
        att.parts.push(format!("started_at <= {p}"));
    }
    if let Some(o) = &owner_id {
        let pad = 3_600_000;
        let mut sub: Vec<String> = Vec::new();
        if let Some(s) = &since_iso {
            let ms = parse_date_ms(s).unwrap_or(0) - pad;
            let p = att.bind(iso_from_ms(ms));
            sub.push(format!("created_at >= {p}"));
        }
        if let Some(u) = &until_iso {
            let ms = parse_date_ms(u).unwrap_or(0) + pad;
            let p = att.bind(iso_from_ms(ms));
            sub.push(format!("created_at <= {p}"));
        }
        if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(o) {
            let p = att.bind(scoped);
            sub.push(format!("api_key_id = ANY({p}::text[])"));
        } else {
            let p = att.bind(o.clone());
            sub.push(format!(
                "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
            ));
        }
        att.parts.push(format!(
            "request_id IN (SELECT request_id FROM usage_logs WHERE {})",
            sub.join(" AND ")
        ));
    }
    let sla_ok = format!(
        "(status = 429 OR (error_code IS NOT NULL AND error_code != '' AND error_code IN ({})))",
        ec::sla_ok_error_sql_list()
    );
    let success = super::usage_logs::success_pred();
    let sla_success = format!("({success} OR {sla_ok})");
    let sla_error = format!("({ep} AND NOT ({sla_ok}))");
    let total_tokens = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
    let counts_sql = format!(
        "SELECT
          COUNT(*)::bigint AS requests,
          COALESCE(SUM(CASE WHEN {sla_success} THEN 1 ELSE 0 END), 0)::bigint AS success,
          COALESCE(SUM(CASE WHEN {sla_error} THEN 1 ELSE 0 END), 0)::bigint AS errors,
          COALESCE(SUM(CASE WHEN status = 429 THEN 1 ELSE 0 END), 0)::bigint AS status_429,
          COALESCE(SUM(CASE WHEN status = 529 THEN 1 ELSE 0 END), 0)::bigint AS status_529,
          COALESCE(SUM(CASE WHEN status = 503 THEN 1 ELSE 0 END), 0)::bigint AS status_503,
          COALESCE(SUM(CASE WHEN stream = 1 THEN 1 ELSE 0 END), 0)::bigint AS stream_requests,
          COALESCE(SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END), 0)::bigint AS ttft_samples,
          COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
          COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
          COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
          COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
          COALESCE(SUM({PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
          COALESCE(SUM(actual_cost), 0)::double precision AS total_cost,
          COUNT(duration_ms)::bigint AS dur_samples,
          AVG(duration_ms) AS dur_avg,
          MAX(duration_ms) AS dur_max,
          PERCENTILE_CONT(ARRAY[0.5, 0.9, 0.95, 0.99]) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL)::text AS dur_percentiles,
          COUNT(first_token_ms)::bigint AS ttft_count,
          AVG(first_token_ms) AS ttft_avg,
          MAX(first_token_ms) AS ttft_max,
          PERCENTILE_CONT(ARRAY[0.5, 0.9, 0.95, 0.99]) WITHIN GROUP (ORDER BY first_token_ms) FILTER (WHERE first_token_ms IS NOT NULL)::text AS ttft_percentiles
        FROM usage_logs {where_sql}"
    );
    let minute_sql = format!(
        "SELECT SUBSTR(created_at, 1, 16) AS minute,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM({total_tokens}), 0)::bigint AS tokens
         FROM usage_logs {where_sql}
         GROUP BY 1
         ORDER BY 1 ASC"
    );
    let by_model_sql = format!(
        "SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), '—') AS model,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM(CASE WHEN {sla_error} THEN 1 ELSE 0 END), 0)::bigint AS errors,
                COALESCE(SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END), 0)::bigint AS ttft_samples,
                CAST(AVG(first_token_ms) AS INTEGER) AS avg_first_token_ms,
                CAST(AVG(duration_ms) AS INTEGER) AS avg_duration_ms
         FROM usage_logs {where_sql}
         GROUP BY 1
         ORDER BY requests DESC
         LIMIT 12"
    );
    let sticky_sql = format!(
        "SELECT selection_reason, COUNT(*)::bigint AS n FROM request_attempts {} GROUP BY 1",
        att.sql()
    );
    let error_rows_sql = format!(
        "SELECT created_at AS ts, request_id, status, error_code, error_message, model, upstream_model, vm_id, ip_address AS ip, api_key_presented
           FROM usage_logs {err_where}
           ORDER BY created_at DESC, id DESC
           LIMIT 2000"
    );
    let ingress_sql = format!(
        "SELECT COALESCE(api_key_presented, '') AS api_key_presented,
                  COALESCE(ip_address, '') AS ip,
                  COUNT(*)::bigint AS count,
                  MAX(created_at) AS last_ts,
                  MAX(error_code) AS error_code
           FROM usage_logs {auth_where}
           GROUP BY 1, 2
           ORDER BY count DESC
           LIMIT 40"
    );
    let db = d.store.db();
    let run = |sql: String, params: &'static str| -> String {
        let _ = params;
        sql
    };
    let _ = run;
    let (counts, minutes, by_model, sticky, errors, ingress_rows) = tokio::join!(
        run_rows(db, &counts_sql, &w.params),
        run_rows(db, &minute_sql, &w.params),
        run_rows(db, &by_model_sql, &w.params),
        run_rows(db, &sticky_sql, &att.params),
        run_rows(db, &error_rows_sql, &w.params),
        run_rows(db, &ingress_sql, &w.params),
    );
    let counts = counts?.into_iter().next().unwrap_or(Value::Null);
    let minutes = minutes?;
    let by_model = by_model?;
    // A failed side query is reported as null: an empty list would read as "no errors".
    let optional = |name: &str, r: Result<Vec<Value>, String>| {
        r.inspect_err(
            |e| tracing::warn!(error = %e, query = name, "window stats side query failed"),
        )
        .ok()
    };
    let sticky = optional("sticky", sticky);
    let errors = optional("errors", errors);
    let ingress_rows = ingress_rows.unwrap_or_default();
    let g = |k: &str| num(counts.get(k));
    let requests = g("requests");
    let success_n = g("success");
    let errors_n = g("errors");
    let (input, output, read, write) = (
        g("input_tokens"),
        g("output_tokens"),
        g("cache_read_tokens"),
        g("cache_creation_tokens"),
    );
    let cache = cache_hit_stats(input, read, write, Some(g("prompt_tokens")));
    let tokens = input + output + read + write;
    let start_ms = since_iso.as_deref().and_then(parse_date_ms);
    let now = d.store.now_ms();
    let end_ms = until_iso.as_deref().and_then(parse_date_ms).unwrap_or(now);
    let window_seconds = match start_ms {
        Some(s) => (((end_ms - s) as f64) / 1000.0).max(1.0),
        None => requests.max(1.0),
    };
    let (mut peak_req, mut peak_tok) = (0f64, 0f64);
    for r in &minutes {
        peak_req = peak_req.max(num(r.get("requests")));
        peak_tok = peak_tok.max(num(r.get("tokens")));
    }
    let last = minutes.last();
    let round_or_null = |v: Option<&Value>| -> Value {
        match v {
            None | Some(Value::Null) => Value::Null,
            Some(v) => {
                let n = to_number(v);
                if n.is_finite() {
                    number_value(math_round(n))
                } else {
                    Value::Null
                }
            }
        }
    };
    let pct = |k: &str| -> [Value; 4] {
        let text = counts.get(k).and_then(Value::as_str).unwrap_or("");
        let mut out = [Value::Null, Value::Null, Value::Null, Value::Null];
        if text.starts_with('{') && text.ends_with('}') {
            for (i, p) in text[1..text.len() - 1].split(',').take(4).enumerate() {
                out[i] = if p == "NULL" || p.is_empty() {
                    Value::Null
                } else {
                    number_value(string_to_number(p))
                };
            }
        }
        out
    };
    let latency = |samples: &str, avg: &str, max: &str, p: [Value; 4]| -> Value {
        let n = num(counts.get(samples));
        if n == 0.0 {
            return json!({ "samples": 0, "p50_ms": null, "p90_ms": null, "p95_ms": null, "p99_ms": null, "avg_ms": null, "max_ms": null });
        }
        json!({
            "samples": number_value(n),
            "p50_ms": round_or_null(Some(&p[0])),
            "p90_ms": round_or_null(Some(&p[1])),
            "p95_ms": round_or_null(Some(&p[2])),
            "p99_ms": round_or_null(Some(&p[3])),
            "avg_ms": round_or_null(counts.get(avg)),
            "max_ms": round_or_null(counts.get(max)),
        })
    };
    let (mut selections, mut hits) = (0f64, 0f64);
    for r in sticky.iter().flatten() {
        let n = num(r.get("n"));
        selections += n;
        if r.get("selection_reason")
            .and_then(Value::as_str)
            .is_some_and(|s| STICKY_SELECTION_REASONS.contains(&s))
        {
            hits += n;
        }
    }
    let ingress_hits: Vec<Value> = ingress_rows
        .iter()
        .map(|r| {
            let s = |k: &str| r.get(k).filter(|v| truthy(v)).cloned();
            json!({
                "api_key_presented": s("api_key_presented").unwrap_or(json!("")),
                "ip": s("ip").unwrap_or(json!("")),
                "count": number_value(num(r.get("count"))),
                "last_ts": s("last_ts").unwrap_or(Value::Null),
                "error_code": s("error_code").unwrap_or(Value::Null),
            })
        })
        .collect();
    let collection = match errors {
        None => Value::Null,
        Some(errors) => {
            let mut slot_map = std::collections::HashMap::new();
            let vm_ids = logview::uniq_ids(
                errors
                    .iter()
                    .map(|r| r.get("vm_id"))
                    .filter(|v| v.is_some_and(truthy)),
            );
            let names = logview::lookup_names(
                &d.store,
                &logview::NameIds {
                    vm_ids,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            let mut displays = std::collections::HashMap::new();
            let mut seen = std::collections::HashSet::new();
            for row in errors.iter().rev() {
                let Some(id) = row["vm_id"].as_str().filter(|id| seen.insert(*id)) else {
                    continue;
                };
                let sv =
                    logview::resolve_log_slot_at(row.get("vm_id"), None, &names, row.get("ts"));
                if let Value::String(code) = sv.vm_code {
                    slot_map.insert(id.to_owned(), code);
                }
                if !sv.display_vm_code.is_null() {
                    displays.insert(id, sv.display_vm_code);
                }
            }
            let mut c = ec::collect_errors(&errors, &slot_map);
            if let Some(groups) = c["by_code"].as_array_mut() {
                for group in groups {
                    if let Some(code) = group["last_vm_id"].as_str().and_then(|id| displays.get(id))
                    {
                        group["last_display_vm_code"] = code.clone();
                    }
                }
            }
            if let Some(o) = c.as_object_mut() {
                o.insert("ingress_hits".into(), Value::Array(ingress_hits));
            }
            c
        }
    };
    let sticky_view = if sticky.is_some() {
        json!({ "selections": number_value(selections), "hits": number_value(hits), "rate": if selections > 0.0 { number_value(hits / selections) } else { Value::Null } })
    } else {
        Value::Null
    };
    Ok(json!({
        "since": since_iso,
        "until": until_iso.clone().unwrap_or_else(|| iso_from_ms(now)),
        "window_seconds": number_value(math_round(window_seconds)),
        "requests": number_value(requests),
        "success": number_value(success_n),
        "errors": number_value(errors_n),
        "sla": number_value(if requests > 0.0 { success_n / requests } else { 1.0 }),
        "error_rate": number_value(if requests > 0.0 { errors_n / requests } else { 0.0 }),
        "status_429": number_value(g("status_429")),
        "status_529": number_value(g("status_529")),
        "status_503": number_value(g("status_503")),
        "stream_requests": number_value(g("stream_requests")),
        "input_tokens": number_value(input),
        "output_tokens": number_value(output),
        "cache_read_tokens": number_value(read),
        "cache_creation_tokens": number_value(write),
        "prompt_tokens": cache.get("prompt_tokens").cloned().unwrap_or(Value::Null),
        "cache_hit_rate": cache.get("cache_hit_rate").cloned().unwrap_or(Value::Null),
        "sticky": sticky_view,
        "total_cost": number_value(g("total_cost")),
        "qps": {
            "current": number_value(last.map(|l| num(l.get("requests")) / 60.0).unwrap_or(0.0)),
            "peak": number_value(peak_req / 60.0),
            "avg": number_value(requests / window_seconds),
        },
        "tps": {
            "current": number_value(last.map(|l| num(l.get("tokens")) / 60.0).unwrap_or(0.0)),
            "peak": number_value(peak_tok / 60.0),
            "avg": number_value(tokens / window_seconds),
        },
        "duration": latency("dur_samples", "dur_avg", "dur_max", pct("dur_percentiles")),
        "ttft": latency("ttft_count", "ttft_avg", "ttft_max", pct("ttft_percentiles")),
        "by_model": by_model.iter().map(|r| {
            let nn = |k: &str| match r.get(k) { None | Some(Value::Null) => Value::Null, Some(v) => number_value(to_number(v)) };
            json!({
                "model": r.get("model").cloned().unwrap_or(Value::Null),
                "requests": number_value(num(r.get("requests"))),
                "errors": number_value(num(r.get("errors"))),
                "ttft_samples": number_value(num(r.get("ttft_samples"))),
                "avg_first_token_ms": nn("avg_first_token_ms"),
                "avg_duration_ms": nn("avg_duration_ms"),
            })
        }).collect::<Vec<_>>(),
        "error_collection": collection,
    }))
}

fn loader<F, Fut>(f: F) -> Loader
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move || f().boxed())
}

async fn stats(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let hour = q.non_empty("bucket").unwrap_or("day").to_lowercase() == "hour";
    let raw_since = q.non_empty("since").map(str::to_owned);
    let now = d.store.now_ms();
    let since = raw_since
        .clone()
        .unwrap_or_else(|| iso_from_ms(now - 7 * 86_400_000));
    let until = q.non_empty("until").map(str::to_owned);
    let tenant = is_tenant(&auth);
    let owner = logs_owner(&auth, &q);
    let bypass = q.flag("refresh");
    let params = json!({
        "ep": "request-logs-stats",
        "scope": "pg",
        "role": auth.identity().role.as_str(),
        "tenant": tenant,
        "owner_user_id": owner,
        "bucket": if hour { "hour" } else { "day" },
        "since": raw_since.clone().unwrap_or_else(|| "default_7d".into()),
        "until": until,
        "muted": d.muted(),
    });
    let d2 = d.clone();
    let load = loader(move || {
        let d = d2.clone();
        let (since, until, owner) = (since.clone(), until.clone(), owner.clone());
        async move {
            let (t, b, w) = tokio::join!(
                async {
                    if tenant {
                        Ok(Value::Null)
                    } else {
                        totals(&d).await
                    }
                },
                aggregate(&d, Some(&since), until.as_deref(), hour, owner.as_deref()),
                window_stats(&d, Some(&since), until.as_deref(), owner.as_deref()),
            );
            let cfg = snapshot(&d).await;
            Ok(json!({
                "ok": true,
                "bucket": if hour { "hour" } else { "day" },
                "since": since,
                "until": until,
                "totals": t?,
                "buckets": b?,
                "window": w?,
                "muted_error_classes": d.muted(),
                "config": if tenant { Value::Null } else { cfg },
            }))
        }
    });
    match d
        .cache
        .swr("stats", &params, load, 15_000, 30_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &e.value,
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "request-logs stats failed");
            crate::response::internal_error()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pg_slot_history_preserves_original_identity_and_tenant_rows() {
        let Some(base) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!("slot_history_{}", std::process::id());
        let sep = if base.contains('?') { '&' } else { '?' };
        let url = format!("{base}{sep}options=-csearch_path%3D{schema}");
        let pool = gateway_store::build_pg_pool(&url, 8).unwrap();
        let c = pool.get().await.unwrap();
        c.batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        let d = UsageDeps::new(store.clone());
        c.batch_execute("INSERT INTO vms(id,name,vm_json,created_at,owner_user_id) VALUES
          ('vm-70','removed','{}','2026-12-19T00:00:00Z','a'),
          ('vm-71','null created','{}',NULL,'a'),
          ('vm-72','bad created','{}','bad','a'),
          ('vm-73','late registration','{}','2026-12-19T00:00:00Z','a'),
          ('vm-74','successor','{}','2026-12-22T00:00:00Z','b'),
          ('vm-75','another','{}','2026-12-19T00:00:00Z','b');
          INSERT INTO accounts(id,name) VALUES ('independent','separate account'),('vm-74','successor account');
          INSERT INTO slot_identities(slot_id,raw_id,provider,slot_code,slot_seq,email,display_name,created_at,updated_at)
            SELECT id,id,'anthropic','vm-a-'||(substring(id from 4)::int-51),substring(id from 4)::int-51,id||'@example.invalid',name,
            CASE WHEN id='vm-73' THEN '2026-12-22T00:00:00Z' ELSE '2026-12-19T00:00:00Z' END,'2026-12-22T00:00:00Z' FROM vms;
          INSERT INTO usage_logs(id,request_id,created_at,vm_id,user_id,account_id,status,error_code)
            SELECT id,'request-'||id,'2026-12-21T10:00:00Z',id,CASE WHEN id='vm-75' THEN 'b' ELSE 'a' END,CASE WHEN id='vm-74' THEN 'independent' END,CASE WHEN id='vm-70' THEN 500 ELSE 200 END,CASE WHEN id='vm-70' THEN 'upstream_error' END FROM vms;
          INSERT INTO request_attempts(request_id,attempt_no,started_at,vm_id,account_id) SELECT request_id,1,created_at,vm_id,account_id FROM usage_logs;").await.unwrap();
        let gone = store.vms().remove("vm-70").await.unwrap();
        assert!(*gone.value());
        gone.publish(store.cache().as_ref());
        let off = store
            .slot_identities()
            .mark_inactive("vm-70", Some("2026-12-22T00:00:00Z"))
            .await
            .unwrap();
        assert!(*off.value());
        off.publish(store.cache().as_ref());
        let opts = crate::handlers::usage_logs::filter_options_data(&d, Some("a"))
            .await
            .unwrap();
        let logs = crate::handlers::logs::list_batch(
            &d,
            json!({"owner_user_id":"a"}).as_object().unwrap(),
        )
        .await
        .unwrap();
        let raw = rows_json(
            &c.query(
                "SELECT * FROM usage_logs WHERE user_id='a' ORDER BY id",
                &[],
            )
            .await
            .unwrap(),
        );
        let exports = enrich_export_rows(&d, raw).await.unwrap();
        let now = parse_date_ms("2026-12-23T00:00:00Z").unwrap();
        use crate::handlers::statistics::{leaderboard_data, statistics_data};
        let stats = statistics_data(&d, "7days", "vm", "UTC", None, now)
            .await
            .unwrap();
        let leaders = leaderboard_data(&d, "7days", "vm", 100, "UTC", None, now)
            .await
            .unwrap();
        let errors = window_stats(
            &d,
            Some("2026-12-18T00:00:00Z"),
            Some("2026-12-23T00:00:00Z"),
            None,
        )
        .await
        .unwrap();
        c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();

        let ids = |rows: &Value, key: &str| {
            let mut ids: Vec<_> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r[key].as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(&opts["vms"], "id"), ["vm-71", "vm-72", "vm-73"]);
        assert_eq!(
            ids(&logs["logs"], "vmId"),
            ["vm-70", "vm-71", "vm-72", "vm-73", "vm-74"]
        );
        fn find<'a>(rows: &'a Value, key: &str, id: &str) -> &'a Value {
            rows.as_array()
                .unwrap()
                .iter()
                .find(|r| r[key] == id)
                .unwrap()
        }
        for (id, code) in [
            ("vm-70", "vm-a-19"),
            ("vm-71", "vm-a-20"),
            ("vm-72", "vm-a-21"),
            ("vm-73", "vm-a-22"),
        ] {
            let email = format!("{id}@example.invalid");
            let log = find(&logs["logs"], "vmId", id);
            for row in [log, &log["providerChain"][0]] {
                assert_eq!(row["vmCode"], code, "{id}");
                assert_eq!(row["vmEmail"], email, "{id}");
                if id == "vm-70" {
                    assert!(row["displayVmCode"].is_null());
                }
            }
            let export = exports.iter().find(|r| r["vm_id"] == id).unwrap();
            assert_eq!(export["vm_code"], code);
            assert_eq!(export["account_email"], email);
            for rows in [&stats["series"], &leaders["entries"]] {
                let group = find(rows, "id", id);
                assert_eq!(group["vm_code"], code);
                assert_eq!(group["email"], email);
                if id == "vm-70" {
                    assert_eq!(group["name"], code);
                    assert!(group["display_vm_code"].is_null());
                }
            }
        }
        let previous = find(&logs["logs"], "vmId", "vm-74");
        for row in [previous, &previous["providerChain"][0]] {
            assert_eq!(row["providerName"], "separate account");
            assert_eq!(row["vmName"], "vm-74");
            for field in ["vmEmail", "vmDisplayName", "vmCode", "displayVmCode"] {
                assert!(row[field].is_null(), "{field}");
            }
        }
        let export = exports.iter().find(|r| r["vm_id"] == "vm-74").unwrap();
        assert_eq!(export["vm_name"], "vm-74");
        assert!(export["account_email"].is_null());
        assert!(export["vm_code"].is_null());
        for rows in [&stats["series"], &leaders["entries"]] {
            let group = find(rows, "id", "vm-74");
            assert_eq!(group["name"], "vm-74");
            assert!(group["email"].is_null());
            assert!(group["vm_code"].is_null());
        }
        let collection = &errors["error_collection"];
        let group = &collection["by_code"][0];
        assert_eq!(group["last_vm_code"], "vm-a-19");
        assert!(group.get("last_display_vm_code").is_none());
        assert_eq!(group["top_vms"][0]["vm_code"], "vm-a-19");
        assert_eq!(collection["recent"][0]["vm_code"], "vm-a-19");
        for item in [group, &group["top_vms"][0], &collection["recent"][0]] {
            assert!(
                !item
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|key| key.contains("email"))
            );
        }
    }
}
