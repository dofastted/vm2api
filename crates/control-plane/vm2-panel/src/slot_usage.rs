//! PANELSLOT: the slot drawer's usage-log reads (`GET /api/panel/vms/:id` → `buildAccountBilling`)
//! and onboarding's first-request fact, ported from usage-logs-repo.mjs on the PostgreSQL path:
//!
//! - `costByModel({ vmId, accountId })` (:1690) → [`cost_by_model`];
//! - `vmUsageStats({ vmId, days })` (:1746 → `_usageWindow` :1929) → [`vm_usage_stats`];
//! - `costBetween({ since, until, vmId, accountId })` (:1625 → `_costSelect` / `_formatCostSelectRow`
//!   :1583-1622, `cacheHitStats` admin/cache-metrics.mjs:7) → [`cost_between`];
//! - `hasSuccessfulRequest({ owner_user_id })` (:581, `ownerPred` usage-log-preds.mjs) →
//!   [`has_successful_request`].
//!
//! `filterCond` / `timeCond` / `vmIdMatchCond` (:350 / :449 / :463) build the same `WHERE`; the SQL
//! text is Node's after `translateSqliteToPg` (`?` → `$n`, `strftime('%Y-%m-%d', x, '+8 hours')` →
//! `to_char((x)::timestamptz AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD')`), every parameter bound as
//! text like node-postgres. Rows go through [`crate::pgrow`] (Node's INT8 / NUMERIC parsers) and
//! Node's `Number(x || 0)` shaping. Golden: tests/panelslot_detail.rs (gen/panelslot_detail.mjs).

use crate::usage_stats;
use serde_json::{Map, Value, json};
use vm2_store::Store;
use vm2_store::jscompat_local::{iso_from_ms, number_value, to_js_string, to_number, truthy};

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
/// `new Date(v).toISOString()` (`None` = Node's `RangeError`).
fn iso_of(v: &Value) -> Option<String> {
    let ms = match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => vm2_core::jscompat_local::time::date_parse(s).unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    };
    // `toISOString` throws outside ±8.64e15 ms too.
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    Some(iso_from_ms(ms.trunc() as i64))
}

/// A usage-log read that Node would have thrown on (the callers' `try/catch` → `null` / `[]`).
#[derive(Debug)]
pub struct ReadFailed(pub String);

/// `filterCond({ since, until, vmId, accountId })` with `$n` placeholders → `(cond, params)`.
/// `owner_since_ms`: only requests started since the slot's last change of tenant.
fn filter_cond(
    since: Option<&Value>,
    until: Option<&Value>,
    vm_id: Option<&str>,
    account_id: Option<&str>,
    owner_since_ms: Option<i64>,
) -> Result<(String, Vec<String>), ReadFailed> {
    let mut parts: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();
    if let Some(ms) = owner_since_ms {
        let (sql, p) = crate::billing_stats::started_since_cond(ms, 1);
        parts.push(sql);
        params.extend(p);
    }
    if let Some(s) = since.filter(|v| truthy(v)) {
        params.push(iso_of(s).ok_or_else(|| ReadFailed("Invalid time value".into()))?);
        parts.push(format!("created_at >= ${}", params.len()));
    }
    if let Some(u) = until.filter(|v| truthy(v)) {
        params.push(iso_of(u).ok_or_else(|| ReadFailed("Invalid time value".into()))?);
        parts.push(format!("created_at <= ${}", params.len()));
    }
    if let Some(v) = vm_id.filter(|v| !v.is_empty()) {
        let (sql, p) = vm2_store::usage_health::vm_id_match_cond(v, params.len() + 1);
        parts.push(sql);
        params.extend(p);
    }
    if let Some(a) = account_id.filter(|v| !v.is_empty()) {
        let n = params.len();
        parts.push(format!(
            "(account_id = ${} OR final_account_id = ${})",
            n + 1,
            n + 2
        ));
        params.push(a.to_owned());
        params.push(a.to_owned());
    }
    let cond = if parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", parts.join(" AND "))
    };
    Ok((cond, params))
}

async fn query(store: &Store, sql: &str, params: &[String]) -> Result<Vec<Value>, ReadFailed> {
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let c = store
        .db()
        .heavy()
        .await
        .map_err(|e| ReadFailed(e.to_string()))?;
    let rows = c
        .query(&crate::billing_stats::text_bound_sql(sql), &refs)
        .await
        .map_err(|e| ReadFailed(e.to_string()))?;
    Ok(crate::pgrow::rows_json(&rows))
}

/// `Number(r.k || 0)`.
fn n0(r: &Value, k: &str) -> Value {
    number_value(match r.get(k) {
        Some(v) if truthy(v) => to_number(v),
        _ => 0.0,
    })
}

/// `costByModel({ vmId, accountId })`.
pub async fn cost_by_model(
    store: &Store,
    vm_id: Option<&str>,
    account_id: Option<&str>,
    owner_since_ms: Option<i64>,
) -> Result<Vec<Value>, ReadFailed> {
    let (cond, params) = filter_cond(None, None, vm_id, account_id, owner_since_ms)?;
    let rows = query(store, &usage_stats::cost_by_model_sql(&cond), &params).await?;
    Ok(rows.iter().map(usage_stats::cost_row).collect())
}

/// `vmUsageStats({ vmId, days })` = `_usageWindow({ vmId, days, rankExpr: path, rankKey:
/// 'endpoints', rankLimit: 8 })`; `now_ms` is the clock `shanghaiDayStartIso()` reads.
pub async fn vm_usage_stats(
    store: &Store,
    vm_id: Option<&str>,
    days: &Value,
    now_ms: i64,
    owner_since_ms: Option<i64>,
) -> Result<Value, ReadFailed> {
    let Some(vm) = vm_id.filter(|v| !v.is_empty()) else {
        return Ok(
            json!({ "days": 0, "since": null, "history": [], "models": [], "endpoints": [] }),
        );
    };
    // `Math.max(1, Math.min(90, Math.floor(Number(days)) || 30))`.
    let d = to_number(days).floor();
    let d = if d == 0.0 || d.is_nan() { 30.0 } else { d };
    let span = d.clamp(1.0, 90.0) as i64;
    let day_start = crate::billing_stats::shanghai_day_start_iso(now_ms);
    let start_ms = vm2_core::jscompat_local::time::date_parse(&day_start).unwrap_or(0.0) as i64;
    let since = iso_from_ms(start_ms - (span - 1) * 86_400_000);
    let (cond, params) = filter_cond(
        Some(&Value::String(since.clone())),
        None,
        Some(vm),
        None,
        owner_since_ms,
    )?;
    let hist_sql = usage_stats::history_sql(&cond);
    let models_sql = usage_stats::group_sql(usage_stats::MODEL_EXPR, &cond, 12);
    let ep_sql = usage_stats::group_sql("COALESCE(NULLIF(path, ''), '—')", &cond, 8);
    // One after another like Node: the drawer holds at most one connection of the shared `heavy`
    // pool (4 connections, also used by the slot list's billing), so opening a drawer can never
    // queue a `/api/panel/vms` build behind it.
    let h = query(store, &hist_sql, &params).await;
    let m = query(store, &models_sql, &params).await;
    let e = query(store, &ep_sql, &params).await;
    let history = h?.iter().map(usage_stats::history_row).collect();
    let ranked = |rows: Vec<Value>| Value::Array(rows.iter().map(usage_stats::group_row).collect());
    let mut out = Map::new();
    out.insert("days".into(), json!(span));
    out.insert("since".into(), json!(since));
    out.insert("history".into(), Value::Array(history));
    out.insert("models".into(), ranked(m?));
    out.insert("endpoints".into(), ranked(e?));
    Ok(Value::Object(out))
}

/// `costBetween({ since, until, vmId, accountId })`.
pub async fn cost_between(
    store: &Store,
    since: Option<&Value>,
    until: Option<&Value>,
    vm_id: Option<&str>,
    account_id: Option<&str>,
    owner_since_ms: Option<i64>,
) -> Result<Value, ReadFailed> {
    let (cond, params) = filter_cond(since, until, vm_id, account_id, owner_since_ms)?;
    let sql = format!(
        "
      SELECT
        COUNT(*) AS requests,
        COALESCE(SUM(input_tokens), 0) AS input_tokens,
        COALESCE(SUM(output_tokens), 0) AS output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
        COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS input_cost,
        COALESCE(SUM(output_cost), 0) AS output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
        COALESCE(SUM(actual_cost), 0) AS total_cost,
        COALESCE(SUM(CASE WHEN pricing_model = 'unpriced' AND ({TOTAL_TOKENS_SQL}) > 0 THEN 1 ELSE 0 END), 0) AS unpriced
      FROM usage_logs {cond}
    "
    );
    let rows = query(store, &sql, &params).await?;
    let row = rows.into_iter().next().unwrap_or(Value::Null);
    let mut out = Map::new();
    for k in [
        "requests",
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
        "unpriced",
    ] {
        out.insert(k.into(), n0(&row, k));
    }
    // `{ ...out, ...cacheHitStats(out) }`.
    let hit = crate::p10::dashboard::cache_hit_stats(&Value::Object(out.clone()));
    for (k, v) in hit {
        out.insert(k, v);
    }
    Ok(Value::Object(out))
}

/// `hasSuccessfulRequest({ owner_user_id })`.
pub async fn has_successful_request(
    store: &Store,
    owner_user_id: Option<&str>,
) -> Result<bool, ReadFailed> {
    let id = owner_user_id
        .map(|o| vm2_store::jscompat_local::js_trim(o).to_owned())
        .unwrap_or_default();
    let (sql, params) = if id.is_empty() {
        (
            "SELECT 1 AS ok FROM usage_logs WHERE status >= 200 AND status < 300  LIMIT 1"
                .to_owned(),
            Vec::new(),
        )
    } else {
        (
            "SELECT 1 AS ok FROM usage_logs WHERE status >= 200 AND status < 300 AND (user_id = $1 OR api_key_id IN (SELECT id FROM api_keys WHERE user_id = $2 AND deleted_at IS NULL) OR vm_owner_user_id = $3) LIMIT 1".to_owned(),
            vec![id.clone(), id.clone(), id],
        )
    };
    Ok(!query(store, &sql, &params).await?.is_empty())
}

/// `String(v)` of a JSON value for the id parameters (`vmId` / `accountId`).
pub fn id_text(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy(x)).map(to_js_string)
}

/// PANELSLOT 3: onboarding's two live facts (panel-routes.mjs:562-584 `collectOnboardingFacts`):
///
/// - `egress`: `proxyPool.panelSnapshot({ role, ownerUserId, vms: listVms(...), nodes })
///   .proxies.length` over the live exit controller (same snapshot `GET /api/panel/proxies` shows);
/// - `first_request`: `requestLog.hasSuccessfulRequest({ owner_user_id })` (usage-logs-repo.mjs
///   :581, one `SELECT 1 ... LIMIT 1`).
///
/// The default `NoOnboardingFacts` answered 0 proxies / no traffic, so the guide never ticked
/// these two steps. Usage profiles stay with P5 (the route applies them through `P5Deps` first).
///
/// `hasSuccessfulRequest` for a tenant without traffic finds no row and reads the whole
/// `usage_logs` table (the `ownerPred` OR has no index path; Node runs the same statement on every
/// guide load). Here the answer is kept per owner: a `true` for good (the step stays done), a
/// `false` for [`FIRST_REQUEST_MISS_TTL`], so a tenant reloading the page costs at most one scan
/// per 30 s (vm2-panel DIFFERENCES PANELSLOT-3).
pub struct LiveOnboardingFacts {
    pub proxies: std::sync::Arc<crate::handlers::proxies::ProxyService>,
    pub slots: std::sync::Arc<dyn crate::services::SlotDirectory>,
    pub store: Store,
    pub first_request: FirstRequestCache,
}

