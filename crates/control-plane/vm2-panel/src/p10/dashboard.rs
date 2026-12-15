//! `GET /api/panel/dashboard` and `GET /api/panel/usage` (P4 leftovers).
//!
//! Ports panel-routes.mjs:5206-5235 / :10811-10825 (SWR `panel` + `sendCachedJson`),
//! panel-api.mjs:957-1124 (`buildDashboard` composition), :2130-2268 (`buildUsage` /
//! `buildUsageAsync`), :856 (`liveAccounts`), :3493-3554 (`billingRowScore`, `isLeftoverBillingRow`,
//! `indexBillingAccounts`, `lookupBilling`), :3556-3577 (`attachBillingMeta`), :3579-3614
//! (`accountWindowsForBilling`, `billingWindowOf`), :3635-3765 (`applyLifetimeUsage`,
//! `stampVmBilling`, `tokenTotal`, `applyCostFields`, `windowEstimates`),
//! admin/window-estimate.mjs (`usedRatioOf`, `estimateWindow`), admin/cache-metrics.mjs
//! (`cacheHitStats`), oauth/credential-mode.mjs:111 (`credentialModeOfVm`).
//!
//! Ports (DIFFERENCES P10-12): the per-slot view of the dashboard (`enrichVm`, P6's slot list
//! item), the usage-log billing aggregate (`billingStatsAsync`, data layer / D4), the account quota
//! projection (`quotaFromAccount`, `accountQuota.nearLimit`), totals / window stats (P4) and the
//! process facts (host, gateway counters, proxy pool summary).

use super::{P10Deps, deps};
use crate::handlers::RequestMeta;
use crate::response::ok;
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::send_cached_json;
use async_trait::async_trait;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_store::jscompat_local::{math_round, number_value, to_js_string, to_number, truthy};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/dashboard", get(dashboard)),
        (Method::Get, "/api/panel/usage", get(usage)),
    ]
}

/// The usage-log side of the dashboard / usage views.
#[async_trait]
pub trait UsageTotals: Send + Sync {
    /// `requestLog.billingStatsAsync({ accountWindows, bypass })` (usage-logs-repo.mjs:2088);
    /// `None` = no request log (Node `null`).
    async fn billing_stats(&self, account_windows: &[Value], bypass: bool) -> Option<Value>;
    /// `readDashboardTotalsAsync(requestLog, { bypass })` (`null` on failure).
    async fn totals(&self, _bypass: bool) -> Value {
        Value::Null
    }
    /// `readWindowStatsAsync(requestLog, { since, bypass })` (`null` on failure).
    async fn window_stats(&self, _since_iso: &str, _bypass: bool) -> Value {
        Value::Null
    }
    /// `requestLog.mutedErrorClasses` (`None` = not an array: the key is omitted).
    fn muted_error_classes(&self) -> Option<Vec<String>> {
        None
    }
}

/// No request log.
pub struct NoUsageTotals;

#[async_trait]
impl UsageTotals for NoUsageTotals {
    async fn billing_stats(&self, _w: &[Value], _b: bool) -> Option<Value> {
        None
    }
}

/// Production adapter for totals / window stats / muted classes over P4's store functions; the
/// billing aggregate is still the data layer's (`billing`).
pub struct P4Totals {
    pub usage: Arc<crate::usage::UsageDeps>,
    pub billing: Option<Arc<dyn UsageTotals>>,
}

#[async_trait]
impl UsageTotals for P4Totals {
    async fn billing_stats(&self, w: &[Value], bypass: bool) -> Option<Value> {
        match &self.billing {
            Some(b) => b.billing_stats(w, bypass).await,
            None => None,
        }
    }
    async fn totals(&self, _bypass: bool) -> Value {
        crate::handlers::request_logs::totals(&self.usage)
            .await
            .unwrap_or(Value::Null)
    }
    async fn window_stats(&self, since_iso: &str, _bypass: bool) -> Value {
        crate::handlers::request_logs::window_stats(&self.usage, Some(since_iso), None, None)
            .await
            .unwrap_or(Value::Null)
    }
    fn muted_error_classes(&self) -> Option<Vec<String>> {
        Some(self.usage.muted())
    }
}

/// Process / slot facts of the dashboard.
#[async_trait]
pub trait DashboardFacts: Send + Sync {
    /// `enrichVm(v, accountQuota, active, { role: 'admin', ... })` for every listed slot (P6's
    /// slot list item; must include `fable_inflight` and the quota fields `applyCostFields` reads).
    /// The default returns the listed summaries unchanged.
    async fn vm_views(
        &self,
        listed: Vec<Value>,
        _active: Option<&str>,
        _bypass: bool,
    ) -> Vec<Value> {
        listed
    }
    /// `hostStats()`.
    fn host_stats(&self) -> Value {
        json!({})
    }
    /// The gateway `stats` counters object.
    fn gateway_stats(&self) -> Value {
        json!({})
    }
    /// `proxyPool.snapshot()` (`None` = no proxy pool).
    fn proxy_snapshot(&self) -> Option<Value> {
        None
    }
}

