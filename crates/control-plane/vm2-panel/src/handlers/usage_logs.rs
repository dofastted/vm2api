//! Side panels of the scrolling log page: `/api/panel/usage-logs/{summary,filter-options,
//! session-suggestions,active-sessions,overview}`.
//!
//! Ports panel-routes.mjs:4810-4882 and, from usage-logs-view.mjs, the PostgreSQL paths Node takes in
//! production: `SUMMARY_SELECT_COLUMNS` / `aggregateScannedSummaryRows` / `toSummary` /
//! `_summaryPgAsync` (:1366-1431, :2024-2037, :3041-3063), `buildVmFilterOptions` (:307-337),
//! `_filterOptionsPgAsync` / `filterOptionsAsync` (:2165-2332), `_sessionSuggestionsPgAsync`
//! (:2334-2362), `_buildActiveSessionsSql` / `_activeSessionsPgAsync` / `mapRawActiveSessionRow` /
//! `activeSessionsAsync` (:1315-1340, :2404-2577, :2621-2840), `formatOverviewResult` /
//! `_overviewPgAsync` / `overviewAsync` (:1433-1461, :2887-3039).

use super::RequestMeta;
use super::logs::store_failed;
use crate::auth::AuthContext;
use crate::logview::{self, NameIds, Names, nullable_num, num, uniq_ids};
use crate::pgrow::{row_json, rows_json};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::{Loader, send_cached_json};
use crate::usage::{Query, UsageDeps, tenant_id, unavailable, usage_log_filters};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use futures_util::FutureExt;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio_postgres::types::ToSql;
use vm2_store::jscompat_local::{iso_from_ms, js_trim, math_round, number_value, to_js_string};
use vm2_store::usage_logs_view::{build_filter, error_pred};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/usage-logs/summary", get(summary)),
        (
            Method::Get,
            "/api/panel/usage-logs/filter-options",
            get(filter_options),
        ),
        (
            Method::Get,
            "/api/panel/usage-logs/session-suggestions",
            get(session_suggestions),
        ),
        (
            Method::Get,
            "/api/panel/usage-logs/active-sessions",
            get(active_sessions),
        ),
        (Method::Get, "/api/panel/usage-logs/overview", get(overview)),
    ]
}

pub const SUMMARY_SCAN_CAP: i64 = 5000;
pub const RECENT_SCAN: i64 = 5000;
const OPTION_LIMIT: i64 = 200;
pub const CLIENT_SESSION_SQL: &str = "NULLIF(NULLIF(session_id, ''), '第三方')";
pub const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";

/// `CONVERSATION_KEY_SQL`.
pub fn conversation_key_sql() -> String {
    format!(
        "COALESCE({CLIENT_SESSION_SQL}, CASE WHEN scheduler_session_id NOT LIKE '%:bg:%' THEN scheduler_session_id END, outbound_session_id)"
    )
}

/// `SUCCESS_PRED` (usage-log-preds.mjs:16).
pub fn success_pred() -> String {
    format!(
        "(status < 400 AND (error_code IS NULL OR error_code = '' OR error_code IN ({})))",
        vm2_core::errors::class::ignored_error_sql_list()
    )
}

/// `ownerPredPg(owner, start)`: `(sql, boxed param)` supporting both plain user owner ids and
/// `keys:<id>,<id>` key-scoped read-only owners (`pool_viewer`).
pub fn owner_pred_pg_boxed(
    owner: Option<&str>,
    idx: usize,
) -> Option<(String, Box<dyn ToSql + Sync + Send>)> {
    let id = js_trim(owner.unwrap_or("")).to_owned();
    if id.is_empty() {
        return None;
    }
    let p = format!("${idx}");
    if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(&id) {
        return Some((format!("api_key_id = ANY({p}::text[])"), Box::new(scoped)));
    }
    Some((
        format!(
            "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
        ),
        Box::new(id),
    ))
}

/// `ownerPredPg(owner, start)` (legacy string-returning wrapper for callers that inspect `owner`).
pub fn owner_pred_pg(owner: Option<&str>, idx: usize) -> Option<(String, String)> {
    let id = js_trim(owner.unwrap_or("")).to_owned();
    if id.is_empty() {
        return None;
    }
    let p = format!("${idx}");
    Some((
        format!(
            "(user_id = {p} OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = {p} AND deleted_at IS NULL) OR vm_owner_user_id = {p})"
        ),
        id,
    ))
}

type Params = Vec<Box<dyn ToSql + Sync + Send>>;

fn refs(p: &Params) -> Vec<&(dyn ToSql + Sync)> {
    p.iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

/// `clampInt(v, min, max, fallback)` on a query-string value.
pub fn clamp_int(v: Option<&str>, min: i64, max: i64, fallback: i64) -> i64 {
    let Some(s) = v.filter(|s| !s.is_empty()) else {
        return fallback;
    };
    let n = vm2_store::jscompat_local::string_to_number(s).trunc();
    if !n.is_finite() {
        return fallback;
    }
    (n as i64).clamp(min, max)
}

fn deps(state: &PanelState) -> Option<Arc<UsageDeps>> {
    state.usage.clone()
}

fn loader<F, Fut>(f: F) -> Loader
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move || f().boxed())
}

fn cache_failed(e: &str) -> Response {
    tracing::warn!(error = %e, "panel usage query failed");
    crate::response::internal_error()
}

// ------------------------------------------------------------------------------ summary

