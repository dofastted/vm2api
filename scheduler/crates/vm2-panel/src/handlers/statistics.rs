//! `GET /api/panel/statistics` and `/statistics/leaderboard`.
//!
//! Ports panel-routes.mjs:4900-4999 + `statsParams` (:640-655) and statistics-repo.mjs on its
//! PostgreSQL path: `resolveWindow` / `bucketIndex` / `delta` / `leaderboardEntry` /
//! `zeroLeaderboardEntry` / totals accumulators / `mergeModelLeaderboardRows` / `parseWatermarkRow`
//! (:76-381), `_scopePg` / `_ownedGeminiVmIdsAsync` / `_ownedVmFilterPgAsync` /
//! `_splitDailyAndHourlyRanges` (:408-522), `_totalsTailRowAsync` / `_totalsFromPreAggAsync` /
//! `_modelSeriesFromPreAggAsync` / `_modelLeaderboardFromPreAggAsync` / `_totalsAsync` /
//! `_namesAsync` / `_vmSlotMetaAsync` / `statisticsAsync` / `leaderboardAsync` (:1216-1757).
//! Pre-aggregated rollups are read whenever the aggregator's watermark covers the window.

use super::RequestMeta;
use super::usage_logs::{PROMPT_TOKENS_SQL, success_pred};
use crate::auth::AuthContext;
use crate::logview::{self, NameIds, num};
use crate::pgrow::rows_json;
use crate::response::json;
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::{Loader, send_cached_json};
use crate::usage::{Query, UsageDeps, is_tenant, logs_owner, unavailable};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use futures_util::FutureExt;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_postgres::types::ToSql;
use vm2_store::jscompat_local::{
    iso_from_ms, js_trim, math_round, number_value, parse_date_ms, to_js_string, to_number,
};
use vm2_store::usage_logs_view::error_pred;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/statistics", get(statistics)),
        (
            Method::Get,
            "/api/panel/statistics/leaderboard",
            get(leaderboard),
        ),
        (Method::Get, "/api/panel/billing", get(billing)),
    ]
}

pub const STATS_RANGES: [&str; 4] = ["today", "7days", "30days", "thisMonth"];
pub const STATS_DIMENSIONS: [&str; 4] = ["user", "key", "model", "vm"];
pub const USER_ROLE_DIMENSIONS: [&str; 3] = ["key", "model", "vm"];
const MAX_SERIES: usize = 8;
const OTHERS_ID: &str = "__others__";
const OTHERS_NAME: &str = "其他";
const NONE_ID: &str = "__none__";
const NONE_NAME: &str = "未知";
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
const LEADERBOARD_DEFAULT: i64 = 20;
const LEADERBOARD_MAX: i64 = 100;
const PG_SLOT_SQL: &str = "substr(created_at, 1, 14) || lpad(((CAST(substr(created_at, 15, 2) AS INTEGER) / 15) * 15)::text, 2, '0')";
const TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";

fn canonical_vm_sql() -> &'static str {
    "CASE WHEN LOWER(COALESCE(via, '')) IN ('craggemini', 'gemini_api_key', 'gemini-images') AND NULLIF(vm_id, '') IS NOT NULL AND vm_id NOT LIKE 'gemini:%' THEN 'gemini:' || vm_id ELSE NULLIF(vm_id, '') END"
}

fn dimension_column(dim: &str) -> &'static str {
    match dim {
        "user" => "user_id",
        "key" => "api_key_id",
        "vm" => canonical_vm_sql(),
        _ => "model",
    }
}

type Params = Vec<Box<dyn ToSql + Sync + Send>>;

