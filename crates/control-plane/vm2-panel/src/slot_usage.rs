use crate::usage_stats;
use serde_json::{Map, Value, json};
use vm2_store::Store;
use vm2_store::jscompat_local::{iso_from_ms, number_value, to_js_string, to_number, truthy};

mod rollup;
mod targets;

use rollup::cost_between_with_rollups;
use targets::{build_claude_seal_target, build_codex_seal_target, effective_owner_since_ms};

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
fn iso_of(v: &Value) -> Option<String> {
    let ms = match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => vm2_core::jscompat_local::time::date_parse(s).unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    };
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    Some(iso_from_ms(ms.trunc() as i64))
}

#[derive(Debug)]
pub struct ReadFailed(pub String);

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

fn n0(r: &Value, k: &str) -> Value {
    number_value(match r.get(k) {
        Some(v) if truthy(v) => to_number(v),
        _ => 0.0,
    })
}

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
    // Sequential so a slot drawer holds at most one `heavy` pool conn and never starves `/api/panel/vms`.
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
    let hit = crate::p10::dashboard::cache_hit_stats(&Value::Object(out.clone()));
    for (k, v) in hit {
        out.insert(k, v);
    }
    Ok(Value::Object(out))
}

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

pub fn id_text(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy(x)).map(to_js_string)
}

/// Caches `true` permanently and `false` for `FIRST_REQUEST_MISS_TTL` to avoid repeated full `usage_logs` scans.
pub struct LiveOnboardingFacts {
    pub proxies: std::sync::Arc<crate::handlers::proxies::ProxyService>,
    pub slots: std::sync::Arc<dyn crate::services::SlotDirectory>,
    pub store: Store,
    pub first_request: FirstRequestCache,
}

pub const FIRST_REQUEST_MISS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
pub struct FirstRequestCache(
    parking_lot::Mutex<std::collections::HashMap<String, (std::time::Instant, bool)>>,
);

impl FirstRequestCache {
    pub fn get(&self, owner: &str) -> Option<bool> {
        self.get_at(owner, std::time::Instant::now())
    }
    fn get_at(&self, owner: &str, now: std::time::Instant) -> Option<bool> {
        let g = self.0.lock();
        let (at, hit) = g.get(owner)?;
        (*hit || now.saturating_duration_since(*at) < FIRST_REQUEST_MISS_TTL).then_some(*hit)
    }
    pub fn put(&self, owner: &str, hit: bool) {
        let mut g = self.0.lock();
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
            let raw = vm2_store::jscompat_local::js_trim(raw);
            if !raw.is_empty() {
                hit = repo.get_by_raw_id(raw).await.ok().flatten();
            }
        }
    }
    hit.and_then(|i| serde_json::to_value(i).ok())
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
        // On a reused slot, never read logs or rollups predating the active lifecycle's `loaded_at`.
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

const WINDOW_5H_MS_I64: i64 = 5 * 3_600_000;
const WINDOW_7D_MS_I64: i64 = 7 * 86_400_000;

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
mod tests;
