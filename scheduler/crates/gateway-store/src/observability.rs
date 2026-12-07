//! Sideband observability store for Rust data-plane parity with Node:
//! 1. `credential_lifecycles` additive request/attempt delta updates (SQLite & PG18 UNNEST).
//! 2. `evidence_files` full-body gzip capture (`<data_dir>/evidence/<YYYY-MM-DD>/ev_<uuid>.json.gz`)
//!    + metadata persistence for upstream refusals, account auth events, and rolling session snapshots.
//! 3. Redis `live:recent` ZSET + `live:recent:req:{id}` String JSON (TTL 15s, max 2000 entries,
//!    trimmed every 5s) bridging the 200ms async write-behind DB flush window.

use crate::auth::{current_time_ms, ms_to_iso, now_iso, parse_iso_to_ms};
use crate::cache::GatewayCache;
use crate::crypto::sha256_hex;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::UsageLogRow;
use async_trait::async_trait;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

pub const LIVE_RECENT_ZSET_KEY: &str = "live:recent";
pub const LIVE_RECENT_REQ_PREFIX: &str = "live:recent:req:";
pub const LIVE_RECENT_TTL_MS: u64 = 15_000;
pub const LIVE_RECENT_MAX_ENTRIES: i64 = 2_000;
pub const LIVE_RECENT_TRIM_INTERVAL_MS: u64 = 5_000;
pub const MAX_RECENT_JEV_STATE_CHARS: usize = 4_096;

pub const EVIDENCE_KIND_REFUSAL: &str = "refusal";
pub const EVIDENCE_KIND_AUTH_EVENT: &str = "auth_event";
pub const EVIDENCE_KIND_SESSION_SNAPSHOT: &str = "session_snapshot";

pub const EVIDENCE_DEFAULT_PIN_DAYS: u64 = 60;
pub const EVIDENCE_DEFAULT_PIN_WINDOW_DAYS: u64 = 7;
pub const EVIDENCE_DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const DAY_MS: u64 = 86_400_000;
const MAX_PENDING_OBSERVABILITY_ITEMS: usize = 16_384;

/// Per-request or per-attempt additive statistics delta targeting `credential_lifecycles`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CredentialLifecycleDelta {
    /// Canonical slot id (`vm-01` for Claude/Codex, `gemini:<raw_id>` for Gemini).
    pub slot_id: String,
    /// `"anthropic" | "openai" | "gemini"`.
    pub provider: String,
    pub account_id: Option<String>,
    pub credential_key: Option<String>,
    pub owner_user_id: Option<String>,
    pub http_status: u16,
    pub upstream_status: Option<u16>,
    pub is_success: bool,
    pub is_attempt_error: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub duration_ms: i64,
    pub first_token_ms: Option<i64>,
    pub timestamp_iso: String,
}

impl CredentialLifecycleDelta {
    /// Build a completed-request lifecycle delta from a `UsageLogRow` (`recordRequest` parity).
    pub fn from_usage_log(row: &UsageLogRow) -> Option<Self> {
        let raw_slot = row
            .vm_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let provider = infer_provider_from_usage_row(raw_slot, row);
        let slot_id = canonical_lifecycle_slot_id(raw_slot, provider);
        let http_status = row.status.unwrap_or(0).clamp(0, u16::MAX as i32) as u16;
        let upstream_status = row
            .upstream_status
            .filter(|&s| s > 0)
            .map(|s| s.clamp(0, u16::MAX as i32) as u16);
        let is_success = (200..300).contains(&http_status)
            && row
                .error_code
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty();
        let ts = if row.created_at.trim().is_empty() {
            now_iso()
        } else {
            row.created_at.clone()
        };
        let cache_creation_tokens = row
            .cache_creation_tokens
            .unwrap_or(row.cache_creation_5m_tokens + row.cache_creation_1h_tokens)
            .max(0);
        Some(Self {
            slot_id,
            provider: provider.to_string(),
            account_id: row
                .final_account_id
                .clone()
                .or_else(|| row.account_id.clone()),
            credential_key: row.usage_account_id.clone(),
            owner_user_id: row.vm_owner_user_id.clone(),
            http_status,
            upstream_status,
            is_success,
            is_attempt_error: false,
            input_tokens: row.input_tokens.max(0),
            output_tokens: row.output_tokens.max(0),
            cache_read_tokens: row.cache_read_tokens.max(0),
            cache_creation_tokens,
            total_cost: row.total_cost.unwrap_or(0.0).max(0.0),
            actual_cost: row.actual_cost.unwrap_or(0.0).max(0.0),
            duration_ms: row.duration_ms.unwrap_or(0).max(0),
            first_token_ms: row.first_token_ms.filter(|&t| t >= 0),
            timestamp_iso: ts,
        })
    }

    /// Build an intermediate failed-attempt delta (`recordAttemptError` parity).
    pub fn attempt_error(
        slot_id: &str,
        provider: &str,
        status_code: u16,
        timestamp_iso: Option<String>,
    ) -> Option<Self> {
        let trimmed = slot_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let prov = normalize_lifecycle_provider(provider, trimmed);
        Some(Self {
            slot_id: canonical_lifecycle_slot_id(trimmed, prov),
            provider: prov.to_string(),
            http_status: status_code,
            upstream_status: (status_code > 0).then_some(status_code),
            is_success: false,
            is_attempt_error: true,
            timestamp_iso: timestamp_iso.unwrap_or_else(now_iso),
            ..Self::default()
        })
    }
}

/// 20-column `evidence_files` row aligned 1:1 with `src/lib/db/repos/evidence-files-repo.mjs`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EvidenceFileRow {
    pub evidence_id: String,
    pub kind: String,
    pub request_id: String,
    pub account_id: Option<String>,
    pub vm_id: Option<String>,
    pub session_key: Option<String>,
    pub status: Option<i32>,
    pub error_code: Option<String>,
    pub error_class: Option<String>,
    pub path: String,
    pub sha256: String,
    pub bytes: i64,
    pub raw_bytes: i64,
    pub hold: bool,
    pub created_at: String,
    pub pinned_until: Option<String>,
    pub pinned_at: Option<String>,
    pub pin_reason: Option<String>,
    pub unpinned_at: Option<String>,
    pub unpinned_by: Option<String>,
}

/// Input payload for writing a gzipped evidence artifact + `evidence_files` metadata row.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvidenceCaptureInput {
    pub kind: String,
    pub request_id: String,
    pub account_id: Option<String>,
    pub vm_id: Option<String>,
    pub session_key: Option<String>,
    pub status: Option<i32>,
    pub error_code: Option<String>,
    pub error_class: Option<String>,
    pub summary_json: serde_json::Value,
    pub inbound_body_json: serde_json::Value,
    pub created_at: String,
}

/// Completed request entry bridged into Redis `live:recent` + `live:recent:req:{id}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveRecentEntry {
    pub request_id: String,
    pub completed_at_ms: u64,
    pub payload_json: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservabilityStats {
    pub lifecycle_deltas_flushed: u64,
    pub evidence_written: u64,
    pub evidence_pinned: u64,
    pub evidence_failed: u64,
    pub live_recent_flushed: u64,
    pub live_recent_trims: u64,
}

#[async_trait]
pub trait SidebandObservabilitySink: Send + Sync {
    fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta);
    fn record_evidence_capture(&self, input: EvidenceCaptureInput);
    fn record_live_recent(&self, entry: LiveRecentEntry);
    async fn flush(&self) -> Result<usize, StoreError>;
}

#[derive(Default)]
struct PendingObservability {
    lifecycle_deltas: VecDeque<CredentialLifecycleDelta>,
    evidence_captures: VecDeque<EvidenceCaptureInput>,
    staged_snapshots: HashMap<String, EvidenceCaptureInput>,
    live_recent: VecDeque<LiveRecentEntry>,
    last_recent_trim_ms: u64,
    recent_writes_since_trim: i64,
}

#[derive(Default)]
struct ObservabilityCounters {
    lifecycle_deltas_flushed: AtomicU64,
    evidence_written: AtomicU64,
    evidence_pinned: AtomicU64,
    evidence_failed: AtomicU64,
    live_recent_flushed: AtomicU64,
    live_recent_trims: AtomicU64,
}

/// Concrete sideband observability store wired to `StoreDatabase`, `GatewayCache`, and `<data_dir>/evidence`.
pub struct GatewayObservabilityStore {
    db: StoreDatabase,
    cache: Option<Arc<GatewayCache>>,
    evidence_root: PathBuf,
    max_body_bytes: usize,
    pin_days: u64,
    pin_window_days: u64,
    pending: Mutex<PendingObservability>,
    flush_lock: AsyncMutex<()>,
    counters: ObservabilityCounters,
}

impl GatewayObservabilityStore {
    pub fn new(
        db: StoreDatabase,
        cache: Option<Arc<GatewayCache>>,
        data_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            cache,
            evidence_root: data_dir.join("evidence"),
            max_body_bytes: EVIDENCE_DEFAULT_MAX_BODY_BYTES,
            pin_days: EVIDENCE_DEFAULT_PIN_DAYS,
            pin_window_days: EVIDENCE_DEFAULT_PIN_WINDOW_DAYS,
            pending: Mutex::new(PendingObservability::default()),
            flush_lock: AsyncMutex::new(()),
            counters: ObservabilityCounters::default(),
        })
    }

    pub fn db(&self) -> &StoreDatabase {
        &self.db
    }

    pub fn cache(&self) -> Option<&Arc<GatewayCache>> {
        self.cache.as_ref()
    }

    pub fn evidence_root(&self) -> &PathBuf {
        &self.evidence_root
    }

    pub fn pending_counts(&self) -> (usize, usize, usize) {
        let p = self.pending.lock();
        (
            p.lifecycle_deltas.len(),
            p.evidence_captures.len() + p.staged_snapshots.len(),
            p.live_recent.len(),
        )
    }

    pub fn stats(&self) -> ObservabilityStats {
        ObservabilityStats {
            lifecycle_deltas_flushed: self
                .counters
                .lifecycle_deltas_flushed
                .load(Ordering::Relaxed),
            evidence_written: self.counters.evidence_written.load(Ordering::Relaxed),
            evidence_pinned: self.counters.evidence_pinned.load(Ordering::Relaxed),
            evidence_failed: self.counters.evidence_failed.load(Ordering::Relaxed),
            live_recent_flushed: self.counters.live_recent_flushed.load(Ordering::Relaxed),
            live_recent_trims: self.counters.live_recent_trims.load(Ordering::Relaxed),
        }
    }

    /// Pin evidence rows matching `account_id` and/or `vm_id` created within the last
    /// `pin_window_days` for `pin_days` (`EvidenceStore._pinUnlocked` parity).
    /// Never shortens an existing longer `pinned_until`.
    pub async fn pin_for_account_event(
        &self,
        account_id: Option<&str>,
        vm_id: Option<&str>,
        reason: &str,
        now_ms: u64,
    ) -> Result<usize, StoreError> {
        let clean_acc = clean_opt_str(account_id);
        let clean_vm = clean_opt_str(vm_id);
        if clean_acc.is_none() && clean_vm.is_none() {
            return Ok(0);
        }
        let ref_ms = if now_ms > 0 {
            now_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(ref_ms);
        let since_iso = ms_to_iso(ref_ms.saturating_sub(self.pin_window_days * DAY_MS));
        let until_iso = ms_to_iso(ref_ms.saturating_add(self.pin_days * DAY_MS));
        let trimmed_reason: String = if reason.trim().is_empty() {
            "account_event".to_string()
        } else {
            reason.trim().chars().take(200).collect()
        };

        let pinned = pin_evidence_in_db(
            &self.db,
            clean_acc.as_deref(),
            clean_vm.as_deref(),
            &since_iso,
            &until_iso,
            &trimmed_reason,
            &now_iso_str,
        )
        .await?;

        if pinned > 0 {
            self.counters
                .evidence_pinned
                .fetch_add(pinned as u64, Ordering::Relaxed);
            if let Some(ref cache) = self.cache {
                cache
                    .publish_invalidation(&["entity:evidence_files:".to_string()], Some(&self.db))
                    .await;
            }
        }
        Ok(pinned)
    }

    /// Read and integrity-check one stored evidence artifact (`EvidenceStore.read` parity).
    pub async fn read_and_verify_evidence(
        &self,
        evidence_id: &str,
    ) -> Result<Option<(EvidenceFileRow, bool, Value)>, StoreError> {
        let Some(row) = get_evidence_row_in_db(&self.db, evidence_id).await? else {
            return Ok(None);
        };
        let abs = resolve_evidence_abs_path(&self.evidence_root, &row.path);
        let gz_bytes = tokio::fs::read(&abs).await?;
        let mut decoder = GzDecoder::new(&gz_bytes[..]);
        let mut raw_text = String::new();
        decoder.read_to_string(&mut raw_text)?;
        let digest = sha256_hex(raw_text.as_bytes());
        let integrity_ok = digest == row.sha256;
        let parsed: Value = serde_json::from_str(&raw_text)?;
        Ok(Some((row, integrity_ok, parsed)))
    }
}

