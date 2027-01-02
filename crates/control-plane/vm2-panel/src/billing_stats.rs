use crate::usage::UsageDeps;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use vm2_store::jscompat_local::{iso_from_ms, number_value, to_js_string, to_number, truthy};

type Obj = Map<String, Value>;

mod cache_key;
mod query;

pub use cache_key::{cache_key, cache_key_at};
use query::cut_query;
pub(crate) use query::started_since_cond;
pub use query::{
    Bounds, OwnerCut, Params, Query, agg_rollup_query, health_query, rollup_query, select_query,
    sla_error_pred, sla_success_pred, text_bound_sql,
};

pub const WINDOW_5H_MS: i64 = 5 * 3_600_000;
pub const WINDOW_7D_MS: i64 = 7 * 24 * 3_600_000;
const ROLLUP_HOUR_MS: i64 = 3_600_000;
const DB_CREATED_AT_KEY: &str = "usage_logs_db_created_at";
const PRUNED_THROUGH_KEY: &str = "usage_logs_pruned_through";
pub const MAX_INLINE_ALIGNED_WINDOWS: usize = 250;
pub const SWR_NAMESPACE: &str = "billing-stats";
const FRESH_TTL_MS: i64 = 15_000;
const HARD_TTL_MS: i64 = 60_000;
const COVERAGE_META_TTL_MS: i64 = 60_000;
const SLOW_COMPUTE_MS: u128 = 1_000;

fn win_str(w: &Value, k: &str) -> String {
    match w.get(k) {
        Some(v) if truthy(v) => to_js_string(v),
        _ => String::new(),
    }
}

pub fn extra_window_since(reset: Option<&Value>, duration_ms: i64, now: i64) -> Option<i64> {
    let r = crate::handlers::slots::quota::parse_reset_ms(reset);
    if !r.is_finite() || duration_ms <= 0 {
        return None;
    }
    let r = r as i64;
    Some(if r > now { r - duration_ms } else { r })
}

fn iso(ms: i64) -> String {
    iso_from_ms(ms)
}

fn parse_iso(s: &str) -> Option<i64> {
    vm2_store::jscompat_local::parse_date_ms(s)
}

async fn run<C: deadpool_postgres::GenericClient>(c: &C, q: &Query) -> Result<Vec<Value>, String> {
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = q
        .params
        .0
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let rows = c
        .query(&text_bound_sql(&q.sql), &refs)
        .await
        .map_err(|e| e.to_string())?;
    Ok(crate::pgrow::rows_json(&rows))
}

/// Runs under a savepoint so a missing rollup table does not abort the outer transaction.
async fn rollup_state(
    c: &mut deadpool_postgres::Transaction<'_>,
) -> Result<Option<crate::aggregator::RollupState>, String> {
    let sp = c
        .savepoint("rollup_state")
        .await
        .map_err(|e| e.to_string())?;
    let state = crate::aggregator::read_rollup_state(&sp).await;
    if state.is_some() {
        sp.commit().await.map_err(|e| e.to_string())?;
    } else {
        sp.rollback().await.map_err(|e| e.to_string())?;
    }
    Ok(state)
}

fn jn(x: f64) -> Value {
    number_value(x)
}

fn num_or0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(x),
        _ => 0.0,
    }
}

fn num_or0_after(v: Option<&Value>) -> f64 {
    let x = match v {
        None => f64::NAN,
        Some(x) => to_number(x),
    };
    if x.is_nan() || x == 0.0 { 0.0 } else { x }
}

fn pos(v: Option<&Value>) -> f64 {
    let x = match v {
        None => f64::NAN,
        Some(x) => to_number(x),
    };
    if x.is_finite() && x > 0.0 { x } else { 0.0 }
}

fn round8(v: f64) -> f64 {
    vm2_sched_helpers::dataplane::round8(v)
}

const COUNT_KEYS: [&str; 7] = [
    "requests",
    "success",
    "errors",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
];
const COST_KEYS: [&str; 5] = [
    "input_cost",
    "output_cost",
    "cache_read_cost",
    "cache_creation_cost",
    "total_cost",
];

fn empty_cost_bucket() -> Obj {
    let mut m = Obj::new();
    for k in COUNT_KEYS.iter().chain(COST_KEYS.iter()) {
        m.insert((*k).into(), json!(0));
    }
    m
}

fn empty_with_unpriced() -> Obj {
    let mut m = empty_cost_bucket();
    m.insert("unpriced".into(), json!(0));
    m
}

fn sum_cost_buckets(rows: &[&Obj]) -> Obj {
    let mut counts = [0f64; 7];
    let mut costs = [0f64; 5];
    for r in rows {
        for (i, k) in COUNT_KEYS.iter().enumerate() {
            counts[i] += pos(r.get(*k));
        }
        for (i, k) in COST_KEYS.iter().enumerate() {
            costs[i] = round8(costs[i] + pos(r.get(*k)));
        }
    }
    let mut m = Obj::new();
    for (i, k) in COUNT_KEYS.iter().enumerate() {
        m.insert((*k).into(), jn(counts[i]));
    }
    for (i, k) in COST_KEYS.iter().enumerate() {
        m.insert((*k).into(), jn(costs[i]));
    }
    let prompt = rows
        .iter()
        .fold(0f64, |s, r| s + num_or0_after(r.get("prompt_tokens")));
    m.insert("prompt_tokens".into(), jn(prompt));
    m
}

fn spread(mut a: Obj, b: Obj) -> Obj {
    for (k, v) in b {
        a.insert(k, v);
    }
    a
}

fn with_hit_stats(bucket: Obj) -> Obj {
    let stats = crate::p10::dashboard::cache_hit_stats(&Value::Object(bucket.clone()));
    spread(bucket, stats)
}

