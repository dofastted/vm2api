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

/// The drawer's usage-log reads (`buildAccountBilling`, panel-api.mjs:1833-1846 + :3768) written
/// into `facts`, in Node's order and with Node's early exit:
///
/// 1. `costByModel({ vmId, accountId })` (`catch` → `[]`);
/// 2. `if (!cost && !byModel.length) return null` — the drawer's billing is `null`, nothing else
///    is read (a slot without usage costs one statement, not 4–6);
/// 3. `vmUsageStats({ vmId, days: 30 })` when `vmId` (`catch` → `null`) and `costBetween` for each
///    closed 5h / 7d window (`catch` → `null`).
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
    let by_model = cost_by_model(store, vm.as_deref(), acc.as_deref(), owner_since)
        .await
        .unwrap_or_default();
    if !scope.reads_beyond_by_model(&by_model) {
        facts.cost_by_model = by_model;
        return;
    }
    facts.cost_by_model = by_model;
    facts.usage_stats = match vm.as_deref() {
        Some(v) => vm_usage_stats(store, Some(v), &json!(30), scope.now as i64, owner_since)
            .await
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    for (key, start, until) in &scope.closed_windows {
        let row = cost_between(
            store,
            Some(start),
            Some(&json!(until)),
            vm.as_deref(),
            acc.as_deref(),
            owner_since,
        )
        .await
        .unwrap_or(Value::Null);
        facts.prev_window_costs.insert((*key).to_owned(), row);
    }
}
