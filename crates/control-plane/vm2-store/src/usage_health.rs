//! Slot health reads of `usage_logs` (the row detail chart of `GET /api/panel/vms/:id/health` and
//! the Gemini environment's same chart).
//!
//! Ports usage-logs-repo.mjs `_healthBucketsGroupedQuery` (:2979, PostgreSQL branch),
//! `_formatHealthBuckets` (:3017), `healthBuckets` (:3045), `topErrors` (:3052) and
//! `vmIdMatchCond` (:449), with the shared predicates of usage-log-preds.mjs (`SLA_SUCCESS_PRED`,
//! `SLA_ERROR_PRED`) and dashboard-aggregator.mjs (`VALID_ISO_TS_SQL`, `canonicalUsageVmIdSql`).
//! The SQL text is Node's after `translateSqliteToPg` (`?` → `$n` in order); the row shaping is
//! Node's `Number(...)` coercions. Production runs on PostgreSQL only, so the SQLite slot
//! expression is not ported.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, number_value, string_to_number};
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;
use vm2_core::errors::class as ec;

/// `GEMINI_USAGE_VIA_LIST_SQL`.
pub const GEMINI_USAGE_VIA_LIST_SQL: &str = "('craggemini', 'gemini_api_key', 'gemini-images')";

/// `VALID_ISO_TS_SQL`.
pub const VALID_ISO_TS_SQL: &str = "(created_at IS NOT NULL AND LENGTH(created_at) >= 19 AND created_at >= '0000-01-01T00:00:00' AND created_at < '9999-12-31T23:59:59Z' AND SUBSTR(created_at, 5, 1) = '-' AND SUBSTR(created_at, 8, 1) = '-' AND SUBSTR(created_at, 11, 1) = 'T')";

/// `canonicalUsageVmIdSql(vmCol, viaCol)`.
pub fn canonical_usage_vm_id_sql(vm: &str, via: &str) -> String {
    format!(
        "CASE WHEN LOWER(COALESCE({via}, '')) IN {GEMINI_USAGE_VIA_LIST_SQL} AND NULLIF({vm}, '') IS NOT NULL AND {vm} NOT LIKE 'gemini:%' THEN 'gemini:' || {vm} ELSE NULLIF({vm}, '') END"
    )
}

fn success_pred() -> String {
    format!(
        "(status < 400 AND (error_code IS NULL OR error_code = '' OR error_code IN ({})))",
        ec::ignored_error_sql_list()
    )
}

fn error_pred() -> String {
    format!(
        "(status >= 400 OR (error_code IS NOT NULL AND error_code != '' AND error_code NOT IN ({})))",
        ec::ignored_error_sql_list()
    )
}