#[async_trait]
impl SidebandObservabilitySink for GatewayObservabilityStore {
    fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta) {
        if delta.slot_id.trim().is_empty() {
            return;
        }
        let mut p = self.pending.lock();
        if p.lifecycle_deltas.len() >= MAX_PENDING_OBSERVABILITY_ITEMS {
            p.lifecycle_deltas.pop_front();
        }
        p.lifecycle_deltas.push_back(delta);
    }

    fn record_evidence_capture(&self, input: EvidenceCaptureInput) {
        let mut p = self.pending.lock();
        if input.kind == EVIDENCE_KIND_SESSION_SNAPSHOT {
            if let Some(sess) = clean_opt_str(input.session_key.as_deref()) {
                if !p.staged_snapshots.contains_key(&sess)
                    && p.staged_snapshots.len() >= MAX_PENDING_OBSERVABILITY_ITEMS
                {
                    if let Some(evict) = p.staged_snapshots.keys().next().cloned() {
                        p.staged_snapshots.remove(&evict);
                    }
                }
                p.staged_snapshots.insert(sess, input);
                return;
            }
        }
        if p.evidence_captures.len() >= MAX_PENDING_OBSERVABILITY_ITEMS {
            p.evidence_captures.pop_front();
        }
        p.evidence_captures.push_back(input);
    }

    fn record_live_recent(&self, entry: LiveRecentEntry) {
        if entry.request_id.trim().is_empty() || entry.payload_json.is_empty() {
            return;
        }
        let mut p = self.pending.lock();
        if p.live_recent.len() >= MAX_PENDING_OBSERVABILITY_ITEMS {
            p.live_recent.pop_front();
        }
        p.live_recent.push_back(entry);
    }

    async fn flush(&self) -> Result<usize, StoreError> {
        let _guard = self.flush_lock.lock().await;
        let (deltas, captures, snapshots, recent_items) = {
            let mut p = self.pending.lock();
            (
                std::mem::take(&mut p.lifecycle_deltas),
                std::mem::take(&mut p.evidence_captures),
                std::mem::take(&mut p.staged_snapshots),
                std::mem::take(&mut p.live_recent),
            )
        };

        let mut total_processed = 0usize;
        let mut first_err: Option<StoreError> = None;

        // 1. Flush `credential_lifecycles` additive deltas (PG18 UNNEST / SQLite BEGIN IMMEDIATE).
        if !deltas.is_empty() {
            let delta_count = deltas.len();
            match flush_lifecycle_deltas(&self.db, deltas).await {
                Ok(()) => {
                    self.counters
                        .lifecycle_deltas_flushed
                        .fetch_add(delta_count as u64, Ordering::Relaxed);
                    total_processed += delta_count;
                }
                Err(err) => {
                    first_err.get_or_insert(err);
                }
            }
        }

        // 2. Flush `evidence_files` (`session_snapshot`, `refusal` hold, `auth_event` auto-pin).
        if !captures.is_empty() || !snapshots.is_empty() {
            let ev_count = self.flush_evidence_batch(captures, snapshots).await;
            total_processed += ev_count;
        }

        // 3. Flush Redis `live:recent` + `live:recent:req:{id}` (fail-open when Redis absent/open).
        if !recent_items.is_empty() {
            let flushed_recent = self.flush_live_recent_batch(recent_items).await;
            total_processed += flushed_recent;
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(total_processed)
    }
}

// ============================================================================
// 1. `credential_lifecycles` 25-column additive delta writer (SQLite & PG18 UNNEST)
// ============================================================================

const PG_UNNEST_APPLY_DELTAS_SQL: &str = r#"
UPDATE credential_lifecycles AS t SET
  active_ms = t.active_ms + d.active_ms_delta,
  refresh_count = t.refresh_count + d.refresh_count,
  refresh_fail_count = t.refresh_fail_count + d.refresh_fail_count,
  last_refreshed_at = CASE
    WHEN d.last_refreshed_at IS NULL THEN t.last_refreshed_at
    WHEN t.last_refreshed_at IS NULL OR d.last_refreshed_at > t.last_refreshed_at THEN d.last_refreshed_at
    ELSE t.last_refreshed_at
  END,
  first_used_at = CASE
    WHEN d.first_used_at IS NULL THEN t.first_used_at
    WHEN t.first_used_at IS NULL OR d.first_used_at < t.first_used_at THEN d.first_used_at
    ELSE t.first_used_at
  END,
  last_used_at = CASE
    WHEN d.last_used_at IS NULL THEN t.last_used_at
    WHEN t.last_used_at IS NULL OR d.last_used_at > t.last_used_at THEN d.last_used_at
    ELSE t.last_used_at
  END,
  requests = t.requests + d.requests,
  success_requests = t.success_requests + d.success_requests,
  error_requests = t.error_requests + d.error_requests,
  status_429_count = t.status_429_count + d.status_429_count,
  status_401_count = t.status_401_count + d.status_401_count,
  status_403_count = t.status_403_count + d.status_403_count,
  status_5xx_count = t.status_5xx_count + d.status_5xx_count,
  status_529_count = t.status_529_count + d.status_529_count,
  attempt_errors = t.attempt_errors + d.attempt_errors,
  input_tokens = t.input_tokens + d.input_tokens,
  output_tokens = t.output_tokens + d.output_tokens,
  cache_read_tokens = t.cache_read_tokens + d.cache_read_tokens,
  cache_creation_tokens = t.cache_creation_tokens + d.cache_creation_tokens,
  total_cost = t.total_cost + d.total_cost,
  actual_cost = t.actual_cost + d.actual_cost,
  duration_ms_sum = t.duration_ms_sum + d.duration_ms_sum,
  ttft_ms_sum = t.ttft_ms_sum + d.ttft_ms_sum,
  ttft_count = t.ttft_count + d.ttft_count,
  updated_at = d.updated_at
FROM UNNEST(
  $1::text[],
  $2::bigint[],
  $3::bigint[],
  $4::bigint[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::bigint[],
  $9::bigint[],
  $10::bigint[],
  $11::bigint[],
  $12::bigint[],
  $13::bigint[],
  $14::bigint[],
  $15::bigint[],
  $16::bigint[],
  $17::bigint[],
  $18::bigint[],
  $19::bigint[],
  $20::bigint[],
  $21::double precision[],
  $22::double precision[],
  $23::bigint[],
  $24::bigint[],
  $25::bigint[],
  $26::text[]
) AS d(
  lifecycle_id,
  active_ms_delta,
  refresh_count,
  refresh_fail_count,
  last_refreshed_at,
  first_used_at,
  last_used_at,
  requests,
  success_requests,
  error_requests,
  status_429_count,
  status_401_count,
  status_403_count,
  status_5xx_count,
  status_529_count,
  attempt_errors,
  input_tokens,
  output_tokens,
  cache_read_tokens,
  cache_creation_tokens,
  total_cost,
  actual_cost,
  duration_ms_sum,
  ttft_ms_sum,
  ttft_count,
  updated_at
)
WHERE t.lifecycle_id = d.lifecycle_id
"#;

const SQLITE_APPLY_DELTA_SQL: &str = r#"
UPDATE credential_lifecycles SET
  active_ms = active_ms + ?1,
  refresh_count = refresh_count + ?2,
  refresh_fail_count = refresh_fail_count + ?3,
  last_refreshed_at = CASE
    WHEN NULLIF(?4, '') IS NULL THEN last_refreshed_at
    WHEN last_refreshed_at IS NULL OR ?4 > last_refreshed_at THEN ?4
    ELSE last_refreshed_at
  END,
  first_used_at = CASE
    WHEN NULLIF(?5, '') IS NULL THEN first_used_at
    WHEN first_used_at IS NULL OR ?5 < first_used_at THEN ?5
    ELSE first_used_at
  END,
  last_used_at = CASE
    WHEN NULLIF(?6, '') IS NULL THEN last_used_at
    WHEN last_used_at IS NULL OR ?6 > last_used_at THEN ?6
    ELSE last_used_at
  END,
  requests = requests + ?7,
  success_requests = success_requests + ?8,
  error_requests = error_requests + ?9,
  status_429_count = status_429_count + ?10,
  status_401_count = status_401_count + ?11,
  status_403_count = status_403_count + ?12,
  status_5xx_count = status_5xx_count + ?13,
  status_529_count = status_529_count + ?14,
  attempt_errors = attempt_errors + ?15,
  input_tokens = input_tokens + ?16,
  output_tokens = output_tokens + ?17,
  cache_read_tokens = cache_read_tokens + ?18,
  cache_creation_tokens = cache_creation_tokens + ?19,
  total_cost = total_cost + ?20,
  actual_cost = actual_cost + ?21,
  duration_ms_sum = duration_ms_sum + ?22,
  ttft_ms_sum = ttft_ms_sum + ?23,
  ttft_count = ttft_count + ?24,
  updated_at = ?25
WHERE lifecycle_id = ?26
"#;

#[derive(Clone, Debug)]
struct CoalescedSlotDelta {
    slot_id: String,
    provider: String,
    account_id: Option<String>,
    credential_key: Option<String>,
    owner_user_id: Option<String>,
    first_used_at: Option<String>,
    last_used_at: Option<String>,
    updated_at: String,
    requests: i64,
    success_requests: i64,
    error_requests: i64,
    status_429_count: i64,
    status_401_count: i64,
    status_403_count: i64,
    status_5xx_count: i64,
    status_529_count: i64,
    attempt_errors: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    total_cost: f64,
    actual_cost: f64,
    duration_ms_sum: i64,
    ttft_ms_sum: i64,
    ttft_count: i64,
}

/// Normalize provider identifiers (`"anthropic" | "openai" | "gemini"`).
pub fn normalize_lifecycle_provider(provider: &str, slot_id: &str) -> &'static str {
    let p = provider.trim().to_ascii_lowercase();
    match p.as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" | "gpt" | "chatgpt" => "openai",
        "gemini" | "google" | "antigravity" => "gemini",
        _ => {
            let s = slot_id.trim();
            if s.starts_with("gemini:") || s.starts_with("gemini-") {
                "gemini"
            } else {
                "anthropic"
            }
        }
    }
}

/// Canonicalize `slot_id`: Claude/Codex use raw `vm_id`, Gemini uses `gemini:<raw_id>`.
pub fn canonical_lifecycle_slot_id(slot_id: &str, provider: &str) -> String {
    let trimmed = slot_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let prov = normalize_lifecycle_provider(provider, trimmed);
    if prov == "gemini" {
        if let Some(rest) = trimmed.strip_prefix("gemini:") {
            return format!("gemini:{}", rest.trim());
        }
        return format!("gemini:{trimmed}");
    }
    trimmed.to_string()
}