/// `toSummary(row)`.
fn to_summary(row: &Value) -> Value {
    let g = |k: &str| num(row.get(k));
    let input = g("input_tokens");
    let cache_read = g("cache_read_tokens");
    let prompt = g("prompt_tokens");
    let avg = |k: &str| match row.get(k) {
        None | Some(Value::Null) => Value::Null,
        Some(v) => number_value(math_round(vm2_store::jscompat_local::to_number(v))),
    };
    json!({
        "totalRequests": number_value(g("requests")),
        "successRequests": number_value(g("success")),
        "errorRequests": number_value(g("errors")),
        "totalCost": number_value(g("cost")),
        "totalActualCost": number_value(g("actual_cost")),
        "totalTokens": number_value(logview::total_tokens(row)),
        "totalInputTokens": number_value(input),
        "totalOutputTokens": number_value(g("output_tokens")),
        "totalCacheCreationTokens": number_value(g("cache_creation_tokens")),
        "totalCacheReadTokens": number_value(cache_read),
        "totalCacheCreation5mTokens": number_value(g("cache_creation_5m_tokens")),
        "totalCacheCreation1hTokens": number_value(g("cache_creation_1h_tokens")),
        "cacheHitRate": number_value(if prompt > 0.0 { (cache_read / prompt).min(1.0) } else { 0.0 }),
        "avgDurationMs": avg("avg_duration_ms"),
        "avgTtftMs": avg("avg_ttft_ms"),
    })
}

fn summary_select_columns() -> String {
    format!(
        "
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS success,
               COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS errors,
               COALESCE(SUM(total_cost), 0) AS cost,
               COALESCE(SUM(actual_cost), 0) AS actual_cost,
               COALESCE(SUM(input_tokens), 0) AS input_tokens,
               COALESCE(SUM(output_tokens), 0) AS output_tokens,
               COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
               COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
               COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
               COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
               COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
               AVG(duration_ms) AS avg_duration_ms,
               AVG(first_token_ms) AS avg_ttft_ms",
        success_pred(),
        error_pred()
    )
}

/// `aggregateScannedSummaryRows(rawRows, keep)`.
fn aggregate_scanned(raw: &[Value], keep: impl Fn(&Value) -> bool) -> Value {
    let rows: Vec<Value> = raw
        .iter()
        .map(vm2_core::errors::class::enrich_log_row)
        .filter(|r| keep(r))
        .collect();
    let keys = [
        "input_tokens",
        "output_tokens",
        "cache_creation_tokens",
        "cache_read_tokens",
        "cache_creation_5m_tokens",
        "cache_creation_1h_tokens",
        "prompt_tokens",
    ];
    let mut acc: Map<String, Value> = Map::new();
    let (mut success, mut errors, mut cost, mut actual) = (0f64, 0f64, 0f64, 0f64);
    let mut sums = [0f64; 7];
    let (mut dur_sum, mut dur_n, mut ttft_sum, mut ttft_n) = (0f64, 0f64, 0f64, 0f64);
    for r in &rows {
        if r.get("error_class")
            .is_some_and(vm2_store::jscompat_local::truthy)
        {
            errors += 1.0;
        } else if let Some(st) = r.get("status").filter(|v| !v.is_null()) {
            if vm2_store::jscompat_local::to_number(st) < 400.0 {
                success += 1.0;
            }
        }
        cost += num(r.get("total_cost"));
        actual += num(r.get("actual_cost"));
        for (i, k) in keys.iter().enumerate() {
            sums[i] += num(r.get(*k));
        }
        if r.get("duration_ms").is_some_and(|v| !v.is_null()) {
            dur_sum += num(r.get("duration_ms"));
            dur_n += 1.0;
        }
        if r.get("first_token_ms").is_some_and(|v| !v.is_null()) {
            ttft_sum += num(r.get("first_token_ms"));
            ttft_n += 1.0;
        }
    }
    acc.insert("requests".into(), number_value(rows.len() as f64));
    acc.insert("success".into(), number_value(success));
    acc.insert("errors".into(), number_value(errors));
    acc.insert("cost".into(), number_value(cost));
    acc.insert("actual_cost".into(), number_value(actual));
    for (i, k) in keys.iter().enumerate() {
        acc.insert((*k).into(), number_value(sums[i]));
    }
    acc.insert(
        "avg_duration_ms".into(),
        if dur_n > 0.0 {
            number_value(dur_sum / dur_n)
        } else {
            Value::Null
        },
    );
    acc.insert(
        "avg_ttft_ms".into(),
        if ttft_n > 0.0 {
            number_value(ttft_sum / ttft_n)
        } else {
            Value::Null
        },
    );
    to_summary(&Value::Object(acc))
}

/// `_summaryPgAsync(pool, filters)`.
pub async fn summary_data(d: &UsageDeps, filters: &Map<String, Value>) -> Result<Value, String> {
    let view = d.store.usage_logs_view(Some(d.muted()));
    let (sessions, _, _) = super::logs::session_context(d, &view, filters, false, d.store.now_ms())
        .await
        .map_err(|e| e.to_string())?;
    let mut b = build_filter(filters, &d.muted(), false, &sessions);
    let cond = b.where_sql();
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    if b.sql_only_summary() {
        let sql = format!(
            "{}\n        FROM usage_logs {cond}\n      ",
            summary_select_columns()
        );
        let row = c
            .query_one(&sql, &b.param_refs())
            .await
            .map_err(|e| e.to_string())?;
        return Ok(to_summary(&row_json(&row)));
    }
    let pl = b.bind(SUMMARY_SCAN_CAP);
    let sql = format!(
        "SELECT *, ({PROMPT_TOKENS_SQL}) AS prompt_tokens FROM usage_logs {cond} ORDER BY created_at DESC, id DESC LIMIT {pl}"
    );
    let rows = c
        .query(&sql, &b.param_refs())
        .await
        .map_err(|e| e.to_string())?;
    Ok(aggregate_scanned(&rows_json(&rows), |r| b.keep(r)))
}