fn refs(p: &Params) -> Vec<&(dyn ToSql + Sync)> {
    p.iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

async fn q(d: &UsageDeps, sql: &str, params: &Params) -> Result<Vec<Value>, String> {
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    c.query(sql, &refs(params))
        .await
        .map(|r| rows_json(&r))
        .map_err(|e| e.to_string())
}

/// `$n::timestamptz` / `::date` placeholders bound as text (what node-postgres sends).
fn text_casts(sql: &str) -> String {
    sql.replace("::timestamptz", "::text::timestamptz")
        .replace("::date", "::text::date")
}

/// `resolveWindow(range, tz, now)`.
pub fn resolve_window(range: &str, tz: &str, now: i64) -> (i64, i64, &'static str, Vec<i64>) {
    let today = crate::tz::zoned_day_start_ms(tz, now, 0);
    if range == "today" {
        let mut b = Vec::new();
        let mut t = today;
        while t < now {
            b.push(t);
            t += HOUR_MS;
        }
        if b.is_empty() {
            b.push(today);
        }
        return (today, now, "hour", b);
    }
    let since = if range == "thisMonth" {
        let z = crate::tz::zone(tz);
        let (y, m, _, _, _, _) = crate::tz::zoned_parts(&z, now);
        crate::tz::zoned_wall_to_ms(&z, y, m, 1, 0, 0)
    } else {
        crate::tz::zoned_day_start_ms(tz, now, if range == "30days" { -29 } else { -6 })
    };
    let mut b = Vec::new();
    let mut k = 0;
    loop {
        let t = crate::tz::zoned_day_start_ms(tz, since, k);
        if t >= now {
            break;
        }
        b.push(t);
        k += 1;
    }
    if b.is_empty() {
        b.push(since);
    }
    (since, now, "day", b)
}

fn bucket_index(buckets: &[i64], ms: i64) -> usize {
    let (mut lo, mut hi) = (0usize, buckets.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if buckets[mid] <= ms {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

fn delta(cur: f64, prev: f64) -> Value {
    if prev > 0.0 {
        number_value((cur - prev) / prev)
    } else {
        Value::Null
    }
}

fn avg_or_null(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(v) => number_value(math_round(to_number(v))),
    }
}

fn leaderboard_entry(row: &Value, id: &str, name: &str) -> Map<String, Value> {
    let g = |k: &str| num(row.get(k));
    let (input, output, read, creation) = (
        g("input_tokens"),
        g("output_tokens"),
        g("cache_read_tokens"),
        g("cache_creation_tokens"),
    );
    let requests = g("requests");
    let prompt = g("prompt_tokens");
    let mut m = Map::new();
    m.insert("id".into(), json!(id));
    m.insert("name".into(), json!(name));
    m.insert("totalRequests".into(), number_value(requests));
    m.insert("successRequests".into(), number_value(g("success")));
    m.insert("errorRequests".into(), number_value(g("errors")));
    m.insert(
        "successRate".into(),
        number_value(if requests > 0.0 {
            g("success") / requests
        } else {
            0.0
        }),
    );
    m.insert(
        "totalTokens".into(),
        number_value(input + output + read + creation),
    );
    m.insert("inputTokens".into(), number_value(input));
    m.insert("outputTokens".into(), number_value(output));
    m.insert("cacheReadTokens".into(), number_value(read));
    m.insert("cacheCreationTokens".into(), number_value(creation));
    m.insert(
        "cacheCreation5mTokens".into(),
        number_value(g("cache_creation_5m_tokens")),
    );
    m.insert(
        "cacheCreation1hTokens".into(),
        number_value(g("cache_creation_1h_tokens")),
    );
    m.insert(
        "cacheHitRate".into(),
        number_value(if prompt > 0.0 {
            (read / prompt).min(1.0)
        } else {
            0.0
        }),
    );
    m.insert("totalCost".into(), number_value(g("cost")));
    m.insert("totalActualCost".into(), number_value(g("actual_cost")));
    m.insert(
        "avgDurationMs".into(),
        avg_or_null(row.get("avg_duration_ms")),
    );
    m.insert("avgTtftMs".into(), avg_or_null(row.get("avg_ttft_ms")));
    m
}

fn zero_entry(id: &str, name: &str) -> Map<String, Value> {
    leaderboard_entry(&json!({}), id, name)
}

#[derive(Default, Clone)]
struct Acc {
    v: [f64; 15],
}

const ACC_KEYS: [&str; 15] = [
    "requests",
    "errors",
    "cost",
    "actual_cost",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "cache_creation_5m_tokens",
    "cache_creation_1h_tokens",
    "prompt_tokens",
    "total_duration_ms",
    "duration_count",
    "total_ttft_ms",
    "ttft_count",
];

impl Acc {
    fn add_pre(&mut self, r: &Value) {
        let g = |k: &str| num(r.get(k));
        let (i, cr, cc) = (
            g("input_tokens"),
            g("cache_read_tokens"),
            g("cache_creation_tokens"),
        );
        let vals = [
            g("total_requests"),
            g("error_requests"),
            g("total_cost"),
            g("actual_cost"),
            i,
            g("output_tokens"),
            cr,
            cc,
            g("cache_creation_5m_tokens"),
            g("cache_creation_1h_tokens"),
            i + cr + cc,
            g("total_duration_ms"),
            g("duration_count"),
            g("total_ttft_ms"),
            g("ttft_count"),
        ];
        for (a, b) in self.v.iter_mut().zip(vals) {
            *a += b;
        }
    }
    fn add_tail(&mut self, r: &Value) {
        for (i, k) in ACC_KEYS.iter().enumerate() {
            self.v[i] += num(r.get(*k));
        }
    }
    fn finalize(&self) -> Value {
        let g = |k: &str| self.v[ACC_KEYS.iter().position(|x| *x == k).unwrap_or(0)];
        let (dc, tc) = (g("duration_count"), g("ttft_count"));
        json!({
            "requests": number_value(g("requests")),
            "errors": number_value(g("errors")),
            "cost": number_value(g("cost")),
            "actualCost": number_value(g("actual_cost")),
            "tokens": number_value(g("input_tokens") + g("output_tokens") + g("cache_read_tokens") + g("cache_creation_tokens")),
            "inputTokens": number_value(g("input_tokens")),
            "outputTokens": number_value(g("output_tokens")),
            "cacheReadTokens": number_value(g("cache_read_tokens")),
            "cacheCreationTokens": number_value(g("cache_creation_tokens")),
            "cacheCreation5mTokens": number_value(g("cache_creation_5m_tokens")),
            "cacheCreation1hTokens": number_value(g("cache_creation_1h_tokens")),
            "cacheHitRate": number_value(if g("prompt_tokens") > 0.0 { (g("cache_read_tokens") / g("prompt_tokens")).min(1.0) } else { 0.0 }),
            "avgDurationMs": if dc > 0.0 { number_value(math_round(g("total_duration_ms") / dc)) } else { Value::Null },
            "avgTtftMs": if tc > 0.0 { number_value(math_round(g("total_ttft_ms") / tc)) } else { Value::Null },
        })
    }
}

/// `finalizeTotalsRow(row)`.
fn finalize_totals_row(r: &Value) -> Value {
    let g = |k: &str| num(r.get(k));
    let (i, o, cr, cc, p) = (
        g("input_tokens"),
        g("output_tokens"),
        g("cache_read_tokens"),
        g("cache_creation_tokens"),
        g("prompt_tokens"),
    );
    json!({
        "requests": number_value(g("requests")),
        "errors": number_value(g("errors")),
        "cost": number_value(g("cost")),
        "actualCost": number_value(g("actual_cost")),
        "tokens": number_value(i + o + cr + cc),
        "inputTokens": number_value(i),
        "outputTokens": number_value(o),
        "cacheReadTokens": number_value(cr),
        "cacheCreationTokens": number_value(cc),
        "cacheCreation5mTokens": number_value(g("cache_creation_5m_tokens")),
        "cacheCreation1hTokens": number_value(g("cache_creation_1h_tokens")),
        "cacheHitRate": number_value(if p > 0.0 { (cr / p).min(1.0) } else { 0.0 }),
        "avgDurationMs": avg_or_null(r.get("avg_duration_ms")),
        "avgTtftMs": avg_or_null(r.get("avg_ttft_ms")),
    })
}

/// `parseWatermarkRow` → sealed hour.
async fn read_watermark(d: &UsageDeps) -> Option<i64> {
    let rows = q(
        d,
        "SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1",
        &Vec::new(),
    )
    .await
    .ok()?;
    let raw = rows
        .first()?
        .get("last_aggregated_at")
        .map(to_js_string)
        .unwrap_or_default();
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    parse_date_ms(raw).map(|ms| ms.div_euclid(HOUR_MS) * HOUR_MS)
}

/// (full UTC days as `[start, end)` dates, edge hour ranges).
type SplitRanges = (Option<(String, String)>, Vec<(i64, i64)>);

fn split_ranges(start: i64, end: i64) -> SplitRanges {
    let fds = (start + DAY_MS - 1).div_euclid(DAY_MS) * DAY_MS;
    let fde = end.div_euclid(DAY_MS) * DAY_MS;
    let daily = (fde > fds).then(|| {
        (
            iso_from_ms(fds)[..10].to_owned(),
            iso_from_ms(fde)[..10].to_owned(),
        )
    });
    let mut hourly = Vec::new();
    if daily.is_some() {
        if start < fds {
            hourly.push((start, fds));
        }
        if fde < end {
            hourly.push((fde, end));
        }
    } else if start < end {
        hourly.push((start, end));
    }
    (daily, hourly)
}

fn tail_sql() -> String {
    format!(
        "SELECT COUNT(*) AS requests,
              COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS errors,
              COALESCE(SUM(total_cost), 0) AS cost,
              COALESCE(SUM(actual_cost), 0) AS actual_cost,
              COALESCE(SUM(input_tokens), 0) AS input_tokens,
              COALESCE(SUM(output_tokens), 0) AS output_tokens,
              COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
              COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
              COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
              COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
              COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
              COALESCE(SUM(duration_ms), 0) AS total_duration_ms,
              COUNT(duration_ms) AS duration_count,
              COALESCE(SUM(first_token_ms), 0) AS total_ttft_ms,
              COUNT(first_token_ms) AS ttft_count
       FROM usage_logs
       WHERE created_at >= $1 AND created_at < $2",
        error_pred()
    )
}

const PRE_TOTAL_COLS: &str = "COALESCE(SUM(total_requests), 0) AS total_requests,
                      COALESCE(SUM(error_requests), 0) AS error_requests,
                      COALESCE(SUM(total_cost), 0) AS total_cost,
                      COALESCE(SUM(actual_cost), 0) AS actual_cost,
                      COALESCE(SUM(input_tokens), 0) AS input_tokens,
                      COALESCE(SUM(output_tokens), 0) AS output_tokens,
                      COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                      COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
                      COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
                      COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
                      COALESCE(SUM(total_duration_ms), 0) AS total_duration_ms,
                      COALESCE(SUM(duration_count), 0) AS duration_count,
                      COALESCE(SUM(total_ttft_ms), 0) AS total_ttft_ms,
                      COALESCE(SUM(ttft_count), 0) AS ttft_count";

/// `_totalsFromPreAggAsync(pool, since, until, wm)`.
async fn totals_from_pre_agg(
    d: &UsageDeps,
    since: i64,
    until: i64,
    sealed: Option<i64>,
) -> Option<Value> {
    let sealed = sealed?;
    let pre_start = (since + HOUR_MS - 1).div_euclid(HOUR_MS) * HOUR_MS;
    let pre_end = until.div_euclid(HOUR_MS) * HOUR_MS;
    let pre_end = pre_end.min(sealed);
    if pre_end <= pre_start {
        return None;
    }
    let (daily, hourly) = split_ranges(pre_start, pre_end);
    let mut acc = Acc::default();
    let mut pre_parts: Vec<Value> = Vec::new();
    let mut tail_parts: Vec<Value> = Vec::new();
    if let Some((a, b)) = daily {
        let sql = text_casts(&format!(
            "SELECT {PRE_TOTAL_COLS}
               FROM usage_dashboard_daily
               WHERE bucket_date >= $1::date AND bucket_date < $2::date"
        ));
        let r = q(d, &sql, &vec![Box::new(a), Box::new(b)]).await.ok()?;
        pre_parts.push(r.into_iter().next().unwrap_or(Value::Null));
    }
    for (hs, he) in hourly {
        let sql = text_casts(&format!(
            "SELECT {PRE_TOTAL_COLS}
               FROM usage_dashboard_hourly
               WHERE bucket_start >= $1::timestamptz AND bucket_start < $2::timestamptz"
        ));
        let r = q(
            d,
            &sql,
            &vec![Box::new(iso_from_ms(hs)), Box::new(iso_from_ms(he))],
        )
        .await
        .ok()?;
        pre_parts.push(r.into_iter().next().unwrap_or(Value::Null));
    }
    if since < pre_start {
        let r = q(
            d,
            &tail_sql(),
            &vec![
                Box::new(iso_from_ms(since)),
                Box::new(iso_from_ms(pre_start)),
            ],
        )
        .await
        .ok()?;
        tail_parts.push(r.into_iter().next().unwrap_or(Value::Null));
    }
    if pre_end < until {
        let r = q(
            d,
            &tail_sql(),
            &vec![Box::new(iso_from_ms(pre_end)), Box::new(iso_from_ms(until))],
        )
        .await
        .ok()?;
        tail_parts.push(r.into_iter().next().unwrap_or(Value::Null));
    }
    // Node adds the parts in task order: daily, hourly edges, then the tails.
    for p in &pre_parts {
        if !p.is_null() {
            acc.add_pre(p);
        }
    }
    for p in &tail_parts {
        if !p.is_null() {
            acc.add_tail(p);
        }
    }
    Some(acc.finalize())
}

/// `_scopePg(since, until, owner, extra)`.
fn scope_pg(
    since: i64,
    until: i64,
    owner: Option<&str>,
    extra: Option<(String, Params)>,
) -> (String, Params) {
    let mut wh = vec!["created_at >= $1".to_owned(), "created_at < $2".to_owned()];
    let mut p: Params = vec![Box::new(iso_from_ms(since)), Box::new(iso_from_ms(until))];
    if let Some(o) = owner.map(js_trim).filter(|o| !o.is_empty()) {
        wh.push("(user_id = $3 OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = $3 AND deleted_at IS NULL) OR vm_owner_user_id = $3)".into());
        p.push(Box::new(o.to_owned()));
    }
    if let Some((sql, ep)) = extra {
        wh.push(sql);
        p.extend(ep);
    }
    (format!("WHERE {}", wh.join(" AND ")), p)
}

async fn owned_gemini_ids(d: &UsageDeps, owner: &str) -> Vec<String> {
    match q(
        d,
        "SELECT env_id FROM gemini_environment_owners WHERE owner_user_id = $1",
        &vec![Box::new(owner.to_owned())],
    )
    .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| {
                r.get("env_id")
                    .filter(|v| vm2_store::jscompat_local::truthy(v))
                    .map(|v| format!("gemini:{}", to_js_string(v)))
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// `_ownedVmFilterPgAsync(pool, owner, startIndex)`.
async fn owned_vm_filter(
    d: &UsageDeps,
    owner: Option<&str>,
    start: usize,
) -> Option<(String, Params)> {
    let owner = owner.map(js_trim).filter(|o| !o.is_empty())?.to_owned();
    let gem = owned_gemini_ids(d, &owner).await;
    let po = format!("${start}");
    if !gem.is_empty() {
        let pg = format!("${}", start + 1);
        return Some((
            format!(
                "(vm_id IN (SELECT id FROM vms WHERE owner_user_id = {po}) OR {} = ANY({pg}::text[]))",
                canonical_vm_sql()
            ),
            vec![Box::new(owner), Box::new(gem)],
        ));
    }
    Some((
        format!("vm_id IN (SELECT id FROM vms WHERE owner_user_id = {po})"),
        vec![Box::new(owner)],
    ))
}

/// `_totalsAsync(pool, since, until, owner, wm)`.
async fn totals(
    d: &UsageDeps,
    since: i64,
    until: i64,
    owner: Option<&str>,
    wm: Option<i64>,
) -> Result<Value, String> {
    if owner.is_none() {
        if let Some(fast) = totals_from_pre_agg(d, since, until, wm).await {
            return Ok(fast);
        }
    }
    let (cond, p) = scope_pg(since, until, owner, None);
    let sql = format!(
        "SELECT COUNT(*) AS requests,
              COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS errors,
              COALESCE(SUM(total_cost), 0) AS cost,
              COALESCE(SUM(actual_cost), 0) AS actual_cost,
              COALESCE(SUM(input_tokens), 0) AS input_tokens,
              COALESCE(SUM(output_tokens), 0) AS output_tokens,
              COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
              COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
              COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
              COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
              COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
              AVG(duration_ms) AS avg_duration_ms,
              AVG(first_token_ms) AS avg_ttft_ms
       FROM usage_logs {cond}",
        error_pred()
    );
    let rows = q(d, &sql, &p).await?;
    Ok(finalize_totals_row(rows.first().unwrap_or(&Value::Null)))
}

/// `_namesAsync(pool, dimension, ids)`.
async fn names_for(
    d: &UsageDeps,
    dim: &str,
    ids: &[String],
) -> Result<HashMap<String, String>, String> {
    let real: Vec<String> = ids.iter().filter(|i| *i != NONE_ID).cloned().collect();
    if dim == "model" {
        return Ok(real.into_iter().map(|i| (i.clone(), i)).collect());
    }
    let n = logview::lookup_names(
        &d.store,
        &NameIds {
            user_ids: if dim == "user" {
                real.clone()
            } else {
                Vec::new()
            },
            key_ids: if dim == "key" {
                real.clone()
            } else {
                Vec::new()
            },
            vm_ids: if dim == "vm" { real } else { Vec::new() },
            account_ids: Vec::new(),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(match dim {
        "user" => n.users,
        "key" => n.keys,
        _ => n.vms,
    })
}

/// `_vmSlotMetaAsync(pool, ids)` → id → (code, email).
async fn vm_slot_meta(d: &UsageDeps, ids: &[String]) -> HashMap<String, (Value, Value)> {
    let real: Vec<String> = ids
        .iter()
        .filter(|i| !i.is_empty() && *i != NONE_ID)
        .cloned()
        .collect();
    let mut out = HashMap::new();
    if real.is_empty() {
        return out;
    }
    let lookup = logview::expand_slot_lookup_ids(&real);
    let slots = d
        .store
        .slot_identities()
        .list_by_ids(&lookup)
        .await
        .unwrap_or_default();
    for id in real {
        if let Some(s) = logview::lookup_slot(&slots, Some(&id), None) {
            let code = if s.slot_code.is_empty() {
                Value::Null
            } else {
                json!(s.slot_code)
            };
            let email = s
                .email
                .clone()
                .filter(|e| !e.is_empty())
                .map(Value::String)
                .unwrap_or(Value::Null);
            out.insert(id, (code, email));
        }
    }
    out
}

fn name_of(names: &HashMap<String, String>, id: &str) -> String {
    if id == NONE_ID {
        NONE_NAME.to_owned()
    } else {
        names.get(id).cloned().unwrap_or_else(|| id.to_owned())
    }
}

fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    super::usage_logs::locale_compare(a, b)
}

/// `statisticsAsync({ range, dimension, tz, owner_user_id, now })`.
pub async fn statistics_data(
    d: &UsageDeps,
    range: &str,
    dim: &str,
    tz: &str,
    owner: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let zone = crate::tz::report_timezone(tz);
    let (since, until, resolution, buckets) = resolve_window(range, &zone, now);
    let col = dimension_column(dim);
    let owner_set = owner.map(js_trim).is_some_and(|o| !o.is_empty());
    let offset = if owner_set { 4 } else { 3 };
    let extra = if dim == "vm" {
        owned_vm_filter(d, owner, offset).await
    } else {
        None
    };
    let wm = if owner_set {
        None
    } else {
        read_watermark(d).await
    };
    let rows = {
        let pre = if dim == "model" && !owner_set {
            model_series_from_pre_agg(d, since, until, &buckets, wm).await
        } else {
            None
        };
        match pre {
            Some(r) => r,
            None => {
                let (cond, p) = scope_pg(since, until, owner, extra);
                let sql = format!(
                    "SELECT {col} AS sid, {PG_SLOT_SQL} AS slot,
                COUNT(*) AS requests,
                COALESCE(SUM(total_cost), 0) AS cost,
                COALESCE(SUM({TOKENS_SQL}), 0) AS tokens
         FROM usage_logs {cond}
         GROUP BY sid, slot"
                );
                q(d, &sql, &p).await?
            }
        }
    };
    let (cur, prev) = tokio::join!(
        totals(d, since, until, if owner_set { owner } else { None }, wm),
        totals(
            d,
            since - (until - since),
            since,
            if owner_set { owner } else { None },
            wm
        ),
    );
    let (cur, prev) = (cur?, prev?);
    let mut volume: Vec<(String, f64, f64, f64)> = Vec::new();
    let mut idx_of: HashMap<String, usize> = HashMap::new();
    let mut row_ids = Vec::with_capacity(rows.len());
    for r in &rows {
        let id = match r.get("sid") {
            None | Some(Value::Null) => NONE_ID.to_owned(),
            Some(Value::String(s)) if s.is_empty() => NONE_ID.to_owned(),
            Some(v) => to_js_string(v),
        };
        let i = *idx_of.entry(id.clone()).or_insert_with(|| {
            volume.push((id.clone(), 0.0, 0.0, 0.0));
            volume.len() - 1
        });
        volume[i].1 += num(r.get("cost"));
        volume[i].2 += num(r.get("requests"));
        volume[i].3 += num(r.get("tokens"));
        row_ids.push(id);
    }
    let mut ranked = volume.clone();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| locale_cmp(&a.0, &b.0))
    });
    let kept: Vec<String> = ranked
        .iter()
        .take(MAX_SERIES)
        .map(|s| s.0.clone())
        .collect();
    let (names, meta) = tokio::join!(names_for(d, dim, &kept), async {
        if dim == "vm" {
            vm_slot_meta(d, &kept).await
        } else {
            HashMap::new()
        }
    });
    let names = names?;
    let mut series: Vec<Value> = kept
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let m = meta.get(id);
            let name = m
                .and_then(|(c, _)| c.as_str().map(str::to_owned))
                .unwrap_or_else(|| name_of(&names, id));
            let mut o = Map::new();
            o.insert("id".into(), json!(id));
            o.insert("name".into(), json!(name));
            o.insert("dataKey".into(), json!(format!("s{i}")));
            if dim == "vm" && id != NONE_ID {
                o.insert(
                    "vm_code".into(),
                    m.map(|x| x.0.clone()).unwrap_or(Value::Null),
                );
                o.insert(
                    "email".into(),
                    m.map(|x| x.1.clone()).unwrap_or(Value::Null),
                );
            }
            Value::Object(o)
        })
        .collect();
    if ranked.len() > MAX_SERIES {
        let n = series.len();
        series.push(json!({ "id": OTHERS_ID, "name": OTHERS_NAME, "dataKey": format!("s{n}") }));
    }
    let key_of: HashMap<String, String> = series
        .iter()
        .map(|s| (to_js_string(&s["id"]), to_js_string(&s["dataKey"])))
        .collect();
    let others = key_of.get(OTHERS_ID).cloned();
    let metric_names = ["cost", "requests", "tokens"];
    let mut metrics: Vec<Vec<Map<String, Value>>> = metric_names
        .iter()
        .map(|_| {
            buckets
                .iter()
                .map(|t| {
                    let mut p = Map::new();
                    p.insert("date".into(), json!(iso_from_ms(*t)));
                    for s in &series {
                        p.insert(to_js_string(&s["dataKey"]), json!(0));
                    }
                    p
                })
                .collect()
        })
        .collect();
    let mut totals_by_key: Vec<(String, [f64; 3])> = series
        .iter()
        .map(|s| (to_js_string(&s["dataKey"]), [0.0; 3]))
        .collect();
    let mut sums: Vec<Vec<HashMap<String, f64>>> = metric_names
        .iter()
        .map(|_| vec![HashMap::new(); buckets.len()])
        .collect();
    for (r, id) in rows.iter().zip(&row_ids) {
        let Some(key) = key_of.get(id).cloned().or_else(|| others.clone()) else {
            continue;
        };
        let slot = r.get("slot").map(to_js_string).unwrap_or_default();
        let ms = parse_date_ms(&format!("{slot}:00.000Z")).unwrap_or(i64::MIN);
        let idx = if ms == i64::MIN {
            0
        } else {
            bucket_index(&buckets, ms)
        };
        for (mi, m) in metric_names.iter().enumerate() {
            let v = num(r.get(*m));
            *sums[mi][idx].entry(key.clone()).or_insert(0.0) += v;
            if let Some(t) = totals_by_key.iter_mut().find(|(k, _)| *k == key) {
                t.1[mi] += v;
            }
        }
    }
    for (mi, per_bucket) in sums.iter().enumerate() {
        for (bi, m) in per_bucket.iter().enumerate() {
            for (k, v) in m {
                metrics[mi][bi].insert(k.clone(), number_value(*v));
            }
        }
    }
    let mut metrics_obj = Map::new();
    for (mi, m) in metric_names.iter().enumerate() {
        metrics_obj.insert(
            (*m).into(),
            Value::Array(metrics[mi].drain(..).map(Value::Object).collect()),
        );
    }
    let mut st = Map::new();
    for (k, v) in totals_by_key {
        st.insert(k, json!({ "cost": number_value(v[0]), "requests": number_value(v[1]), "tokens": number_value(v[2]) }));
    }
    let g = |v: &Value, k: &str| num(v.get(k));
    Ok(json!({
        "range": range,
        "resolution": resolution,
        "dimension": dim,
        "tz": zone,
        "since": iso_from_ms(since),
        "until": iso_from_ms(until),
        "series": series,
        "metrics": metrics_obj,
        "seriesTotals": st,
        "totals": cur,
        "deltas": {
            "requests": delta(g(&cur, "requests"), g(&prev, "requests")),
            "cost": delta(g(&cur, "cost"), g(&prev, "cost")),
            "tokens": delta(g(&cur, "tokens"), g(&prev, "tokens")),
        },
    }))
}

/// `_modelSeriesFromPreAggAsync`.
async fn model_series_from_pre_agg(
    d: &UsageDeps,
    since: i64,
    until: i64,
    buckets: &[i64],
    wm: Option<i64>,
) -> Option<Vec<Value>> {
    let sealed = wm?;
    if since % HOUR_MS != 0 || buckets.iter().any(|b| b % HOUR_MS != 0) {
        return None;
    }
    let cutoff = (until.div_euclid(HOUR_MS) * HOUR_MS).min(sealed);
    if cutoff <= since {
        return None;
    }
    let pre_sql = text_casts(
        "SELECT CASE WHEN model = '__unknown__' THEN NULL ELSE model END AS sid,
                to_char(bucket_start AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI') AS slot,
                total_requests AS requests,
                total_cost AS cost,
                (input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens) AS tokens
         FROM usage_dashboard_hourly_models
         WHERE bucket_start >= $1::timestamptz AND bucket_start < $2::timestamptz",
    );
    let mut rows = q(
        d,
        &pre_sql,
        &vec![Box::new(iso_from_ms(since)), Box::new(iso_from_ms(cutoff))],
    )
    .await
    .ok()?;
    if cutoff < until {
        let tail = format!(
            "SELECT model AS sid, {PG_SLOT_SQL} AS slot,
                      COUNT(*) AS requests,
                      COALESCE(SUM(total_cost), 0) AS cost,
                      COALESCE(SUM({TOKENS_SQL}), 0) AS tokens
               FROM usage_logs
               WHERE created_at >= $1 AND created_at < $2
               GROUP BY sid, slot"
        );
        rows.extend(
            q(
                d,
                &tail,
                &vec![Box::new(iso_from_ms(cutoff)), Box::new(iso_from_ms(until))],
            )
            .await
            .ok()?,
        );
    }
    Some(rows)
}

/// `_modelLeaderboardFromPreAggAsync` + `mergeModelLeaderboardRows`.
async fn model_leaderboard_from_pre_agg(
    d: &UsageDeps,
    since: i64,
    until: i64,
    limit: usize,
    wm: Option<i64>,
) -> Option<Vec<Value>> {
    let sealed = wm?;
    if since % HOUR_MS != 0 {
        return None;
    }
    let cutoff = (until.div_euclid(HOUR_MS) * HOUR_MS).min(sealed);
    if cutoff <= since {
        return None;
    }
    let pre_sql = text_casts(
        "SELECT CASE WHEN model = '__unknown__' THEN '' ELSE model END AS sid,
                COALESCE(SUM(total_requests), 0) AS requests,
                COALESCE(SUM(error_requests), 0) AS errors,
                COALESCE(SUM(input_tokens), 0) AS input_tokens,
                COALESCE(SUM(output_tokens), 0) AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
                COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
                COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
                COALESCE(SUM(total_cost), 0) AS cost,
                COALESCE(SUM(actual_cost), 0) AS actual_cost,
                COALESCE(SUM(total_duration_ms), 0) AS total_duration_ms,
                COALESCE(SUM(duration_count), 0) AS duration_count,
                COALESCE(SUM(total_ttft_ms), 0) AS total_ttft_ms,
                COALESCE(SUM(ttft_count), 0) AS ttft_count
         FROM usage_dashboard_hourly_models
         WHERE bucket_start >= $1::timestamptz AND bucket_start < $2::timestamptz
         GROUP BY 1",
    );
    let pre = q(
        d,
        &pre_sql,
        &vec![Box::new(iso_from_ms(since)), Box::new(iso_from_ms(cutoff))],
    )
    .await
    .ok()?;
    let tail = if cutoff < until {
        let sql = format!(
            "SELECT COALESCE(model, '') AS sid,
                      COUNT(*) AS requests,
                      COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS success,
                      COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS errors,
                      COALESCE(SUM(input_tokens), 0) AS input_tokens,
                      COALESCE(SUM(output_tokens), 0) AS output_tokens,
                      COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                      COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
                      COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
                      COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
                      COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
                      COALESCE(SUM(total_cost), 0) AS cost,
                      COALESCE(SUM(actual_cost), 0) AS actual_cost,
                      COALESCE(SUM(duration_ms), 0) AS total_duration_ms,
                      COUNT(duration_ms) AS duration_count,
                      COALESCE(SUM(first_token_ms), 0) AS total_ttft_ms,
                      COUNT(first_token_ms) AS ttft_count
               FROM usage_logs
               WHERE created_at >= $1 AND created_at < $2
               GROUP BY COALESCE(model, '')",
            success_pred(),
            error_pred()
        );
        q(
            d,
            &sql,
            &vec![Box::new(iso_from_ms(cutoff)), Box::new(iso_from_ms(until))],
        )
        .await
        .ok()?
    } else {
        Vec::new()
    };
    const K: [&str; 16] = [
        "requests",
        "success",
        "errors",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "cache_creation_5m_tokens",
        "cache_creation_1h_tokens",
        "prompt_tokens",
        "cost",
        "actual_cost",
        "total_duration_ms",
        "duration_count",
        "total_ttft_ms",
        "ttft_count",
    ];
    let mut order: Vec<String> = Vec::new();
    let mut merged: HashMap<String, [f64; 16]> = HashMap::new();
    fn ensure(merged: &mut HashMap<String, [f64; 16]>, order: &mut Vec<String>, sid: &str) {
        if !merged.contains_key(sid) {
            order.push(sid.to_owned());
            merged.insert(sid.to_owned(), [0.0; 16]);
        }
    }
    let sid_of = |r: &Value| match r.get("sid") {
        None | Some(Value::Null) => String::new(),
        Some(v) => to_js_string(v),
    };
    for r in &pre {
        let sid = sid_of(r);
        ensure(&mut merged, &mut order, &sid);
        let g = |k: &str| num(r.get(k));
        let (reqs, errs) = (g("requests"), g("errors"));
        let (i, cr, cc) = (
            g("input_tokens"),
            g("cache_read_tokens"),
            g("cache_creation_tokens"),
        );
        let add = [
            reqs,
            (reqs - errs).max(0.0),
            errs,
            i,
            g("output_tokens"),
            cr,
            cc,
            g("cache_creation_5m_tokens"),
            g("cache_creation_1h_tokens"),
            i + cr + cc,
            g("cost"),
            g("actual_cost"),
            g("total_duration_ms"),
            g("duration_count"),
            g("total_ttft_ms"),
            g("ttft_count"),
        ];
        if let Some(m) = merged.get_mut(&sid) {
            for (a, b) in m.iter_mut().zip(add) {
                *a += b;
            }
        }
    }
    for r in &tail {
        let sid = sid_of(r);
        ensure(&mut merged, &mut order, &sid);
        if let Some(m) = merged.get_mut(&sid) {
            for (i, k) in K.iter().enumerate() {
                m[i] += num(r.get(*k));
            }
        }
    }
    let mut out: Vec<(String, [f64; 16])> = order
        .into_iter()
        .map(|s| {
            let v = merged[&s];
            (s, v)
        })
        .collect();
    out.sort_by(|a, b| {
        b.1[10]
            .partial_cmp(&a.1[10])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.1[0]
                    .partial_cmp(&a.1[0])
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then_with(|| locale_cmp(&a.0, &b.0))
    });
    out.truncate(limit);
    Some(
        out.into_iter()
            .map(|(sid, v)| {
                let mut m = Map::new();
                m.insert("sid".into(), json!(sid));
                for (i, k) in K.iter().enumerate() {
                    m.insert((*k).into(), number_value(v[i]));
                }
                m.insert(
                    "avg_duration_ms".into(),
                    if v[13] > 0.0 {
                        number_value(v[12] / v[13])
                    } else {
                        Value::Null
                    },
                );
                m.insert(
                    "avg_ttft_ms".into(),
                    if v[15] > 0.0 {
                        number_value(v[14] / v[15])
                    } else {
                        Value::Null
                    },
                );
                Value::Object(m)
            })
            .collect(),
    )
}

/// `leaderboardAsync({ range, scope, limit, tz, owner_user_id, now })`.
pub async fn leaderboard_data(
    d: &UsageDeps,
    range: &str,
    scope: &str,
    limit: i64,
    tz: &str,
    owner: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let zone = crate::tz::report_timezone(tz);
    let n = limit.clamp(1, LEADERBOARD_MAX) as usize;
    let (since, until, _, _) = resolve_window(range, &zone, now);
    let col = dimension_column(scope);
    let owner_set = owner.map(js_trim).is_some_and(|o| !o.is_empty());
    let list_owned = scope == "vm" && owner.is_some_and(|o| !o.is_empty());
    let extra = if list_owned {
        owned_vm_filter(d, owner, if owner_set { 4 } else { 3 }).await
    } else {
        None
    };
    let wm = if scope == "model" && owner.is_none_or(str::is_empty) {
        read_watermark(d).await
    } else {
        None
    };
    let mut rows = match wm {
        Some(_) => model_leaderboard_from_pre_agg(d, since, until, n, wm).await,
        None => None,
    };
    if rows.is_none() {
        let (cond, mut p) = scope_pg(since, until, owner, extra);
        let limit_clause = if list_owned {
            String::new()
        } else {
            p.push(Box::new(n as i64));
            format!("LIMIT ${}", p.len())
        };
        let sql = format!(
            "SELECT COALESCE({col}, '') AS sid,
                COUNT(*) AS requests,
                COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS success,
                COALESCE(SUM(CASE WHEN {} THEN 1 ELSE 0 END), 0) AS errors,
                COALESCE(SUM(input_tokens), 0) AS input_tokens,
                COALESCE(SUM(output_tokens), 0) AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
                COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
                COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
                COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
                COALESCE(SUM(total_cost), 0) AS cost,
                COALESCE(SUM(actual_cost), 0) AS actual_cost,
                AVG(duration_ms) AS avg_duration_ms,
                AVG(first_token_ms) AS avg_ttft_ms
         FROM usage_logs {cond}
         GROUP BY COALESCE({col}, '')
         ORDER BY cost DESC, requests DESC
         {limit_clause}",
            success_pred(),
            error_pred()
        );
        rows = Some(q(d, &sql, &p).await?);
    }
    let rows = rows.unwrap_or_default();
    let ids: Vec<String> = rows
        .iter()
        .map(|r| match r.get("sid") {
            None | Some(Value::Null) => NONE_ID.to_owned(),
            Some(Value::String(s)) if s.is_empty() => NONE_ID.to_owned(),
            Some(v) => to_js_string(v),
        })
        .collect();
    let (names, meta) = tokio::join!(names_for(d, scope, &ids), async {
        if scope == "vm" {
            vm_slot_meta(d, &ids).await
        } else {
            HashMap::new()
        }
    });
    let names = names?;
    let mut entries: Vec<Map<String, Value>> = rows
        .iter()
        .zip(&ids)
        .map(|(r, id)| {
            let m = meta.get(id);
            let name = m
                .and_then(|(c, _)| c.as_str().map(str::to_owned))
                .unwrap_or_else(|| name_of(&names, id));
            let mut e = leaderboard_entry(r, id, &name);
            if scope == "vm" && id != NONE_ID {
                e.insert(
                    "vm_code".into(),
                    m.map(|x| x.0.clone()).unwrap_or(Value::Null),
                );
                e.insert(
                    "email".into(),
                    m.map(|x| x.1.clone()).unwrap_or(Value::Null),
                );
            }
            e
        })
        .collect();
    if list_owned {
        let o = owner.unwrap_or_default().to_owned();
        let present: std::collections::HashSet<String> =
            entries.iter().map(|e| to_js_string(&e["id"])).collect();
        let owned_params: Params = vec![Box::new(o.clone())];
        let (owned, gem) = tokio::join!(
            q(
                d,
                "SELECT id, name FROM vms WHERE owner_user_id = $1 ORDER BY name, id",
                &owned_params
            ),
            owned_gemini_ids(d, &o)
        );
        let owned = owned?;
        let mut missing: Vec<String> = owned
            .iter()
            .map(|v| to_js_string(&v["id"]))
            .filter(|i| !present.contains(i))
            .collect();
        missing.extend(gem.iter().filter(|i| !present.contains(*i)).cloned());
        let mm = if missing.is_empty() {
            HashMap::new()
        } else {
            vm_slot_meta(d, &missing).await
        };
        for vm in &owned {
            let id = to_js_string(&vm["id"]);
            if present.contains(&id) {
                continue;
            }
            let m = mm.get(&id);
            let vm_name = vm
                .get("name")
                .filter(|v| vm2_store::jscompat_local::truthy(v))
                .map(to_js_string);
            let name = m
                .and_then(|(c, _)| c.as_str().map(str::to_owned))
                .or(vm_name)
                .unwrap_or_else(|| id.clone());
            let mut e = zero_entry(&id, &name);
            e.insert(
                "vm_code".into(),
                m.map(|x| x.0.clone()).unwrap_or(Value::Null),
            );
            e.insert(
                "email".into(),
                m.map(|x| x.1.clone()).unwrap_or(Value::Null),
            );
            entries.push(e);
        }
        for id in &gem {
            if present.contains(id) {
                continue;
            }
            let m = mm.get(id);
            let name = m
                .and_then(|(c, _)| c.as_str().map(str::to_owned))
                .unwrap_or_else(|| id.clone());
            let mut e = zero_entry(id, &name);
            e.insert(
                "vm_code".into(),
                m.map(|x| x.0.clone()).unwrap_or(Value::Null),
            );
            e.insert(
                "email".into(),
                m.map(|x| x.1.clone()).unwrap_or(Value::Null),
            );
            entries.push(e);
        }
        entries.sort_by(|a, b| {
            let f = |e: &Map<String, Value>, k: &str| num(e.get(k));
            f(b, "totalCost")
                .partial_cmp(&f(a, "totalCost"))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(
                    f(b, "totalRequests")
                        .partial_cmp(&f(a, "totalRequests"))
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then_with(|| locale_cmp(&to_js_string(&a["name"]), &to_js_string(&b["name"])))
                .then_with(|| locale_cmp(&to_js_string(&a["id"]), &to_js_string(&b["id"])))
        });
        entries.truncate(n);
    }
    Ok(
        json!({ "scope": scope, "range": range, "tz": zone, "entries": entries.into_iter().map(Value::Object).collect::<Vec<_>>() }),
    )
}

/// `statsParams(req, u, dimensionKey)`.
fn stats_params(
    auth: &AuthContext,
    q: &Query,
    key: &str,
) -> Result<(String, String, String, Option<String>), String> {
    let raw_range = q.non_empty("range");
    let raw_dim = q.non_empty(key);
    let range = match raw_range {
        Some(r) => STATS_RANGES
            .iter()
            .find(|x| **x == r)
            .map(|s| (*s).to_owned())
            .ok_or_else(|| format!("invalid range: {r}"))?,
        None => "today".to_owned(),
    };
    let dim = match raw_dim {
        Some(r) => STATS_DIMENSIONS
            .iter()
            .find(|x| **x == r)
            .map(|s| (*s).to_owned())
            .ok_or_else(|| format!("invalid {key}: {r}"))?,
        None => "model".to_owned(),
    };
    if is_tenant(auth) && !USER_ROLE_DIMENSIONS.contains(&dim.as_str()) {
        return Err(format!("{key} not allowed: {dim}"));
    }
    let tz = q.non_empty("tz").unwrap_or("UTC").to_owned();
    Ok((range, dim, tz, logs_owner(auth, q)))
}

fn loader<F, Fut>(f: F) -> Loader
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move || f().boxed())
}

fn bad(msg: String) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "message": msg } }),
    )
}