fn infer_provider_from_usage_row(raw_slot: &str, row: &UsageLogRow) -> &'static str {
    if let Some(ck) = row.usage_account_id.as_deref() {
        let lower = ck.trim().to_ascii_lowercase();
        if lower.starts_with("openai:") {
            return "openai";
        }
        if lower.starts_with("gemini:") {
            return "gemini";
        }
        if lower.starts_with("claude:") {
            return "anthropic";
        }
    }
    if let Some(via) = row.via.as_deref() {
        let lower = via.trim().to_ascii_lowercase();
        if lower.starts_with("codex") {
            return "openai";
        }
        if lower == "craggemini" || lower.starts_with("gemini") {
            return "gemini";
        }
    }
    if raw_slot.starts_with("gemini:") || raw_slot.starts_with("gemini-") {
        return "gemini";
    }
    "anthropic"
}

fn classify_status_buckets(code: u16) -> (i64, i64, i64, i64, i64) {
    let s429 = i64::from(code == 429);
    let s401 = i64::from(code == 401);
    let s403 = i64::from(code == 403);
    let s529 = i64::from(code == 529);
    let s5xx = i64::from((500..600).contains(&code));
    (s429, s401, s403, s5xx, s529)
}

fn derive_fallback_credential_key(d: &CoalescedSlotDelta) -> String {
    if let Some(ck) = clean_opt_str(d.credential_key.as_deref()) {
        return ck;
    }
    let raw_slot = d
        .slot_id
        .strip_prefix("gemini:")
        .unwrap_or(d.slot_id.as_str());
    if let Some(acct) = clean_opt_str(d.account_id.as_deref()).filter(|a| a != raw_slot) {
        return match d.provider.as_str() {
            "anthropic" if !acct.starts_with("claude:") => format!("claude:{acct}"),
            "openai" if !acct.starts_with("openai:") => format!("openai:{acct}"),
            "gemini" if !acct.starts_with("gemini:") => format!("gemini:sub:{acct}"),
            _ => acct,
        };
    }
    format!("{}:slot:{raw_slot}", d.provider)
}

fn coalesce_lifecycle_deltas(
    deltas: VecDeque<CredentialLifecycleDelta>,
) -> Vec<CoalescedSlotDelta> {
    let mut by_slot: BTreeMap<String, CoalescedSlotDelta> = BTreeMap::new();
    for d in deltas {
        let prov = normalize_lifecycle_provider(&d.provider, &d.slot_id);
        let slot_id = canonical_lifecycle_slot_id(&d.slot_id, prov);
        if slot_id.is_empty() {
            continue;
        }
        let ts = if d.timestamp_iso.trim().is_empty() {
            now_iso()
        } else {
            d.timestamp_iso.trim().to_string()
        };
        let status_code = d
            .upstream_status
            .filter(|&s| s > 0)
            .unwrap_or(d.http_status);
        let (s429, s401, s403, s5xx, s529) = classify_status_buckets(status_code);

        let entry = by_slot
            .entry(slot_id.clone())
            .or_insert_with(|| CoalescedSlotDelta {
                slot_id,
                provider: prov.to_string(),
                account_id: clean_opt_str(d.account_id.as_deref()),
                credential_key: clean_opt_str(d.credential_key.as_deref()),
                owner_user_id: clean_opt_str(d.owner_user_id.as_deref()),
                first_used_at: None,
                last_used_at: None,
                updated_at: ts.clone(),
                requests: 0,
                success_requests: 0,
                error_requests: 0,
                status_429_count: 0,
                status_401_count: 0,
                status_403_count: 0,
                status_5xx_count: 0,
                status_529_count: 0,
                attempt_errors: 0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                total_cost: 0.0,
                actual_cost: 0.0,
                duration_ms_sum: 0,
                ttft_ms_sum: 0,
                ttft_count: 0,
            });

        if entry.account_id.is_none() {
            entry.account_id = clean_opt_str(d.account_id.as_deref());
        }
        if entry.credential_key.is_none() {
            entry.credential_key = clean_opt_str(d.credential_key.as_deref());
        }
        if entry.owner_user_id.is_none() {
            entry.owner_user_id = clean_opt_str(d.owner_user_id.as_deref());
        }
        if ts > entry.updated_at {
            entry.updated_at = ts.clone();
        }

        entry.status_429_count += s429;
        entry.status_401_count += s401;
        entry.status_403_count += s403;
        entry.status_5xx_count += s5xx;
        entry.status_529_count += s529;

        if d.is_attempt_error {
            entry.attempt_errors += 1;
        } else {
            entry.requests += 1;
            if d.is_success {
                entry.success_requests += 1;
            } else {
                entry.error_requests += 1;
            }
            entry.input_tokens += d.input_tokens.max(0);
            entry.output_tokens += d.output_tokens.max(0);
            entry.cache_read_tokens += d.cache_read_tokens.max(0);
            entry.cache_creation_tokens += d.cache_creation_tokens.max(0);
            entry.total_cost += if d.total_cost.is_finite() && d.total_cost > 0.0 {
                d.total_cost
            } else {
                0.0
            };
            entry.actual_cost += if d.actual_cost.is_finite() && d.actual_cost > 0.0 {
                d.actual_cost
            } else {
                0.0
            };
            entry.duration_ms_sum += d.duration_ms.max(0);
            if let Some(ttft) = d.first_token_ms.filter(|&t| t >= 0) {
                entry.ttft_ms_sum += ttft;
                entry.ttft_count += 1;
            }
            match &entry.first_used_at {
                Some(cur) if ts >= *cur => {}
                _ => entry.first_used_at = Some(ts.clone()),
            }
            match &entry.last_used_at {
                Some(cur) if ts <= *cur => {}
                _ => entry.last_used_at = Some(ts),
            }
        }
    }
    by_slot.into_values().collect()
}

fn is_missing_table_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("no such table") || lower.contains("does not exist")
}

async fn flush_lifecycle_deltas(
    db: &StoreDatabase,
    deltas: VecDeque<CredentialLifecycleDelta>,
) -> Result<(), StoreError> {
    let coalesced = coalesce_lifecycle_deltas(deltas);
    if coalesced.is_empty() {
        return Ok(());
    }
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .write(move |conn| apply_lifecycle_deltas_sqlite(conn, &coalesced))
                .await
        }
        StoreDatabase::Postgres(pool) => apply_lifecycle_deltas_pg(pool, &coalesced).await,
    }
}

fn apply_lifecycle_deltas_sqlite(
    conn: &mut rusqlite::Connection,
    coalesced: &[CoalescedSlotDelta],
) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let mut find_stmt = match tx.prepare(
        "SELECT lifecycle_id FROM credential_lifecycles
         WHERE slot_id = ?1 AND status = 'active'
         ORDER BY loaded_at DESC LIMIT 1",
    ) {
        Ok(s) => s,
        Err(e) if is_missing_table_msg(&e.to_string()) => return Ok(()),
        Err(e) => return Err(StoreError::Database(e.to_string())),
    };

    let mut insert_auto_stmt = tx
        .prepare(
            "INSERT INTO credential_lifecycles (
                lifecycle_id, credential_key, provider, auth_method, slot_id,
                external_account_id, status, loaded_at, active_since, last_state,
                created_at, updated_at, owner_user_id, load_source
             ) VALUES (?1, ?2, ?3, 'oauth', ?4, ?5, 'active', ?6, ?6, 'ok', ?6, ?6, ?7, 'traffic_auto_open')
             ON CONFLICT(lifecycle_id) DO NOTHING",
        )
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let mut apply_stmt = tx
        .prepare(SQLITE_APPLY_DELTA_SQL)
        .map_err(|e| StoreError::Database(e.to_string()))?;

    for d in coalesced {
        let existing_id: Option<String> = find_stmt
            .query_row(rusqlite::params![&d.slot_id], |r| r.get(0))
            .ok();
        let lifecycle_id = match existing_id {
            Some(id) => id,
            None => {
                let new_id = Uuid::new_v4().to_string();
                let cred_key = derive_fallback_credential_key(d);
                let loaded_at = d.first_used_at.as_deref().unwrap_or(&d.updated_at);
                insert_auto_stmt
                    .execute(rusqlite::params![
                        &new_id,
                        &cred_key,
                        &d.provider,
                        &d.slot_id,
                        &d.account_id,
                        loaded_at,
                        &d.owner_user_id,
                    ])
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                new_id
            }
        };

        let zero_i64 = 0i64;
        let none_str: Option<&str> = None;
        apply_stmt
            .execute(rusqlite::params![
                zero_i64,
                zero_i64,
                zero_i64,
                none_str,
                &d.first_used_at,
                &d.last_used_at,
                d.requests,
                d.success_requests,
                d.error_requests,
                d.status_429_count,
                d.status_401_count,
                d.status_403_count,
                d.status_5xx_count,
                d.status_529_count,
                d.attempt_errors,
                d.input_tokens,
                d.output_tokens,
                d.cache_read_tokens,
                d.cache_creation_tokens,
                d.total_cost,
                d.actual_cost,
                d.duration_ms_sum,
                d.ttft_ms_sum,
                d.ttft_count,
                &d.updated_at,
                &lifecycle_id,
            ])
            .map_err(|e| StoreError::Database(e.to_string()))?;
    }

    drop(apply_stmt);
    drop(insert_auto_stmt);
    drop(find_stmt);
    tx.commit()
        .map_err(|e| StoreError::Database(e.to_string()))?;
    Ok(())
}