async fn summary(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let filters = usage_log_filters(&auth, &q);
    let bypass = q.flag("refresh");
    let params = json!({
        "scope": "pg",
        "role": auth.identity().role.as_str(),
        "filters": Value::Object(filters.clone()),
        "muted": d.muted(),
    });
    let d2 = d.clone();
    let load = loader(move || {
        let d = d2.clone();
        let filters = filters.clone();
        async move { Ok(ok(summary_data(&d, &filters).await?)) }
    });
    match d
        .cache
        .snapshot("logs-summary", &params, load, 15_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &e.value,
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => cache_failed(&e),
    }
}

// ------------------------------------------------------------------------------ filter options

/// ICU root collation order of the ASCII punctuation that occurs in slot ids.
const PUNCT_ORDER: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// `a.localeCompare(b)` approximated for ids (punctuation < digits < letters, case-insensitive first).
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| -> Vec<(u8, u32)> {
        s.chars()
            .map(|c| {
                if let Some(p) = PUNCT_ORDER.find(c) {
                    (1, p as u32)
                } else if c.is_ascii_digit() {
                    (2, c as u32)
                } else if c.is_alphabetic() {
                    (3, c.to_lowercase().next().unwrap_or(c) as u32)
                } else if c.is_whitespace() {
                    (0, c as u32)
                } else {
                    (1, 100 + c as u32)
                }
            })
            .collect()
    };
    key(a).cmp(&key(b)).then_with(|| {
        // Tertiary: lowercase before uppercase.
        let case = |s: &str| -> Vec<bool> { s.chars().map(char::is_uppercase).collect() };
        case(a).cmp(&case(b))
    })
}

/// `buildVmFilterOptions(vmIds, names)`.
pub fn build_vm_filter_options(vm_ids: &[String], names: &Names) -> Vec<Value> {
    let order = |p: Option<&str>| match p {
        Some("anthropic") => 0,
        Some("openai") => 1,
        Some("gemini") => 2,
        _ => 99,
    };
    let mut items: Vec<(i32, f64, String, Value)> = vm_ids
        .iter()
        .map(|id| {
            let slot = logview::lookup_slot(&names.slots, Some(id), None);
            let raw_vm_name = names.vms.get(id).cloned();
            let code = slot.map(|s| s.slot_code.clone()).filter(|c| !c.is_empty());
            let email = slot.and_then(|s| s.email.clone()).filter(|e| !e.is_empty());
            let provider = slot
                .map(|s| s.provider.clone())
                .filter(|p| !p.is_empty())
                .or_else(|| logview::is_gemini_raw_id(id).then(|| "gemini".to_owned()));
            let name = raw_vm_name
                .filter(|n| !n.is_empty())
                .or_else(|| slot.and_then(|s| s.display_name.clone()).filter(|n| !n.is_empty()))
                .or_else(|| code.clone())
                .unwrap_or_else(|| id.clone());
            let seq = slot.map(|s| s.slot_seq as f64).unwrap_or(f64::INFINITY);
            let v = json!({ "id": id, "name": name, "code": code, "email": email, "provider": provider });
            (order(provider.as_deref()), seq, id.clone(), v)
        })
        .collect();
    items.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| locale_compare(&a.2, &b.2))
    });
    items.into_iter().map(|i| i.3).collect()
}

fn cmp_js_default(a: &str, b: &str) -> std::cmp::Ordering {
    vm2_store::jscompat_local::cmp_utf16(a, b)
}