async fn statistics(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = state.usage.clone() else {
        return unavailable();
    };
    let query = Query::from_meta(&meta);
    let (range, dim, tz, owner) = match stats_params(&auth, &query, "dimension") {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let bypass = query.flag("refresh");
    let key = json!({
        "ep": "statistics", "scope": "pg", "role": auth.identity().role.as_str(),
        "range": range, "dimension": dim, "tz": tz, "owner_user_id": owner,
    });
    let now = d.store.now_ms();
    let d2 = d.clone();
    let (r2, dim2, tz2, o2) = (range.clone(), dim.clone(), tz.clone(), owner.clone());
    let load = loader(move || {
        let d = d2.clone();
        let (r, dm, t, o) = (r2.clone(), dim2.clone(), tz2.clone(), o2.clone());
        async move {
            Ok(
                json!({ "ok": true, "data": statistics_data(&d, &r, &dm, &t, o.as_deref(), now).await? }),
            )
        }
    });
    let entry = if owner.is_some() {
        d.cache
            .snapshot("stats-filtered", &key, load, 30_000, bypass)
            .await
    } else {
        d.cache
            .swr("stats", &key, load, 15_000, 30_000, bypass)
            .await
    };
    match entry {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &e.value,
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "statistics failed");
            crate::response::internal_error()
        }
    }
}

