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
const DEFAULT_ATTEMPTS_RETAIN_DAYS: f64 = 3.0;
const DEFAULT_AUDIT_RETAIN_DAYS: f64 = 7.0;
const DEFAULT_MAX_MB: f64 = 2048.0;
const DEFAULT_ARCHIVE_ENABLED: bool = true;
const DEFAULT_ARCHIVE_RETAIN_DAYS: f64 = 30.0;
const DEFAULT_ARCHIVE_ROWS_PER_SCOPE: i64 = 100;
const BILLING_OPS_MIN_RETAIN_DAYS: f64 = 30.0;
const COMPACT_SLICE_MS: f64 = 6.0 * 3_600_000.0;
const DEFAULT_COMPACT_MAX_SLICES: usize = 4;
const ARCHIVE_TRIM_SCOPE_BATCH: i64 = 200;
const HYGIENE_MAX_BATCHES: i64 = 40;
pub const CLEANUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const DEFAULT_CLEANUP_BATCH_SIZE: i64 = 5000;
const DEFAULT_CLEANUP_MAX_BATCHES: i64 = 200;
const RETENTION_LOCK_KEY: &str = "vm2api_retention_cleanup_v1";
const PRUNED_THROUGH_KEY: &str = "usage_logs_pruned_through";
const COMPACTED_THROUGH_KEY: &str = "usage_logs_compacted_through";
const RETENTION_LAST_SUMMARY_KEY: &str = "retention_last_run_summary";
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

/// Grouping scope for the 30-day compacted request-log archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveScope {
    /// Default: per user (`u:<user_id>`, falling back to `k:<api_key_id>` / `platform`).
    User,
    /// Per API key (`k:<api_key_id>`, falling back to `u:<user_id>` / `platform`).
    ApiKey,
    /// Per upstream slot/node (`vm_id`).
    Slot,
    /// Both per user and per slot (orthogonal quotas via `usage_logs_archive_scopes`).
    UserAndSlot,
}

impl ArchiveScope {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "api_key" | "apikey" | "key" => Self::ApiKey,
            "slot" | "vm" => Self::Slot,
            "user_and_slot" | "slot_and_user" => Self::UserAndSlot,
            _ => Self::User,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::ApiKey => "api_key",
            Self::Slot => "slot",
            Self::UserAndSlot => "user_and_slot",
        }
    }

    fn scoped_raw_sql(self) -> &'static str {
        match self {
            Self::User => {
                "SELECT 'user'::text AS scope_kind,
                        COALESCE('u:' || NULLIF(BTRIM(user_id), ''), 'k:' || NULLIF(BTRIM(api_key_id), ''), 'platform') AS scope_key,
                        base.*
                 FROM base"
            }
            Self::ApiKey => {
                "SELECT 'api_key'::text AS scope_kind,
                        COALESCE('k:' || NULLIF(BTRIM(api_key_id), ''), 'u:' || NULLIF(BTRIM(user_id), ''), 'platform') AS scope_key,
                        base.*
                 FROM base"
            }
            Self::Slot => {
                "SELECT 'slot'::text AS scope_kind,
                        BTRIM(vm_id) AS scope_key,
                        base.*
                 FROM base
                 WHERE vm_id IS NOT NULL AND BTRIM(vm_id) <> ''"
            }
            Self::UserAndSlot => {
                "SELECT 'user'::text AS scope_kind,
                        COALESCE('u:' || NULLIF(BTRIM(user_id), ''), 'k:' || NULLIF(BTRIM(api_key_id), ''), 'platform') AS scope_key,
                        base.*
                 FROM base
                 UNION ALL
                 SELECT 'slot'::text AS scope_kind,
                        BTRIM(vm_id) AS scope_key,
                        base.*
                 FROM base
                 WHERE vm_id IS NOT NULL AND BTRIM(vm_id) <> ''"
            }
        }
    }
}

/// Retention settings of the request log and tiered cold archive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetentionConfig {
    pub retain_days: f64,
    pub debug_retain_days: f64,
    pub attempts_retain_days: f64,
    pub audit_retain_days: f64,
    pub max_mb: f64,
    pub archive_enabled: bool,
    pub archive_retain_days: f64,
    pub archive_rows_per_scope: i64,
    pub archive_scope: ArchiveScope,
}

fn js_number_env(v: Option<&str>, dflt: f64) -> f64 {
    match v {
        Some(s) if !s.is_empty() => {
            vm2_core::jscompat_local::value::to_number(Some(&Value::String(s.to_owned())))
        }
        _ => dflt,
    }
}