/// Defaults only.
pub struct NoDashboardFacts;

impl DashboardFacts for NoDashboardFacts {}

// ------------------------------------------------------------------------- JS helpers

fn n(x: f64) -> Value {
    number_value(x)
}

/// `Number(x || 0)` / `Number(x) || 0`.
fn num0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => {
            let r = to_number(x);
            if r.is_nan() { 0.0 } else { r }
        }
        _ => 0.0,
    }
}

/// `x || 0` keeping the original value when truthy.
fn or0(v: Option<&Value>) -> Value {
    v.filter(|x| truthy(x)).cloned().unwrap_or(json!(0))
}

/// `x ?? fallback`.
fn nn(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

fn put_opt(o: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v {
        o.insert(k.into(), v.clone());
    }
}

fn js_round(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    math_round(v * f) / f
}

fn date_parse(v: Option<&Value>) -> f64 {
    v.filter(|x| truthy(x))
        .and_then(|x| vm2_core::jscompat_local::time::date_parse(&to_js_string(x)))
        .unwrap_or(f64::NAN)
}

/// `cacheHitStats({ input_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens })`.
pub fn cache_hit_stats(src: &Value) -> Map<String, Value> {
    let input = num0(src.get("input_tokens"));
    let read = num0(src.get("cache_read_tokens"));
    let write = num0(src.get("cache_creation_tokens"));
    let prompt = match src.get("prompt_tokens") {
        None | Some(Value::Null) => input + read + write,
        p => num0(p),
    };
    let mut m = Map::new();
    m.insert("input_tokens".into(), n(input));
    m.insert("cache_read_tokens".into(), n(read));
    m.insert("cache_creation_tokens".into(), n(write));
    m.insert("prompt_tokens".into(), n(prompt));
    m.insert(
        "cache_hit_rate".into(),
        if prompt > 0.0 {
            n((read / prompt).min(1.0))
        } else {
            Value::Null
        },
    );
    m
}

/// `usedRatioOf(value)`.
fn used_ratio_of(v: Option<&Value>) -> Option<f64> {
    vm2_sched_helpers::dataplane::to_percent_used(v).map(|p| p / 100.0)
}

/// `estimateWindow({ spentUsd, tokens, usedRatio, reset, windowStart, coveredSince, unpricedRequests, now })`.
#[allow(clippy::too_many_arguments)]
pub fn estimate_window(
    spent: Option<&Value>,
    tokens: Option<&Value>,
    used_ratio: Option<f64>,
    reset: Option<&Value>,
    window_start: Option<&Value>,
    covered_since: Option<&Value>,
    unpriced: Option<&Value>,
    now: i64,
) -> Value {
    let spent = num0(spent);
    let mut base = Map::new();
    base.insert("spent_usd".into(), n(js_round(spent, 6)));
    base.insert("total_usd".into(), Value::Null);
    base.insert("remaining_usd".into(), Value::Null);
    base.insert("total_tokens".into(), Value::Null);
    base.insert("used_ratio".into(), Value::Null);
    let with = |status: &str, base: Map<String, Value>| {
        let mut o = Map::new();
        o.insert("status".into(), json!(status));
        o.extend(base);
        Value::Object(o)
    };
    let Some(ratio) = used_ratio.filter(|r| r.is_finite()) else {
        return with("no_data", base);
    };
    let ratio = ratio.clamp(0.0, 1.0);
    base.insert("used_ratio".into(), n(js_round(ratio, 4)));
    let reset_ms = vm2_sched_helpers::dataplane::parse_reset_ms(reset);
    if !reset_ms.is_finite() || reset_ms <= now as f64 {
        return with("no_reset", base);
    }
    let start = date_parse(window_start);
    let covered = date_parse(covered_since);
    if !start.is_finite() || !covered.is_finite() || covered > start {
        return with("log_gap", base);
    }
    if ratio < 0.05 {
        return with("low_usage", base);
    }
    if unpriced.map_or(0.0, to_number) > 0.0 {
        return with("unpriced", base);
    }
    if spent <= 0.0 {
        return with("log_gap", base);
    }
    let total = spent / ratio;
    base.insert("total_usd".into(), n(js_round(total, 6)));
    base.insert(
        "remaining_usd".into(),
        n(js_round((total - spent).max(0.0), 6)),
    );
    base.insert("total_tokens".into(), n(math_round(num0(tokens) / ratio)));
    with("ok", base)
}

/// `windowEstimates(quota, cost, coveredSince, codex)`.
pub fn window_estimates(
    quota: &Value,
    cost: Option<&Value>,
    covered: Option<&Value>,
    codex: bool,
    now: i64,
) -> Map<String, Value> {
    let c = |k: &str| cost.and_then(|c| c.get(k));
    let q = |k: &str| quota.get(k);
    let fable = c("window_fable").filter(|f| truthy(f));
    let f = |k: &str| fable.and_then(|x| x.get(k));
    let has_fable =
        !codex && (nn(q("utilization_7d_oi")).is_some() || q("reset_7d_oi").is_some_and(truthy));
    let mut m = Map::new();
    m.insert("window_fable_cost".into(), n(num0(f("cost"))));
    m.insert(
        "estimate_5h".into(),
        estimate_window(
            c("window_5h_cost"),
            c("window_5h_tokens"),
            used_ratio_of(q("utilization_5h")),
            q("reset_5h"),
            c("window_5h_start"),
            covered,
            c("window_5h_unpriced"),
            now,
        ),
    );
    m.insert(
        "estimate_7d".into(),
        estimate_window(
            c("window_7d_cost"),
            c("window_7d_tokens"),
            used_ratio_of(q("utilization_7d")),
            q("reset_7d"),
            c("window_7d_start"),
            covered,
            c("window_7d_unpriced"),
            now,
        ),
    );
    m.insert(
        "estimate_fable".into(),
        if has_fable {
            estimate_window(
                f("cost"),
                f("tokens"),
                used_ratio_of(q("utilization_7d_oi")),
                q("reset_7d_oi"),
                f("start"),
                covered,
                f("unpriced"),
                now,
            )
        } else {
            Value::Null
        },
    );
    m
}

/// `tokenTotal(row)`.
fn token_total(row: Option<&Value>) -> f64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .map(|k| num0(row.and_then(|r| r.get(*k))))
    .sum()
}