/// `filterOptionsAsync({ owner_user_id })` value (raw PG options + names).
pub async fn filter_options_data(d: &UsageDeps, owner: Option<&str>) -> Result<Value, String> {
    let owner_id = owner
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let own = owner_pred_pg_boxed(owner_id.as_deref(), 1);
    let recent_where = own
        .as_ref()
        .map(|(s, _)| format!("WHERE {s}"))
        .unwrap_or_default();
    let branch = |col: &str, numeric: bool| {
        format!(
            "(SELECT '{col}'::text AS kind, {col}::text AS v, MAX(created_at) AS max_at FROM recent WHERE {col} IS NOT NULL{} GROUP BY {col} ORDER BY MAX(created_at) DESC LIMIT {OPTION_LIMIT})",
            if numeric {
                String::new()
            } else {
                format!(" AND {col} <> ''")
            }
        )
    };
    let mut branches = vec![
        branch("model", false),
        branch("requested_model", false),
        branch("protocol", false),
        branch("path", false),
        branch("status", true),
        branch("vm_id", false),
    ];
    if owner_id.is_some() {
        branches.push(branch("final_account_id", false));
        branches.push(branch("account_id", false));
    }
    let recent_sql = format!(
        "
      WITH recent AS MATERIALIZED (
        SELECT created_at, model, requested_model, protocol, path, status, vm_id, account_id, final_account_id
        FROM usage_logs {recent_where}
        ORDER BY created_at DESC
        LIMIT {RECENT_SCAN}
      )
      SELECT kind, v FROM (
        {}
      ) AS opts
      ORDER BY kind, max_at DESC
    ",
        branches.join("\n        UNION ALL\n        ")
    );
    let pool = d.store.db();
    let q = |sql: String, params: Vec<String>| async move {
        let c = pool.heavy().await.map_err(|e| e.to_string())?;
        let p: Vec<&(dyn ToSql + Sync)> = params.iter().map(|s| s as &(dyn ToSql + Sync)).collect();
        c.query(&sql, &p)
            .await
            .map(|r| rows_json(&r))
            .map_err(|e| e.to_string())
    };
    let mut buckets: std::collections::HashMap<String, Vec<String>> = Default::default();
    let collect = |rows: &[Value], buckets: &mut std::collections::HashMap<String, Vec<String>>| {
        for r in rows {
            let kind = r
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(v) = r.get("v").and_then(Value::as_str) {
                buckets.entry(kind).or_default().push(v.to_owned());
            }
        }
    };
    let (users, keys, vm_ids, account_ids);
    if let Some(oid) = &owner_id {
        if let Some((_, boxed_param)) = own {
            if vm2_store::usage_logs_view::owner_key_scope(oid).is_some() {
                let c = pool.heavy().await.map_err(|e| e.to_string())?;
                let rows = c
                    .query(&recent_sql, &[boxed_param.as_ref()])
                    .await
                    .map(|r| rows_json(&r))
                    .map_err(|e| e.to_string())?;
                collect(&rows, &mut buckets);
                users = Vec::new();
                keys = Vec::new();
                let bucket = |k: &str| -> Vec<Value> {
                    buckets
                        .get(k)
                        .map(|v| v.iter().map(|s| json!(s)).collect())
                        .unwrap_or_default()
                };
                vm_ids = uniq_ids(bucket("vm_id").iter().map(Some));
                let mut accs = bucket("final_account_id");
                accs.extend(bucket("account_id"));
                account_ids = uniq_ids(accs.iter().map(Some));
            } else {
                let (u, k, g, v, r) = tokio::join!(
                    q("SELECT id, username, email FROM users WHERE id = $1".into(), vec![oid.clone()]),
                    q(
                        "SELECT id, name, user_id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL ORDER BY name".into(),
                        vec![oid.clone()]
                    ),
                    q(
                        "SELECT env_id FROM gemini_environment_owners WHERE owner_user_id = $1".into(),
                        vec![oid.clone()]
                    ),
                    q("SELECT id FROM vms WHERE owner_user_id = $1".into(), vec![oid.clone()]),
                    q(recent_sql.clone(), vec![oid.clone()]),
                );
                collect(&r?, &mut buckets);
                users = u?;
                keys = k?;
                let gem: Vec<Value> = g
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|r| {
                        r.get("env_id")
                            .filter(|v| vm2_store::jscompat_local::truthy(v))
                    })
                    .map(|v| json!(format!("gemini:{}", to_js_string(v))))
                    .collect();
                let vrows = v?;
                let bucket = |k: &str| -> Vec<Value> {
                    buckets
                        .get(k)
                        .map(|v| v.iter().map(|s| json!(s)).collect())
                        .unwrap_or_default()
                };
                let mut all: Vec<Value> = vrows
                    .iter()
                    .map(|r| r.get("id").cloned().unwrap_or(Value::Null))
                    .collect();
                all.extend(gem);
                all.extend(bucket("vm_id"));
                vm_ids = uniq_ids(all.iter().map(Some));
                let mut accs = bucket("final_account_id");
                accs.extend(bucket("account_id"));
                account_ids = uniq_ids(accs.iter().map(Some));
            }
        } else {
            users = Vec::new();
            keys = Vec::new();
            vm_ids = Vec::new();
            account_ids = Vec::new();
        }
    } else {
        let (u, k, s, v, a, r) = tokio::join!(
            q(
                "SELECT id, username, email FROM users WHERE deleted_at IS NULL ORDER BY username"
                    .into(),
                vec![]
            ),
            q(
                "SELECT id, name, user_id FROM api_keys WHERE deleted_at IS NULL ORDER BY name"
                    .into(),
                vec![]
            ),
            q(
                "SELECT slot_id, active FROM slot_identities ORDER BY provider ASC, slot_seq ASC"
                    .into(),
                vec![]
            ),
            q("SELECT id FROM vms ORDER BY id".into(), vec![]),
            q(
                "SELECT id FROM accounts WHERE deleted_at IS NULL ORDER BY id".into(),
                vec![]
            ),
            q(recent_sql.clone(), vec![]),
        );
        collect(&r?, &mut buckets);
        users = u?;
        keys = k?;
        let mut active: Vec<Value> = Vec::new();
        let mut inactive: std::collections::HashSet<String> = Default::default();
        for r in s.unwrap_or_default() {
            let Some(id) = r
                .get("slot_id")
                .filter(|v| vm2_store::jscompat_local::truthy(v))
            else {
                continue;
            };
            let act = r.get("active");
            let is_active =
                act.is_some_and(|a| a.as_f64() == Some(1.0) || a.as_bool() == Some(true));
            if is_active {
                active.push(id.clone());
            } else {
                inactive.insert(to_js_string(id));
            }
        }
        let mut all = active;
        all.extend(
            v?.iter()
                .map(|r| r.get("id").cloned().unwrap_or(Value::Null)),
        );
        all.extend(
            buckets
                .get("vm_id")
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|id| logview::is_gemini_raw_id(id) && !inactive.contains(id))
                .map(Value::String),
        );
        vm_ids = uniq_ids(all.iter().map(Some));
        account_ids = a?
            .iter()
            .map(|r| r.get("id").map(to_js_string).unwrap_or_default())
            .collect::<Vec<_>>();
    }
    let names = logview::lookup_names(
        &d.store,
        &NameIds {
            vm_ids: vm_ids.clone(),
            account_ids: {
                let mut v: Vec<String> = Vec::new();
                for a in account_ids.iter().filter(|s| !s.is_empty()) {
                    if !v.contains(a) {
                        v.push(a.clone());
                    }
                }
                v
            },
            ..Default::default()
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut models: Vec<String> = Vec::new();
    for v in buckets
        .get("model")
        .into_iter()
        .flatten()
        .chain(buckets.get("requested_model").into_iter().flatten())
    {
        if !v.is_empty() && !models.contains(v) {
            models.push(v.clone());
        }
    }
    models.sort_by(|a, b| cmp_js_default(a, b));
    let sorted = |k: &str| -> Vec<String> {
        let mut v = buckets.get(k).cloned().unwrap_or_default();
        v.sort_by(|a, b| cmp_js_default(a, b));
        v
    };
    let mut status: Vec<f64> = buckets
        .get("status")
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|s| vm2_store::jscompat_local::string_to_number(s))
        .collect();
    status.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let str_id = |v: Option<&Value>| v.map(to_js_string).unwrap_or_else(|| "undefined".into());
    let truthy_str = |v: Option<&Value>| -> Option<String> {
        v.filter(|v| vm2_store::jscompat_local::truthy(v))
            .map(to_js_string)
    };
    Ok(json!({
        "users": users.iter().map(|u| {
            let id = str_id(u.get("id"));
            let name = truthy_str(u.get("username")).or_else(|| truthy_str(u.get("email"))).unwrap_or_else(|| id.clone());
            json!({ "id": id, "name": name })
        }).collect::<Vec<_>>(),
        "keys": keys.iter().map(|k| {
            let id = str_id(k.get("id"));
            let name = truthy_str(k.get("name")).unwrap_or_else(|| id.clone());
            json!({ "id": id, "name": name, "userId": k.get("user_id").cloned().unwrap_or(Value::Null) })
        }).collect::<Vec<_>>(),
        "vms": build_vm_filter_options(&vm_ids, &names),
        "accounts": account_ids.iter().map(|id| {
            json!({ "id": id, "name": names.accounts.get(id).cloned().unwrap_or_else(|| id.clone()) })
        }).collect::<Vec<_>>(),
        "models": models,
        "protocols": sorted("protocol"),
        "endpoints": sorted("path"),
        "statusCodes": status.into_iter().map(number_value).collect::<Vec<_>>(),
    }))
}

