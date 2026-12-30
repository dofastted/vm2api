//! Usage-log billing aggregate: `UsageLogsRepo.billingStatsAsync` (src/lib/db/repos/usage-logs-repo.mjs:2088)
//! and everything it calls on the PostgreSQL path:
//! `billingStatsCacheKey` (:296), `buildAlignedWindowValuesCte` / `buildAlignedWindowJoins` (:98-224),
//! `rollupBucketColumnsSql` (:226), `readRollupBucket` (:248), `mergeCostBucketPair` (:275),
//! `sumCostBuckets` (:315), `resolveAccountWindow` (:368), `_billingRollupQuery` (:2140),
//! `_billingRollupFromAccountAggQuery` (:2263), `_unpackBillingRollupRows` (:2482),
//! `_assembleBillingStats` (:2560), `_computeBillingStatsAsync` (:2789),
//! `_healthBucketsGroupedQuery` / `_formatHealthBuckets` (:2979-3043), plus `cacheHitStats`
//! (admin/cache-metrics.mjs:7), `sumCostBuckets` / `emptyCostBucket` / `round8` /
//! `shanghaiDayStartIso` (admin/pricing.mjs) and `extraWindowSince` (pool/quota-window.mjs:20).
//!
//! The SQL text is Node's after `translateSqliteToPg` (only `?` → `$n` applies to these queries);
//! every parameter is bound as text (node-postgres sends text and the server casts), so the
//! server-side sums, casts and row order are Node's. Results go through [`crate::pgrow`] (Node's
//! INT8 / NUMERIC → number parsers) and the JS post-processing runs in Node's order, so the
//! floating-point accumulation is the same.
//!
//! Cache: `getCacheRuntime().dashboard.getOrSetSWR('billing-stats', { ep, scope, winKey }, …,
//! { freshTtlMs: 15 000, ttlMs: 60 000, bypass })` over P4's [`crate::swr::PanelCache`], plus the
//! in-process single-flight (also under `bypass`), and the 60 s `_coverageMetaCache`.
//!
//! Not ported (vm2d DIFFERENCES BILLING-01…03): the `> 250` aligned-window event path
//! (`_costEventsSince` + `bucketEventsSince`; vm2d answers through the SQL rollup like the ≤ 250
//! case), the detached NULL-price backfill (`_scheduleBillingBackfillAsync`; vm2d prices every row
//! when it writes it and has `pricing/reprice`), and the SQLite paths.

use crate::usage::UsageDeps;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use vm2_store::jscompat_local::{iso_from_ms, number_value, to_js_string, to_number, truthy};

type Obj = Map<String, Value>;

pub const WINDOW_5H_MS: i64 = 5 * 3_600_000;
pub const WINDOW_7D_MS: i64 = 7 * 24 * 3_600_000;
const ROLLUP_HOUR_MS: i64 = 3_600_000;
const DB_CREATED_AT_KEY: &str = "usage_logs_db_created_at";
const PRUNED_THROUGH_KEY: &str = "usage_logs_pruned_through";
/// `MAX_INLINE_ALIGNED_WINDOWS`.
pub const MAX_INLINE_ALIGNED_WINDOWS: usize = 250;
pub const SWR_NAMESPACE: &str = "billing-stats";
const FRESH_TTL_MS: i64 = 15_000;
const HARD_TTL_MS: i64 = 60_000;
const COVERAGE_META_TTL_MS: i64 = 60_000;
/// BILLPERF: `compute()` at or above this logs its per-statement timings.
const SLOW_COMPUTE_MS: u128 = 1_000;

// ------------------------------------------------------------------------------- SQL pieces

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const VALID_ISO_TS_SQL: &str = "(created_at IS NOT NULL AND LENGTH(created_at) >= 19 AND created_at >= '0000-01-01T00:00:00' AND created_at < '9999-12-31T23:59:59Z' AND SUBSTR(created_at, 5, 1) = '-' AND SUBSTR(created_at, 8, 1) = '-' AND SUBSTR(created_at, 11, 1) = 'T')";
/// [`VALID_ISO_TS_SQL`] adapted to the minute-bucket CTE of [`health_query`]: the bucket is
/// `SUBSTR(created_at, 1, 16)`, so the guards run on the bucket text (same acceptance set for
/// any row that also passes the window bounds — the checks are all prefix/length based).
const VALID_ISO_TS_BUCKET: &str = "(LENGTH(bucket) = 16 AND bucket >= '0000-01-01T00:00' AND bucket < '9999-12-31T23:59' AND SUBSTR(bucket, 5, 1) = '-' AND SUBSTR(bucket, 8, 1) = '-' AND SUBSTR(bucket, 11, 1) = 'T')";
const FABLE_PRED_SQL: &str =
    "LOWER(COALESCE(NULLIF(TRIM(upstream_model), ''), TRIM(model), '')) LIKE '%fable%'";
const LIFETIME_ACCOUNT_SQL: &str = "COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))";
const GEMINI_USAGE_VIA_LIST_SQL: &str = "('craggemini', 'gemini_api_key', 'gemini-images')";

fn unpriced_pred() -> String {
    format!("pricing_model = 'unpriced' AND ({TOTAL_TOKENS_SQL}) > 0")
}

fn canonical_vm_id_sql(vm: &str, via: &str) -> String {
    format!(
        "CASE WHEN LOWER(COALESCE({via}, '')) IN {GEMINI_USAGE_VIA_LIST_SQL} AND NULLIF({vm}, '') IS NOT NULL AND {vm} NOT LIKE 'gemini:%' THEN 'gemini:' || {vm} ELSE NULLIF({vm}, '') END"
    )
}

fn ignored() -> String {
    vm2_core::errors::class::ignored_error_sql_list()
}

fn error_pred() -> String {
    format!(
        "(status >= 400 OR (error_code IS NOT NULL AND error_code != '' AND error_code NOT IN ({})))",
        ignored()
    )
}

fn success_pred() -> String {
    format!(
        "(status < 400 AND (error_code IS NULL OR error_code = '' OR error_code IN ({})))",
        ignored()
    )
}

fn sla_ok_pred() -> String {
    format!(
        "(status = 429 OR (error_code IS NOT NULL AND error_code != '' AND error_code IN ({})))",
        vm2_core::errors::class::sla_ok_error_sql_list()
    )
}

/// `SLA_SUCCESS_PRED`.
pub fn sla_success_pred() -> String {
    format!("({} OR {})", success_pred(), sla_ok_pred())
}

/// `SLA_ERROR_PRED`.
pub fn sla_error_pred() -> String {
    format!("({} AND NOT ({}))", error_pred(), sla_ok_pred())
}

/// Positional parameters, all text (`None` = SQL NULL), numbered in push order.
#[derive(Default, Debug, Clone)]
pub struct Params(pub Vec<Option<String>>);

impl Params {
    fn add(&mut self, v: impl Into<String>) -> String {
        self.0.push(Some(v.into()));
        format!("${}", self.0.len())
    }
    fn add_opt(&mut self, v: Option<String>) -> String {
        self.0.push(v);
        format!("${}", self.0.len())
    }
}

/// A built statement (`{ sql, params, wantFable }`).
#[derive(Debug, Clone)]
pub struct Query {
    pub sql: String,
    pub params: Params,
    pub want_fable: bool,
}

/// One account window (`{ account_id, vm_id, reset_5h, reset_7d, reset_7d_oi }`).
fn win_str(w: &Value, k: &str) -> String {
    match w.get(k) {
        Some(v) if truthy(v) => to_js_string(v),
        _ => String::new(),
    }
}

/// `extraWindowSince(reset, durationMs, now)`.
pub fn extra_window_since(reset: Option<&Value>, duration_ms: i64, now: i64) -> Option<i64> {
    let r = crate::handlers::slots::quota::parse_reset_ms(reset);
    if !r.is_finite() || duration_ms <= 0 {
        return None;
    }
    let r = r as i64;
    Some(if r > now { r - duration_ms } else { r })
}

/// JS `new Date(ms).toISOString()` for window starts.
fn iso(ms: i64) -> String {
    iso_from_ms(ms)
}

fn parse_iso(s: &str) -> Option<i64> {
    vm2_store::jscompat_local::parse_date_ms(s)
}

struct WindowJoins {
    ctes: Vec<String>,
    joins: Vec<String>,
    w5_expr: String,
    w7_expr: String,
    wf_expr: Option<String>,
    want_fable: bool,
    boundary_instants_ms: Vec<i64>,
}

/// Encodes nullable text values as a PostgreSQL `text[]` literal (`{"a",NULL,"NULL","x\"y\\z"}`).
/// Quoted `"NULL"` stays the 4-char string `"NULL"`, while unquoted `NULL` becomes SQL NULL.
fn pg_opt_text_array(items: &[Option<String>]) -> String {
    let mut out = String::with_capacity(items.len() * 16 + 2);
    out.push('{');
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            None => out.push_str("NULL"),
            Some(s) => {
                out.push('"');
                for ch in s.chars() {
                    if ch == '\\' || ch == '"' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

/// `buildAlignedWindowValuesCte(name, cols, rows, params)`: passes each column as one `text[]`
/// array parameter via `unnest(...)` instead of `rows * cols` individual `$N` parameters, keeping
/// query text and bind counts O(cols) even with hundreds of aligned account windows.
fn values_cte(
    name: &str,
    cols: &[&str],
    rows: &[Vec<Option<String>>],
    p: &mut Params,
) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let col_phs: Vec<String> = (0..cols.len())
        .map(|col_idx| {
            let col_vals: Vec<Option<String>> = rows
                .iter()
                .map(|row| row.get(col_idx).cloned().flatten())
                .collect();
            let ph = p.add(pg_opt_text_array(&col_vals));
            format!("CAST({ph} AS TEXT[])")
        })
        .collect();
    Some(format!(
        "{name}({}) AS MATERIALIZED (SELECT * FROM unnest({}))",
        cols.join(", "),
        col_phs.join(", ")
    ))
}

/// `buildAlignedWindowJoins(accountWindows, { fiveHStart, sevenDStart, now })`; the raw-path
/// parameter order (`[...cteParams, today, ...w5Params, ...w7Params]`) equals the push order
/// here because the CTEs come first in the text.
fn aligned_window_joins(
    windows: &[Value],
    five_h_start: &str,
    seven_d_start: &str,
    now: i64,
    p: &mut Params,
) -> WindowJoins {
    let five_ms = parse_iso(five_h_start).unwrap_or(0);
    let seven_ms = parse_iso(seven_d_start).unwrap_or(0);
    let mut exact: Vec<Vec<Option<String>>> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Vec<Option<String>>> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Vec<Option<String>>> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    let mut boundary = Vec::new();
    let (mut c5, mut c7, mut cf) = (false, false, false);
    for w in windows {
        let w5_ms = extra_window_since(w.get("reset_5h"), WINDOW_5H_MS, now).unwrap_or(five_ms);
        let w7_ms = extra_window_since(w.get("reset_7d"), WINDOW_7D_MS, now).unwrap_or(seven_ms);
        let wf_ms = if w.get("reset_7d_oi").is_some_and(truthy) {
            Some(extra_window_since(w.get("reset_7d_oi"), WINDOW_7D_MS, now).unwrap_or(seven_ms))
        } else {
            None
        };
        let (w5, w7, wf) = (iso(w5_ms), iso(w7_ms), wf_ms.map(iso));
        boundary.push(w5_ms);
        boundary.push(w7_ms);
        if let Some(f) = wf_ms {
            boundary.push(f);
        }
        if w5 != five_h_start {
            c5 = true;
        }
        if w7 != seven_d_start {
            c7 = true;
        }
        if wf.is_some() {
            cf = true;
        }
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(vec![
                Some(acc.clone()),
                Some(vm.clone()),
                Some(w5.clone()),
                Some(w7.clone()),
                wf.clone(),
            ]);
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(vec![
                Some(acc.clone()),
                Some(w5.clone()),
                Some(w7.clone()),
                wf.clone(),
            ]);
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(vec![Some(vm), Some(w5), Some(w7), wf]);
        }
    }
    if !c5 && !c7 && !cf {
        let w5 = format!("CAST({} AS TEXT)", p.add(five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(seven_d_start));
        return WindowJoins {
            ctes: vec![],
            joins: vec![],
            w5_expr: w5,
            w7_expr: w7,
            wf_expr: None,
            want_fable: false,
            boundary_instants_ms: boundary,
        };
    }
    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    let exact_cte = values_cte("win_exact", &["acc", "vm", "w5", "w7", "wf"], &exact, p);
    if let Some(c) = &exact_cte {
        ctes.push(c.clone());
        joins.push(
            "LEFT JOIN win_exact we ON we.acc = base.account_id AND we.vm = COALESCE(base.vm_id, '')"
                .to_owned(),
        );
    }
    let acc_cte = values_cte("win_acc", &["acc", "w5", "w7", "wf"], &acc_rules, p);
    if let Some(c) = &acc_cte {
        ctes.push(c.clone());
        joins.push("LEFT JOIN win_acc wa ON wa.acc = base.account_id".to_owned());
    }
    let vm_cte = values_cte("win_vm", &["vm", "w5", "w7", "wf"], &vm_rules, p);
    if let Some(c) = &vm_cte {
        ctes.push(c.clone());
        joins.push("LEFT JOIN win_vm wv ON wv.vm = base.vm_id".to_owned());
    }
    let w5_fb = format!("CAST({} AS TEXT)", p.add(five_h_start));
    let w7_fb = format!("CAST({} AS TEXT)", p.add(seven_d_start));
    let pick = |e: &str, a: &str, v: &str, fb: &str| -> String {
        let mut parts = Vec::new();
        if exact_cte.is_some() {
            parts.push(e.to_owned());
        }
        if acc_cte.is_some() {
            parts.push(a.to_owned());
        }
        if vm_cte.is_some() {
            parts.push(v.to_owned());
        }
        parts.push(fb.to_owned());
        format!("COALESCE({})", parts.join(", "))
    };
    let w5_expr = pick("we.w5", "wa.w5", "wv.w5", &w5_fb);
    let w7_expr = pick("we.w7", "wa.w7", "wv.w7", &w7_fb);
    let mut branches = Vec::new();
    if exact_cte.is_some() {
        branches.push("WHEN we.w5 IS NOT NULL THEN we.wf");
    }
    if acc_cte.is_some() {
        branches.push("WHEN wa.w5 IS NOT NULL THEN wa.wf");
    }
    if vm_cte.is_some() {
        branches.push("WHEN wv.w5 IS NOT NULL THEN wv.wf");
    }
    WindowJoins {
        ctes,
        joins,
        w5_expr,
        w7_expr,
        wf_expr: cf.then(|| format!("CASE {} ELSE CAST(NULL AS TEXT) END", branches.join(" "))),
        want_fable: cf,
        boundary_instants_ms: boundary,
    }
}

/// `rollupBucketColumnsSql(prefix, filterExpr, { clampPositive, sumReqCount })`.
fn bucket_columns(prefix: &str, f: &str, clamp: bool, sum_req: bool) -> String {
    let num = |c: &str| {
        if clamp {
            format!("GREATEST({c}, 0)")
        } else {
            c.to_owned()
        }
    };
    let req = if sum_req {
        format!("COALESCE(SUM(req_count) FILTER (WHERE {f}), 0)")
    } else {
        format!("COUNT(*) FILTER (WHERE {f})")
    };
    format!(
        "
      {req} AS {prefix}_requests,
      COALESCE(SUM(is_success) FILTER (WHERE {f}), 0) AS {prefix}_success,
      COALESCE(SUM(is_error) FILTER (WHERE {f}), 0) AS {prefix}_errors,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_input_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_output_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_read_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_creation_tokens,
      COALESCE(SUM(prompt_tokens) FILTER (WHERE {f}), 0) AS {prefix}_prompt_tokens,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_input_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_output_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_read_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_cache_creation_cost,
      COALESCE(SUM({}) FILTER (WHERE {f}), 0) AS {prefix}_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE {f}), 0) AS {prefix}_unpriced",
        num("input_tokens"),
        num("output_tokens"),
        num("cache_read_tokens"),
        num("cache_creation_tokens"),
        num("input_cost"),
        num("output_cost"),
        num("cache_read_cost"),
        num("cache_creation_cost"),
        num("total_cost"),
    )
}