/// How long a "no successful request yet" answer is reused.
pub const FIRST_REQUEST_MISS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Per-owner `hasSuccessfulRequest` answers (`""` = the unscoped admin / super view).
#[derive(Default)]
pub struct FirstRequestCache(
    parking_lot::Mutex<std::collections::HashMap<String, (std::time::Instant, bool)>>,
);

impl FirstRequestCache {
    /// The cached answer for `owner`, if still valid.
    pub fn get(&self, owner: &str) -> Option<bool> {
        self.get_at(owner, std::time::Instant::now())
    }
    fn get_at(&self, owner: &str, now: std::time::Instant) -> Option<bool> {
        let g = self.0.lock();
        let (at, hit) = g.get(owner)?;
        (*hit || now.saturating_duration_since(*at) < FIRST_REQUEST_MISS_TTL).then_some(*hit)
    }
    /// Remember a successful read (failed reads are not cached).
    pub fn put(&self, owner: &str, hit: bool) {
        let mut g = self.0.lock();
        // Bounded: tenants are few; drop stale misses if it ever grows.
        if g.len() > 4096 {
            g.retain(|_, (at, hit)| *hit || at.elapsed() < FIRST_REQUEST_MISS_TTL);
        }
        g.insert(owner.to_owned(), (std::time::Instant::now(), hit));
    }
}

#[async_trait::async_trait]
impl crate::services::OnboardingFacts for LiveOnboardingFacts {
    async fn visible_proxy_count(&self, role: &str, owner_user_id: Option<&str>) -> usize {
        use crate::handlers::proxy_view::{SlotFacts, SnapshotInput, panel_snapshot};
        let vms = self.slots.list_views().await;
        let nodes = self.proxies.nodes.nodes();
        let ctl = self.proxies.ctl.lock().await;
        let none = |_: &vm2_slot::jscompat_local::json::JsObject| None;
        let input = SnapshotInput {
            rows: ctl.pool.rows(),
            config: &ctl.pool.config,
            facts: SlotFacts {
                vms: &vms,
                nodes: &nodes,
            },
            probing: false,
            anthropic: &none,
        };
        panel_snapshot(&input, role, owner_user_id)
            .get("proxies")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }
    async fn has_successful_request(&self, owner_user_id: Option<&str>) -> bool {
        let key = owner_user_id
            .map(|o| vm2_store::jscompat_local::js_trim(o).to_owned())
            .unwrap_or_default();
        if let Some(hit) = self.first_request.get(&key) {
            return hit;
        }
        // `ctx.requestLog.hasSuccessfulRequest(...)` throws through Node's route on a DB error;
        // the guide then shows the step as not done here instead of failing the whole page.
        match has_successful_request(&self.store, owner_user_id).await {
            Ok(hit) => {
                self.first_request.put(&key, hit);
                hit
            }
            Err(_) => false,
        }
    }
    async fn apply_usage_profile(&self, _mode: &str) -> Result<(), String> {
        Err("usage profiles are not available".to_owned())
    }
}

/// PANELSLOT 3: `slotRegistry.resolveSlotIdentity(id)` (vm/slot-code.mjs:304) over PG
/// `slot_identities`: `getBySlotId(key) || getByRawId(key) || (key.startsWith('gemini:') ?
/// getByRawId(rawIdFromSlotId(key)) : null)` with `key = cleanStr(id)`, each row through
/// `decodeSlotIdentityRow` (slot-identities-repo.mjs:98; vm2-store `slot_identities::decode`),
/// as the same `{ slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active,
/// created_at, updated_at }` object. A failed read is `None` (Node's `|| null`).
///
/// Node answers from its in-process maps (filled at boot and by every write), so a row written
/// by another process shows up after the next reload; vm2d reads PG every time (always current).
pub async fn resolve_slot_identity(store: &Store, id: &str) -> Option<Value> {
    let key = vm2_store::jscompat_local::js_trim(id);
    if key.is_empty() {
        return None;
    }
    let repo = store.slot_identities();
    let mut hit = repo.get(key).await.ok().flatten();
    if hit.is_none() {
        hit = repo.get_by_raw_id(key).await.ok().flatten();
    }
    if hit.is_none() {
        if let Some(raw) = key.strip_prefix("gemini:") {
            // `rawIdFromSlotId`: `String(slotId).trim()` then drop the prefix (no second trim);
            // `getByRawId` then cleans it again.
            let raw = vm2_store::jscompat_local::js_trim(raw);
            if !raw.is_empty() {
                hit = repo.get_by_raw_id(raw).await.ok().flatten();
            }
        }
    }
    hit.and_then(|i| serde_json::to_value(i).ok())
}

const ROLLUP_HOUR_MS: i64 = 3_600_000;

fn floor_hour_ms(ms: i64) -> i64 {
    ms.div_euclid(ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS
}

fn ceil_hour_ms(ms: i64) -> i64 {
    let f = floor_hour_ms(ms);
    if f == ms { ms } else { f + ROLLUP_HOUR_MS }
}

/// Exact partitioning of `[since_ms, until_ms]` across pruned hourly rollups and surviving raw
/// `usage_logs`, guaranteeing that pre-window minutes `[floor_hour(since), since)` and post-window
/// minutes `(until, ceil_hour(until))` are NEVER silently overcounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RollupPartition {
    /// Full hourly rollup range `[start, end)` strictly inside `[since_ms, min(pruned_ms, until_ms + 1))`.
    rollup_range: Option<(i64, i64)>,
    /// Start of raw `usage_logs` query `[raw_start, until_ms]`, if unpruned window tail remains.
    raw_start_ms: Option<i64>,
    /// True iff no portion of `[since_ms, until_ms]` was lost to pruning or sub-hour truncation.
    coverage_complete: bool,
}

fn plan_rollup_partition(since_ms: i64, until_ms: i64, pruned_ms: i64) -> RollupPartition {
    let window_end_excl = until_ms.saturating_add(1);
    if pruned_ms <= since_ms {
        return RollupPartition {
            rollup_range: None,
            raw_start_ms: Some(since_ms),
            coverage_complete: true,
        };
    }
    let pruned_window_end = pruned_ms.min(window_end_excl);
    let rollup_start = ceil_hour_ms(since_ms);
    let rollup_end = floor_hour_ms(pruned_window_end);
    let rollup_range = (rollup_start < rollup_end).then_some((rollup_start, rollup_end));
    let raw_start = match rollup_range {
        Some((_, re)) => re,
        None => since_ms,
    };
    let raw_start_ms = (raw_start <= until_ms && pruned_ms < window_end_excl).then_some(raw_start);
    let coverage_complete = rollup_start == since_ms && rollup_end >= pruned_window_end;
    RollupPartition {
        rollup_range,
        raw_start_ms,
        coverage_complete,
    }
}

/// Sums sealed hourly account rollup buckets in `[since, until)` for hours already pruned from
/// raw `usage_logs`. Returns `None` when the query fails or yields no rows.
async fn hourly_rollup_between(
    store: &Store,
    since_iso: &str,
    until_iso: &str,
    vm_id: Option<&str>,
    account_id: Option<&str>,
) -> Option<Value> {
    let mut parts: Vec<String> = vec![
        "bucket_start >= ($1::text)::timestamptz".to_owned(),
        "bucket_start < ($2::text)::timestamptz".to_owned(),
    ];
    let mut params: Vec<String> = vec![since_iso.to_owned(), until_iso.to_owned()];
    if let Some(v) = vm_id.filter(|v| !v.is_empty()) {
        params.push(v.to_owned());
        parts.push(format!("vm_id = ${}", params.len()));
    }
    if let Some(a) = account_id.filter(|v| !v.is_empty()) {
        params.push(a.to_owned());
        parts.push(format!("account_id = ${}", params.len()));
    }
    let sql = format!(
        "SELECT
            COALESCE(SUM(total_requests), 0) AS requests,
            COALESCE(SUM(sla_success), 0) AS success,
            COALESCE(SUM(sla_errors), 0) AS errors,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
            COALESCE(SUM(prompt_tokens), 0) AS prompt_tokens,
            COALESCE(SUM(input_cost), 0) AS input_cost,
            COALESCE(SUM(output_cost), 0) AS output_cost,
            COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
            COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
            COALESCE(SUM(total_cost), 0) AS total_cost,
            COALESCE(SUM(unpriced), 0) AS unpriced
         FROM usage_dashboard_hourly_accounts
         WHERE {}",
        parts.join(" AND ")
    );
    let rows = query(store, &sql, &params).await.ok()?;
    let row = rows.into_iter().next()?;
    if to_number(row.get("requests").unwrap_or(&Value::Null)) <= 0.0
        && to_number(row.get("total_cost").unwrap_or(&Value::Null)) <= 0.0
    {
        return None;
    }
    Some(row)
}

fn sum_cost_rows(a: &Value, b: &Value) -> Value {
    let mut out = Map::new();
    for k in [
        "requests",
        "success",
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
        "unpriced",
    ] {
        let av = a
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let bv = b
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        out.insert(k.into(), number_value(av + bv));
    }
    let hit = crate::p10::dashboard::cache_hit_stats(&Value::Object(out.clone()));
    for (k, v) in hit {
        out.insert(k, v);
    }
    Value::Object(out)
}

