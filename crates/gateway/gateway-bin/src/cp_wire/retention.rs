//! Request-log retention cleanup and account lifetime usage archiving, ported verbatim from
//! `vm2d/src/wire/retention.rs`:
//! - Archives referenced refusal evidence before pruning;
//! - Atomically archives expired `usage_logs` into `account_lifetime_usage_archive` and deletes
//!   them in `ctid`-bounded batches of 5,000 × up to 200 under PG advisory lock
//!   `vm2api_retention_cleanup_v1`;
//! - Monotonically advances `settings.usage_logs_pruned_through`;
//! - Prunes expired `request_log_debug` (by age and `maxMb` cap), `request_attempts`, orphaned
//!   `refusal_evidence_logs`, and legacy `<data>/request-logs/YYYY-MM-DD*` files;
//! - Removes expired / over-budget evidence files and their `evidence_files` rows
//!   (`routing.evidence`, the settings the panel shows);
//! - Prunes expired scheduler sticky bindings after a grace period for pending renewals;
//! - Registers Leader-gated `request-log-retention` job (15 s tick, 10 min interval).

use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

const DEFAULT_RETAIN_DAYS: f64 = 7.0;
const DEFAULT_DEBUG_RETAIN_DAYS: f64 = 3.0;
const DEFAULT_MAX_MB: f64 = 2048.0;
pub const CLEANUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const DEFAULT_CLEANUP_BATCH_SIZE: i64 = 5000;
const DEFAULT_CLEANUP_MAX_BATCHES: i64 = 200;
const RETENTION_LOCK_KEY: &str = "vm2api_retention_cleanup_v1";
const PRUNED_THROUGH_KEY: &str = "usage_logs_pruned_through";
const V2_WATERMARK_KEY: &str = "dashboard_rollup_v2_watermark";

const PG_AGGREGATION_WATERMARK_SQL: &str = "
SELECT
  (SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1) AS last_aggregated_at,
  (SELECT value FROM settings WHERE key = $1) AS v2_watermark
";

fn parse_setting_iso_ms(raw: Option<&str>) -> Option<f64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let text = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::String(s)) => s,
        Ok(_) => return None,
        Err(_) => trimmed.to_owned(),
    };
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    vm2_core::jscompat_local::time::date_parse(s).filter(|ms| ms.is_finite())
}

/// Guard `usage_logs` retention pruning against deleting unaggregated rows:
/// - Empty/invalid aggregation watermark or v2 watermark -> `Err(reason)` (skip usage prune).
/// - Otherwise clamp cutoff to `min(usage_cutoff, last_aggregated_at, v2_watermark)`.
pub fn resolve_effective_usage_cutoff(
    usage_cutoff: &str,
    last_aggregated_at: Option<&str>,
    v2_watermark: Option<&str>,
) -> std::result::Result<(String, bool), &'static str> {
    let wm_ms = last_aggregated_at
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|ms| ms.is_finite())
        .ok_or("aggregation_watermark_empty")?;
    let v2_ms = parse_setting_iso_ms(v2_watermark).ok_or("v2_watermark_empty")?;
    let safe_ms = wm_ms.min(v2_ms);
    let cutoff_ms =
        vm2_core::jscompat_local::time::date_parse(usage_cutoff).filter(|ms| ms.is_finite());
    if cutoff_ms.is_none_or(|c| c <= safe_ms) {
        return Ok((usage_cutoff.to_owned(), false));
    }
    let clamped = vm2_jscompat::time::iso_millis(safe_ms).ok_or("aggregation_watermark_empty")?;
    Ok((clamped, true))
}

/// Retention settings of the request log (`retainDays` / `debugRetainDays` / `maxMb`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetentionConfig {
    pub retain_days: f64,
    pub debug_retain_days: f64,
    pub max_mb: f64,
}

fn js_number_env(v: Option<&str>, dflt: f64) -> f64 {
    match v {
        Some(s) if !s.is_empty() => {
            vm2_core::jscompat_local::value::to_number(Some(&Value::String(s.to_owned())))
        }
        _ => dflt,
    }
}

impl RetentionConfig {
    pub fn from_env(env: &vm2_core::EnvMap) -> Self {
        let retain = js_number_env(env.get("KIN_REQUEST_LOG_RETAIN_DAYS"), DEFAULT_RETAIN_DAYS);
        let debug = js_number_env(
            env.get("KIN_REQUEST_LOG_DEBUG_RETAIN_DAYS"),
            DEFAULT_DEBUG_RETAIN_DAYS,
        );
        let max_mb = js_number_env(env.get("KIN_REQUEST_LOG_MAX_MB"), DEFAULT_MAX_MB);
        let retain_days = if retain.is_finite() && retain > 0.0 {
            retain
        } else {
            DEFAULT_RETAIN_DAYS
        };
        let mut debug_retain_days = if debug.is_finite() && debug > 0.0 {
            debug
        } else {
            DEFAULT_DEBUG_RETAIN_DAYS
        };
        if debug_retain_days > retain_days {
            debug_retain_days = retain_days;
        }
        let max_mb = if max_mb.is_finite() && max_mb >= 0.0 {
            max_mb
        } else {
            DEFAULT_MAX_MB
        };
        Self {
            retain_days,
            debug_retain_days,
            max_mb,
        }
    }

    pub fn apply(&mut self, v: &Value) {
        let num = |k: &str| -> Option<f64> {
            match v.get(k) {
                None | Some(Value::Null) => None,
                x => Some(vm2_core::jscompat_local::value::to_number(x)),
            }
        };
        if let Some(n) = num("retainDays") {
            if n.is_finite() && n > 0.0 {
                self.retain_days = n;
            }
        }
        if let Some(n) = num("debugRetainDays") {
            if n.is_finite() && n > 0.0 {
                self.debug_retain_days = n;
            }
        }
        if let Some(n) = num("maxMb") {
            if n.is_finite() && n >= 0.0 {
                self.max_mb = n;
            }
        }
        if self.debug_retain_days > self.retain_days {
            self.debug_retain_days = self.retain_days;
        }
    }

    /// `{ retainDays, debugRetainDays, maxMb }` of a routing `logging` block.
    pub fn logging_patch(logging: Option<&Value>) -> Value {
        let g = |k: &str| {
            logging
                .and_then(|l| l.get(k))
                .cloned()
                .unwrap_or(Value::Null)
        };
        json!({
            "retainDays": g("retain_days"),
            "debugRetainDays": g("debug_retain_days"),
            "maxMb": g("max_mb"),
        })
    }
}

/// Resolved cleanup cutoffs and limits for a single retention pass.
#[derive(Clone, Debug)]
pub struct CleanupOptions {
    pub now_iso: String,
    pub usage_cutoff: String,
    pub debug_cutoff: String,
    pub max_bytes: i64,
    pub batch_size: i64,
    pub max_batches: i64,
    pub advisory_lock: bool,
}

impl CleanupOptions {
    pub fn resolve(cfg: &RetentionConfig, now_ms: f64) -> Self {
        let z = |x: f64| {
            if x.is_nan() || x == 0.0 {
                None
            } else {
                Some(x)
            }
        };
        let retain = z(cfg.retain_days).unwrap_or(7.0).max(1.0);
        let mut debug = z(cfg.debug_retain_days).unwrap_or(3.0).max(1.0);
        if debug > retain {
            debug = retain;
        }
        let max_bytes = if cfg.max_mb > 0.0 {
            cfg.max_mb * 1024.0 * 1024.0
        } else {
            0.0
        };
        let iso = |ms: f64| vm2_jscompat::time::iso_millis(ms).unwrap_or_default();
        Self {
            now_iso: iso(now_ms),
            usage_cutoff: iso(now_ms - retain * 86_400_000.0),
            debug_cutoff: iso(now_ms - debug * 86_400_000.0),
            max_bytes: max_bytes.max(0.0) as i64,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE,
            max_batches: DEFAULT_CLEANUP_MAX_BATCHES,
            advisory_lock: true,
        }
    }
}

// --------------------------------------------------------------------------- SQL (verbatim)

const PG_LIFETIME_ACCOUNT_SQL: &str = "COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))";
const PG_TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";

fn ctid_archive_and_delete_usage_sql() -> String {
    format!(
        "
WITH doomed AS (
  SELECT ctid
  FROM usage_logs
  WHERE created_at < $1
  LIMIT $2
),
deleted AS (
  DELETE FROM usage_logs
  WHERE ctid IN (SELECT ctid FROM doomed)
  RETURNING
    usage_account_id,
    final_account_id,
    account_id,
    vm_id,
    actual_cost,
    input_tokens,
    output_tokens,
    cache_read_tokens,
    cache_creation_tokens
),
archived AS (
  INSERT INTO account_lifetime_usage_archive (account_id, total_cost, total_tokens)
  SELECT
    {PG_LIFETIME_ACCOUNT_SQL} AS acc_id,
    COALESCE(SUM(actual_cost), 0)::double precision AS total_cost,
    COALESCE(SUM({PG_TOTAL_TOKENS_SQL}), 0)::bigint AS total_tokens
  FROM deleted
  WHERE ({PG_LIFETIME_ACCOUNT_SQL}) IS NOT NULL
  GROUP BY 1
  ON CONFLICT (account_id) DO UPDATE SET
    total_cost = account_lifetime_usage_archive.total_cost + EXCLUDED.total_cost,
    total_tokens = account_lifetime_usage_archive.total_tokens + EXCLUDED.total_tokens
  RETURNING 1
)
SELECT
  (SELECT COUNT(*)::bigint FROM deleted) AS deleted_count,
  (SELECT COUNT(*)::bigint FROM archived) AS archived_accounts
"
    )
}