async fn apply_lifecycle_deltas_pg(
    pool: &deadpool_postgres::Pool,
    coalesced: &[CoalescedSlotDelta],
) -> Result<(), StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

    let slot_ids: Vec<String> = coalesced.iter().map(|d| d.slot_id.clone()).collect();
    let active_rows = match client
        .query(
            "SELECT DISTINCT ON (slot_id) slot_id, lifecycle_id
             FROM credential_lifecycles
             WHERE slot_id = ANY($1::text[]) AND status = 'active'
             ORDER BY slot_id, loaded_at DESC",
            &[&slot_ids],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e)
            if e.code().map(|c| c.code()) == Some("42P01")
                || is_missing_table_msg(&e.to_string()) =>
        {
            return Ok(());
        }
        Err(e) => return Err(StoreError::Database(e.to_string())),
    };

    let mut active_map: HashMap<String, String> = HashMap::with_capacity(active_rows.len());
    for row in active_rows {
        let sid: String = row.get(0);
        let lid: String = row.get(1);
        active_map.insert(sid, lid);
    }

    // Auto-open structural rows for slots not yet registered in `credential_lifecycles`.
    let mut new_lids = Vec::new();
    let mut new_ckeys = Vec::new();
    let mut new_provs = Vec::new();
    let mut new_sids = Vec::new();
    let mut new_accts: Vec<Option<String>> = Vec::new();
    let mut new_loaded = Vec::new();
    let mut new_owners: Vec<Option<String>> = Vec::new();

    let mut resolved_lids = Vec::with_capacity(coalesced.len());
    for d in coalesced {
        if let Some(lid) = active_map.get(&d.slot_id) {
            resolved_lids.push(lid.clone());
        } else {
            let lid = Uuid::new_v4().to_string();
            new_lids.push(lid.clone());
            new_ckeys.push(derive_fallback_credential_key(d));
            new_provs.push(d.provider.clone());
            new_sids.push(d.slot_id.clone());
            new_accts.push(d.account_id.clone());
            new_loaded.push(
                d.first_used_at
                    .clone()
                    .unwrap_or_else(|| d.updated_at.clone()),
            );
            new_owners.push(d.owner_user_id.clone());
            resolved_lids.push(lid);
        }
    }

    if !new_lids.is_empty() {
        client
            .execute(
                "INSERT INTO credential_lifecycles (
                    lifecycle_id, credential_key, provider, auth_method, slot_id,
                    external_account_id, status, loaded_at, active_since, last_state,
                    created_at, updated_at, owner_user_id, load_source
                 )
                 SELECT
                    u.lid, u.ckey, u.prov, 'oauth', u.sid,
                    u.acct, 'active', u.loaded, u.loaded, 'ok',
                    u.loaded, u.loaded, u.owner_id, 'traffic_auto_open'
                 FROM UNNEST(
                    $1::text[], $2::text[], $3::text[], $4::text[],
                    $5::text[], $6::text[], $7::text[]
                 ) AS u(lid, ckey, prov, sid, acct, loaded, owner_id)
                 ON CONFLICT (lifecycle_id) DO NOTHING",
                &[
                    &new_lids,
                    &new_ckeys,
                    &new_provs,
                    &new_sids,
                    &new_accts,
                    &new_loaded,
                    &new_owners,
                ],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
    }

    let n = coalesced.len();
    let zeros = vec![0i64; n];
    let none_dates: Vec<Option<String>> = vec![None; n];
    let mut first_used_ats = Vec::with_capacity(n);
    let mut last_used_ats = Vec::with_capacity(n);
    let mut requests = Vec::with_capacity(n);
    let mut success_requests = Vec::with_capacity(n);
    let mut error_requests = Vec::with_capacity(n);
    let mut s429 = Vec::with_capacity(n);
    let mut s401 = Vec::with_capacity(n);
    let mut s403 = Vec::with_capacity(n);
    let mut s5xx = Vec::with_capacity(n);
    let mut s529 = Vec::with_capacity(n);
    let mut attempt_errors = Vec::with_capacity(n);
    let mut input_tokens = Vec::with_capacity(n);
    let mut output_tokens = Vec::with_capacity(n);
    let mut cache_read_tokens = Vec::with_capacity(n);
    let mut cache_creation_tokens = Vec::with_capacity(n);
    let mut total_costs = Vec::with_capacity(n);
    let mut actual_costs = Vec::with_capacity(n);
    let mut duration_ms_sums = Vec::with_capacity(n);
    let mut ttft_ms_sums = Vec::with_capacity(n);
    let mut ttft_counts = Vec::with_capacity(n);
    let mut updated_ats = Vec::with_capacity(n);

    for d in coalesced {
        first_used_ats.push(d.first_used_at.clone());
        last_used_ats.push(d.last_used_at.clone());
        requests.push(d.requests);
        success_requests.push(d.success_requests);
        error_requests.push(d.error_requests);
        s429.push(d.status_429_count);
        s401.push(d.status_401_count);
        s403.push(d.status_403_count);
        s5xx.push(d.status_5xx_count);
        s529.push(d.status_529_count);
        attempt_errors.push(d.attempt_errors);
        input_tokens.push(d.input_tokens);
        output_tokens.push(d.output_tokens);
        cache_read_tokens.push(d.cache_read_tokens);
        cache_creation_tokens.push(d.cache_creation_tokens);
        total_costs.push(d.total_cost);
        actual_costs.push(d.actual_cost);
        duration_ms_sums.push(d.duration_ms_sum);
        ttft_ms_sums.push(d.ttft_ms_sum);
        ttft_counts.push(d.ttft_count);
        updated_ats.push(d.updated_at.clone());
    }

    let stmt = client
        .prepare_cached(PG_UNNEST_APPLY_DELTAS_SQL)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    client
        .execute(
            &stmt,
            &[
                &resolved_lids,
                &zeros,
                &zeros,
                &zeros,
                &none_dates,
                &first_used_ats,
                &last_used_ats,
                &requests,
                &success_requests,
                &error_requests,
                &s429,
                &s401,
                &s403,
                &s5xx,
                &s529,
                &attempt_errors,
                &input_tokens,
                &output_tokens,
                &cache_read_tokens,
                &cache_creation_tokens,
                &total_costs,
                &actual_costs,
                &duration_ms_sums,
                &ttft_ms_sums,
                &ttft_counts,
                &updated_ats,
            ],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;

    Ok(())
}

// ============================================================================
// 2. `evidence_files` gzip 0600 writer + SHA-256 + refusal hold + auth_event pin
// ============================================================================

/// True when a request failed due to a genuine upstream model refusal (excluding gateway-local
/// policy blocks and cached refusal-guard replays; `isUpstreamRefusal` parity).
pub fn is_upstream_refusal_evidence(
    _status: Option<i32>,
    error_code: Option<&str>,
    error_class: Option<&str>,
    error_details_json: Option<&str>,
) -> bool {
    let code = error_code.map(str::trim).unwrap_or("");
    if matches!(
        code,
        "policy_blocked"
            | "risk_tool_blocked"
            | "system_prompt_rewrite_blocked"
            | "distill_blocked"
    ) {
        return false;
    }
    let class = error_class.map(str::trim).unwrap_or("");
    if class != "refusal" && code != "refusal_guard" {
        return false;
    }
    if let Some(raw_details) = error_details_json.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(val) = serde_json::from_str::<Value>(raw_details) {
            if let Some(blocked_by) = val.get("blocked_by").and_then(Value::as_str) {
                if matches!(blocked_by, "exact" | "similar" | "device" | "session") {
                    return false;
                }
            }
        }
    }
    true
}

/// True when an upstream 401/403 indicates an account-level revocation, suspension, or ban
/// (`isAccountAuthEvent` parity in `evidence-store.mjs:124-132`).
pub fn is_account_auth_event_evidence(
    account_id: Option<&str>,
    status: Option<i32>,
    error_code: Option<&str>,
    upstream_type: Option<&str>,
    error_message: Option<&str>,
) -> bool {
    if clean_opt_str(account_id).is_none() {
        return false;
    }
    let st = status.unwrap_or(0);
    if st != 401 && st != 403 {
        return false;
    }
    let combined = format!(
        "{} {} {}",
        error_code.unwrap_or(""),
        upstream_type.unwrap_or(""),
        error_message.unwrap_or("")
    )
    .to_ascii_lowercase();

    combined.contains("token has been revoked")
        || combined.contains("token_revoked")
        || combined.contains("invalidated oauth token")
        || combined.contains("oauth_revoked")
        || combined.contains("account disabled")
        || combined.contains("account has been disabled")
        || combined.contains("account suspended")
        || combined.contains("account has been suspended")
        || combined.contains("account banned")
        || combined.contains("account has been banned")
        || combined.contains("organization disabled")
        || combined.contains("organization has been disabled")
}

impl GatewayObservabilityStore {
    async fn flush_evidence_batch(
        &self,
        captures: VecDeque<EvidenceCaptureInput>,
        mut staged_snapshots: HashMap<String, EvidenceCaptureInput>,
    ) -> usize {
        let mut written = 0usize;

        for input in captures {
            match input.kind.as_str() {
                EVIDENCE_KIND_REFUSAL => {
                    if let Some(sess) = clean_opt_str(input.session_key.as_deref()) {
                        if let Some(snap) = staged_snapshots.remove(&sess) {
                            if self.write_rolling_snapshot(snap).await.is_some() {
                                written += 1;
                            }
                        }
                        let _ = hold_session_snapshots_in_db(&self.db, &sess).await;
                    }
                    if !input.inbound_body_json.is_null()
                        && self.write_single_evidence(input).await.is_some()
                    {
                        written += 1;
                    }
                }
                EVIDENCE_KIND_AUTH_EVENT => {
                    let acc_id = clean_opt_str(input.account_id.as_deref());
                    let vm_id = clean_opt_str(input.vm_id.as_deref());
                    let reason = format!(
                        "auth_event:{}",
                        input
                            .error_code
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| input.status.unwrap_or(0).to_string())
                    );
                    let event_ms =
                        parse_iso_to_ms(&input.created_at).unwrap_or_else(current_time_ms);

                    // Flush matching staged snapshots first so they are covered by the pin window.
                    let matching_keys: Vec<String> = staged_snapshots
                        .iter()
                        .filter(|(_, snap)| {
                            (acc_id.is_some()
                                && clean_opt_str(snap.account_id.as_deref()) == acc_id)
                                || (vm_id.is_some()
                                    && clean_opt_str(snap.vm_id.as_deref()) == vm_id)
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in matching_keys {
                        if let Some(snap) = staged_snapshots.remove(&k) {
                            if self.write_rolling_snapshot(snap).await.is_some() {
                                written += 1;
                            }
                        }
                    }

                    if !input.inbound_body_json.is_null()
                        && self.write_single_evidence(input).await.is_some()
                    {
                        written += 1;
                    }
                    let _ = self
                        .pin_for_account_event(
                            acc_id.as_deref(),
                            vm_id.as_deref(),
                            &reason,
                            event_ms,
                        )
                        .await;
                }
                EVIDENCE_KIND_SESSION_SNAPSHOT => {
                    if !input.inbound_body_json.is_null()
                        && self.write_rolling_snapshot(input).await.is_some()
                    {
                        written += 1;
                    }
                }
                _ => {
                    if !input.inbound_body_json.is_null()
                        && self.write_single_evidence(input).await.is_some()
                    {
                        written += 1;
                    }
                }
            }
        }

        // Flush remaining coalesced session snapshots in deterministic session order.
        let mut ordered_snaps: Vec<(String, EvidenceCaptureInput)> =
            staged_snapshots.into_iter().collect();
        ordered_snaps.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, snap) in ordered_snaps {
            if !snap.inbound_body_json.is_null()
                && self.write_rolling_snapshot(snap).await.is_some()
            {
                written += 1;
            }
        }

        if written > 0 {
            if let Some(ref cache) = self.cache {
                cache
                    .publish_invalidation(&["entity:evidence_files:".to_string()], Some(&self.db))
                    .await;
            }
        }
        written
    }

    async fn write_rolling_snapshot(&self, input: EvidenceCaptureInput) -> Option<String> {
        let now_iso_str = if input.created_at.trim().is_empty() {
            now_iso()
        } else {
            input.created_at.trim().to_string()
        };
        let sess = clean_opt_str(input.session_key.as_deref());
        let previous = match sess.as_deref() {
            Some(s) => find_replaceable_snapshot_in_db(&self.db, s, &now_iso_str)
                .await
                .ok()
                .flatten(),
            None => None,
        };

        let written_id = self.write_single_evidence(input).await?;
        if let Some(prev) = previous {
            if delete_replaceable_snapshot_in_db(&self.db, &prev.evidence_id, &now_iso_str)
                .await
                .unwrap_or(0)
                > 0
            {
                let old_abs = resolve_evidence_abs_path(&self.evidence_root, &prev.path);
                let _ = tokio::fs::remove_file(old_abs).await;
            }
        }
        Some(written_id)
    }

    async fn write_single_evidence(&self, input: EvidenceCaptureInput) -> Option<String> {
        let captured_at = if input.created_at.trim().is_empty() {
            now_iso()
        } else {
            input.created_at.trim().to_string()
        };
        let day = if captured_at.len() >= 10 {
            &captured_at[..10]
        } else {
            "1970-01-01"
        };
        let evidence_id = format!("ev_{}", Uuid::new_v4());
        let rel_path = format!("{day}/{evidence_id}.json.gz");
        let abs_path = self
            .evidence_root
            .join(day)
            .join(format!("{evidence_id}.json.gz"));

        let (body_raw, trim_val) =
            serialize_evidence_body(&input.inbound_body_json, self.max_body_bytes);
        let summary_redacted = redact_json_value(&input.summary_json, false);
        let summary_raw =
            serde_json::to_string(&summary_redacted).unwrap_or_else(|_| "{}".to_string());

        let record = format!(
            r#"{{"schema":1,"evidence_id":{},"kind":{},"captured_at":{},"body_source":"inbound","trim":{},"summary":{},"body":{}}}"#,
            serde_json::to_string(&evidence_id).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(&input.kind).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(&captured_at).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(&trim_val).unwrap_or_else(|_| "null".to_string()),
            summary_raw,
            body_raw
        );
        let raw_bytes = record.len() as i64;
        let sha256 = sha256_hex(record.as_bytes());

        let gz_bytes = match gzip_compress_bytes(record.as_bytes()) {
            Ok(b) => b,
            Err(_) => {
                self.counters
                    .evidence_failed
                    .fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };

        if let Err(err) = write_file_mode_0600(&abs_path, &gz_bytes).await {
            tracing::warn!(error = %err, path = %abs_path.display(), "evidence file write failed");
            self.counters
                .evidence_failed
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        let req_id = if input.request_id.trim().is_empty() {
            evidence_id.clone()
        } else {
            input.request_id.trim().to_string()
        };
        let row = EvidenceFileRow {
            evidence_id: evidence_id.clone(),
            kind: input.kind,
            request_id: req_id,
            account_id: clean_opt_str(input.account_id.as_deref()),
            vm_id: clean_opt_str(input.vm_id.as_deref()),
            session_key: clean_opt_str(input.session_key.as_deref()),
            status: input.status.filter(|&s| s > 0),
            error_code: clean_opt_str(input.error_code.as_deref()),
            error_class: clean_opt_str(input.error_class.as_deref()),
            path: rel_path,
            sha256,
            bytes: gz_bytes.len() as i64,
            raw_bytes,
            hold: false,
            created_at: captured_at,
            pinned_until: None,
            pinned_at: None,
            pin_reason: None,
            unpinned_at: None,
            unpinned_by: None,
        };

        if let Err(err) = insert_evidence_row_in_db(&self.db, &row).await {
            // Contract invariant (`evidence-store.mjs:402-405`): remove `.json.gz` if DB insert fails!
            let _ = tokio::fs::remove_file(&abs_path).await;
            tracing::warn!(error = %err, evidence_id = %evidence_id, "evidence db insert failed; removed orphan gz");
            self.counters
                .evidence_failed
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.counters
            .evidence_written
            .fetch_add(1, Ordering::Relaxed);
        Some(evidence_id)
    }
}

fn gzip_compress_bytes(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw)?;
    encoder.finish()
}

async fn write_file_mode_0600(abs_path: &Path, data: &[u8]) -> std::io::Result<()> {
    let target = abs_path.to_path_buf();
    let payload = data.to_vec();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&target)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(&payload)?;
        file.flush()
    })
    .await
    .map_err(std::io::Error::other)?
}