async fn filter_options(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let bypass = q.flag("refresh");
    let owner = tenant_id(&auth);
    let params = json!({ "owner": owner.clone().unwrap_or_else(|| "__all__".into()) });
    let d2 = d.clone();
    let load = loader(move || {
        let d = d2.clone();
        let owner = owner.clone();
        async move { filter_options_data(&d, owner.as_deref()).await }
    });
    match d
        .cache
        .swr("filter-options", &params, load, 60_000, 180_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &ok((*e.value).clone()),
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => cache_failed(&e),
    }
}

// ------------------------------------------------------------------------------ session suggestions

pub async fn session_suggestions_data(
    d: &UsageDeps,
    q: &str,
    limit: Option<&str>,
    owner: Option<&str>,
) -> vm2_store::Result<Value> {
    let n = clamp_int(limit, 1, 50, 20);
    let prefix = js_trim(q).to_owned();
    let mut params: Params = Vec::new();
    let sql = if !prefix.is_empty() {
        let mut wh = vec![
            "outbound_session_id >= $1".to_owned(),
            "outbound_session_id < $2".to_owned(),
        ];
        params.push(Box::new(prefix.clone()));
        params.push(Box::new(format!("{prefix}\u{ffff}")));
        if let Some((s, p)) = owner_pred_pg_boxed(owner, 3) {
            wh.push(s);
            params.push(p);
        }
        params.push(Box::new(n));
        format!(
            "SELECT outbound_session_id AS sid FROM usage_logs WHERE {} GROUP BY outbound_session_id ORDER BY MAX(created_at) DESC LIMIT ${}",
            wh.join(" AND "),
            params.len()
        )
    } else {
        let mut wh = vec!["outbound_session_id IS NOT NULL".to_owned()];
        if let Some((s, p)) = owner_pred_pg_boxed(owner, 1) {
            wh.push(s);
            params.push(p);
        }
        params.push(Box::new(n));
        format!(
            "SELECT sid FROM (SELECT outbound_session_id AS sid, created_at FROM usage_logs WHERE {} ORDER BY created_at DESC LIMIT {RECENT_SCAN}) _recent GROUP BY sid ORDER BY MAX(created_at) DESC LIMIT ${}",
            wh.join(" AND "),
            params.len()
        )
    };
    let c = d.store.db().heavy().await?;
    let rows = c.query(&sql, &refs(&params)).await?;
    Ok(Value::Array(
        rows.iter().map(|r| crate::pgrow::col_json(r, 0)).collect(),
    ))
}

async fn session_suggestions(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let owner = tenant_id(&auth);
    match session_suggestions_data(
        &d,
        q.get("q").unwrap_or(""),
        q.get("limit"),
        owner.as_deref(),
    )
    .await
    {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => store_failed(&e),
    }
}

// ------------------------------------------------------------------------------ active sessions