fn read_rollup_bucket(row: &Value, prefix: &str, round: bool, empty_wo: bool) -> Obj {
    let g = |k: &str| row.get(format!("{prefix}_{k}"));
    let requests = num_or0(g("requests"));
    if empty_wo && requests == 0.0 {
        return empty_with_unpriced();
    }
    let cost = |k: &str| {
        let n = num_or0(g(k));
        if round { round8(n) } else { n }
    };
    let mut m = Obj::new();
    m.insert("requests".into(), jn(requests));
    for k in [
        "success",
        "errors",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "prompt_tokens",
    ] {
        m.insert(k.into(), jn(num_or0(g(k))));
    }
    for k in COST_KEYS {
        m.insert(k.into(), jn(cost(k)));
    }
    m.insert("unpriced".into(), jn(num_or0(g("unpriced"))));
    m
}

fn merge_pair(a: Option<Obj>, b: Obj, round: bool, empty_wo: bool) -> Obj {
    let Some(a) = a else { return b };
    let requests = num_or0(a.get("requests")) + num_or0(b.get("requests"));
    if empty_wo && requests == 0.0 {
        return empty_with_unpriced();
    }
    let unpriced = num_or0(a.get("unpriced")) + num_or0(b.get("unpriced"));
    let mut merged = sum_cost_buckets(&[&a, &b]);
    merged.insert("unpriced".into(), jn(unpriced));
    if round {
        for k in COST_KEYS {
            let v = num_or0(merged.get(k));
            merged.insert(k.into(), jn(round8(v)));
        }
    }
    merged
}

fn total_tokens(r: &Obj) -> f64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .fold(0f64, |s, k| s + num_or0_after(r.get(*k)))
}

fn key_of(account_id: &Value, vm_id: &Value) -> String {
    let acc = to_js_string(account_id);
    let vm = if truthy(vm_id) {
        to_js_string(vm_id)
    } else {
        String::new()
    };
    format!("{acc}\0{vm}")
}

fn resolve_window<'a>(windows: &'a [Value], row: &Obj) -> Option<&'a Value> {
    let null = Value::Null;
    let acc = row.get("account_id").unwrap_or(&null);
    let vm = row.get("vm_id").filter(|v| truthy(v)).unwrap_or(&null);
    let w_vm = |w: &Value| {
        w.get("vm_id")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null)
    };
    windows
        .iter()
        .find(|w| w.get("account_id").unwrap_or(&null) == acc && &w_vm(w) == vm)
        .or_else(|| {
            windows.iter().find(|w| {
                w.get("account_id").is_some_and(truthy) && w.get("account_id") == Some(acc)
            })
        })
        .or_else(|| {
            windows
                .iter()
                .find(|w| w.get("vm_id").is_some_and(truthy) && w.get("vm_id") == row.get("vm_id"))
        })
}

pub fn shanghai_day_start_iso(now: i64) -> String {
    const OFF: i64 = 8 * 3_600_000;
    const DAY: i64 = 86_400_000;
    iso((now + OFF).div_euclid(DAY) * DAY - OFF)
}

type UnpackedRow = (Value, Option<(f64, f64, f64)>, Obj);

struct Unpacked {
    all_rows: Vec<UnpackedRow>,
    today: Vec<Obj>,
    five: indexmap::IndexMap<String, Obj>,
    seven: indexmap::IndexMap<String, Obj>,
    fable: Option<indexmap::IndexMap<String, Obj>>,
    w5_fallback: Option<Obj>,
    w7_fallback: Option<Obj>,
}

fn unpack(rows: &[Value], aligned: bool, want_fable: bool) -> Unpacked {
    let mut all_rows = Vec::new();
    let mut today: indexmap::IndexMap<String, Obj> = indexmap::IndexMap::new();
    let mut five: indexmap::IndexMap<String, Obj> = indexmap::IndexMap::new();
    let mut seven: indexmap::IndexMap<String, Obj> = indexmap::IndexMap::new();
    let mut fable: Option<indexmap::IndexMap<String, Obj>> =
        want_fable.then(indexmap::IndexMap::new);
    for r in rows {
        let acc = r.get("account_id").cloned().unwrap_or(Value::Null);
        let vm = r
            .get("vm_id")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null);
        let mut base = Obj::new();
        base.insert("account_id".into(), acc.clone());
        base.insert("vm_id".into(), vm.clone());
        let key = key_of(&acc, &vm);
        let mut all = base.clone();
        all.insert(
            "lifetime_account_id".into(),
            r.get("lifetime_account_id").cloned().unwrap_or(Value::Null),
        );
        let all = spread(all, read_rollup_bucket(r, "all", false, false));
        let lifetime = all
            .get("lifetime_account_id")
            .cloned()
            .unwrap_or(Value::Null);
        let mut row = all;
        row.shift_remove("lifetime_account_id");
        let lifetime_split = r
            .get("lifetime_requests")
            .filter(|v| !v.is_null())
            .map(|_| {
                (
                    num_or0(r.get("lifetime_requests")),
                    num_or0_after(r.get("lifetime_total_cost")),
                    num_or0_after(r.get("lifetime_total_tokens")),
                )
            });
        all_rows.push((lifetime, lifetime_split, row));

        let t = read_rollup_bucket(r, "today", false, false);
        if num_or0(t.get("requests")) > 0.0 {
            let next = match today.get(&key) {
                Some(prev) => spread(
                    base.clone(),
                    merge_pair(Some(prev.clone()), t, false, false),
                ),
                None => spread(base.clone(), t),
            };
            today.insert(key.clone(), next);
        }
        let w5 = read_rollup_bucket(r, "w5", aligned, aligned);
        let m5 = merge_pair(five.get(&key).cloned(), w5, aligned, aligned);
        five.insert(key.clone(), m5);
        let w7 = read_rollup_bucket(r, "w7", aligned, aligned);
        let m7 = merge_pair(seven.get(&key).cloned(), w7, aligned, aligned);
        seven.insert(key.clone(), m7);
        if let Some(fm) = fable.as_mut() {
            let mut prev = fm.get(&key).cloned().unwrap_or_else(|| {
                let mut m = Obj::new();
                for k in [
                    "requests",
                    "input_tokens",
                    "output_tokens",
                    "cache_read_tokens",
                    "cache_creation_tokens",
                    "total_cost",
                    "unpriced",
                ] {
                    m.insert(k.into(), json!(0));
                }
                m
            });
            for (k, col) in [
                ("requests", "wf_requests"),
                ("input_tokens", "wf_input_tokens"),
                ("output_tokens", "wf_output_tokens"),
                ("cache_read_tokens", "wf_cache_read_tokens"),
                ("cache_creation_tokens", "wf_cache_creation_tokens"),
            ] {
                let v = num_or0(prev.get(k)) + num_or0(r.get(col));
                prev.insert(k.into(), jn(v));
            }
            let tc = round8(num_or0(prev.get("total_cost")) + num_or0(r.get("wf_total_cost")));
            prev.insert("total_cost".into(), jn(tc));
            let u = num_or0(prev.get("unpriced")) + num_or0(r.get("wf_unpriced"));
            prev.insert("unpriced".into(), jn(u));
            fm.insert(key.clone(), prev);
        }
    }
    let (w5_fallback, w7_fallback) = if aligned {
        (None, None)
    } else {
        let f: Vec<&Obj> = five.values().collect();
        let s: Vec<&Obj> = seven.values().collect();
        (
            Some(with_hit_stats(sum_cost_buckets(&f))),
            Some(with_hit_stats(sum_cost_buckets(&s))),
        )
    };
    Unpacked {
        all_rows,
        today: today.into_values().collect(),
        five,
        seven,
        fable,
        w5_fallback,
        w7_fallback,
    }
}