/// `cost_between` supplemented by sealed `usage_dashboard_hourly_accounts` buckets for full hours
/// strictly contained inside the pruned prefix `[since, min(pruned, until + 1))` (when
/// `owner_since_ms` is absent). Never pulls pre-window minutes `[floor_hour(since), since)` or
/// post-window minutes `(until, ceil_hour(until))`, never double-counts surviving raw logs, and
/// returns `(row, coverage_complete)` where `coverage_complete` is `false` whenever any sub-hour
/// or pruned slice could not be reconstructed without overcounting.
async fn cost_between_with_rollups(
    store: &Store,
    since: Option<&Value>,
    until: Option<&Value>,
    vm_id: Option<&str>,
    account_id: Option<&str>,
    owner_since_ms: Option<i64>,
    pruned_through: Option<&str>,
) -> Result<(Value, bool), ReadFailed> {
    let pruned_ms = pruned_through
        .filter(|s| !s.is_empty())
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);
    let since_ms = since
        .and_then(iso_of)
        .and_then(|s| vm2_core::jscompat_local::time::date_parse(&s))
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);
    let until_ms = until
        .and_then(iso_of)
        .and_then(|s| vm2_core::jscompat_local::time::date_parse(&s))
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);

    // Only bypass hourly rollups when `owner_since_ms` is close enough to `[since_ms, until_ms]`
    // that an hourly bucket could contain requests started before the tenant change (conservative
    // 1-hour buffer covers max LLM request duration). A tenant change strictly >1 hour before the
    // window starts cannot affect sealed rollup buckets inside `[ceil_hour(since_ms), ...)`.
    let owner_blocks_rollups = match (owner_since_ms, since_ms) {
        (Some(oms), Some(sms)) => oms > sms.saturating_sub(ROLLUP_HOUR_MS),
        (Some(_), None) => true,
        (None, _) => false,
    };
    if owner_blocks_rollups {
        let row = cost_between(store, since, until, vm_id, account_id, owner_since_ms).await?;
        let eff_start = since_ms.into_iter().chain(owner_since_ms).max();
        let cov_ok = match (pruned_ms, eff_start) {
            (Some(p), Some(s)) => p <= s,
            _ => true,
        };
        return Ok((row, cov_ok));
    }

    let (Some(pruned_ms), Some(since_ms), Some(until_ms)) = (pruned_ms, since_ms, until_ms) else {
        let row = cost_between(store, since, until, vm_id, account_id, owner_since_ms).await?;
        return Ok((row, true));
    };

    let plan = plan_rollup_partition(since_ms, until_ms, pruned_ms);
    let pre = match plan.rollup_range {
        Some((rs, re)) => {
            hourly_rollup_between(store, &iso_from_ms(rs), &iso_from_ms(re), vm_id, account_id)
                .await
        }
        None => None,
    };
    let post = match plan.raw_start_ms {
        Some(raw_start) => {
            cost_between(
                store,
                Some(&Value::String(iso_from_ms(raw_start))),
                until,
                vm_id,
                account_id,
                owner_since_ms,
            )
            .await?
        }
        None => json!({}),
    };
    let row = match pre {
        Some(pre_row) => sum_cost_rows(&pre_row, &post),
        None => post,
    };
    Ok((row, plan.coverage_complete))
}

#[allow(clippy::too_many_arguments)]
fn build_summary_record(
    slot_id: &str,
    credential_key: &str,
    provider: &str,
    owner_user_id: Option<String>,
    lifecycle_id: Option<String>,
    window_kind: &str,
    window_start: &str,
    window_end: &str,
    status: &str,
    used_ratio: f64,
    period: &Value,
    unpriced: i64,
    coverage_complete: bool,
    closed_at: Option<String>,
    now_iso: &str,
) -> vm2_store::repos::credential_window_summaries::WindowSummaryRecord {
    let g_i = |k: &str| {
        period
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
            .floor() as i64
    };
    let g_f = |k: &str| {
        period
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    };
    let input_tokens = g_i("input_tokens");
    let output_tokens = g_i("output_tokens");
    let cache_read_tokens = g_i("cache_read_tokens");
    let cache_creation_tokens = g_i("cache_creation_tokens");
    let total_tokens = input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens;
    let mut rec = vm2_store::repos::credential_window_summaries::WindowSummaryRecord {
        slot_id: slot_id.to_owned(),
        credential_key: credential_key.to_owned(),
        window_kind: window_kind.to_owned(),
        window_start: window_start.to_owned(),
        window_end: window_end.to_owned(),
        provider: provider.to_owned(),
        owner_user_id,
        lifecycle_id,
        status: status.to_owned(),
        used_ratio: used_ratio.clamp(0.0, 1.0),
        requests: g_i("requests"),
        success_requests: g_i("success"),
        error_requests: g_i("errors"),
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        total_tokens,
        input_cost: g_f("input_cost"),
        output_cost: g_f("output_cost"),
        cache_read_cost: g_f("cache_read_cost"),
        cache_creation_cost: g_f("cache_creation_cost"),
        total_cost: g_f("total_cost"),
        unpriced: unpriced.max(0),
        estimated_total_usd: None,
        coverage_complete,
        closed_at,
        updated_at: now_iso.to_owned(),
    };
    rec.estimated_total_usd = rec.compute_estimated_total_usd();
    rec
}

#[allow(clippy::too_many_arguments)]
fn summary_from_period(
    scope: &crate::handlers::slots::detail::BillingScope,
    slot_id: &str,
    credential_key: &str,
    window_kind: &str,
    window_start: &str,
    window_end: &str,
    status: &str,
    used_ratio: f64,
    period: &Value,
    unpriced: i64,
    coverage_complete: bool,
    closed_at: Option<String>,
    now_iso: &str,
) -> vm2_store::repos::credential_window_summaries::WindowSummaryRecord {
    build_summary_record(
        slot_id,
        credential_key,
        &scope.provider,
        scope.owner_user_id.clone(),
        scope.lifecycle_id.clone(),
        window_kind,
        window_start,
        window_end,
        status,
        used_ratio,
        period,
        unpriced,
        coverage_complete,
        closed_at,
        now_iso,
    )
}

fn upsert_cached_summary(
    list: &mut Vec<vm2_store::repos::credential_window_summaries::WindowSummaryRecord>,
    saved: vm2_store::repos::credential_window_summaries::WindowSummaryRecord,
) {
    use vm2_store::repos::credential_window_summaries::same_cycle_end;
    if let Some(pos) = list.iter().position(|r| {
        r.window_kind == saved.window_kind
            && (r.window_start == saved.window_start
                || same_cycle_end(&saved.window_kind, &r.window_end, &saved.window_end))
    }) {
        list[pos] = saved;
    } else {
        list.insert(0, saved);
    }
}

/// Returns `true` when an already-persisted matching cycle row in `existing` strictly dominates
/// `incoming` (no status promotion, no counter/cost/ratio/unpriced growth, no coverage upgrade),
/// allowing read-only detail views to skip redundant PG write transactions.
fn persisted_summary_dominates(
    existing: &[vm2_store::repos::credential_window_summaries::WindowSummaryRecord],
    incoming: &vm2_store::repos::credential_window_summaries::WindowSummaryRecord,
) -> bool {
    use vm2_store::repos::credential_window_summaries::{WINDOW_STATUS_CLOSED, same_cycle_end};
    let Some(cur) = existing.iter().find(|r| {
        r.window_kind == incoming.window_kind
            && (r.window_start == incoming.window_start
                || same_cycle_end(&incoming.window_kind, &r.window_end, &incoming.window_end))
    }) else {
        return false;
    };
    if incoming.status == WINDOW_STATUS_CLOSED && cur.status != WINDOW_STATUS_CLOSED {
        return false;
    }
    if incoming.coverage_complete && !cur.coverage_complete {
        return false;
    }
    cur.requests >= incoming.requests
        && cur.success_requests >= incoming.success_requests
        && cur.error_requests >= incoming.error_requests
        && cur.input_tokens >= incoming.input_tokens
        && cur.output_tokens >= incoming.output_tokens
        && cur.cache_read_tokens >= incoming.cache_read_tokens
        && cur.cache_creation_tokens >= incoming.cache_creation_tokens
        && cur.total_tokens >= incoming.total_tokens
        && cur.input_cost >= incoming.input_cost
        && cur.output_cost >= incoming.output_cost
        && cur.cache_read_cost >= incoming.cache_read_cost
        && cur.cache_creation_cost >= incoming.cache_creation_cost
        && cur.total_cost >= incoming.total_cost
        && cur.unpriced >= incoming.unpriced
        && cur.used_ratio >= incoming.used_ratio
}

/// The drawer's usage-log reads (`buildAccountBilling`, panel-api.mjs:1833-1846 + :3768) written
/// into `facts`, augmented with persisted statistical-result-only `credential_window_summaries` so
/// single-credential 5H / 7D cycle comparisons survive raw `usage_logs` retention pruning.
///
/// One statement at a time, as Node: a drawer holds at most one connection of the `heavy` pool
/// (shared with the slot list's billing aggregate), so `/api/panel/vms` never waits behind it.
pub async fn fill_detail_usage(
    store: &Store,
    scope: &crate::handlers::slots::detail::BillingScope,
    facts: &mut crate::handlers::slots::detail::DetailFacts,
) {
    let vm = id_text(scope.vm_id.as_ref());
    let acc = id_text(scope.account_id.as_ref());
    let owner_since = match scope.owner_change {
        None => None,
        Some(Some(ms)) => Some(ms),
        // Nothing can be told apart: show nothing.
        Some(None) => return,
    };
    let owner_since_iso = owner_since.map(iso_from_ms);
    let tenant_owner = (scope.caller_role == "user")
        .then_some(scope.owner_user_id.as_deref())
        .flatten();
    if let (Some(slot_id), Some(cred_key)) = (vm.as_deref(), scope.credential_key.as_deref()) {
        if let Ok(rows) = store
            .credential_window_summaries()
            .list_for_credential(slot_id, cred_key, owner_since_iso.as_deref(), tenant_owner)
            .await
        {
            facts.persisted_window_summaries = rows;
        }
    }
    let by_model = cost_by_model(store, vm.as_deref(), acc.as_deref(), owner_since)
        .await
        .unwrap_or_default();
    let read_usage = scope.reads_beyond_by_model(&by_model);
    let read_windows = scope.reads_window_summaries();
    facts.cost_by_model = by_model;
    if !read_usage && !read_windows {
        return;
    }
    if read_usage {
        facts.usage_stats = match vm.as_deref() {
            Some(v) => vm_usage_stats(store, Some(v), &json!(30), scope.now as i64, owner_since)
                .await
                .unwrap_or(Value::Null),
            None => Value::Null,
        };
    }
    let pruned_through = if !scope.closed_windows.is_empty() {
        store
            .settings()
            .get("usage_logs_pruned_through")
            .await
            .ok()
            .flatten()
            .and_then(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let now_iso = iso_from_ms(scope.now as i64);
    for (key, start, until) in &scope.closed_windows {
        let start_ms = iso_of(start)
            .and_then(|s| vm2_core::jscompat_local::time::date_parse(&s))
            .filter(|f| f.is_finite())
            .map(|f| f.trunc() as i64);
        let until_ms = until.is_finite().then(|| until.trunc() as i64);
        // On a reused slot, never read raw `usage_logs` (or rollups) predating the active
        // credential lifecycle's `loaded_at`.
        let mut effective_since = start.clone();
        let mut clamped_by_loaded_at = false;
        if let Some(loaded_ms) = scope.credential_loaded_at_ms {
            if until_ms.is_some_and(|u| loaded_ms > u) {
                continue;
            }
            if start_ms.is_some_and(|s| loaded_ms > s) {
                effective_since = Value::String(iso_from_ms(loaded_ms));
                clamped_by_loaded_at = true;
            }
        }
        let (mut row, rollup_cov_ok) = cost_between_with_rollups(
            store,
            Some(&effective_since),
            Some(&json!(until)),
            vm.as_deref(),
            acc.as_deref(),
            owner_since,
            pruned_through.as_deref(),
        )
        .await
        .unwrap_or((Value::Null, false));
        let partial_gap = !rollup_cov_ok || clamped_by_loaded_at;
        if partial_gap && let Value::Object(ref mut m) = row {
            m.insert("partial_rollup_gap".into(), Value::Bool(true));
        }
        if let (Some(slot_id), Some(cred_key), Some(meta)) = (
            vm.as_deref(),
            scope.credential_key.as_deref(),
            scope.closed_window_meta.iter().find(|m| m.key == *key),
        ) {
            let unpriced = row
                .get("unpriced")
                .map(to_number)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0) as i64;
            let effective_cov = meta.coverage_complete && !partial_gap;
            let rec = summary_from_period(
                scope,
                slot_id,
                cred_key,
                key,
                &meta.start,
                &meta.end,
                vm2_store::repos::credential_window_summaries::WINDOW_STATUS_CLOSED,
                meta.used_ratio,
                &row,
                unpriced,
                effective_cov,
                Some(meta.end.clone()),
                &now_iso,
            );
            if (rec.requests > 0 || rec.total_cost > 0.0 || rec.used_ratio > 0.0)
                && !persisted_summary_dominates(&facts.persisted_window_summaries, &rec)
            {
                if let Ok(committed) = store.credential_window_summaries().upsert(&rec).await {
                    upsert_cached_summary(
                        &mut facts.persisted_window_summaries,
                        committed.value().clone(),
                    );
                }
            }
        }
        facts.prev_window_costs.insert((*key).to_owned(), row);
    }
    if let (Some(slot_id), Some(cred_key)) = (vm.as_deref(), scope.credential_key.as_deref()) {
        for open in &scope.open_windows {
            let rec = summary_from_period(
                scope,
                slot_id,
                cred_key,
                open.key,
                &open.start,
                &open.end,
                vm2_store::repos::credential_window_summaries::WINDOW_STATUS_OPEN,
                open.used_ratio,
                &open.period,
                open.unpriced,
                open.coverage_complete,
                None,
                &now_iso,
            );
            if (rec.requests > 0 || rec.total_cost > 0.0 || rec.used_ratio > 0.0)
                && !persisted_summary_dominates(&facts.persisted_window_summaries, &rec)
            {
                if let Ok(committed) = store.credential_window_summaries().upsert(&rec).await {
                    upsert_cached_summary(
                        &mut facts.persisted_window_summaries,
                        committed.value().clone(),
                    );
                }
            }
        }
    }
}

// --------------------------------------------------------------------------- Background sealing

const WINDOW_5H_MS_I64: i64 = 5 * 3_600_000;
const WINDOW_7D_MS_I64: i64 = 7 * 86_400_000;

/// Summary of one background `credential_window_summaries` sealing sweep.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SealSweepReport {
    pub claude_slots: usize,
    pub codex_slots: usize,
    pub summaries_sealed: usize,
    pub errors: usize,
}

