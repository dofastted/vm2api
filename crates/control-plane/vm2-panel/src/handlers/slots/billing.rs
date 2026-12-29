//! Cost columns of the slot list: `accountWindowsForBilling`, `indexBillingAccounts`,
//! `lookupBilling`, `applyCostFields`, `windowEstimates`, `applyLifetimeUsage`, `stampVmBilling`
//! (src/lib/admin/panel-api.mjs:3493-3730), `estimateWindow` (admin/window-estimate.mjs:27) and
//! `cacheHitStats` (admin/cache-metrics.mjs:7).

use super::js::{at, date_parse, num, number, number_or0, or, string, truthy};
use super::quota::{parse_reset_ms, quota_from_account, to_percent_used};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

fn billing_row_score(r: &Value) -> f64 {
    number_or0(r.get("today_requests"))
        + number_or0(super::js::path(Some(r), &["today", "requests"]))
        + number_or0(r.get("today_cache_read_tokens"))
        + number_or0(super::js::path(Some(r), &["today", "cache_read_tokens"]))
        + number_or0(r.get("requests"))
}

fn is_leftover_billing_row(r: &Value) -> bool {
    let id = string(Some(r.get("account_id").unwrap_or(&json!(""))));
    let id = if r.get("account_id").is_some_and(|v| truthy(Some(v))) {
        id
    } else {
        String::new()
    };
    let vm = if truthy(r.get("vm_id")) {
        string(r.get("vm_id"))
    } else {
        String::new()
    };
    let vm_like = id.len() > 3
        && id[..3].eq_ignore_ascii_case("vm-")
        && id[3..].bytes().all(|b| b.is_ascii_digit());
    !vm.is_empty() && (id == vm || vm_like) && billing_row_score(r) == 0.0
}

fn account_vm_key(account: &str, vm: &str) -> String {
    format!("account-vm:{}", json!([account, vm]))
}

/// `indexBillingAccounts(billing)`.
pub fn index_billing_accounts(billing: &Value) -> HashMap<String, Value> {
    let mut map: HashMap<String, Value> = HashMap::new();
    let mut set = |key: String, row: &Value| match map.get(&key) {
        None => {
            map.insert(key, row.clone());
        }
        Some(prev) => {
            if is_leftover_billing_row(row) && !is_leftover_billing_row(prev) {
                return;
            }
            if is_leftover_billing_row(prev) && !is_leftover_billing_row(row) {
                map.insert(key, row.clone());
                return;
            }
            if billing_row_score(row) >= billing_row_score(prev) {
                map.insert(key, row.clone());
            }
        }
    };
    if let Some(Value::Array(rows)) = billing.get("accounts") {
        for row in rows {
            if truthy(row.get("account_id")) {
                set(format!("id:{}", string(row.get("account_id"))), row);
                if truthy(row.get("vm_id")) {
                    set(
                        account_vm_key(&string(row.get("account_id")), &string(row.get("vm_id"))),
                        row,
                    );
                }
            }
            if truthy(row.get("vm_id")) {
                set(format!("vm:{}", string(row.get("vm_id"))), row);
            }
        }
    }
    map
}

fn codex_org_uuid(v: &Value) -> Option<&Value> {
    super::summary::is_codex_vm_val(v)
        .then(|| v.get("org_uuid").filter(|u| truthy(Some(u))))
        .flatten()
}

/// Usage logs still join on (real account UUID, VM id). Only the window source is scoped.
pub(crate) fn scoped_billing_uuid(vm: &Value) -> Option<&Value> {
    let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
    vm2_sched_helpers::claude::scoped_identity(&key)?;
    vm.pointer("/claude/account_uuid")
        .or_else(|| vm.get("account_uuid"))
}

/// `lookupBilling(index, accOrVm)`.
pub fn lookup_billing<'a>(index: &'a HashMap<String, Value>, v: &Value) -> Option<&'a Value> {
    // An explicitly unbound/empty slot has no active credential and must not
    // inherit a previous or deleted tenant's billing or 24h health statistics.
    if v.get("has_token") == Some(&Value::Bool(false)) {
        return None;
    }
    let k = |p: &str, f: &str| truthy(v.get(f)).then(|| format!("{p}{}", string(v.get(f))));
    let codex_org = codex_org_uuid(v).map(|u| format!("id:{}", string(Some(u))));
    let accounts: Vec<String> = [
        v.get("account_id"),
        v.get("account_uuid"),
        codex_org_uuid(v),
    ]
    .into_iter()
    .filter(|a| truthy(*a))
    .map(string)
    .collect();
    let vm = or(&[v.get("vm_id"), v.get("id")])
        .filter(|id| truthy(Some(id)))
        .map(|id| string(Some(id)));
    // A Business organization can contain multiple independently used slots. Keep
    // their (account, VM) rows separate before trying legacy single-key fallbacks.
    let mut keys: Vec<String> = vm
        .as_ref()
        .into_iter()
        .flat_map(|vm| accounts.iter().map(move |a| account_vm_key(a, vm)))
        .collect();
    keys.extend(
        [
            k("id:", "account_id"),
            k("id:", "account_uuid"),
            codex_org,
            k("vm:", "vm_id"),
            k("vm:", "id"),
            k("id:", "id"),
            k("vm:", "account_id"),
            k("vm:", "account_uuid"),
        ]
        .into_iter()
        .flatten(),
    );
    let mut leftover = None;
    for key in keys {
        let Some(row) = index.get(&key) else {
            continue;
        };
        if let Some(vm) = &vm {
            // Do not borrow a sibling slot's row, even when our slot has no usage.
            if truthy(row.get("vm_id")) && string(row.get("vm_id")) != *vm {
                continue;
            }
            // A reused VM can also retain rows for its previous credential.
            if !accounts.is_empty() && truthy(row.get("account_id")) {
                let account = string(row.get("account_id"));
                if account != *vm && !accounts.contains(&account) {
                    continue;
                }
            }
        }
        if is_leftover_billing_row(row) {
            leftover = leftover.or(Some(row));
            continue;
        }
        return Some(row);
    }
    leftover
}

/// `billingWindowOf(accountId, vmId, vm, q)` (Claude).
fn billing_window_of(
    account_id: Option<&Value>,
    vm_id: Option<&Value>,
    vm: &Value,
    q: &Value,
) -> Value {
    let codex = super::summary::is_codex_vm_val(vm);
    let q = if codex {
        &vm["codex_usage"]["quota"]
    } else {
        q
    };
    json!({
        "account_id": account_id.cloned(),
        "vm_id": vm_id.cloned(),
        "reset_5h": super::js::or_null(&[q.get("reset_5h"), vm.get("reset_5h")]),
        "reset_7d": super::js::or_null(&[q.get("reset_7d"), vm.get("reset_7d")]),
        "reset_7d_oi": if codex { Value::Null } else { super::js::or_null(&[q.get("reset_7d_oi"), vm.get("reset_7d_oi")]) },
    })
}