fn js_bool_env(v: Option<&str>, dflt: bool) -> bool {
    match v.map(str::trim) {
        Some(s) if !s.is_empty() => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => dflt,
        },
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
        let attempts = js_number_env(
            env.get("KIN_REQUEST_LOG_ATTEMPTS_RETAIN_DAYS"),
            DEFAULT_ATTEMPTS_RETAIN_DAYS,
        );
        let audit = js_number_env(
            env.get("KIN_REQUEST_LOG_AUDIT_RETAIN_DAYS"),
            DEFAULT_AUDIT_RETAIN_DAYS,
        );
        let max_mb = js_number_env(env.get("KIN_REQUEST_LOG_MAX_MB"), DEFAULT_MAX_MB);
        let archive_enabled = js_bool_env(
            env.get("KIN_REQUEST_LOG_ARCHIVE_ENABLED"),
            DEFAULT_ARCHIVE_ENABLED,
        );
        let archive_retain = js_number_env(
            env.get("KIN_REQUEST_LOG_ARCHIVE_RETAIN_DAYS"),
            DEFAULT_ARCHIVE_RETAIN_DAYS,
        );
        let archive_rows = js_number_env(
            env.get("KIN_REQUEST_LOG_ARCHIVE_ROWS_PER_SCOPE"),
            DEFAULT_ARCHIVE_ROWS_PER_SCOPE as f64,
        );
        let archive_scope = env
            .get("KIN_REQUEST_LOG_ARCHIVE_SCOPE")
            .map(ArchiveScope::parse)
            .unwrap_or(ArchiveScope::User);

        let retain_days = if retain.is_finite() && retain >= 1.0 {
            retain.min(90.0)
        } else {
            DEFAULT_RETAIN_DAYS
        };
        let debug_retain_days = if debug.is_finite() && debug >= 1.0 {
            debug.min(retain_days)
        } else {
            DEFAULT_DEBUG_RETAIN_DAYS.min(retain_days)
        };
        let attempts_retain_days = if attempts.is_finite() && attempts >= 1.0 {
            attempts.min(retain_days)
        } else {
            DEFAULT_ATTEMPTS_RETAIN_DAYS.min(retain_days)
        };
        let audit_retain_days = if audit.is_finite() && audit >= 1.0 {
            audit.min(365.0)
        } else {
            DEFAULT_AUDIT_RETAIN_DAYS
        };
        let max_mb = if max_mb.is_finite() && max_mb >= 0.0 {
            max_mb
        } else {
            DEFAULT_MAX_MB
        };
        let archive_retain_days = if archive_retain.is_finite() && archive_retain >= 7.0 {
            archive_retain.clamp(retain_days, 365.0)
        } else {
            DEFAULT_ARCHIVE_RETAIN_DAYS.max(retain_days)
        };
        let archive_rows_per_scope = if archive_rows.is_finite() && archive_rows >= 10.0 {
            (archive_rows.trunc() as i64).clamp(10, 2000)
        } else {
            DEFAULT_ARCHIVE_ROWS_PER_SCOPE
        };
        Self {
            retain_days,
            debug_retain_days,
            attempts_retain_days,
            audit_retain_days,
            max_mb,
            archive_enabled,
            archive_retain_days,
            archive_rows_per_scope,
            archive_scope,
        }
    }

    pub fn apply(&mut self, v: &Value) {
        let num = |a: &str, b: &str| -> Option<f64> {
            let val = v
                .get(a)
                .filter(|x| !x.is_null())
                .or_else(|| v.get(b).filter(|x| !x.is_null()))?;
            Some(vm2_core::jscompat_local::value::to_number(Some(val)))
        };
        if let Some(n) = num("retainDays", "retain_days") {
            if n.is_finite() && n >= 1.0 {
                self.retain_days = n.min(90.0);
            }
        }
        if let Some(n) = num("debugRetainDays", "debug_retain_days") {
            if n.is_finite() && n >= 1.0 {
                self.debug_retain_days = n.min(90.0);
            }
        }
        if let Some(n) = num("attemptsRetainDays", "attempts_retain_days") {
            if n.is_finite() && n >= 1.0 {
                self.attempts_retain_days = n.min(90.0);
            }
        }
        if let Some(n) = num("auditRetainDays", "audit_retain_days") {
            if n.is_finite() && n >= 1.0 {
                self.audit_retain_days = n.min(365.0);
            }
        }
        if let Some(n) = num("maxMb", "max_mb") {
            if n.is_finite() && n >= 0.0 {
                self.max_mb = n;
            }
        }
        if let Some(b) = v
            .get("archiveEnabled")
            .and_then(Value::as_bool)
            .or_else(|| v.get("archive_enabled").and_then(Value::as_bool))
        {
            self.archive_enabled = b;
        }
        if let Some(n) = num("archiveRetainDays", "archive_retain_days") {
            if n.is_finite() && n >= 7.0 {
                self.archive_retain_days = n.min(365.0);
            }
        }
        if let Some(n) = num("archiveRowsPerScope", "archive_rows_per_scope") {
            if n.is_finite() && n >= 10.0 {
                self.archive_rows_per_scope = (n.trunc() as i64).clamp(10, 2000);
            }
        }
        if let Some(s) = v
            .get("archiveScope")
            .and_then(Value::as_str)
            .or_else(|| v.get("archive_scope").and_then(Value::as_str))
        {
            if !s.trim().is_empty() {
                self.archive_scope = ArchiveScope::parse(s);
            }
        }
        if self.debug_retain_days > self.retain_days {
            self.debug_retain_days = self.retain_days;
        }
        if self.attempts_retain_days > self.retain_days {
            self.attempts_retain_days = self.retain_days;
        }
        if self.archive_retain_days < self.retain_days {
            self.archive_retain_days = self.retain_days;
        }
    }

    /// Normalized patch of a routing `logging` block.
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
            "attemptsRetainDays": g("attempts_retain_days"),
            "auditRetainDays": g("audit_retain_days"),
            "maxMb": g("max_mb"),
            "archiveEnabled": g("archive_enabled"),
            "archiveRetainDays": g("archive_retain_days"),
            "archiveRowsPerScope": g("archive_rows_per_scope"),
            "archiveScope": g("archive_scope"),
        })
    }
}