fn billing_row_score(row: &Value) -> f64 {
    num0(row.get("today_requests"))
        + num0(row.pointer("/today/requests"))
        + num0(row.get("today_cache_read_tokens"))
        + num0(row.pointer("/today/cache_read_tokens"))
        + num0(row.get("requests"))
}

fn is_leftover_billing_row(row: &Value) -> bool {
    let s = |k: &str| {
        row.get(k)
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default()
    };
    let (id, vm) = (s("account_id"), s("vm_id"));
    let vm_n = id.len() > 3
        && id[..3].eq_ignore_ascii_case("vm-")
        && id[3..].bytes().all(|b| b.is_ascii_digit());
    !vm.is_empty() && (id == vm || vm_n) && billing_row_score(row) == 0.0
}

/// `indexBillingAccounts(billing)`.
pub fn index_billing(billing: Option<&Value>) -> std::collections::HashMap<String, Value> {
    let mut map: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut set = |key: String, row: &Value| match map.get(&key) {
        None => {
            map.insert(key, row.clone());
        }
        Some(prev) => {
            if is_leftover_billing_row(row) && !is_leftover_billing_row(prev) {
                return;
            }
            if (is_leftover_billing_row(prev) && !is_leftover_billing_row(row))
                || billing_row_score(row) >= billing_row_score(prev)
            {
                map.insert(key, row.clone());
            }
        }
    };
    for row in billing
        .and_then(|b| b.get("accounts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(a) = row.get("account_id").filter(|v| truthy(v)) {
            set(format!("id:{}", to_js_string(a)), row);
        }
        if let Some(v) = row.get("vm_id").filter(|v| truthy(v)) {
            set(format!("vm:{}", to_js_string(v)), row);
        }
    }
    map
}

/// `lookupBilling(index, accOrVm)`.
pub fn lookup_billing<'a>(
    index: &'a std::collections::HashMap<String, Value>,
    x: &Value,
) -> Option<&'a Value> {
    let s = |k: &str| x.get(k).filter(|v| truthy(v)).map(to_js_string);
    let keys: Vec<String> = [
        s("account_id").map(|v| format!("id:{v}")),
        s("account_uuid").map(|v| format!("id:{v}")),
        s("vm_id").map(|v| format!("vm:{v}")),
        s("id").map(|v| format!("vm:{v}")),
        s("id").map(|v| format!("id:{v}")),
        s("account_id").map(|v| format!("vm:{v}")),
        s("account_uuid").map(|v| format!("vm:{v}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut leftover = None;
    for k in keys {
        let Some(row) = index.get(&k) else { continue };
        if is_leftover_billing_row(row) {
            leftover = leftover.or(Some(row));
            continue;
        }
        return Some(row);
    }
    leftover
}

/// `attachBillingMeta(billing, accounts)`.
pub fn attach_billing_meta(billing: Option<&Value>, accounts: &[Value]) -> Value {
    let Some(b) = billing.filter(|b| truthy(b)) else {
        return Value::Null;
    };
    let labeled: Vec<Value> = b
        .get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let acc = accounts.iter().find(|a| {
                if row.get("account_id").is_some_and(truthy) {
                    a.get("account_id") == row.get("account_id")
                } else {
                    a.get("vm_id") == row.get("vm_id")
                }
            });
            let mut o = row.as_object().cloned().unwrap_or_default();
            let email = acc
                .and_then(|a| a.get("email"))
                .filter(|v| truthy(v))
                .or_else(|| row.get("email").filter(|v| truthy(v)))
                .cloned()
                .unwrap_or(Value::Null);
            o.insert("email".into(), email);
            Value::Object(o)
        })
        .collect();
    let g = |k: &str| b.get(k);
    let mut o = Map::new();
    o.insert(
        "source".into(),
        g("source")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("anthropic-official")),
    );
    o.insert(
        "currency".into(),
        g("currency")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("USD")),
    );
    put_opt(&mut o, "today_start", g("today_start"));
    put_opt(&mut o, "window_5h_start", g("window_5h_start"));
    o.insert(
        "log_coverage_start".into(),
        nn(g("log_coverage_start")).cloned().unwrap_or(Value::Null),
    );
    put_opt(&mut o, "today", g("today"));
    put_opt(&mut o, "window_5h", g("window_5h"));
    put_opt(&mut o, "total", g("total"));
    o.insert("accounts".into(), Value::Array(labeled));
    Value::Object(o)
}