fn resolve_evidence_abs_path(root: &Path, stored_rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in stored_rel
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "..")
    {
        out.push(seg);
    }
    out
}

fn redact_secret_tokens_in_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &s[i..];
        if rest.starts_with("sk-ant-") || rest.starts_with("sk-") {
            let prefix_len = if rest.starts_with("sk-ant-") { 7 } else { 3 };
            let min_tail = if prefix_len == 7 { 8 } else { 12 };
            let tail_len = rest[prefix_len..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if tail_len >= min_tail {
                out.push_str("[redacted]");
                i += prefix_len + tail_len;
                continue;
            }
        }
        if rest.len() >= 15
            && rest[..7].eq_ignore_ascii_case("bearer ")
            && rest.as_bytes()[7..]
                .iter()
                .take(8)
                .all(|b| !b.is_ascii_whitespace())
        {
            let tok_len = rest[7..]
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(*b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
                })
                .count();
            if tok_len >= 8 {
                out.push_str("Bearer [redacted]");
                i += 7 + tok_len;
                continue;
            }
        }
        if rest.starts_with("eyJ") {
            let jwt_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'.')
                .count();
            let candidate = &rest[..jwt_len];
            let mut segs = candidate.split('.');
            if let (Some(h), Some(p)) = (segs.next(), segs.next()) {
                if h.len() >= 10 && p.len() >= 10 {
                    out.push_str("[redacted_jwt]");
                    i += jwt_len;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_json_value(val: &Value, strip_images: bool) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secret_tokens_in_str(s)),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| redact_json_value(item, strip_images))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            let is_base64_source = strip_images
                && map
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.eq_ignore_ascii_case("base64"));
            let has_mime = strip_images
                && (map.contains_key("mimeType")
                    || map.contains_key("mime_type")
                    || map.contains_key("media_type"));

            for (k, v) in map {
                let k_lower = k.to_ascii_lowercase();
                if matches!(
                    k_lower.as_str(),
                    "access_token"
                        | "refresh_token"
                        | "id_token"
                        | "api_key"
                        | "authorization"
                        | "x-api-key"
                        | "x-goog-api-key"
                ) && v.is_string()
                {
                    out.insert(k.clone(), Value::String("[redacted]".to_string()));
                    continue;
                }
                if strip_images && k == "data" && (is_base64_source || has_mime) {
                    if let Some(s) = v.as_str() {
                        if s.len() > 128 {
                            out.insert(
                                k.clone(),
                                Value::String(format!("[base64 omitted, {} chars]", s.len())),
                            );
                            continue;
                        }
                    }
                }
                out.insert(k.clone(), redact_json_value(v, strip_images));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn serialize_evidence_body(body: &Value, max_chars: usize) -> (String, Value) {
    let redacted = redact_json_value(body, true);
    let raw = serde_json::to_string(&redacted).unwrap_or_else(|_| "null".to_string());
    if raw.len() <= max_chars {
        return (raw, Value::Null);
    }

    if let Some(obj) = redacted.as_object() {
        if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
            if messages.len() >= 2 {
                let sizes: Vec<usize> = messages
                    .iter()
                    .map(|m| serde_json::to_string(m).map(|s| s.len() + 1).unwrap_or(2))
                    .collect();
                let mut estimate = raw.len();
                let mut dropped = 0usize;
                while dropped + 1 < messages.len() && estimate > max_chars {
                    estimate = estimate.saturating_sub(sizes[dropped]);
                    dropped += 1;
                }
                let mut trimmed_obj = obj.clone();
                trimmed_obj.insert(
                    "messages".to_string(),
                    Value::Array(messages[dropped..].to_vec()),
                );
                let candidate = serde_json::to_string(&Value::Object(trimmed_obj))
                    .unwrap_or_else(|_| "{}".to_string());
                let final_raw = if candidate.len() <= max_chars {
                    candidate
                } else {
                    tail_truncate_json(&candidate, max_chars)
                };
                return (
                    final_raw,
                    json!({
                        "mode": "drop_oldest_messages",
                        "dropped_messages": dropped,
                        "original_chars": raw.len()
                    }),
                );
            }
        }
    }

    (
        tail_truncate_json(&raw, max_chars),
        json!({ "mode": "tail", "original_chars": raw.len() }),
    )
}

fn tail_truncate_json(raw: &str, max_chars: usize) -> String {
    let start = if raw.len() > max_chars {
        let mut idx = raw.len() - max_chars;
        while idx < raw.len() && !raw.is_char_boundary(idx) {
            idx += 1;
        }
        idx
    } else {
        0
    };
    json!({
        "_truncated": true,
        "_chars": raw.len(),
        "tail": &raw[start..]
    })
    .to_string()
}