fn sla_ok_pred() -> String {
    format!(
        "(status = 429 OR (error_code IS NOT NULL AND error_code != '' AND error_code IN ({})))",
        ec::sla_ok_error_sql_list()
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

/// `String(vmId || '').trim()` (JS whitespace).
fn js_trim(s: &str) -> &str {
    crate::jscompat_local::js_trim(s)
}

/// `vmIdMatchCond(vmId)` with `?` placeholders numbered from `first` → `(sql, params)`.
pub fn vm_id_match_cond(vm_id: &str, first: usize) -> (String, Vec<String>) {
    let s = js_trim(vm_id);
    if let Some(rest) = s.strip_prefix("gemini:") {
        let raw = js_trim(rest);
        if !raw.is_empty() {
            return (
                format!(
                    "(vm_id = ${} OR (vm_id = ${} AND LOWER(COALESCE(via, '')) IN {GEMINI_USAGE_VIA_LIST_SQL}))",
                    first,
                    first + 1
                ),
                vec![s.to_owned(), raw.to_owned()],
            );
        }
    }
    (format!("vm_id = ${first}"), vec![s.to_owned()])
}

/// The `_healthBucketsGroupedQuery` text for PostgreSQL (`vm_id` filter or none).
pub fn health_buckets_sql(vm_id: Option<&str>) -> (String, Vec<String>) {
    let slot_expr = "LEAST(CAST($1 AS INTEGER) - 1, GREATEST(0, FLOOR(((EXTRACT(EPOCH FROM created_at::timestamptz) * 1000.0) - CAST($2 AS DOUBLE PRECISION)) / CAST($3 AS DOUBLE PRECISION))::int))";
    let (cond, params) = match vm_id.filter(|v| !v.is_empty()) {
        Some(v) => {
            let (c, p) = vm_id_match_cond(v, 6);
            (format!(" AND {c}"), p)
        }
        None => (String::new(), Vec::new()),
    };
    let ok = sla_success_pred();
    let err = sla_error_pred();
    let sql = format!(
        "
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        {vm} AS vm_id,
        {slot_expr} AS slot_idx,
        SUM(CASE WHEN {ok} THEN 1 ELSE 0 END) AS success,
        SUM(CASE WHEN {err} THEN 1 ELSE 0 END) AS errors
      FROM usage_logs
      WHERE created_at >= $4 AND created_at <= $5 AND {VALID_ISO_TS_SQL}
        AND (({ok}) OR ({err})){cond}
      GROUP BY 1, 2, 3
    ",
        vm = canonical_usage_vm_id_sql("vm_id", "via"),
    );
    (sql, params)
}

/// One grouped row of the health query (`{ account_id, vm_id, slot_idx, success, errors }`).
#[derive(Clone, Debug, PartialEq)]
pub struct HealthRow {
    pub account_id: Option<String>,
    pub vm_id: Option<String>,
    pub slot_idx: Option<f64>,
    pub success: f64,
    pub errors: f64,
}

/// `_formatHealthBuckets(rows, { slots, vmId })` for the grouped query (every row carries
/// `slot_idx`, so the `created_at` fallback never runs): `[(key, [[ok, err] × slots])]` in
/// first-seen key order (a JS `Map`).
pub fn format_health_buckets(
    rows: &[HealthRow],
    slots: usize,
    vm_id: Option<&str>,
) -> Vec<(String, Vec<[f64; 2]>)> {
    let mut out: Vec<(String, Vec<[f64; 2]>)> = Vec::new();
    for row in rows {
        let ok = row.success;
        let err = row.errors;
        // `if (!ok && !err) continue` (NaN is falsy too).
        let falsy = |x: f64| x == 0.0 || x.is_nan();
        if falsy(ok) && falsy(err) {
            continue;
        }
        let Some(i) = row.slot_idx else {
            continue;
        };
        if !(i.is_finite() && i.fract() == 0.0) || i < 0.0 || i >= slots as f64 {
            continue;
        }
        let i = i as usize;
        let key = match vm_id.filter(|v| !v.is_empty()) {
            Some(v) => v.to_owned(),
            None => format!(
                "{}\0{}",
                row.account_id.as_deref().unwrap_or("null"),
                row.vm_id.as_deref().unwrap_or("")
            ),
        };
        let pos = match out.iter().position(|(k, _)| *k == key) {
            Some(p) => p,
            None => {
                out.push((key, vec![[0.0, 0.0]; slots]));
                out.len() - 1
            }
        };
        out[pos].1[i][0] += ok;
        out[pos].1[i][1] += err;
    }
    out
}

/// `Number(x || 0)` of a PG numeric / bigint / text column.
fn col_num(row: &tokio_postgres::Row, idx: usize) -> f64 {
    use tokio_postgres::types::Type;
    let ty = row.columns()[idx].type_().clone();
    let v: Option<f64> = match ty {
        Type::INT8 => row
            .try_get::<_, Option<i64>>(idx)
            .ok()
            .flatten()
            .map(|n| n as f64),
        Type::INT4 => row
            .try_get::<_, Option<i32>>(idx)
            .ok()
            .flatten()
            .map(f64::from),
        Type::INT2 => row
            .try_get::<_, Option<i16>>(idx)
            .ok()
            .flatten()
            .map(f64::from),
        Type::FLOAT8 => row.try_get::<_, Option<f64>>(idx).ok().flatten(),
        Type::FLOAT4 => row
            .try_get::<_, Option<f32>>(idx)
            .ok()
            .flatten()
            .map(f64::from),
        _ => row
            .try_get::<_, Option<String>>(idx)
            .ok()
            .flatten()
            .map(|s| string_to_number(&s)),
    };
    v.unwrap_or(0.0)
}

fn col_str(row: &tokio_postgres::Row, idx: usize) -> Option<String> {
    row.try_get::<_, Option<String>>(idx).ok().flatten()
}

/// `{ [ok, err] × slots }` as JSON (`buckets[i] = [ok, err]`).
pub fn buckets_json(b: &[[f64; 2]]) -> Value {
    Value::Array(
        b.iter()
            .map(|[a, e]| json!([number_value(*a), number_value(*e)]))
            .collect(),
    )
}

/// The health reads over the store's heavy pool.
#[derive(Clone)]
pub struct UsageHealth {
    store: Store,
}

impl UsageHealth {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `healthBuckets({ now, vmId, slots, slotMin })`.
    pub async fn health_buckets(
        &self,
        now_ms: i64,
        vm_id: Option<&str>,
        slots: u32,
        slot_min: u32,
    ) -> Result<Vec<(String, Vec<[f64; 2]>)>> {
        let slot_ms = i64::from(slot_min) * 60_000;
        let start = now_ms - i64::from(slots) * slot_ms;
        let since = iso_from_ms(start);
        let until = iso_from_ms(now_ms);
        let (sql, extra) = health_buckets_sql(vm_id);
        // node-postgres sends JS numbers as untyped text; PG infers the parameter types from the
        // casts (`CAST($1 AS INTEGER)`, `CAST($2 AS DOUBLE PRECISION)`) and the TEXT column.
        let slots_i = slots as i32;
        let start_f = start as f64;
        let slot_ms_f = slot_ms as f64;
        let mut params: Vec<&(dyn ToSql + Sync)> =
            vec![&slots_i, &start_f, &slot_ms_f, &since, &until];
        for p in &extra {
            params.push(p);
        }
        let c = self.store.db().heavy().await?;
        let rows = c.query(&sql, &params).await?;
        let rows: Vec<HealthRow> = rows
            .iter()
            .map(|r| HealthRow {
                account_id: col_str(r, 0),
                vm_id: col_str(r, 1),
                slot_idx: r.try_get::<_, Option<i32>>(2).ok().flatten().map(f64::from),
                success: col_num(r, 3),
                errors: col_num(r, 4),
            })
            .collect();
        Ok(format_health_buckets(&rows, slots as usize, vm_id))
    }

    /// `topErrors({ vmId, since, limit })`.
    pub async fn top_errors(&self, vm_id: &str, since: &str, limit: f64) -> Result<Value> {
        let (cond, mut params) = vm_id_match_cond(vm_id, 1);
        let n = params.len();
        let sql = format!(
            "
      SELECT COALESCE(NULLIF(error_code, ''), CAST(status AS TEXT), 'error') AS code,
        MAX(status) AS status, COUNT(*) AS count, MAX(created_at) AS last_at
      FROM usage_logs
      WHERE {cond} AND created_at >= ${} AND {}
      GROUP BY 1 ORDER BY count DESC, last_at DESC LIMIT ${}
    ",
            n + 1,
            sla_error_pred(),
            n + 2
        );
        // `Math.max(1, Math.min(20, Number(limit) || 5))`.
        let lim = if limit == 0.0 || limit.is_nan() {
            5.0
        } else {
            limit
        };
        let lim = lim.clamp(1.0, 20.0);
        params.push(since.to_owned());
        // node-postgres sends the JS number as text; a fractional one (`2.5`) is not valid bigint
        // input, so Node's query throws. Same error here.
        if lim.fract() != 0.0 {
            return Err(crate::StoreError::Invalid(format!(
                "invalid input syntax for type bigint: \"{}\"",
                crate::jscompat_local::number_to_string(lim)
            )));
        }
        let lim_i = lim as i64;
        let c = self.store.db().heavy().await?;
        let mut refs: Vec<&(dyn ToSql + Sync)> = Vec::new();
        for p in &params {
            refs.push(p);
        }
        refs.push(&lim_i);
        let rows = c.query(&sql, &refs).await?;
        Ok(Value::Array(
            rows.iter()
                .map(|r| {
                    let status = r.try_get::<_, Option<i32>>(1).ok().flatten();
                    json!({
                        "code": col_str(r, 0),
                        "status": status.map_or(Value::Null, |s| json!(s)),
                        "count": number_value(col_num(r, 2)),
                        "last_at": col_str(r, 3),
                    })
                })
                .collect(),
        ))
    }
}