/// Resolved cleanup cutoffs and limits for a single retention pass.
#[derive(Clone, Debug)]
pub struct CleanupOptions {
    pub now_iso: String,
    pub usage_cutoff: String,
    pub debug_cutoff: String,
    pub attempts_cutoff: String,
    pub audit_cutoff: String,
    pub archive_cutoff: String,
    pub billing_ops_cutoff: String,
    pub archive_enabled: bool,
    pub archive_rows_per_scope: i64,
    pub archive_scope: ArchiveScope,
    pub compaction_max_slices: usize,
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
        let retain = z(cfg.retain_days).unwrap_or(DEFAULT_RETAIN_DAYS).max(1.0);
        let debug = z(cfg.debug_retain_days)
            .unwrap_or(DEFAULT_DEBUG_RETAIN_DAYS)
            .clamp(1.0, retain);
        let attempts = z(cfg.attempts_retain_days)
            .unwrap_or(DEFAULT_ATTEMPTS_RETAIN_DAYS)
            .clamp(1.0, retain);
        let audit = z(cfg.audit_retain_days)
            .unwrap_or(DEFAULT_AUDIT_RETAIN_DAYS)
            .clamp(1.0, 365.0);
        let archive_days = z(cfg.archive_retain_days)
            .unwrap_or(DEFAULT_ARCHIVE_RETAIN_DAYS)
            .clamp(retain, 365.0);
        let billing_ops_days = archive_days.max(BILLING_OPS_MIN_RETAIN_DAYS);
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
            attempts_cutoff: iso(now_ms - attempts * 86_400_000.0),
            audit_cutoff: iso(now_ms - audit * 86_400_000.0),
            archive_cutoff: iso(now_ms - archive_days * 86_400_000.0),
            billing_ops_cutoff: iso(now_ms - billing_ops_days * 86_400_000.0),
            archive_enabled: cfg.archive_enabled,
            archive_rows_per_scope: cfg.archive_rows_per_scope.clamp(10, 2000),
            archive_scope: cfg.archive_scope,
            compaction_max_slices: DEFAULT_COMPACT_MAX_SLICES,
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

const PG_BILLED_USAGE_ROW_SQL: &str = "(
  (COALESCE(status, 0) >= 200 AND COALESCE(status, 0) < 300 AND COALESCE(BTRIM(error_code), '') = '')
  OR COALESCE(actual_cost, 0) > 0
  OR COALESCE(total_cost, 0) > 0
  OR COALESCE(input_tokens, 0) > 0
  OR COALESCE(output_tokens, 0) > 0
  OR COALESCE(cache_read_tokens, 0) > 0
  OR COALESCE(cache_creation_tokens, 0) > 0
  OR COALESCE(image_cost, 0) > 0
)";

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
    status,
    error_code,
    created_at,
    total_cost,
    actual_cost,
    image_cost,
    input_tokens,
    output_tokens,
    cache_read_tokens,
    cache_creation_tokens
),
archived AS (
  INSERT INTO account_lifetime_usage_archive (
    account_id, total_cost, total_tokens, total_requests, billed_requests, first_used_at, last_used_at
  )
  SELECT
    {PG_LIFETIME_ACCOUNT_SQL} AS acc_id,
    COALESCE(SUM(actual_cost), 0)::double precision AS total_cost,
    COALESCE(SUM({PG_TOTAL_TOKENS_SQL}), 0)::bigint AS total_tokens,
    COUNT(*)::bigint AS total_requests,
    COUNT(*) FILTER (WHERE {PG_BILLED_USAGE_ROW_SQL})::bigint AS billed_requests,
    MIN(created_at) AS first_used_at,
    MAX(created_at) AS last_used_at
  FROM deleted
  WHERE ({PG_LIFETIME_ACCOUNT_SQL}) IS NOT NULL
  GROUP BY 1
  ON CONFLICT (account_id) DO UPDATE SET
    total_cost = account_lifetime_usage_archive.total_cost + EXCLUDED.total_cost,
    total_tokens = account_lifetime_usage_archive.total_tokens + EXCLUDED.total_tokens,
    total_requests = account_lifetime_usage_archive.total_requests + EXCLUDED.total_requests,
    billed_requests = account_lifetime_usage_archive.billed_requests + EXCLUDED.billed_requests,
    first_used_at = CASE
      WHEN EXCLUDED.first_used_at IS NULL THEN account_lifetime_usage_archive.first_used_at
      WHEN account_lifetime_usage_archive.first_used_at IS NULL OR EXCLUDED.first_used_at < account_lifetime_usage_archive.first_used_at
        THEN EXCLUDED.first_used_at
      ELSE account_lifetime_usage_archive.first_used_at
    END,
    last_used_at = CASE
      WHEN EXCLUDED.last_used_at IS NULL THEN account_lifetime_usage_archive.last_used_at
      WHEN account_lifetime_usage_archive.last_used_at IS NULL OR EXCLUDED.last_used_at > account_lifetime_usage_archive.last_used_at
        THEN EXCLUDED.last_used_at
      ELSE account_lifetime_usage_archive.last_used_at
    END
  RETURNING 1
)
SELECT
  (SELECT COUNT(*)::bigint FROM deleted) AS deleted_count,
  (SELECT COUNT(*)::bigint FROM archived) AS archived_accounts
"
    )
}

fn compact_usage_slice_sql(scope: ArchiveScope) -> String {
    let scoped = scope.scoped_raw_sql();
    format!(
        "
WITH base AS (
  SELECT
    u.*,
    CASE
      WHEN COALESCE(u.status, 0) < 200 OR COALESCE(u.status, 0) >= 300
        OR COALESCE(BTRIM(u.error_code), '') <> ''
        OR COALESCE(u.attempt_count, 1) > 1
        OR COALESCE(u.upstream_status, 200) >= 400
      THEN 1::smallint
      WHEN COALESCE(u.duration_ms, 0) >= 30000 OR COALESCE(u.actual_cost, 0) >= 0.5
      THEN 2::smallint
      ELSE 3::smallint
    END AS sample_priority,
    CASE
      WHEN COALESCE(u.status, 0) < 200 OR COALESCE(u.status, 0) >= 300
        OR COALESCE(BTRIM(u.error_code), '') <> ''
        OR COALESCE(u.upstream_status, 200) >= 400
      THEN 'error'
      WHEN COALESCE(u.attempt_count, 1) > 1
      THEN 'retry'
      WHEN COALESCE(u.duration_ms, 0) >= 30000
      THEN 'slow'
      WHEN COALESCE(u.actual_cost, 0) >= 0.5
      THEN 'high_cost'
      ELSE 'normal'
    END AS sample_reason
  FROM usage_logs u
  WHERE u.created_at >= $1
    AND u.created_at < $2
    AND u.request_id IS NOT NULL
    AND BTRIM(u.request_id) <> ''
),
scoped_raw AS (
  {scoped}
),
prio_ranked AS (
  SELECT
    sr.*,
    ROW_NUMBER() OVER (
      PARTITION BY sr.scope_kind, sr.scope_key, sr.sample_priority
      ORDER BY
        CASE WHEN sr.sample_priority = 3 THEN hashtext(sr.request_id) ELSE 0 END ASC,
        sr.created_at DESC,
        sr.id DESC
    ) AS prio_rn
  FROM scoped_raw sr
),
capped AS (
  SELECT
    pr.*,
    ROW_NUMBER() OVER (
      PARTITION BY pr.scope_kind, pr.scope_key
      ORDER BY
        CASE
          WHEN pr.sample_priority = 1 AND pr.prio_rn <= $3 THEN 0
          WHEN pr.sample_priority = 2 AND pr.prio_rn <= $4 THEN 1
          ELSE 2
        END ASC,
        CASE WHEN pr.sample_priority = 3 THEN hashtext(pr.request_id) ELSE 0 END ASC,
        pr.created_at DESC,
        pr.id DESC
    ) AS scope_rn
  FROM prio_ranked pr
),
picked AS (
  SELECT * FROM capped WHERE scope_rn <= $5
),
dedup_rows AS (
  SELECT DISTINCT ON (request_id) *
  FROM picked
  ORDER BY request_id, sample_priority ASC, created_at DESC, id DESC
),
ins_archive AS (
  INSERT INTO usage_logs_archive (
    id, request_id, created_at, sample_priority, sample_reason,
    log_mode, method, path, protocol, via,
    model, requested_model, upstream_model, model_mismatch,
    stream, has_tools, status, upstream_status, upstream_type,
    final_state, stop_reason, intercept, jev_state,
    attempt_count, error_code, error_message, error_details,
    duration_ms, first_byte_ms, first_token_ms, generation_ms,
    api_key_kind, api_key_id, user_id, group_id,
    vm_id, vm_owner_user_id, account_id, final_account_id, usage_account_id,
    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
    cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
    total_cost, actual_cost, image_cost, pricing_model, rate_multiplier,
    service_tier, speed, long_context, reasoning_effort, actual_reasoning_effort,
    session_id, outbound_session_id, scheduler_session_id, inbound_device_id, ip_address
  )
  SELECT
    id, request_id, created_at, sample_priority, sample_reason,
    log_mode, method, path, protocol, via,
    model, requested_model, upstream_model, model_mismatch,
    stream, has_tools, status, upstream_status, upstream_type,
    final_state, stop_reason, LEFT(intercept, 1024), LEFT(jev_state, 1024),
    attempt_count, error_code, LEFT(error_message, 512), LEFT(error_details, 1024),
    duration_ms, first_byte_ms, first_token_ms, generation_ms,
    api_key_kind, api_key_id, user_id, group_id,
    vm_id, vm_owner_user_id, account_id, final_account_id, usage_account_id,
    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
    cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
    total_cost, actual_cost, image_cost, pricing_model, rate_multiplier,
    service_tier, speed, long_context, reasoning_effort, actual_reasoning_effort,
    session_id, outbound_session_id, scheduler_session_id, inbound_device_id, ip_address
  FROM dedup_rows
  ON CONFLICT (request_id) DO NOTHING
  RETURNING 1
),
ins_scopes AS (
  INSERT INTO usage_logs_archive_scopes (
    scope_kind, scope_key, request_id, created_at, sample_priority
  )
  SELECT scope_kind, scope_key, request_id, created_at, sample_priority
  FROM picked
  ON CONFLICT (scope_kind, scope_key, request_id) DO NOTHING
  RETURNING 1
),
adv_cursor AS (
  INSERT INTO settings (key, value, updated_at)
  VALUES ($6, $7, $8)
  ON CONFLICT (key) DO UPDATE SET
    value = CASE
      WHEN settings.value IS NULL
        OR settings.value IN ('', 'null', 'false', '0')
        OR settings.value < EXCLUDED.value
      THEN EXCLUDED.value
      ELSE settings.value
    END,
    updated_at = EXCLUDED.updated_at
  RETURNING 1
)
SELECT
  (SELECT COUNT(*)::bigint FROM ins_archive) AS archived_rows,
  (SELECT COUNT(*)::bigint FROM ins_scopes) AS archived_scopes
"
    )
}