const CTID_DELETE_OLD_DEBUG_SQL: &str = "
WITH doomed AS (
  DELETE FROM request_log_debug
  WHERE ctid IN (
    SELECT ctid FROM request_log_debug WHERE ts < $1 LIMIT $2
  )
  RETURNING request_id, record_json
),
active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
archived AS (
  INSERT INTO refusal_evidence_logs (request_id, debug_json, created_at, updated_at)
  SELECT d.request_id, d.record_json, $3, $3
  FROM doomed d
  JOIN active_ids a ON a.request_id = d.request_id
  ON CONFLICT (request_id) DO UPDATE SET
    debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
    updated_at = EXCLUDED.updated_at
  RETURNING 1
)
SELECT (SELECT COUNT(*)::bigint FROM doomed) AS deleted_count
";

const DEBUG_SIZE_CUTOFF_SQL: &str = "
SELECT ts AS cutoff_ts, request_id AS cutoff_request_id
FROM (
  SELECT
    ts,
    request_id,
    SUM(OCTET_LENGTH(record_json)) OVER (
      ORDER BY ts DESC, request_id DESC
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
    ) AS cum_bytes
  FROM request_log_debug
) ranked
WHERE cum_bytes > $1
ORDER BY ts DESC, request_id DESC
LIMIT 1
";

const CTID_DELETE_DEBUG_UP_TO_CUTOFF_SQL: &str = "
WITH doomed AS (
  DELETE FROM request_log_debug
  WHERE ctid IN (
    SELECT ctid
    FROM request_log_debug
    WHERE ts < $1 OR (ts = $1 AND request_id <= $2)
    LIMIT $3
  )
  RETURNING request_id, record_json
),
active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
archived AS (
  INSERT INTO refusal_evidence_logs (request_id, debug_json, created_at, updated_at)
  SELECT d.request_id, d.record_json, $4, $4
  FROM doomed d
  JOIN active_ids a ON a.request_id = d.request_id
  ON CONFLICT (request_id) DO UPDATE SET
    debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
    updated_at = EXCLUDED.updated_at
  RETURNING 1
)
SELECT (SELECT COUNT(*)::bigint FROM doomed) AS deleted_count
";

const CTID_DELETE_OLD_ATTEMPTS_SQL: &str = "
DELETE FROM request_attempts
WHERE ctid IN (
  SELECT ctid FROM request_attempts WHERE started_at < $1 LIMIT $2
)
";

const PG_ARCHIVE_REFERENCED_SQL: &str = "
WITH active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
summaries AS (
  SELECT u.request_id, row_to_json(u)::text AS summary_json
  FROM usage_logs u
  JOIN active_ids a ON a.request_id = u.request_id
  LEFT JOIN refusal_evidence_logs e ON e.request_id = u.request_id
  WHERE e.summary_json IS NULL
),
debugs AS (
  SELECT d.request_id, d.record_json AS debug_json
  FROM request_log_debug d
  JOIN active_ids a ON a.request_id = d.request_id
  LEFT JOIN refusal_evidence_logs e ON e.request_id = d.request_id
  WHERE e.debug_json IS NULL
),
live_attempts AS (
  SELECT ra.request_id,
         ra.attempt_no::bigint AS attempt_no,
         COALESCE(ra.id::bigint, 0) AS sort_id,
         to_jsonb(ra) AS row_json,
         1 AS prio
  FROM request_attempts ra
  JOIN active_ids a ON a.request_id = ra.request_id
),
archived_attempts AS (
  SELECT e.request_id,
         CASE WHEN (elem->>'attempt_no') ~ '^-?[0-9]+$' THEN (elem->>'attempt_no')::bigint ELSE 0 END AS attempt_no,
         CASE WHEN (elem->>'id') ~ '^-?[0-9]+$' THEN (elem->>'id')::bigint ELSE 0 END AS sort_id,
         elem AS row_json,
         2 AS prio
  FROM refusal_evidence_logs e
  JOIN active_ids a ON a.request_id = e.request_id
  CROSS JOIN LATERAL jsonb_array_elements(
    CASE
      WHEN LEFT(LTRIM(e.attempts_json), 1) = '[' THEN e.attempts_json::jsonb
      ELSE '[]'::jsonb
    END
  ) AS elem
  WHERE e.attempts_json IS NOT NULL
    AND e.attempts_json <> ''
    AND EXISTS (SELECT 1 FROM live_attempts la WHERE la.request_id = e.request_id)
),
dedup_attempts AS (
  SELECT DISTINCT ON (request_id, attempt_no)
    request_id, attempt_no, sort_id, row_json
  FROM (
    SELECT * FROM live_attempts
    UNION ALL
    SELECT * FROM archived_attempts
  ) combined
  ORDER BY request_id, attempt_no, prio ASC, sort_id ASC
),
attempts AS (
  SELECT request_id,
         json_agg(row_json ORDER BY attempt_no ASC, sort_id ASC)::text AS attempts_json
  FROM dedup_attempts
  GROUP BY request_id
),
attempts_changed AS (
  SELECT at.request_id, at.attempts_json
  FROM attempts at
  LEFT JOIN refusal_evidence_logs e ON e.request_id = at.request_id
  WHERE e.attempts_json IS DISTINCT FROM at.attempts_json
),
merged AS (
  SELECT
    a.request_id,
    s.summary_json,
    d.debug_json,
    at.attempts_json
  FROM active_ids a
  LEFT JOIN summaries s ON s.request_id = a.request_id
  LEFT JOIN debugs d ON d.request_id = a.request_id
  LEFT JOIN attempts_changed at ON at.request_id = a.request_id
  WHERE s.summary_json IS NOT NULL
     OR d.debug_json IS NOT NULL
     OR at.attempts_json IS NOT NULL
)
INSERT INTO refusal_evidence_logs (
  request_id, summary_json, debug_json, attempts_json, created_at, updated_at
)
SELECT request_id, summary_json, debug_json, attempts_json, $1, $1
FROM merged
ON CONFLICT (request_id) DO UPDATE SET
  summary_json = COALESCE(EXCLUDED.summary_json, refusal_evidence_logs.summary_json),
  debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
  attempts_json = COALESCE(EXCLUDED.attempts_json, refusal_evidence_logs.attempts_json),
  updated_at = EXCLUDED.updated_at
";

const PG_ARCHIVE_EVIDENCE_REFS_SQL: &str = "
WITH active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
refs AS (
  SELECT a.request_id,
         json_agg(json_build_object(
           'evidence_id', f.evidence_id, 'kind', f.kind, 'path', f.path, 'sha256', f.sha256,
           'bytes', f.bytes, 'created_at', f.created_at, 'pinned_until', f.pinned_until
         ) ORDER BY f.created_at ASC)::text AS evidence_json
  FROM active_ids a
  JOIN evidence_files f
    ON f.request_id = a.request_id
    OR (f.kind = 'session_snapshot' AND f.hold = 1 AND f.session_key IN (
      SELECT r.session_key FROM evidence_files r
      WHERE r.request_id = a.request_id AND r.session_key IS NOT NULL))
  GROUP BY a.request_id
)
INSERT INTO refusal_evidence_logs (request_id, evidence_json, created_at, updated_at)
SELECT request_id, evidence_json, $1, $1 FROM refs
ON CONFLICT (request_id) DO UPDATE SET
  evidence_json = EXCLUDED.evidence_json,
  updated_at = EXCLUDED.updated_at
WHERE refusal_evidence_logs.evidence_json IS DISTINCT FROM EXCLUDED.evidence_json
";

const PG_PRUNE_ORPHANED_SQL: &str = "
DELETE FROM refusal_evidence_logs
WHERE request_id NOT IN (
  SELECT source_request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
)
AND request_id NOT IN (
  SELECT request_id FROM evidence_files
    WHERE pinned_until IS NOT NULL
      AND pinned_until > $1
      AND request_id IS NOT NULL
      AND request_id <> ''
)
";

// ------------------------------------------------------------------------------ the run

type Client = deadpool_postgres::tokio_postgres::Client;
type PgError = deadpool_postgres::tokio_postgres::Error;

fn missing_table(e: &PgError) -> bool {
    e.code()
        .is_some_and(|c| matches!(c.code(), "42P01" | "42703"))
}

async fn count_of(
    c: &Client,
    sql: &str,
    p: &[&(dyn deadpool_postgres::tokio_postgres::types::ToSql + Sync)],
) -> Result<i64, PgError> {
    let rows = c.query(sql, p).await?;
    Ok(rows
        .first()
        .and_then(|r| r.try_get::<_, Option<i64>>("deleted_count").ok().flatten())
        .unwrap_or(0))
}

/// Seals active per-credential 5H/7D statistical summaries into `credential_window_summaries`
/// **before** running raw `usage_logs` retention cleanup, so slots whose detail page was never
/// opened still retain exact sub-hour, credential-isolated cycle summaries after raw logs are
/// pruned. Runs outside the retention DB connection borrow to avoid nested pool checkouts.
pub async fn seal_and_run_retention_cleanup(
    store: &vm2_store::Store,
    cfg: &CleanupOptions,
    now_ms: i64,
) -> Result<Value, String> {
    let seal_report = match vm2_panel::slot_usage::seal_all_active_window_summaries(store, now_ms)
        .await
    {
        Ok(report) => Some(report),
        Err(error) => {
            tracing::warn!(
                %error,
                "[request-log] pre-prune credential_window_summaries seal failed; continuing retention"
            );
            None
        }
    };
    let c = store.db().heavy().await.map_err(|e| e.to_string())?;
    let mut out = run_retention_cleanup(&c, cfg).await?;
    if let (Some(obj), Some(report)) = (out.as_object_mut(), seal_report) {
        obj.insert(
            "window_summaries_sealed".into(),
            json!(report.summaries_sealed),
        );
        if report.errors > 0 {
            obj.insert("window_summary_seal_errors".into(), json!(report.errors));
        }
    }
    Ok(out)
}