/// `accountWindowsForBilling(accountQuota, vms, snap)`.
pub fn account_windows_for_billing(accounts: &[Value], vms: &[Value], now: f64) -> Vec<Value> {
    let by_vm: HashMap<String, &Value> = vms.iter().map(|v| (string(v.get("id")), v)).collect();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let s = |v: Option<&Value>| if truthy(v) { string(v) } else { String::new() };
    for acc in accounts {
        let vm_id = acc.get("vm_id");
        let fallback = if truthy(vm_id) {
            json!({ "id": vm_id.cloned() })
        } else {
            json!({})
        };
        let vm = by_vm.get(&string(vm_id)).copied().unwrap_or(&fallback);
        if scoped_billing_uuid(vm).is_some() {
            // Select one row per slot below, even when both pre- and post-upgrade rows exist.
            continue;
        }
        let q = quota_from_account(Some(acc), None, now);
        seen.insert(format!("{}\0{}", s(acc.get("account_id")), s(vm_id)));
        out.push(billing_window_of(acc.get("account_id"), vm_id, vm, &q));
    }
    let index = super::view::AccountIndex::new(accounts);
    for vm in vms {
        let vm_acct = or(&[vm.get("account_uuid"), codex_org_uuid(vm)]);
        let key_a = format!("{}\0{}", s(or(&[vm_acct, vm.get("id")])), s(vm.get("id")));
        let key_b = format!("{}\0{}", s(vm_acct), s(vm.get("id")));
        if seen.contains(&key_a) || seen.contains(&key_b) {
            continue;
        }
        let acc = index.find(accounts, vm);
        let q = quota_from_account(acc, None, now);
        let id = scoped_billing_uuid(vm)
            .or_else(|| or(&[super::js::at(acc, "account_id"), vm_acct, vm.get("id")]));
        out.push(billing_window_of(id, vm.get("id"), vm, &q));
    }
    out
}

fn round_to(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    super::js::round(v * f) / f
}

/// `estimateWindow({...})`.
#[allow(clippy::too_many_arguments)]
pub fn estimate_window(
    spent: Option<&Value>,
    tokens: Option<&Value>,
    used_ratio: Option<f64>,
    reset: Option<&Value>,
    window_start: Option<&Value>,
    covered_since: Option<&Value>,
    unpriced: Option<&Value>,
    now: f64,
) -> Value {
    let spent = number_or0(spent);
    let mut base = Map::new();
    base.insert("spent_usd".into(), num(round_to(spent, 6)));
    base.insert("total_usd".into(), Value::Null);
    base.insert("remaining_usd".into(), Value::Null);
    base.insert("total_tokens".into(), Value::Null);
    base.insert("used_ratio".into(), Value::Null);
    let with = |status: &str, base: &Map<String, Value>| {
        let mut m = Map::new();
        m.insert("status".into(), json!(status));
        for (k, v) in base {
            m.insert(k.clone(), v.clone());
        }
        Value::Object(m)
    };
    let Some(r) = used_ratio.filter(|r| r.is_finite()) else {
        return with("no_data", &base);
    };
    let ratio = r.clamp(0.0, 1.0);
    base.insert("used_ratio".into(), num(round_to(ratio, 4)));
    let reset_ms = parse_reset_ms(reset);
    if !reset_ms.is_finite() || reset_ms <= now {
        return with("no_reset", &base);
    }
    let start = date_parse(&super::js::string_or_empty(window_start)).unwrap_or(f64::NAN);
    let covered = date_parse(&super::js::string_or_empty(covered_since)).unwrap_or(f64::NAN);
    if !start.is_finite() || !covered.is_finite() || covered > start {
        return with("log_gap", &base);
    }
    if ratio < 0.05 {
        return with("low_usage", &base);
    }
    if number(unpriced) > 0.0 {
        return with("unpriced", &base);
    }
    if spent <= 0.0 {
        return with("log_gap", &base);
    }
    let total = spent / ratio;
    base.insert("total_usd".into(), num(round_to(total, 6)));
    base.insert(
        "remaining_usd".into(),
        num(round_to((total - spent).max(0.0), 6)),
    );
    base.insert(
        "total_tokens".into(),
        num(super::js::round(number_or0(tokens) / ratio)),
    );
    with("ok", &base)
}

fn used_ratio_of(v: Option<&Value>) -> Option<f64> {
    to_percent_used(v).map(|p| p / 100.0)
}

fn token_total(c: Option<&Value>) -> f64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .map(|k| number_or0(at(c, k)))
    .sum()
}

/// `applyCostFields(target, cost, { coveredSince })` + `windowEstimates`.
pub fn apply_cost_fields(
    target: &mut Map<String, Value>,
    cost: Option<&Value>,
    covered_since: Option<&Value>,
    now: f64,
) {
    let today = at(cost, "today").filter(|v| v.is_object());
    let pick = |flat: &str, nested: &str| {
        let f = at(cost, flat);
        if super::js::present(f) {
            number(f)
        } else {
            number_or0(at(today, nested))
        }
    };
    let ti = pick("today_input_tokens", "input_tokens");
    let tr = pick("today_cache_read_tokens", "cache_read_tokens");
    let tw = pick("today_cache_creation_tokens", "cache_creation_tokens");
    let to = pick("today_output_tokens", "output_tokens");
    let co = |k: &str| super::js::coalesce(&[at(cost, k)]).cloned();
    target.insert(
        "today_cost".into(),
        co("today_cost")
            .or_else(|| at(today, "total_cost").filter(|v| !v.is_null()).cloned())
            .unwrap_or(json!(0)),
    );
    target.insert(
        "total_cost".into(),
        or(&[at(cost, "total_cost")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!(0)),
    );
    target.insert("total_tokens".into(), num(token_total(cost)));
    target.insert(
        "today_requests".into(),
        co("today_requests")
            .or_else(|| at(today, "requests").filter(|v| !v.is_null()).cloned())
            .unwrap_or(json!(0)),
    );
    target.insert("today_tokens".into(), num(ti + to + tr + tw));
    target.insert("today_input_tokens".into(), num(ti));
    target.insert("today_cache_read_tokens".into(), num(tr));
    target.insert("today_cache_creation_tokens".into(), num(tw));
    let prompt = ti + tr + tw;
    target.insert(
        "cache_hit_rate".into(),
        if prompt > 0.0 {
            num((tr / prompt).min(1.0))
        } else {
            Value::Null
        },
    );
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
        target.insert(
            k.into(),
            or(&[at(cost, k)])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!(0)),
        );
    }
    target.insert(
        "window_7d_start".into(),
        at(cost, "window_7d_start").cloned().unwrap_or(Value::Null),
    );
    target.insert(
        "health_24h".into(),
        match at(cost, "health_24h") {
            Some(a @ Value::Array(_)) => a.clone(),
            _ => Value::Null,
        },
    );
    let q = Value::Object(target.clone());
    let fable = at(cost, "window_fable").filter(|v| truthy(Some(v)));
    let has_fable = super::js::present(q.get("utilization_7d_oi")) || truthy(q.get("reset_7d_oi"));
    target.insert(
        "window_fable_cost".into(),
        num(number_or0(at(fable, "cost"))),
    );
    target.insert(
        "estimate_5h".into(),
        estimate_window(
            at(cost, "window_5h_cost"),
            at(cost, "window_5h_tokens"),
            used_ratio_of(q.get("utilization_5h")),
            q.get("reset_5h"),
            at(cost, "window_5h_start"),
            covered_since,
            at(cost, "window_5h_unpriced"),
            now,
        ),
    );
    target.insert(
        "estimate_7d".into(),
        estimate_window(
            at(cost, "window_7d_cost"),
            at(cost, "window_7d_tokens"),
            used_ratio_of(q.get("utilization_7d")),
            q.get("reset_7d"),
            at(cost, "window_7d_start"),
            covered_since,
            at(cost, "window_7d_unpriced"),
            now,
        ),
    );
    target.insert(
        "estimate_fable".into(),
        if has_fable {
            estimate_window(
                at(fable, "cost"),
                at(fable, "tokens"),
                used_ratio_of(q.get("utilization_7d_oi")),
                q.get("reset_7d_oi"),
                at(fable, "start"),
                covered_since,
                at(fable, "unpriced"),
                now,
            )
        } else {
            Value::Null
        },
    );
}