const CTID_DELETE_EXPIRED_ARCHIVE_SCOPES_SQL: &str = "
DELETE FROM usage_logs_archive_scopes
WHERE ctid IN (
  SELECT ctid FROM usage_logs_archive_scopes WHERE created_at < $1 LIMIT $2
)
";

const CTID_DELETE_EXPIRED_ARCHIVE_ROWS_SQL: &str = "
DELETE FROM usage_logs_archive
WHERE ctid IN (
  SELECT ctid FROM usage_logs_archive WHERE created_at < $1 LIMIT $2
)
";

const FIND_OVERFLOW_ARCHIVE_SCOPES_SQL: &str = "
SELECT scope_kind, scope_key
FROM usage_logs_archive_scopes
GROUP BY scope_kind, scope_key
HAVING COUNT(*) > $1
LIMIT $2
";

const TRIM_OVERFLOW_ARCHIVE_SCOPES_SQL: &str = "
WITH per_day AS (
  SELECT
    scope_kind,
    scope_key,
    request_id,
    created_at,
    ROW_NUMBER() OVER (
      PARTITION BY scope_kind, scope_key, LEFT(created_at, 10)
      ORDER BY sample_priority ASC, created_at DESC, request_id DESC
    ) AS day_rn
  FROM usage_logs_archive_scopes
  WHERE (scope_kind, scope_key) IN (
    SELECT * FROM UNNEST($1::text[], $2::text[])
  )
),
ranked AS (
  SELECT
    scope_kind,
    scope_key,
    request_id,
    ROW_NUMBER() OVER (
      PARTITION BY scope_kind, scope_key
      ORDER BY day_rn ASC, created_at DESC, request_id DESC
    ) AS keep_rn
  FROM per_day
)
DELETE FROM usage_logs_archive_scopes s
USING ranked r
WHERE s.scope_kind = r.scope_kind
  AND s.scope_key = r.scope_key
  AND s.request_id = r.request_id
  AND r.keep_rn > $3
";

const CTID_GC_ORPHAN_ARCHIVE_ROWS_SQL: &str = "
DELETE FROM usage_logs_archive
WHERE ctid IN (
  SELECT a.ctid
  FROM usage_logs_archive a
  WHERE NOT EXISTS (
    SELECT 1 FROM usage_logs_archive_scopes s WHERE s.request_id = a.request_id
  )
  LIMIT $1
)
";

const CTID_DELETE_OLD_BILLING_OPS_SQL: &str = "
DELETE FROM billing_applied_ops
WHERE ctid IN (
  SELECT b.ctid
  FROM billing_applied_ops b
  WHERE b.applied_at < $1
    AND NOT EXISTS (
      SELECT 1 FROM request_quota_holds h WHERE h.op_id = b.op_id
    )
  LIMIT $2
)
";

const CTID_DELETE_OLD_NOTIFY_DELIVERIES_SQL: &str = "
DELETE FROM notify_deliveries
WHERE ctid IN (
  SELECT ctid FROM notify_deliveries WHERE created_at < $1 LIMIT $2
)
";

const CTID_DELETE_OLD_JEV_USAGE_EVENTS_SQL: &str = "
DELETE FROM jev_usage_events
WHERE ctid IN (
  SELECT ctid FROM jev_usage_events WHERE created_at < $1 LIMIT $2
)
";

const CTID_DELETE_DELIVERED_AFO_OUTBOX_SQL: &str = "
DELETE FROM afo_sync_outbox
WHERE ctid IN (
  SELECT ctid
  FROM afo_sync_outbox
  WHERE status = 'delivered'
    AND COALESCE(delivered_at, created_at) < ($1::text)::timestamptz
  LIMIT $2
)
";

const CTID_DELETE_LEGACY_SCHEDULER_OUTBOX_SQL: &str = "
DELETE FROM scheduler_outbox
WHERE ctid IN (
  SELECT ctid FROM scheduler_outbox WHERE created_at < NOW() - INTERVAL '24 hours' LIMIT $1
)
";

const CTID_DELETE_LEGACY_AUTH_OUTBOX_SQL: &str = "
DELETE FROM auth_cache_invalidation_outbox
WHERE ctid IN (
  SELECT ctid FROM auth_cache_invalidation_outbox WHERE created_at < NOW() - INTERVAL '24 hours' LIMIT $1
)
";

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