#[derive(Clone, Debug, Default)]
struct SealCoverageMeta {
    pruned_through: Option<String>,
    coverage_start_ms: Option<i64>,
}

impl SealCoverageMeta {
    fn covers_start(&self, start_ms: i64) -> bool {
        self.coverage_start_ms.is_some_and(|cov| cov <= start_ms)
    }
}

#[derive(Clone, Debug)]
struct WindowSealTarget {
    slot_id: String,
    account_id: Option<String>,
    credential_key: String,
    provider: String,
    owner_user_id: Option<String>,
    lifecycle_id: Option<String>,
    loaded_at_ms: Option<i64>,
    owner_since_ms: Option<i64>,
    window_history: Value,
    open_5h: Option<(f64, i64)>,
    open_7d: Option<(f64, i64)>,
}

fn clean_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn parse_iso_ms_opt(s: Option<&str>) -> Option<i64> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64)
}

fn parse_open_hint_from_unified(unified: &Value, key: &str, now_ms: i64) -> Option<(f64, i64)> {
    let win = unified
        .get("headers")
        .and_then(|h| h.get(key))
        .filter(|v| truthy(v))
        .or_else(|| unified.get(key).filter(|v| truthy(v)))?;
    let reset_ms = vm2_sched_helpers::dataplane::window::parse_reset_ms(win.get("reset"));
    if !reset_ms.is_finite() || (reset_ms.trunc() as i64) <= now_ms {
        return None;
    }
    let ratio = vm2_sched_helpers::dataplane::window::to_percent_used(win.get("utilization"))
        .map(|p| (p / 100.0).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    Some((ratio, reset_ms.trunc() as i64))
}

fn parse_open_hint_from_codex(
    pct: Option<f64>,
    reset_at: Option<&str>,
    now_ms: i64,
) -> Option<(f64, i64)> {
    let reset_ms = parse_iso_ms_opt(reset_at)?;
    if reset_ms <= now_ms {
        return None;
    }
    let ratio = pct
        .filter(|v| v.is_finite())
        .map(|p| (p / 100.0).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    Some((ratio, reset_ms))
}

async fn read_seal_coverage_meta(store: &Store) -> SealCoverageMeta {
    let read_setting = |key: &'static str| async move {
        store
            .settings()
            .get(key)
            .await
            .ok()
            .flatten()
            .and_then(|v| match v {
                Value::String(s) => clean_opt(Some(&s)),
                _ => None,
            })
    };
    let origin_str = read_setting("usage_logs_db_created_at").await;
    let pruned_str = read_setting("usage_logs_pruned_through").await;
    let schema_str = match store.db().heavy().await {
        Ok(c) => c
            .query_opt(
                "SELECT MIN(applied_at) AS t FROM schema_migrations WHERE version = '001'",
                &[],
            )
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<_, Option<String>>("t").ok().flatten())
            .and_then(|s| clean_opt(Some(&s))),
        Err(_) => None,
    };
    let origin_ms = parse_iso_ms_opt(origin_str.as_deref());
    let schema_ms = parse_iso_ms_opt(schema_str.as_deref());
    let pruned_ms = parse_iso_ms_opt(pruned_str.as_deref());
    let created_ms = match (origin_ms, schema_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let coverage_start_ms = match (created_ms, pruned_ms) {
        (Some(c), Some(p)) => Some(c.max(p)),
        (Some(c), None) => Some(c),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    SealCoverageMeta {
        pruned_through: pruned_str,
        coverage_start_ms,
    }
}

fn vm_is_codex_mirror(vm: &vm2_store::repos::vms::VmMirror) -> bool {
    vm.vm.as_ref().is_some_and(|v| {
        v.get("platform")
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("openai"))
            || v.get("codex").is_some_and(Value::is_object)
    })
}

fn vm_is_explicitly_unbound(vm: &vm2_store::repos::vms::VmMirror, is_codex: bool) -> bool {
    let Some(doc) = vm.vm.as_ref() else {
        return false;
    };
    let section = if is_codex {
        doc.get("codex")
    } else {
        doc.get("claude")
    };
    let Some(sec) = section.and_then(Value::as_object) else {
        return false;
    };
    sec.get("has_access") == Some(&Value::Bool(false))
        && sec
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
}

fn lc_owned_by_another(row_owner: Option<&str>, slot_owner: Option<&str>) -> bool {
    let row = clean_opt(row_owner);
    row.is_some() && row != clean_opt(slot_owner)
}

/// Slot IDs can be reused after deletion: an `owner_changed` event predating `vm.created_at`
/// belongs to an earlier slot and must not clamp this slot's window summaries.
fn effective_owner_since_ms(
    owner_change_iso: Option<&str>,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
) -> Option<i64> {
    let changed_ms = parse_iso_ms_opt(owner_change_iso)?;
    let created_ms = vm.and_then(|v| {
        parse_iso_ms_opt(v.created_at.as_deref()).or_else(|| {
            parse_iso_ms_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.get("created_at"))
                    .and_then(Value::as_str),
            )
        })
    });
    if created_ms.is_some_and(|c| changed_ms < c) {
        return None;
    }
    Some(changed_ms)
}