pub(crate) fn index_lifetime_accounts(billing: &Value) -> Option<HashMap<String, &Value>> {
    Some(
        billing
            .get("lifetime_accounts")?
            .as_array()?
            .iter()
            .map(|row| (string(row.get("account_id")), row))
            .collect(),
    )
}

fn codex_window_is_current_member(
    vm: &Map<String, Value>,
    lifecycle: Option<&Value>,
    account_key: &str,
) -> bool {
    let Some(lifecycle) = lifecycle else {
        return false;
    };
    if !truthy(lifecycle.get("email")) || string(lifecycle.get("credential_key")) != account_key {
        return false;
    }
    let Some(loaded_at) = date_parse(&string(lifecycle.get("loaded_at"))) else {
        return false;
    };
    let Some(window_start) = date_parse(&string(vm.get("window_7d_start"))) else {
        return false;
    };
    if loaded_at > window_start {
        return false;
    }
    let Some(vm_owner) = vm.get("owner_user_id").filter(|v| truthy(Some(v))) else {
        return false;
    };
    let Some(lifecycle_owner) = lifecycle.get("owner_user_id").filter(|v| truthy(Some(v))) else {
        return false;
    };
    string(Some(vm_owner)) == string(Some(lifecycle_owner))
}

/// `applyLifetimeUsage(vm, index)`.
pub(crate) fn apply_lifetime_usage(vm: &mut Map<String, Value>, index: &HashMap<String, &Value>) {
    // The slot changed tenants: its own lifecycle, zero included, or nothing.
    if truthy(vm.get("billing_restarted")) {
        return;
    }
    let is_codex = super::summary::is_codex_vm_val(&Value::Object(vm.clone()));
    let key = if truthy(vm.get("has_token")) {
        if is_codex {
            truthy(vm.get("org_uuid")).then(|| format!("openai:{}", string(vm.get("org_uuid"))))
        } else {
            truthy(vm.get("account_uuid")).then(|| string(vm.get("account_uuid")))
        }
    } else {
        None
    };
    let row = key.as_ref().and_then(|key| index.get(key).copied());
    // `lifetime_accounts` is the same-account aggregate for Claude and Gemini. Codex rows are
    // organization-scoped, so an active lifecycle is the member-safe source there. A lifecycle
    // may still lag the billing rollup, therefore merge independent lower bounds by maximum and
    // never add overlapping counters.
    let archive_cost = if !is_codex {
        number_or0(row.and_then(|r| r.get("total_cost")))
    } else {
        0.0
    };
    let archive_tokens = if !is_codex {
        number_or0(row.and_then(|r| r.get("total_tokens")))
    } else {
        0.0
    };
    let archive_requests = if !is_codex {
        number_or0(row.and_then(|r| r.get("requests")))
    } else {
        0.0
    };
    let lifecycle = vm.get("credential_lifecycle").filter(|lc| truthy(Some(lc)));
    let lifecycle_cost =
        number_or0(lifecycle.and_then(|lc| lc.get("actual_cost").or_else(|| lc.get("total_cost"))));
    let lifecycle_tokens = number_or0(lifecycle.and_then(|lc| lc.get("total_tokens")));
    let lifecycle_requests = number_or0(lifecycle.and_then(|lc| lc.get("requests")));
    let allow_window_fallback = !is_codex
        || codex_window_is_current_member(vm, lifecycle, key.as_deref().unwrap_or_default());
    let window_cost = if allow_window_fallback {
        number_or0(vm.get("window_7d_cost"))
    } else {
        0.0
    };
    let today_cost = if allow_window_fallback {
        number_or0(vm.get("today_cost"))
    } else {
        0.0
    };
    let window_tokens = if allow_window_fallback {
        number_or0(vm.get("window_7d_tokens"))
    } else {
        0.0
    };
    let today_tokens = if allow_window_fallback {
        number_or0(vm.get("today_tokens"))
    } else {
        0.0
    };
    let window_requests = if allow_window_fallback {
        number_or0(vm.get("window_7d_requests"))
    } else {
        0.0
    };
    let today_requests = if allow_window_fallback {
        number_or0(vm.get("today_requests"))
    } else {
        0.0
    };
    let cost = [archive_cost, lifecycle_cost, window_cost, today_cost]
        .into_iter()
        .fold(0.0, f64::max);
    let tokens = [
        archive_tokens,
        lifecycle_tokens,
        window_tokens,
        today_tokens,
    ]
    .into_iter()
    .fold(0.0, f64::max);
    let requests = [
        archive_requests,
        lifecycle_requests,
        window_requests,
        today_requests,
    ]
    .into_iter()
    .fold(0.0, f64::max);
    let mut usage = json!({"cost": num(cost), "tokens": num(tokens)});
    if lifecycle.is_some() || requests > 0.0 {
        usage["requests"] = num(requests);
    }
    vm.insert("lifetime_usage".into(), usage);
}