/// `liveAccounts(accounts, vms)`.
fn live_accounts(accounts: &[Value], vms: &[Value]) -> Vec<Value> {
    let ids: std::collections::HashSet<String> = vms
        .iter()
        .filter_map(|v| v.get("id").map(to_js_string))
        .collect();
    accounts
        .iter()
        .filter(|a| match a.get("vm_id").filter(|v| truthy(v)) {
            None => true,
            Some(v) => ids.contains(&to_js_string(v)),
        })
        .cloned()
        .collect()
}

fn is_codex_vm(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm))
}

/// `accountWindowsForBilling(accountQuota, vms, snap)` (+ `billingWindowOf`).
fn account_windows(d: &P10Deps, snap: &Value, listed: &[Value]) -> Vec<Value> {
    let accounts = snap
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let by_vm = |id: Option<&Value>| listed.iter().find(|v| id.is_some() && v.get("id") == id);
    let window = |aid: Option<Value>, vmid: Option<Value>, vm: &Value, q: &Value| {
        let codex = is_codex_vm(vm);
        let cq = if codex {
            vm.pointer("/codex_usage/quota")
                .cloned()
                .unwrap_or(json!({}))
        } else {
            json!({})
        };
        let src = if codex { &cq } else { q };
        let pick = |k: &str, oi: bool| -> Value {
            if oi && codex {
                return Value::Null;
            }
            src.get(k)
                .filter(|v| truthy(v))
                .or_else(|| vm.get(k).filter(|v| truthy(v)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        // `undefined` ids (an account row without `vm_id`) are omitted, like JSON.stringify.
        let mut o = Map::new();
        if let Some(a) = aid {
            o.insert("account_id".into(), a);
        }
        if let Some(v) = vmid {
            o.insert("vm_id".into(), v);
        }
        o.insert("reset_5h".into(), pick("reset_5h", false));
        o.insert("reset_7d".into(), pick("reset_7d", false));
        o.insert("reset_7d_oi".into(), pick("reset_7d_oi", true));
        Value::Object(o)
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let key_of = |a: Option<&Value>, b: Option<&Value>| {
        let s = |v: Option<&Value>| {
            v.filter(|x| truthy(x))
                .map(to_js_string)
                .unwrap_or_default()
        };
        format!("{}\0{}", s(a), s(b))
    };
    for acc in &accounts {
        let vm = match by_vm(acc.get("vm_id")) {
            Some(v) => v.clone(),
            None => match acc.get("vm_id").filter(|v| truthy(v)) {
                Some(id) => json!({ "id": id }),
                None => json!({}),
            },
        };
        let q = d.accounts.quota_view(acc, false);
        seen.insert(key_of(acc.get("account_id"), acc.get("vm_id")));
        out.push(window(
            acc.get("account_id").cloned(),
            acc.get("vm_id").cloned(),
            &vm,
            &q,
        ));
    }
    for vm in listed {
        let k1 = key_of(
            vm.get("account_uuid")
                .filter(|v| truthy(v))
                .or(vm.get("id")),
            vm.get("id"),
        );
        let k2 = key_of(vm.get("account_uuid"), vm.get("id"));
        if seen.contains(&k1) || seen.contains(&k2) {
            continue;
        }
        let acc = super::pools::find_account_in(snap, vm);
        let q = acc.map_or(json!({}), |a| d.accounts.quota_view(a, false));
        let aid = acc
            .and_then(|a| a.get("account_id"))
            .filter(|v| truthy(v))
            .or_else(|| vm.get("account_uuid").filter(|v| truthy(v)))
            .or_else(|| vm.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        out.push(window(Some(aid), vm.get("id").cloned(), vm, &q));
    }
    out
}

/// `buildUsage({ accountQuota, cfg, requestLog, billing, snap, listed })` → `ok(...)`.
pub async fn build_usage(d: &P10Deps, bypass: bool, now: i64) -> Value {
    let snap = d.accounts.snapshot().await;
    let listed = d.slots.list().await;
    let windows = account_windows(d, &snap, &listed);
    let billing = d.usage_totals.billing_stats(&windows, bypass).await;
    let index = index_billing(billing.as_ref());
    let covered = billing.as_ref().and_then(|b| b.get("log_coverage_start"));
    let snap_accounts = snap
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut accounts = Vec::new();
    for a in live_accounts(&snap_accounts, &listed) {
        let cost = lookup_billing(&index, &a);
        let c = |k: &str| cost.and_then(|c| c.get(k));
        let vm = match a.get("vm_id").filter(|v| truthy(v)) {
            Some(id) => d.slots.record(&to_js_string(id)).await,
            None => None,
        };
        let quota = d.accounts.quota_view(&a, true);
        let vmv = |p: &str| vm.as_ref().and_then(|v| v.pointer(p)).filter(|v| truthy(v));
        let mut o = Map::new();
        put_opt(&mut o, "account_id", a.get("account_id"));
        put_opt(&mut o, "vm_id", a.get("vm_id"));
        o.insert(
            "email".into(),
            a.get("email")
                .filter(|v| truthy(v))
                .or_else(|| vmv("/email"))
                .or_else(|| vmv("/codex/email"))
                .or_else(|| vmv("/claude/email"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        let cred = vm
            .as_ref()
            .filter(|v| vm2_oauth::monitor::has_credential_presence(v.get("claude")));
        o.insert(
            "credential_mode".into(),
            match cred {
                Some(v) => {
                    let raw = ["/credential_mode", "/claude/mode", "/claude_mode"]
                        .iter()
                        .find_map(|p| v.pointer(p).filter(|x| truthy(x)))
                        .map(to_js_string)
                        .unwrap_or_default();
                    json!(vm2_slot::credentials::normalize_credential_mode(&raw))
                }
                None => Value::Null,
            },
        );
        if let Some(q) = quota.as_object() {
            for (k, v) in q {
                o.insert(k.clone(), v.clone());
            }
        }
        put_opt(&mut o, "inflight", a.get("inflight"));
        put_opt(&mut o, "max_concurrency", a.get("max_concurrency"));
        o.insert("rpm".into(), or0(a.get("rpm")));
        o.insert(
            "max_rpm".into(),
            nn(a.get("max_rpm")).cloned().unwrap_or(json!(0)),
        );
        put_opt(&mut o, "requests", a.get("requests"));
        put_opt(&mut o, "tokens_in", a.get("tokens_in"));
        put_opt(&mut o, "tokens_out", a.get("tokens_out"));
        o.insert("cache_read_tokens".into(), or0(a.get("cache_read_tokens")));
        o.insert(
            "cache_creation_tokens".into(),
            or0(a.get("cache_creation_tokens")),
        );
        o.insert("today_cost".into(), or0(c("today_cost")));
        o.insert("total_cost".into(), or0(c("total_cost")));
        o.insert("total_tokens".into(), n(token_total(cost)));
        for k in [
            "window_5h_cost",
            "window_5h_requests",
            "window_5h_tokens",
            "window_7d_cost",
            "window_7d_requests",
            "window_7d_success",
            "window_7d_errors",
            "window_7d_tokens",
            "input_cost",
            "output_cost",
        ] {
            o.insert(k.into(), or0(c(k)));
        }
        o.insert(
            "cache_cost".into(),
            n(num0(c("cache_read_cost")) + num0(c("cache_creation_cost"))),
        );
        for k in ["today", "window_5h", "window_7d"] {
            o.insert(
                k.into(),
                c(k).filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
            );
        }
        let pick = |a: &str, b: &str| -> Value {
            c(a).filter(|v| truthy(v))
                .or_else(|| cost.and_then(|x| x.pointer(b)).filter(|v| truthy(v)))
                .cloned()
                .unwrap_or(json!(0))
        };
        let hit = cache_hit_stats(&json!({
            "input_tokens": pick("today_input_tokens", "/today/input_tokens"),
            "cache_read_tokens": pick("today_cache_read_tokens", "/today/cache_read_tokens"),
            "cache_creation_tokens": pick("today_cache_creation_tokens", "/today/cache_creation_tokens"),
        }));
        o.insert("cache_hit_rate".into(), hit["cache_hit_rate"].clone());
        let codex_vm = vm.as_ref().filter(|v| is_codex_vm(v)).map(|v| {
            listed
                .iter()
                .find(|l| l.get("id") == v.get("id"))
                .cloned()
                .unwrap_or_else(|| v.clone())
        });
        let est_quota = match &codex_vm {
            Some(cv) => {
                let mut m = quota.as_object().cloned().unwrap_or_default();
                if let Some(Value::Object(cq)) = cv.pointer("/codex_usage/quota") {
                    for (k, v) in cq {
                        m.insert(k.clone(), v.clone());
                    }
                }
                Value::Object(m)
            }
            None => quota.clone(),
        };
        o.extend(window_estimates(
            &est_quota,
            cost,
            covered,
            codex_vm.is_some(),
            now,
        ));
        o.insert("near_limit".into(), json!(d.accounts.near_limit(&a, &snap)));
        accounts.push(Value::Object(o));
    }
    let sum = |k: &str| n(accounts.iter().map(|a| num0(a.get(k))).sum());
    let peak = |k: &str| {
        let mut m = 0.0_f64;
        for a in &accounts {
            let x = match a.get(k) {
                None => f64::NAN,
                Some(v) => to_number(v),
            };
            if x.is_nan() || m.is_nan() {
                m = f64::NAN;
            } else if x > m {
                m = x;
            }
        }
        n(m)
    };
    let mut totals = Map::new();
    for k in [
        "requests",
        "tokens_in",
        "tokens_out",
        "cache_read_tokens",
        "cache_creation_tokens",
    ] {
        totals.insert(k.into(), sum(k));
    }
    let hit_src = billing
        .as_ref()
        .and_then(|b| b.get("total"))
        .filter(|t| truthy(t))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "input_tokens": sum("tokens_in"),
                "cache_read_tokens": sum("cache_read_tokens"),
                "cache_creation_tokens": sum("cache_creation_tokens"),
            })
        });
    totals.extend(cache_hit_stats(&hit_src));
    let bt = |p: &str| or0(billing.as_ref().and_then(|b| b.pointer(p)));
    totals.insert("today_cost".into(), bt("/today/total_cost"));
    totals.insert("total_cost".into(), bt("/total/total_cost"));
    totals.insert("peak_5h".into(), peak("utilization_5h"));
    totals.insert("peak_7d".into(), peak("utilization_7d"));
    totals.insert(
        "near_limit".into(),
        json!(
            accounts
                .iter()
                .filter(|a| a.get("near_limit").is_some_and(truthy))
                .count()
        ),
    );
    let mut out = Map::new();
    put_opt(&mut out, "safety_ratio", snap.get("safety_ratio"));
    out.insert(
        "billing".into(),
        attach_billing_meta(billing.as_ref(), &snap_accounts),
    );
    out.insert("accounts".into(), Value::Array(accounts));
    out.insert("totals".into(), Value::Object(totals));
    ok(Value::Object(out))
}

/// `applyCostFields(target, cost, { coveredSince })`.
fn apply_cost_fields(
    t: &mut Map<String, Value>,
    cost: Option<&Value>,
    covered: Option<&Value>,
    now: i64,
) {
    let c = |k: &str| cost.and_then(|c| c.get(k));
    let today = c("today").filter(|v| v.is_object());
    let tv = |k: &str| today.and_then(|t| t.get(k));
    let tok = |a: &str, b: &str| match nn(c(a)) {
        Some(v) => to_number(v),
        None => num0(tv(b)),
    };
    let input = tok("today_input_tokens", "input_tokens");
    let read = tok("today_cache_read_tokens", "cache_read_tokens");
    let write = tok("today_cache_creation_tokens", "cache_creation_tokens");
    let out = tok("today_output_tokens", "output_tokens");
    t.insert(
        "today_cost".into(),
        nn(c("today_cost"))
            .or_else(|| nn(tv("total_cost")))
            .cloned()
            .unwrap_or(json!(0)),
    );
    t.insert("total_cost".into(), or0(c("total_cost")));
    t.insert("total_tokens".into(), n(token_total(cost)));
    t.insert(
        "today_requests".into(),
        nn(c("today_requests"))
            .or_else(|| nn(tv("requests")))
            .cloned()
            .unwrap_or(json!(0)),
    );
    t.insert("today_tokens".into(), n(input + out + read + write));
    t.insert("today_input_tokens".into(), n(input));
    t.insert("today_cache_read_tokens".into(), n(read));
    t.insert("today_cache_creation_tokens".into(), n(write));
    let hit = cache_hit_stats(
        &json!({ "input_tokens": n(input), "cache_read_tokens": n(read), "cache_creation_tokens": n(write) }),
    );
    t.insert("cache_hit_rate".into(), hit["cache_hit_rate"].clone());
    for k in [
        "window_5h_cost",
        "window_5h_requests",
        "window_5h_tokens",
        "window_7d_cost",
        "window_7d_requests",
        "window_7d_success",
        "window_7d_errors",
        "window_7d_tokens",
    ] {
        t.insert(k.into(), or0(c(k)));
    }
    t.insert(
        "health_24h".into(),
        c("health_24h")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or(Value::Null),
    );
    let snapshot = Value::Object(t.clone());
    let codex = is_codex_vm(&snapshot);
    t.extend(window_estimates(&snapshot, cost, covered, codex, now));
}

/// `applyLifetimeUsage(vm, index)` (Claude slots; Codex keys do not exist in the rewrite).
fn apply_lifetime_usage(
    t: &mut Map<String, Value>,
    index: &std::collections::HashMap<String, Value>,
) {
    let key = if t.get("has_token").is_some_and(truthy) {
        t.get("account_uuid")
            .filter(|v| truthy(v))
            .map(to_js_string)
    } else {
        None
    };
    let row = key.and_then(|k| index.get(&k));
    let r = |k: &str| num0(row.and_then(|r| r.get(k)));
    let archive_has_usage = row.is_some() && (r("total_cost") > 0.0 || r("total_tokens") > 0.0);
    if let Some(lc) = t.get("credential_lifecycle").filter(|v| truthy(v)).cloned() {
        if !archive_has_usage {
            t.insert(
                "lifetime_usage".into(),
                json!({ "cost": n(num0(lc.get("total_cost"))), "tokens": n(num0(lc.get("total_tokens"))), "requests": n(num0(lc.get("requests"))) }),
            );
            return;
        }
    }
    t.insert(
        "lifetime_usage".into(),
        json!({ "cost": n(r("total_cost")), "tokens": n(r("total_tokens")) }),
    );
}

/// `stampVmBilling(vms, billing, accounts)`.
fn stamp_vm_billing(
    vms: &mut [Value],
    billing: Option<&Value>,
    accounts: &[Value],
    now: i64,
) -> Value {
    let Some(b) = billing.filter(|b| truthy(b)) else {
        return Value::Null;
    };
    let index = index_billing(Some(b));
    let lifetime: Option<std::collections::HashMap<String, Value>> = b
        .get("lifetime_accounts")
        .filter(|v| truthy(v))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    (
                        r.get("account_id").map(to_js_string).unwrap_or_default(),
                        r.clone(),
                    )
                })
                .collect()
        });
    let covered = b.get("log_coverage_start");
    for vm in vms.iter_mut() {
        let cost = lookup_billing(&index, vm).cloned();
        if let Value::Object(t) = vm {
            apply_cost_fields(t, cost.as_ref(), covered, now);
            if let Some(l) = &lifetime {
                apply_lifetime_usage(t, l);
            }
        }
    }
    attach_billing_meta(Some(b), accounts)
}