fn fold_health_rows(mut rows: Vec<Value>, slots: &[(String, String)]) -> Vec<Value> {
    if slots.is_empty() {
        return rows;
    }
    let mut by_vm: HashMap<&str, &str> = HashMap::new();
    for (vm, acc) in slots {
        if !vm.is_empty() && !acc.is_empty() && vm != acc {
            by_vm.entry(vm.as_str()).or_insert(acc.as_str());
        }
    }
    for row in &mut rows {
        let Some(vm) = row.get("vm_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(acc) = by_vm.get(vm).copied() else {
            continue;
        };
        if row.get("account_id").and_then(Value::as_str) == Some(vm) {
            row["account_id"] = Value::String(acc.to_owned());
        }
    }
    rows
}

fn format_health(rows: &[Value], slots: i64) -> HashMap<String, Vec<[f64; 2]>> {
    let mut out: HashMap<String, Vec<[f64; 2]>> = HashMap::new();
    for row in rows {
        let ok = num_or0(row.get("success"));
        let err = num_or0(row.get("errors"));
        if ok == 0.0 && err == 0.0 {
            continue;
        }
        let i = match row.get("slot_idx") {
            Some(v) if !v.is_null() && v != &Value::String(String::new()) => {
                let x = to_number(v);
                if x.fract() != 0.0 || !x.is_finite() || x < 0.0 || x >= slots as f64 {
                    continue;
                }
                x as usize
            }
            _ => continue,
        };
        let key = key_of(
            row.get("account_id").unwrap_or(&Value::Null),
            row.get("vm_id").unwrap_or(&Value::Null),
        );
        let b = out
            .entry(key)
            .or_insert_with(|| vec![[0.0, 0.0]; slots as usize]);
        b[i][0] += ok;
        b[i][1] += err;
    }
    out
}

pub struct Assemble<'a> {
    pub windows: &'a [Value],
    pub now: i64,
    pub today_start: &'a str,
    pub five_h_start: &'a str,
    pub seven_d_start: &'a str,
    pub lifetime_rows: Vec<Value>,
    pub coverage: Option<String>,
}