async fn leaderboard(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = state.usage.clone() else {
        return unavailable();
    };
    let query = Query::from_meta(&meta);
    let (range, scope, tz, owner) = match stats_params(&auth, &query, "scope") {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    let requested = {
        let n = query
            .get("limit")
            .map(vm2_store::jscompat_local::string_to_number)
            .unwrap_or(f64::NAN)
            .trunc();
        let n = if n.is_nan() || n == 0.0 {
            LEADERBOARD_DEFAULT as f64
        } else {
            n
        };
        n.clamp(1.0, 100.0) as usize
    };
    let bypass = query.flag("refresh");
    let key = json!({
        "ep": "statistics-leaderboard", "scope": "pg", "role": auth.identity().role.as_str(),
        "range": range, "lbScope": scope, "limit": 100, "tz": tz, "owner_user_id": owner,
    });
    let now = d.store.now_ms();
    let d2 = d.clone();
    let (r2, s2, tz2, o2) = (range.clone(), scope.clone(), tz.clone(), owner.clone());
    let load = loader(move || {
        let d = d2.clone();
        let (r, s, t, o) = (r2.clone(), s2.clone(), tz2.clone(), o2.clone());
        async move {
            Ok(
                json!({ "ok": true, "data": leaderboard_data(&d, &r, &s, 100, &t, o.as_deref(), now).await? }),
            )
        }
    });
    let entry = if owner.is_some() {
        d.cache
            .snapshot("stats-filtered", &key, load, 30_000, bypass)
            .await
    } else {
        d.cache
            .swr("stats", &key, load, 15_000, 30_000, bypass)
            .await
    };
    let e = match entry {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(error = %e, "leaderboard failed");
            return crate::response::internal_error();
        }
    };
    let entries_len = e
        .value
        .get("data")
        .and_then(|d| d.get("entries"))
        .and_then(Value::as_array)
        .map(Vec::len);
    if let Some(len) = entries_len.filter(|l| *l > requested) {
        let _ = len;
        let mut v = (*e.value).clone();
        if let Some(arr) = v
            .get_mut("data")
            .and_then(|d| d.get_mut("entries"))
            .and_then(Value::as_array_mut)
        {
            arr.truncate(requested);
        }
        let tag = if e.etag.ends_with('"') {
            format!("{}-l{requested}\"", &e.etag[..e.etag.len() - 1])
        } else {
            e.etag.clone()
        };
        return send_cached_json(&meta, StatusCode::OK, &v, Some(&tag), Some(e.cache_status));
    }
    send_cached_json(
        &meta,
        StatusCode::OK,
        &e.value,
        Some(&e.etag),
        Some(e.cache_status),
    )
}