fn build_claude_seal_target(
    acc: &vm2_store::repos::accounts::AccountRecord,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
    lc: Option<&vm2_store::repos::credential_lifecycles::Lifecycle>,
    owner_since_ms: Option<i64>,
    now_ms: i64,
) -> Option<WindowSealTarget> {
    let slot_id = clean_opt(acc.vm_id.as_deref())?;
    let scoped = vm2_sched_helpers::claude::scoped_identity(&acc.account_id);
    let base_uuid = scoped.map(|(u, _)| u).unwrap_or(acc.account_id.as_str());
    let acc_org = clean_opt(acc.org_uuid.as_deref()).or_else(|| scoped.map(|(_, o)| o.to_owned()));
    let acc_email = clean_opt(acc.email.as_deref());
    let vm_acct = vm.and_then(|v| {
        clean_opt(v.account_uuid.as_deref()).or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/claude/account_uuid"))
                    .and_then(Value::as_str),
            )
        })
    });
    let vm_org = vm.and_then(|v| {
        clean_opt(v.org_uuid.as_deref()).or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/claude/org_uuid"))
                    .and_then(Value::as_str),
            )
        })
    });
    let vm_email = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/claude/email"))
                .and_then(Value::as_str),
        )
        .or_else(|| clean_opt(v.email.as_deref()))
    });
    if let Some(vm) = vm {
        if vm_is_codex_mirror(vm) || vm_is_explicitly_unbound(vm, false) {
            return None;
        }
        if let Some(ref expected) = vm_acct
            && base_uuid != expected.as_str()
            && acc.account_id != expected.as_str()
        {
            return None;
        }
        if let (Some(expected_org), Some(actual_org)) = (vm_org.as_deref(), acc_org.as_deref())
            && expected_org != actual_org
        {
            return None;
        }
        if vm_acct.is_none()
            && let (Some(expected_email), Some(actual_email)) =
                (vm_email.as_deref(), acc_email.as_deref())
            && !expected_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let vm_owner = vm.and_then(|v| v.owner_user_id.as_deref());
    let active_lc = lc.filter(|l| {
        l.provider == "anthropic"
            && (vm.is_none() || !lc_owned_by_another(l.owner_user_id.as_deref(), vm_owner))
    });
    // Always cross-check `active_lc` (even when `vm` is present) so a stale `accounts` row can
    // never be sealed under a newly swapped credential's `credential_key` if the `vms` mirror
    // temporarily lags behind `credential_lifecycles`.
    if let Some(l) = active_lc {
        if let Some(ext) = clean_opt(l.external_account_id.as_deref())
            && base_uuid != ext.as_str()
            && acc.account_id != ext.as_str()
        {
            return None;
        }
        if let (Some(lc_email), Some(actual_email)) =
            (clean_opt(l.email.as_deref()), acc_email.as_deref())
            && !lc_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let open_5h = parse_open_hint_from_unified(&acc.unified, "5h", now_ms);
    let open_7d = parse_open_hint_from_unified(&acc.unified, "7d", now_ms);
    let has_history = acc
        .window_history
        .as_object()
        .is_some_and(|m| !m.is_empty());
    if !has_history && open_5h.is_none() && open_7d.is_none() {
        return None;
    }
    let credential_key = active_lc
        .and_then(|l| clean_opt(Some(&l.credential_key)))
        .or_else(|| {
            vm_acct.as_deref().map(|u| {
                let u_base = vm2_sched_helpers::claude::scoped_identity(u)
                    .map(|(b, _)| b)
                    .unwrap_or(u);
                format!("anthropic:{u_base}")
            })
        })
        .or_else(|| {
            (!base_uuid.is_empty() && base_uuid != slot_id)
                .then(|| format!("anthropic:{base_uuid}"))
        })
        .or_else(|| {
            vm_email
                .as_ref()
                .or(acc_email.as_ref())
                .map(|e| format!("anthropic:email:{}", e.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| format!("anthropic:slot:{slot_id}"));
    let owner_user_id = vm
        .and_then(|v| clean_opt(v.owner_user_id.as_deref()))
        .or_else(|| active_lc.and_then(|l| clean_opt(l.owner_user_id.as_deref())));
    let query_account_id = clean_opt(Some(base_uuid));
    Some(WindowSealTarget {
        slot_id,
        account_id: query_account_id,
        credential_key,
        provider: "anthropic".to_owned(),
        owner_user_id,
        lifecycle_id: active_lc.map(|l| l.lifecycle_id.clone()),
        loaded_at_ms: active_lc.and_then(|l| parse_iso_ms_opt(Some(&l.loaded_at))),
        owner_since_ms,
        window_history: acc.window_history.clone(),
        open_5h,
        open_7d,
    })
}

fn build_codex_seal_target(
    rec: &vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
    lc: Option<&vm2_store::repos::credential_lifecycles::Lifecycle>,
    owner_since_ms: Option<i64>,
    now_ms: i64,
) -> Option<WindowSealTarget> {
    let slot_id = clean_opt(Some(&rec.vm_id))?;
    let rec_org = clean_opt(rec.chatgpt_account_id.as_deref());
    let rec_email = clean_opt(rec.email.as_deref());
    let vm_org = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/codex/chatgpt_account_id"))
                .and_then(Value::as_str),
        )
        .or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/codex/account_id"))
                    .and_then(Value::as_str),
            )
        })
        .or_else(|| clean_opt(v.org_uuid.as_deref()))
    });
    let vm_email = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/codex/email"))
                .and_then(Value::as_str),
        )
        .or_else(|| clean_opt(v.email.as_deref()))
    });
    if let Some(vm) = vm {
        if !vm_is_codex_mirror(vm) || vm_is_explicitly_unbound(vm, true) {
            return None;
        }
        if let (Some(expected_org), Some(actual_org)) = (vm_org.as_deref(), rec_org.as_deref())
            && expected_org != actual_org
        {
            return None;
        }
        if let (Some(expected_email), Some(actual_email)) =
            (vm_email.as_deref(), rec_email.as_deref())
            && !expected_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let vm_owner = vm.and_then(|v| v.owner_user_id.as_deref());
    let active_lc = lc.filter(|l| {
        l.provider == "openai"
            && (vm.is_none() || !lc_owned_by_another(l.owner_user_id.as_deref(), vm_owner))
    });
    if let Some(l) = active_lc {
        if let (Some(lc_ext), Some(actual_org)) = (
            clean_opt(l.external_account_id.as_deref()),
            rec_org.as_deref(),
        ) && lc_ext != actual_org
        {
            return None;
        }
        if let (Some(lc_email), Some(actual_email)) =
            (clean_opt(l.email.as_deref()), rec_email.as_deref())
            && !lc_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let open_5h = parse_open_hint_from_codex(rec.used_5h_pct, rec.reset_5h_at.as_deref(), now_ms);
    let open_7d = parse_open_hint_from_codex(rec.used_7d_pct, rec.reset_7d_at.as_deref(), now_ms);
    let window_history = rec.window_history.clone().unwrap_or(Value::Null);
    let has_history = window_history.as_object().is_some_and(|m| !m.is_empty());
    if !has_history && open_5h.is_none() && open_7d.is_none() {
        return None;
    }
    let org_id = rec_org.or(vm_org);
    let email = rec_email.or(vm_email);
    let credential_key = active_lc
        .and_then(|l| clean_opt(Some(&l.credential_key)))
        .or_else(|| org_id.as_ref().map(|o| format!("openai:{o}")))
        .or_else(|| {
            email
                .as_ref()
                .map(|e| format!("openai:email:{}", e.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| format!("openai:slot:{slot_id}"));
    let owner_user_id = vm
        .and_then(|v| clean_opt(v.owner_user_id.as_deref()))
        .or_else(|| active_lc.and_then(|l| clean_opt(l.owner_user_id.as_deref())));
    Some(WindowSealTarget {
        slot_id,
        account_id: org_id,
        credential_key,
        provider: "openai".to_owned(),
        owner_user_id,
        lifecycle_id: active_lc.map(|l| l.lifecycle_id.clone()),
        loaded_at_ms: active_lc.and_then(|l| parse_iso_ms_opt(Some(&l.loaded_at))),
        owner_since_ms,
        window_history,
        open_5h,
        open_7d,
    })
}

async fn seal_target_windows(
    store: &Store,
    target: &WindowSealTarget,
    cov: &SealCoverageMeta,
    now_ms: i64,
) -> Result<usize, String> {
    use vm2_store::repos::credential_window_summaries::{
        WINDOW_STATUS_CLOSED, WINDOW_STATUS_OPEN, same_cycle_end,
    };
    let now_iso = iso_from_ms(now_ms);
    let clamp_ms = target
        .loaded_at_ms
        .into_iter()
        .chain(target.owner_since_ms)
        .max();
    let mut sealed = 0usize;

    for (kind, span_ms, open_hint) in [
        ("5h", WINDOW_5H_MS_I64, target.open_5h),
        ("7d", WINDOW_7D_MS_I64, target.open_7d),
    ] {
        // 1. Collect closed cycles from `window_history[kind].prev` and any elapsed `current`.
        let mut closed_candidates: Vec<(i64, i64, f64, String)> = Vec::new();
        let slot_hist = target.window_history.get(kind);
        if let Some(prev) = slot_hist
            .and_then(|s| s.get("prev"))
            .filter(|v| v.is_object())
            && let (Some(s_ms), Some(e_ms)) = (
                parse_iso_ms_opt(prev.get("start").and_then(Value::as_str)),
                parse_iso_ms_opt(prev.get("end").and_then(Value::as_str)),
            )
            && s_ms < e_ms
        {
            let ratio = prev
                .get("used_ratio")
                .map(to_number)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let closed_at = clean_opt(prev.get("closed_at").and_then(Value::as_str))
                .unwrap_or_else(|| iso_from_ms(e_ms));
            closed_candidates.push((s_ms, e_ms, ratio, closed_at));
        }
        if let Some(cur) = slot_hist
            .and_then(|s| s.get("current"))
            .filter(|v| v.is_object())
        {
            let cur_ms = vm2_sched_helpers::dataplane::window::parse_reset_ms(cur.get("reset"));
            if cur_ms.is_finite() && (cur_ms.trunc() as i64) <= now_ms {
                let e_ms = cur_ms.trunc() as i64;
                let s_ms = e_ms - span_ms;
                let end_iso = iso_from_ms(e_ms);
                let dup = closed_candidates
                    .iter()
                    .any(|(_, pe, _, _)| same_cycle_end(kind, &iso_from_ms(*pe), &end_iso));
                if !dup {
                    let ratio = cur
                        .get("used_ratio")
                        .map(to_number)
                        .filter(|v| v.is_finite())
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                    closed_candidates.push((s_ms, e_ms, ratio, end_iso));
                }
            }
        }

        for (start_ms, end_ms, used_ratio, closed_at) in closed_candidates {
            let until_ms = end_ms - 1;
            if clamp_ms.is_some_and(|c| c > until_ms) {
                continue;
            }
            let (query_start_ms, clamped) = match clamp_ms {
                Some(c) if c > start_ms => (c, true),
                _ => (start_ms, false),
            };
            let (row, rollup_cov_ok) = cost_between_with_rollups(
                store,
                Some(&Value::String(iso_from_ms(query_start_ms))),
                Some(&json!(until_ms)),
                Some(&target.slot_id),
                target.account_id.as_deref(),
                target.owner_since_ms,
                cov.pruned_through.as_deref(),
            )
            .await
            .map_err(|e| e.0)?;
            let unpriced = row
                .get("unpriced")
                .map(to_number)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0) as i64;
            let coverage_complete = cov.covers_start(start_ms) && rollup_cov_ok && !clamped;
            let rec = build_summary_record(
                &target.slot_id,
                &target.credential_key,
                &target.provider,
                target.owner_user_id.clone(),
                target.lifecycle_id.clone(),
                kind,
                &iso_from_ms(start_ms),
                &iso_from_ms(end_ms),
                WINDOW_STATUS_CLOSED,
                used_ratio,
                &row,
                unpriced,
                coverage_complete,
                Some(closed_at),
                &now_iso,
            );
            if rec.requests > 0 || rec.total_cost > 0.0 || rec.used_ratio > 0.0 {
                let _ = store
                    .credential_window_summaries()
                    .upsert(&rec)
                    .await
                    .map_err(|e| e.to_string())?;
                sealed += 1;
            }
        }

        // 2. Seal active open cycle (`current`) so long 7D cycles preserve early-cycle totals
        //    even when `usage_logs` retention is shorter than 7 days.
        let open_pair = open_hint.or_else(|| {
            let cur = slot_hist?.get("current")?.as_object()?;
            let cur_ms = vm2_sched_helpers::dataplane::window::parse_reset_ms(cur.get("reset"));
            if !cur_ms.is_finite() || (cur_ms.trunc() as i64) <= now_ms {
                return None;
            }
            let ratio = cur
                .get("used_ratio")
                .map(to_number)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            Some((ratio, cur_ms.trunc() as i64))
        });
        if let Some((used_ratio, end_ms)) = open_pair {
            let start_ms = end_ms - span_ms;
            let until_ms = now_ms.min(end_ms - 1);
            if until_ms >= start_ms && !clamp_ms.is_some_and(|c| c > until_ms) {
                let (query_start_ms, clamped) = match clamp_ms {
                    Some(c) if c > start_ms => (c, true),
                    _ => (start_ms, false),
                };
                let (row, rollup_cov_ok) = cost_between_with_rollups(
                    store,
                    Some(&Value::String(iso_from_ms(query_start_ms))),
                    Some(&json!(until_ms)),
                    Some(&target.slot_id),
                    target.account_id.as_deref(),
                    target.owner_since_ms,
                    cov.pruned_through.as_deref(),
                )
                .await
                .map_err(|e| e.0)?;
                let unpriced = row
                    .get("unpriced")
                    .map(to_number)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.0) as i64;
                let coverage_complete = cov.covers_start(start_ms) && rollup_cov_ok && !clamped;
                let rec = build_summary_record(
                    &target.slot_id,
                    &target.credential_key,
                    &target.provider,
                    target.owner_user_id.clone(),
                    target.lifecycle_id.clone(),
                    kind,
                    &iso_from_ms(start_ms),
                    &iso_from_ms(end_ms),
                    WINDOW_STATUS_OPEN,
                    used_ratio,
                    &row,
                    unpriced,
                    coverage_complete,
                    None,
                    &now_iso,
                );
                if rec.requests > 0 || rec.total_cost > 0.0 || rec.used_ratio > 0.0 {
                    let _ = store
                        .credential_window_summaries()
                        .upsert(&rec)
                        .await
                        .map_err(|e| e.to_string())?;
                    sealed += 1;
                }
            }
        }
    }
    Ok(sealed)
}

/// Sweeps all active Claude (`accounts`) and Codex (`codex_slot_runtime`) slots and seals their
/// per-credential 5H / 7D statistical summaries (`prev` + `current`) into
/// `credential_window_summaries` BEFORE raw `usage_logs` retention pruning runs.
pub async fn seal_all_active_window_summaries(
    store: &Store,
    now_ms: i64,
) -> Result<SealSweepReport, String> {
    let mut report = SealSweepReport::default();
    let vms_map: std::collections::HashMap<String, vm2_store::repos::vms::VmMirror> = store
        .vms()
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|v| (v.id.clone(), v))
        .collect();
    let accounts = store.accounts().list().await.map_err(|e| e.to_string())?;
    let codex_rows = store
        .codex_slot_runtime()
        .list_all()
        .await
        .map_err(|e| e.to_string())?;

    let mut slot_ids: Vec<String> = Vec::new();
    for acc in &accounts {
        if let Some(id) = clean_opt(acc.vm_id.as_deref())
            && !slot_ids.contains(&id)
        {
            slot_ids.push(id);
        }
    }
    for row in &codex_rows {
        if let Some(id) = clean_opt(Some(&row.vm_id))
            && !slot_ids.contains(&id)
        {
            slot_ids.push(id);
        }
    }
    if slot_ids.is_empty() {
        return Ok(report);
    }

    let lifecycles = store
        .credential_lifecycles()
        .list_active_by_slots(&slot_ids)
        .await
        .unwrap_or_default();
    let owner_changes = store
        .credential_lifecycles()
        .owner_changes_by_slot(&slot_ids)
        .await
        .unwrap_or_default();
    let cov = read_seal_coverage_meta(store).await;

    for acc in &accounts {
        let Some(slot_id) = clean_opt(acc.vm_id.as_deref()) else {
            continue;
        };
        let vm = vms_map.get(&slot_id);
        let owner_since =
            effective_owner_since_ms(owner_changes.get(&slot_id).map(String::as_str), vm);
        let Some(target) =
            build_claude_seal_target(acc, vm, lifecycles.get(&slot_id), owner_since, now_ms)
        else {
            continue;
        };
        report.claude_slots += 1;
        match seal_target_windows(store, &target, &cov, now_ms).await {
            Ok(n) => report.summaries_sealed += n,
            Err(e) => {
                report.errors += 1;
                tracing::warn!(
                    slot_id = %target.slot_id,
                    credential_key = %target.credential_key,
                    error = %e,
                    "[window-summaries] pre-prune seal failed for Claude slot"
                );
            }
        }
    }

    for row in &codex_rows {
        let Some(slot_id) = clean_opt(Some(&row.vm_id)) else {
            continue;
        };
        let vm = vms_map.get(&slot_id);
        let owner_since =
            effective_owner_since_ms(owner_changes.get(&slot_id).map(String::as_str), vm);
        let Some(target) =
            build_codex_seal_target(row, vm, lifecycles.get(&slot_id), owner_since, now_ms)
        else {
            continue;
        };
        report.codex_slots += 1;
        match seal_target_windows(store, &target, &cov, now_ms).await {
            Ok(n) => report.summaries_sealed += n,
            Err(e) => {
                report.errors += 1;
                tracing::warn!(
                    slot_id = %target.slot_id,
                    credential_key = %target.credential_key,
                    error = %e,
                    "[window-summaries] pre-prune seal failed for Codex slot"
                );
            }
        }
    }

    Ok(report)
}

/// Seals a single Claude account's `window_history` right after a quota window rollover.
pub async fn seal_single_claude_account(
    store: &Store,
    acc: &Map<String, Value>,
    now_ms: i64,
) -> Result<usize, String> {
    let Some(slot_id) = clean_opt(acc.get("vm_id").and_then(Value::as_str)) else {
        return Ok(0);
    };
    let Some(account_id) = clean_opt(acc.get("account_id").and_then(Value::as_str)) else {
        return Ok(0);
    };
    let vm = store.vms().get(&slot_id).await.ok().flatten();
    let slot_vec = vec![slot_id.clone()];
    let lifecycles = store
        .credential_lifecycles()
        .list_active_by_slots(&slot_vec)
        .await
        .unwrap_or_default();
    let owner_changes = store
        .credential_lifecycles()
        .owner_changes_by_slot(&slot_vec)
        .await
        .unwrap_or_default();
    let owner_since =
        effective_owner_since_ms(owner_changes.get(&slot_id).map(String::as_str), vm.as_ref());
    let rec = vm2_store::repos::accounts::AccountRecord {
        account_id,
        vm_id: Some(slot_id.clone()),
        email: clean_opt(acc.get("email").and_then(Value::as_str)),
        org_uuid: clean_opt(acc.get("org_uuid").and_then(Value::as_str)),
        name: None,
        platform: "claude".to_owned(),
        kind: "oauth".to_owned(),
        status: "active".to_owned(),
        priority: 50,
        rate_multiplier: 1.0,
        schedulable: true,
        max_concurrency: None,
        concurrency_override: 0,
        max_rpm: 0,
        rpm_override: 0,
        requests: 0,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        unified: acc.get("unified").cloned().unwrap_or(Value::Null),
        last_blocked: Value::Null,
        last_cli_rate_limit: Value::Null,
        window_history: acc.get("window_history").cloned().unwrap_or(Value::Null),
        created_at: None,
        updated_at: None,
    };
    let Some(target) = build_claude_seal_target(
        &rec,
        vm.as_ref(),
        lifecycles.get(&slot_id),
        owner_since,
        now_ms,
    ) else {
        return Ok(0);
    };
    let cov = read_seal_coverage_meta(store).await;
    seal_target_windows(store, &target, &cov, now_ms).await
}

/// Seals a single Codex slot's `window_history` right after a quota window rollover.
pub async fn seal_single_codex_runtime(
    store: &Store,
    rec: &vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    now_ms: i64,
) -> Result<usize, String> {
    let Some(slot_id) = clean_opt(Some(&rec.vm_id)) else {
        return Ok(0);
    };
    let vm = store.vms().get(&slot_id).await.ok().flatten();
    let slot_vec = vec![slot_id.clone()];
    let lifecycles = store
        .credential_lifecycles()
        .list_active_by_slots(&slot_vec)
        .await
        .unwrap_or_default();
    let owner_changes = store
        .credential_lifecycles()
        .owner_changes_by_slot(&slot_vec)
        .await
        .unwrap_or_default();
    let owner_since =
        effective_owner_since_ms(owner_changes.get(&slot_id).map(String::as_str), vm.as_ref());
    let Some(target) = build_codex_seal_target(
        rec,
        vm.as_ref(),
        lifecycles.get(&slot_id),
        owner_since,
        now_ms,
    ) else {
        return Ok(0);
    };
    let cov = read_seal_coverage_meta(store).await;
    seal_target_windows(store, &target, &cov, now_ms).await
}

/// Best-effort non-blocking spawn for Claude quota window rollover sealing.
pub fn spawn_seal_claude_account(store: Store, acc: Map<String, Value>, now_ms: i64) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        if let Err(error) = seal_single_claude_account(&store, &acc, now_ms).await {
            tracing::warn!(%error, "[window-summaries] async rollover seal failed for Claude");
        }
    });
}

