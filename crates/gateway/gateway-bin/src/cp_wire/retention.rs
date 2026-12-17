//! Request-log retention cleanup and account lifetime usage archiving, ported verbatim from
//! `vm2d/src/wire/retention.rs`:
//! - Archives referenced refusal evidence before pruning;
//! - Atomically archives expired `usage_logs` into `account_lifetime_usage_archive` and deletes
//!   them in `ctid`-bounded batches of 5,000 × up to 200 under PG advisory lock
//!   `vm2api_retention_cleanup_v1`;
//! - Monotonically advances `settings.usage_logs_pruned_through`;
//! - Prunes expired `request_log_debug` (by age and `maxMb` cap), `request_attempts`, orphaned
//!   `refusal_evidence_logs`, and legacy `<data>/request-logs/YYYY-MM-DD*` files;
//! - Registers Leader-gated `request-log-retention` job (15 s tick, 10 min interval).

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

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
    total_cost,
    input_tokens,
    output_tokens,
    cache_read_tokens,
    cache_creation_tokens
),
archived AS (
  INSERT INTO account_lifetime_usage_archive (account_id, total_cost, total_tokens)
  SELECT
    {PG_LIFETIME_ACCOUNT_SQL} AS acc_id,
    COALESCE(SUM(total_cost), 0)::double precision AS total_cost,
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

pub type OnCleaned = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;

/// Process-wide request-log retention state and cleanup runner.
pub struct Retention {
    cfg: parking_lot::RwLock<RetentionConfig>,
    store: vm2_store::Store,
    root: PathBuf,
    pub on_cleaned: parking_lot::RwLock<Option<OnCleaned>>,
}

impl Retention {
    pub fn new(env: &vm2_core::EnvMap, store: vm2_store::Store, data_dir: &Path) -> Self {
        Self {
            cfg: parking_lot::RwLock::new(RetentionConfig::from_env(env)),
            store,
            root: data_dir.join("request-logs"),
            on_cleaned: parking_lot::RwLock::new(None),
        }
    }

    pub fn config(&self) -> RetentionConfig {
        *self.cfg.read()
    }

    pub fn set_config(&self, v: &Value) {
        self.cfg.write().apply(v);
    }

    pub async fn cleanup(&self) -> Option<Value> {
        let cfg = self.config();
        let now = vm2_jscompat::time::now_millis();
        let opts = CleanupOptions::resolve(&cfg, now);
        let result = async {
            let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
            run_retention_cleanup(&c, &opts).await
        }
        .await;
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
}