/// Executes one full PG retention cleanup + lifetime archive pass on a single connection `c`.
pub async fn run_retention_cleanup(c: &Client, cfg: &CleanupOptions) -> Result<Value, String> {
    let empty = |reason: &str| {
        json!({
            "skipped": true, "usage_logs": 0, "request_log_debug": 0, "request_attempts": 0,
            "debug_by_age": 0, "debug_by_size": 0, "usage_batches": 0, "debug_batches": 0,
            "attempts_batches": 0, "refusal_evidence_archived": 0, "refusal_evidence_pruned": 0,
            "reason": reason,
        })
    };
    let err = |e: PgError| e.to_string();
    if cfg.advisory_lock {
        let row = c
            .query_one(
                "SELECT pg_try_advisory_lock(hashtext($1)) AS locked",
                &[&RETENTION_LOCK_KEY],
            )
            .await
            .map_err(err)?;
        if !row.try_get::<_, bool>("locked").unwrap_or(false) {
            return Ok(empty("lock_busy"));
        }
    }
    let out = run_locked(c, cfg).await;
    if cfg.advisory_lock {
        let _ = c
            .execute(
                "SELECT pg_advisory_unlock(hashtext($1))",
                &[&RETENTION_LOCK_KEY],
            )
            .await;
    }
    out.map_err(err)
}

async fn run_locked(c: &Client, cfg: &CleanupOptions) -> Result<Value, PgError> {
    // 0. Snapshot logs still referenced by active ban/refusal records before pruning.
    let refusal_evidence_archived =
        match c.execute(PG_ARCHIVE_REFERENCED_SQL, &[&cfg.now_iso]).await {
            Ok(n) => {
                match c
                    .execute(PG_ARCHIVE_EVIDENCE_REFS_SQL, &[&cfg.now_iso])
                    .await
                {
                    Ok(_) => {}
                    Err(e) if missing_table(&e) => {}
                    Err(e) => return Err(e),
                }
                n as i64
            }
            Err(e) if missing_table(&e) => 0,
            Err(e) => return Err(e),
        };

    // 0b. Verify dashboard aggregation watermark (including v2 rollup watermark) before pruning
    //     `usage_logs` so unaggregated rows are never permanently deleted.
    let (wm_at, v2_wm) = match c
        .query_opt(PG_AGGREGATION_WATERMARK_SQL, &[&V2_WATERMARK_KEY])
        .await
    {
        Ok(Some(row)) => (
            row.try_get::<_, Option<String>>("last_aggregated_at")
                .ok()
                .flatten(),
            row.try_get::<_, Option<String>>("v2_watermark")
                .ok()
                .flatten(),
        ),
        Ok(None) => (None, None),
        Err(e) if missing_table(&e) => (None, None),
        Err(e) => return Err(e),
    };
    let (effective_usage_cutoff, usage_cutoff_clamped, usage_prune_skip_reason) =
        match resolve_effective_usage_cutoff(&cfg.usage_cutoff, wm_at.as_deref(), v2_wm.as_deref())
        {
            Ok((cutoff, clamped)) => {
                if clamped {
                    tracing::warn!(
                        requested = %cfg.usage_cutoff,
                        effective = %cutoff,
                        "[request-log] clamped usage_logs retention cutoff to aggregation watermark"
                    );
                }
                (Some(cutoff), clamped, None)
            }
            Err(reason) => {
                tracing::warn!(
                    reason,
                    "[request-log] skipping usage_logs retention prune: aggregation watermark unavailable"
                );
                (None, false, Some(reason))
            }
        };

    // 1. Archive & delete expired usage_logs in ctid-bounded atomic batches.
    let usage_sql = ctid_archive_and_delete_usage_sql();
    let (mut usage_deleted, mut usage_batches) = (0i64, 0i64);
    if let Some(usage_cutoff) = effective_usage_cutoff.as_deref() {
        for _ in 0..cfg.max_batches {
            let n = count_of(c, &usage_sql, &[&usage_cutoff, &cfg.batch_size]).await?;
            if n <= 0 {
                break;
            }
            usage_deleted += n;
            usage_batches += 1;
            if n < cfg.batch_size {
                break;
            }
        }
    }

    // 2. Monotonically advance `settings.usage_logs_pruned_through`.
    if usage_deleted > 0
        && let Some(usage_cutoff) = effective_usage_cutoff.as_deref()
    {
        let prev = c
            .query_opt(
                "SELECT value FROM settings WHERE key = $1",
                &[&PRUNED_THROUGH_KEY],
            )
            .await?
            .and_then(|r| r.try_get::<_, Option<String>>("value").ok().flatten())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let advance = match &prev {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty() || s.as_str() < usage_cutoff,
            Some(Value::Bool(false)) => true,
            Some(Value::Number(n)) => n.as_f64() == Some(0.0),
            _ => false,
        };
        if advance {
            c.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                &[
                    &PRUNED_THROUGH_KEY,
                    &serde_json::to_string(&usage_cutoff).unwrap_or_default(),
                    &vm2_jscompat::time::now_iso(),
                ],
            )
            .await?;
        }
    }

    // 3. Delete expired request_log_debug rows in ctid-bounded batches.
    let (mut debug_by_age, mut debug_batches) = (0i64, 0i64);
    for _ in 0..cfg.max_batches {
        let n = count_of(
            c,
            CTID_DELETE_OLD_DEBUG_SQL,
            &[&cfg.debug_cutoff, &cfg.batch_size, &cfg.now_iso],
        )
        .await?;
        if n <= 0 {
            break;
        }
        debug_by_age += n;
        debug_batches += 1;
        if n < cfg.batch_size {
            break;
        }
    }

    // 4. Trim oldest request_log_debug rows past maxBytes.
    let mut debug_by_size = 0i64;
    if cfg.max_bytes > 0 {
        let cut = c
            .query_opt(DEBUG_SIZE_CUTOFF_SQL, &[&cfg.max_bytes])
            .await?;
        let ts = cut
            .as_ref()
            .and_then(|r| r.try_get::<_, Option<String>>("cutoff_ts").ok().flatten())
            .filter(|s| !s.is_empty());
        let rid = cut
            .as_ref()
            .and_then(|r| {
                r.try_get::<_, Option<String>>("cutoff_request_id")
                    .ok()
                    .flatten()
            })
            .filter(|s| !s.is_empty());
        if let (Some(ts), Some(rid)) = (ts, rid) {
            for _ in 0..cfg.max_batches {
                let n = count_of(
                    c,
                    CTID_DELETE_DEBUG_UP_TO_CUTOFF_SQL,
                    &[&ts, &rid, &cfg.batch_size, &cfg.now_iso],
                )
                .await?;
                if n <= 0 {
                    break;
                }
                debug_by_size += n;
                debug_batches += 1;
                if n < cfg.batch_size {
                    break;
                }
            }
        }
    }

    // 5. Delete expired request_attempts rows (aligned with effective_usage_cutoff).
    let (mut attempts_deleted, mut attempts_batches) = (0i64, 0i64);
    if let Some(usage_cutoff) = effective_usage_cutoff.as_deref() {
        for _ in 0..cfg.max_batches {
            let n = c
                .execute(
                    CTID_DELETE_OLD_ATTEMPTS_SQL,
                    &[&usage_cutoff, &cfg.batch_size],
                )
                .await? as i64;
            if n <= 0 {
                break;
            }
            attempts_deleted += n;
            attempts_batches += 1;
            if n < cfg.batch_size {
                break;
            }
        }
    }

    // 6. Garbage-collect orphaned refusal evidence snapshots.
    let refusal_evidence_pruned = match c.execute(PG_PRUNE_ORPHANED_SQL, &[&cfg.now_iso]).await {
        Ok(n) => n as i64,
        Err(e) if missing_table(&e) => 0,
        Err(e) => return Err(e),
    };

    Ok(json!({
        "skipped": false,
        "usage_logs": usage_deleted,
        "request_log_debug": debug_by_age + debug_by_size,
        "request_attempts": attempts_deleted,
        "debug_by_age": debug_by_age,
        "debug_by_size": debug_by_size,
        "usage_batches": usage_batches,
        "debug_batches": debug_batches,
        "attempts_batches": attempts_batches,
        "refusal_evidence_archived": refusal_evidence_archived,
        "refusal_evidence_pruned": refusal_evidence_pruned,
        "usage_prune_skipped": effective_usage_cutoff.is_none(),
        "usage_prune_skip_reason": usage_prune_skip_reason,
        "effective_usage_cutoff": effective_usage_cutoff,
        "usage_cutoff_clamped": usage_cutoff_clamped,
    }))
}

/// Remove legacy `YYYY-MM-DD*` entries whose day starts before `now - days`.
pub fn cleanup_legacy_files(days: f64, dir: &Path, now_ms: f64) {
    let cutoff = now_ms - days * 86_400_000.0;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let b = name.as_bytes();
        let dated = b.len() >= 10
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[4] == b'-'
            && b[5..7].iter().all(u8::is_ascii_digit)
            && b[7] == b'-'
            && b[8..10].iter().all(u8::is_ascii_digit);
        if !dated {
            continue;
        }
        let day_ms =
            vm2_core::jscompat_local::time::date_parse(&format!("{}T00:00:00Z", &name[..10]));
        let Some(day_ms) = day_ms.filter(|d| d.is_finite()) else {
            continue;
        };
        if day_ms >= cutoff {
            continue;
        }
        let p = e.path();
        let _ = if p.is_dir() && !p.is_symlink() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
    }
}

// --------------------------------------------------------------------------- evidence files

/// Rows per query; a pass stops after `EVIDENCE_MAX_BATCHES` queries per phase and the next run
/// continues, so the first backlog does not monopolize the database.
const EVIDENCE_BATCH: usize = 500;
const EVIDENCE_MAX_BATCHES: usize = 20;