async fn compact_usage_logs_to_archive(
    c: &Client,
    cfg: &CleanupOptions,
    effective_usage_cutoff: &str,
) -> Result<(Option<String>, i64, i64, i64), PgError> {
    let cutoff_ms = match vm2_core::jscompat_local::time::date_parse(effective_usage_cutoff)
        .filter(|ms| ms.is_finite())
    {
        Some(ms) => ms,
        None => return Ok((None, 0, 0, 0)),
    };
    let archive_floor_ms = vm2_core::jscompat_local::time::date_parse(&cfg.archive_cutoff)
        .filter(|ms| ms.is_finite())
        .unwrap_or(0.0);

    let existing_raw = c
        .query_opt(
            "SELECT value FROM settings WHERE key = $1",
            &[&COMPACTED_THROUGH_KEY],
        )
        .await?
        .and_then(|r| r.try_get::<_, Option<String>>("value").ok().flatten());
    let mut cursor_ms = parse_setting_iso_ms(existing_raw.as_deref());

    if let Some(ms) = cursor_ms {
        if ms >= cutoff_ms {
            let iso = vm2_jscompat::time::iso_millis(ms)
                .unwrap_or_else(|| effective_usage_cutoff.to_owned());
            return Ok((Some(iso), 0, 0, 0));
        }
    } else {
        // Bootstrap: start from the oldest row in [archive_cutoff, effective_usage_cutoff).
        let min_row: Option<String> = c
            .query_opt(
                "SELECT MIN(created_at) AS min_ts FROM usage_logs WHERE created_at >= $1 AND created_at < $2",
                &[&cfg.archive_cutoff, &effective_usage_cutoff],
            )
            .await?
            .and_then(|r| r.try_get::<_, Option<String>>("min_ts").ok().flatten())
            .filter(|s| !s.is_empty());
        let Some(min_iso) = min_row else {
            // No unarchived rows in the archive window; advance cursor straight to cutoff.
            let _ = c
                .execute(
                    "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
                     ON CONFLICT (key) DO UPDATE SET
                       value = CASE
                         WHEN settings.value IS NULL OR settings.value IN ('', 'null', 'false', '0') OR settings.value < EXCLUDED.value
                         THEN EXCLUDED.value ELSE settings.value END,
                       updated_at = EXCLUDED.updated_at",
                    &[
                        &COMPACTED_THROUGH_KEY,
                        &serde_json::to_string(&effective_usage_cutoff).unwrap_or_default(),
                        &cfg.now_iso,
                    ],
                )
                .await?;
            return Ok((Some(effective_usage_cutoff.to_owned()), 0, 0, 0));
        };
        cursor_ms = vm2_core::jscompat_local::time::date_parse(&min_iso)
            .filter(|ms| ms.is_finite())
            .map(|ms| ms.max(archive_floor_ms));
    }

    let Some(mut cur_ms) = cursor_ms else {
        return Ok((None, 0, 0, 0));
    };
    if cur_ms < archive_floor_ms {
        cur_ms = archive_floor_ms;
    }

    let per_scope_cap = cfg.archive_rows_per_scope.clamp(10, 2000);
    let p1_cap = ((per_scope_cap * 40) / 100).max(1);
    let p2_cap = ((per_scope_cap * 20) / 100).max(1);
    let sql = compact_usage_slice_sql(cfg.archive_scope);
    let max_slices = cfg.compaction_max_slices.max(1);
    let mut total_rows = 0i64;
    let mut total_scopes = 0i64;
    let mut slices_run = 0i64;
    let mut last_compacted_iso: Option<String> = vm2_jscompat::time::iso_millis(cur_ms);

    for _ in 0..max_slices {
        if cur_ms >= cutoff_ms {
            break;
        }
        let next_ms = (cur_ms + COMPACT_SLICE_MS).min(cutoff_ms);
        let Some(slice_start) = vm2_jscompat::time::iso_millis(cur_ms) else {
            break;
        };
        let slice_end = if (next_ms - cutoff_ms).abs() < 1.0 {
            effective_usage_cutoff.to_owned()
        } else {
            match vm2_jscompat::time::iso_millis(next_ms) {
                Some(s) => s,
                None => break,
            }
        };
        let slice_end_json = serde_json::to_string(&slice_end).unwrap_or_default();
        let row = match c
            .query_one(
                &sql,
                &[
                    &slice_start,
                    &slice_end,
                    &p1_cap,
                    &p2_cap,
                    &per_scope_cap,
                    &COMPACTED_THROUGH_KEY,
                    &slice_end_json,
                    &cfg.now_iso,
                ],
            )
            .await
        {
            Ok(r) => r,
            Err(e) if missing_table(&e) => return Ok((None, total_rows, total_scopes, slices_run)),
            Err(e) => return Err(e),
        };
        total_rows += row.try_get::<_, i64>("archived_rows").unwrap_or(0);
        total_scopes += row.try_get::<_, i64>("archived_scopes").unwrap_or(0);
        slices_run += 1;
        cur_ms = next_ms;
        last_compacted_iso = Some(slice_end);
    }

    Ok((last_compacted_iso, total_rows, total_scopes, slices_run))
}