fn fable_cols(sum_req: bool) -> String {
    let req = if sum_req {
        "COALESCE(SUM(req_count) FILTER (WHERE in_wf), 0)"
    } else {
        "COUNT(*) FILTER (WHERE in_wf)"
    };
    format!(
        ",
      {req} AS wf_requests,
      COALESCE(SUM(GREATEST(input_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_input_tokens,
      COALESCE(SUM(GREATEST(output_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_output_tokens,
      COALESCE(SUM(GREATEST(cache_read_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_read_tokens,
      COALESCE(SUM(GREATEST(cache_creation_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_creation_tokens,
      COALESCE(SUM(GREATEST(total_cost, 0)) FILTER (WHERE in_wf), 0) AS wf_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE in_wf), 0) AS wf_unpriced"
    )
}

/// Inputs shared by both rollup builders.
pub struct Bounds<'a> {
    pub windows: &'a [Value],
    pub today_start: &'a str,
    pub five_h_start: &'a str,
    pub seven_d_start: &'a str,
    pub now: i64,
    /// BILLFIX: `(slot id, current account)` of every Claude slot whose account is known. Rows a
    /// slot-keyed writer left with `account_id == vm_id` count for that account (see [`slot_fold`]);
    /// empty = Node's statement unchanged.
    pub slot_accounts: &'a [(String, String)],
    /// The statement will run through [`cut_query`].
    pub cut: bool,
}

impl Bounds<'_> {
    fn aligned(&self) -> bool {
        !self.windows.is_empty()
    }
}

/// BILLFIX: vm2d up to this fix wrote `usage_logs.account_id / final_account_id` = the slot id
/// where Node writes the slot's account (`accountIdOf(vm)`). Fold these rows for window
/// attribution only; their recorded lifetime identity must match Node and retention.
struct Fold {
    cte: String,
    join: String,
    acc: String,
}

fn slot_fold(slots: &[(String, String)], p: &mut Params) -> Option<Fold> {
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<Vec<Option<String>>> = slots
        .iter()
        .filter(|(vm, acc)| !vm.is_empty() && !acc.is_empty() && vm != acc)
        .filter(|(vm, _)| seen.insert(vm.clone()))
        .map(|(vm, acc)| vec![Some(vm.clone()), Some(acc.clone())])
        .collect();
    let cte = values_cte("slot_acct", &["vm", "acc"], &rows, p)?;
    let hit = "fa.acc IS NOT NULL AND base.account_id = base.vm_id";
    Some(Fold {
        cte,
        join: "\n        LEFT JOIN slot_acct fa ON fa.vm = base.vm_id".to_owned(),
        acc: format!("(CASE WHEN {hit} THEN fa.acc ELSE base.account_id END)"),
    })
}

/// The `scoped` pieces with the fold applied: (select of account / vm / lifetime, FROM tail).
fn scoped_head(fold: Option<&Fold>, win_join: &str) -> (String, String) {
    match fold {
        None => (
            "base.account_id,\n          base.vm_id,\n          base.lifetime_account_id,"
                .to_owned(),
            win_join.to_owned(),
        ),
        Some(f) => (
            format!(
                "{} AS account_id,\n          base.vm_id,\n          base.lifetime_account_id,",
                f.acc
            ),
            format!("{}{}", f.join, win_join.replace("base.account_id", &f.acc)),
        ),
    }
}

/// `_billingRollupQuery(...)` after `translateSqliteToPg`.
pub fn rollup_query(b: &Bounds<'_>) -> Query {
    let aligned = b.aligned();
    let mut p = Params::default();
    let win = if aligned {
        // Raw path: CTE values come first in the text; w5/w7 fallbacks follow `today`.
        let mut cte_p = Params::default();
        let mut w = aligned_window_joins(
            b.windows,
            b.five_h_start,
            b.seven_d_start,
            b.now,
            &mut cte_p,
        );
        // Re-number: cte params, today, w5 fallback, w7 fallback (= textual order).
        let n_cte = cte_p.0.len() - 2;
        let fb5 = cte_p.0[n_cte].clone();
        let fb7 = cte_p.0[n_cte + 1].clone();
        p.0.extend(cte_p.0[..n_cte].iter().cloned());
        let today_ph = p.add(b.today_start);
        let w5_ph = p.add_opt(fb5);
        let w7_ph = p.add_opt(fb7);
        w.w5_expr = renumber_tail(&w.w5_expr, n_cte + 1, &w5_ph);
        w.w7_expr = renumber_tail(&w.w7_expr, n_cte + 2, &w7_ph);
        (w, today_ph)
    } else {
        let today_ph = p.add(b.today_start);
        let w5 = format!("CAST({} AS TEXT)", p.add(b.five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(b.seven_d_start));
        (
            WindowJoins {
                ctes: vec![],
                joins: vec![],
                w5_expr: w5,
                w7_expr: w7,
                wf_expr: None,
                want_fable: false,
                boundary_instants_ms: vec![],
            },
            today_ph,
        )
    };
    let (win, today_ph) = win;
    let want_fable = aligned && win.want_fable;
    let fable = if want_fable {
        fable_cols(false)
    } else {
        String::new()
    };
    let fold = slot_fold(b.slot_accounts, &mut p);
    let mut all_ctes = win.ctes.clone();
    if let Some(f) = &fold {
        all_ctes.push(f.cte.clone());
    }
    let win_cte = if all_ctes.is_empty() {
        String::new()
    } else {
        format!("{},\n      ", all_ctes.join(",\n      "))
    };
    let win_join = if win.joins.is_empty() {
        String::new()
    } else {
        format!("\n        {}", win.joins.join("\n        "))
    };
    let (scoped_ids, win_join) = scoped_head(fold.as_ref(), &win_join);
    let fable_base = if want_fable {
        format!("CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,")
    } else {
        String::new()
    };
    let in_wf = if want_fable {
        format!(
            ",\n          (base.valid_ts = 1 AND base.is_fable = 1 AND ({wf}) IS NOT NULL AND base.created_at >= ({wf})) AS in_wf",
            wf = win.wf_expr.clone().unwrap_or_default()
        )
    } else {
        String::new()
    };
    let sql = format!(
        "
      WITH {win_cte}base AS (
        SELECT
          COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
          {vm} AS vm_id,
          {LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          created_at,
          CASE WHEN {VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          CASE WHEN {ok} THEN 1 ELSE 0 END AS is_success,
          CASE WHEN {err} THEN 1 ELSE 0 END AS is_error,
          CASE WHEN {unp} THEN 1 ELSE 0 END AS is_unpriced,
          {fable_base}
          COALESCE(input_tokens, 0) AS input_tokens,
          COALESCE(output_tokens, 0) AS output_tokens,
          COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
          COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
          ({PROMPT_TOKENS_SQL}) AS prompt_tokens,
          COALESCE(input_cost, 0) AS input_cost,
          COALESCE(output_cost, 0) AS output_cost,
          COALESCE(cache_read_cost, 0) AS cache_read_cost,
          COALESCE(cache_creation_cost, 0) AS cache_creation_cost,
          COALESCE(actual_cost, 0) AS total_cost
        FROM usage_logs
      ),
      scoped AS MATERIALIZED (
        SELECT
          {scoped_ids}
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.valid_ts = 1 AND base.created_at >= CAST({today_ph} AS TEXT)) AS in_today,
          (base.valid_ts = 1 AND base.created_at >= ({w5})) AS in_w5,
          (base.valid_ts = 1 AND base.created_at >= ({w7})) AS in_w7{in_wf}
        FROM base{win_join}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COUNT(*) AS all_requests,
        SUM(is_success) AS all_success,
        SUM(is_error) AS all_errors,
        COALESCE(SUM(input_tokens), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS all_input_cost,
        COALESCE(SUM(output_cost), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced), 0) AS all_unpriced,
        {cols_today},
        {cols_w5},
        {cols_w7}{fable}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    ",
        vm = canonical_vm_id_sql("vm_id", "via"),
        ok = sla_success_pred(),
        err = sla_error_pred(),
        unp = unpriced_pred(),
        w5 = win.w5_expr,
        w7 = win.w7_expr,
        cols_today = bucket_columns("today", "in_today", false, false),
        cols_w5 = bucket_columns("w5", "in_w5", aligned, false),
        cols_w7 = bucket_columns("w7", "in_w7", aligned, false),
    );
    Query {
        sql,
        params: p,
        want_fable,
    }
}

/// Replace the trailing placeholder `$<old>` of a fallback expression with `new`.
fn renumber_tail(expr: &str, old: usize, new_ph: &str) -> String {
    let old_ph = format!("CAST(${old} AS TEXT)");
    match expr.rfind(&old_ph) {
        Some(i) => format!(
            "{}CAST({new_ph} AS TEXT){}",
            &expr[..i],
            &expr[i + old_ph.len()..]
        ),
        None => expr.to_owned(),
    }
}

/// Hourly rollup rows replaced by their raw `usage_logs` rows (`split_keys`) are excluded from
/// the rollup branch by their full primary key.
const SPLIT_KEY_ANTI_JOIN: &str = "NOT EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = r.bucket_start AND k.k_acc = r.account_id AND k.k_vm = r.vm_id AND k.k_life = r.lifetime_account_id AND k.k_fable = r.is_fable)";

/// A raw `usage_logs u` row of hour `sh` belongs to a replaced rollup tuple; the key expressions
/// are the aggregator's (`aggregator.rs` `ins_hourly_accounts`), so every raw row maps onto
/// exactly the rollup row that summed it.
fn split_key_match_sql() -> String {
    format!(
        "EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = sh.bucket_start \
         AND k.k_acc = COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') \
         AND k.k_vm = COALESCE({}, '') \
         AND k.k_life = COALESCE({LIFETIME_ACCOUNT_SQL}, '') \
         AND k.k_fable = CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END)",
        canonical_vm_id_sql("u.vm_id", "u.via")
    )
}

/// Inputs of [`split_ctes`].
struct SplitPlan<'a> {
    /// Placeholder of the `timestamptz[]` of the sealed, unpruned hours containing a
    /// non-whole-hour window boundary.
    split_hours: Option<String>,
    /// Aligned windows clamp per row: unpruned sealed `has_negative = 1` tuples go raw.
    negative: bool,
    sealed_ts: &'a str,
    unpruned_ts: Option<&'a str>,
    /// The `scoped` window joins (fold applied) over `base.account_id` / `base.vm_id`.
    win_join: &'a str,
    /// `today`, `w5`, `w7`, `wf` start expressions (`wf` only applies to fable rows).
    bounds: [Option<&'a str>; 4],
}

/// `split_keys` / `split_hours` / `split_hours_novm`: the hourly rollup tuples whose own
/// effective window boundary (resolved through the same `win_exact` / `win_acc` / `win_vm`
/// joins and slot fold as `scoped`) falls strictly inside their hour, plus aligned negative
/// tuples. Only those tuples are recomputed from `usage_logs`; every other account keeps its
/// hourly row, so one account's mid-hour reset no longer re-reads the whole hour of every
/// account.
fn split_ctes(s: &SplitPlan<'_>) -> Vec<String> {
    let hour_iso =
        |e: &str| format!("to_char({e} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')");
    let mut scope = Vec::new();
    let mut keep = Vec::new();
    if let Some(h) = &s.split_hours {
        scope.push(format!("r.bucket_start = ANY({h}::timestamptz[])"));
        let inside = |e: &str| format!("(({e}) > base.lo_iso AND ({e}) < base.hi_iso)");
        let [today, w5, w7, wf] = s.bounds;
        let mut any: Vec<String> = [today, w5, w7].into_iter().flatten().map(&inside).collect();
        if let Some(wf) = wf {
            any.push(format!("(base.k_fable = 1 AND {})", inside(wf)));
        }
        // Every effective boundary is one of the instants the split hours were built from, so
        // a boundary strictly inside a scoped tuple's hour implies that hour is a split hour.
        keep.push(format!("({})", any.join(" OR ")));
    }
    if s.negative {
        let mut c = vec![
            "has_negative = 1".to_owned(),
            format!("bucket_start < {}", s.sealed_ts),
        ];
        if let Some(u) = s.unpruned_ts {
            c.push(format!("bucket_start >= {u}"));
        }
        scope.push(format!(
            "({})",
            c.iter()
                .map(|x| format!("r.{x}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        ));
        keep.push(format!(
            "({})",
            c.iter()
                .map(|x| format!("base.{x}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        ));
    }
    let keys = format!(
        "split_keys(k_bucket, k_acc, k_vm, k_life, k_fable) AS MATERIALIZED (
        SELECT DISTINCT base.bucket_start, base.k_acc, base.k_vm, base.k_life, base.k_fable
        FROM (
          SELECT
            r.bucket_start,
            r.has_negative,
            r.account_id,
            NULLIF(r.vm_id, '') AS vm_id,
            r.account_id AS k_acc,
            r.vm_id AS k_vm,
            r.lifetime_account_id AS k_life,
            r.is_fable AS k_fable,
            {} AS lo_iso,
            {} AS hi_iso
          FROM usage_dashboard_hourly_accounts r
          WHERE {}
        ) base{}
        WHERE {}
      )",
        hour_iso("r.bucket_start"),
        hour_iso("(r.bucket_start + INTERVAL '1 hour')"),
        scope.join(" OR "),
        s.win_join,
        keep.join(" OR ")
    );
    let hours = format!(
        "split_hours(bucket_start, lo_iso, hi_iso, vm_ids) AS MATERIALIZED (
        SELECT k.k_bucket, {}, {}, array_agg(DISTINCT v.vm)
        FROM split_keys k
        CROSS JOIN LATERAL (VALUES (k.k_vm), (CASE WHEN k.k_vm LIKE 'gemini:%' THEN substr(k.k_vm, 8) END)) v(vm)
        WHERE v.vm IS NOT NULL AND v.vm <> ''
        GROUP BY k.k_bucket
      )",
        hour_iso("k.k_bucket"),
        hour_iso("(k.k_bucket + INTERVAL '1 hour')"),
    );
    let novm = format!(
        "split_hours_novm(bucket_start, lo_iso, hi_iso) AS MATERIALIZED (
        SELECT DISTINCT k.k_bucket, {}, {}
        FROM split_keys k
        WHERE k.k_vm = ''
      )",
        hour_iso("k.k_bucket"),
        hour_iso("(k.k_bucket + INTERVAL '1 hour')"),
    );
    vec![keys, hours, novm]
}

/// `_billingRollupFromAccountAggQuery(...)`; preserves all pre-prune sealed
/// `usage_dashboard_hourly_accounts` buckets in `accounts[]` / `total` while counting only
/// surviving unpruned rows toward `lifetime_accounts` (preventing double-counting with
/// `account_lifetime_usage_archive`).
pub fn agg_rollup_query(
    b: &Bounds<'_>,
    sealed_hour_ms: i64,
    pruned_through_ms: Option<i64>,
) -> Option<Query> {
    let unpruned_hour = pruned_through_ms.map(ceil_hour);
    let aligned = b.aligned();
    let mut p = Params::default();
    let win = if aligned {
        aligned_window_joins(b.windows, b.five_h_start, b.seven_d_start, b.now, &mut p)
    } else {
        let w5 = format!("CAST({} AS TEXT)", p.add(b.five_h_start));
        let w7 = format!("CAST({} AS TEXT)", p.add(b.seven_d_start));
        WindowJoins {
            ctes: vec![],
            joins: vec![],
            w5_expr: w5,
            w7_expr: w7,
            wf_expr: None,
            want_fable: false,
            boundary_instants_ms: vec![],
        }
    };
    let want_fable = aligned && win.want_fable;
    let min_rollup = unpruned_hour.unwrap_or(i64::MIN);
    let mut split: Vec<i64> = Vec::new();
    let mut candidates: Vec<Option<i64>> = vec![
        parse_iso(b.today_start),
        parse_iso(b.five_h_start),
        parse_iso(b.seven_d_start),
    ];
    candidates.extend(win.boundary_instants_ms.iter().map(|m| Some(*m)));
    for ms in candidates.into_iter().flatten() {
        if ms.rem_euclid(ROLLUP_HOUR_MS) == 0 {
            continue;
        }
        let h = ms.div_euclid(ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS;
        if h >= min_rollup && h < sealed_hour_ms && !split.contains(&h) {
            split.push(h);
        }
    }
    split.sort_unstable();
    let split_isos: Vec<String> = split.iter().map(|h| iso(*h)).collect();
    let sealed_iso = iso(sealed_hour_ms);
    let unpruned_iso = unpruned_hour.map(iso);
    let head_upper_iso = unpruned_hour.map(|u| iso(u.min(sealed_hour_ms)));
    let sealed_ts = format!("{}::timestamptz", p.add(sealed_iso.clone()));
    let sealed_text = format!("{}::text", p.add(sealed_iso));
    let unpruned_ts = unpruned_iso.map(|u| format!("{}::timestamptz", p.add(u)));
    let head_upper_text = head_upper_iso.map(|u| format!("{}::text", p.add(u)));
    let today_text = format!("CAST({} AS TEXT)", p.add(b.today_start));
    let need_split = aligned || !split_isos.is_empty();
    let mut ctes = win.ctes.clone();
    let fold = slot_fold(b.slot_accounts, &mut p);
    if let Some(f) = &fold {
        ctes.push(f.cte.clone());
    }
    let win_join = if win.joins.is_empty() {
        String::new()
    } else {
        format!("\n        {}", win.joins.join("\n        "))
    };
    let (scoped_ids, win_join) = scoped_head(fold.as_ref(), &win_join);
    if need_split {
        ctes.extend(split_ctes(&SplitPlan {
            split_hours: (!split_isos.is_empty()).then(|| p.add(pg_text_array(&split_isos))),
            negative: aligned,
            sealed_ts: &sealed_ts,
            unpruned_ts: unpruned_ts.as_deref(),
            win_join: &win_join,
            bounds: [
                Some(today_text.as_str()),
                Some(win.w5_expr.as_str()),
                Some(win.w7_expr.as_str()),
                win.wf_expr.as_deref(),
            ],
        }));
    }
    let mut rollup_conds = vec![format!("r.bucket_start < {sealed_ts}")];
    if need_split {
        rollup_conds.push(SPLIT_KEY_ANTI_JOIN.to_owned());
    }
    let fable_raw = if want_fable {
        format!("CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,")
    } else {
        String::new()
    };
    let raw_select = |where_sql: &str, in_all: bool, in_lifetime: bool| -> String {
        format!(
            "
        SELECT
          COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') AS account_id,
          {vm} AS vm_id,
          {LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          u.created_at,
          CASE WHEN {VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          {in_all_sql} AS in_all,
          {in_life_sql} AS in_lifetime,
          1::bigint AS req_count,
          CASE WHEN {ok} THEN 1::bigint ELSE 0::bigint END AS is_success,
          CASE WHEN {err} THEN 1::bigint ELSE 0::bigint END AS is_error,
          CASE WHEN {unp} THEN 1::bigint ELSE 0::bigint END AS is_unpriced,
          {fable_raw}
          COALESCE(u.input_tokens, 0)::bigint AS input_tokens,
          COALESCE(u.output_tokens, 0)::bigint AS output_tokens,
          COALESCE(u.cache_read_tokens, 0)::bigint AS cache_read_tokens,
          COALESCE(u.cache_creation_tokens, 0)::bigint AS cache_creation_tokens,
          ({PROMPT_TOKENS_SQL})::bigint AS prompt_tokens,
          COALESCE(u.input_cost, 0)::double precision AS input_cost,
          COALESCE(u.output_cost, 0)::double precision AS output_cost,
          COALESCE(u.cache_read_cost, 0)::double precision AS cache_read_cost,
          COALESCE(u.cache_creation_cost, 0)::double precision AS cache_creation_cost,
          COALESCE(u.actual_cost, 0)::double precision AS total_cost
        FROM usage_logs u
        WHERE {where_sql}",
            vm = canonical_vm_id_sql("u.vm_id", "u.via"),
            in_all_sql = if in_all { "TRUE" } else { "FALSE" },
            in_life_sql = if in_lifetime { "TRUE" } else { "FALSE" },
            ok = sla_success_pred(),
            err = sla_error_pred(),
            unp = unpriced_pred(),
        )
    };
    let rollup_in_lifetime = match &unpruned_ts {
        Some(u) => format!("(r.bucket_start >= {u})"),
        None => "TRUE".to_owned(),
    };
    let mut branches = vec![format!(
        "
        SELECT
          r.account_id,
          NULLIF(r.vm_id, '') AS vm_id,
          NULLIF(r.lifetime_account_id, '') AS lifetime_account_id,
          to_char(r.bucket_start AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS created_at,
          1 AS valid_ts,
          TRUE AS in_all,
          {rollup_in_lifetime} AS in_lifetime,
          r.total_requests::bigint AS req_count,
          r.sla_success::bigint AS is_success,
          r.sla_errors::bigint AS is_error,
          r.unpriced::bigint AS is_unpriced,
          {}
          r.input_tokens::bigint AS input_tokens,
          r.output_tokens::bigint AS output_tokens,
          r.cache_read_tokens::bigint AS cache_read_tokens,
          r.cache_creation_tokens::bigint AS cache_creation_tokens,
          r.prompt_tokens::bigint AS prompt_tokens,
          r.input_cost::double precision AS input_cost,
          r.output_cost::double precision AS output_cost,
          r.cache_read_cost::double precision AS cache_read_cost,
          r.cache_creation_cost::double precision AS cache_creation_cost,
          r.total_cost::double precision AS total_cost
        FROM usage_dashboard_hourly_accounts r
        WHERE {}",
        if want_fable { "r.is_fable::int AS is_fable," } else { "" },
        rollup_conds.join(" AND ")
    )];
    if need_split {
        // Only the raw rows of the replaced `(hour, account, vm, lifetime, fable)` tuples, read
        // through `idx_reqlog_vm (vm_id, created_at)` per replaced (hour, slot).
        let key_match = split_key_match_sql();
        for (from, vm_pred) in [
            ("split_hours sh", "u.vm_id = ANY(sh.vm_ids)"),
            ("split_hours_novm sh", "(u.vm_id IS NULL OR u.vm_id = '')"),
        ] {
            branches.push(format!(
                "
        SELECT s.*
        FROM {from}
        CROSS JOIN LATERAL ({}
        ) s",
                raw_select(
                    &format!(
                        "u.created_at >= sh.lo_iso AND u.created_at < sh.hi_iso AND {vm_pred} AND {key_match}"
                    ),
                    true,
                    true,
                )
            ));
        }
    }
    branches.push(raw_select(
        &format!("u.created_at >= {sealed_text}"),
        true,
        true,
    ));
    if b.cut {
        // The hours [`cut_query`] keeps off the rollup.
        let unpruned = unpruned_hour
            .map(|u| format!(" AND u.created_at >= {}::text", p.add(iso(u))))
            .unwrap_or_default();
        branches.push(raw_select(
            &format!("u.first_day AND u.created_at < {sealed_text}{unpruned}"),
            true,
            true,
        ));
    }
    if let Some(u) = &head_upper_text {
        branches.push(raw_select(&format!("u.created_at < {u}"), false, true));
    }
    let fable = if want_fable {
        fable_cols(true)
    } else {
        String::new()
    };
    let cte_prefix = if ctes.is_empty() {
        String::new()
    } else {
        format!("{},\n      ", ctes.join(",\n      "))
    };
    let in_wf = if want_fable {
        format!(
            ",\n          (base.in_all AND base.valid_ts = 1 AND base.is_fable = 1 AND ({wf}) IS NOT NULL AND base.created_at >= ({wf})) AS in_wf",
            wf = win.wf_expr.clone().unwrap_or_default()
        )
    } else {
        String::new()
    };
    let sql = format!(
        "
      WITH {cte_prefix}base AS ({}
      ),
      scoped AS MATERIALIZED (
        SELECT
          {scoped_ids}
          base.in_all,
          base.in_lifetime,
          base.req_count,
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= {today_text}) AS in_today,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= ({w5})) AS in_w5,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= ({w7})) AS in_w7{in_wf}
        FROM base{win_join}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COALESCE(SUM(req_count) FILTER (WHERE in_all), 0) AS all_requests,
        COALESCE(SUM(is_success) FILTER (WHERE in_all), 0) AS all_success,
        COALESCE(SUM(is_error) FILTER (WHERE in_all), 0) AS all_errors,
        COALESCE(SUM(input_tokens) FILTER (WHERE in_all), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens) FILTER (WHERE in_all), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens) FILTER (WHERE in_all), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens) FILTER (WHERE in_all), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens) FILTER (WHERE in_all), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost) FILTER (WHERE in_all), 0) AS all_input_cost,
        COALESCE(SUM(output_cost) FILTER (WHERE in_all), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost) FILTER (WHERE in_all), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost) FILTER (WHERE in_all), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost) FILTER (WHERE in_all), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced) FILTER (WHERE in_all), 0) AS all_unpriced,
        COALESCE(SUM(req_count) FILTER (WHERE in_lifetime), 0) AS lifetime_requests,
        COALESCE(SUM(total_cost) FILTER (WHERE in_lifetime), 0) AS lifetime_total_cost,
        COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens) FILTER (WHERE in_lifetime), 0) AS lifetime_total_tokens,
        {cols_today},
        {cols_w5},
        {cols_w7}{fable}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    ",
        branches.join("\n        UNION ALL"),
        w5 = win.w5_expr,
        w7 = win.w7_expr,
        cols_today = bucket_columns("today", "in_today", false, true),
        cols_w5 = bucket_columns("w5", "in_w5", aligned, true),
        cols_w7 = bucket_columns("w7", "in_w7", aligned, true),
    );
    Some(Query {
        sql,
        params: p,
        want_fable,
    })
}

/// The rollup statement `_computeBillingStatsAsync` runs: the hourly-account rollup when
/// `readDashboardRollupStateAsync` says ready and it can serve, else the `usage_logs` scan.
pub fn select_query(b: &Bounds<'_>, state: Option<&crate::aggregator::RollupState>) -> Query {
    state
        .filter(|s| s.ready)
        .and_then(|s| {
            s.sealed_hour_ms
                .and_then(|h| agg_rollup_query(b, h, s.pruned_through_ms))
        })
        .unwrap_or_else(|| rollup_query(b))
}

fn ceil_hour(ms: i64) -> i64 {
    // `Math.ceil(ms / HOUR) * HOUR`
    let q = ms.div_euclid(ROLLUP_HOUR_MS);
    if ms.rem_euclid(ROLLUP_HOUR_MS) == 0 {
        q * ROLLUP_HOUR_MS
    } else {
        (q + 1) * ROLLUP_HOUR_MS
    }
}

/// node-postgres `prepareValue(array)` → `{"a","b"}`.
fn pg_text_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", inner.join(","))
}

/// `_healthBucketsGroupedQuery({ now, slots, slotMin, vmId: null })` (PostgreSQL branch).
///
/// BILLPERF: two-stage aggregation. The original statement kept
/// `EXTRACT(EPOCH FROM created_at::timestamptz)` in the GROUP BY key, so PostgreSQL parsed
/// the text timestamp for **every** row in the window (~134k rows on a 41-slot production
/// panel, ~0.5 s of pure per-row expression evaluation — the dominant cost of the whole
/// `billingStats` compute). Grouping the raw rows by the timestamp *text prefix* first
/// (`SUBSTR(created_at, 1, 16)`, one group per minute) shrinks the set that needs the epoch
/// extraction to the ~1k minute buckets; the outer stage folds those into the configured
/// slots. `SUBSTR(created_at, 1, 16)` preserves the ordering semantics of the original
/// expression: rows whose text prefix differs always fall into different buckets of the
/// original slot grid too (a slot boundary at `start + k * slot_ms` with `slot_ms >= 60_000`
/// never splits inside one minute bucket), so the result set is identical.
/// The bucket text drops the `Z` suffix, so it is re-anchored as `bucket || ':00Z'` before the
/// cast; a bare `bucket::timestamptz` would be read in the PG session `TimeZone` (compose `TZ`)
/// and shift every slot by the zone offset.
pub fn health_query(now: i64, slots: i64, slot_min: i64) -> (Query, i64, i64) {
    let slot_ms = slot_min * 60_000;
    let start = now - slots * slot_ms;
    let mut p = Params::default();
    let a = p.add(slots.to_string());
    let b = p.add(start.to_string());
    let c = p.add(slot_ms.to_string());
    let d = p.add(iso(start));
    let e = p.add(iso(now));
    let ok = sla_success_pred();
    let err = sla_error_pred();
    let sql = format!(
        "
      WITH minute_buckets AS (
        SELECT
          SUBSTR(created_at, 1, 16) AS bucket,
          final_account_id,
          account_id,
          vm_id,
          via,
          SUM(CASE WHEN {ok} THEN 1 ELSE 0 END) AS success,
          SUM(CASE WHEN {err} THEN 1 ELSE 0 END) AS errors
        FROM usage_logs
        WHERE created_at >= {d} AND created_at <= {e}
          AND (({ok}) OR ({err}))
        GROUP BY 1, 2, 3, 4, 5
      )
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        {vm} AS vm_id,
        LEAST(CAST({a} AS INTEGER) - 1, GREATEST(0, FLOOR(((EXTRACT(EPOCH FROM (bucket || ':00Z')::timestamptz) * 1000.0) - CAST({b} AS DOUBLE PRECISION)) / CAST({c} AS DOUBLE PRECISION))::int)) AS slot_idx,
        SUM(success) AS success,
        SUM(errors) AS errors
      FROM minute_buckets
      WHERE {VALID_ISO_TS_BUCKET}
      GROUP BY 1, 2, 3
    ",
        vm = canonical_vm_id_sql("vm_id", "via"),
    );
    (
        Query {
            sql,
            params: p,
            want_fable: false,
        },
        slot_ms,
        start,
    )
}

/// A slot that went to another tenant with its account unchanged, and when that last happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerCut {
    /// Canonical slot id (`gemini:<id>` for a Gemini environment).
    pub vm: String,
    pub since_ms: i64,
}

/// End of the first day after an owner change, on a whole hour. A request started before the change
/// is the previous tenant's; like the lifecycle counters (`CLOSED_LIFECYCLE_TTL_MS`), one that
/// completes after this is not looked for.
fn first_day_end_ms(since_ms: i64) -> i64 {
    ceil_hour(since_ms + 24 * ROLLUP_HOUR_MS)
}

/// The `usage_logs` rows (`alias` = `""` or `"u."`) of requests started at or after `since`
/// (`created_at` is when a request completed; on an image key's rows, when it started).
/// `day_end` is [`first_day_end_ms`].
fn started_since_sql(alias: &str, since: &str, day_end: &str) -> String {
    format!(
        "{alias}created_at >= {since} AND ({alias}created_at >= {day_end} \
         OR {alias}image_billing_snapshot IS NOT NULL \
         OR {alias}created_at::timestamptz - GREATEST(COALESCE({alias}duration_ms, 0), 0) * INTERVAL '1 millisecond' \
         >= ({since})::timestamptz)"
    )
}

/// [`started_since_sql`] for a statement over `usage_logs` with text parameters from `$first` on.
pub(crate) fn started_since_cond(since_ms: i64, first: usize) -> (String, [String; 2]) {
    (
        started_since_sql("", &format!("${first}"), &format!("${}", first + 1)),
        [iso(since_ms), iso(first_day_end_ms(since_ms))],
    )
}

/// Runs `q` ([`select_query`] with [`Bounds::cut`], or [`health_query`]) over only what the current
/// tenants of `cuts` spent, by putting CTEs with the names of its two source tables in front.
///
/// An hourly rollup row cannot be split by tenant, so the first day after the change is read from
/// `usage_logs`. Where those are pruned, the rollup counts from the first hour after the last
/// request the previous tenant left running (`last_used_at` of the lifecycle the change ended):
/// earlier hours are left out rather than shown to the wrong tenant.
fn cut_query(mut q: Query, cuts: &[OwnerCut], pruned_through_ms: Option<i64>) -> Query {
    let p = &mut q.params;
    let mut col = |f: &dyn Fn(&OwnerCut) -> String| {
        let items: Vec<String> = cuts.iter().map(f).collect();
        format!("CAST({} AS TEXT[])", p.add(pg_text_array(&items)))
    };
    let vms = col(&|c| c.vm.clone());
    let since = col(&|c| iso(c.since_ms));
    let day_end = col(&|c| iso(first_day_end_ms(c.since_ms)));
    let hour = col(&|c| iso(ceil_hour(c.since_ms)));
    let pruned_hours = pruned_through_ms
        .map(|m| {
            format!(
                " OR (r.bucket_start >= c.whole_hour AND r.bucket_start < {}::timestamptz)",
                p.add(iso(ceil_hour(m)))
            )
        })
        .unwrap_or_default();
    let ctes = format!(
        "WITH owner_cut AS MATERIALIZED (
        SELECT c.vm, c.since, c.day_end,
          CASE WHEN c.vm LIKE 'gemini:%' THEN substr(c.vm, 8) ELSE c.vm END AS raw_vm,
          GREATEST(c.hour::timestamptz,
            date_trunc('hour', l.last::timestamptz AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' + INTERVAL '1 hour') AS whole_hour
        FROM unnest({vms}, {since}, {day_end}, {hour}) c(vm, since, day_end, hour)
        CROSS JOIN LATERAL (SELECT NULLIF(MAX(last_used_at), '') AS last FROM credential_lifecycles
          WHERE slot_id = c.vm AND end_reason = 'owner_changed') l
      ),
      usage_logs AS NOT MATERIALIZED (
        SELECT u.*, u.created_at < c.day_end AS first_day
        FROM owner_cut c
        JOIN usage_logs u ON u.vm_id = ANY(ARRAY[c.vm, c.raw_vm]) AND {canonical} = c.vm AND {started}
      ),
      usage_dashboard_hourly_accounts AS MATERIALIZED (
        SELECT r.*
        FROM owner_cut c
        JOIN usage_dashboard_hourly_accounts r ON r.vm_id = c.vm
          AND (r.bucket_start >= c.day_end::timestamptz{pruned_hours})
      ),
      ",
        canonical = canonical_vm_id_sql("u.vm_id", "u.via"),
        started = started_since_sql("u.", "c.since", "c.day_end"),
    );
    // Both builders open with their own `WITH`.
    q.sql = q.sql.replacen("WITH ", &ctes, 1);
    q
}

/// Bind every placeholder as text: `$n` → `$n::text` (node-postgres sends untyped text; the
/// server's casts — `::timestamptz`, `CAST(… AS INTEGER)` — then parse it exactly as for Node).
pub fn text_bound_sql(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 64);
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            out.push_str(&sql[last..end]);
            out.push_str("::text");
            last = end;
            i = end;
        } else {
            i += 1;
        }
    }
    out.push_str(&sql[last..]);
    out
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

/// `read_rollup_state` under a savepoint, so that a missing table does not abort the transaction.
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

// ----------------------------------------------------------------------------- JS helpers

fn jn(x: f64) -> Value {
    number_value(x)
}

/// `Number(v || 0)`.
fn num_or0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(x),
        _ => 0.0,
    }
}

/// `Number(v) || 0`.
fn num_or0_after(v: Option<&Value>) -> f64 {
    let x = match v {
        None => f64::NAN,
        Some(x) => to_number(x),
    };
    if x.is_nan() || x == 0.0 { 0.0 } else { x }
}

/// pricing.mjs `n(v)`: finite and positive, else 0.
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

/// `emptyCostBucket()`.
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

/// The repo's `sumCostBuckets(rows)`: pricing.mjs `sumCostBuckets` + `prompt_tokens`.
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

/// `{ ...a, ...b }`.
fn spread(mut a: Obj, b: Obj) -> Obj {
    for (k, v) in b {
        a.insert(k, v);
    }
    a
}

/// `{ ...bucket, ...cacheHitStats(bucket) }`.
fn with_hit_stats(bucket: Obj) -> Obj {
    let stats = crate::p10::dashboard::cache_hit_stats(&Value::Object(bucket.clone()));
    spread(bucket, stats)
}

/// `readRollupBucket(row, prefix, { roundCosts, emptyWithoutPrompt })`.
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

/// `mergeCostBucketPair(a, b, { roundCosts, emptyWithoutPrompt })`.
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

/// `totalTokens(row)`.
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

/// `resolveAccountWindow(windows, row)`.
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

/// `shanghaiDayStartIso(new Date(now))`: Asia/Shanghai is UTC+8 without DST.
pub fn shanghai_day_start_iso(now: i64) -> String {
    const OFF: i64 = 8 * 3_600_000;
    const DAY: i64 = 86_400_000;
    iso((now + OFF).div_euclid(DAY) * DAY - OFF)
}

// --------------------------------------------------------------------------- unpack / assemble

/// One unpacked rollup row: raw row, optional (5h, 7d, fable) utilisation, assembled object.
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

/// `_unpackBillingRollupRows(rows, { aligned, wantFable })`.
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

/// BILLFIX: [`slot_fold`] for the health rows (keyed by the same `(account_id, vm_id)`);
/// [`format_health`] then adds the folded buckets onto the account's.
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

/// `_formatHealthBuckets(rows, { now, slots, slotMs, start, vmId: null })`.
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
            // The grouped query always yields slot_idx; Node's created_at fallback is the
            // ungrouped query's.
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

/// `_assembleBillingStats(...)` for the SQL-rollup path (`events == null`).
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
    // Stable sort, `right.total_cost - left.total_cost`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_cache_key_matches_first_seen_sql_rules_and_exact_window_starts() {
        let w =
            |acc: &str, vm: &str, r5: &str| json!({"account_id": acc, "vm_id": vm, "reset_5h": r5});
        let now = parse_iso("2027-01-15T10:00:30.000Z").unwrap();
        let disjoint = [
            w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
            w("acct-2", "vm-2", "2027-01-15T13:30:00.000Z"),
        ];
        let disjoint_rev = [disjoint[1].clone(), disjoint[0].clone()];
        // Disjoint (account, vm) rows keep an order-independent key.
        assert_eq!(cache_key(&disjoint), cache_key(&disjoint_rev));
        assert_eq!(
            cache_key_at(&disjoint, now),
            cache_key_at(&disjoint_rev, now)
        );
        // Duplicate (account, vm) keys follow SQL's first-seen-wins rule: swapping the winner
        // changes the computed window and MUST change the cache key.
        let dup_a = [
            w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
            w("acct-1", "vm-1", "2027-01-15T14:00:00.000Z"),
        ];
        let dup_b = [dup_a[1].clone(), dup_a[0].clone()];
        assert_ne!(cache_key(&dup_a), cache_key(&dup_b));
        assert_ne!(cache_key_at(&dup_a, now), cache_key_at(&dup_b, now));
        // Duplicate account_id across different vm_ids changes `win_acc` first-seen winner.
        let acc_dup_a = [
            w("acct-1", "vm-1", "2027-01-15T12:00:00.000Z"),
            w("acct-1", "vm-2", "2027-01-15T14:00:00.000Z"),
        ];
        let acc_dup_b = [acc_dup_a[1].clone(), acc_dup_a[0].clone()];
        assert_ne!(cache_key(&acc_dup_a), cache_key(&acc_dup_b));
        assert_ne!(cache_key_at(&acc_dup_a, now), cache_key_at(&acc_dup_b, now));
        // Exact window starts (no 60s flooring): sub-minute shifts and past vs future resets
        // straddling `now` inside the same minute MUST produce distinct keys.
        let past_in_minute = [w("acct-1", "vm-1", "2027-01-15T10:00:10.000Z")];
        let future_in_minute = [w("acct-1", "vm-1", "2027-01-15T10:00:50.000Z")];
        let shifted_1s = [w("acct-1", "vm-1", "2027-01-15T10:00:51.000Z")];
        assert_ne!(
            cache_key_at(&past_in_minute, now),
            cache_key_at(&future_in_minute, now),
            "past reset (window start = r) vs future reset (window start = r - 5h) must not collide"
        );
        assert_ne!(
            cache_key_at(&future_in_minute, now),
            cache_key_at(&shifted_1s, now),
            "exact window start must not be coarsened to a minute"
        );
        // Equivalent representations of the same instant (epoch seconds vs ISO) share one key.
        let epoch_s = [json!({"account_id": "acct-2", "vm_id": "vm-2", "reset_5h": 1_800_000_000})];
        let iso_s =
            [json!({"account_id": "acct-2", "vm_id": "vm-2", "reset_5h": iso(1_800_000_000_000)})];
        assert_eq!(cache_key_at(&epoch_s, now), cache_key_at(&iso_s, now));
        assert_eq!(cache_key_at(&[], now), "rolling");
    }

    #[test]
    fn a_drifting_reset_keeps_the_cached_copy_and_a_finished_window_does_not() {
        let w =
            |acc: &str, vm: &str, r7: &str| json!({"account_id": acc, "vm_id": vm, "reset_7d": r7});
        let now = parse_iso("2027-01-15T10:00:30.000Z").unwrap();
        let key = |rows: &[Value]| shared_cache_key_at(rows, now);
        let a = w("acct-1", "vm-1", "2027-01-18T12:00:00.000Z");
        let b = w("acct-2", "vm-2", "2027-01-18T13:30:00.000Z");
        let base = key(&[a.clone(), b.clone()]);
        assert_eq!(base, key(&[b.clone(), a.clone()]));
        assert_eq!(
            base,
            key(&[w("acct-1", "vm-1", "2027-01-18T12:00:01.000Z"), b.clone()])
        );
        // The window ended, an account joined, or another row now decides the account's window.
        assert_ne!(
            base,
            key(&[w("acct-1", "vm-1", "2027-01-15T10:00:10.000Z"), b.clone()])
        );
        assert_ne!(base, key(std::slice::from_ref(&a)));
        let twin = w("acct-1", "vm-3", "2027-01-19T12:00:00.000Z");
        assert_ne!(key(&[a.clone(), twin.clone()]), key(&[twin, a]));
        assert_eq!(key(&[]), "rolling");
    }

    #[tokio::test]
    async fn slot_accounts_cache_respects_bypass_and_generation_after_invalidate() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::new(store));
        let stats = BillingStats::new(usage);
        let calls = Arc::new(AtomicUsize::new(0));
        let current = Arc::new(parking_lot::Mutex::new("acct-a".to_owned()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(parking_lot::Mutex::new(Some(release_rx)));
        {
            let calls = calls.clone();
            let current = current.clone();
            let entered_tx = entered_tx.clone();
            let release_rx = release_rx.clone();
            stats.set_slot_accounts(Arc::new(move || {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let snap = current.lock().clone();
                if n == 3 {
                    // Signal that the slow scan started before account switch, then wait for
                    // invalidate_slot_bindings() to run before returning the stale snapshot.
                    if let Some(tx) = entered_tx.lock().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx.lock().take() {
                        let _ = rx.recv();
                    }
                }
                vec![("vm-1".to_owned(), snap)]
            }));
        }
        // 1. Initial load caches acct-a within the 5s TTL.
        assert_eq!(
            stats.slot_accounts(1_000, false).await.as_slice(),
            &[("vm-1".to_owned(), "acct-a".to_owned())]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Account switches A -> B within 5s: bypass=true must NOT reuse cached acct-a.
        *current.lock() = "acct-b".to_owned();
        assert_eq!(
            stats.slot_accounts(2_000, true).await.as_slice(),
            &[("vm-1".to_owned(), "acct-b".to_owned())]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Cached value is now acct-b.
        assert_eq!(
            stats.slot_accounts(2_500, false).await.as_slice(),
            &[("vm-1".to_owned(), "acct-b".to_owned())]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 3. Slow scan #3 starts while account is acct-b, then account switches to acct-c and
        //    invalidate_slot_bindings() runs BEFORE scan #3 finishes. Scan #3 must NOT backfill
        //    stale acct-b into the cache.
        stats.invalidate_slot_bindings();
        let s3 = stats.clone();
        let inflight = tokio::spawn(async move { s3.slot_accounts(3_000, false).await });
        entered_rx.await.expect("scan #3 started");
        *current.lock() = "acct-c".to_owned();
        stats.invalidate_slot_bindings();
        release_tx.send(()).expect("release scan #3");
        let stale_ret = inflight.await.unwrap();
        assert_eq!(
            stale_ret.as_slice(),
            &[("vm-1".to_owned(), "acct-b".to_owned())]
        );
        // Next non-bypass read must scan fresh acct-c (not cached stale acct-b).
        assert_eq!(
            stats.slot_accounts(3_100, false).await.as_slice(),
            &[("vm-1".to_owned(), "acct-c".to_owned())]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn singleflight_dropped_caller_still_completes_and_clears_inflight() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let opts = gateway_store::PgPoolOptions {
            connect_timeout: std::time::Duration::from_millis(200),
            create_timeout: std::time::Duration::from_millis(200),
            wait_timeout: std::time::Duration::from_millis(200),
            ..Default::default()
        };
        let pool =
            gateway_store::build_pg_pool_with_options("postgres://127.0.0.1:1/unused", &opts)
                .expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::new(store));
        let stats = BillingStats::new(usage);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let finished_scan = Arc::new(AtomicBool::new(false));
        let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(parking_lot::Mutex::new(Some(release_rx)));
        {
            let entered_tx = entered_tx.clone();
            let release_rx = release_rx.clone();
            let finished_scan = finished_scan.clone();
            stats.set_slot_accounts(Arc::new(move || {
                if let Some(tx) = entered_tx.lock().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().take() {
                    let _ = rx.recv();
                }
                finished_scan.store(true, Ordering::SeqCst);
                vec![("vm-1".to_owned(), "acct-a".to_owned())]
            }));
        }

        // Start a singleflight compute and drop its sole caller mid-flight (simulating an HTTP
        // disconnect or outer timeout while PG transactions are in flight).
        let caller = {
            let stats = stats.clone();
            tokio::spawn(async move {
                let _ = stats
                    .singleflight(
                        "dropped-key",
                        Arc::new(Vec::new()),
                        1_000,
                        false,
                        SlotFold::Slots,
                    )
                    .await;
            })
        };
        entered_rx.await.expect("singleflight entered compute_with");
        assert!(stats.inflight.lock().contains_key("dropped-key"));
        caller.abort();
        let _ = caller.await;

        // Release the blocked step: the flight must still run to completion on its own task and
        // remove itself from `inflight` instead of staying frozen forever holding PG connections.
        release_tx.send(()).expect("release slot_accounts");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while stats.inflight.lock().contains_key("dropped-key") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "dropped singleflight caller left orphaned entry frozen in BillingStats::inflight"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(finished_scan.load(Ordering::SeqCst));
    }

    #[test]
    fn health_query_minute_bucket_is_anchored_to_utc() {
        // `SUBSTR(created_at, 1, 16)` drops the `Z`; casting it bare would read it in the PG
        // session TimeZone (compose `TZ`) and shift every health slot by the zone offset.
        let (q, _, _) = health_query(1_797_487_200_000, 48, 30);
        assert!(
            q.sql.contains("(bucket || ':00Z')::timestamptz"),
            "{}",
            q.sql
        );
        assert!(!q.sql.contains("bucket::timestamptz"), "{}", q.sql);
    }

    #[test]
    fn lifetime_accounts_merge_archive_and_all_retained_token_buckets_by_recorded_identity() {
        let keys = [
            "claude-account",
            "openai:codex-account",
            "env-01",
            "gemini:slot:env-01",
            "gemini:credential",
        ];
        let archive =
            keys.map(|key| json!({"account_id": key, "total_cost": 4, "total_tokens": 40}));
        let mut retained = keys
            .map(|key| {
                json!({
                    "account_id": "vm-01", "vm_id": "vm-01", "lifetime_account_id": key,
                    "all_requests": 1, "all_total_cost": 2.5,
                    "all_input_tokens": 15, "all_output_tokens": 5,
                    "all_cache_read_tokens": 30, "all_cache_creation_tokens": 10,
                })
            })
            .to_vec();
        retained.push(json!({"account_id": "vm-01", "vm_id": "vm-01", "all_total_cost": 99}));
        let result = assemble(
            Assemble {
                windows: &[],
                now: 0,
                today_start: "",
                five_h_start: "",
                seven_d_start: "",
                lifetime_rows: archive.to_vec(),
                coverage: None,
            },
            unpack(&retained, false, false),
            HashMap::new(),
        );
        assert_eq!(
            result["lifetime_accounts"],
            json!(keys.map(|key| json!({
                "account_id": key, "total_cost": 6.5, "total_tokens": 100,
            })))
        );
    }

    #[test]
    fn agg_rollup_query_keeps_pre_prune_hourly_accounts_and_avoids_archive_double_count() {
        let now = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
        let sealed = parse_iso("2026-12-17T14:00:00.000Z").unwrap();
        let pruned = parse_iso("2026-12-09T06:53:09.416Z").unwrap();
        let b = Bounds {
            windows: &[],
            today_start: "2026-12-16T16:00:00.000Z",
            five_h_start: "2026-12-17T10:00:00.000Z",
            seven_d_start: "2026-12-10T15:00:00.000Z",
            now,
            slot_accounts: &[],
            cut: false,
        };
        let q = agg_rollup_query(&b, sealed, Some(pruned)).expect("rollup query must stay active");
        // Must NOT drop pre-prune hourly_accounts buckets with `r.bucket_start >= ...` in WHERE.
        let rollup_where = q
            .sql
            .split("FROM usage_dashboard_hourly_accounts r")
            .nth(1)
            .and_then(|s| s.split("UNION ALL").next())
            .unwrap_or("");
        assert!(
            !rollup_where.contains("r.bucket_start >="),
            "WHERE must not drop pre-prune hourly_accounts:\n{rollup_where}"
        );
        assert!(
            q.sql.contains("AS in_lifetime"),
            "must split in_lifetime from in_all:\n{}",
            q.sql
        );
        assert!(
            q.sql.contains("FALSE AS in_all") && q.sql.contains("TRUE AS in_lifetime"),
            "surviving mid-hour head scan must feed lifetime only:\n{}",
            q.sql
        );
        // Even when pruned_through is in/after sealed hour, rollup still serves pre-prune history.
        assert!(agg_rollup_query(&b, sealed, Some(sealed + 60_000)).is_some());

        // Assemble must preserve pre-prune account totals without double-counting archive in lifetime_accounts.
        let rows = vec![json!({
            "account_id": "acct-1",
            "vm_id": "vm-1",
            "lifetime_account_id": "life-1",
            "all_requests": 10,
            "all_total_cost": 187.5,
            "all_input_tokens": 1000,
            "all_output_tokens": 200,
            "all_cache_read_tokens": 0,
            "all_cache_creation_tokens": 0,
            "lifetime_requests": 2,
            "lifetime_total_cost": 17.5,
            "lifetime_total_tokens": 200,
        })];
        let result = assemble(
            Assemble {
                windows: &[],
                now,
                today_start: b.today_start,
                five_h_start: b.five_h_start,
                seven_d_start: b.seven_d_start,
                lifetime_rows: vec![json!({
                    "account_id": "life-1",
                    "total_cost": 170.0,
                    "total_tokens": 1000,
                })],
                coverage: None,
            },
            unpack(&rows, false, false),
            HashMap::new(),
        );
        assert_eq!(result["total"]["total_cost"], json!(187.5));
        assert_eq!(result["accounts"][0]["total_cost"], json!(187.5));
        assert_eq!(
            result["lifetime_accounts"],
            json!([{"account_id": "life-1", "total_cost": 187.5, "total_tokens": 1200}])
        );
    }

    fn split_windows(now: i64) -> Vec<Value> {
        vec![
            json!({"account_id": "acct-1", "vm_id": "vm-1",
                "reset_5h": iso(now + 2 * 3_600_000 + 17 * 60_000 + 13_000),
                "reset_7d": iso(now + 3 * 86_400_000 + 41 * 60_000),
                // A past reset is the window start itself: a fable-only boundary in an hour (08:00)
                // holding both a fable (g=55) and a non-fable (g=61) acct-1 row.
                "reset_7d_oi": iso(now - 6 * 3_600_000 - 50 * 60_000)}),
            json!({"account_id": "acct-2", "vm_id": "vm-2",
                "reset_5h": iso(now + 3_600_000 + 29 * 60_000)}),
            json!({"account_id": "acct-3", "vm_id": "vm-3"}),
        ]
    }

    #[test]
    fn split_hours_replaces_only_the_boundary_account_tuples() {
        let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
        let sealed = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
        let windows = split_windows(now);
        let b = Bounds {
            windows: &windows,
            today_start: "2026-12-16T16:00:00.000Z",
            five_h_start: &iso(now - WINDOW_5H_MS),
            seven_d_start: &iso(now - WINDOW_7D_MS),
            now,
            slot_accounts: &[("vm-3".into(), "acct-3b".into())],
            cut: false,
        };
        let q = agg_rollup_query(&b, sealed, None).expect("rollup");
        // Rollup rows leave by their full key, never by the hour alone (the old anti-join dropped
        // every account of a split hour and re-read the whole hour from usage_logs).
        assert!(q.sql.contains(SPLIT_KEY_ANTI_JOIN), "{}", q.sql);
        assert!(
            !q.sql.contains(
                "NOT EXISTS (SELECT 1 FROM split_hours sh WHERE sh.bucket_start = r.bucket_start)"
            ),
            "{}",
            q.sql
        );
        // The replaced tuples are chosen after window resolution (same joins + slot fold as
        // `scoped`), and fable boundaries only replace fable tuples.
        let keys = q.sql.split("split_hours(").next().unwrap_or("");
        assert!(keys.contains("LEFT JOIN win_exact we"), "{keys}");
        assert!(keys.contains("LEFT JOIN slot_acct fa"), "{keys}");
        assert!(keys.contains("base.k_fable = 1 AND"), "{keys}");
        assert!(keys.contains("r.has_negative = 1"), "{keys}");
        // Raw rows are read per replaced slot and matched to the aggregator's key expressions.
        assert!(q.sql.contains("u.vm_id = ANY(sh.vm_ids)"), "{}", q.sql);
        assert!(q.sql.contains(&split_key_match_sql()), "{}", q.sql);
        // Rolling (no windows) has no negative split and only the global boundaries.
        let rolling = Bounds { windows: &[], ..b };
        let rq = agg_rollup_query(&rolling, sealed, None).expect("rollup");
        assert!(!rq.sql.contains("has_negative = 1"), "{}", rq.sql);
    }

    #[test]
    fn pg_opt_text_array_and_unnest_cte_keep_params_constant_for_hundreds_of_windows() {
        assert_eq!(
            pg_opt_text_array(&[
                Some("a".into()),
                Some(String::new()),
                None,
                Some("NULL".into()),
                Some("x\"y\\z".into()),
            ]),
            r#"{"a","",NULL,"NULL","x\"y\\z"}"#
        );
        assert_eq!(
            text_bound_sql("SELECT CAST($1 AS TEXT[]), $12, $foo, $"),
            "SELECT CAST($1::text AS TEXT[]), $12::text, $foo, $"
        );
        let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
        let sealed = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
        let windows: Vec<Value> = (0..341)
            .map(|i| {
                json!({
                    "account_id": format!("acct-{i}"),
                    "vm_id": format!("vm-{i}"),
                    "reset_5h": iso(now + 3_600_000 + i * 1_000),
                    "reset_7d": iso(now + 2 * 86_400_000 + i * 1_000),
                })
            })
            .collect();
        let b = Bounds {
            windows: &windows,
            today_start: "2026-12-16T16:00:00.000Z",
            five_h_start: &iso(now - WINDOW_5H_MS),
            seven_d_start: &iso(now - WINDOW_7D_MS),
            now,
            slot_accounts: &[],
            cut: false,
        };
        let q = agg_rollup_query(&b, sealed, None).expect("rollup");
        assert!(q.params.0.len() <= 25, "params={}", q.params.0.len());
        assert!(q.sql.contains("SELECT * FROM unnest("), "{}", q.sql);
    }

    /// A migrated schema of its own (`None` without `VM2API_TEST_PG_URL`): the admin pool, the
    /// schema's name, its pool and its store.
    async fn pg_schema(
        tag: &str,
    ) -> Option<(
        gateway_store::PgPool,
        String,
        gateway_store::PgPool,
        vm2_store::Store,
    )> {
        let Some(url) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return None;
        };
        let schema = format!(
            "{tag}_{}_{}",
            std::process::id(),
            chrono_like_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{url}{sep}options=-csearch_path%3D{schema}");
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
        let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        Some((admin, schema, pool, store))
    }

    async fn drop_schema(admin: &gateway_store::PgPool, schema: &str) {
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }

    /// The aggregator's lock covers the database, not the schema: tests that aggregate at the same
    /// time make each other skip.
    async fn aggregate(deps: &crate::usage::UsageDeps) {
        let state = crate::aggregator::AggState::new();
        let opts = crate::aggregator::AggOptions {
            full_backfill: true,
            ..Default::default()
        };
        while crate::aggregator::run_aggregation(deps, &state, opts)
            .await
            .expect("aggregate")
            .reason
            == Some("lock_busy")
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Old (`split_hours` by hour), new (`split_keys` by tuple) and raw statements over one live
    /// PG18 dataset: every value must agree. Needs `VM2API_TEST_PG_URL` (skips otherwise).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_split_hours_rewrite_matches_raw_scan() {
        let Some((admin, schema, pool, store)) = pg_schema("billsplit").await else {
            return;
        };
        let c = pool.get().await.expect("conn");
        let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
        // 6 slots (one Gemini, one with a slot-keyed account), 5 days of rows every 7 minutes,
        // fable rows, an error, a vm-less row, a negative adjustment, and the live tail.
        c.batch_execute(&format!(
            "INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               usage_account_id, model, pricing_model, input_tokens, output_tokens, cache_read_tokens,
               cache_creation_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost)
             SELECT 'r'||g, 'q'||g,
               to_char(to_timestamp(({now} - g * 420000 - (g % 13) * 1000) / 1000.0) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
               CASE WHEN g % 17 = 0 THEN 500 ELSE 200 END,
               CASE WHEN g % 29 = 0 THEN NULL ELSE 'vm-'||(g % 6) END,
               CASE WHEN g % 6 = 5 THEN 'craggemini' ELSE 'claude' END,
               CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
               CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
               CASE WHEN g % 19 = 0 THEN 'life-'||(g % 6) END,
               CASE WHEN g % 5 = 0 THEN 'claude-fable-5-2' ELSE 'claude-sonnet-5-5' END, 'claude-sonnet-5-5',
               100 + g % 50, 20 + g % 9, g % 300, g % 40,
               0.01 * (g % 7), 0.02 * (g % 5), 0.001 * (g % 11), 0.003 * (g % 3),
               0.01 * (g % 7) + 0.02 * (g % 5) + 0.001 * (g % 11) + 0.003 * (g % 3)
             FROM generate_series(1, 1100) g;
             INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               model, pricing_model, input_tokens, output_tokens, input_cost, total_cost)
             VALUES ('neg1', 'qneg1', '{}', 200, 'vm-1', 'claude', 'acct-1', 'acct-1', 'claude-sonnet-5-5',
               'claude-sonnet-5-5', -40, 0, -0.75, -0.75);
             -- Neighbours that must stay on the rollup: another lifetime of the negative tuple's
             -- hour, and acct-2 on vm-1 (same lifetime, fable like acct-1's g=25 row) in the hour
             -- acct-1's 5h boundary splits.
             INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               usage_account_id, model, pricing_model, input_tokens, output_tokens, input_cost, total_cost)
             VALUES ('life9', 'qlife9', '{}', 200, 'vm-1', 'claude', 'acct-1', 'acct-1', 'life-9',
               'claude-sonnet-5-5', 'claude-sonnet-5-5', 70, 7, 0.31, 0.31),
               ('a2v1', 'qa2v1', '{}', 200, 'vm-1', 'claude', 'acct-2', 'acct-2', 'acct-1',
               'claude-fable-5-2', 'claude-sonnet-5-5', 90, 9, 0.47, 0.47);
             UPDATE usage_logs SET actual_cost = total_cost * 1.5;
             INSERT INTO settings (key, value) VALUES ('dashboard_rollup_schema_version', '2')
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;",
            iso(now - 26 * 3_600_000 - 11 * 60_000),
            iso(now - 26 * 3_600_000 - 2 * 60_000),
            iso(now - 2 * 3_600_000 - 41 * 60_000)
        ))
        .await
        .expect("seed");
        drop(c);
        let deps = crate::usage::UsageDeps::new(store);
        aggregate(&deps).await;
        let c = pool.get().await.expect("conn");
        let state = crate::aggregator::read_rollup_state(&c)
            .await
            .expect("state");
        assert!(state.ready, "rollup must be ready");
        // Watermark is "now": seal the current hour boundary the way production reads it.
        let sealed = state.sealed_hour_ms.expect("sealed");
        let windows = split_windows(now);
        let five = iso(now - WINDOW_5H_MS);
        let seven = iso(now - WINDOW_7D_MS);
        let folds = [("vm-3".to_owned(), "acct-3b".to_owned())];
        let sorted = |mut rows: Vec<Value>| {
            rows.sort_by_key(|r| r.to_string());
            rows
        };
        for (label, wins) in [("aligned", &windows[..]), ("rolling", &[][..])] {
            let b = Bounds {
                windows: wins,
                today_start: "2026-12-16T16:00:00.000Z",
                five_h_start: &five,
                seven_d_start: &seven,
                now,
                slot_accounts: &folds,
                cut: false,
            };
            let new_q = agg_rollup_query(&b, sealed, state.pruned_through_ms).expect("agg");
            let new_rows = sorted(run(&c, &new_q).await.expect("new agg"));
            let raw_rows = sorted(run(&c, &rollup_query(&b)).await.expect("raw"));
            let strip = |rows: &[Value]| -> Vec<Value> {
                rows.iter()
                    .map(|r| {
                        let mut m = r.as_object().cloned().unwrap_or_default();
                        m.retain(|k, _| !k.starts_with("lifetime_") || k == "lifetime_account_id");
                        Value::Object(m)
                    })
                    .collect()
            };
            assert_eq!(new_rows.len(), raw_rows.len(), "{label}: row count");
            let (n, r) = (strip(&new_rows), strip(&raw_rows));
            for (a, e) in n.iter().zip(&r) {
                for (k, ev) in e.as_object().unwrap() {
                    let av = &a[k];
                    match (av.as_f64(), ev.as_f64()) {
                        (Some(x), Some(y)) => {
                            assert!((x - y).abs() < 1e-9, "{label}: {k} {x} != {y}\n{a}\n{e}")
                        }
                        _ => assert_eq!(av, ev, "{label}: {k}"),
                    }
                }
            }
            // The executed plan replaces per-tuple keys (split_keys), not whole split hours.
            if label == "aligned" {
                let plan: Value = c
                    .query_one(
                        &format!(
                            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
                            text_bound_sql(&new_q.sql)
                        ),
                        &new_q
                            .params
                            .0
                            .iter()
                            .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
                            .collect::<Vec<_>>(),
                    )
                    .await
                    .expect("explain")
                    .get(0);
                assert!(plan.to_string().contains("split_keys"), "{plan}");
            }
        }
        // The full compute runs its statements on two connections; `/vms` folds slot-keyed rows
        // through the slot source, `/gemini`'s unfolded read never calls it (no cli-home scan).
        let stats = BillingStats::new(Arc::new(deps));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        stats.set_slot_accounts(Arc::new(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            folds.to_vec()
        }));
        let gemini = stats.get_rolling_unfolded(true).await.expect("unfolded");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let vms = stats.get(&[], true).await.expect("folded");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        for out in [&gemini, &vms] {
            assert!(out["lifetime_accounts"].is_array(), "{out}");
            assert!(
                out["accounts"].as_array().is_some_and(|a| !a.is_empty()),
                "{out}"
            );
        }
        let acc_ids = |v: &Value| -> Vec<String> {
            v["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| to_js_string(&r["account_id"]))
                .collect()
        };
        // Only the folded read renames vm-3's slot-keyed rows to its current account.
        assert!(acc_ids(&vms).iter().any(|a| a == "acct-3b"), "{vms}");
        assert!(!acc_ids(&gemini).iter().any(|a| a == "acct-3b"), "{gemini}");
        drop(c);
        drop_schema(&admin, &schema).await;
    }

    /// Every request costs another power of two, so a sum tells which ones it counts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pg_usage_since_owner_change_leaves_out_the_previous_tenant() {
        let Some((admin, schema, pool, store)) = pg_schema("billowner").await else {
            return;
        };
        let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
        let recent = parse_iso("2026-12-17T12:30:00.000Z").unwrap();
        let earlier = parse_iso("2026-12-14T09:30:00.000Z").unwrap();
        let c = pool.get().await.expect("conn");
        c.batch_execute(
            r#"INSERT INTO usage_logs (id, request_id, created_at, duration_ms, status, vm_id, via, account_id,
               final_account_id, model, pricing_model, input_tokens, total_cost, actual_cost, image_billing_snapshot)
             SELECT id, id, at, ms, 200, vm, via, 'acct', 'acct', 'claude-sonnet-5-5', 'claude-sonnet-5-5', 1,
               cost, cost, CASE WHEN via = 'codex-images' THEN '{"v":1,"locked":true,"mode":"per_image"}'::jsonb END
             FROM (VALUES
               -- Changed tenants at 12:30 today.
               ('a0', 'vm-1', 'claude', '2026-12-11T08:00:00.000Z', 1000, 256),
               ('a1', 'vm-1', 'claude', '2026-12-17T11:00:00.000Z', 1000, 1),
               ('a2', 'vm-1', 'claude', '2026-12-17T12:10:00.000Z', 1000, 2),
               -- Started at 12:20 for the previous tenant.
               ('a3', 'vm-1', 'claude', '2026-12-17T12:40:00.000Z', 1200000, 4),
               ('a4', 'vm-1', 'claude', '2026-12-17T12:45:00.000Z', 300000, 8),
               -- Started the moment the slot changed hands.
               ('a5', 'vm-1', 'claude', '2026-12-17T12:31:00.000Z', 60000, 16),
               ('a6', 'vm-1', 'claude', '2026-12-17T13:05:00.000Z', NULL, 32),
               -- An image key's row is dated by its start.
               ('a7', 'vm-1', 'codex-images', '2026-12-17T12:32:00.000Z', 300000, 64),
               ('a8', 'vm-1', 'claude', '2026-12-17T15:10:00.000Z', 1000, 128),
               -- Changed tenants at 09:30 three days ago.
               ('b1', 'vm-2', 'claude', '2026-12-14T09:10:00.000Z', 1000, 1),
               ('b2', 'vm-2', 'claude', '2026-12-14T10:10:00.000Z', 2700000, 2),
               ('b3', 'vm-2', 'claude', '2026-12-14T10:20:00.000Z', 1000, 4),
               ('b4', 'vm-2', 'claude', '2026-12-14T11:20:00.000Z', 1000, 64),
               ('b5', 'vm-2', 'claude', '2026-12-16T03:00:00.000Z', 1000, 16),
               ('b6', 'vm-2', 'claude', '2026-12-17T14:00:00.000Z', 1000, 32),
               -- Never changed tenants.
               ('c1', 'vm-3', 'claude', '2026-12-14T09:10:00.000Z', 1000, 1),
               ('c2', 'vm-3', 'claude', '2026-12-17T14:00:00.000Z', 1000, 2),
               -- A Gemini environment, and a slot with the same bare id.
               ('g1', 'env', 'craggemini', '2026-12-17T12:00:00.000Z', 1000, 1),
               ('g2', 'env', 'craggemini', '2026-12-17T13:00:00.000Z', 1000, 2),
               ('g3', 'gemini:env', 'gemini-images', '2026-12-17T13:10:00.000Z', 1000, 4),
               ('g4', 'env', 'claude', '2026-12-17T13:00:00.000Z', 1000, 8)
             ) t(id, vm, via, at, ms, cost);
             INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, slot_id, status,
               loaded_at, last_used_at, end_reason, created_at, updated_at)
             VALUES ('old', 'acct', 'anthropic', 'vm-2', 'superseded', '2026-12-01T00:00:00.000Z',
               '2026-12-14T10:10:00.000Z', 'owner_changed', '2026-12-01T00:00:00.000Z', '2026-12-14T10:10:00.000Z');
             INSERT INTO settings (key, value) VALUES ('dashboard_rollup_schema_version', '2')
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;"#,
        )
        .await
        .expect("seed");
        let deps = Arc::new(crate::usage::UsageDeps::new(store.clone()));
        let stats = BillingStats::new(deps.clone());
        let cuts =
            [("vm-1", recent), ("vm-2", earlier), ("gemini:env", recent)].map(|(vm, since_ms)| {
                OwnerCut {
                    vm: vm.to_owned(),
                    since_ms,
                }
            });
        // The account's window opened at 12:58.
        let aligned = [json!({"account_id": "acct", "vm_id": "vm-1",
            "reset_5h": "2026-12-17T17:58:00.000Z"})];
        // `[total, today, 7d, 5h]` per slot.
        let costs = |out: &Value| -> std::collections::BTreeMap<String, [f64; 4]> {
            out["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    let cost = |k: &str| r[k].as_f64().unwrap();
                    (
                        to_js_string(&r["vm_id"]),
                        [
                            cost("total_cost"),
                            cost("today_cost"),
                            cost("window_7d_cost"),
                            cost("window_5h_cost"),
                        ],
                    )
                })
                .collect()
        };
        let health = |out: &Value, vm: &str| -> f64 {
            let rows = out["accounts"].as_array().unwrap();
            let row = rows.iter().find(|r| r["vm_id"] == vm).unwrap();
            let buckets = row["health_24h"].as_array().unwrap();
            buckets.iter().map(|b| b[0].as_f64().unwrap()).sum()
        };
        for (step, vm_2) in [
            // Without a rollup, with one, and with the logs of the first days pruned: 10:00-11:00
            // on the 14th holds both tenants' requests and counts for neither.
            ("logs", 4.0 + 64.0 + 16.0 + 32.0),
            ("rollup", 4.0 + 64.0 + 16.0 + 32.0),
            ("pruned", 64.0 + 16.0 + 32.0),
        ] {
            match step {
                "rollup" => {
                    aggregate(&deps).await;
                    let state = crate::aggregator::read_rollup_state(&c).await.unwrap();
                    assert!(state.ready, "{state:?}");
                }
                "pruned" => c
                    .batch_execute(
                        "DELETE FROM usage_logs WHERE created_at < '2026-12-15T00:00:00.000Z';
                         INSERT INTO settings (key, value)
                           VALUES ('usage_logs_pruned_through', '\"2026-12-15T00:00:00.000Z\"');",
                    )
                    .await
                    .unwrap(),
                _ => {}
            }
            for (windows, five_h) in [(&[][..], 248.0), (&aligned[..], 160.0)] {
                let out = stats
                    .compute_since_owner_change(windows, &cuts, now, true)
                    .await
                    .unwrap();
                assert_eq!(
                    costs(&out),
                    [
                        ("gemini:env".to_owned(), [6.0; 4]),
                        ("vm-1".to_owned(), [248.0, 248.0, 248.0, five_h]),
                        ("vm-2".to_owned(), [vm_2, 32.0, vm_2, 32.0]),
                    ]
                    .into(),
                    "{step}"
                );
                assert_eq!(health(&out, "vm-1"), 5.0, "{step}");
                // Everybody else still sees both tenants.
                let shared = stats.compute(windows, now, true).await.unwrap();
                let all = costs(&shared);
                assert_eq!(all["vm-1"][0], 511.0, "{step}");
                assert_eq!(all["vm-2"][0], 119.0, "{step}");
                assert_eq!(all["vm-3"], [3.0, 2.0, 3.0, 2.0], "{step}");
                assert_eq!(health(&shared, "vm-1"), 8.0, "{step}");
            }
            // The drawer's own reads.
            let (vm, day) = (Some("vm-1"), json!(1));
            let hour = [
                json!("2026-12-17T12:00:00.000Z"),
                json!("2026-12-17T12:59:59.999Z"),
            ];
            for (since, by_model, last_day, last_hour) in [
                (Some(recent), 248.0, 248.0, 88.0),
                (
                    None,
                    if step == "pruned" { 255.0 } else { 511.0 },
                    255.0,
                    94.0,
                ),
            ] {
                let sum = |rows: &[Value]| -> f64 {
                    rows.iter().map(|r| r["total_cost"].as_f64().unwrap()).sum()
                };
                let models = crate::slot_usage::cost_by_model(&store, vm, None, since)
                    .await
                    .unwrap();
                assert_eq!(sum(&models), by_model, "{step} {since:?}");
                let days = crate::slot_usage::vm_usage_stats(&store, vm, &day, now, since)
                    .await
                    .unwrap();
                for k in ["history", "models", "endpoints"] {
                    let rows = days[k].as_array().unwrap();
                    assert_eq!(sum(rows), last_day, "{step} {since:?} {k}");
                }
                let window = crate::slot_usage::cost_between(
                    &store,
                    Some(&hour[0]),
                    Some(&hour[1]),
                    vm,
                    None,
                    since,
                )
                .await
                .unwrap();
                assert_eq!(
                    window["total_cost"].as_f64(),
                    Some(last_hour),
                    "{step} {since:?}"
                );
            }
        }
        drop(c);
        drop_schema(&admin, &schema).await;
    }

    fn chrono_like_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// `previous?.total_cost || 0`.