fn assemble(a: Assemble<'_>, u: Unpacked, health: HashMap<String, Vec<[f64; 2]>>) -> Value {
    let aligned = !a.windows.is_empty();
    let mut by_slot: indexmap::IndexMap<String, Obj> = indexmap::IndexMap::new();
    let mut lifetime: indexmap::IndexMap<String, Obj> = indexmap::IndexMap::new();
    for row in &a.lifetime_rows {
        if let Value::Object(m) = row {
            lifetime.insert(
                to_js_string(m.get("account_id").unwrap_or(&Value::Null)),
                m.clone(),
            );
        }
    }
    for (lid, lifetime_split, row) in u.all_rows {
        let include_life = match lifetime_split {
            Some((reqs, _, _)) => reqs > 0.0,
            None => true,
        };
        if truthy(&lid) && include_life {
            let id = to_js_string(&lid);
            let prev = lifetime.get(&id);
            let pc = prev
                .map(|p| num_or_0_js(p.get("total_cost")))
                .unwrap_or(0.0);
            let pt = prev
                .map(|p| num_or_0_js(p.get("total_tokens")))
                .unwrap_or(0.0);
            let (add_cost, add_tokens) = match lifetime_split {
                Some((_, lc, lt)) => (lc, lt),
                None => (num_or0_after(row.get("total_cost")), total_tokens(&row)),
            };
            let mut m = Obj::new();
            m.insert("account_id".into(), lid.clone());
            m.insert("total_cost".into(), jn(pc + add_cost));
            m.insert("total_tokens".into(), jn(pt + add_tokens));
            lifetime.insert(id, m);
        }
        if lifetime_split.is_some()
            && num_or0(row.get("requests")) <= 0.0
            && num_or0_after(row.get("total_cost")) == 0.0
        {
            continue;
        }
        let key = key_of(
            row.get("account_id").unwrap_or(&Value::Null),
            row.get("vm_id").unwrap_or(&Value::Null),
        );
        match by_slot.get(&key) {
            None => {
                by_slot.insert(key, row);
            }
            Some(prev) => {
                let mut m = Obj::new();
                m.insert(
                    "account_id".into(),
                    row.get("account_id").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "vm_id".into(),
                    row.get("vm_id").cloned().unwrap_or(Value::Null),
                );
                let unpriced =
                    num_or0_after(prev.get("unpriced")) + num_or0_after(row.get("unpriced"));
                let m = spread(m, sum_cost_buckets(&[prev, &row]));
                let mut m = m;
                m.insert("unpriced".into(), jn(unpriced));
                by_slot.insert(key, m);
            }
        }
    }
    let mut accounts_total: Vec<Obj> = by_slot.into_values().collect();
    accounts_total.sort_by(|l, r| {
        let d = num_or0_after(r.get("total_cost")) - num_or0_after(l.get("total_cost"));
        d.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    let total_refs: Vec<&Obj> = accounts_total.iter().collect();
    let today_refs: Vec<&Obj> = u.today.iter().collect();
    let total = with_hit_stats(sum_cost_buckets(&total_refs));
    let today = with_hit_stats(sum_cost_buckets(&today_refs));
    let today_by_id: HashMap<String, &Obj> = u
        .today
        .iter()
        .map(|t| {
            (
                key_of(
                    t.get("account_id").unwrap_or(&Value::Null),
                    t.get("vm_id").unwrap_or(&Value::Null),
                ),
                t,
            )
        })
        .collect();
    let five_ms = parse_iso(a.five_h_start).unwrap_or(0);
    let seven_ms = parse_iso(a.seven_d_start).unwrap_or(0);
    let mut accounts: Vec<Obj> = Vec::with_capacity(accounts_total.len());
    for acc in accounts_total {
        let k = key_of(
            acc.get("account_id").unwrap_or(&Value::Null),
            acc.get("vm_id").unwrap_or(&Value::Null),
        );
        let t = today_by_id
            .get(&k)
            .map(|t| (*t).clone())
            .unwrap_or_else(empty_cost_bucket);
        let win = if aligned {
            resolve_window(a.windows, &acc)
        } else {
            None
        };
        let since5 = aligned.then(|| {
            extra_window_since(win.and_then(|w| w.get("reset_5h")), WINDOW_5H_MS, a.now)
                .unwrap_or(five_ms)
        });
        let since7 = aligned.then(|| {
            extra_window_since(win.and_then(|w| w.get("reset_7d")), WINDOW_7D_MS, a.now)
                .unwrap_or(seven_ms)
        });
        let w = if aligned {
            u.five.get(&k).cloned().unwrap_or_else(empty_with_unpriced)
        } else {
            u.five.get(&k).cloned().unwrap_or_else(empty_cost_bucket)
        };
        let w7 = if aligned {
            u.seven.get(&k).cloned().unwrap_or_else(empty_with_unpriced)
        } else {
            u.seven.get(&k).cloned().unwrap_or_else(empty_cost_bucket)
        };
        let mut window_fable = Value::Null;
        if aligned && let Some(oi) = win.and_then(|w| w.get("reset_7d_oi")).filter(|v| truthy(v)) {
            let since_f = extra_window_since(Some(oi), WINDOW_7D_MS, a.now).unwrap_or(seven_ms);
            let f = u
                .fable
                .as_ref()
                .and_then(|m| m.get(&k).cloned())
                .unwrap_or_else(empty_with_unpriced);
            window_fable = json!({
                "cost": jn(num_or0(f.get("total_cost"))),
                "tokens": jn(total_tokens(&f)),
                "requests": jn(num_or0(f.get("requests"))),
                "unpriced": jn(num_or0(f.get("unpriced"))),
                "start": iso(since_f),
            });
        }
        let g = |o: &Obj, key: &str| num_or0(o.get(key));
        let mut m = acc.clone();
        m.insert("today".into(), Value::Object(t.clone()));
        m.insert("window_5h".into(), Value::Object(w.clone()));
        m.insert("window_7d".into(), Value::Object(w7.clone()));
        let fields: Vec<(&str, Value)> = vec![
            ("today_cost", jn(g(&t, "total_cost"))),
            ("today_requests", jn(g(&t, "requests"))),
            ("today_input_tokens", jn(g(&t, "input_tokens"))),
            ("today_output_tokens", jn(g(&t, "output_tokens"))),
            ("today_cache_read_tokens", jn(g(&t, "cache_read_tokens"))),
            (
                "today_cache_creation_tokens",
                jn(g(&t, "cache_creation_tokens")),
            ),
            ("today_input_cost", jn(g(&t, "input_cost"))),
            ("today_output_cost", jn(g(&t, "output_cost"))),
            (
                "today_cache_cost",
                jn(g(&t, "cache_read_cost") + g(&t, "cache_creation_cost")),
            ),
            ("window_5h_cost", jn(g(&w, "total_cost"))),
            ("window_5h_requests", jn(g(&w, "requests"))),
            ("window_5h_tokens", jn(total_tokens(&w))),
            ("window_5h_unpriced", jn(g(&w, "unpriced"))),
            ("window_5h_input_tokens", jn(g(&w, "input_tokens"))),
            ("window_5h_output_tokens", jn(g(&w, "output_tokens"))),
            (
                "window_5h_cache_read_tokens",
                jn(g(&w, "cache_read_tokens")),
            ),
            (
                "window_5h_cache_creation_tokens",
                jn(g(&w, "cache_creation_tokens")),
            ),
            ("window_5h_input_cost", jn(g(&w, "input_cost"))),
            ("window_5h_output_cost", jn(g(&w, "output_cost"))),
            (
                "window_5h_cache_cost",
                jn(g(&w, "cache_read_cost") + g(&w, "cache_creation_cost")),
            ),
            (
                "window_5h_start",
                Value::String(match since5 {
                    Some(s) => iso(s),
                    None => a.five_h_start.to_owned(),
                }),
            ),
            ("window_7d_cost", jn(g(&w7, "total_cost"))),
            ("window_7d_requests", jn(g(&w7, "requests"))),
            ("window_7d_success", jn(g(&w7, "success"))),
            ("window_7d_errors", jn(g(&w7, "errors"))),
            ("window_7d_tokens", jn(total_tokens(&w7))),
            ("window_7d_unpriced", jn(g(&w7, "unpriced"))),
            (
                "window_7d_start",
                Value::String(match since7 {
                    Some(s) => iso(s),
                    None => a.seven_d_start.to_owned(),
                }),
            ),
        ];
        for (key, v) in fields {
            m.insert(key.into(), v);
        }
        m.insert("window_fable".into(), window_fable);
        m.insert(
            "health_24h".into(),
            match health.get(&k) {
                Some(b) => Value::Array(
                    b.iter()
                        .map(|[o, e]| Value::Array(vec![jn(*o), jn(*e)]))
                        .collect(),
                ),
                None => Value::Null,
            },
        );
        accounts.push(m);
    }
    let (window5h, window7d) = if aligned {
        let w5: Vec<&Obj> = accounts
            .iter()
            .filter_map(|a| a.get("window_5h").and_then(Value::as_object))
            .collect();
        let w7: Vec<&Obj> = accounts
            .iter()
            .filter_map(|a| a.get("window_7d").and_then(Value::as_object))
            .collect();
        (
            Value::Object(with_hit_stats(sum_cost_buckets(&w5))),
            Value::Object(with_hit_stats(sum_cost_buckets(&w7))),
        )
    } else {
        (
            u.w5_fallback.map(Value::Object).unwrap_or(Value::Null),
            u.w7_fallback.map(Value::Object).unwrap_or(Value::Null),
        )
    };
    let min_start = |field: &str, init: &str| -> String {
        let mut min = init.to_owned();
        for acc in &accounts {
            let s = acc.get(field).and_then(Value::as_str).unwrap_or("");
            if min.is_empty() || s < min.as_str() {
                min = s.to_owned();
            }
        }
        min
    };
    let (w5_start, w7_start) = if aligned {
        (
            min_start("window_5h_start", a.five_h_start),
            min_start("window_7d_start", a.seven_d_start),
        )
    } else {
        (a.five_h_start.to_owned(), a.seven_d_start.to_owned())
    };
    let mut out = Obj::new();
    out.insert("source".into(), json!("anthropic-official"));
    out.insert("currency".into(), json!("USD"));
    out.insert("today_start".into(), json!(a.today_start));
    out.insert(
        "log_coverage_start".into(),
        a.coverage.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("window_5h_start".into(), json!(w5_start));
    out.insert("window_7d_start".into(), json!(w7_start));
    out.insert("today".into(), Value::Object(today));
    out.insert("window_5h".into(), window5h);
    out.insert("window_7d".into(), window7d);
    out.insert("total".into(), Value::Object(total));
    out.insert(
        "accounts".into(),
        Value::Array(accounts.into_iter().map(Value::Object).collect()),
    );
    out.insert(
        "lifetime_accounts".into(),
        Value::Array(lifetime.into_values().map(Value::Object).collect()),
    );
    Value::Object(out)
}

fn num_or_0_js(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(x),
        _ => 0.0,
    }
}

#[derive(Default, Clone)]
struct CoverageMeta {
    schema_row: Option<Option<String>>,
    origin_row: Option<String>,
    pruned_row: Option<String>,
    fetched_at: i64,
}

type Flight = Shared<BoxFuture<'static, Result<Arc<Value>, String>>>;

pub type SlotAccountsFn = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

#[derive(Default)]
struct SlotAccountsCache {
    generation: u64,
    entry: Option<(i64, SlotAccounts)>,
}

pub struct BillingStats {
    pub usage: Arc<UsageDeps>,
    meta: parking_lot::Mutex<(CoverageMeta, u64)>,
    inflight: parking_lot::Mutex<HashMap<String, (u64, Flight)>>,
    flight_seq: std::sync::atomic::AtomicU64,
    slot_accounts: std::sync::OnceLock<SlotAccountsFn>,
    /// Generation guard prevents a pre-invalidation scan from backfilling stale slot bindings.
    slot_accounts_cache: parking_lot::Mutex<SlotAccountsCache>,
}

const SLOT_ACCOUNTS_TTL_MS: i64 = 5_000;

type SlotAccounts = Arc<Vec<(String, String)>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotFold {
    Slots,
    None,
}

struct InflightGuard {
    stats: Arc<BillingStats>,
    key: String,
    seq: u64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut g = self.stats.inflight.lock();
        if g.get(&self.key).is_some_and(|(s, _)| *s == self.seq) {
            g.remove(&self.key);
        }
    }
}

impl BillingStats {
    pub fn new(usage: Arc<UsageDeps>) -> Arc<Self> {
        Arc::new(Self {
            usage,
            meta: parking_lot::Mutex::new((CoverageMeta::default(), 0)),
            inflight: parking_lot::Mutex::new(HashMap::new()),
            flight_seq: std::sync::atomic::AtomicU64::new(0),
            slot_accounts: std::sync::OnceLock::new(),
            slot_accounts_cache: parking_lot::Mutex::new(SlotAccountsCache::default()),
        })
    }

    async fn slot_accounts(&self, now: i64, bypass: bool) -> SlotAccounts {
        let Some(f) = self.slot_accounts.get().cloned() else {
            return Arc::default();
        };
        let start_gen = {
            let g = self.slot_accounts_cache.lock();
            if !bypass
                && let Some((at, v)) = g.entry.as_ref()
                && (0..SLOT_ACCOUNTS_TTL_MS).contains(&(now - at))
            {
                return v.clone();
            }
            g.generation
        };
        let v = Arc::new(
            tokio::task::spawn_blocking(move || f())
                .await
                .unwrap_or_default(),
        );
        let mut g = self.slot_accounts_cache.lock();
        if g.generation == start_gen {
            g.entry = Some((now, v.clone()));
        }
        v
    }

    pub fn set_slot_accounts(&self, f: SlotAccountsFn) {
        let _ = self.slot_accounts.set(f);
    }

    pub fn invalidate_slot_accounts(&self) {
        let mut g = self.slot_accounts_cache.lock();
        g.entry = None;
        g.generation = g.generation.wrapping_add(1);
    }

    pub fn invalidate_slot_bindings(&self) {
        self.invalidate_slot_accounts();
        self.usage.cache.invalidate_namespace(SWR_NAMESPACE);
    }

    pub fn invalidate(&self) {
        self.invalidate_slot_accounts();
        let mut g = self.meta.lock();
        g.0 = CoverageMeta::default();
        g.1 += 1;
        for ns in [
            SWR_NAMESPACE,
            "panel",
            "stats",
            "stats-filtered",
            "overview",
            "logs-summary",
        ] {
            self.usage.cache.invalidate_namespace(ns);
        }
    }

    pub async fn get(
        self: &Arc<Self>,
        windows: &[Value],
        bypass: bool,
    ) -> Result<Arc<Value>, String> {
        self.get_with(windows, bypass, SlotFold::Slots).await
    }

    /// Skips the slot->account fold so non-slot callers (e.g. `/gemini`) avoid scanning Claude `cli-home` files.
    pub async fn get_rolling_unfolded(
        self: &Arc<Self>,
        bypass: bool,
    ) -> Result<Arc<Value>, String> {
        self.get_with(&[], bypass, SlotFold::None).await
    }

    async fn get_with(
        self: &Arc<Self>,
        windows: &[Value],
        bypass: bool,
        fold: SlotFold,
    ) -> Result<Arc<Value>, String> {
        let now = self.usage.store.now_ms();
        let wins: Arc<Vec<Value>> = Arc::new(windows.to_vec());
        let base_key = cache_key_at(windows, now);
        let key = match fold {
            SlotFold::Slots => base_key,
            SlotFold::None => format!("{base_key}|unfolded"),
        };
        let me = self.clone();
        let flight_key = key.clone();
        let loader: crate::swr::Loader = Arc::new(move || {
            let (me, wins, k) = (me.clone(), wins.clone(), flight_key.clone());
            async move {
                me.singleflight(&k, wins, now, bypass, fold)
                    .await
                    .map(|v| (*v).clone())
            }
            .boxed()
        });
        let params = json!({ "ep": SWR_NAMESPACE, "scope": "pg", "winKey": key });
        let entry = self
            .usage
            .cache
            .swr(
                SWR_NAMESPACE,
                &params,
                loader,
                FRESH_TTL_MS,
                HARD_TTL_MS,
                bypass,
            )
            .await?;
        Ok(entry.value)
    }

    pub async fn get_since_owner_change(
        self: &Arc<Self>,
        windows: &[Value],
        mut cuts: Vec<OwnerCut>,
        bypass: bool,
    ) -> Result<Arc<Value>, String> {
        cuts.sort_by(|a, b| a.vm.cmp(&b.vm));
        let now = self.usage.store.now_ms();
        let params = json!({
            "ep": "billing-stats-since-owner-change",
            "scope": "pg",
            "winKey": cache_key_at(windows, now),
            "cuts": cuts.iter().map(|c| json!([c.vm, c.since_ms])).collect::<Vec<_>>(),
        });
        let (me, wins, cuts) = (self.clone(), Arc::new(windows.to_vec()), Arc::new(cuts));
        let loader: crate::swr::Loader = Arc::new(move || {
            let (me, wins, cuts) = (me.clone(), wins.clone(), cuts.clone());
            async move {
                me.compute_since_owner_change(&wins, &cuts, now, bypass)
                    .await
            }
            .boxed()
        });
        let entry = self
            .usage
            .cache
            .swr(
                SWR_NAMESPACE,
                &params,
                loader,
                FRESH_TTL_MS,
                HARD_TTL_MS,
                bypass,
            )
            .await?;
        Ok(entry.value)
    }

    async fn compute_since_owner_change(
        &self,
        windows: &[Value],
        cuts: &[OwnerCut],
        now: i64,
        bypass: bool,
    ) -> Result<Value, String> {
        let today_start = shanghai_day_start_iso(now);
        let five_h_start = iso(now - WINDOW_5H_MS);
        let seven_d_start = iso(now - WINDOW_7D_MS);
        let mut slot_accounts = (*self.slot_accounts(now, bypass).await).clone();
        slot_accounts.retain(|(vm, _)| cuts.iter().any(|c| c.vm == *vm));
        let b = Bounds {
            windows,
            today_start: &today_start,
            five_h_start: &five_h_start,
            seven_d_start: &seven_d_start,
            now,
            slot_accounts: &slot_accounts,
            cut: true,
        };
        let mut conn = self
            .usage
            .store
            .db()
            .heavy()
            .await
            .map_err(|e| e.to_string())?;
        let mut c = conn
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| e.to_string())?;
        c.batch_execute("SET LOCAL jit = off")
            .await
            .map_err(|e| e.to_string())?;
        let state = rollup_state(&mut c).await?;
        let pruned = state.as_ref().and_then(|s| s.pruned_through_ms);
        let q = cut_query(select_query(&b, state.as_ref()), cuts, pruned);
        let raw = run(&c, &q).await?;
        let hq = cut_query(health_query(now, 48, 30).0, cuts, None);
        let health_rows = fold_health_rows(run(&c, &hq).await?, &slot_accounts);
        c.commit().await.map_err(|e| e.to_string())?;
        let mut out = assemble(
            Assemble {
                windows,
                now,
                today_start: &today_start,
                five_h_start: &five_h_start,
                seven_d_start: &seven_d_start,
                lifetime_rows: Vec::new(),
                coverage: None,
            },
            unpack(&raw, !windows.is_empty(), q.want_fable),
            format_health(&health_rows, 48),
        );
        Ok(json!({ "accounts": out["accounts"].take() }))
    }

    async fn singleflight(
        self: &Arc<Self>,
        key: &str,
        windows: Arc<Vec<Value>>,
        now: i64,
        bypass: bool,
        fold: SlotFold,
    ) -> Result<Arc<Value>, String> {
        let fut = {
            let mut g = self.inflight.lock();
            if !bypass && let Some((_, f)) = g.get(key) {
                f.clone()
            } else {
                let seq = self
                    .flight_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                let me = self.clone();
                let k = key.to_owned();
                // Run on a detached task so a dropped caller never leaves a lazy `Shared` future holding PG connections;
                // registered under `g` first so `InflightGuard` always cleans up on exit or panic.
                let task = crate::swr::spawn_load(async move {
                    let _guard = InflightGuard {
                        stats: me.clone(),
                        key: k,
                        seq,
                    };
                    me.compute_with(&windows, now, bypass, fold)
                        .await
                        .map(Arc::new)
                });
                let f: Flight = async move {
                    match task.await {
                        Ok(r) => r,
                        Err(e) => Err(format!("billing stats task failed: {e}")),
                    }
                }
                .boxed()
                .shared();
                g.insert(key.to_owned(), (seq, f.clone()));
                f
            }
        };
        fut.await
    }

    pub async fn compute(
        &self,
        windows: &[Value],
        now: i64,
        bypass: bool,
    ) -> Result<Value, String> {
        self.compute_with(windows, now, bypass, SlotFold::Slots)
            .await
    }

    async fn compute_with(
        &self,
        windows: &[Value],
        now: i64,
        bypass: bool,
        fold: SlotFold,
    ) -> Result<Value, String> {
        let today_start = shanghai_day_start_iso(now);
        let five_h_start = iso(now - WINDOW_5H_MS);
        let seven_d_start = iso(now - WINDOW_7D_MS);
        let slot_accounts = match fold {
            SlotFold::Slots => self.slot_accounts(now, bypass).await,
            SlotFold::None => SlotAccounts::default(),
        };
        let b = Bounds {
            windows,
            today_start: &today_start,
            five_h_start: &five_h_start,
            seven_d_start: &seven_d_start,
            now,
            slot_accounts: &slot_accounts,
            cut: false,
        };
        let (hq, _slot_ms, _start) = health_query(now, 48, 30);
        let meta_now = self.usage.store.now_ms();
        let (cached, meta_gen) = {
            let g = self.meta.lock();
            (g.0.clone(), g.1)
        };
        let meta_fresh =
            !bypass && cached.fetched_at > 0 && meta_now - cached.fetched_at < COVERAGE_META_TTL_MS;
        let need_schema = bypass
            || match &cached.schema_row {
                None => true,
                Some(t) => t.as_deref().is_none_or(str::is_empty),
            };
        let t_all = std::time::Instant::now();
        let ms = |t: std::time::Instant| t.elapsed().as_millis();
        let db = self.usage.store.db();
        // Run watermark, rollup, archive, and coverage in one `REPEATABLE READ READ ONLY` tx (`jit = off`) so
        // concurrent retention cannot double-count or leave gaps; health scan runs on a second heavy conn.
        let main_side = async {
            let t = std::time::Instant::now();
            let mut conn = db.heavy().await.map_err(|e| e.to_string())?;
            let pool_ms = ms(t);
            let mut c = conn
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(|e| e.to_string())?;
            c.batch_execute("SET LOCAL jit = off")
                .await
                .map_err(|e| e.to_string())?;
            // Savepoint lets a missing watermark table fall back to raw scan without aborting REPEATABLE READ.
            let t = std::time::Instant::now();
            let state = rollup_state(&mut c).await?;
            let q = select_query(&b, state.as_ref());
            let state_ms = ms(t);
            let t = std::time::Instant::now();
            let raw = run(&c, &q).await?;
            let main_ms = ms(t);
            let t = std::time::Instant::now();
            let lifetime_rows = run(
                &c,
                &Query {
                    sql: "SELECT account_id, total_cost, total_tokens FROM account_lifetime_usage_archive"
                        .into(),
                    params: Params::default(),
                    want_fable: false,
                },
            )
            .await?;
            let lifetime_ms = ms(t);
            let setting = |key: &'static str| Query {
                sql: "SELECT value FROM settings WHERE key = $1".into(),
                params: Params(vec![Some(key.to_owned())]),
                want_fable: false,
            };
            let first_str = |rows: Vec<Value>, col: &str| -> Option<String> {
                rows.into_iter().next().map(|r| match r.get(col) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(v) => to_js_string(v),
                })
            };
            let t = std::time::Instant::now();
            let (origin_row, pruned_row) = if meta_fresh {
                (cached.origin_row.clone(), cached.pruned_row.clone())
            } else {
                (
                    first_str(run(&c, &setting(DB_CREATED_AT_KEY)).await?, "value"),
                    first_str(run(&c, &setting(PRUNED_THROUGH_KEY)).await?, "value"),
                )
            };
            let settings_ms = ms(t);
            let t = std::time::Instant::now();
            let schema_row: Option<String> = if need_schema {
                let rows = run(
                    &c,
                    &Query {
                        sql: "SELECT MIN(applied_at) AS t FROM schema_migrations WHERE version = '001'"
                            .into(),
                        params: Params::default(),
                        want_fable: false,
                    },
                )
                .await?;
                rows.into_iter()
                    .next()
                    .and_then(|r| r.get("t").and_then(Value::as_str).map(str::to_owned))
            } else {
                cached.schema_row.clone().flatten()
            };
            let schema_ms = ms(t);
            c.commit().await.map_err(|e| e.to_string())?;
            Ok::<_, String>((
                q,
                raw,
                lifetime_rows,
                origin_row,
                pruned_row,
                schema_row,
                [
                    ("pool", pool_ms),
                    ("state", state_ms),
                    ("main", main_ms),
                    ("lifetime", lifetime_ms),
                    ("settings", settings_ms),
                    ("schema", schema_ms),
                ],
            ))
        };
        let health_side = async {
            let mut conn = db.heavy().await.map_err(|e| e.to_string())?;
            let c = conn
                .build_transaction()
                .read_only(true)
                .start()
                .await
                .map_err(|e| e.to_string())?;
            c.batch_execute("SET LOCAL jit = off")
                .await
                .map_err(|e| e.to_string())?;
            let t = std::time::Instant::now();
            let health_rows = run(&c, &hq).await?;
            let health_ms = ms(t);
            c.commit().await.map_err(|e| e.to_string())?;
            Ok::<_, String>((health_rows, [("health", health_ms)]))
        };
        let (
            (q, raw, lifetime_rows, origin_row, pruned_row, schema_row, main_phases),
            (health_rows, health_phases),
        ) = futures_util::future::try_join(main_side, health_side).await?;
        let mut phases: Vec<(&'static str, u128)> =
            main_phases.into_iter().chain(health_phases).collect();
        let t_assemble = std::time::Instant::now();
        if !meta_fresh || need_schema {
            let mut g = self.meta.lock();
            if g.1 == meta_gen {
                let keep_old = schema_row.as_deref().is_none_or(str::is_empty)
                    && g.0
                        .schema_row
                        .as_ref()
                        .is_some_and(|t| t.as_deref().is_some_and(|s| !s.is_empty()));
                g.0 = CoverageMeta {
                    schema_row: if keep_old {
                        g.0.schema_row.clone()
                    } else {
                        Some(schema_row.clone())
                    },
                    origin_row: origin_row.clone(),
                    pruned_row: pruned_row.clone(),
                    fetched_at: if meta_fresh { g.0.fetched_at } else { meta_now },
                };
            }
        }
        let aligned = !windows.is_empty();
        let unpacked = unpack(&raw, aligned, q.want_fable);
        let health_rows = fold_health_rows(health_rows, &slot_accounts);
        let health = format_health(&health_rows, 48);
        let coverage = coverage_start(
            origin_row.as_deref(),
            schema_row.as_deref(),
            pruned_row.as_deref(),
        );
        let out = assemble(
            Assemble {
                windows,
                now,
                today_start: &today_start,
                five_h_start: &five_h_start,
                seven_d_start: &seven_d_start,
                lifetime_rows,
                coverage,
            },
            unpacked,
            health,
        );
        phases.push(("assemble", ms(t_assemble)));
        let total = t_all.elapsed().as_millis();
        if total >= SLOW_COMPUTE_MS {
            let phases_ms = phases
                .iter()
                .map(|(k, ms)| format!("{k}={ms}"))
                .collect::<Vec<_>>()
                .join(" ");
            tracing::warn!(
                total_ms = total as u64,
                windows = windows.len(),
                path = if q.sql.contains("usage_dashboard_hourly_accounts r") {
                    "agg"
                } else {
                    "raw"
                },
                main_rows = raw.len(),
                bypass,
                phases_ms = %phases_ms,
                "[billing] slow billingStats compute"
            );
        }
        Ok(out)
    }
}