/// `loadOwnerKeyIdsAsync(db, owner)` (errors → empty). Supports `keys:<id>,<id>` scoped owner.
pub async fn owner_key_ids(d: &UsageDeps, owner: &str) -> Vec<String> {
    if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(owner) {
        return scoped;
    }
    let Ok(c) = d.store.db().heavy().await else {
        return Vec::new();
    };
    match c
        .query(
            "SELECT id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL",
            &[&owner],
        )
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| r.try_get::<_, Option<String>>(0).ok().flatten())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn active_sessions_sql(owner: bool, keys: bool) -> String {
    let cols = "id, session_id, scheduler_session_id, outbound_session_id, created_at, has_tools, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost, user_id, api_key_id, vm_id, model, status, duration_ms, final_account_id, account_id";
    let (scoped, limit_ph) = if owner {
        let mut branches = vec![
            format!(
                "SELECT {cols} FROM usage_logs WHERE user_id = $2 AND created_at >= $1 AND outbound_session_id IS NOT NULL"
            ),
            format!(
                "SELECT {cols} FROM usage_logs WHERE vm_owner_user_id = $2 AND created_at >= $1 AND outbound_session_id IS NOT NULL"
            ),
        ];
        if keys {
            branches.push(format!("SELECT {cols} FROM usage_logs WHERE api_key_id = ANY($3::text[]) AND created_at >= $1 AND outbound_session_id IS NOT NULL"));
        }
        (
            branches.join("\n          UNION\n          "),
            if keys { "$4" } else { "$3" },
        )
    } else {
        (
            format!(
                "SELECT {cols} FROM usage_logs WHERE created_at >= $1 AND outbound_session_id IS NOT NULL"
            ),
            "$2",
        )
    };
    let owner_sql = if owner {
        format!(
            " AND (p.user_id = $2 OR p.vm_owner_user_id = $2{})",
            if keys {
                " OR p.api_key_id = ANY($3::text[])"
            } else {
                ""
            }
        )
    } else {
        String::new()
    };
    let cs = CLIENT_SESSION_SQL;
    let ck = conversation_key_sql();
    format!(
        "
      WITH scoped AS (
        {scoped}
      ),
      keyed AS (
        SELECT *,
               COALESCE({cs}, FIRST_VALUE(outbound_session_id) OVER (
                 PARTITION BY {ck}
                 ORDER BY created_at DESC, id DESC
               )) AS sid
        FROM scoped
      ),
      outbounds AS (
        SELECT sid, STRING_AGG(outbound_session_id, ',') AS outbound_ids
        FROM (SELECT DISTINCT sid, outbound_session_id FROM keyed WHERE {cs} IS NULL) AS d
        GROUP BY sid
      ),
      ranked AS (
        SELECT *,
               ROW_NUMBER() OVER (PARTITION BY sid ORDER BY created_at DESC, id DESC) AS rn
        FROM keyed LEFT JOIN outbounds USING (sid)
      ),
      agg AS (
        SELECT sid,
               MAX(created_at) AS last_at,
               MIN(created_at) AS first_at,
               COUNT(*) AS requests,
               SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)) AS tokens,
               COALESCE(SUM(total_cost), 0) AS cost,
               SUM(COALESCE(has_tools, 0)) AS tool_requests,
               MAX(CASE WHEN {cs} IS NULL
                         AND scheduler_session_id NOT LIKE '%:bg:%'
                        THEN scheduler_session_id END) AS scheduler_key
        FROM ranked
        GROUP BY sid
      ),
      flagged AS (
        SELECT sid, last_at, first_at, requests, tokens, cost,
               CASE
                 WHEN requests <> 1 OR tool_requests <> 0 THEN 0
                 WHEN EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.session_id = agg.sid AND p.created_at < $1{owner_sql}
                 ) THEN 0
                 WHEN EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.outbound_session_id = agg.sid AND p.created_at < $1{owner_sql}
                     AND (p.session_id IS NULL OR p.session_id IN ('', '第三方'))
                 ) THEN 0
                 WHEN agg.scheduler_key IS NOT NULL AND EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.scheduler_session_id = agg.scheduler_key AND p.created_at < $1{owner_sql}
                 ) THEN 0
                 ELSE 1
               END AS one_off
        FROM agg
      ),
      totals AS (
        SELECT COUNT(*) AS total,
               COALESCE(SUM(one_off), 0) AS one_off_total
        FROM flagged
      )
      SELECT a.sid, a.last_at, a.first_at, a.requests, a.tokens, a.cost, a.one_off,
             r.session_id AS client_session_id, r.outbound_ids, r.user_id, r.api_key_id, r.vm_id, r.model, r.status, r.duration_ms,
             COALESCE(r.final_account_id, r.account_id) AS account,
             t.total AS _total, t.one_off_total AS _one_off_total
      FROM flagged a
      JOIN ranked r ON r.sid = a.sid AND r.rn = 1
      CROSS JOIN totals t
      ORDER BY a.last_at DESC
      LIMIT {limit_ph}
    "
    )
}