async fn insert_evidence_row_in_db(
    db: &StoreDatabase,
    row: &EvidenceFileRow,
) -> Result<(), StoreError> {
    let hold_int: i32 = i32::from(row.hold);
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            let r = row.clone();
            sqlite
                .write(move |conn| {
                    conn.execute(
                        "INSERT INTO evidence_files (
                            evidence_id, kind, request_id, account_id, vm_id, session_key,
                            status, error_code, error_class, path, sha256, bytes, raw_bytes,
                            hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6,
                            ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                            ?14, ?15, ?16, ?17, ?18, ?19, ?20
                         )
                         ON CONFLICT(evidence_id) DO NOTHING",
                        rusqlite::params![
                            &r.evidence_id,
                            &r.kind,
                            &r.request_id,
                            &r.account_id,
                            &r.vm_id,
                            &r.session_key,
                            &r.status,
                            &r.error_code,
                            &r.error_class,
                            &r.path,
                            &r.sha256,
                            r.bytes,
                            r.raw_bytes,
                            hold_int,
                            &r.created_at,
                            &r.pinned_until,
                            &r.pinned_at,
                            &r.pin_reason,
                            &r.unpinned_at,
                            &r.unpinned_by,
                        ],
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                    Ok(())
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO evidence_files (
                        evidence_id, kind, request_id, account_id, vm_id, session_key,
                        status, error_code, error_class, path, sha256, bytes, raw_bytes,
                        hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                     ) VALUES (
                        $1, $2, $3, $4, $5, $6,
                        $7, $8, $9, $10, $11, $12, $13,
                        $14, $15, $16, $17, $18, $19, $20
                     )
                     ON CONFLICT(evidence_id) DO NOTHING",
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            client
                .execute(
                    &stmt,
                    &[
                        &row.evidence_id,
                        &row.kind,
                        &row.request_id,
                        &row.account_id,
                        &row.vm_id,
                        &row.session_key,
                        &row.status,
                        &row.error_code,
                        &row.error_class,
                        &row.path,
                        &row.sha256,
                        &row.bytes,
                        &row.raw_bytes,
                        &hold_int,
                        &row.created_at,
                        &row.pinned_until,
                        &row.pinned_at,
                        &row.pin_reason,
                        &row.unpinned_at,
                        &row.unpinned_by,
                    ],
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        }
    }
}

async fn get_evidence_row_in_db(
    db: &StoreDatabase,
    evidence_id: &str,
) -> Result<Option<EvidenceFileRow>, StoreError> {
    let eid = evidence_id.to_string();
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .read(move |conn| {
                    let mut stmt = match conn.prepare(
                        "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                                status, error_code, error_class, path, sha256, bytes, raw_bytes,
                                hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                         FROM evidence_files WHERE evidence_id = ?1",
                    ) {
                        Ok(s) => s,
                        Err(e) if is_missing_table_msg(&e.to_string()) => return Ok(None),
                        Err(e) => return Err(StoreError::Database(e.to_string())),
                    };
                    match stmt.query_row(rusqlite::params![&eid], decode_evidence_row_sqlite) {
                        Ok(r) => Ok(Some(r)),
                        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                        Err(e) => Err(StoreError::Database(e.to_string())),
                    }
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            match client
                .query_opt(
                    "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                            status, error_code, error_class, path, sha256, bytes, raw_bytes,
                            hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                     FROM evidence_files WHERE evidence_id = $1",
                    &[&eid],
                )
                .await
            {
                Ok(Some(row)) => Ok(Some(decode_evidence_row_pg(&row))),
                Ok(None) => Ok(None),
                Err(e)
                    if e.code().map(|c| c.code()) == Some("42P01")
                        || is_missing_table_msg(&e.to_string()) =>
                {
                    Ok(None)
                }
                Err(e) => Err(StoreError::Database(e.to_string())),
            }
        }
    }
}

fn decode_evidence_row_sqlite(row: &rusqlite::Row<'_>) -> rusqlite::Result<EvidenceFileRow> {
    let hold_raw: i64 = row.get(13)?;
    Ok(EvidenceFileRow {
        evidence_id: row.get(0)?,
        kind: row.get(1)?,
        request_id: row.get(2)?,
        account_id: row.get(3)?,
        vm_id: row.get(4)?,
        session_key: row.get(5)?,
        status: row.get(6)?,
        error_code: row.get(7)?,
        error_class: row.get(8)?,
        path: row.get(9)?,
        sha256: row.get(10)?,
        bytes: row.get(11)?,
        raw_bytes: row.get(12)?,
        hold: hold_raw != 0,
        created_at: row.get(14)?,
        pinned_until: row.get(15)?,
        pinned_at: row.get(16)?,
        pin_reason: row.get(17)?,
        unpinned_at: row.get(18)?,
        unpinned_by: row.get(19)?,
    })
}

fn decode_evidence_row_pg(row: &tokio_postgres::Row) -> EvidenceFileRow {
    let hold_raw: i32 = row.get(13);
    EvidenceFileRow {
        evidence_id: row.get(0),
        kind: row.get(1),
        request_id: row.get(2),
        account_id: row.get(3),
        vm_id: row.get(4),
        session_key: row.get(5),
        status: row.get(6),
        error_code: row.get(7),
        error_class: row.get(8),
        path: row.get(9),
        sha256: row.get(10),
        bytes: row.get(11),
        raw_bytes: row.get(12),
        hold: hold_raw != 0,
        created_at: row.get(14),
        pinned_until: row.get(15),
        pinned_at: row.get(16),
        pin_reason: row.get(17),
        unpinned_at: row.get(18),
        unpinned_by: row.get(19),
    }
}

async fn find_replaceable_snapshot_in_db(
    db: &StoreDatabase,
    session_key: &str,
    now_iso_str: &str,
) -> Result<Option<EvidenceFileRow>, StoreError> {
    let sess = session_key.to_string();
    let now_s = now_iso_str.to_string();
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .read(move |conn| {
                    let mut stmt = match conn.prepare(
                        "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                                status, error_code, error_class, path, sha256, bytes, raw_bytes,
                                hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                         FROM evidence_files
                         WHERE session_key = ?1 AND kind = ?2 AND hold = 0
                           AND (pinned_until IS NULL OR pinned_until <= ?3)
                         ORDER BY created_at DESC LIMIT 1",
                    ) {
                        Ok(s) => s,
                        Err(e) if is_missing_table_msg(&e.to_string()) => return Ok(None),
                        Err(e) => return Err(StoreError::Database(e.to_string())),
                    };
                    match stmt.query_row(
                        rusqlite::params![&sess, EVIDENCE_KIND_SESSION_SNAPSHOT, &now_s],
                        decode_evidence_row_sqlite,
                    ) {
                        Ok(r) => Ok(Some(r)),
                        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                        Err(e) => Err(StoreError::Database(e.to_string())),
                    }
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            match client
                .query_opt(
                    "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                            status, error_code, error_class, path, sha256, bytes, raw_bytes,
                            hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                     FROM evidence_files
                     WHERE session_key = $1 AND kind = $2 AND hold = 0
                       AND (pinned_until IS NULL OR pinned_until <= $3)
                     ORDER BY created_at DESC LIMIT 1",
                    &[&sess, &EVIDENCE_KIND_SESSION_SNAPSHOT, &now_s],
                )
                .await
            {
                Ok(Some(r)) => Ok(Some(decode_evidence_row_pg(&r))),
                Ok(None) => Ok(None),
                Err(e)
                    if e.code().map(|c| c.code()) == Some("42P01")
                        || is_missing_table_msg(&e.to_string()) =>
                {
                    Ok(None)
                }
                Err(e) => Err(StoreError::Database(e.to_string())),
            }
        }
    }
}

async fn delete_replaceable_snapshot_in_db(
    db: &StoreDatabase,
    evidence_id: &str,
    now_iso_str: &str,
) -> Result<usize, StoreError> {
    let eid = evidence_id.to_string();
    let now_s = now_iso_str.to_string();
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .write(move |conn| {
                    conn.execute(
                        "DELETE FROM evidence_files
                         WHERE evidence_id = ?1 AND hold = 0
                           AND (pinned_until IS NULL OR pinned_until <= ?2)",
                        rusqlite::params![&eid, &now_s],
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            let n = client
                .execute(
                    "DELETE FROM evidence_files
                     WHERE evidence_id = $1 AND hold = 0
                       AND (pinned_until IS NULL OR pinned_until <= $2)",
                    &[&eid, &now_s],
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(n as usize)
        }
    }
}

async fn hold_session_snapshots_in_db(
    db: &StoreDatabase,
    session_key: &str,
) -> Result<usize, StoreError> {
    let sess = session_key.to_string();
    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .write(move |conn| {
                    match conn.execute(
                        "UPDATE evidence_files SET hold = 1
                         WHERE session_key = ?1 AND kind = ?2 AND hold = 0",
                        rusqlite::params![&sess, EVIDENCE_KIND_SESSION_SNAPSHOT],
                    ) {
                        Ok(n) => Ok(n),
                        Err(e) if is_missing_table_msg(&e.to_string()) => Ok(0),
                        Err(e) => Err(StoreError::Database(e.to_string())),
                    }
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            match client
                .execute(
                    "UPDATE evidence_files SET hold = 1
                     WHERE session_key = $1 AND kind = $2 AND hold = 0",
                    &[&sess, &EVIDENCE_KIND_SESSION_SNAPSHOT],
                )
                .await
            {
                Ok(n) => Ok(n as usize),
                Err(e)
                    if e.code().map(|c| c.code()) == Some("42P01")
                        || is_missing_table_msg(&e.to_string()) =>
                {
                    Ok(0)
                }
                Err(e) => Err(StoreError::Database(e.to_string())),
            }
        }
    }
}

async fn pin_evidence_in_db(
    db: &StoreDatabase,
    account_id: Option<&str>,
    vm_id: Option<&str>,
    since_iso: &str,
    until_iso: &str,
    reason: &str,
    now_iso_str: &str,
) -> Result<usize, StoreError> {
    let acc = account_id.map(ToOwned::to_owned);
    let vm = vm_id.map(ToOwned::to_owned);
    let since_s = since_iso.to_string();
    let until_s = until_iso.to_string();
    let reason_s = reason.to_string();
    let now_s = now_iso_str.to_string();

    match db {
        StoreDatabase::Sqlite(sqlite) => {
            sqlite
                .write(move |conn| {
                    let res = match (&acc, &vm) {
                        (Some(a), Some(v)) => conn.execute(
                            "UPDATE evidence_files
                             SET pinned_until = ?1, pinned_at = ?2, pin_reason = ?3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE (account_id = ?4 OR vm_id = ?5)
                               AND created_at >= ?6
                               AND (pinned_until IS NULL OR pinned_until < ?1)",
                            rusqlite::params![&until_s, &now_s, &reason_s, a, v, &since_s],
                        ),
                        (Some(a), None) => conn.execute(
                            "UPDATE evidence_files
                             SET pinned_until = ?1, pinned_at = ?2, pin_reason = ?3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE account_id = ?4
                               AND created_at >= ?5
                               AND (pinned_until IS NULL OR pinned_until < ?1)",
                            rusqlite::params![&until_s, &now_s, &reason_s, a, &since_s],
                        ),
                        (None, Some(v)) => conn.execute(
                            "UPDATE evidence_files
                             SET pinned_until = ?1, pinned_at = ?2, pin_reason = ?3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE vm_id = ?4
                               AND created_at >= ?5
                               AND (pinned_until IS NULL OR pinned_until < ?1)",
                            rusqlite::params![&until_s, &now_s, &reason_s, v, &since_s],
                        ),
                        (None, None) => return Ok(0),
                    };
                    match res {
                        Ok(n) => Ok(n),
                        Err(e) if is_missing_table_msg(&e.to_string()) => Ok(0),
                        Err(e) => Err(StoreError::Database(e.to_string())),
                    }
                })
                .await
        }
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            let res = match (&acc, &vm) {
                (Some(a), Some(v)) => {
                    client
                        .execute(
                            "UPDATE evidence_files
                             SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE (account_id = $4 OR vm_id = $5)
                               AND created_at >= $6
                               AND (pinned_until IS NULL OR pinned_until < $1)",
                            &[&until_s, &now_s, &reason_s, a, v, &since_s],
                        )
                        .await
                }
                (Some(a), None) => {
                    client
                        .execute(
                            "UPDATE evidence_files
                             SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE account_id = $4
                               AND created_at >= $5
                               AND (pinned_until IS NULL OR pinned_until < $1)",
                            &[&until_s, &now_s, &reason_s, a, &since_s],
                        )
                        .await
                }
                (None, Some(v)) => {
                    client
                        .execute(
                            "UPDATE evidence_files
                             SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
                             WHERE vm_id = $4
                               AND created_at >= $5
                               AND (pinned_until IS NULL OR pinned_until < $1)",
                            &[&until_s, &now_s, &reason_s, v, &since_s],
                        )
                        .await
                }
                (None, None) => return Ok(0),
            };
            match res {
                Ok(n) => Ok(n as usize),
                Err(e)
                    if e.code().map(|c| c.code()) == Some("42P01")
                        || is_missing_table_msg(&e.to_string()) =>
                {
                    Ok(0)
                }
                Err(e) => Err(StoreError::Database(e.to_string())),
            }
        }
    }
}

// ============================================================================
// 3. Redis `live:recent` ZSET + `live:recent:req:{id}` PX 15000 + periodic trim
// ============================================================================

impl GatewayObservabilityStore {
    async fn flush_live_recent_batch(&self, recent_items: VecDeque<LiveRecentEntry>) -> usize {
        let Some(ref cache) = self.cache else {
            return 0;
        };
        let Some(mut conn) = cache.redis_connection() else {
            return 0;
        };

        // Coalesce duplicate request_ids in insertion order keeping the newest payload.
        let mut deduped: BTreeMap<String, LiveRecentEntry> = BTreeMap::new();
        let mut order: Vec<String> = Vec::with_capacity(recent_items.len());
        for item in recent_items {
            if !deduped.contains_key(&item.request_id) {
                order.push(item.request_id.clone());
            }
            deduped.insert(item.request_id.clone(), item);
        }
        if order.is_empty() {
            return 0;
        }

        let batch_len = order.len();
        let now_ms = current_time_ms();
        let trim_due = {
            let p = self.pending.lock();
            let projected_writes = p.recent_writes_since_trim + (batch_len as i64);
            p.last_recent_trim_ms == 0
                || now_ms.saturating_sub(p.last_recent_trim_ms) >= LIVE_RECENT_TRIM_INTERVAL_MS
                || projected_writes >= LIVE_RECENT_MAX_ENTRIES
        };

        let recent_zset_key = cache.redis_key(LIVE_RECENT_ZSET_KEY);
        let mut pipe = redis::pipe();
        for req_id in &order {
            if let Some(entry) = deduped.get(req_id) {
                let req_key = cache.redis_key(&format!("{LIVE_RECENT_REQ_PREFIX}{req_id}"));
                pipe.cmd("SET")
                    .arg(&req_key)
                    .arg(&entry.payload_json)
                    .arg("PX")
                    .arg(LIVE_RECENT_TTL_MS);
                pipe.cmd("ZADD")
                    .arg(&recent_zset_key)
                    .arg(entry.completed_at_ms)
                    .arg(req_id);
            }
        }
        if trim_due {
            let cutoff_score = (now_ms as i64).saturating_sub(LIVE_RECENT_TTL_MS as i64);
            pipe.cmd("ZREMRANGEBYSCORE")
                .arg(&recent_zset_key)
                .arg("-inf")
                .arg(cutoff_score);
            pipe.cmd("ZREMRANGEBYRANK")
                .arg(&recent_zset_key)
                .arg(0i64)
                .arg(-(LIVE_RECENT_MAX_ENTRIES + 1));
            pipe.cmd("PEXPIRE")
                .arg(&recent_zset_key)
                .arg(LIVE_RECENT_TTL_MS * 2);
        }

        let ok: Option<()> = cache
            .redis_op(async { pipe.query_async(&mut conn).await })
            .await;
        if ok.is_some() {
            let mut p = self.pending.lock();
            if trim_due {
                p.last_recent_trim_ms = now_ms;
                p.recent_writes_since_trim = 0;
                self.counters
                    .live_recent_trims
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                p.recent_writes_since_trim += batch_len as i64;
            }
            self.counters
                .live_recent_flushed
                .fetch_add(batch_len as u64, Ordering::Relaxed);
            batch_len
        } else {
            0
        }
    }
}

fn clean_opt_str(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn insert_opt<T: Serialize>(map: &mut Map<String, Value>, key: &str, val: Option<T>) {
    if let Some(v) = val {
        if let Ok(jv) = serde_json::to_value(v) {
            map.insert(key.to_string(), jv);
        }
    }
}

/// Project a `UsageLogRow` into a `LiveRecentEntry` whitelisted to match
/// `src/lib/cache/live-log-cache.mjs:RECENT_ENTRY_WHITELIST` (truncating `jev_state` to 4096 chars
/// and omitting `advisor_usage` / `image_usage` blobs).
pub fn format_live_recent_from_usage_log(
    row: &UsageLogRow,
    completed_at_ms: u64,
) -> LiveRecentEntry {
    let req_id = if row.request_id.trim().is_empty() {
        row.id.clone()
    } else {
        row.request_id.clone()
    };
    let row_id = if row.id.trim().is_empty() {
        req_id.clone()
    } else {
        row.id.clone()
    };
    let completed_ms = if completed_at_ms > 0 {
        completed_at_ms
    } else {
        current_time_ms()
    };
    let created_iso = if row.created_at.trim().is_empty() {
        ms_to_iso(completed_ms)
    } else {
        row.created_at.clone()
    };

    let mut m = Map::with_capacity(64);
    m.insert("request_id".to_string(), Value::String(req_id.clone()));
    m.insert("in_flight".to_string(), Value::Bool(false));
    m.insert("id".to_string(), Value::String(row_id));
    m.insert("created_at".to_string(), Value::String(created_iso));
    m.insert("completed_at".to_string(), json!(completed_ms));

    insert_opt(&mut m, "log_mode", row.log_mode.as_deref());
    insert_opt(&mut m, "user_id", row.user_id.as_deref());
    insert_opt(&mut m, "vm_owner_user_id", row.vm_owner_user_id.as_deref());
    insert_opt(&mut m, "api_key_id", row.api_key_id.as_deref());
    insert_opt(&mut m, "api_key_kind", row.api_key_kind.as_deref());
    insert_opt(
        &mut m,
        "api_key_presented",
        row.api_key_presented.as_deref(),
    );
    insert_opt(&mut m, "group_id", row.group_id);
    insert_opt(&mut m, "session_id", row.session_id.as_deref());
    insert_opt(
        &mut m,
        "outbound_session_id",
        row.outbound_session_id.as_deref(),
    );
    if let Some(sk) = row
        .session_id
        .as_deref()
        .or(row.outbound_session_id.as_deref())
        .or(row.scheduler_session_id.as_deref())
    {
        m.insert("session_key".to_string(), Value::String(sk.to_string()));
    }
    insert_opt(
        &mut m,
        "inbound_device_id",
        row.inbound_device_id.as_deref(),
    );
    insert_opt(&mut m, "vm_id", row.vm_id.as_deref());
    insert_opt(&mut m, "account_id", row.account_id.as_deref());
    insert_opt(&mut m, "final_account_id", row.final_account_id.as_deref());
    insert_opt(&mut m, "usage_account_id", row.usage_account_id.as_deref());
    insert_opt(&mut m, "workspace", row.workspace.as_deref());
    insert_opt(&mut m, "via", row.via.as_deref());
    insert_opt(&mut m, "final_state", row.final_state.as_deref());
    insert_opt(&mut m, "attempt_count", row.attempt_count);
    insert_opt(&mut m, "method", row.method.as_deref());
    insert_opt(&mut m, "path", row.path.as_deref());
    insert_opt(&mut m, "protocol", row.protocol.as_deref());
    insert_opt(&mut m, "model", row.model.as_deref());
    insert_opt(&mut m, "requested_model", row.requested_model.as_deref());
    insert_opt(&mut m, "upstream_model", row.upstream_model.as_deref());
    insert_opt(&mut m, "model_mismatch", row.model_mismatch);
    insert_opt(&mut m, "stream", row.stream);
    insert_opt(&mut m, "has_tools", row.has_tools);
    insert_opt(&mut m, "service_tier", row.service_tier.as_deref());
    insert_opt(
        &mut m,
        "upstream_service_tier",
        row.upstream_service_tier.as_deref(),
    );
    insert_opt(&mut m, "speed", row.speed.as_deref());
    insert_opt(&mut m, "long_context", row.long_context);
    insert_opt(&mut m, "reasoning_effort", row.reasoning_effort.as_deref());
    insert_opt(&mut m, "status", row.status);
    insert_opt(&mut m, "upstream_status", row.upstream_status);
    insert_opt(
        &mut m,
        "upstream_400_message",
        row.upstream_400_message.as_deref(),
    );
    insert_opt(&mut m, "duration_ms", row.duration_ms);
    insert_opt(&mut m, "first_token_ms", row.first_token_ms);
    insert_opt(&mut m, "ttft_ms", row.first_token_ms);
    insert_opt(&mut m, "first_byte_ms", row.first_byte_ms);
    insert_opt(&mut m, "generation_ms", row.generation_ms);
    insert_opt(&mut m, "stop_reason", row.stop_reason.as_deref());

    m.insert("input_tokens".to_string(), json!(row.input_tokens));
    m.insert("output_tokens".to_string(), json!(row.output_tokens));
    m.insert(
        "cache_read_tokens".to_string(),
        json!(row.cache_read_tokens),
    );
    insert_opt(&mut m, "cache_creation_tokens", row.cache_creation_tokens);
    m.insert(
        "cache_creation_5m_tokens".to_string(),
        json!(row.cache_creation_5m_tokens),
    );
    m.insert(
        "cache_creation_1h_tokens".to_string(),
        json!(row.cache_creation_1h_tokens),
    );
    m.insert(
        "web_search_requests".to_string(),
        json!(row.web_search_requests),
    );
    insert_opt(&mut m, "input_cost", row.input_cost);
    insert_opt(&mut m, "output_cost", row.output_cost);
    insert_opt(&mut m, "cache_read_cost", row.cache_read_cost);
    insert_opt(&mut m, "cache_creation_cost", row.cache_creation_cost);
    insert_opt(&mut m, "web_search_cost", row.web_search_cost);
    insert_opt(&mut m, "total_cost", row.total_cost);
    insert_opt(&mut m, "actual_cost", row.actual_cost);
    insert_opt(&mut m, "rate_multiplier", row.rate_multiplier);
    insert_opt(&mut m, "pricing_model", row.pricing_model.as_deref());
    insert_opt(&mut m, "price_source", row.price_source.as_deref());
    insert_opt(&mut m, "price_version", row.price_version.as_deref());
    insert_opt(&mut m, "image_model", row.image_model.as_deref());
    m.insert(
        "image_input_tokens".to_string(),
        json!(row.image_input_tokens),
    );
    m.insert(
        "image_output_tokens".to_string(),
        json!(row.image_output_tokens),
    );
    insert_opt(&mut m, "image_cost", row.image_cost);
    insert_opt(&mut m, "advisor_cost", row.advisor_cost);
    insert_opt(&mut m, "error_code", row.error_code.as_deref());
    insert_opt(&mut m, "error_message", row.error_message.as_deref());
    insert_opt(&mut m, "upstream_type", row.upstream_type.as_deref());
    insert_opt(&mut m, "error_details", row.error_details.as_deref());
    insert_opt(&mut m, "intercept", row.intercept.as_deref());
    insert_opt(&mut m, "user_agent", row.user_agent.as_deref());
    insert_opt(&mut m, "ip_address", row.ip_address.as_deref());
    insert_opt(&mut m, "ip", row.ip_address.as_deref());
    insert_opt(&mut m, "client_ip", row.ip_address.as_deref());

    if let Some(jev) = row.jev_state.as_deref().filter(|s| !s.is_empty()) {
        let char_count = jev.chars().count();
        let bounded = if char_count > MAX_RECENT_JEV_STATE_CHARS {
            let prefix: String = jev.chars().take(MAX_RECENT_JEV_STATE_CHARS).collect();
            format!("{prefix}…[truncated]")
        } else {
            jev.to_string()
        };
        m.insert("jev_state".to_string(), Value::String(bounded));
    }

    LiveRecentEntry {
        request_id: req_id,
        completed_at_ms: completed_ms,
        payload_json: Value::Object(m).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DbBackend, StoreConfig};

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kin_obs_{tag}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn setup_sqlite_obs_store(tag: &str) -> (PathBuf, Arc<GatewayObservabilityStore>) {
        let dir = temp_test_dir(tag);
        let cfg = StoreConfig {
            data_dir: dir.clone(),
            db_driver: DbBackend::Sqlite,
            ..StoreConfig::default()
        };
        let db = StoreDatabase::open(&cfg).unwrap();
        if let StoreDatabase::Sqlite(ref sq) = db {
            sq.write(|conn| {
                conn.execute_batch(
                    "CREATE TABLE credential_lifecycles (
                        lifecycle_id TEXT PRIMARY KEY,
                        credential_key TEXT NOT NULL,
                        provider TEXT NOT NULL,
                        auth_method TEXT NOT NULL DEFAULT 'oauth',
                        slot_id TEXT NOT NULL,
                        slot_code TEXT,
                        external_account_id TEXT,
                        email TEXT,
                        status TEXT NOT NULL DEFAULT 'active',
                        loaded_at TEXT NOT NULL,
                        first_used_at TEXT,
                        last_used_at TEXT,
                        ended_at TEXT,
                        end_reason TEXT,
                        active_since TEXT,
                        active_ms INTEGER NOT NULL DEFAULT 0,
                        last_state TEXT,
                        refresh_count INTEGER NOT NULL DEFAULT 0,
                        refresh_fail_count INTEGER NOT NULL DEFAULT 0,
                        last_refreshed_at TEXT,
                        requests INTEGER NOT NULL DEFAULT 0,
                        success_requests INTEGER NOT NULL DEFAULT 0,
                        error_requests INTEGER NOT NULL DEFAULT 0,
                        status_429_count INTEGER NOT NULL DEFAULT 0,
                        status_401_count INTEGER NOT NULL DEFAULT 0,
                        status_403_count INTEGER NOT NULL DEFAULT 0,
                        status_5xx_count INTEGER NOT NULL DEFAULT 0,
                        status_529_count INTEGER NOT NULL DEFAULT 0,
                        attempt_errors INTEGER NOT NULL DEFAULT 0,
                        input_tokens INTEGER NOT NULL DEFAULT 0,
                        output_tokens INTEGER NOT NULL DEFAULT 0,
                        cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                        cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                        total_cost REAL NOT NULL DEFAULT 0,
                        actual_cost REAL NOT NULL DEFAULT 0,
                        duration_ms_sum INTEGER NOT NULL DEFAULT 0,
                        ttft_ms_sum INTEGER NOT NULL DEFAULT 0,
                        ttft_count INTEGER NOT NULL DEFAULT 0,
                        created_at TEXT NOT NULL,
                        updated_at TEXT NOT NULL,
                        owner_user_id TEXT,
                        load_source TEXT,
                        end_detail TEXT,
                        actor TEXT
                    );
                    CREATE TABLE evidence_files (
                        evidence_id TEXT PRIMARY KEY,
                        kind TEXT NOT NULL,
                        request_id TEXT NOT NULL,
                        account_id TEXT,
                        vm_id TEXT,
                        session_key TEXT,
                        status INTEGER,
                        error_code TEXT,
                        error_class TEXT,
                        path TEXT NOT NULL,
                        sha256 TEXT NOT NULL,
                        bytes INTEGER NOT NULL DEFAULT 0,
                        raw_bytes INTEGER NOT NULL DEFAULT 0,
                        hold INTEGER NOT NULL DEFAULT 0,
                        created_at TEXT NOT NULL,
                        pinned_until TEXT,
                        pinned_at TEXT,
                        pin_reason TEXT,
                        unpinned_at TEXT,
                        unpinned_by TEXT
                    );",
                )
                .map_err(|e| StoreError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }
        let store = GatewayObservabilityStore::new(db, None, dir.clone());
        (dir, store)
    }

    #[tokio::test]
    async fn credential_lifecycles_accumulates_25_columns_and_canonicalizes_gemini_slots() {
        let (dir, store) = setup_sqlite_obs_store("lc").await;

        // Pre-seed an active Claude slot row + let Gemini slot auto-open on traffic!
        if let StoreDatabase::Sqlite(ref sq) = *store.db() {
            sq.write(|conn| {
                conn.execute(
                    "INSERT INTO credential_lifecycles (
                        lifecycle_id, credential_key, provider, slot_id, status,
                        loaded_at, created_at, updated_at, requests
                     ) VALUES ('lc-vm-01', 'claude:acc-1', 'anthropic', 'vm-01', 'active',
                               '2026-12-07T00:00:00.000Z', '2026-12-07T00:00:00.000Z', '2026-12-07T00:00:00.000Z', 10)",
                    [],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        // 1) Failed intermediate 529 attempt + successful final 200 request on `vm-01`
        store.record_lifecycle_delta(
            CredentialLifecycleDelta::attempt_error(
                "vm-01",
                "anthropic",
                529,
                Some("2026-12-07T01:00:00.000Z".to_string()),
            )
            .unwrap(),
        );
        store.record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "vm-01".to_string(),
            provider: "anthropic".to_string(),
            http_status: 200,
            upstream_status: Some(200),
            is_success: true,
            is_attempt_error: false,
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 800,
            cache_creation_tokens: 400,
            total_cost: 0.045,
            actual_cost: 0.036,
            duration_ms: 950,
            first_token_ms: Some(210),
            timestamp_iso: "2026-12-07T01:00:02.000Z".to_string(),
            ..Default::default()
        });

        // 2) Gemini raw slot `g-raw-9` -> canonicalized to `gemini:g-raw-9` + auto-opened + 429 counted
        store.record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "g-raw-9".to_string(),
            provider: "gemini".to_string(),
            account_id: Some("sub-999".to_string()),
            http_status: 400,
            upstream_status: Some(429),
            is_success: false,
            is_attempt_error: false,
            duration_ms: 120,
            timestamp_iso: "2026-12-07T01:05:00.000Z".to_string(),
            ..Default::default()
        });

        let flushed = store.flush().await.unwrap();
        assert_eq!(flushed, 3);

        if let StoreDatabase::Sqlite(ref sq) = *store.db() {
            struct LcRow {
                reqs: i64,
                succ: i64,
                errs: i64,
                s5xx: i64,
                s529: i64,
                att_err: i64,
                in_tok: i64,
                ttft_sum: i64,
                ttft_cnt: i64,
                first_u: Option<String>,
                last_u: Option<String>,
            }
            let lc = sq
                .read(|conn| {
                    conn.query_row(
                        "SELECT requests, success_requests, error_requests, status_5xx_count, status_529_count,
                                attempt_errors, input_tokens, ttft_ms_sum, ttft_count, first_used_at, last_used_at
                         FROM credential_lifecycles WHERE lifecycle_id = 'lc-vm-01'",
                        [],
                        |r| {
                            Ok(LcRow {
                                reqs: r.get(0)?,
                                succ: r.get(1)?,
                                errs: r.get(2)?,
                                s5xx: r.get(3)?,
                                s529: r.get(4)?,
                                att_err: r.get(5)?,
                                in_tok: r.get(6)?,
                                ttft_sum: r.get(7)?,
                                ttft_cnt: r.get(8)?,
                                first_u: r.get(9)?,
                                last_u: r.get(10)?,
                            })
                        },
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))
                })
                .await
                .unwrap();

            assert_eq!(lc.reqs, 11); // 10 baseline + 1 completed request (attempt_error does not bump `requests`)
            assert_eq!(lc.succ, 1);
            assert_eq!(lc.errs, 0);
            assert_eq!(lc.s5xx, 1);
            assert_eq!(lc.s529, 1);
            assert_eq!(lc.att_err, 1);
            assert_eq!(lc.in_tok, 1200);
            assert_eq!(lc.ttft_sum, 210);
            assert_eq!(lc.ttft_cnt, 1);
            assert_eq!(lc.first_u.as_deref(), Some("2026-12-07T01:00:02.000Z"));
            assert_eq!(lc.last_u.as_deref(), Some("2026-12-07T01:00:02.000Z"));

            let (gem_slot, gem_ckey, gem_429, gem_err): (String, String, i64, i64) = sq
                .read(|conn| {
                    conn.query_row(
                        "SELECT slot_id, credential_key, status_429_count, error_requests
                         FROM credential_lifecycles WHERE slot_id = 'gemini:g-raw-9'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))
                })
                .await
                .unwrap();
            assert_eq!(gem_slot, "gemini:g-raw-9");
            assert_eq!(gem_ckey, "gemini:sub:sub-999");
            assert_eq!(gem_429, 1);
            assert_eq!(gem_err, 1);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn evidence_files_writes_0600_gzip_holds_pre_refusal_snapshot_auto_pins_auth_event_and_cleans_orphan_on_db_error()
     {
        let (dir, store) = setup_sqlite_obs_store("ev").await;

        // Classifier parity checks (`isUpstreamRefusal` & `isAccountAuthEvent`)
        assert!(!is_upstream_refusal_evidence(
            Some(400),
            Some("policy_blocked"),
            Some("refusal"),
            None
        ));
        assert!(!is_upstream_refusal_evidence(
            Some(400),
            Some("refusal_guard"),
            Some("refusal"),
            Some(r#"{"blocked_by":"similar"}"#)
        ));
        assert!(is_upstream_refusal_evidence(
            Some(400),
            Some("refusal_guard"),
            Some("refusal"),
            Some(r#"{"blocked_by":"upstream"}"#)
        ));
        assert!(is_account_auth_event_evidence(
            Some("acc-ban-1"),
            Some(401),
            Some("oauth_revoked"),
            None,
            Some("OAuth token has been revoked")
        ));

        // 1) Rolling `session_snapshot` #1 replaced by #2, then held (`hold = 1`) when `refusal` arrives,
        //    then pinned (`pinned_until` +60d) when `auth_event` arrives!
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_SESSION_SNAPSHOT.to_string(),
            request_id: "req-snap-1".to_string(),
            account_id: Some("acc-ban-1".to_string()),
            vm_id: Some("vm-01".to_string()),
            session_key: Some("sess-1".to_string()),
            status: Some(200),
            error_code: None,
            error_class: None,
            summary_json: json!({ "request_id": "req-snap-1", "authorization": "Bearer secret_token_12345" }),
            inbound_body_json: json!({ "messages": [{ "role": "user", "content": "turn 1" }] }),
            created_at: "2026-12-07T02:00:00.000Z".to_string(),
        });
        store.flush().await.unwrap();

        // Replaceable snapshot #2 replaces #1 on disk and in DB
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_SESSION_SNAPSHOT.to_string(),
            request_id: "req-snap-2".to_string(),
            account_id: Some("acc-ban-1".to_string()),
            vm_id: Some("vm-01".to_string()),
            session_key: Some("sess-1".to_string()),
            status: Some(200),
            error_code: None,
            error_class: None,
            summary_json: json!({ "request_id": "req-snap-2" }),
            inbound_body_json: json!({
                "messages": [{
                    "role": "user",
                    "content": [{
                        "type": "image",
                        "source": { "type": "base64", "media_type": "image/png", "data": "A".repeat(256) }
                    }]
                }]
            }),
            created_at: "2026-12-07T02:01:00.000Z".to_string(),
        });
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_REFUSAL.to_string(),
            request_id: "req-refusal-3".to_string(),
            account_id: Some("acc-ban-1".to_string()),
            vm_id: Some("vm-01".to_string()),
            session_key: Some("sess-1".to_string()),
            status: Some(400),
            error_code: Some("refusal_guard".to_string()),
            error_class: Some("refusal".to_string()),
            summary_json: json!({ "request_id": "req-refusal-3" }),
            inbound_body_json: json!({ "messages": [{ "role": "user", "content": "sk-ant-api03-secretkey99999" }] }),
            created_at: "2026-12-07T02:02:00.000Z".to_string(),
        });
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_AUTH_EVENT.to_string(),
            request_id: "req-auth-4".to_string(),
            account_id: Some("acc-ban-1".to_string()),
            vm_id: Some("vm-01".to_string()),
            session_key: Some("sess-1".to_string()),
            status: Some(401),
            error_code: Some("token_revoked".to_string()),
            error_class: Some("auth".to_string()),
            summary_json: json!({ "request_id": "req-auth-4" }),
            inbound_body_json: json!({ "messages": [{ "role": "user", "content": "check" }] }),
            created_at: "2026-12-07T02:03:00.000Z".to_string(),
        });
        store.flush().await.unwrap();

        let rows: Vec<EvidenceFileRow> = if let StoreDatabase::Sqlite(ref sq) = *store.db() {
            sq.read(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                                status, error_code, error_class, path, sha256, bytes, raw_bytes,
                                hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                         FROM evidence_files ORDER BY created_at ASC",
                    )
                    .unwrap();
                let list = stmt
                    .query_map([], decode_evidence_row_sqlite)
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                Ok(list)
            })
            .await
            .unwrap()
        } else {
            unreachable!()
        };

        // Snapshot #1 was replaced by #2; #2 was held by refusal #3; all 3 rows were pinned by auth_event #4!
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].request_id, "req-snap-2");
        assert!(rows[0].hold, "pre-refusal snapshot must have hold=1");
        assert_eq!(rows[1].kind, EVIDENCE_KIND_REFUSAL);
        assert_eq!(rows[2].kind, EVIDENCE_KIND_AUTH_EVENT);

        for r in &rows {
            assert_eq!(r.pin_reason.as_deref(), Some("auth_event:token_revoked"));
            assert!(r.pinned_until.as_deref().unwrap() > "2027-01-01");
            let (_, integrity_ok, record) = store
                .read_and_verify_evidence(&r.evidence_id)
                .await
                .unwrap()
                .unwrap();
            assert!(integrity_ok, "uncompressed SHA-256 must match stored hash");
            assert_eq!(record["schema"], 1);
            assert_eq!(record["body_source"], "inbound");
            let rec_str = record.to_string();
            assert!(!rec_str.contains("sk-ant-api03-secretkey99999"));
            assert!(!rec_str.contains(&"A".repeat(200)));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let abs = resolve_evidence_abs_path(store.evidence_root(), &r.path);
                let mode = std::fs::metadata(abs).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "evidence .json.gz must be mode 0600");
            }
        }

        // 2) Drop `evidence_files` table to force DB insert failure -> verify `.json.gz` is cleaned up!
        if let StoreDatabase::Sqlite(ref sq) = *store.db() {
            sq.write(|conn| {
                conn.execute_batch("DROP TABLE evidence_files")
                    .map_err(|e| StoreError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }
        let day_dir = store.evidence_root().join("2026-12-08");
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_REFUSAL.to_string(),
            request_id: "req-fail-db".to_string(),
            account_id: None,
            vm_id: Some("vm-01".to_string()),
            session_key: None,
            status: Some(400),
            error_code: Some("refusal_guard".to_string()),
            error_class: Some("refusal".to_string()),
            summary_json: json!({}),
            inbound_body_json: json!({ "messages": [] }),
            created_at: "2026-12-08T00:00:00.000Z".to_string(),
        });
        store.flush().await.unwrap();
        let leftover = std::fs::read_dir(&day_dir)
            .map(|it| it.count())
            .unwrap_or(0);
        assert_eq!(leftover, 0, "failed DB insert must remove orphan .json.gz");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn live_recent_formatter_enforces_whitelist_omits_heavy_blobs_and_truncates_jev_state() {
        let mut row = UsageLogRow {
            id: "u-1".to_string(),
            request_id: "req-live-1".to_string(),
            created_at: "2026-12-07T03:00:00.000Z".to_string(),
            model: Some("claude-sonnet-4-6".to_string()),
            status: Some(200),
            duration_ms: Some(420),
            first_token_ms: Some(110),
            input_tokens: 500,
            output_tokens: 120,
            advisor_usage: Some("{\"heavy\":true}".to_string()),
            image_usage: Some("{\"heavy_img\":true}".to_string()),
            jev_state: Some("x".repeat(5_000)),
            ..UsageLogRow::default()
        };
        row.session_id = Some("sess-live-1".to_string());

        let recent = format_live_recent_from_usage_log(&row, 1_796_612_400_000);
        assert_eq!(recent.request_id, "req-live-1");
        assert_eq!(recent.completed_at_ms, 1_796_612_400_000);

        let parsed: Value = serde_json::from_str(&recent.payload_json).unwrap();
        assert_eq!(parsed["in_flight"], false);
        assert_eq!(parsed["ttft_ms"], 110);
        assert_eq!(parsed["session_key"], "sess-live-1");
        assert!(parsed.get("advisor_usage").is_none());
        assert!(parsed.get("image_usage").is_none());
        let jev_out = parsed["jev_state"].as_str().unwrap();
        assert!(jev_out.ends_with("…[truncated]"));
        assert_eq!(
            jev_out.chars().count(),
            MAX_RECENT_JEV_STATE_CHARS + "…[truncated]".chars().count()
        );
    }
}