/// The `routing.evidence` values cleanup acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceLimits {
    pub refusal_retain_days: i64,
    pub snapshot_retain_days: i64,
    pub max_total_bytes: i64,
}

/// Read the limits of a routing document with the panel's own normalizer, so both use the same
/// defaults and ranges (none of them means "unlimited"). An absent block or key takes the default;
/// a value the panel would have to clamp or replace is rejected (`Err(key)`), because deleting by
/// a number the operator did not write cannot be undone.
pub fn evidence_limits(routing: &Value) -> Result<EvidenceLimits, &'static str> {
    let block = match routing.get("evidence") {
        None => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => return Err("evidence"),
    };
    let panel = vm2_panel::p5::EvidenceStore::normalize_evidence_config(&block, None);
    let read = |key: &'static str| {
        let used = panel[key].as_i64().ok_or(key)?;
        let as_written = match block.get(key) {
            None => true,
            Some(v @ (Value::Number(_) | Value::String(_))) => {
                let n = vm2_core::jscompat_local::value::to_number(Some(v));
                n.is_finite() && n.trunc() == used as f64
            }
            Some(_) => false,
        };
        if as_written { Ok(used) } else { Err(key) }
    };
    Ok(EvidenceLimits {
        refusal_retain_days: read("refusal_retain_days")?,
        snapshot_retain_days: read("snapshot_retain_days")?,
        max_total_bytes: read("max_total_mb")? * 1024 * 1024,
    })
}

/// The file a row points to: `Ok(None)` when it is already gone, `Err` when the stored path must
/// not be touched (outside `root`, or a symlink).
fn evidence_target(root: &Path, stored: &str) -> std::io::Result<Option<PathBuf>> {
    use std::io::{Error, ErrorKind};
    let refuse = |why: &str| Error::new(ErrorKind::InvalidInput, why.to_owned());
    let rel = Path::new(stored);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(refuse("path escapes the evidence directory"));
    }
    let gone = |e: Error| {
        if e.kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        }
    };
    let target = root.join(rel);
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(m) => m,
        Err(e) => return gone(e),
    };
    if meta.file_type().is_symlink() {
        return Err(refuse("path is a symlink"));
    }
    // A symlinked directory below the root must not lead outside it.
    let parent = target.parent().unwrap_or(root);
    if !std::fs::canonicalize(parent)?.starts_with(std::fs::canonicalize(root)?) {
        return Err(refuse("path escapes the evidence directory"));
    }
    Ok(Some(target))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvidenceReport {
    pub expired: u64,
    pub over_budget: u64,
    pub failed: u64,
}

struct EvidencePass<'a> {
    store: &'a vm2_store::Store,
    root: &'a Path,
    now_iso: String,
    batch: usize,
    /// Rows this pass could not remove; they stay oldest, so queries have to look past them.
    kept: HashSet<String>,
    /// Cache invalidation of the rows changed since the last publish (one per batch, not per row).
    changed: Option<vm2_core::Invalidation>,
    report: EvidenceReport,
}

impl EvidencePass<'_> {
    fn limit(&self) -> Option<i64> {
        Some((self.batch + self.kept.len()) as i64)
    }

    /// Delete the row, then its file; returns whether both are gone. The row goes first because
    /// `delete_if_unpinned` is atomic against a concurrent pin, so a pinned row never loses its
    /// file. If the file cannot be removed the row is put back.
    async fn remove(&mut self, row: &Map<String, Value>) -> vm2_store::error::Result<bool> {
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or_default();
        let id = text("evidence_id");
        let target = match evidence_target(self.root, text("path")) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(evidence_id = id, error = %e, "[evidence] file kept, row kept");
                self.kept.insert(id.to_owned());
                self.report.failed += 1;
                return Ok(false);
            }
        };
        let repo = self.store.evidence_files();
        let deleted = repo.delete_if_unpinned(id, &self.now_iso).await?;
        let (deleted, invalidation) = deleted.into_parts();
        if deleted == 0 {
            // Pinned or removed since it was listed.
            self.kept.insert(id.to_owned());
            return Ok(false);
        }
        self.changed = Some(invalidation);
        match target.map(std::fs::remove_file) {
            Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(evidence_id = id, error = %e, "[evidence] file delete failed, row kept");
                self.kept.insert(id.to_owned());
                self.report.failed += 1;
                // Same invalidation as the delete, published with the batch.
                let _ = repo.insert(row).await?;
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    fn publish(&mut self) {
        if let Some(invalidation) = self.changed.take() {
            vm2_core::InvalidationSink::publish(self.store.cache().as_ref(), &invalidation);
        }
    }
}

/// Remove expired unpinned evidence, then the oldest unpinned evidence while the total is over the
/// byte budget (`EvidenceStore.cleanupAsync`). Pinned rows are never removed.
async fn run_evidence_cleanup(
    store: &vm2_store::Store,
    root: &Path,
    limits: &EvidenceLimits,
    now_ms: f64,
    batch: usize,
    max_batches: usize,
) -> vm2_store::error::Result<EvidenceReport> {
    let iso = |ms: f64| vm2_jscompat::time::iso_millis(ms).unwrap_or_default();
    let cutoff = |days: i64| iso(now_ms - days as f64 * 86_400_000.0);
    let mut pass = EvidencePass {
        store,
        root,
        now_iso: iso(now_ms),
        batch,
        kept: HashSet::new(),
        changed: None,
        report: EvidenceReport::default(),
    };
    let repo = store.evidence_files();

    let mut drained = false;
    for _ in 0..max_batches {
        let rows = repo
            .list_expired(
                &cutoff(limits.refusal_retain_days),
                &cutoff(limits.snapshot_retain_days),
                &pass.now_iso,
                pass.limit(),
            )
            .await?;
        let mut tried = false;
        for row in &rows {
            if row_is_kept(&pass.kept, row) {
                continue;
            }
            tried = true;
            if pass.remove(row).await? {
                pass.report.expired += 1;
            }
        }
        pass.publish();
        if !tried {
            drained = true;
            break;
        }
    }
    // Expired rows go first: with some still waiting, "oldest" could pick unexpired ones.
    if !drained {
        return Ok(pass.report);
    }

    let mut total = repo.total_bytes().await?;
    for _ in 0..max_batches {
        if total <= limits.max_total_bytes {
            break;
        }
        let rows = repo
            .list_unpinned_oldest(&pass.now_iso, pass.limit())
            .await?;
        let mut tried = false;
        for row in &rows {
            if total <= limits.max_total_bytes {
                break;
            }
            if row_is_kept(&pass.kept, row) {
                continue;
            }
            tried = true;
            if pass.remove(row).await? {
                total -= row.get("bytes").and_then(Value::as_i64).unwrap_or(0);
                pass.report.over_budget += 1;
            }
        }
        pass.publish();
        if !tried {
            break;
        }
    }
    Ok(pass.report)
}

fn row_is_kept(kept: &HashSet<String>, row: &Map<String, Value>) -> bool {
    row.get("evidence_id")
        .and_then(Value::as_str)
        .is_some_and(|id| kept.contains(id))
}

pub type OnCleaned = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;

/// Process-wide request-log retention state and cleanup runner.
pub struct Retention {
    cfg: parking_lot::RwLock<RetentionConfig>,
    store: vm2_store::Store,
    root: PathBuf,
    evidence_root: PathBuf,
    routing_file: PathBuf,
    pub on_cleaned: parking_lot::RwLock<Option<OnCleaned>>,
}

impl Retention {
    pub fn new(
        env: &vm2_core::EnvMap,
        store: vm2_store::Store,
        data_dir: &Path,
        routing_file: PathBuf,
    ) -> Self {
        Self {
            cfg: parking_lot::RwLock::new(RetentionConfig::from_env(env)),
            store,
            root: data_dir.join("request-logs"),
            evidence_root: data_dir.join("evidence"),
            routing_file,
            on_cleaned: parking_lot::RwLock::new(None),
        }
    }

    pub fn config(&self) -> RetentionConfig {
        *self.cfg.read()
    }

    pub fn set_config(&self, v: &Value) {
        self.cfg.write().apply(v);
    }

    /// One evidence pass with the settings currently on disk. Skipped as a whole when they cannot
    /// be read or are invalid.
    async fn cleanup_evidence(&self) {
        let doc = std::fs::read(&self.routing_file)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()));
        let doc = match doc {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "[evidence] cleanup skipped: routing settings unreadable");
                return;
            }
        };
        let limits = match evidence_limits(&doc) {
            Ok(l) => l,
            Err(key) => {
                tracing::warn!(key, "[evidence] cleanup skipped: invalid evidence setting");
                return;
            }
        };
        match run_evidence_cleanup(
            &self.store,
            &self.evidence_root,
            &limits,
            vm2_jscompat::time::now_millis(),
            EVIDENCE_BATCH,
            EVIDENCE_MAX_BATCHES,
        )
        .await
        {
            Ok(r) if r != EvidenceReport::default() => tracing::info!(
                expired = r.expired,
                over_budget = r.over_budget,
                failed = r.failed,
                "[evidence] retention cleanup"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "[evidence] retention cleanup failed"),
        }
    }

    pub async fn cleanup(&self) -> Option<Value> {
        let out = self.cleanup_request_logs().await;
        // After the request-log pass, which records the evidence references of active bans (Node
        // order); a failure there does not skip this.
        self.cleanup_evidence().await;
        // The scheduler flushes renewals every second. Allow a full cleanup interval for retries.
        let cutoff = self.store.now_ms() - CLEANUP_INTERVAL.as_millis() as i64;
        match self
            .store
            .scheduler_pools()
            .purge_expired_sticky_bindings(Some(cutoff))
            .await
        {
            Ok(0) => {}
            Ok(deleted) => tracing::info!(deleted, "[scheduler] pruned expired sticky bindings"),
            Err(e) => tracing::warn!(error = %e, "[scheduler] sticky binding cleanup failed"),
        }
        out
    }

    async fn cleanup_request_logs(&self) -> Option<Value> {
        let cfg = self.config();
        let now = vm2_jscompat::time::now_millis();
        let opts = CleanupOptions::resolve(&cfg, now);
        let result = seal_and_run_retention_cleanup(&self.store, &opts, now as i64).await;
        let out = match result {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, "[request-log] async retention cleanup failed");
                return None;
            }
        };
        if let (Some(v), Some(f)) = (&out, self.on_cleaned.read().clone()) {
            f(v);
        }
        cleanup_legacy_files(cfg.retain_days, &self.root, now);
        cleanup_legacy_files(cfg.debug_retain_days, &self.root.join("debug"), now);
        out
    }
}