/// `stampVmBilling(vms, billing, accounts)` (the return value is not used by the list).
pub fn stamp_vm_billing(items: &mut [Value], billing: Option<&Value>, now: f64) {
    let Some(billing) = billing.filter(|b| truthy(Some(b))) else {
        return;
    };
    let index = index_billing_accounts(billing);
    let lifetime = index_lifetime_accounts(billing);
    let covered = billing.get("log_coverage_start");
    for item in items.iter_mut() {
        let row = lookup_billing(&index, item).cloned();
        if let Value::Object(m) = item {
            apply_cost_fields(m, row.as_ref(), covered, now);
            if let Some(l) = &lifetime {
                apply_lifetime_usage(m, l);
            }
        }
    }
}

/// A tenant's `(cost row, log coverage start)` of a slot that changed tenants; `None` = the shared
/// row applies. The coverage starts at the change, so a window that began earlier gets no estimate.
pub(crate) fn cost_since_change(
    inputs: &super::view::ListInputs,
    slot: &Value,
) -> Option<(Option<Value>, Option<Value>)> {
    let since = inputs.billing_since_change.as_ref()?;
    let changed_at = *inputs.billing_restarted.get(&string(slot.get("id")))?;
    let cost = lookup_billing(&index_billing_accounts(since), slot).cloned();
    let logs = inputs
        .billing
        .as_ref()
        .and_then(|b| date_parse(b.get("log_coverage_start")?.as_str()?));
    let covered = logs
        .zip(changed_at)
        .map(|(logs, at)| json!(super::js::iso(logs.max(at as f64))));
    Some((cost, covered))
}

/// The account's running counters span its tenants.
pub(crate) fn clear_account_counters(m: &mut Map<String, Value>) {
    for k in [
        "requests",
        "tokens_in",
        "tokens_out",
        "cache_read_tokens",
        "cache_creation_tokens",
    ] {
        if let Some(v) = m.get_mut(k) {
            *v = json!(0);
        }
    }
}