/// `buildDashboard({...})` → `ok(...)`.
pub async fn build_dashboard(state: &PanelState, d: &P10Deps, bypass: bool, now: i64) -> Value {
    let routing = d
        .routing
        .as_ref()
        .map(|r| (*r.current()).clone())
        .unwrap_or_else(|| json!({}));
    let active = d.slots.active_vm_id();
    let listed = d.slots.list().await;
    let ops_since = vm2_store::jscompat_local::iso_from_ms(now - 3_600_000);
    let sticky = match &d.routing {
        Some(rt) => rt.hooks.sticky_stats(&routing).await,
        None => Value::Null,
    };
    // Node launches the totals / window reads before the slot views.
    let db_totals = d.usage_totals.totals(bypass).await;
    let ops = d.usage_totals.window_stats(&ops_since, bypass).await;
    let snap = d.accounts.snapshot().await;
    let live = d.pool_live.live_snapshot();
    let pool = d.scheduler.pool_snapshot().await;
    let mut vms = d
        .facts
        .vm_views(listed.clone(), active.as_deref(), bypass)
        .await;
    let snap_accounts = snap
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let accounts = live_accounts(&snap_accounts, &listed);
    let util = |a: &Value, w: &str| num0(a.pointer(&format!("/unified/{w}/utilization")));
    let peak = |w: &str| n(accounts.iter().map(|a| util(a, w)).fold(0.0, f64::max));
    let near = accounts
        .iter()
        .filter(|a| d.accounts.near_limit(a, &snap))
        .count();
    let proxy = d.facts.proxy_snapshot();
    let pt = |k: &str| {
        proxy
            .as_ref()
            .and_then(|p| p.pointer(&format!("/totals/{k}")))
    };
    let proxy_pool = json!({
        "total": or0(pt("total")),
        "free": or0(pt("free")),
        "bound": or0(pt("bound")),
        "ok": or0(pt("ok")),
        "dead": or0(pt("dead")),
        "probing": pt("probing").is_some_and(truthy),
        "disconnect_on_error": proxy.as_ref().and_then(|p| p.pointer("/config/disconnect_on_error")).is_some_and(truthy),
    });
    let windows = account_windows(d, &snap, &vms);
    let raw_billing = d.usage_totals.billing_stats(&windows, bypass).await;
    let billing = stamp_vm_billing(&mut vms, raw_billing.as_ref(), &snap_accounts, now);
    let sum = |k: &str| n(accounts.iter().map(|a| num0(a.get(k))).sum());
    let fable_max = {
        let v = nn(routing.pointer("/concurrency/fable_max_per_account"))
            .or_else(|| nn(pool.get("fable_max_per_account")))
            .cloned()
            .unwrap_or(json!(4));
        n(to_number(&v))
    };
    let mut summary = Map::new();
    summary.insert("vm_count".into(), json!(vms.len()));
    summary.insert("account_count".into(), json!(accounts.len()));
    summary.insert("active_vm".into(), json!(active));
    put_opt(&mut summary, "safety_ratio", snap.get("safety_ratio"));
    summary.insert("peak_5h".into(), peak("5h"));
    summary.insert("peak_7d".into(), peak("7d"));
    summary.insert("near_limit".into(), json!(near));
    for k in [
        "requests",
        "tokens_in",
        "tokens_out",
        "cache_read_tokens",
        "cache_creation_tokens",
    ] {
        summary.insert(k.into(), sum(k));
    }
    let hit_src = billing
        .get("total")
        .filter(|t| truthy(t))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "input_tokens": sum("tokens_in"),
                "cache_read_tokens": sum("cache_read_tokens"),
                "cache_creation_tokens": sum("cache_creation_tokens"),
            })
        });
    summary.extend(cache_hit_stats(&hit_src));
    summary.insert("fable_max_per_account".into(), fable_max.clone());
    summary.insert(
        "fable_inflight".into(),
        n(vms.iter().map(|v| num0(v.get("fable_inflight"))).sum()),
    );
    summary.insert(
        "today_cost".into(),
        or0(billing.pointer("/today/total_cost")),
    );
    summary.insert(
        "total_cost".into(),
        or0(billing.pointer("/total/total_cost")),
    );
    let mut out = Map::new();
    out.insert(
        "health".into(),
        json!({
            "status": "ok",
            "service": "vm2api",
            "rewrite": if state.config.rewrite_enabled { "on" } else { "off" },
            "base_url": state.config.base_url,
        }),
    );
    out.insert("host".into(), d.facts.host_stats());
    out.insert("summary".into(), Value::Object(summary));
    out.insert("proxy_pool".into(), proxy_pool);
    out.insert("vms".into(), Value::Array(vms));
    if let Some(m) = live
        .as_ref()
        .and_then(|l| l.get("main_pools"))
        .filter(|v| truthy(v))
        .or_else(|| pool.get("main_pools").filter(|v| truthy(v)))
    {
        out.insert("main_pools".into(), m.clone());
    }
    let r = |p: &str| routing.pointer(p);
    out.insert(
        "routing".into(),
        json!({
            "sticky_enabled": r("/sticky/enabled").is_some_and(truthy),
            "sticky_sessions": nn(sticky.get("active_sessions")).cloned().unwrap_or(json!(0)),
            "safety_ratio": nn(r("/quota/safety_ratio")).cloned().unwrap_or(json!(0.85)),
            "weekly_safety_ratio": nn(r("/quota/weekly_safety_ratio")).cloned().unwrap_or(json!(0.8)),
            "tiers": crate::routing::config::normalize_tiers(r("/tiers")),
            "fable_max_per_account": fable_max,
        }),
    );
    out.insert("gateway_stats".into(), d.facts.gateway_stats());
    out.insert("db_totals".into(), db_totals);
    out.insert("billing".into(), billing);
    out.insert("ops".into(), ops);
    if let Some(m) = d.usage_totals.muted_error_classes() {
        out.insert("muted_error_classes".into(), json!(m));
    }
    ok(Value::Object(out))
}