fn setting_ms(raw: Option<&str>) -> Option<f64> {
    let v: Value = serde_json::from_str(raw?).unwrap_or(Value::Null);
    if !truthy(&v) {
        return None;
    }
    vm2_core::jscompat_local::time::date_parse(&to_js_string(&v)).filter(|x| x.is_finite())
}

pub fn coverage_start(
    origin: Option<&str>,
    schema: Option<&str>,
    pruned: Option<&str>,
) -> Option<String> {
    let o = setting_ms(origin);
    let s = schema
        .filter(|t| !t.is_empty())
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|x| x.is_finite());
    let created = match (o, s) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => f64::NEG_INFINITY,
    };
    let p = setting_ms(pruned).unwrap_or(f64::NEG_INFINITY);
    let start = created.max(p);
    start.is_finite().then(|| iso(start as i64))
}

pub struct BillingTotals(pub Arc<BillingStats>);

#[async_trait::async_trait]
impl crate::p10::dashboard::UsageTotals for BillingTotals {
    async fn billing_stats(&self, w: &[Value], bypass: bool) -> Option<Value> {
        match self.0.get(w, bypass).await {
            Ok(v) => Some((*v).clone()),
            Err(e) => {
                tracing::warn!(error = %e, "[billing] billingStatsAsync failed");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