/// [`stamp_vm_billing`] again for the slots of [`cost_since_change`].
pub(crate) fn stamp_billing_since_change(
    items: &mut [Value],
    inputs: &super::view::ListInputs,
    now: f64,
) {
    for item in items {
        if let Some((cost, covered)) = cost_since_change(inputs, item)
            && let Value::Object(m) = item
        {
            clear_account_counters(m);
            apply_cost_fields(m, cost.as_ref(), covered.as_ref(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::slots::{
        detail::{DetailFacts, build_vm_detail},
        view::ListInputs,
    };
    use crate::p10::dashboard::stamp_vm_billing_pub;

    #[tokio::test]
    async fn recovered_codex_usage_reaches_list_detail_and_dashboard_without_org_total() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            std::sync::Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                "CREATE TEMP TABLE lifecycle_test_anchor(id int); SET search_path=pg_temp;",
            )
            .await
            .unwrap();
            for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            c.batch_execute("CREATE TEMP TABLE usage_logs (
                vm_id text,account_id text,final_account_id text,usage_account_id text,
                vm_owner_user_id text,created_at text,status int,error_code text,
                input_tokens bigint,output_tokens bigint,cache_read_tokens bigint,cache_creation_tokens bigint,
                total_cost float8,actual_cost float8,duration_ms bigint,first_token_ms bigint);
                INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,status,loaded_at,created_at,updated_at,
                     load_source,last_used_at,total_cost)
                VALUES ('auto','openai:slot:slot-a','openai','slot-a','active',
                    '2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',
                    'traffic_auto_open','2026-12-24T00:30:00.000Z',999),
                    ('json','openai:shared-org','openai','slot-a','active',
                    '2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z','2026-12-24T00:30:00.000Z',
                    'json',null,0);
                INSERT INTO usage_logs(vm_id,usage_account_id,created_at,status,input_tokens,total_cost,actual_cost)
                VALUES ('slot-a','openai:shared-org','2026-12-24T00:20:00.000Z',200,350,26,13),
                    ('slot-b','openai:shared-org','2026-12-24T00:20:00.000Z',200,999,777,777),
                    ('slot-a','openai:shared-org','2026-12-24T00:05:00.000Z',200,999,999,999);").await.unwrap();
        }
        let lc = store
            .credential_lifecycles()
            .get_active_by_slot("slot-a")
            .await
            .unwrap()
            .unwrap();
        let public = super::super::lifecycle_view::format_lifecycle_summary(
            &serde_json::to_value(lc).unwrap(),
            0.0,
        )
        .unwrap();
        let billing = json!({"lifetime_accounts":[
            {"account_id":"openai:shared-org","total_cost":9000,"total_tokens":900000}
        ], "accounts":[]});
        let raw = json!({"id":"slot-a","platform":"openai",
            "codex":{"has_access":true,"chatgpt_account_id":"shared-org"}});
        let detail = build_vm_detail(
            "slot-a",
            Some(&raw),
            &[],
            &ListInputs {
                billing: Some(billing.clone()),
                ..Default::default()
            },
            &DetailFacts {
                lifecycle_detail: Some(json!({"credential_lifecycle":public})),
                ..Default::default()
            },
            "admin",
            None,
            true,
            0.0,
        )
        .unwrap();
        let vm = &detail["data"]["vm"];
        assert_eq!(
            vm["lifetime_usage"],
            json!({"cost":13,"tokens":350,"requests":1})
        );
        assert_eq!(vm["credential_lifecycle"]["usage_source"], "retained_logs");
        let mut list = [vm.clone()];
        let mut dashboard = [vm.clone()];
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        assert_eq!(list[0]["lifetime_usage"], vm["lifetime_usage"]);
        assert_eq!(dashboard[0]["lifetime_usage"], vm["lifetime_usage"]);
    }

    #[tokio::test]
    async fn recovered_codex_usage_stays_after_log_cleanup_in_list_detail_and_dashboard() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            std::sync::Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                "CREATE TEMP TABLE lifecycle_test_anchor(id int); SET search_path=pg_temp;",
            )
            .await
            .unwrap();
            for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            c.batch_execute(
                "CREATE TEMP TABLE usage_logs (
                    vm_id text,account_id text,final_account_id text,usage_account_id text,
                    vm_owner_user_id text,created_at text,status int,error_code text,
                    input_tokens bigint,output_tokens bigint,cache_read_tokens bigint,cache_creation_tokens bigint,
                    total_cost float8,actual_cost float8,duration_ms bigint,first_token_ms bigint);
                 INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,status,loaded_at,ended_at,created_at,updated_at,
                     load_source,last_used_at,requests,input_tokens,total_cost,actual_cost)
                 VALUES ('auto','openai:slot:slot-a','openai','slot-a',NULL,'swapped',
                    '2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:11:00.000Z',
                    'traffic_auto_open','2026-12-24T00:10:00.000Z',1,350,999,999),
                    ('json','openai:shared-org','openai','slot-a','member@example.invalid','active',
                    '2026-12-24T00:10:00.000Z',NULL,'2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z',
                    'json',NULL,0,0,0,0);
                 INSERT INTO usage_logs(vm_id,usage_account_id,created_at,status,input_tokens,total_cost,actual_cost)
                 VALUES ('slot-a','openai:shared-org','2026-12-24T00:20:00.000Z',200,350,26,13);",
            )
            .await
            .unwrap();
        }
        let repo = store.credential_lifecycles();
        assert_eq!(
            repo.name_auto_opened_codex(
                "slot-a",
                "openai:shared-org",
                Some("member@example.invalid")
            )
            .await
            .unwrap(),
            1
        );
        let billing = json!({
            "lifetime_accounts": [{"account_id":"openai:shared-org","total_cost":9000,"total_tokens":900000}],
            "accounts": []
        });
        let raw = json!({"id":"slot-a","platform":"openai","codex":{"has_access":true,"chatgpt_account_id":"shared-org"}});
        let public = super::super::lifecycle_view::format_lifecycle_summary(
            &serde_json::to_value(repo.get_active_by_slot("slot-a").await.unwrap().unwrap())
                .unwrap(),
            0.0,
        )
        .unwrap();
        let build = |public: Value| {
            build_vm_detail(
                "slot-a",
                Some(&raw),
                &[],
                &ListInputs {
                    billing: Some(billing.clone()),
                    ..Default::default()
                },
                &DetailFacts {
                    lifecycle_detail: Some(json!({"credential_lifecycle": public})),
                    ..Default::default()
                },
                "admin",
                None,
                true,
                0.0,
            )
        };
        let detail = build(public).unwrap();
        let before = detail["data"]["vm"]["lifetime_usage"].clone();
        assert_eq!(before, json!({"cost":999,"tokens":350,"requests":1}));

        pool.get()
            .await
            .unwrap()
            .batch_execute("DELETE FROM usage_logs")
            .await
            .unwrap();
        store.caches().lifecycle_recovery.remove("json");
        let after_public = super::super::lifecycle_view::format_lifecycle_summary(
            &serde_json::to_value(repo.get_active_by_slot("slot-a").await.unwrap().unwrap())
                .unwrap(),
            0.0,
        )
        .unwrap();
        let after_detail = build(after_public).unwrap();
        let mut list = [after_detail["data"]["vm"].clone()];
        let mut dashboard = list.clone();
        let billing = json!({
            "lifetime_accounts": [{"account_id":"openai:shared-org","total_cost":9000,"total_tokens":900000}],
            "accounts": []
        });
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        assert_eq!(after_detail["data"]["vm"]["lifetime_usage"], before);
        assert_eq!(list[0]["lifetime_usage"], before);
        assert_eq!(dashboard[0]["lifetime_usage"], before);
    }

    #[test]
    fn codex_member_window_fallback_requires_the_current_member_for_the_whole_window() {
        let raw = json!({
            "id": "slot-a",
            "owner_user_id": "tenant-a",
            "platform": "openai",
            "codex": {"has_access": true, "chatgpt_account_id": "shared-org"}
        });
        let lifecycle = json!({
            "lifecycle_id": "current",
            "credential_key": "openai:shared-org",
            "provider": "openai",
            "email": "b@example.invalid",
            "owner_user_id": "tenant-a",
            "loaded_at": "2026-12-29T00:00:00.000Z",
            "requests": 2,
            "total_tokens": 200,
            "total_cost": 20.0,
            "actual_cost": 20.0
        });
        let billing = json!({
            "accounts": [{
                "account_id": "shared-org",
                "vm_id": "slot-a",
                "today_cost": 100.0,
                "today_input_tokens": 500,
                "today_requests": 100,
                "window_7d_cost": 100.0,
                "window_7d_tokens": 1000,
                "window_7d_requests": 100,
                "window_7d_start": "2026-12-24T00:00:00.000Z"
            }],
            "lifetime_accounts": []
        });
        let facts = DetailFacts {
            lifecycle_detail: Some(json!({"credential_lifecycle": lifecycle})),
            ..Default::default()
        };
        let inputs = ListInputs {
            billing: Some(billing.clone()),
            ..Default::default()
        };
        let detail = build_vm_detail(
            "slot-a",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            true,
            0.0,
        )
        .unwrap();
        let expected = json!({"cost": 20, "tokens": 200, "requests": 2});
        assert_eq!(detail["data"]["vm"]["lifetime_usage"], expected);

        let mut list = [detail["data"]["vm"].clone()];
        let mut dashboard = list.clone();
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        assert_eq!(list[0]["lifetime_usage"], expected);
        assert_eq!(dashboard[0]["lifetime_usage"], expected);

        let zero_windows = json!({
            "accounts": [{
                "account_id": "shared-org",
                "vm_id": "slot-a",
                "today_cost": 0.0,
                "today_input_tokens": 0,
                "today_requests": 0,
                "window_7d_cost": 0.0,
                "window_7d_tokens": 0,
                "window_7d_requests": 0,
                "window_7d_start": "2026-12-24T00:00:00.000Z"
            }],
            "lifetime_accounts": []
        });
        let mut after = [detail["data"]["vm"].clone()];
        stamp_vm_billing(&mut after, Some(&zero_windows), 0.0);
        assert_eq!(after[0]["lifetime_usage"], expected);
    }

    #[test]
    fn non_codex_archive_keeps_lifetime_usage_when_windows_become_zero() {
        let billing = json!({
            "accounts": [
                {
                    "account_id": "claude-account",
                    "vm_id": "claude-slot",
                    "today_cost": 200.0,
                    "today_requests": 20,
                    "window_7d_cost": 200.0,
                    "window_7d_tokens": 2000,
                    "window_7d_requests": 20
                },
                {
                    "account_id": "gemini-account",
                    "vm_id": "gemini-slot",
                    "today_cost": 200.0,
                    "today_requests": 20,
                    "window_7d_cost": 200.0,
                    "window_7d_tokens": 2000,
                    "window_7d_requests": 20
                }
            ],
            "lifetime_accounts": [
                {"account_id": "claude-account", "total_cost": 200.0, "total_tokens": 2000},
                {"account_id": "gemini-account", "total_cost": 200.0, "total_tokens": 2000}
            ]
        });
        let mut vms = [
            json!({
                "id": "claude-slot",
                "platform": "anthropic",
                "has_token": true,
                "account_uuid": "claude-account",
                "credential_lifecycle": {"requests": 20}
            }),
            json!({
                "id": "gemini-slot",
                "platform": "gemini",
                "has_token": true,
                "account_uuid": "gemini-account",
                "credential_lifecycle": {"requests": 20}
            }),
        ];
        stamp_vm_billing(&mut vms, Some(&billing), 0.0);
        let expected = json!({"cost": 200, "tokens": 2000, "requests": 20});
        assert_eq!(vms[0]["lifetime_usage"], expected);
        assert_eq!(vms[1]["lifetime_usage"], expected);

        let zero_windows = json!({
            "accounts": [
                {"account_id": "claude-account", "vm_id": "claude-slot"},
                {"account_id": "gemini-account", "vm_id": "gemini-slot"}
            ],
            "lifetime_accounts": [
                {"account_id": "claude-account", "total_cost": 200.0, "total_tokens": 2000},
                {"account_id": "gemini-account", "total_cost": 200.0, "total_tokens": 2000}
            ]
        });
        stamp_vm_billing(&mut vms, Some(&zero_windows), 0.0);
        assert_eq!(vms[0]["lifetime_usage"], expected);
        assert_eq!(vms[1]["lifetime_usage"], expected);
    }

    #[test]
    fn shared_codex_organization_keeps_slot_list_detail_and_dashboard_costs_separate() {
        let billing = json!({"accounts": [
            {"account_id": "shared-business", "vm_id": "vm-28", "today_cost": 397.4, "today_requests": 2933, "requests": 2933},
            {"account_id": "shared-business", "vm_id": "vm-29", "today_cost": 832.15, "today_requests": 8669, "requests": 8669},
            {"account_id": "shared-business", "vm_id": "vm-30", "today_cost": 422.19, "today_requests": 2534, "requests": 2534},
            {"account_id": "shared-business", "vm_id": "vm-31", "today_cost": 322.06, "today_requests": 2260, "requests": 2260}
        ]});
        let raw: Vec<Value> = ["vm-28", "vm-29", "vm-30", "vm-31"].into_iter().map(|id| json!({
            "id": id, "platform": "openai", "codex": {"has_access": true, "chatgpt_account_id": "shared-business"}
        })).collect();
        let inputs = ListInputs {
            account_snapshot: Some(json!({"accounts": [
                {"account_id": "vm-28", "vm_id": "vm-28", "last_probe": {"ok": true}}
            ]})),
            billing: Some(billing.clone()),
            ..Default::default()
        };
        let mut list: Vec<Value> = raw
            .iter()
            .map(|vm| super::super::summary::summarize_vm(vm, 0.0))
            .collect();
        let mut dashboard = list.clone();
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        for (i, expected) in [397.4, 832.15, 422.19, 322.06].into_iter().enumerate() {
            assert_eq!(
                list[i]["today_cost"],
                json!(expected),
                "slot list {}",
                raw[i]["id"]
            );
            assert_eq!(
                dashboard[i]["today_cost"],
                json!(expected),
                "dashboard {}",
                raw[i]["id"]
            );
            let detail = build_vm_detail(
                raw[i]["id"].as_str().unwrap(),
                Some(&raw[i]),
                &raw,
                &inputs,
                &DetailFacts::default(),
                "admin",
                None,
                false,
                0.0,
            )
            .unwrap();
            assert_eq!(
                detail["data"]["billing"]["today_cost"],
                json!(expected),
                "detail {}",
                raw[i]["id"]
            );
        }
        let total: f64 = list.iter().map(|v| v["today_cost"].as_f64().unwrap()).sum();
        assert!((total - 1973.8).abs() < 0.000001);
    }

    #[test]
    fn unused_codex_slot_does_not_inherit_a_sibling_or_previous_account_cost() {
        let billing = json!({"accounts": [
            {"account_id": "shared-business", "vm_id": "vm-29", "today_cost": 832.15, "today_requests": 8669},
            {"account_id": "previous-account", "vm_id": "vm-28", "today_cost": 100, "today_requests": 9000}
        ]});
        let mut list =
            [json!({"id": "vm-28", "platform": "openai", "org_uuid": "shared-business"})];
        let mut dashboard = list.clone();
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        assert_eq!(list[0]["today_cost"], 0);
        assert_eq!(dashboard[0]["today_cost"], 0);
    }

    #[test]
    fn exact_account_and_slot_beats_a_busier_previous_account_on_the_same_slot() {
        let billing = json!({"accounts": [
            {"account_id": "shared-business", "vm_id": "vm-28", "today_cost": 3, "today_requests": 1},
            {"account_id": "previous-account", "vm_id": "vm-28", "today_cost": 100, "today_requests": 9000},
            {"account_id": "shared-business", "vm_id": "vm-29", "today_cost": 832.15, "today_requests": 8669}
        ]});
        let vm = json!({"id": "vm-28", "platform": "openai", "org_uuid": "shared-business"});
        assert_eq!(
            lookup_billing(&index_billing_accounts(&billing), &vm).unwrap()["today_cost"],
            3
        );
        assert_eq!(
            crate::p10::dashboard::lookup_billing(
                &crate::p10::dashboard::index_billing(Some(&billing)),
                &vm
            )
            .unwrap()["today_cost"],
            3
        );
    }

    #[test]
    fn legacy_probe_and_live_header_keep_independent_clocks_and_billing_resets() {
        let acc = json!({"account_id":"a", "vm_id":"slot", "unified":{
            "quota_observed_at":{"official":{"5h":1800000002000_i64,"7d":1800000001000_i64}},
            "official":{"5h":{"utilization":0.55,"reset":"2027-01-15T10:00:00Z"},
                        "7d":{"utilization":1,"reset":"2027-01-16T11:00:00Z"}},
            "headers":{"5h":{"utilization":0.12,"sampled_at":1800000001000_i64,"reset":"2027-01-15T09:00:00Z"},
                       "7d":{"utilization":0,"sampled_at":1800000002000_i64,"reset":"2027-01-17T11:00:00Z"}}
        }});
        let now = 1_800_000_003_000.0;
        let quota = quota_from_account(Some(&acc), None, now);
        let windows = account_windows_for_billing(&[acc], &[], now);
        assert_eq!(quota["utilization_5h"], 0.55);
        assert_eq!(quota["utilization_7d"], 0);
        assert_eq!(windows[0]["reset_5h"], "2027-01-15T10:00:00Z");
        assert_eq!(windows[0]["reset_7d"], "2027-01-17T11:00:00Z");
    }

    #[test]
    fn list_detail_and_dashboard_agree_on_credential_and_account_totals() {
        let billing = json!({
            "lifetime_accounts": [
                {"account_id": "claude-account", "total_cost": 12.5, "total_tokens": 900},
                {"account_id": "openai:codex-account", "total_cost": 20.5, "total_tokens": 1000},
                {"account_id": "codex-account", "total_cost": 99, "total_tokens": 9999},
                {"account_id": "vm-01", "total_cost": 99, "total_tokens": 9999},
            ]
        });
        let inputs = ListInputs {
            billing: Some(billing.clone()),
            ..Default::default()
        };
        for (raw, archived) in [
            (
                json!({"id": "vm-01", "claude": {"has_access": true, "account_uuid": "claude-account"}}),
                json!({"cost": 12.5, "tokens": 900}),
            ),
            (
                json!({"id": "vm-01", "platform": "openai", "codex": {"has_access": true, "chatgpt_account_id": "codex-account"}}),
                json!({"cost": 20.5, "tokens": 1000}),
            ),
        ] {
            let codex = crate::handlers::slots::summary::is_codex_vm_val(&raw);
            let archived_or_zero = if codex {
                json!({"cost": 0, "tokens": 0})
            } else {
                archived.clone()
            };
            for (lifecycle, expected) in [
                (Value::Null, archived_or_zero.clone()),
                (
                    json!({"requests": 0, "total_cost": 0, "total_tokens": 0}),
                    {
                        let mut v = archived_or_zero.clone();
                        v["requests"] = 0.into();
                        v
                    },
                ),
                (
                    json!({"requests": 3, "total_cost": 0, "total_tokens": 0}),
                    {
                        let mut v = archived_or_zero.clone();
                        v["requests"] = 3.into();
                        v
                    },
                ),
                (
                    json!({"requests": 10, "total_cost": 0, "total_tokens": 500}),
                    {
                        let mut v = archived_or_zero.clone();
                        v["tokens"] = if codex { 500.into() } else { 900.into() };
                        v["requests"] = 10.into();
                        v
                    },
                ),
                (
                    json!({"total_cost": 2.5, "total_tokens": 180, "requests": 5, "load_source": "backfill"}),
                    if codex {
                        json!({"cost": 2.5, "tokens": 180, "requests": 5})
                    } else {
                        {
                            let mut v = archived.clone();
                            v["requests"] = 5.into();
                            v
                        }
                    },
                ),
                (
                    json!({"total_cost": 2.5, "total_tokens": 180, "requests": 5, "load_source": "traffic_auto_open"}),
                    if codex {
                        json!({"cost": 2.5, "tokens": 180, "requests": 5})
                    } else {
                        {
                            let mut v = archived.clone();
                            v["requests"] = 5.into();
                            v
                        }
                    },
                ),
                (
                    json!({"total_cost": 2.5, "total_tokens": 180, "requests": 5}),
                    if codex {
                        json!({"cost": 2.5, "tokens": 180, "requests": 5})
                    } else {
                        {
                            let mut v = archived.clone();
                            v["requests"] = 5.into();
                            v
                        }
                    },
                ),
                (
                    json!({"total_cost": 30, "total_tokens": 1500, "requests": 20, "load_source": "backfill"}),
                    json!({"cost": 30, "tokens": 1500, "requests": 20}),
                ),
            ] {
                let facts = DetailFacts {
                    lifecycle_detail: Some(json!({"credential_lifecycle": lifecycle})),
                    ..Default::default()
                };
                let detail = build_vm_detail(
                    "vm-01",
                    Some(&raw),
                    &[],
                    &inputs,
                    &facts,
                    "admin",
                    None,
                    true,
                    0.0,
                )
                .unwrap();
                let detail_vm = &detail["data"]["vm"];
                assert_eq!(detail_vm["lifetime_usage"], expected);

                let mut vm = detail_vm.clone();
                vm.as_object_mut().unwrap().remove("lifetime_usage");
                let mut list = [vm.clone()];
                let mut dashboard = [vm];
                stamp_vm_billing(&mut list, Some(&billing), 0.0);
                stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
                assert_eq!(list[0]["lifetime_usage"], expected);
                assert_eq!(dashboard[0]["lifetime_usage"], expected);
            }

            // The slot changed tenants: the archive holds the previous one's spend.
            let restarted = ListInputs {
                billing: Some(billing.clone()),
                billing_restarted: [("vm-01".to_owned(), None)].into(),
                ..Default::default()
            };
            for (lifecycle, expected) in [
                (Value::Null, json!({"cost": 0, "tokens": 0, "requests": 0})),
                (
                    json!({"requests": 0, "total_cost": 0, "total_tokens": 0}),
                    json!({"cost": 0, "tokens": 0, "requests": 0}),
                ),
                (
                    json!({"total_cost": 1.5, "total_tokens": 80, "requests": 2, "load_source": "traffic_auto_open"}),
                    json!({"cost": 1.5, "tokens": 80, "requests": 2}),
                ),
            ] {
                let facts = DetailFacts {
                    lifecycle_detail: Some(json!({"credential_lifecycle": lifecycle})),
                    ..Default::default()
                };
                let detail = build_vm_detail(
                    "vm-01",
                    Some(&raw),
                    &[],
                    &restarted,
                    &facts,
                    "user",
                    Some("b"),
                    true,
                    0.0,
                );
                // `raw` has no owner, so a tenant sees no lifecycle; the operator sees `lifecycle`.
                assert_eq!(
                    detail.unwrap()["data"]["vm"]["lifetime_usage"],
                    json!({"cost": 0, "tokens": 0, "requests": 0})
                );
                let detail = build_vm_detail(
                    "vm-01",
                    Some(&raw),
                    &[],
                    &restarted,
                    &facts,
                    "admin",
                    None,
                    true,
                    0.0,
                );
                let vm = detail.unwrap()["data"]["vm"].clone();
                assert_eq!(vm["lifetime_usage"], expected);
                let (mut list, mut dashboard) = ([vm.clone()], [vm]);
                stamp_vm_billing(&mut list, Some(&billing), 0.0);
                stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
                assert_eq!(list[0]["lifetime_usage"], expected);
                assert_eq!(dashboard[0]["lifetime_usage"], expected);
            }
        }
    }

    #[test]
    fn lifetime_usage_keeps_all_same_account_history_when_current_lifecycle_is_smaller() {
        let billing = json!({
            "accounts": [{
                "account_id": "claude-account",
                "vm_id": "slot-01",
                "today_cost": 312.4,
                "window_7d_cost": 1376.97,
                "window_7d_tokens": 90000,
                "today_requests": 22
            }],
            "lifetime_accounts": [{
                "account_id": "claude-account",
                "total_cost": 1728.63,
                "total_tokens": 125000
            }]
        });
        let raw = json!({
            "id": "slot-01",
            "platform": "anthropic",
            "claude": {"has_access": true, "account_uuid": "claude-account"}
        });
        let facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "current",
                    "credential_key": "claude-account",
                    "provider": "anthropic",
                    "requests": 5,
                    "total_tokens": 30000,
                    "total_cost": 405.80,
                    "actual_cost": 405.80
                }
            })),
            ..Default::default()
        };
        let inputs = ListInputs {
            billing: Some(billing.clone()),
            ..Default::default()
        };
        let detail = build_vm_detail(
            "slot-01",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            true,
            0.0,
        )
        .unwrap();
        let expected = json!({"cost": 1728.63, "tokens": 125000, "requests": 22});
        assert_eq!(detail["data"]["vm"]["lifetime_usage"], expected);

        let mut list = [detail["data"]["vm"].clone()];
        let mut dashboard = list.clone();
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        assert_eq!(list[0]["lifetime_usage"], expected);
        assert_eq!(dashboard[0]["lifetime_usage"], expected);
        assert!(
            list[0]["lifetime_usage"]["cost"].as_f64().unwrap()
                >= list[0]["window_7d_cost"].as_f64().unwrap()
        );
        assert!(
            list[0]["lifetime_usage"]["cost"].as_f64().unwrap()
                >= list[0]["today_cost"].as_f64().unwrap()
        );
        assert!(
            list[0]["lifetime_usage"]["tokens"].as_f64().unwrap()
                >= list[0]["window_7d_tokens"].as_f64().unwrap()
        );
        assert!(
            list[0]["lifetime_usage"]["requests"].as_f64().unwrap()
                >= list[0]["today_requests"].as_f64().unwrap()
        );
    }

    #[test]
    fn empty_slot_without_token_does_not_inherit_previous_billing_or_health() {
        let billing = json!({"accounts": [{
            "account_id": "previous-account",
            "vm_id": "vm-20",
            "today_cost": 50.0,
            "today_requests": 338,
            "total_cost": 384.17,
            "health_24h": [{"hour": "00:00", "ok": 505, "err": 1}]
        }]});
        let empty_vm = json!({"id": "vm-20", "platform": "openai", "has_token": false});
        assert!(lookup_billing(&index_billing_accounts(&billing), &empty_vm).is_none());
        assert!(
            crate::p10::dashboard::lookup_billing(
                &crate::p10::dashboard::index_billing(Some(&billing)),
                &empty_vm
            )
            .is_none()
        );
        let mut list = [empty_vm.clone()];
        let mut dashboard = [empty_vm];
        stamp_vm_billing(&mut list, Some(&billing), 0.0);
        stamp_vm_billing_pub(&mut dashboard, Some(&billing), &[], 0);
        for item in [&list[0], &dashboard[0]] {
            assert_eq!(item["today_cost"], 0);
            assert_eq!(item["today_requests"], 0);
            assert_eq!(item["total_cost"], 0);
            assert_eq!(item["health_24h"], Value::Null);
        }

        let bound_vm = json!({
            "id": "vm-20",
            "platform": "openai",
            "has_token": true,
            "org_uuid": "previous-account"
        });
        let billing_index = index_billing_accounts(&billing);
        let matched = lookup_billing(&billing_index, &bound_vm)
            .expect("bound slot must still match its own billing row");
        assert_eq!(matched["today_cost"], 50.0);
        assert_eq!(matched["today_requests"], 338);
    }

    #[test]
    fn unbound_slot_does_not_inherit_account_usage() {
        let mut vms = [json!({"platform": "openai", "org_uuid": "org", "has_token": false})];
        let billing =
            json!({"lifetime_accounts": [{"account_id": "openai:org", "total_cost": 25}]});
        stamp_vm_billing(&mut vms, Some(&billing), 0.0);
        assert_eq!(vms[0]["lifetime_usage"], json!({"cost": 0, "tokens": 0}));
        vms[0]["credential_lifecycle"] = json!({});
        stamp_vm_billing(&mut vms, Some(&billing), 0.0);
        assert_eq!(
            vms[0]["lifetime_usage"],
            json!({"cost": 0, "tokens": 0, "requests": 0})
        );
    }

    #[test]
    fn zero_cost_lifecycle_kept_when_account_has_no_archive_spend() {
        let mut vms = [json!({
            "id": "vm-01",
            "has_token": true,
            "account_uuid": "fresh-account",
            "credential_lifecycle": {"requests": 3, "total_cost": 0, "total_tokens": 0}
        })];
        let billing = json!({"lifetime_accounts": []});
        stamp_vm_billing(&mut vms, Some(&billing), 0.0);
        assert_eq!(
            vms[0]["lifetime_usage"],
            json!({"cost": 0, "tokens": 0, "requests": 3})
        );
    }

    #[test]
    fn codex_slot_uses_org_uuid_for_lookup_windows_and_detail_scope() {
        let billing = json!({
            "accounts": [
                {
                    "account_id": "acct-codex-7",
                    "vm_id": "",
                    "today_cost": 4.2,
                    "total_cost": 12.5,
                    "window_5h_cost": 4.2,
                    "window_7d_cost": 12.5,
                    "requests": 9
                }
            ]
        });
        let idx = index_billing_accounts(&billing);
        let dash_idx = crate::p10::dashboard::index_billing(Some(&billing));
        let codex_summary = json!({
            "id": "vm-07",
            "platform": "openai",
            "account_uuid": null,
            "org_uuid": "acct-codex-7",
            "codex_usage": {
                "quota": {
                    "reset_5h": "2026-12-20T05:00:00.000Z",
                    "reset_7d": "2026-12-26T00:00:00.000Z"
                }
            }
        });
        assert_eq!(
            lookup_billing(&idx, &codex_summary).and_then(|r| r.get("total_cost")),
            Some(&json!(12.5))
        );
        assert_eq!(
            crate::p10::dashboard::lookup_billing(&dash_idx, &codex_summary)
                .and_then(|r| r.get("total_cost")),
            Some(&json!(12.5))
        );

        // Claude slots must NOT match a billing row via `org_uuid`.
        let claude_summary = json!({
            "id": "vm-08",
            "platform": "anthropic",
            "account_uuid": null,
            "org_uuid": "acct-codex-7"
        });
        assert!(lookup_billing(&idx, &claude_summary).is_none());
        assert!(crate::p10::dashboard::lookup_billing(&dash_idx, &claude_summary).is_none());

        // `account_windows_for_billing` aligns Codex 5h/7d windows under `org_uuid`.
        let windows = account_windows_for_billing(&[], &[codex_summary], 0.0);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["account_id"], json!("acct-codex-7"));
        assert_eq!(windows[0]["vm_id"], json!("vm-07"));
        assert_eq!(windows[0]["reset_5h"], json!("2026-12-20T05:00:00.000Z"));
        assert_eq!(windows[0]["reset_7d"], json!("2026-12-26T00:00:00.000Z"));

        // `detail_billing_scope` resolves Codex `account_id` from `org_uuid`.
        let raw_codex = json!({
            "id": "vm-07",
            "platform": "openai",
            "codex": { "has_access": true, "chatgpt_account_id": "acct-codex-7" }
        });
        let scope = crate::handlers::slots::detail::detail_billing_scope(
            &raw_codex,
            &ListInputs {
                billing: Some(billing),
                ..Default::default()
            },
            &DetailFacts::default(),
            "admin",
            None,
            false,
            0.0,
        );
        assert_eq!(scope.account_id, Some(json!("acct-codex-7")));
        assert!(scope.has_cost);
    }
}