async fn prune_and_trim_usage_logs_archive(
    c: &Client,
    cfg: &CleanupOptions,
) -> Result<(i64, i64, i64), PgError> {
    // 1. Delete expired archive scopes and rows past `archive_cutoff`.
    let mut expired = 0i64;
    for _ in 0..HYGIENE_MAX_BATCHES {
        let n = match c
            .execute(
                CTID_DELETE_EXPIRED_ARCHIVE_SCOPES_SQL,
                &[&cfg.archive_cutoff, &cfg.batch_size],
            )
            .await
        {
            Ok(n) => n as i64,
            Err(e) if missing_table(&e) => return Ok((0, 0, 0)),
            Err(e) => return Err(e),
        };
        if n <= 0 {
            break;
        }
        expired += n;
        if n < cfg.batch_size {
            break;
        }
    }
    for _ in 0..HYGIENE_MAX_BATCHES {
        let n = match c
            .execute(
                CTID_DELETE_EXPIRED_ARCHIVE_ROWS_SQL,
                &[&cfg.archive_cutoff, &cfg.batch_size],
            )
            .await
        {
            Ok(n) => n as i64,
            Err(e) if missing_table(&e) => return Ok((expired, 0, 0)),
            Err(e) => return Err(e),
        };
        if n <= 0 {
            break;
        }
        if n < cfg.batch_size {
            break;
        }
    }

    // 2. Cross-day Round-Robin trim for scopes exceeding target * 1.2 (20% hysteresis).
    let target = cfg.archive_rows_per_scope.clamp(10, 2000);
    let trigger = ((target * 6) / 5).max(target + 1);
    let mut trimmed = 0i64;
    for _ in 0..10 {
        let overflow = match c
            .query(
                FIND_OVERFLOW_ARCHIVE_SCOPES_SQL,
                &[&trigger, &ARCHIVE_TRIM_SCOPE_BATCH],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if missing_table(&e) => break,
            Err(e) => return Err(e),
        };
        if overflow.is_empty() {
            break;
        }
        let kinds: Vec<String> = overflow.iter().map(|r| r.get(0)).collect();
        let keys: Vec<String> = overflow.iter().map(|r| r.get(1)).collect();
        let n = c
            .execute(TRIM_OVERFLOW_ARCHIVE_SCOPES_SQL, &[&kinds, &keys, &target])
            .await? as i64;
        trimmed += n;
        if (overflow.len() as i64) < ARCHIVE_TRIM_SCOPE_BATCH || n <= 0 {
            break;
        }
    }

    // 3. Garbage-collect orphaned `usage_logs_archive` sample rows.
    let mut orphan_gc = 0i64;
    for _ in 0..HYGIENE_MAX_BATCHES {
        let n = match c
            .execute(CTID_GC_ORPHAN_ARCHIVE_ROWS_SQL, &[&cfg.batch_size])
            .await
        {
            Ok(n) => n as i64,
            Err(e) if missing_table(&e) => break,
            Err(e) => return Err(e),
        };
        if n <= 0 {
            break;
        }
        orphan_gc += n;
        if n < cfg.batch_size {
            break;
        }
    }

    Ok((expired, trimmed, orphan_gc))
}