/// Best-effort non-blocking spawn for Codex quota window rollover sealing.
pub fn spawn_seal_codex_runtime(
    store: Store,
    rec: vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    now_ms: i64,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        if let Err(error) = seal_single_codex_runtime(&store, &rec, now_ms).await {
            tracing::warn!(vm_id = %rec.vm_id, %error, "[window-summaries] async rollover seal failed for Codex");
        }
    });
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use crate::handlers::slots::detail::{
        BillingScope, ClosedWindowMeta, DetailFacts, OpenWindowSnapshot,
    };

    #[tokio::test]
    async fn pg_fill_detail_usage_merges_hourly_rollups_and_survives_usage_log_pruning() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let schema = format!(
            "su_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();

        let scoped_url = if url.contains('?') {
            format!("{url}&options=-csearch_path%3D{schema}")
        } else {
            format!("{url}?options=-csearch_path%3D{schema}")
        };
        let cfg = gateway_store::StoreConfig {
            database_url: Some(scoped_url.clone()),
            ..Default::default()
        };
        vm2_store::migrations::apply_migrations(
            &cfg,
            &vm2_store::migrations::MigrateOptions {
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("apply migrations");
        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("build scoped pool");
        let store = Store::new(
            vm2_store::pool::Db::from_pool(pool),
            std::sync::Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );

        // Seed 1 sealed hourly rollup bucket in [05:00, 06:00) (pruned) + 1 live usage_log in [08:00, 09:00)
        // for a closed 5H window [05:00, 10:00), with usage_logs_pruned_through = 07:00Z.
        let w = store.db().write().await.unwrap();
        w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ('usage_logs_pruned_through', '\"2026-12-20T07:00:00Z\"', '2026-12-20T07:00:00.000Z')",
            &[],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_dashboard_hourly_accounts (
                bucket_start, account_id, vm_id, lifetime_account_id, is_fable, has_negative,
                total_requests, sla_success, sla_errors, unpriced,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost
             ) VALUES (
                '2026-12-20T05:00:00Z'::timestamptz, 'acct-a', 'vm-01', 'acct-a', 0, 0,
                12, 11, 1, 0,
                1000, 500, 2000, 100, 3100,
                2.0, 4.0, 0.5, 0.5, 7.0
             )",
            &[],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES (
                'log-1', '2026-12-20T08:30:00.000Z', '/v1/messages', 'POST', 200, 'vm-01', 'acct-a', 'acct-a',
                2000, 1000, 4000, 200,
                3.0, 6.0, 1.0, 1.0, 11.0
             )",
            &[],
        )
        .await
        .unwrap();
        drop(w);

        let now = vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let end_ms =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T10:00:00.000Z").unwrap();
        let scope = BillingScope {
            vm_id: Some(json!("vm-01")),
            account_id: Some(json!("acct-a")),
            credential_key: Some("anthropic:acct-a".into()),
            provider: "anthropic".into(),
            owner_user_id: None,
            lifecycle_id: None,
            credential_loaded_at_ms: None,
            caller_role: "admin".into(),
            closed_windows: vec![("5h", json!("2026-12-20T05:00:00.000Z"), end_ms - 1.0)],
            closed_window_meta: vec![ClosedWindowMeta {
                key: "5h",
                start: "2026-12-20T05:00:00.000Z".into(),
                end: "2026-12-20T10:00:00.000Z".into(),
                used_ratio: 0.75,
                coverage_complete: true,
            }],
            open_windows: vec![OpenWindowSnapshot {
                key: "5h",
                start: "2026-12-20T10:00:00.000Z".into(),
                end: "2026-12-20T15:00:00.000Z".into(),
                used_ratio: 0.4,
                period: json!({ "requests": 5, "total_cost": 8.0, "input_tokens": 500, "output_tokens": 250 }),
                unpriced: 0,
                coverage_complete: true,
            }],
            has_cost: true,
            owner_change: None,
            now,
        };

        // Pass 1: combines pruned rollup ($7, 12 req) + live usage_logs ($11, 1 req) = $18, 13 req.
        let mut facts1 = DetailFacts::default();
        fill_detail_usage(&store, &scope, &mut facts1).await;
        assert_eq!(facts1.prev_window_costs["5h"]["requests"], json!(13));
        assert_eq!(facts1.prev_window_costs["5h"]["total_cost"], json!(18));
        assert_eq!(facts1.persisted_window_summaries.len(), 2);

        // Pass 2: delete ALL usage_logs and hourly rollups, re-run fill_detail_usage -> persisted summaries MUST survive!
        let w = store.db().write().await.unwrap();
        w.execute("DELETE FROM usage_logs", &[]).await.unwrap();
        w.execute("DELETE FROM usage_dashboard_hourly_accounts", &[])
            .await
            .unwrap();
        drop(w);

        let mut facts2 = DetailFacts::default();
        fill_detail_usage(&store, &scope, &mut facts2).await;
        let closed = facts2
            .persisted_window_summaries
            .iter()
            .find(|r| r.window_kind == "5h" && r.status == "closed")
            .expect("persisted closed 5h summary survived log pruning");
        assert_eq!(closed.requests, 13);
        assert_eq!(closed.total_cost, 18.0);
        assert_eq!(closed.estimated_total_usd, Some(24.0));

        drop(store);
        let _ = admin
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await;
    }

    #[test]
    fn plan_rollup_partition_never_overcounts_sub_hour_boundaries() {
        let ts = |iso: &str| vm2_core::jscompat_local::time::date_parse(iso).unwrap() as i64;
        // 1. Exact hour boundaries -> full rollup + raw tail, coverage_complete = true.
        assert_eq!(
            plan_rollup_partition(
                ts("2026-12-20T05:00:00.000Z"),
                ts("2026-12-20T09:59:59.999Z"),
                ts("2026-12-20T07:00:00.000Z"),
            ),
            RollupPartition {
                rollup_range: Some((
                    ts("2026-12-20T05:00:00.000Z"),
                    ts("2026-12-20T07:00:00.000Z")
                )),
                raw_start_ms: Some(ts("2026-12-20T07:00:00.000Z")),
                coverage_complete: true,
            }
        );

        // 2. Mid-hour window start inside pruned range -> rollup starts at ceil_hour(05:23) = 06:00
        //    (never drags in [05:00, 05:23) pre-window traffic!) and coverage_complete = false.
        assert_eq!(
            plan_rollup_partition(
                ts("2026-12-20T05:23:00.000Z"),
                ts("2026-12-20T10:22:59.999Z"),
                ts("2026-12-20T07:00:00.000Z"),
            ),
            RollupPartition {
                rollup_range: Some((
                    ts("2026-12-20T06:00:00.000Z"),
                    ts("2026-12-20T07:00:00.000Z")
                )),
                raw_start_ms: Some(ts("2026-12-20T07:00:00.000Z")),
                coverage_complete: false,
            }
        );

        // 3. Mid-hour pruned_through inside [05:23, 06:00) -> no rollup bucket fits strictly inside;
        //    queries raw tail and marks coverage_complete = false.
        assert_eq!(
            plan_rollup_partition(
                ts("2026-12-20T05:23:00.000Z"),
                ts("2026-12-20T10:22:59.999Z"),
                ts("2026-12-20T05:45:00.000Z"),
            ),
            RollupPartition {
                rollup_range: None,
                raw_start_ms: Some(ts("2026-12-20T05:23:00.000Z")),
                coverage_complete: false,
            }
        );

        // 4. Entire mid-hour window pruned -> rollup stops at floor_hour(10:23) = 10:00
        //    (never pulls post-window [10:23, 11:00) traffic) and coverage_complete = false.
        assert_eq!(
            plan_rollup_partition(
                ts("2026-12-20T05:00:00.000Z"),
                ts("2026-12-20T10:22:59.999Z"),
                ts("2026-12-20T12:00:00.000Z"),
            ),
            RollupPartition {
                rollup_range: Some((
                    ts("2026-12-20T05:00:00.000Z"),
                    ts("2026-12-20T10:00:00.000Z")
                )),
                raw_start_ms: None,
                coverage_complete: false,
            }
        );

        // 5. Unpruned window (pruned <= since) -> raw only, coverage_complete = true.
        assert_eq!(
            plan_rollup_partition(
                ts("2026-12-20T05:23:00.000Z"),
                ts("2026-12-20T10:22:59.999Z"),
                ts("2026-12-20T05:00:00.000Z"),
            ),
            RollupPartition {
                rollup_range: None,
                raw_start_ms: Some(ts("2026-12-20T05:23:00.000Z")),
                coverage_complete: true,
            }
        );
    }

    #[tokio::test]
    async fn pg_mid_hour_boundary_no_overcount_and_reused_slot_loaded_at_isolation() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let schema = format!(
            "sub_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();

        let scoped_url = if url.contains('?') {
            format!("{url}&options=-csearch_path%3D{schema}")
        } else {
            format!("{url}?options=-csearch_path%3D{schema}")
        };
        let cfg = gateway_store::StoreConfig {
            database_url: Some(scoped_url.clone()),
            ..Default::default()
        };
        vm2_store::migrations::apply_migrations(
            &cfg,
            &vm2_store::migrations::MigrateOptions {
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("apply migrations");
        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("build scoped pool");
        let store = Store::new(
            vm2_store::pool::Db::from_pool(pool),
            std::sync::Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );

        // Seed rollup buckets at 05:00 ($50 pre-window traffic!) and 06:00 ($10 in-window),
        // pruned_through = 07:00Z, and two live usage_logs:
        //   - 07:30Z ($20, BEFORE Credential B was loaded onto reused slot vm-reuse)
        //   - 09:00Z ($15, AFTER Credential B was loaded at 08:00Z)
        let w = store.db().write().await.unwrap();
        w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ('usage_logs_pruned_through', '\"2026-12-20T07:00:00Z\"', '2026-12-20T07:00:00.000Z')",
            &[],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_dashboard_hourly_accounts (
                bucket_start, account_id, vm_id, lifetime_account_id, is_fable, has_negative,
                total_requests, sla_success, sla_errors, unpriced,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost
             ) VALUES
             ('2026-12-20T05:00:00Z'::timestamptz, 'acct-mid', 'vm-mid', 'acct-mid', 0, 0,
              99, 99, 0, 0, 10000, 5000, 0, 0, 10000, 20.0, 30.0, 0.0, 0.0, 50.0),
             ('2026-12-20T06:00:00Z'::timestamptz, 'acct-mid', 'vm-mid', 'acct-mid', 0, 0,
              4, 4, 0, 0, 400, 200, 0, 0, 400, 4.0, 6.0, 0.0, 0.0, 10.0)",
            &[],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES
             ('mid-live', '2026-12-20T08:30:00.000Z', '/v1/messages', 'POST', 200, 'vm-mid', 'acct-mid', 'acct-mid',
              500, 250, 0, 0, 2.0, 3.0, 0.0, 0.0, 5.0),
             ('reuse-old', '2026-12-20T07:30:00.000Z', '/v1/responses', 'POST', 200, 'vm-reuse', 'org-shared', 'org-shared',
              2000, 1000, 0, 0, 8.0, 12.0, 0.0, 0.0, 20.0),
             ('reuse-new', '2026-12-20T09:00:00.000Z', '/v1/responses', 'POST', 200, 'vm-reuse', 'org-shared', 'org-shared',
              1500, 750, 0, 0, 6.0, 9.0, 0.0, 0.0, 15.0)",
            &[],
        )
        .await
        .unwrap();
        drop(w);

        let now = vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap();

        // Case 1: Mid-hour window [05:23, 10:23) must skip bucket 05:00 ($50 pre-window!),
        // sum only bucket 06:00 ($10) + live 08:30 ($5) = $15, and mark coverage_complete = false.
        let end_mid =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T10:23:00.000Z").unwrap();
        let scope_mid = BillingScope {
            vm_id: Some(json!("vm-mid")),
            account_id: Some(json!("acct-mid")),
            credential_key: Some("anthropic:acct-mid".into()),
            provider: "anthropic".into(),
            caller_role: "admin".into(),
            closed_windows: vec![("5h", json!("2026-12-20T05:23:00.000Z"), end_mid - 1.0)],
            closed_window_meta: vec![ClosedWindowMeta {
                key: "5h",
                start: "2026-12-20T05:23:00.000Z".into(),
                end: "2026-12-20T10:23:00.000Z".into(),
                used_ratio: 0.5,
                coverage_complete: true,
            }],
            has_cost: true,
            now,
            ..Default::default()
        };
        let mut facts_mid = DetailFacts::default();
        fill_detail_usage(&store, &scope_mid, &mut facts_mid).await;
        assert_eq!(facts_mid.prev_window_costs["5h"]["total_cost"], json!(15));
        assert_eq!(facts_mid.prev_window_costs["5h"]["requests"], json!(5));
        assert_eq!(
            facts_mid.prev_window_costs["5h"]["partial_rollup_gap"],
            json!(true)
        );
        let mid_rec = facts_mid
            .persisted_window_summaries
            .iter()
            .find(|r| r.window_kind == "5h")
            .expect("persisted mid-hour summary");
        assert_eq!(mid_rec.total_cost, 15.0);
        assert!(!mid_rec.coverage_complete);
        assert_eq!(mid_rec.estimated_total_usd, None);

        // Case 2: Reused slot where Credential B was loaded at 08:00Z MUST NOT absorb
        // Credential A's 07:30Z ($20) row from closed window [05:00, 10:00).
        let end_reuse =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T10:00:00.000Z").unwrap();
        let loaded_b =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T08:00:00.000Z").unwrap() as i64;
        let scope_reuse = BillingScope {
            vm_id: Some(json!("vm-reuse")),
            account_id: Some(json!("org-shared")),
            credential_key: Some("openai:org-shared:member-b@example.com".into()),
            provider: "openai".into(),
            credential_loaded_at_ms: Some(loaded_b),
            caller_role: "admin".into(),
            closed_windows: vec![("5h", json!("2026-12-20T05:00:00.000Z"), end_reuse - 1.0)],
            closed_window_meta: vec![ClosedWindowMeta {
                key: "5h",
                start: "2026-12-20T05:00:00.000Z".into(),
                end: "2026-12-20T10:00:00.000Z".into(),
                used_ratio: 0.6,
                coverage_complete: true,
            }],
            has_cost: true,
            now,
            ..Default::default()
        };
        let mut facts_reuse = DetailFacts::default();
        fill_detail_usage(&store, &scope_reuse, &mut facts_reuse).await;
        assert_eq!(facts_reuse.prev_window_costs["5h"]["total_cost"], json!(15));
        assert_eq!(facts_reuse.prev_window_costs["5h"]["requests"], json!(1));
        let reuse_rec = facts_reuse
            .persisted_window_summaries
            .iter()
            .find(|r| r.credential_key == "openai:org-shared:member-b@example.com")
            .expect("persisted reused-slot summary");
        assert_eq!(reuse_rec.total_cost, 15.0);
        assert_eq!(reuse_rec.requests, 1);
        assert!(!reuse_rec.coverage_complete);

        // Case 3: Credential C loaded at 10:30Z (AFTER [05:00, 10:00) closed) MUST skip entirely.
        let loaded_c =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T10:30:00.000Z").unwrap() as i64;
        let scope_c = BillingScope {
            credential_key: Some("openai:org-shared:member-c@example.com".into()),
            credential_loaded_at_ms: Some(loaded_c),
            ..scope_reuse
        };
        let mut facts_c = DetailFacts::default();
        fill_detail_usage(&store, &scope_c, &mut facts_c).await;
        assert!(!facts_c.prev_window_costs.contains_key("5h"));
        assert!(facts_c.persisted_window_summaries.is_empty());

        drop(store);
        let _ = admin
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await;
    }

    fn mk_vm_mirror(id: &str, vm: Value) -> vm2_store::repos::vms::VmMirror {
        vm2_store::repos::vms::VmMirror {
            id: id.into(),
            name: None,
            status: Some("running".into()),
            schedulable: true,
            email: vm.get("email").and_then(Value::as_str).map(str::to_owned),
            account_uuid: vm
                .get("account_uuid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            org_uuid: vm
                .get("org_uuid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            access_token: None,
            refresh_token: None,
            session_key: None,
            oauth_expires_at: None,
            oauth_source: None,
            proxy_id: None,
            claude_code_version: None,
            timezone: None,
            locale: None,
            owner_user_id: vm
                .get("owner_user_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            origin: None,
            encrypted: false,
            file_mtime_ms: None,
            synced_at: None,
            created_at: vm
                .get("created_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
            updated_at: None,
            prompt_mask_override: None,
            vm: Some(vm),
        }
    }

    fn mk_lifecycle(
        slot_id: &str,
        provider: &str,
        credential_key: &str,
        ext_id: Option<&str>,
        email: Option<&str>,
        owner_user_id: Option<&str>,
    ) -> vm2_store::repos::credential_lifecycles::Lifecycle {
        vm2_store::repos::credential_lifecycles::Lifecycle {
            lifecycle_id: "lc-1".into(),
            credential_key: credential_key.into(),
            provider: provider.into(),
            auth_method: "oauth".into(),
            slot_id: slot_id.into(),
            slot_code: None,
            external_account_id: ext_id.map(str::to_owned),
            email: email.map(str::to_owned),
            status: "active".into(),
            loaded_at: "2026-12-19T00:00:00.000Z".into(),
            first_used_at: None,
            last_used_at: None,
            ended_at: None,
            end_reason: None,
            active_since: None,
            active_ms: 0,
            last_state: None,
            refresh_count: 0,
            refresh_fail_count: 0,
            last_refreshed_at: None,
            requests: 0,
            success_requests: 0,
            error_requests: 0,
            status_429_count: 0,
            status_401_count: 0,
            status_403_count: 0,
            status_5xx_count: 0,
            status_529_count: 0,
            attempt_errors: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            total_cost: 0.0,
            actual_cost: 0.0,
            duration_ms_sum: 0,
            ttft_ms_sum: 0,
            ttft_count: 0,
            created_at: "2026-12-19T00:00:00.000Z".into(),
            updated_at: "2026-12-19T00:00:00.000Z".into(),
            owner_user_id: owner_user_id.map(str::to_owned),
            load_source: None,
            end_detail: None,
            actor: None,
            last_reason: None,
            last_detail: None,
            usage_source: None,
        }
    }

    #[test]
    fn seal_target_guards_prevent_cross_credential_contamination_on_swaps_and_lagged_mirrors() {
        let now_ms =
            vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap() as i64;
        let hist = json!({
            "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.7 } }
        });

        // 1. Codex Team member swap: runtime still holds Alice while vm & lifecycle belong to Bob -> MUST reject.
        let rec_alice = vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
            vm_id: "vm-team".into(),
            chatgpt_account_id: Some("org-team-1".into()),
            email: Some("alice@team.com".into()),
            window_history: Some(hist.clone()),
            used_5h_pct: Some(85.0),
            reset_5h_at: Some("2026-12-20T15:00:00.000Z".into()),
            ..Default::default()
        };
        let vm_bob = mk_vm_mirror(
            "vm-team",
            json!({
                "id": "vm-team",
                "platform": "openai",
                "org_uuid": "org-team-1",
                "email": "bob@team.com",
                "codex": { "has_access": true, "chatgpt_account_id": "org-team-1", "email": "bob@team.com" }
            }),
        );
        let lc_bob = mk_lifecycle(
            "vm-team",
            "openai",
            "openai:org-team-1:bob@team.com",
            Some("org-team-1"),
            Some("bob@team.com"),
            None,
        );
        assert!(
            build_codex_seal_target(&rec_alice, Some(&vm_bob), Some(&lc_bob), None, now_ms)
                .is_none(),
            "stale Codex runtime row for Alice must never seal into Bob's credential_key"
        );

        // 2. Repurposed slot (Codex runtime leftover on a Claude slot) -> MUST reject.
        let vm_claude_repurposed = mk_vm_mirror(
            "vm-team",
            json!({
                "id": "vm-team",
                "platform": "anthropic",
                "claude": { "has_access": true, "account_uuid": "acct-cc" }
            }),
        );
        assert!(
            build_codex_seal_target(&rec_alice, Some(&vm_claude_repurposed), None, None, now_ms)
                .is_none(),
            "leftover codex_slot_runtime on Claude slot must be rejected"
        );

        // 3. Scoped Claude account (`claude:<uuid>:<org-old>`) with NULL `org_uuid` column while vm moved to `org-new` -> MUST reject.
        let acc_scoped_old = vm2_store::repos::accounts::AccountRecord {
            account_id: "claude:11111111-1111-4111-8111-222222222222:org-old".into(),
            vm_id: Some("vm-cc".into()),
            email: Some("alice@example.com".into()),
            org_uuid: None,
            name: None,
            platform: "claude".into(),
            kind: "oauth".into(),
            status: "active".into(),
            priority: 50,
            rate_multiplier: 1.0,
            schedulable: true,
            max_concurrency: None,
            concurrency_override: 0,
            max_rpm: 0,
            rpm_override: 0,
            requests: 0,
            tokens_in: 0,
            tokens_out: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            unified: Value::Null,
            last_blocked: Value::Null,
            last_cli_rate_limit: Value::Null,
            window_history: hist.clone(),
            created_at: None,
            updated_at: None,
        };
        let vm_cc_new_org = mk_vm_mirror(
            "vm-cc",
            json!({
                "id": "vm-cc",
                "platform": "anthropic",
                "account_uuid": "11111111-1111-4111-8111-222222222222",
                "org_uuid": "org-new",
                "claude": { "has_access": true, "account_uuid": "11111111-1111-4111-8111-222222222222", "org_uuid": "org-new" }
            }),
        );
        assert!(
            build_claude_seal_target(&acc_scoped_old, Some(&vm_cc_new_org), None, None, now_ms)
                .is_none(),
            "scoped uuid::org-old row must be rejected against org-new even when acc.org_uuid is None"
        );

        // 4. Lagged `vms` mirror: vm still shows old `acct-a`, while active `credential_lifecycles`
        //    already switched to `acct-b` -> MUST reject sealing stale `acc_a` under `acct-b`'s key!
        let acc_a = vm2_store::repos::accounts::AccountRecord {
            account_id: "acct-a".into(),
            vm_id: Some("vm-lag".into()),
            email: Some("a@example.com".into()),
            org_uuid: Some("org-1".into()),
            ..acc_scoped_old.clone()
        };
        let vm_lagged = mk_vm_mirror(
            "vm-lag",
            json!({
                "id": "vm-lag",
                "platform": "anthropic",
                "account_uuid": "acct-a",
                "org_uuid": "org-1",
                "claude": { "has_access": true, "account_uuid": "acct-a", "org_uuid": "org-1" }
            }),
        );
        let lc_new_b = mk_lifecycle(
            "vm-lag",
            "anthropic",
            "claude:acct-b",
            Some("acct-b"),
            Some("b@example.com"),
            None,
        );
        assert!(
            build_claude_seal_target(&acc_a, Some(&vm_lagged), Some(&lc_new_b), None, now_ms)
                .is_none(),
            "stale accounts row must never be sealed under newly swapped credential_key when vms mirror lags"
        );

        // 5. Foreign lifecycle (owned by previous tenant) is ignored and owner_changed before vm.created_at is ignored.
        let vm_tenant_2 = mk_vm_mirror(
            "vm-lag",
            json!({
                "id": "vm-lag",
                "platform": "anthropic",
                "account_uuid": "acct-a",
                "org_uuid": "org-1",
                "owner_user_id": "tenant-2",
                "created_at": "2026-12-15T00:00:00.000Z",
                "claude": { "has_access": true, "account_uuid": "acct-a", "org_uuid": "org-1" }
            }),
        );
        let lc_foreign = mk_lifecycle(
            "vm-lag",
            "anthropic",
            "claude:foreign-key",
            Some("acct-a"),
            Some("a@example.com"),
            Some("tenant-1"),
        );
        let target = build_claude_seal_target(
            &acc_a,
            Some(&vm_tenant_2),
            Some(&lc_foreign),
            effective_owner_since_ms(Some("2026-12-10T00:00:00.000Z"), Some(&vm_tenant_2)),
            now_ms,
        )
        .expect("valid target with foreign lifecycle ignored");
        assert_eq!(target.credential_key, "anthropic:acct-a");
        assert_eq!(target.lifecycle_id, None);
        assert_eq!(target.owner_user_id.as_deref(), Some("tenant-2"));
        assert_eq!(target.owner_since_ms, None);
    }

    #[test]
    fn persisted_summary_dominates_skips_redundant_writes_and_allows_upgrades() {
        let base = build_summary_record(
            "vm-01",
            "anthropic:acct-1",
            "anthropic",
            None,
            None,
            "5h",
            "2026-12-20T05:00:00.000Z",
            "2026-12-20T10:00:00.000Z",
            vm2_store::repos::credential_window_summaries::WINDOW_STATUS_OPEN,
            0.5,
            &json!({ "requests": 10, "total_cost": 10.0, "input_tokens": 1000 }),
            0,
            false,
            None,
            "2026-12-20T08:00:00.000Z",
        );
        // Identical or smaller open row is dominated.
        assert!(persisted_summary_dominates(
            std::slice::from_ref(&base),
            &base
        ));

        // Status promotion open -> closed MUST write.
        let mut closed = base.clone();
        closed.status = vm2_store::repos::credential_window_summaries::WINDOW_STATUS_CLOSED.into();
        assert!(!persisted_summary_dominates(
            std::slice::from_ref(&base),
            &closed
        ));

        // Coverage upgrade false -> true MUST write.
        let mut cov_up = base.clone();
        cov_up.coverage_complete = true;
        assert!(!persisted_summary_dominates(
            std::slice::from_ref(&base),
            &cov_up
        ));

        // Cost growth MUST write.
        let mut grown = base.clone();
        grown.total_cost = 12.0;
        assert!(!persisted_summary_dominates(
            std::slice::from_ref(&base),
            &grown
        ));
    }
}