/// Register the Leader-gated `request-log-retention` job (runs within 15 s of activation, then
/// every 10 minutes).
pub fn register(runner: &std::sync::Arc<vm2_jobs::JobRunner>, r: std::sync::Arc<Retention>) {
    let last = std::sync::Arc::new(parking_lot::Mutex::new(None::<std::time::Instant>));
    runner.register(
        vm2_jobs::JobSpec::leader("request-log-retention", std::time::Duration::from_secs(15))
            .initial_delay(std::time::Duration::ZERO),
        move |_ctx: vm2_jobs::JobCtx| -> vm2_jobs::JobFuture {
            let r = r.clone();
            let last = last.clone();
            Box::pin(async move {
                {
                    let mut l = last.lock();
                    if l.is_some_and(|t| t.elapsed() < CLEANUP_INTERVAL) {
                        return Ok(vm2_jobs::JobOutcome::Skipped("not_due".into()));
                    }
                    *l = Some(std::time::Instant::now());
                }
                match r.cleanup().await {
                    Some(v) => {
                        tracing::info!(result = %v, "[request-log] retention cleanup");
                        Ok(vm2_jobs::JobOutcome::Done)
                    }
                    None => Ok(vm2_jobs::JobOutcome::Skipped("cleanup_failed".into())),
                }
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_effective_usage_cutoff_skips_when_watermark_missing_and_clamps_to_min_watermark() {
        let cutoff = "2026-12-10T00:00:00.000Z";
        assert_eq!(
            resolve_effective_usage_cutoff(cutoff, None, Some("\"2026-12-15T00:00:00.000Z\"")),
            Err("aggregation_watermark_empty")
        );
        assert_eq!(
            resolve_effective_usage_cutoff(cutoff, Some(""), Some("\"2026-12-15T00:00:00.000Z\"")),
            Err("aggregation_watermark_empty")
        );
        assert_eq!(
            resolve_effective_usage_cutoff(cutoff, Some("2026-12-15T00:00:00.000Z"), None),
            Err("v2_watermark_empty")
        );
        // Watermarks ahead of cutoff -> keep requested cutoff unchanged.
        assert_eq!(
            resolve_effective_usage_cutoff(
                cutoff,
                Some("2026-12-15T00:00:00.000Z"),
                Some("\"2026-12-15T00:00:00.000Z\"")
            ),
            Ok((cutoff.to_owned(), false))
        );
        // Primary watermark behind cutoff -> clamp to primary watermark.
        assert_eq!(
            resolve_effective_usage_cutoff(
                cutoff,
                Some("2026-12-08T12:30:00.000Z"),
                Some("\"2026-12-15T00:00:00.000Z\"")
            ),
            Ok(("2026-12-08T12:30:00.000Z".to_owned(), true))
        );
        // v2 watermark behind both cutoff and primary watermark -> clamp to v2 watermark.
        assert_eq!(
            resolve_effective_usage_cutoff(
                cutoff,
                Some("2026-12-15T00:00:00.000Z"),
                Some("\"2026-12-07T06:00:00.000Z\"")
            ),
            Ok(("2026-12-07T06:00:00.000Z".to_owned(), true))
        );
    }

    /// The next cleanup run reads the file the panel saved.
    #[tokio::test]
    async fn evidence_limits_follow_a_panel_save() {
        use vm2_panel::routing::{NoRoutingHooks, RoutingRuntime};
        let file =
            std::env::temp_dir().join(format!("vm2-evidence-save-{}.json", std::process::id()));
        let panel =
            RoutingRuntime::new(file.clone(), json!({}), std::sync::Arc::new(NoRoutingHooks));
        panel
            .put(json!({ "evidence": {
                "refusal_retain_days": 3, "snapshot_retain_days": 2, "max_total_mb": 128
            } }))
            .await
            .unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            evidence_limits(&written),
            Ok(EvidenceLimits {
                refusal_retain_days: 3,
                snapshot_retain_days: 2,
                max_total_bytes: 128 * 1024 * 1024,
            })
        );
    }

    #[test]
    fn evidence_limits_default_when_unset_and_reject_invalid_values() {
        let defaults = EvidenceLimits {
            refusal_retain_days: 30,
            snapshot_retain_days: 7,
            max_total_bytes: 10_240 * 1024 * 1024,
        };
        assert_eq!(evidence_limits(&json!({})), Ok(defaults));
        assert_eq!(evidence_limits(&json!({ "evidence": {} })), Ok(defaults));
        assert_eq!(
            evidence_limits(&json!({ "evidence": {
                "refusal_retain_days": 90, "snapshot_retain_days": "3", "max_total_mb": 64
            } })),
            Ok(EvidenceLimits {
                refusal_retain_days: 90,
                snapshot_retain_days: 3,
                max_total_bytes: 64 * 1024 * 1024,
            })
        );
        for bad in [
            json!(0),
            json!(-1),
            json!(null),
            json!(true),
            json!("x"),
            json!(31),
        ] {
            assert_eq!(
                evidence_limits(&json!({ "evidence": { "snapshot_retain_days": bad } })),
                Err("snapshot_retain_days"),
                "{bad}"
            );
        }
        assert_eq!(
            evidence_limits(&json!({ "evidence": { "max_total_mb": 0 } })),
            Err("max_total_mb")
        );
        assert_eq!(
            evidence_limits(&json!({ "evidence": false })),
            Err("evidence")
        );
    }

    /// Each path breaks exactly one rule of `evidence_target`.
    #[test]
    fn evidence_target_refuses_each_unsafe_path() {
        let dir = std::env::temp_dir().join(format!("evidence_target_{}", std::process::id()));
        let root = dir.join("evidence");
        std::fs::create_dir_all(root.join("day")).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::fs::write(root.join("day/a"), b"x").unwrap();
        std::fs::write(dir.join("elsewhere/a"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("day/a"), root.join("day/link")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), root.join("linked")).unwrap();

        let absolute = root.join("day/a").to_string_lossy().into_owned();
        for bad in ["", "day/../day/a", &absolute, "day/link", "linked/a"] {
            assert!(evidence_target(&root, bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            evidence_target(&root, "day/a").unwrap(),
            Some(root.join("day/a"))
        );
        assert_eq!(evidence_target(&root, "day/gone").unwrap(), None);
        assert_eq!(evidence_target(&root, "gone/gone").unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct EvidenceFixture {
        store: vm2_store::Store,
        dir: PathBuf,
        now_ms: f64,
    }

    impl EvidenceFixture {
        /// A migrated throwaway schema and data directory; `None` without a test database.
        async fn new(label: &str) -> Option<Self> {
            let base = gateway_store::test_pg_url();
            let Some(base) = base else {
                eprintln!("skip: VM2API_TEST_PG_URL not set");
                return None;
            };
            let now_ms = vm2_jscompat::time::now_millis();
            let schema = format!("evidence_{label}_{}_{}", std::process::id(), now_ms as u64);
            gateway_store::build_pg_pool(&base, 1)
                .expect("admin pool")
                .get()
                .await
                .expect("admin conn")
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create schema");
            let sep = if base.contains('?') { '&' } else { '?' };
            let url = format!("{base}{sep}options=-csearch_path%3D{schema}");
            vm2_store::migrations::apply_migrations(
                &gateway_store::StoreConfig {
                    database_url: Some(url.clone()),
                    ..Default::default()
                },
                &vm2_store::migrations::MigrateOptions {
                    source: vm2_store::migrations::MigrationSource::Embedded,
                    lock_scope: vm2_store::migrations::LockScope::Schema,
                    ..Default::default()
                },
            )
            .await
            .expect("migrate test schema");
            let store = vm2_store::Store::new(
                vm2_store::pool::Db::from_pool(
                    gateway_store::build_pg_pool(&url, 4).expect("schema pool"),
                ),
                std::sync::Arc::new(vm2_store::time::SystemClock),
                vm2_store::config::CacheConfig {
                    disabled: true,
                    ..vm2_store::config::CacheConfig::from_env()
                },
                vm2_store::secure::SecretBox::new(None),
            );
            let dir = std::env::temp_dir().join(&schema);
            std::fs::create_dir_all(dir.join("evidence/day")).unwrap();
            Some(Self { store, dir, now_ms })
        }

        async fn drop_schema(&self) {
            let schema = self.dir.file_name().unwrap().to_string_lossy();
            let c = self.store.db().write().await.unwrap();
            c.batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
                .await
                .unwrap();
        }

        fn file(&self, id: &str) -> PathBuf {
            self.dir.join(format!("evidence/day/{id}.json.gz"))
        }

        fn iso(&self, days_ago: i64) -> String {
            vm2_jscompat::time::iso_millis(self.now_ms - days_ago as f64 * 86_400_000.0).unwrap()
        }

        /// Insert a row and, at the default path, its file. `extra` overrides columns.
        async fn add(&self, id: &str, kind: &str, days_ago: i64, extra: Value) {
            let mut row = json!({
                "evidence_id": id, "kind": kind, "request_id": id, "sha256": "0",
                "path": format!("day/{id}.json.gz"), "bytes": 1, "raw_bytes": 1,
                "hold": false, "created_at": self.iso(days_ago),
            });
            for (k, v) in extra.as_object().unwrap() {
                row[k] = v.clone();
            }
            if row["path"] == json!(format!("day/{id}.json.gz")) && !self.file(id).is_dir() {
                std::fs::write(self.file(id), b"x").unwrap();
            }
            let _ = self
                .store
                .evidence_files()
                .insert(row.as_object().unwrap())
                .await
                .unwrap();
        }

        async fn has_row(&self, id: &str) -> bool {
            self.store.evidence_files().get(id).await.unwrap().is_some()
        }

        async fn expect(&self, ids: &[&str], present: bool) {
            for &id in ids {
                assert_eq!(self.has_row(id).await, present, "{id} row");
                assert_eq!(self.file(id).exists(), present, "{id} file");
            }
        }

        /// One run of the registered job's body with `routing` as the settings file.
        async fn cleanup(&self, routing: &str) {
            let file = self.dir.join("routing.json");
            std::fs::write(&file, routing).unwrap();
            Retention::new(
                &vm2_core::EnvMap::default(),
                self.store.clone(),
                &self.dir,
                file,
            )
            .cleanup()
            .await;
        }
    }

    impl Drop for EvidenceFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn pg_cleanup_prunes_expired_stickies_but_skips_pending_renewals() {
        let Some(fx) = EvidenceFixture::new("stickies").await else {
            return;
        };
        let mut c = fx.store.db().write().await.unwrap();
        let now = fx.store.now_ms();
        c.execute(
            "INSERT INTO scheduler_sticky_bindings
             (scope_kind, pool_id, model_family, identity_id, node_type, node_id,
              bound_at_ms, last_seen_ms, expires_at_ms)
             SELECT 'session', 'p', 'm', id, 'claude_vm', 'v', 1, 1, expires
             FROM (VALUES ('expired', 1), ('renewing', 1), ('grace', $1::bigint - 1000),
                          ('live', $1::bigint + 60000)) AS bindings(id, expires)",
            &[&now],
        )
        .await
        .unwrap();
        let tx = c.transaction().await.unwrap();
        tx.execute(
            "UPDATE scheduler_sticky_bindings SET expires_at_ms = $1 WHERE identity_id = 'renewing'",
            &[&(now + 60_000)],
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), fx.cleanup("{}"))
            .await
            .expect("retention must not wait on a scheduler renewal");
        tx.commit().await.unwrap();
        let remaining = c
            .query(
                "SELECT identity_id FROM scheduler_sticky_bindings ORDER BY identity_id",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>();
        fx.drop_schema().await;
        assert_eq!(remaining, ["grace", "live", "renewing"]);
    }

    #[tokio::test]
    async fn pg_cleanup_removes_expired_and_over_budget_evidence_but_never_pinned() {
        let Some(fx) = EvidenceFixture::new("cleanup").await else {
            return;
        };
        const MB: i64 = 1024 * 1024;
        let pinned = json!({ "pinned_until": fx.iso(-30) });
        fx.add("old_refusal", "refusal", 31, json!({})).await;
        fx.add("old_snapshot", "session_snapshot", 8, json!({}))
            .await;
        fx.add(
            "held_snapshot",
            "session_snapshot",
            8,
            json!({ "hold": true }),
        )
        .await;
        fx.add("old_pinned", "refusal", 90, pinned.clone()).await;
        // 40 MB rows against a 64 MB budget: only the older one has to go.
        fx.add("big_older", "refusal", 3, json!({ "bytes": 40 * MB }))
            .await;
        fx.add("big_newer", "refusal", 2, json!({ "bytes": 40 * MB }))
            .await;
        fx.add("fresh", "session_snapshot", 1, json!({})).await;

        // Unusable settings delete nothing.
        for routing in ["not json", r#"{"evidence":{"refusal_retain_days":0}}"#] {
            fx.cleanup(routing).await;
            assert!(fx.has_row("old_refusal").await && fx.file("old_refusal").exists());
        }

        // No `evidence` block: panel defaults. A held snapshot lives as long as a refusal.
        fx.cleanup("{}").await;
        fx.expect(&["old_refusal", "old_snapshot"], false).await;
        let kept = [
            "held_snapshot",
            "old_pinned",
            "big_older",
            "big_newer",
            "fresh",
        ];
        fx.expect(&kept, true).await;

        // Over budget: oldest unpinned first (held snapshots included) until the total fits.
        fx.cleanup(r#"{"evidence":{"max_total_mb":64}}"#).await;
        fx.expect(&["held_snapshot", "big_older"], false).await;
        fx.expect(&["old_pinned", "big_newer", "fresh"], true).await;

        // Pinned after it was listed: the row delete refuses, so the file is not touched.
        fx.add("raced", "refusal", 40, json!({})).await;
        let repo = fx.store.evidence_files();
        let listed = repo.get("raced").await.unwrap().unwrap();
        let _ = repo
            .pin_one("raced", &fx.iso(-30), None, &fx.iso(0))
            .await
            .unwrap();
        let root = fx.dir.join("evidence");
        let mut pass = EvidencePass {
            store: &fx.store,
            root: &root,
            now_iso: fx.iso(0),
            batch: 1,
            kept: HashSet::new(),
            changed: None,
            report: EvidenceReport::default(),
        };
        assert!(!pass.remove(&listed).await.unwrap());
        fx.expect(&["raced"], true).await;
        fx.drop_schema().await;
    }

    #[tokio::test]
    async fn pg_evidence_cleanup_batches_past_rows_it_has_to_keep() {
        let Some(fx) = EvidenceFixture::new("paths").await else {
            return;
        };
        let outside = fx.dir.join("outside.json.gz");
        std::fs::write(&outside, b"x").unwrap();
        let elsewhere = fx.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("secret"), b"x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, fx.dir.join("evidence/linked")).unwrap();
        std::fs::create_dir_all(fx.file("stuck").join("child")).unwrap();

        // The undeletable rows are the oldest, so they lead every query.
        fx.add(
            "escape",
            "refusal",
            99,
            json!({ "path": "../outside.json.gz" }),
        )
        .await;
        fx.add("linked", "refusal", 98, json!({ "path": "linked/secret" }))
            .await;
        fx.add(
            "stuck",
            "refusal",
            97,
            json!({ "path": "day/stuck.json.gz" }),
        )
        .await;
        fx.add(
            "missing",
            "refusal",
            40,
            json!({ "path": "gone/missing.json.gz" }),
        )
        .await;
        for id in ["a", "b", "c"] {
            fx.add(id, "refusal", 40, json!({})).await;
        }

        let limits = evidence_limits(&json!({})).unwrap();
        let run = || async {
            run_evidence_cleanup(
                &fx.store,
                &fx.dir.join("evidence"),
                &limits,
                fx.now_ms,
                2,
                10,
            )
            .await
            .unwrap()
        };
        // Expired rows still waiting after the batch limit: the budget phase must not start.
        let zero = EvidenceLimits {
            max_total_bytes: 0,
            ..limits
        };
        let root = fx.dir.join("evidence");
        let first = run_evidence_cleanup(&fx.store, &root, &zero, fx.now_ms, 2, 1)
            .await
            .unwrap();
        assert_eq!((first.expired, first.over_budget, first.failed), (0, 0, 2));

        assert_eq!(
            run().await,
            EvidenceReport {
                expired: 4,
                over_budget: 0,
                failed: 3
            }
        );
        for id in ["missing", "a", "b", "c"] {
            assert!(!fx.has_row(id).await, "{id} row");
        }
        for id in ["escape", "linked", "stuck"] {
            assert!(fx.has_row(id).await, "{id} row");
        }
        assert!(outside.exists() && elsewhere.join("secret").exists());
        fx.drop_schema().await;
    }

    #[tokio::test]
    async fn pg_retention_seals_claude_and_codex_window_summaries_before_pruning_usage_logs() {
        let Some(fx) = EvidenceFixture::new("seal_before_prune").await else {
            return;
        };
        let now_ms = fx.now_ms.trunc() as i64;
        let iso = |ms: i64| vm2_store::jscompat_local::iso_from_ms(ms);
        let day = 86_400_000i64;
        let hour = 3_600_000i64;
        let min = 60_000i64;

        // Place closed 5H and 7D cycles strictly older than the 7-day retention cutoff, with
        // mid-hour boundaries (and ZERO hourly rollup rows) so accurate sealing MUST happen
        // automatically from raw `usage_logs` before pruning deletes them.
        let db_created_iso = iso(now_ms - 30 * day);
        let w5_start = now_ms - 10 * day + 23 * min;
        let w5_end = w5_start + 5 * hour;
        let w7_start = now_ms - 17 * day + 17 * min;
        let w7_end = w7_start + 7 * day;
        let cur_5h_reset = now_ms + 3 * hour;
        let cur_7d_reset = now_ms + 4 * day;
        let loaded_at_iso = iso(now_ms - 25 * day);

        let w = fx.store.db().write().await.unwrap();
        // 1. Seed DB creation origin & aggregation watermarks so retention actually prunes usage_logs.
        let wm_iso = iso(now_ms - hour);
        w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES
             ('usage_logs_db_created_at', $1, $3),
             ('dashboard_rollup_v2_watermark', $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[
                &serde_json::to_string(&db_created_iso).unwrap(),
                &serde_json::to_string(&wm_iso).unwrap(),
                &iso(now_ms),
            ],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_dashboard_aggregation_watermark (id, last_aggregated_at)
             VALUES (1, $1)
             ON CONFLICT (id) DO UPDATE SET last_aggregated_at = EXCLUDED.last_aggregated_at",
            &[&wm_iso],
        )
        .await
        .unwrap();

        // 2. Seed active Claude slot + account row with window_history (never opened in UI!).
        let claude_vm_json = json!({
            "id": "vm-claude-seal",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-seal-1", "email": "alice@example.com" }
        })
        .to_string();
        w.execute(
            "INSERT INTO vms (id, name, status, schedulable, email, account_uuid, vm_json, encrypted, created_at, updated_at)
             VALUES ('vm-claude-seal', 'claude-seal', 'running', 1, 'alice@example.com', 'acct-seal-1', $1, 0, $2, $2)",
            &[&claude_vm_json, &loaded_at_iso],
        )
        .await
        .unwrap();
        let claude_extra = json!({
            "unified": {
                "headers": {
                    "5h": { "utilization": 0.2, "reset": iso(cur_5h_reset), "status": "allowed" },
                    "7d": { "utilization": 0.3, "reset": iso(cur_7d_reset), "status": "allowed" }
                }
            },
            "window_history": {
                "5h": {
                    "prev": { "start": iso(w5_start), "end": iso(w5_end), "used_ratio": 0.8, "closed_at": iso(w5_end) },
                    "current": { "reset": iso(cur_5h_reset), "used_ratio": 0.2 }
                },
                "7d": {
                    "prev": { "start": iso(w7_start), "end": iso(w7_end), "used_ratio": 0.5, "closed_at": iso(w7_end) },
                    "current": { "reset": iso(cur_7d_reset), "used_ratio": 0.3 }
                }
            }
        })
        .to_string();
        w.execute(
            "INSERT INTO accounts (id, vm_id, email, platform, type, status, extra, created_at, updated_at)
             VALUES ('acct-seal-1', 'vm-claude-seal', 'alice@example.com', 'claude', 'oauth', 'active', $1, $2, $2)",
            &[&claude_extra, &loaded_at_iso],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, auth_method, slot_id, external_account_id, email, status, loaded_at, created_at, updated_at)
             VALUES ('lc-claude-seal', 'anthropic:acct-seal-1', 'anthropic', 'oauth', 'vm-claude-seal', 'acct-seal-1', 'alice@example.com', 'active', $1, $1, $1)",
            &[&loaded_at_iso],
        )
        .await
        .unwrap();

        // 3. Seed active Codex team slot + codex_slot_runtime with member-scoped credential_key.
        let codex_vm_json = json!({
            "id": "vm-codex-seal",
            "platform": "openai",
            "codex": { "has_access": true, "chatgpt_account_id": "org-team-1", "email": "bob@example.com" }
        })
        .to_string();
        w.execute(
            "INSERT INTO vms (id, name, status, schedulable, email, org_uuid, vm_json, encrypted, created_at, updated_at)
             VALUES ('vm-codex-seal', 'codex-seal', 'running', 1, 'bob@example.com', 'org-team-1', $1, 0, $2, $2)",
            &[&codex_vm_json, &loaded_at_iso],
        )
        .await
        .unwrap();
        let codex_hist = json!({
            "5h": {
                "prev": { "start": iso(w5_start), "end": iso(w5_end), "used_ratio": 0.6, "closed_at": iso(w5_end) },
                "current": { "reset": iso(cur_5h_reset), "used_ratio": 0.1 }
            },
            "7d": {
                "prev": { "start": iso(w7_start), "end": iso(w7_end), "used_ratio": 0.4, "closed_at": iso(w7_end) },
                "current": { "reset": iso(cur_7d_reset), "used_ratio": 0.2 }
            }
        })
        .to_string();
        w.execute(
            "INSERT INTO codex_slot_runtime (vm_id, chatgpt_account_id, email, extra_json, window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, updated_at)
             VALUES ('vm-codex-seal', 'org-team-1', 'bob@example.com', '{}', $1, 10.0, 20.0, $2, $3, $4)",
            &[&codex_hist, &iso(cur_5h_reset), &iso(cur_7d_reset), &loaded_at_iso],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, auth_method, slot_id, external_account_id, email, status, loaded_at, created_at, updated_at)
             VALUES ('lc-codex-seal', 'openai:org-team-1:bob@example.com', 'openai', 'oauth', 'vm-codex-seal', 'org-team-1', 'bob@example.com', 'active', $1, $1, $1)",
            &[&loaded_at_iso],
        )
        .await
        .unwrap();

        // 4. Seed raw usage_logs strictly inside the old closed 5H & 7D windows (older than 7d cutoff!).
        w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES
             ('cc-5h-1', $1, '/v1/messages', 'POST', 200, 'vm-claude-seal', 'acct-seal-1', 'acct-seal-1',
              4000, 1000, 2000, 0, 4.0, 12.0, 0.0, 0.0, 16.0),
             ('cc-7d-1', $2, '/v1/messages', 'POST', 200, 'vm-claude-seal', 'acct-seal-1', 'acct-seal-1',
              40000, 10000, 0, 0, 30.0, 70.0, 0.0, 0.0, 100.0),
             ('cx-5h-1', $1, '/v1/responses', 'POST', 200, 'vm-codex-seal', 'org-team-1', 'org-team-1',
              3000, 1500, 0, 0, 4.0, 8.0, 0.0, 0.0, 12.0),
             ('cx-7d-1', $2, '/v1/responses', 'POST', 200, 'vm-codex-seal', 'org-team-1', 'org-team-1',
              20000, 8000, 0, 0, 20.0, 60.0, 0.0, 0.0, 80.0)",
            &[&iso(w5_start + hour), &iso(w7_start + day)],
        )
        .await
        .unwrap();
        drop(w);

        // Run retention cleanup WITHOUT ever opening /vm/:id or calling fill_detail_usage!
        let routing_file = fx.dir.join("routing.json");
        std::fs::write(&routing_file, "{}").unwrap();
        let ret = Retention::new(
            &vm2_core::EnvMap::default(),
            fx.store.clone(),
            &fx.dir,
            routing_file,
        );
        let out = ret.cleanup().await.expect("retention cleanup ran");
        assert_eq!(
            out["usage_logs"],
            json!(4),
            "all 4 old usage_logs pruned: {out}"
        );
        assert!(
            out["window_summaries_sealed"].as_u64().unwrap_or(0) >= 4,
            "expected >=4 summaries sealed before prune: {out}"
        );

        // Verify raw usage_logs are genuinely GONE.
        let remaining_logs: i64 = fx
            .store
            .db()
            .heavy()
            .await
            .unwrap()
            .query_one("SELECT COUNT(*)::bigint FROM usage_logs", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining_logs, 0);

        // Verify Claude closed 5H & 7D statistical summaries survived in credential_window_summaries!
        let claude_rows = fx
            .store
            .credential_window_summaries()
            .list_for_credential("vm-claude-seal", "anthropic:acct-seal-1", None, None)
            .await
            .unwrap();
        let cc_5h = claude_rows
            .iter()
            .find(|r| r.window_kind == "5h" && r.status == "closed")
            .expect("claude closed 5h summary sealed before prune");
        assert_eq!(cc_5h.requests, 1);
        assert_eq!(cc_5h.total_cost, 16.0);
        assert_eq!(cc_5h.total_tokens, 7000);
        assert!(cc_5h.coverage_complete);
        assert_eq!(cc_5h.estimated_total_usd, Some(20.0)); // 16.0 / 0.8

        let cc_7d = claude_rows
            .iter()
            .find(|r| r.window_kind == "7d" && r.status == "closed")
            .expect("claude closed 7d summary sealed before prune");
        assert_eq!(cc_7d.requests, 1);
        assert_eq!(cc_7d.total_cost, 100.0);
        assert!(cc_7d.coverage_complete);
        assert_eq!(cc_7d.estimated_total_usd, Some(200.0)); // 100.0 / 0.5

        // Verify Codex member-scoped closed 5H & 7D summaries survived in credential_window_summaries!
        let codex_rows = fx
            .store
            .credential_window_summaries()
            .list_for_credential(
                "vm-codex-seal",
                "openai:org-team-1:bob@example.com",
                None,
                None,
            )
            .await
            .unwrap();
        let cx_5h = codex_rows
            .iter()
            .find(|r| r.window_kind == "5h" && r.status == "closed")
            .expect("codex closed 5h summary sealed before prune");
        assert_eq!(cx_5h.requests, 1);
        assert_eq!(cx_5h.total_cost, 12.0);
        assert!(cx_5h.coverage_complete);
        assert_eq!(cx_5h.estimated_total_usd, Some(20.0)); // 12.0 / 0.6

        let cx_7d = codex_rows
            .iter()
            .find(|r| r.window_kind == "7d" && r.status == "closed")
            .expect("codex closed 7d summary sealed before prune");
        assert_eq!(cx_7d.requests, 1);
        assert_eq!(cx_7d.total_cost, 80.0);
        assert!(cx_7d.coverage_complete);
        assert_eq!(cx_7d.estimated_total_usd, Some(200.0)); // 80.0 / 0.4

        fx.drop_schema().await;
    }

    #[tokio::test]
    async fn pg_rollover_hooks_seal_scoped_claude_and_codex_and_block_swapped_member() {
        let Some(fx) = EvidenceFixture::new("rollover_hooks").await else {
            return;
        };
        let now_ms = fx.now_ms.trunc() as i64;
        let iso = |ms: i64| vm2_store::jscompat_local::iso_from_ms(ms);
        let day = 86_400_000i64;
        let hour = 3_600_000i64;
        let min = 60_000i64;

        let db_created_iso = iso(now_ms - 30 * day);
        let loaded_at_iso = iso(now_ms - 25 * day);
        let base_uuid = "11111111-1111-4111-8111-222222222222";
        let scoped_id = format!("claude:{base_uuid}:org-prod");

        // Closing 5H cycle: [prev_5h_start, prev_5h_end), next 5H cycle resets at now + 4h.
        let prev_5h_end = now_ms - hour + 15 * min;
        let prev_5h_start = prev_5h_end - 5 * hour;
        let next_5h_end = prev_5h_end + 5 * hour;

        // Closing 7D cycle: [prev_7d_start, prev_7d_end), next 7D cycle resets at now + 6d.
        let prev_7d_end = now_ms - 2 * hour;
        let prev_7d_start = prev_7d_end - 7 * day;
        let next_7d_end = prev_7d_end + 7 * day;

        let w = fx.store.db().write().await.unwrap();
        w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ('usage_logs_db_created_at', $1, $2)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[&serde_json::to_string(&db_created_iso).unwrap(), &iso(now_ms)],
        )
        .await
        .unwrap();

        // 1. Seed scoped Claude slot (`uuid::org-prod`) + lifecycle + raw usage_logs keyed by base UUID!
        let claude_vm_json = json!({
            "id": "vm-hook-cc",
            "platform": "anthropic",
            "claude": {
                "has_access": true,
                "account_uuid": base_uuid,
                "org_uuid": "org-prod",
                "email": "scoped@example.com"
            }
        })
        .to_string();
        w.execute(
            "INSERT INTO vms (id, name, status, schedulable, email, account_uuid, org_uuid, vm_json, encrypted, created_at, updated_at)
             VALUES ('vm-hook-cc', 'hook-cc', 'running', 1, 'scoped@example.com', $1, 'org-prod', $2, 0, $3, $3)",
            &[&base_uuid, &claude_vm_json, &loaded_at_iso],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, auth_method, slot_id, external_account_id, email, status, loaded_at, created_at, updated_at)
             VALUES ('lc-hook-cc', $1, 'anthropic', 'oauth', 'vm-hook-cc', $2, 'scoped@example.com', 'active', $3, $3, $3)",
            &[&format!("claude:{base_uuid}"), &base_uuid, &loaded_at_iso],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES
             ('hook-cc-5h', $1, '/v1/messages', 'POST', 200, 'vm-hook-cc', $3, $3,
              2000, 1000, 0, 0, 5.0, 10.0, 0.0, 0.0, 15.0),
             ('hook-cc-7d', $2, '/v1/messages', 'POST', 200, 'vm-hook-cc', $3, $3,
              20000, 10000, 0, 0, 30.0, 60.0, 0.0, 0.0, 90.0)",
            &[
                &iso(prev_5h_start + hour),
                &iso(prev_7d_start + day),
                &base_uuid,
            ],
        )
        .await
        .unwrap();

        // 2. Seed a swapped Codex Team slot where `codex_slot_runtime` still holds Alice,
        //    while `vms` and `credential_lifecycles` ALREADY switched to Bob -> pre-prune sweep
        //    MUST NOT seal Alice's runtime data into Bob's `credential_window_summaries`!
        let codex_bob_vm = json!({
            "id": "vm-swap-cx",
            "platform": "openai",
            "codex": { "has_access": true, "chatgpt_account_id": "org-team-swap", "email": "bob@team.com" }
        })
        .to_string();
        w.execute(
            "INSERT INTO vms (id, name, status, schedulable, email, org_uuid, vm_json, encrypted, created_at, updated_at)
             VALUES ('vm-swap-cx', 'swap-cx', 'running', 1, 'bob@team.com', 'org-team-swap', $1, 0, $2, $2)",
            &[&codex_bob_vm, &loaded_at_iso],
        )
        .await
        .unwrap();
        let alice_stale_hist = json!({
            "5h": {
                "prev": { "start": iso(prev_5h_start), "end": iso(prev_5h_end), "used_ratio": 0.9, "closed_at": iso(prev_5h_end) },
                "current": { "reset": iso(next_5h_end), "used_ratio": 0.85 }
            }
        })
        .to_string();
        w.execute(
            "INSERT INTO codex_slot_runtime (vm_id, chatgpt_account_id, email, extra_json, window_history_json, used_5h_pct, reset_5h_at, updated_at)
             VALUES ('vm-swap-cx', 'org-team-swap', 'alice@team.com', '{}', $1, 85.0, $2, $3)",
            &[&alice_stale_hist, &iso(next_5h_end), &loaded_at_iso],
        )
        .await
        .unwrap();
        w.execute(
            "INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, auth_method, slot_id, external_account_id, email, status, loaded_at, created_at, updated_at)
             VALUES ('lc-swap-bob', 'openai:org-team-swap:bob@team.com', 'openai', 'oauth', 'vm-swap-cx', 'org-team-swap', 'bob@team.com', 'active', $1, $1, $1)",
            &[&iso(now_ms - 5 * min)],
        )
        .await
        .unwrap();
        drop(w);

        // 3. Exercise real `AccountQuotaBook::with_store` -> passive header 5H rollover AND
        //    OAuth usage 7D rollover, confirming `tokio::spawn` seals BOTH into PG!
        let book = crate::cp_wire::p6r::AccountQuotaBook::with_store(None, fx.store.clone());
        let initial_acc = json!({
            "account_id": scoped_id,
            "vm_id": "vm-hook-cc",
            "email": "scoped@example.com",
            "org_uuid": "org-prod",
            "unified": {
                "headers": {
                    "5h": { "utilization": 0.75, "reset": iso(prev_5h_end), "status": "allowed", "sampled_at": iso(prev_5h_end - 10 * min) },
                    "7d": { "utilization": 0.60, "reset": iso(prev_7d_end), "status": "allowed", "sampled_at": iso(prev_7d_end - 10 * min) }
                }
            },
            "window_history": {
                "5h": { "current": { "reset": iso(prev_5h_end), "used_ratio": 0.75 } },
                "7d": { "current": { "reset": iso(prev_7d_end), "used_ratio": 0.60 } }
            }
        });
        book.load(initial_acc.as_object().unwrap().clone());

        // Trigger 5H rollover via `ingest_passive_headers`.
        let ev = gateway_upstream::AnthropicQuotaPersistEvent {
            vm_id: "vm-hook-cc".into(),
            account_id: scoped_id.as_str().into(),
            sampled_at_ms: now_ms as u64,
            request_started_at_ms: (now_ms - 1000) as u64,
            http_status: 200,
            five_hour: Some(gateway_upstream::AnthropicQuotaWindowHeader {
                utilization: Some(0.10),
                reset: Some(iso(next_5h_end)),
                status: Some("allowed".into()),
            }),
            seven_day: None,
            seven_day_oi: None,
            representative_claim: None,
            overage_status: None,
        };
        assert!(book.ingest_passive_headers(&ev, now_ms as f64).is_some());

        // Trigger 7D rollover via `ingest_oauth_usage`.
        let probe = json!({
            "ok": true,
            "usage_status": 200,
            "probed_at": iso(now_ms + 5000),
            "seven_day": { "utilization": 8, "resets_at": iso(next_7d_end) }
        });
        assert!(
            book.ingest_oauth_usage(
                &scoped_id,
                &probe,
                &crate::cp_wire::p6r::OauthIngestOpts {
                    now: Some(json!(now_ms + 5000)),
                    ..Default::default()
                },
                (now_ms + 5000) as f64,
            )
            .is_some()
        );

        // Wait up to 3s for spawned async sealing tasks to commit both closed 5H & 7D rows.
        let cred_key = format!("claude:{base_uuid}");
        let mut cc_rows = Vec::new();
        for _ in 0..60 {
            cc_rows = fx
                .store
                .credential_window_summaries()
                .list_for_credential("vm-hook-cc", &cred_key, None, None)
                .await
                .unwrap();
            let has_5 = cc_rows
                .iter()
                .any(|r| r.window_kind == "5h" && r.status == "closed");
            let has_7 = cc_rows
                .iter()
                .any(|r| r.window_kind == "7d" && r.status == "closed");
            if has_5 && has_7 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let closed_5 = cc_rows
            .iter()
            .find(|r| r.window_kind == "5h" && r.status == "closed")
            .expect("ingest_passive_headers rollover hook must seal closed 5h summary");
        assert_eq!(closed_5.requests, 1);
        assert_eq!(closed_5.total_cost, 15.0);
        assert!(closed_5.coverage_complete);
        assert_eq!(closed_5.estimated_total_usd, Some(20.0)); // 15.0 / 0.75

        // Both `hook-cc-5h` ($15, at now-5h+15m) and `hook-cc-7d` ($90, at now-6d-2h) fall
        // inside `[prev_7d_start, prev_7d_end)` -> 2 requests, $105 total, $175 estimated at 60%.
        let closed_7 = cc_rows
            .iter()
            .find(|r| r.window_kind == "7d" && r.status == "closed")
            .expect("ingest_oauth_usage rollover hook must seal closed 7d summary");
        assert_eq!(closed_7.requests, 2);
        assert_eq!(closed_7.total_cost, 105.0);
        assert!(closed_7.coverage_complete);
        assert_eq!(closed_7.estimated_total_usd, Some(175.0)); // 105.0 / 0.60

        // 4. Run pre-prune sweep and verify swapped Codex slot did NOT leak Alice into Bob.
        let _ = vm2_panel::slot_usage::seal_all_active_window_summaries(&fx.store, now_ms)
            .await
            .expect("sweep ok");
        let bob_rows = fx
            .store
            .credential_window_summaries()
            .list_for_credential(
                "vm-swap-cx",
                "openai:org-team-swap:bob@team.com",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            bob_rows.is_empty(),
            "stale Alice runtime must not contaminate Bob's credential_window_summaries: {bob_rows:?}"
        );

        fx.drop_schema().await;
    }
}