async fn batch_delete_optional(
    c: &Client,
    sql: &str,
    cutoff: Option<&str>,
    batch_size: i64,
    max_batches: i64,
) -> Result<i64, PgError> {
    let mut total = 0i64;
    for _ in 0..max_batches {
        let res = match cutoff {
            Some(cut) => c.execute(sql, &[&cut, &batch_size]).await,
            None => c.execute(sql, &[&batch_size]).await,
        };
        let n = match res {
            Ok(n) => n as i64,
            Err(e) if missing_table(&e) => return Ok(total),
            Err(e) => return Err(e),
        };
        if n <= 0 {
            break;
        }
        total += n;
        if n < batch_size {
            break;
        }
    }
    Ok(total)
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
    let effective_attempts_cutoff =
        resolve_effective_usage_cutoff(&cfg.attempts_cutoff, wm_at.as_deref(), v2_wm.as_deref())
            .ok()
            .map(|(cutoff, _)| cutoff);

    // 0c. Compact expiring `usage_logs` into `usage_logs_archive` + `usage_logs_archive_scopes`
    //     before hot deletion; clamp hot delete boundary to compacted cursor so uncompacted slices
    //     are never lost.
    let (mut archive_compacted_rows, mut archive_compacted_scopes, mut archive_compacted_slices) =
        (0i64, 0i64, 0i64);
    let mut compacted_through: Option<String> = None;
    let effective_delete_cutoff: Option<String> = if let Some(ref uc) = effective_usage_cutoff {
        if cfg.archive_enabled {
            match compact_usage_logs_to_archive(c, cfg, uc).await {
                Ok((Some(ct), rows, scopes, slices)) => {
                    archive_compacted_rows = rows;
                    archive_compacted_scopes = scopes;
                    archive_compacted_slices = slices;
                    let clamped = if ct.as_str() < uc.as_str() {
                        ct.clone()
                    } else {
                        uc.clone()
                    };
                    compacted_through = Some(ct);
                    Some(clamped)
                }
                Ok((None, rows, scopes, slices)) => {
                    // Archive table missing (older test schema): fall back to normal usage cutoff.
                    archive_compacted_rows = rows;
                    archive_compacted_scopes = scopes;
                    archive_compacted_slices = slices;
                    Some(uc.clone())
                }
                Err(e) => return Err(e),
            }
        } else {
            Some(uc.clone())
        }
    } else {
        None
    };

    // 0d. Solidify overlapping Codex lifecycles from hot logs before deleting them.
    let codex_lifecycles_solidified = if let Some(delete_cutoff) =
        effective_delete_cutoff.as_deref()
    {
        match vm2_store::repos::credential_lifecycles::CredentialLifecyclesRepo::persist_misattributed_codex_before_prune(
            c,
            delete_cutoff,
        )
        .await
        {
            Ok(n) => n as i64,
            Err(vm2_store::StoreError::Db(ref e)) if missing_table(e) => 0,
            Err(e) => {
                tracing::warn!(error = %e, "[request-log] codex pre-prune lifecycle solidification skipped");
                0
            }
        }
    } else {
        0
    };

    // 1. Archive & delete expired usage_logs in ctid-bounded atomic batches.
    let usage_sql = ctid_archive_and_delete_usage_sql();
    let (mut usage_deleted, mut usage_batches) = (0i64, 0i64);
    let mut usage_drained = true;
    if let Some(usage_cutoff) = effective_delete_cutoff.as_deref() {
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
        if usage_batches >= cfg.max_batches {
            // Check whether backlog remains so we never jump `usage_logs_pruned_through` past
            // undeleted rows on >1M backlogs.
            let more = c
                .query_opt(
                    "SELECT 1 FROM usage_logs WHERE created_at < $1 LIMIT 1",
                    &[&usage_cutoff],
                )
                .await?;
            if more.is_some() {
                usage_drained = false;
            }
        }
    }

    // 2. Monotonically advance `settings.usage_logs_pruned_through` only when fully drained.
    if usage_deleted > 0
        && usage_drained
        && let Some(usage_cutoff) = effective_delete_cutoff.as_deref()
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

    // 4. Trim oldest request_log_debug rows past maxBytes (with pg_total_relation_size fast-path
    //    to avoid scanning/decompressing TOAST every 10 minutes when well under budget).
    let mut debug_by_size = 0i64;
    if cfg.max_bytes > 0 {
        let rel_bytes = c
            .query_opt(
                "SELECT pg_total_relation_size('request_log_debug'::regclass)::bigint AS total_bytes",
                &[],
            )
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<_, Option<i64>>("total_bytes").ok().flatten());
        // Account for up to ~4x TOAST compression on JSON payloads before skipping the exact scan.
        let fast_skip_threshold = cfg.max_bytes / 4;
        let needs_size_scan = rel_bytes.is_none_or(|bytes| bytes > fast_skip_threshold);
        if needs_size_scan {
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
    }

    // 5. Delete expired request_attempts rows using independent `attempts_retain_days`.
    let (mut attempts_deleted, mut attempts_batches) = (0i64, 0i64);
    if let Some(attempts_cutoff) = effective_attempts_cutoff.as_deref() {
        for _ in 0..cfg.max_batches {
            let n = c
                .execute(
                    CTID_DELETE_OLD_ATTEMPTS_SQL,
                    &[&attempts_cutoff, &cfg.batch_size],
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

    // 7. Expire (> archive_retain_days), cross-day trim (~100 rows/scope), and orphan-GC archive.
    let (archive_expired, archive_trimmed, archive_orphan_gc) =
        prune_and_trim_usage_logs_archive(c, cfg).await?;

    // 8. Prune old billing idempotency ledger rows (keeping any active quota hold op_ids).
    let billing_ops_pruned = batch_delete_optional(
        c,
        CTID_DELETE_OLD_BILLING_OPS_SQL,
        Some(&cfg.billing_ops_cutoff),
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;

    // 9. Prune unified audit & delivered/legacy outbox tables.
    let notify_deliveries_pruned = batch_delete_optional(
        c,
        CTID_DELETE_OLD_NOTIFY_DELIVERIES_SQL,
        Some(&cfg.audit_cutoff),
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;
    let jev_events_pruned = batch_delete_optional(
        c,
        CTID_DELETE_OLD_JEV_USAGE_EVENTS_SQL,
        Some(&cfg.audit_cutoff),
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;
    let afo_outbox_pruned = batch_delete_optional(
        c,
        CTID_DELETE_DELIVERED_AFO_OUTBOX_SQL,
        Some(&cfg.audit_cutoff),
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;
    let legacy_scheduler_outbox_pruned = batch_delete_optional(
        c,
        CTID_DELETE_LEGACY_SCHEDULER_OUTBOX_SQL,
        None,
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;
    let legacy_auth_outbox_pruned = batch_delete_optional(
        c,
        CTID_DELETE_LEGACY_AUTH_OUTBOX_SQL,
        None,
        cfg.batch_size,
        HYGIENE_MAX_BATCHES,
    )
    .await?;

    let summary = json!({
        "skipped": false,
        "ran_at": cfg.now_iso,
        "usage_logs": usage_deleted,
        "request_log_debug": debug_by_age + debug_by_size,
        "request_attempts": attempts_deleted,
        "debug_by_age": debug_by_age,
        "debug_by_size": debug_by_size,
        "usage_batches": usage_batches,
        "usage_drained": usage_drained,
        "debug_batches": debug_batches,
        "attempts_batches": attempts_batches,
        "refusal_evidence_archived": refusal_evidence_archived,
        "refusal_evidence_pruned": refusal_evidence_pruned,
        "usage_prune_skipped": effective_usage_cutoff.is_none(),
        "usage_prune_skip_reason": usage_prune_skip_reason,
        "effective_usage_cutoff": effective_delete_cutoff,
        "effective_attempts_cutoff": effective_attempts_cutoff,
        "usage_cutoff_clamped": usage_cutoff_clamped,
        "compacted_through": compacted_through,
        "archive_compacted_rows": archive_compacted_rows,
        "archive_compacted_scopes": archive_compacted_scopes,
        "archive_compacted_slices": archive_compacted_slices,
        "archive_expired": archive_expired,
        "archive_trimmed": archive_trimmed,
        "archive_orphan_gc": archive_orphan_gc,
        "codex_lifecycles_solidified": codex_lifecycles_solidified,
        "billing_ops_pruned": billing_ops_pruned,
        "notify_deliveries_pruned": notify_deliveries_pruned,
        "jev_events_pruned": jev_events_pruned,
        "afo_outbox_pruned": afo_outbox_pruned,
        "legacy_outbox_pruned": legacy_scheduler_outbox_pruned + legacy_auth_outbox_pruned,
    });

    // 10. Best-effort persist last run summary for `/api/panel/database/metrics`.
    let _ = c
        .execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[
                &RETENTION_LAST_SUMMARY_KEY,
                &serde_json::to_string(&summary).unwrap_or_default(),
                &cfg.now_iso,
            ],
        )
        .await;

    Ok(summary)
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

    #[test]
    fn retention_config_defaults_and_clamping() {
        let cfg = RetentionConfig::from_env(&vm2_core::EnvMap::default());
        assert_eq!(cfg.retain_days, 7.0);
        assert_eq!(cfg.debug_retain_days, 3.0);
        assert_eq!(cfg.attempts_retain_days, 3.0);
        assert_eq!(cfg.audit_retain_days, 7.0);
        assert!(cfg.archive_enabled);
        assert_eq!(cfg.archive_retain_days, 30.0);
        assert_eq!(cfg.archive_rows_per_scope, 100);
        assert_eq!(cfg.archive_scope, ArchiveScope::User);

        let mut clamped = cfg;
        clamped.apply(&json!({
            "retain_days": 1,
            "debug_retain_days": 7,
            "attempts_retain_days": 7,
            "archive_retain_days": 30,
            "archive_rows_per_scope": 100,
            "archive_scope": "user_and_slot"
        }));
        assert_eq!(clamped.retain_days, 1.0);
        assert_eq!(clamped.debug_retain_days, 1.0);
        assert_eq!(clamped.attempts_retain_days, 1.0);
        assert_eq!(clamped.archive_retain_days, 30.0);
        assert_eq!(clamped.archive_scope, ArchiveScope::UserAndSlot);
    }

    #[tokio::test]
    async fn pg_tiered_compaction_archives_per_user_with_free_and_prunes_hygiene_tables() {
        let Some(fx) = EvidenceFixture::new("tiered_archive").await else {
            return;
        };
        let c = fx.store.db().write().await.unwrap();
        let now_iso = fx.iso(0);
        // Set dashboard watermarks to `now` so pruning is permitted.
        c.execute(
            "INSERT INTO usage_dashboard_aggregation_watermark (id, last_aggregated_at, last_aggregated_id, updated_at)
             VALUES (1, $1, 'wm-1', NOW())
             ON CONFLICT (id) DO UPDATE SET last_aggregated_at = EXCLUDED.last_aggregated_at",
            &[&now_iso],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[
                &V2_WATERMARK_KEY,
                &serde_json::to_string(&now_iso).unwrap(),
                &now_iso,
            ],
        )
        .await
        .unwrap();

        // Seed user A: 140 expired rows across 2 archived days (days 9 and 10 ago), mix of free
        // 200s, paid 200s, and 500 errors. Seed user B: 25 expired free 200 rows. Plus 5 fresh rows
        // (1 day ago) that must remain in hot `usage_logs`.
        for i in 0..140i64 {
            let day = if i < 70 { 10 } else { 9 };
            let ts = vm2_jscompat::time::iso_millis(
                fx.now_ms - day as f64 * 86_400_000.0 + (i as f64) * 1000.0,
            )
            .unwrap();
            let is_err = i % 20 == 0;
            let status = if is_err { 500 } else { 200 };
            let cost = if is_err || i % 2 == 0 { 0.0 } else { 0.05 };
            let err_code: Option<&str> = is_err.then_some("upstream_error");
            let id = format!("ua-{i:04}");
            c.execute(
                "INSERT INTO usage_logs (id, request_id, created_at, user_id, api_key_id, vm_id, account_id, status, error_code, total_cost, actual_cost, input_tokens, output_tokens)
                 VALUES ($1, $1, $2, 'user-a', 'key-a', 'vm-01', 'acct-a', $3, $4, $5, $5, 10, 5)",
                &[&id, &ts, &status, &err_code, &cost],
            )
            .await
            .unwrap();
        }
        for i in 0..25i64 {
            let ts = vm2_jscompat::time::iso_millis(
                fx.now_ms - 10.0 * 86_400_000.0 + (i as f64) * 1000.0,
            )
            .unwrap();
            let id = format!("ub-{i:04}");
            c.execute(
                "INSERT INTO usage_logs (id, request_id, created_at, user_id, api_key_id, vm_id, account_id, status, total_cost, actual_cost, input_tokens, output_tokens)
                 VALUES ($1, $1, $2, 'user-b', 'key-b', 'vm-02', 'acct-b', 200, 0.0, 0.0, 0, 0)",
                &[&id, &ts],
            )
            .await
            .unwrap();
        }
        for i in 0..5i64 {
            let ts = fx.iso(1);
            let id = format!("hot-{i:04}");
            c.execute(
                "INSERT INTO usage_logs (id, request_id, created_at, user_id, api_key_id, vm_id, status, total_cost, actual_cost)
                 VALUES ($1, $1, $2, 'user-a', 'key-a', 'vm-01', 200, 0.01, 0.01)",
                &[&id, &ts],
            )
            .await
            .unwrap();
        }

        // Seed request_attempts at 5 days ago (must be pruned by attempts_retain_days=3 while
        // usage_logs retain_days=7 keeps 5-day usage_logs) and 1 day ago (must survive).
        let five_days_ago = fx.iso(5);
        let one_day_ago = fx.iso(1);
        c.execute(
            "INSERT INTO request_attempts (request_id, attempt_no, started_at) VALUES ('att-old', 1, $1), ('att-new', 1, $2)",
            &[&five_days_ago, &one_day_ago],
        )
        .await
        .unwrap();

        // Seed billing_applied_ops: one >35d old (pruned), one >35d old with active hold (kept), one fresh (kept).
        let old_op_ts = fx.iso(35);
        c.execute(
            "INSERT INTO api_keys (id, key) VALUES ('k1', 'sk-test-retention-k1')",
            &[],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO billing_applied_ops (op_id, api_key_id, applied_at)
             VALUES ('req:op-old-free', 'k1', $1), ('req:op-old-held', 'k1', $1), ('req:op-fresh', 'k1', $2)",
            &[&old_op_ts, &one_day_ago],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO request_quota_holds (op_id, api_key_id, request_id)
             VALUES ('req:op-old-held', 'k1', 'req-held-1')",
            &[],
        )
        .await
        .unwrap();

        let cfg = RetentionConfig::from_env(&vm2_core::EnvMap::default());
        let mut opts = CleanupOptions::resolve(&cfg, fx.now_ms);
        opts.compaction_max_slices = 16;
        // Run cleanup pass.
        let res = run_retention_cleanup(&c, &opts).await.unwrap();
        assert_eq!(res["skipped"], json!(false));

        // 1. Hot usage_logs kept only the 5 fresh rows; expired rows moved to lifetime archive.
        let hot_cnt: i64 = c
            .query_one("SELECT COUNT(*)::bigint FROM usage_logs", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(hot_cnt, 5);

        let (acct_b_reqs, acct_b_billed): (i64, i64) = {
            let row = c
                .query_one(
                    "SELECT total_requests, billed_requests FROM account_lifetime_usage_archive WHERE account_id = 'acct-b'",
                    &[],
                )
                .await
                .unwrap();
            (row.get(0), row.get(1))
        };
        assert_eq!(acct_b_reqs, 25);
        assert_eq!(acct_b_billed, 25, "free 200 requests must count as billed");

        // 2. Cold archive kept user-a trimmed to <= 100 (across both days, preserving errors) and all 25 free rows of user-b.
        let ua_archived: i64 = c
            .query_one(
                "SELECT COUNT(*)::bigint FROM usage_logs_archive_scopes WHERE scope_kind = 'user' AND scope_key = 'u:user-a'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let ua_days: i64 = c
            .query_one(
                "SELECT COUNT(DISTINCT LEFT(created_at, 10))::bigint FROM usage_logs_archive_scopes WHERE scope_kind = 'user' AND scope_key = 'u:user-a'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let ua_errors: i64 = c
            .query_one(
                "SELECT COUNT(*)::bigint FROM usage_logs_archive WHERE user_id = 'user-a' AND status = 500",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let ub_archived: i64 = c
            .query_one(
                "SELECT COUNT(*)::bigint FROM usage_logs_archive_scopes WHERE scope_kind = 'user' AND scope_key = 'u:user-b'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(ua_archived, 100, "user-a archive trimmed to ~100 rows");
        assert_eq!(ua_days, 2, "cross-day round-robin preserves both days");
        assert_eq!(ua_errors, 7, "all error rows prioritized and retained");
        assert_eq!(ub_archived, 25, "user-b free requests all retained");

        // 3. Independent attempts_retain_days=3 pruned 5-day attempt while keeping 1-day attempt.
        let rem_attempts: Vec<String> = c
            .query(
                "SELECT request_id FROM request_attempts ORDER BY request_id",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rem_attempts, vec!["att-new"]);

        // 4. billing_applied_ops pruned expired unheld op but preserved held op & fresh op.
        let rem_ops: Vec<String> = c
            .query("SELECT op_id FROM billing_applied_ops ORDER BY op_id", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(rem_ops, vec!["req:op-fresh", "req:op-old-held"]);

        fx.drop_schema().await;
    }
}