fn refresh(meta: &RequestMeta) -> bool {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .any(|(k, v)| k == "refresh" && v == "1")
}

async fn cached(state: PanelState, meta: RequestMeta, ep: &'static str) -> Response {
    let d: Arc<P10Deps> = match deps(&state) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let bypass = refresh(&meta);
    let (s2, d2) = (state.clone(), d.clone());
    let loader: crate::swr::Loader = Arc::new(move || {
        let (s, d) = (s2.clone(), d2.clone());
        Box::pin(async move {
            let now = s.now();
            Ok(if ep == "usage" {
                build_usage(&d, bypass, now).await
            } else {
                build_dashboard(&s, &d, bypass, now).await
            })
        })
    });
    match d
        .pool_cache
        .swr("panel", &json!({ "ep": ep }), loader, 5_000, 15_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &e.value,
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(_) => crate::response::internal_error(),
    }
}

/// `GET /api/panel/dashboard` (`refresh=1` bypasses the 5 s / 15 s SWR).
async fn dashboard(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    cached(state, meta, "dashboard").await
}

/// `GET /api/panel/usage`.
async fn usage(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    cached(state, meta, "usage").await
}

/// NOTIFY3: `account_windows` for the notify monitor's pool snapshot (`snapshotAccountPool`).
pub fn account_windows_pub(d: &P10Deps, snap: &Value, listed: &[Value]) -> Vec<Value> {
    account_windows(d, snap, listed)
}

/// NOTIFY3: `stampVmBilling(vms, rawBilling, accounts)` for the notify monitor's pool snapshot.
pub fn stamp_vm_billing_pub(
    vms: &mut [Value],
    billing: Option<&Value>,
    accounts: &[Value],
    now: i64,
) -> Value {
    stamp_vm_billing(vms, billing, accounts, now)
}