fn num_or_0_js(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(x),
        _ => 0.0,
    }
}

// --------------------------------------------------------------------------------- service

/// `billingStatsCacheKey(accountWindows)` (cache identity only): deduplicates by SQL
/// [`aligned_window_joins`]'s exact first-seen-wins rules (`exact`, `acc`, `vm`) and sorts each
/// unique-key table so disjoint reorders share one key while duplicate-key order changes stay distinct.
pub fn cache_key(windows: &[Value]) -> String {
    if windows.is_empty() {
        return "rolling".into();
    }
    let mut exact: Vec<Value> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Value> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Value> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    for w in windows {
        let s = |k: &str| match w.get(k) {
            Some(v) if truthy(v) => v.clone(),
            _ => Value::Null,
        };
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        let (r5, r7, rf) = (s("reset_5h"), s("reset_7d"), s("reset_7d_oi"));
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(json!({
                "account_id": acc,
                "vm_id": vm,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(json!({
                "account_id": acc,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(json!({
                "vm_id": vm,
                "reset_5h": r5,
                "reset_7d": r7,
                "reset_7d_oi": rf,
            }));
        }
    }
    exact.sort_by_cached_key(|w| {
        format!(
            "{}\0{}",
            to_js_string(&w["account_id"]),
            to_js_string(&w["vm_id"])
        )
    });
    acc_rules.sort_by_cached_key(|w| to_js_string(&w["account_id"]));
    vm_rules.sort_by_cached_key(|w| to_js_string(&w["vm_id"]));
    serde_json::to_string(&json!({ "exact": exact, "acc": acc_rules, "vm": vm_rules }))
        .unwrap_or_default()
}

/// Key of the cached copy: the accounts asked for and, per window, whether it is unknown, running
/// or over. Upstreams restate the same reset a second or so apart on every reading, and with
/// hundreds of accounts one drifting start would otherwise discard the whole aggregate.
fn shared_cache_key_at(windows: &[Value], now: i64) -> String {
    if windows.is_empty() {
        return "rolling".into();
    }
    let phase = |w: &Value, k: &str| {
        let r = crate::handlers::slots::quota::parse_reset_ms(w.get(k));
        match r.is_finite() {
            false => '-',
            true if r as i64 > now => 'r',
            true => 'o',
        }
    };
    let mut seen = std::collections::HashSet::new();
    let (mut accs, mut vms) = (
        std::collections::HashSet::new(),
        std::collections::HashSet::new(),
    );
    let mut rows: Vec<String> = Vec::with_capacity(windows.len());
    for w in windows {
        let (acc, vm) = (win_str(w, "account_id"), win_str(w, "vm_id"));
        if !seen.insert((acc.clone(), vm.clone())) {
            continue;
        }
        // The first row of an account or slot also decides that id's own window.
        rows.push(format!(
            "{acc}\0{vm}\0{}{}{}{}{}",
            phase(w, "reset_5h"),
            phase(w, "reset_7d"),
            phase(w, "reset_7d_oi"),
            u8::from(accs.insert(acc.clone())),
            u8::from(vms.insert(vm.clone())),
        ));
    }
    rows.sort_unstable();
    rows.join("\n")
}

/// Exact cache key matching SQL [`aligned_window_joins`]: applies first-seen-wins deduplication
/// per `(account, vm)`, `account`, and `vm`, and keys on the exact resolved window starts from
/// [`extra_window_since`] (no minute rounding, distinguishing past `r <= now` from future `r > now`).
pub fn cache_key_at(windows: &[Value], now: i64) -> String {
    if windows.is_empty() {
        return "rolling".into();
    }
    let mut exact: Vec<Value> = Vec::new();
    let mut exact_seen = std::collections::HashSet::new();
    let mut acc_rules: Vec<Value> = Vec::new();
    let mut acc_seen = std::collections::HashSet::new();
    let mut vm_rules: Vec<Value> = Vec::new();
    let mut vm_seen = std::collections::HashSet::new();
    for w in windows {
        let w5 = extra_window_since(w.get("reset_5h"), WINDOW_5H_MS, now)
            .map(iso)
            .map(Value::String)
            .unwrap_or(Value::Null);
        let w7 = extra_window_since(w.get("reset_7d"), WINDOW_7D_MS, now)
            .map(iso)
            .map(Value::String)
            .unwrap_or(Value::Null);
        let wf = if w.get("reset_7d_oi").is_some_and(truthy) {
            Value::String(
                extra_window_since(w.get("reset_7d_oi"), WINDOW_7D_MS, now)
                    .map(iso)
                    .unwrap_or_else(|| "rolling".into()),
            )
        } else {
            Value::Null
        };
        let acc = win_str(w, "account_id");
        let vm = win_str(w, "vm_id");
        if exact_seen.insert(format!("{acc}\0{vm}")) {
            exact.push(json!({
                "account_id": acc,
                "vm_id": vm,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
        if !acc.is_empty() && acc_seen.insert(acc.clone()) {
            acc_rules.push(json!({
                "account_id": acc,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
        if !vm.is_empty() && vm_seen.insert(vm.clone()) {
            vm_rules.push(json!({
                "vm_id": vm,
                "w5": w5,
                "w7": w7,
                "wf": wf,
            }));
        }
    }
    exact.sort_by_cached_key(|w| {
        format!(
            "{}\0{}",
            to_js_string(&w["account_id"]),
            to_js_string(&w["vm_id"])
        )
    });
    acc_rules.sort_by_cached_key(|w| to_js_string(&w["account_id"]));
    vm_rules.sort_by_cached_key(|w| to_js_string(&w["vm_id"]));
    serde_json::to_string(&json!({ "exact": exact, "acc": acc_rules, "vm": vm_rules }))
        .unwrap_or_default()
}

#[derive(Default, Clone)]
struct CoverageMeta {
    /// `undefined` = never read.
    schema_row: Option<Option<String>>,
    origin_row: Option<String>,
    pruned_row: Option<String>,
    fetched_at: i64,
}

type Flight = Shared<BoxFuture<'static, Result<Arc<Value>, String>>>;

/// BILLFIX: `(slot id, current account id)` of the Claude slots (vm2d: `accountIdOf(vm)` over the
/// slot records), read once per uncached compute. See [`slot_fold`].
pub type SlotAccountsFn = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

#[derive(Default)]
struct SlotAccountsCache {
    generation: u64,
    entry: Option<(i64, SlotAccounts)>,
}

/// `requestLog.billingStatsAsync` over the P4 store.
pub struct BillingStats {
    pub usage: Arc<UsageDeps>,
    meta: parking_lot::Mutex<(CoverageMeta, u64)>,
    inflight: parking_lot::Mutex<HashMap<String, (u64, Flight)>>,
    flight_seq: std::sync::atomic::AtomicU64,
    slot_accounts: std::sync::OnceLock<SlotAccountsFn>,
    /// Last slot → account read and when (ms) with generation guard: a burst of computes shares
    /// one scan, while `bypass` skips the cache and invalidation bumps `generation` so a
    /// pre-switch scan cannot backfill stale bindings after completion.
    slot_accounts_cache: parking_lot::Mutex<SlotAccountsCache>,
}

/// How long one slot → account read is reused.
const SLOT_ACCOUNTS_TTL_MS: i64 = 5_000;

/// A [`SlotAccountsFn`] result shared by the computes inside one TTL.
type SlotAccounts = Arc<Vec<(String, String)>>;

/// Whether a compute folds slot-keyed rows onto the slot's current account ([`slot_fold`]).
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

    /// The slot → account fold input, off the async workers (file I/O) and cached briefly.
    /// `bypass` skips cached reads; `generation` prevents scans started before an invalidation
    /// from backfilling stale account bindings after completion.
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

    /// BILLFIX: attach the slot → account source (first call wins). Unset = Node's statements.
    pub fn set_slot_accounts(&self, f: SlotAccountsFn) {
        let _ = self.slot_accounts.set(f);
    }

    /// Drop the cached slot → account mapping and bump its generation so any scan that started
    /// before an account switch cannot backfill stale bindings after completion.
    pub fn invalidate_slot_accounts(&self) {
        let mut g = self.slot_accounts_cache.lock();
        g.entry = None;
        g.generation = g.generation.wrapping_add(1);
    }

    /// Invalidate slot → account mappings and cached `billing-stats` entries on account/binding
    /// changes so post-switch reads never reuse old slot folds or cached responses.
    pub fn invalidate_slot_bindings(&self) {
        self.invalidate_slot_accounts();
        self.usage.cache.invalidate_namespace(SWR_NAMESPACE);
    }

    /// `invalidateBillingCache()`.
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

    /// `billingStatsAsync({ accountWindows, bypass })`.
    pub async fn get(
        self: &Arc<Self>,
        windows: &[Value],
        bypass: bool,
    ) -> Result<Arc<Value>, String> {
        self.get_with(windows, bypass, SlotFold::Slots).await
    }

    /// The rolling aggregate without the slot → account fold, for readers that only look at
    /// rows of their own (non-slot) ids — `/api/panel/gemini` reads `gemini:<env>` rows and
    /// lifetimes — so a Gemini poll never scans the Claude slots' `cli-home` credential files.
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
        let folded = |base: String| match fold {
            SlotFold::Slots => base,
            SlotFold::None => format!("{base}|unfolded"),
        };
        let key = folded(cache_key_at(windows, now));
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
        // The cached copy may already be FRESH_TTL_MS old, so it is shared across window starts
        // that merely drifted; the flight above still computes the exact windows it was given.
        let shared_key = folded(shared_cache_key_at(windows, now));
        let params = json!({ "ep": SWR_NAMESPACE, "scope": "pg", "winKey": shared_key });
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

    /// `{ accounts }` like [`Self::get`], counting only what the current tenants of `cuts` spent.
    /// One read for all of them, cached apart from the shared aggregate (the key names the cuts)
    /// but dropped together with it.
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
        // One snapshot for logs and rollup, as in `compute_with`.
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
                // Run the compute on its own task so dropping the sole caller (HTTP disconnect or
                // outer timeout) never leaves a lazy `Shared` future parked in `self.inflight`
                // holding open PostgreSQL transactions and pool connections forever.
                // Registered in `self.inflight` below before releasing `g`, so `InflightGuard`
                // always observes and removes its own entry on normal exit, error, or panic.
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

    /// `_computeBillingStatsAsync({ accountWindows, now, bypass })` (uncached).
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
        // BILLPERF: run watermark + main rollup + `account_lifetime_usage_archive` + coverage
        // metadata inside ONE `REPEATABLE READ READ ONLY` transaction with `SET LOCAL jit = off`
        // so retention cleanup cannot cause double-counting or gaps between `usage_logs`,
        // `usage_dashboard_hourly_accounts`, and `account_lifetime_usage_archive`. Only the
        // independent 24h health scan runs in parallel on a second heavy connection (also in a
        // read-only transaction with `SET LOCAL jit = off`).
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
            // `windows.length > MAX_INLINE_ALIGNED_WINDOWS` takes Node's event path; vm2d keeps the
            // SQL rollup (BILLING-01). Run `read_rollup_state` under a savepoint inside the
            // REPEATABLE READ snapshot: if the watermark table is missing, rolling back the
            // savepoint falls back to raw scan without aborting the transaction.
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
            // Read-only: commit only ends the transaction (and the `SET LOCAL`).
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
            // BILLPERF: per-statement timings (`state=1 lifetime=0 main=4100 health=40 ...`), so a
            // slow production load names its statement without another round of guessing.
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

/// `Date.parse(parseSetting(row) || '')` with `parseSetting` = `JSON.parse(row.value)` (null on error).
fn setting_ms(raw: Option<&str>) -> Option<f64> {
    let v: Value = serde_json::from_str(raw?).unwrap_or(Value::Null);
    if !truthy(&v) {
        return None;
    }
    vm2_core::jscompat_local::time::date_parse(&to_js_string(&v)).filter(|x| x.is_finite())
}

/// The coverage tail of `_computeBillingStatsAsync`.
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

/// [`crate::p10::dashboard::UsageTotals`] billing half for vm2d (`P4Totals.billing`).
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