/// `mapRawActiveSessionRow(r, names)`.
fn map_active_session(r: &Value, names: &Names) -> Value {
    let sv = logview::resolve_log_slot_view(r.get("vm_id"), r.get("account"), names);
    let name_of = |k: &str, map: &std::collections::HashMap<String, String>| match r.get(k) {
        Some(v) if vm2_store::jscompat_local::truthy(v) => map
            .get(&to_js_string(v))
            .map(|s| json!(s))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let filter_id = match r.get("outbound_ids") {
        Some(v) if vm2_store::jscompat_local::truthy(v) => v.clone(),
        _ => r.get("sid").cloned().unwrap_or(Value::Null),
    };
    json!({
        "sessionId": r.get("sid").cloned().unwrap_or(Value::Null),
        "filterId": filter_id,
        "oneOff": r.get("one_off").and_then(Value::as_f64) == Some(1.0),
        "clientSessionId": logview::client_session_id_of(r.get("client_session_id")),
        "userName": name_of("user_id", &names.users),
        "keyName": name_of("api_key_id", &names.keys),
        "providerName": sv.provider_name,
        "vmId": logview::or_null(r, "vm_id"),
        "vmName": sv.vm_name,
        "vmCode": sv.vm_code,
        "vmEmail": sv.vm_email,
        "vmDisplayName": sv.vm_display_name,
        "model": logview::or_null(r, "model"),
        "firstAt": r.get("first_at").cloned().unwrap_or(Value::Null),
        "lastAt": r.get("last_at").cloned().unwrap_or(Value::Null),
        "requests": number_value(num(r.get("requests"))),
        "lastStatus": nullable_num(r.get("status")),
        "lastDurationMs": nullable_num(r.get("duration_ms")),
        "totalTokens": number_value(num(r.get("tokens"))),
        "totalCost": number_value(num(r.get("cost"))),
    })
}

/// `activeSessionsAsync` base (PG rows + names), before the live overlay.
pub async fn active_sessions_base(
    d: &UsageDeps,
    mins: i64,
    n: i64,
    owner: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let since = iso_from_ms(now - mins * 60_000);
    let owner_id = owner
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let keys = match &owner_id {
        Some(o) => owner_key_ids(d, o).await,
        None => Vec::new(),
    };
    let sql = active_sessions_sql(owner_id.is_some(), !keys.is_empty());
    let mut params: Params = vec![Box::new(since)];
    if let Some(o) = &owner_id {
        params.push(Box::new(o.clone()));
        if !keys.is_empty() {
            params.push(Box::new(keys));
        }
    }
    params.push(Box::new(n));
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let rows = rows_json(
        &c.query(&sql, &refs(&params))
            .await
            .map_err(|e| e.to_string())?,
    );
    drop(c);
    let total = rows.first().map(|r| num(r.get("_total"))).unwrap_or(0.0);
    let one_off = rows
        .first()
        .map(|r| num(r.get("_one_off_total")))
        .unwrap_or(0.0);
    let names = logview::lookup_names(
        &d.store,
        &NameIds {
            user_ids: uniq_ids(rows.iter().map(|r| r.get("user_id"))),
            key_ids: uniq_ids(rows.iter().map(|r| r.get("api_key_id"))),
            vm_ids: uniq_ids(rows.iter().map(|r| r.get("vm_id"))),
            account_ids: uniq_ids(rows.iter().map(|r| r.get("account"))),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(json!({
        "minutes": mins,
        "total": number_value(total),
        "oneOffTotal": number_value(one_off),
        "sessions": rows.iter().map(|r| map_active_session(r, &names)).collect::<Vec<_>>(),
    }))
}

async fn active_sessions(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let mins = clamp_int(q.get("minutes"), 1, 1440, 5);
    let n = clamp_int(q.get("limit"), 1, 200, 50);
    let owner = tenant_id(&auth);
    let bypass = q.flag("refresh");
    let now = d.store.now_ms();
    let params = json!({
        "minutes": mins,
        "limit": n,
        "owner": owner.clone().unwrap_or_else(|| "__all__".into()),
    });
    let d2 = d.clone();
    let owner2 = owner.clone();
    let load = loader(move || {
        let d = d2.clone();
        let owner = owner2.clone();
        async move { active_sessions_base(&d, mins, n, owner.as_deref(), now).await }
    });
    let base = match d
        .cache
        .swr("active-sessions", &params, load, 5_000, 15_000, bypass)
        .await
    {
        Ok(e) => e.value,
        Err(e) => return cache_failed(&e),
    };
    let data =
        crate::live_logs::overlay_active_sessions(&d, &base, mins, n, owner.as_deref(), now).await;
    send_cached_json(&meta, StatusCode::OK, &ok(data), None, None)
}

// ------------------------------------------------------------------------------ overview

/// `formatOverviewResult(today, yesterday, activeSessions, rpm)`.
fn format_overview(today: &Value, yesterday: &Value, active: &Value, rpm: &Value) -> Value {
    let t = |k: &str| num(today.get(k));
    let avg = |v: Option<&Value>| match v {
        None | Some(Value::Null) => Value::Null,
        Some(v) => number_value(math_round(vm2_store::jscompat_local::to_number(v))),
    };
    let input = t("input_tokens");
    let output = t("output_tokens");
    let cache_read = t("cache_read_tokens");
    let cache_creation = t("cache_creation_tokens");
    let prompt = t("prompt_tokens");
    json!({
        "activeSessions": number_value(num(Some(active))),
        "rpm": number_value(num(Some(rpm))),
        "todayRequests": number_value(t("requests")),
        "todayCost": number_value(t("cost")),
        "todayActualCost": number_value(t("actual_cost")),
        "todayErrors": number_value(t("errors")),
        "todayTokens": number_value(input + output + cache_read + cache_creation),
        "todayInputTokens": number_value(input),
        "todayOutputTokens": number_value(output),
        "todayCacheReadTokens": number_value(cache_read),
        "todayCacheCreationTokens": number_value(cache_creation),
        "todayCacheCreation5mTokens": number_value(t("cache_creation_5m_tokens")),
        "todayCacheCreation1hTokens": number_value(t("cache_creation_1h_tokens")),
        "todayCacheHitRate": number_value(if prompt > 0.0 { (cache_read / prompt).min(1.0) } else { 0.0 }),
        "todayAvgDurationMs": avg(today.get("avg_duration_ms")),
        "todayAvgTtftMs": avg(today.get("avg_ttft_ms")),
        "yesterdayRequests": number_value(num(yesterday.get("requests"))),
        "yesterdayCost": number_value(num(yesterday.get("cost"))),
        "yesterdayAvgDurationMs": avg(yesterday.get("avg_duration_ms")),
    })
}

/// `_overviewPgAsync(pool, { tz, owner_user_id, now })`.
pub async fn overview_data(
    d: &UsageDeps,
    zone: &str,
    owner: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let today_start = crate::tz::zoned_day_start_ms(zone, now, 0);
    let y_start = crate::tz::zoned_day_start_ms(zone, now, -1);
    let y_end = today_start.min(y_start + (now - today_start));
    let active_start = now - 5 * 60_000;
    let minute_start = now - 60_000;
    let recent_start = today_start.min(active_start);
    let mut rp: Params = vec![
        Box::new(iso_from_ms(recent_start)),
        Box::new(iso_from_ms(now + 1)),
        Box::new(iso_from_ms(today_start)),
        Box::new(iso_from_ms(active_start)),
        Box::new(iso_from_ms(minute_start)),
    ];
    let mut rw = vec!["created_at >= $1".to_owned(), "created_at < $2".to_owned()];
    if let Some((s, p)) = owner_pred_pg_boxed(owner, rp.len() + 1) {
        rw.push(s);
        rp.push(p);
    }
    let ck = conversation_key_sql();
    let ep = error_pred();
    let recent_sql = format!(
        "
      SELECT COUNT(*) FILTER (WHERE created_at >= $3) AS requests,
             COUNT(*) FILTER (WHERE created_at >= $3 AND {ep}) AS errors,
             COALESCE(SUM(total_cost) FILTER (WHERE created_at >= $3), 0) AS cost,
             COALESCE(SUM(actual_cost) FILTER (WHERE created_at >= $3), 0) AS actual_cost,
             COALESCE(SUM(input_tokens) FILTER (WHERE created_at >= $3), 0) AS input_tokens,
             COALESCE(SUM(output_tokens) FILTER (WHERE created_at >= $3), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_tokens,
             COALESCE(SUM(cache_creation_5m_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_5m_tokens,
             COALESCE(SUM(cache_creation_1h_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_1h_tokens,
             COALESCE(SUM({PROMPT_TOKENS_SQL}) FILTER (WHERE created_at >= $3), 0) AS prompt_tokens,
             AVG(duration_ms) FILTER (WHERE created_at >= $3) AS avg_duration_ms,
             AVG(first_token_ms) FILTER (WHERE created_at >= $3) AS avg_ttft_ms,
             COUNT(DISTINCT CASE WHEN outbound_session_id IS NOT NULL THEN {ck} END)
               FILTER (WHERE created_at >= $4) AS active_sessions,
             COUNT(*) FILTER (WHERE created_at >= $5) AS rpm
      FROM usage_logs WHERE {}
      ",
        rw.join(" AND ")
    );
    let pool = d.store.db();
    let run = |sql: String, params: Params| async move {
        let c = pool.heavy().await.map_err(|e| e.to_string())?;
        c.query_one(&sql, &refs(&params))
            .await
            .map(|r| row_json(&r))
            .map_err(|e| e.to_string())
    };
    let yesterday = async {
        if y_end > y_start {
            let mut yp: Params = vec![Box::new(iso_from_ms(y_start)), Box::new(iso_from_ms(y_end))];
            let mut yw = vec!["created_at >= $1".to_owned(), "created_at < $2".to_owned()];
            if let Some((s, p)) = owner_pred_pg_boxed(owner, yp.len() + 1) {
                yw.push(s);
                yp.push(p);
            }
            run(
                format!(
                    "
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(total_cost), 0) AS cost,
               AVG(duration_ms) AS avg_duration_ms
        FROM usage_logs WHERE {}
        ",
                    yw.join(" AND ")
                ),
                yp,
            )
            .await
        } else {
            Ok(json!({ "requests": 0, "cost": 0, "avg_duration_ms": null }))
        }
    };
    let (recent, yesterday) = tokio::join!(run(recent_sql, rp), yesterday);
    let recent = recent?;
    let yesterday = yesterday?;
    Ok(format_overview(
        &recent,
        &yesterday,
        recent.get("active_sessions").unwrap_or(&Value::Null),
        recent.get("rpm").unwrap_or(&Value::Null),
    ))
}

async fn overview(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let zone = crate::tz::report_timezone(q.get("tz").filter(|s| !s.is_empty()).unwrap_or("UTC"));
    let owner = tenant_id(&auth);
    let bypass = q.flag("refresh");
    let now = d.store.now_ms();
    let params = json!({ "tz": zone, "owner": owner.clone().unwrap_or_else(|| "__all__".into()) });
    let d2 = d.clone();
    let (zone2, owner2) = (zone.clone(), owner.clone());
    let load = loader(move || {
        let d = d2.clone();
        let (zone, owner) = (zone2.clone(), owner2.clone());
        async move { overview_data(&d, &zone, owner.as_deref(), now).await }
    });
    let (base, inflight) = tokio::join!(
        d.cache
            .swr("overview", &params, load, 5_000, 15_000, bypass),
        crate::live_logs::inflight_count(&d, owner.as_deref(), now)
    );
    let base = match base {
        Ok(e) => e.value,
        Err(e) => return cache_failed(&e),
    };
    let mut data = (*base).clone();
    if let Some(o) = data.as_object_mut() {
        o.insert("inflightCount".into(), json!(inflight));
        o.insert("inflight_count".into(), json!(inflight));
    }
    send_cached_json(&meta, StatusCode::OK, &ok(data), None, None)
}