// ------------------------------------------------------------------------------ billing

/// `GET /api/panel/billing` (panel-routes.mjs:5002-5072) → `ownerBillingAsync` (usage-logs-repo.mjs:3112-3236).
pub async fn billing_data(
    d: &UsageDeps,
    owner: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    group_by_key: bool,
) -> Result<Value, String> {
    let mut wh: Vec<String> = Vec::new();
    let mut p: Params = Vec::new();
    if let Some(o) = owner.map(js_trim).filter(|o| !o.is_empty()) {
        p.push(Box::new(o.to_owned()));
        wh.push("(user_id = $1 OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL) OR vm_owner_user_id = $1)".into());
    }
    let since_iso = since.and_then(parse_date_ms).map(iso_from_ms);
    let until_iso = until.and_then(parse_date_ms).map(iso_from_ms);
    if let Some(s) = &since_iso {
        p.push(Box::new(s.clone()));
        wh.push(format!("created_at >= ${}", p.len()));
    }
    if let Some(u) = &until_iso {
        p.push(Box::new(u.clone()));
        wh.push(format!("created_at <= ${}", p.len()));
    }
    let cond = if wh.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", wh.join(" AND "))
    };
    let group_expr = if group_by_key {
        "api_key_id"
    } else {
        canonical_vm_sql()
    };
    let sql = format!(
        "
      SELECT {group_expr} AS id,
             COUNT(*) AS requests,
             SUM(CASE WHEN {} THEN 1 ELSE 0 END) AS ok,
             SUM(CASE WHEN {} THEN 1 ELSE 0 END) AS fail,
             COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS tokens_in,
             COALESCE(SUM(output_tokens), 0) AS tokens_out,
             COALESCE(SUM(COALESCE(actual_cost, total_cost, 0)), 0) AS cost_usd,
             COALESCE(SUM(COALESCE(total_cost, 0)), 0) AS official_cost_usd
      FROM usage_logs {cond}
      GROUP BY 1
      ORDER BY cost_usd DESC
    ",
        success_pred(),
        error_pred()
    );
    let rows = q(d, &sql, &p).await?;
    let mut tot = [0f64; 7];
    let keys = [
        "requests",
        "ok",
        "fail",
        "tokens_in",
        "tokens_out",
        "cost_usd",
        "official_cost_usd",
    ];
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut o = Map::new();
            let id = r
                .get("id")
                .filter(|v| vm2_store::jscompat_local::truthy(v))
                .cloned()
                .unwrap_or(Value::Null);
            o.insert(if group_by_key { "api_key_id" } else { "vm_id" }.into(), id);
            for (i, k) in keys.iter().enumerate() {
                let v = num(r.get(*k));
                tot[i] += v;
                o.insert((*k).into(), number_value(v));
            }
            Value::Object(o)
        })
        .collect();
    let mut totals = Map::new();
    for (i, k) in keys.iter().enumerate() {
        totals.insert((*k).into(), number_value(tot[i]));
    }
    Ok(json!({
        "group_by": if group_by_key { "key" } else { "vm" },
        "since": since_iso,
        "until": until_iso,
        "totals": totals,
        "items": items,
    }))
}

async fn billing(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = state.usage.clone() else {
        return unavailable();
    };
    let query = Query::from_meta(&meta);
    let owner = logs_owner(&auth, &query);
    let by_key = query.get("group_by") == Some("key");
    let since = query
        .non_empty("from")
        .or_else(|| query.non_empty("since"))
        .map(str::to_owned);
    let until = query.non_empty("until").map(str::to_owned);
    if since.as_deref().is_some_and(|s| parse_date_ms(s).is_none())
        || until.as_deref().is_some_and(|u| parse_date_ms(u).is_none())
    {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_range", "message": "since/until must be valid ISO timestamps" } }),
        );
    }
    let bypass = query.flag("refresh");
    let since_iso = since.as_deref().and_then(parse_date_ms).map(iso_from_ms);
    let until_iso = until.as_deref().and_then(parse_date_ms).map(iso_from_ms);
    let key = json!({
        "ep": "owner-billing", "scope": "pg", "ownerUserId": owner, "since": since_iso, "until": until_iso,
        "groupBy": if by_key { "key" } else { "vm" },
    });
    let d2 = d.clone();
    let load = loader(move || {
        let d = d2.clone();
        let (o, s, u) = (owner.clone(), since.clone(), until.clone());
        async move { billing_data(&d, o.as_deref(), s.as_deref(), u.as_deref(), by_key).await }
    });
    match d
        .cache
        .swr("stats", &key, load, 15_000, 60_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &json!({ "ok": true, "data": *e.value }),
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "billing failed");
            crate::response::internal_error()
        }
    }
}
