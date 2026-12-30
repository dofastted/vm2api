//! Sideband observability store for Rust data-plane parity with Node:
//! 1. `credential_lifecycles` additive request/attempt delta updates (PG18 UNNEST).
//! 2. `evidence_files` full-body gzip capture (`<data_dir>/evidence/<YYYY-MM-DD>/ev_<uuid>.json.gz`)
//!    + metadata persistence for upstream refusals, account auth events, and rolling session snapshots.
//! 3. SSOT schema formatter & constants for Redis `live:recent` + `live:recent:req:{id}`
//!    (TTL 15s, max 2000 entries, trimmed every 5s); `GatewayLogSink` is the sole Redis writer so
//!    `live:inflight` removal, `live:sess:conc:*` decrement, and `live:recent` insertion execute
//!    atomically inside `FINISH_REQUEST_LUA` on its 50ms micro-batch pipeline.

use crate::auth::{current_time_ms, ms_to_iso, now_iso, parse_iso_to_ms};
use crate::cache::GatewayCache;
use crate::crypto::sha256_hex;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::UsageLogRow;
use crate::traits::FleetSnapshotStore;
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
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
const MAX_PENDING_OBSERVABILITY_BYTES: usize = 32 * 1024 * 1024;
const MAX_STAGED_SESSION_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

fn estimate_json_heap_bytes(val: &Value) -> usize {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => 16,
        Value::String(s) => 24 + s.len(),
        Value::Array(items) => {
            24 + items
                .iter()
                .map(estimate_json_heap_bytes)
                .fold(0usize, usize::saturating_add)
        }
        Value::Object(map) => {
            48 + map
                .iter()
                .map(|(k, v)| 24 + k.len() + estimate_json_heap_bytes(v))
                .fold(0usize, usize::saturating_add)
        }
    }
}

fn estimate_evidence_input_bytes(input: &EvidenceCaptureInput) -> usize {
    estimate_json_heap_bytes(&input.inbound_body_json)
        .saturating_add(estimate_json_heap_bytes(&input.summary_json))
        .saturating_add(input.request_id.len())
        .saturating_add(128)
}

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
    /// Explicit billing settlement marker (`Some(true)` = billed including free/0-cost settled
    /// requests, `Some(false)` = unbilled error/drop, `None` = infer from success/usage/cost).
    #[serde(default)]
    pub is_billed: Option<bool>,
    /// True when this request settled image generation/edit billing.
    #[serde(default)]
    pub is_image_billed: bool,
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
        Self::from_usage_log_with_billing(row, None, false)
    }

    /// Variant of [`Self::from_usage_log`] that carries explicit billing/image-billing markers.
    pub fn from_usage_log_with_billing(
        row: &UsageLogRow,
        is_billed: Option<bool>,
        is_image_billed: bool,
    ) -> Option<Self> {
        // Direct external API endpoints (`via = "api-direct"`) do not belong to the OAuth slot
        // credential lifecycle ledger and have no open/close lifecycle events.
        if row
            .via
            .as_deref()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("api-direct"))
        {
            return None;
        }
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
        let inferred_image_billed = is_image_billed
            || row.image_cost.unwrap_or(0.0) > 0.0
            || row.image_output_tokens > 0
            || row.image_input_tokens > 0
            || row.image_billing_snapshot.is_some();
        let effective_billed = is_billed.unwrap_or(
            is_success
                || inferred_image_billed
                || row.actual_cost.unwrap_or(0.0) > 0.0
                || row.total_cost.unwrap_or(0.0) > 0.0
                || row.input_tokens > 0
                || row.output_tokens > 0
                || row.cache_read_tokens > 0
                || cache_creation_tokens > 0,
        );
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
            is_billed: Some(effective_billed),
            is_image_billed: inferred_image_billed && effective_billed,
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
}

#[async_trait]
pub trait SidebandObservabilitySink: Send + Sync {
    fn record_lifecycle_delta(&self, delta: CredentialLifecycleDelta);
    fn record_evidence_capture(&self, input: EvidenceCaptureInput);
    /// Whether ordinary successful requests leave a `session_snapshot`
    /// (`routing.evidence.snapshot_enabled`). Refusals and auth events do not ask.
    fn captures_session_snapshots(&self) -> bool {
        false
    }
    async fn flush(&self) -> Result<usize, StoreError>;
}

/// A slot went to another tenant at `at_ms`: every request that started before belongs to
/// `lifecycle_id`, the row that ended there under the previous owner.
#[derive(Clone, Debug)]
pub struct ClosedLifecycle {
    pub slot_id: String,
    /// The ended row, or a fresh id when the slot had none (it is then written on the first late
    /// request).
    pub lifecycle_id: String,
    pub at_ms: u64,
    pub prev_owner: Option<String>,
    pub next_owner: Option<String>,
}

/// How long a request may still be running after its slot changed tenants.
const CLOSED_LIFECYCLE_TTL_MS: u64 = DAY_MS;

/// How long after a tenant change the scheduler may still report the previous owner.
const NEW_OWNER_LAG_MS: u64 = 60_000;

#[derive(Default)]
struct PendingObservability {
    lifecycle_deltas: BTreeMap<String, CoalescedSlotDelta>,
    /// Tenant changes per canonical slot id, oldest first.
    closed_lifecycles: HashMap<String, Vec<ClosedLifecycle>>,
    evidence_captures: VecDeque<(EvidenceCaptureInput, usize)>,
    staged_snapshots: HashMap<String, (EvidenceCaptureInput, usize)>,
    snapshot_order: VecDeque<String>,
    pending_evidence_bytes: usize,
}

#[derive(Default)]
struct ObservabilityCounters {
    lifecycle_deltas_flushed: AtomicU64,
    evidence_written: AtomicU64,
    evidence_pinned: AtomicU64,
    evidence_failed: AtomicU64,
}

/// Concrete sideband observability store wired to `StoreDatabase`, `GatewayCache`, and `<data_dir>/evidence`.
pub struct GatewayObservabilityStore {
    weak_self: Weak<Self>,
    db: StoreDatabase,
    cache: Option<Arc<GatewayCache>>,
    evidence_root: PathBuf,
    max_body_bytes: usize,
    pin_days: u64,
    pin_window_days: u64,
    max_pending: usize,
    pending: Mutex<PendingObservability>,
    flush_lock: Arc<AsyncMutex<()>>,
    counters: ObservabilityCounters,
    routing: OnceLock<Arc<dyn FleetSnapshotStore>>,
}

impl GatewayObservabilityStore {
    pub fn new(
        db: StoreDatabase,
        cache: Option<Arc<GatewayCache>>,
        data_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            weak_self: weak_self.clone(),
            db,
            cache,
            evidence_root: data_dir.join("evidence"),
            max_body_bytes: EVIDENCE_DEFAULT_MAX_BODY_BYTES,
            pin_days: EVIDENCE_DEFAULT_PIN_DAYS,
            pin_window_days: EVIDENCE_DEFAULT_PIN_WINDOW_DAYS,
            max_pending: MAX_PENDING_OBSERVABILITY_ITEMS,
            pending: Mutex::new(PendingObservability::default()),
            flush_lock: Arc::new(AsyncMutex::new(())),
            counters: ObservabilityCounters::default(),
            routing: OnceLock::new(),
        })
    }

    /// Attach the hot-reloaded `routing.json` view that holds `evidence.snapshot_enabled`.
    pub fn attach_routing(&self, routing: Arc<dyn FleetSnapshotStore>) {
        let _ = self.routing.set(routing);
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

    pub fn pending_counts(&self) -> (usize, usize) {
        let p = self.pending.lock();
        (
            p.lifecycle_deltas.len(),
            p.evidence_captures.len() + p.staged_snapshots.len(),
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
        }
    }

    /// Hold back [`SidebandObservabilitySink::flush`] while a slot changes tenants: a flush reads
    /// the slot's active row, which must not turn into the new tenant's in between.
    pub async fn pause_flush(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.flush_lock.lock().await
    }

    /// The slot changed tenants: what is buffered and what is still running stays with the previous
    /// one. Call it under [`Self::pause_flush`], before the new tenant's row is written.
    pub fn close_lifecycle(&self, closed: ClosedLifecycle) {
        let mut p = self.pending.lock();
        if let Some(mut buffered) = p.lifecycle_deltas.remove(&closed.slot_id) {
            buffered.closed = Some(closed.clone());
            p.lifecycle_deltas.insert(closed.delta_key(), buffered);
        }
        let cuts = p
            .closed_lifecycles
            .entry(closed.slot_id.clone())
            .or_default();
        cuts.retain(|c| c.at_ms.saturating_add(CLOSED_LIFECYCLE_TTL_MS) > closed.at_ms);
        cuts.push(closed);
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
        let PendingObservability {
            lifecycle_deltas,
            closed_lifecycles,
            ..
        } = &mut *p;
        merge_raw_delta_into_map(lifecycle_deltas, closed_lifecycles, delta, self.max_pending);
    }

    fn record_evidence_capture(&self, input: EvidenceCaptureInput) {
        let entry_bytes = estimate_evidence_input_bytes(&input);
        let mut p = self.pending.lock();
        if input.kind == EVIDENCE_KIND_SESSION_SNAPSHOT {
            if entry_bytes > MAX_STAGED_SESSION_SNAPSHOT_BYTES {
                return;
            }
            if let Some(sess) = clean_opt_str(input.session_key.as_deref()) {
                if let Some((_, old_bytes)) = p.staged_snapshots.remove(&sess) {
                    p.pending_evidence_bytes = p.pending_evidence_bytes.saturating_sub(old_bytes);
                    if let Some(pos) = p.snapshot_order.iter().position(|k| k == &sess) {
                        p.snapshot_order.remove(pos);
                    }
                }
                while p.staged_snapshots.len() >= self.max_pending
                    || p.pending_evidence_bytes.saturating_add(entry_bytes)
                        > MAX_PENDING_OBSERVABILITY_BYTES
                {
                    let Some(oldest) = p.snapshot_order.pop_front() else {
                        break;
                    };
                    if let Some((_, old_bytes)) = p.staged_snapshots.remove(&oldest) {
                        p.pending_evidence_bytes =
                            p.pending_evidence_bytes.saturating_sub(old_bytes);
                    }
                }
                if p.pending_evidence_bytes.saturating_add(entry_bytes)
                    > MAX_PENDING_OBSERVABILITY_BYTES
                {
                    return;
                }
                p.pending_evidence_bytes = p.pending_evidence_bytes.saturating_add(entry_bytes);
                p.snapshot_order.push_back(sess.clone());
                p.staged_snapshots.insert(sess, (input, entry_bytes));
                return;
            }
        }
        while p.evidence_captures.len() >= self.max_pending
            || p.pending_evidence_bytes.saturating_add(entry_bytes)
                > MAX_PENDING_OBSERVABILITY_BYTES
        {
            if let Some(oldest) = p.snapshot_order.pop_front() {
                if let Some((_, old_bytes)) = p.staged_snapshots.remove(&oldest) {
                    p.pending_evidence_bytes = p.pending_evidence_bytes.saturating_sub(old_bytes);
                    continue;
                }
            }
            if let Some((_, old_bytes)) = p.evidence_captures.pop_front() {
                p.pending_evidence_bytes = p.pending_evidence_bytes.saturating_sub(old_bytes);
            } else {
                break;
            }
        }
        if p.pending_evidence_bytes.saturating_add(entry_bytes) > MAX_PENDING_OBSERVABILITY_BYTES
            && !p.evidence_captures.is_empty()
        {
            return;
        }
        p.pending_evidence_bytes = p.pending_evidence_bytes.saturating_add(entry_bytes);
        p.evidence_captures.push_back((input, entry_bytes));
    }

    fn captures_session_snapshots(&self) -> bool {
        self.routing.get().is_some_and(|routing| {
            routing.routing().raw.pointer("/evidence/snapshot_enabled") == Some(&Value::Bool(true))
        })
    }

    /// The writer owns the lock and the batch it took. A caller which stops waiting does not
    /// interrupt it, and the next flush waits for it.
    async fn flush(&self) -> Result<usize, StoreError> {
        let guard = Arc::clone(&self.flush_lock).lock_owned().await;
        if self.pending_counts() == (0, 0) {
            return Ok(0);
        }
        let store = self.weak_self.upgrade().ok_or_else(|| {
            StoreError::Config("observability flush requires a shared owner".to_owned())
        })?;
        tokio::spawn(async move {
            let _guard = guard;
            store.flush_locked().await
        })
        .await
        .map_err(|err| StoreError::Database(format!("observability writer failed: {err}")))?
    }
}

impl GatewayObservabilityStore {
    async fn flush_locked(&self) -> Result<usize, StoreError> {
        let (deltas_map, captures, snapshots) = {
            let mut p = self.pending.lock();
            p.snapshot_order.clear();
            p.pending_evidence_bytes = 0;
            (
                std::mem::take(&mut p.lifecycle_deltas),
                std::mem::take(&mut p.evidence_captures)
                    .into_iter()
                    .map(|(item, _)| item)
                    .collect::<VecDeque<_>>(),
                std::mem::take(&mut p.staged_snapshots)
                    .into_iter()
                    .map(|(k, (item, _))| (k, item))
                    .collect::<HashMap<_, _>>(),
            )
        };

        let mut total_processed = 0usize;
        let mut first_err: Option<StoreError> = None;

        // 1. Flush `credential_lifecycles` additive deltas (PG18 UNNEST).
        // On PG failure, restore the failed batch back into `pending.lifecycle_deltas`
        // with additive merging (`restoreFailedBatch` parity) bounded by `max_pending`.
        if !deltas_map.is_empty() {
            let delta_count: usize = deltas_map.values().map(|d| d.event_count).sum();
            let coalesced: Vec<CoalescedSlotDelta> = deltas_map.values().cloned().collect();
            match flush_coalesced_lifecycle_deltas(&self.db, &coalesced).await {
                Ok(()) => {
                    self.counters
                        .lifecycle_deltas_flushed
                        .fetch_add(delta_count as u64, Ordering::Relaxed);
                    total_processed += delta_count;
                }
                Err(err) => {
                    let mut p = self.pending.lock();
                    restore_failed_lifecycle_deltas(
                        &mut p.lifecycle_deltas,
                        deltas_map,
                        self.max_pending,
                    );
                    first_err.get_or_insert(err);
                }
            }
        }

        // 2. Flush `evidence_files` (`session_snapshot`, `refusal` hold, `auth_event` auto-pin).
        if !captures.is_empty() || !snapshots.is_empty() {
            let ev_count = self.flush_evidence_batch(captures, snapshots).await;
            total_processed += ev_count;
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(total_processed)
    }
}

// ============================================================================
// 1. `credential_lifecycles` 25-column additive delta writer (PG18 UNNEST)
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
  billed_requests = t.billed_requests + d.billed_requests,
  unbilled_requests = t.unbilled_requests + d.unbilled_requests,
  image_billed_requests = t.image_billed_requests + d.image_billed_requests,
  first_billed_at = CASE
    WHEN d.first_billed_at IS NULL THEN t.first_billed_at
    WHEN t.first_billed_at IS NULL OR d.first_billed_at < t.first_billed_at THEN d.first_billed_at
    ELSE t.first_billed_at
  END,
  last_billed_at = CASE
    WHEN d.last_billed_at IS NULL THEN t.last_billed_at
    WHEN t.last_billed_at IS NULL OR d.last_billed_at > t.last_billed_at THEN d.last_billed_at
    ELSE t.last_billed_at
  END,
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
  $26::text[],
  $27::bigint[],
  $28::bigint[],
  $29::bigint[],
  $30::text[],
  $31::text[]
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
  updated_at,
  billed_requests,
  unbilled_requests,
  image_billed_requests,
  first_billed_at,
  last_billed_at
)
WHERE t.lifecycle_id = d.lifecycle_id
"#;

impl ClosedLifecycle {
    /// Key of the requests kept for this row, beside the slot's own (current) entry.
    fn delta_key(&self) -> String {
        format!("{}\n{}", self.slot_id, self.lifecycle_id)
    }
}

#[derive(Clone, Debug)]
struct CoalescedSlotDelta {
    /// Set when these requests started before the slot changed tenants.
    closed: Option<ClosedLifecycle>,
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
    billed_requests: i64,
    unbilled_requests: i64,
    image_billed_requests: i64,
    first_billed_at: Option<String>,
    last_billed_at: Option<String>,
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
    event_count: usize,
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

/// Canonicalize a Gemini slot/env ID to `gemini:<env_id>` (idempotent).
pub fn canonical_gemini_vm_id(raw_slot_id: &str) -> String {
    let trimmed = raw_slot_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(rest) = trimmed.strip_prefix("gemini:") {
        let env_id = rest.trim();
        return if env_id.is_empty() {
            String::new()
        } else {
            format!("gemini:{env_id}")
        };
    }
    format!("gemini:{trimmed}")
}

/// Canonicalize Gemini `usage_account_id` / fallback credential key to align with
/// Node's `deriveCredentialKey` (`gemini:email:<lower>` / `gemini:sub:<id>` / `gemini:slot:<env_id>`).
pub fn canonical_gemini_usage_account_id(raw_slot_id: &str, account_id: &str) -> String {
    let raw_slot = raw_slot_id.trim();
    let env_id = raw_slot.strip_prefix("gemini:").unwrap_or(raw_slot).trim();
    let acct = account_id.trim();
    if acct.starts_with("gemini:") {
        return acct.to_owned();
    }
    if !acct.is_empty() && acct != env_id {
        if acct.contains('@') {
            return format!("gemini:email:{}", acct.to_ascii_lowercase());
        }
        return format!("gemini:sub:{acct}");
    }
    if !env_id.is_empty() {
        return format!("gemini:slot:{env_id}");
    }
    acct.to_owned()
}

/// Canonicalize OpenAI/Codex `usage_account_id` (`codex-slot.mjs:52` `openaiUsageAccountId` /
/// `handle-codex.mjs:778` `resolveCodexAccountIdentity`):
/// - Already prefixed `openai:...` -> preserve verbatim;
/// - Non-empty account identifier distinct from `raw_slot_id` -> `openai:email:<lower>` if it
///   looks like an email, otherwise `openai:<acct>`;
/// - Missing or equal to `raw_slot_id` -> empty string so `LIFETIME_ACCOUNT_SQL` does not record
///   a bare slot ID (`vm-XX`) as a lifetime account identity.
pub fn canonical_openai_usage_account_id(raw_slot_id: &str, account_id: &str) -> String {
    let slot = raw_slot_id.trim();
    let acct = account_id.trim();
    if acct.starts_with("openai:") {
        return acct.to_owned();
    }
    if !acct.is_empty() && acct != slot {
        if acct.contains('@') {
            return format!("openai:email:{}", acct.to_ascii_lowercase());
        }
        return format!("openai:{acct}");
    }
    String::new()
}

/// Canonicalize `slot_id`: Claude/Codex use raw `vm_id`, Gemini uses `gemini:<raw_id>`.
pub fn canonical_lifecycle_slot_id(slot_id: &str, provider: &str) -> String {
    let trimmed = slot_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let prov = normalize_lifecycle_provider(provider, trimmed);
    if prov == "gemini" {
        return canonical_gemini_vm_id(trimmed);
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
    let raw_slot = d
        .slot_id
        .strip_prefix("gemini:")
        .unwrap_or(d.slot_id.as_str());
    if let Some(ck) = clean_opt_str(d.credential_key.as_deref()) {
        if d.provider == "openai" && !ck.starts_with("openai:") {
            let normalized = canonical_openai_usage_account_id(raw_slot, &ck);
            if !normalized.is_empty() {
                return normalized;
            }
        } else {
            return ck;
        }
    }
    if d.provider == "gemini" {
        return canonical_gemini_usage_account_id(raw_slot, d.account_id.as_deref().unwrap_or(""));
    }
    if let Some(acct) = clean_opt_str(d.account_id.as_deref()).filter(|a| a != raw_slot) {
        return match d.provider.as_str() {
            "anthropic" if !acct.starts_with("claude:") => format!("claude:{acct}"),
            "openai" if !acct.starts_with("openai:") => format!("openai:{acct}"),
            _ => acct,
        };
    }
    format!("{}:slot:{raw_slot}", d.provider)
}

fn merge_raw_delta_into_map(
    by_slot: &mut BTreeMap<String, CoalescedSlotDelta>,
    closed_lifecycles: &HashMap<String, Vec<ClosedLifecycle>>,
    d: CredentialLifecycleDelta,
    max_pending: usize,
) {
    let prov = normalize_lifecycle_provider(&d.provider, &d.slot_id);
    let slot_id = canonical_lifecycle_slot_id(&d.slot_id, prov);
    if slot_id.is_empty() {
        return;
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

    // `timestamp_iso` is when the request completed.
    let cuts = closed_lifecycles
        .get(&slot_id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let started = match cuts {
        [] => None,
        _ => parse_iso_to_ms(&ts).map(|at| at.saturating_sub(d.duration_ms.max(0) as u64)),
    };
    let closed = started.and_then(|at| cuts.iter().find(|c| at < c.at_ms).cloned());
    let owner_user_id = match (&closed, cuts.last(), started) {
        (Some(c), _, _) => c.prev_owner.clone(),
        // The scheduler may still name the previous owner for a moment.
        (None, Some(last), Some(at)) if at < last.at_ms + NEW_OWNER_LAG_MS => {
            last.next_owner.clone()
        }
        _ => clean_opt_str(d.owner_user_id.as_deref()),
    };
    let key = closed
        .as_ref()
        .map_or_else(|| slot_id.clone(), ClosedLifecycle::delta_key);

    if !by_slot.contains_key(&key) && by_slot.len() >= max_pending {
        by_slot.pop_first();
    }

    let entry = by_slot.entry(key).or_insert_with(|| CoalescedSlotDelta {
        closed,
        slot_id,
        provider: prov.to_string(),
        account_id: clean_opt_str(d.account_id.as_deref()),
        credential_key: clean_opt_str(d.credential_key.as_deref()),
        owner_user_id: owner_user_id.clone(),
        first_used_at: None,
        last_used_at: None,
        updated_at: ts.clone(),
        requests: 0,
        success_requests: 0,
        error_requests: 0,
        billed_requests: 0,
        unbilled_requests: 0,
        image_billed_requests: 0,
        first_billed_at: None,
        last_billed_at: None,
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
        event_count: 0,
    });

    if entry.account_id.is_none() {
        entry.account_id = clean_opt_str(d.account_id.as_deref());
    }
    if entry.credential_key.is_none() {
        entry.credential_key = clean_opt_str(d.credential_key.as_deref());
    }
    if entry.owner_user_id.is_none() {
        entry.owner_user_id = owner_user_id;
    }
    if ts > entry.updated_at {
        entry.updated_at = ts.clone();
    }

    entry.event_count = entry.event_count.saturating_add(1);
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
        let billed = d.is_billed.unwrap_or(
            d.is_image_billed
                || d.is_success
                || d.actual_cost > 0.0
                || d.total_cost > 0.0
                || d.input_tokens > 0
                || d.output_tokens > 0
                || d.cache_read_tokens > 0
                || d.cache_creation_tokens > 0,
        );
        if billed {
            entry.billed_requests += 1;
            if d.is_image_billed {
                entry.image_billed_requests += 1;
            }
            match &entry.first_billed_at {
                Some(cur) if ts >= *cur => {}
                _ => entry.first_billed_at = Some(ts.clone()),
            }
            match &entry.last_billed_at {
                Some(cur) if ts <= *cur => {}
                _ => entry.last_billed_at = Some(ts.clone()),
            }
        } else {
            entry.unbilled_requests += 1;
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

fn merge_coalesced_slot_delta(target: &mut CoalescedSlotDelta, incoming: &CoalescedSlotDelta) {
    if target.account_id.is_none() {
        target.account_id = incoming.account_id.clone();
    }
    if target.credential_key.is_none() {
        target.credential_key = incoming.credential_key.clone();
    }
    if target.owner_user_id.is_none() {
        target.owner_user_id = incoming.owner_user_id.clone();
    }
    if incoming.updated_at > target.updated_at {
        target.updated_at = incoming.updated_at.clone();
    }
    if let Some(ref ts) = incoming.first_used_at {
        match &target.first_used_at {
            Some(cur) if ts >= cur => {}
            _ => target.first_used_at = Some(ts.clone()),
        }
    }
    if let Some(ref ts) = incoming.last_used_at {
        match &target.last_used_at {
            Some(cur) if ts <= cur => {}
            _ => target.last_used_at = Some(ts.clone()),
        }
    }
    target.requests += incoming.requests;
    target.success_requests += incoming.success_requests;
    target.error_requests += incoming.error_requests;
    target.billed_requests += incoming.billed_requests;
    target.unbilled_requests += incoming.unbilled_requests;
    target.image_billed_requests += incoming.image_billed_requests;
    if let Some(ref ts) = incoming.first_billed_at {
        match &target.first_billed_at {
            Some(cur) if ts >= cur => {}
            _ => target.first_billed_at = Some(ts.clone()),
        }
    }
    if let Some(ref ts) = incoming.last_billed_at {
        match &target.last_billed_at {
            Some(cur) if ts <= cur => {}
            _ => target.last_billed_at = Some(ts.clone()),
        }
    }
    target.status_429_count += incoming.status_429_count;
    target.status_401_count += incoming.status_401_count;
    target.status_403_count += incoming.status_403_count;
    target.status_5xx_count += incoming.status_5xx_count;
    target.status_529_count += incoming.status_529_count;
    target.attempt_errors += incoming.attempt_errors;
    target.input_tokens += incoming.input_tokens;
    target.output_tokens += incoming.output_tokens;
    target.cache_read_tokens += incoming.cache_read_tokens;
    target.cache_creation_tokens += incoming.cache_creation_tokens;
    target.total_cost += incoming.total_cost;
    target.actual_cost += incoming.actual_cost;
    target.duration_ms_sum += incoming.duration_ms_sum;
    target.ttft_ms_sum += incoming.ttft_ms_sum;
    target.ttft_count += incoming.ttft_count;
    target.event_count = target.event_count.saturating_add(incoming.event_count);
}

fn restore_failed_lifecycle_deltas(
    pending: &mut BTreeMap<String, CoalescedSlotDelta>,
    failed: BTreeMap<String, CoalescedSlotDelta>,
    max_pending: usize,
) {
    for (slot_id, failed_delta) in failed {
        if let Some(existing) = pending.get_mut(&slot_id) {
            merge_coalesced_slot_delta(existing, &failed_delta);
        } else if pending.len() < max_pending {
            pending.insert(slot_id, failed_delta);
        }
    }
}

fn is_missing_table_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("no such table") || lower.contains("does not exist")
}

async fn flush_coalesced_lifecycle_deltas(
    db: &StoreDatabase,
    coalesced: &[CoalescedSlotDelta],
) -> Result<(), StoreError> {
    if coalesced.is_empty() {
        return Ok(());
    }
    match db {
        StoreDatabase::Postgres(pool) => apply_lifecycle_deltas_pg(pool, coalesced).await,
    }
}

/// The slot had no stored row when it changed tenants: late requests still need one that belongs to
/// the previous owner. A row that is there stays as it is.
async fn insert_closed_lifecycle(
    client: &deadpool_postgres::Object,
    d: &CoalescedSlotDelta,
    closed: &ClosedLifecycle,
) -> Result<(), StoreError> {
    let ended_at = ms_to_iso(closed.at_ms);
    let loaded_at = d
        .first_used_at
        .clone()
        .filter(|at| *at < ended_at)
        .unwrap_or_else(|| ended_at.clone());
    client
        .execute(
            "INSERT INTO credential_lifecycles (
                lifecycle_id, credential_key, provider, auth_method, slot_id,
                external_account_id, status, loaded_at, ended_at, end_reason, last_state,
                created_at, updated_at, owner_user_id, load_source
             ) VALUES ($1, $2, $3, 'oauth', $4, $5, 'swapped', $6, $7, 'owner_changed', 'swapped',
                $6, $7, $8, 'traffic_auto_open')
             ON CONFLICT (lifecycle_id) DO NOTHING",
            &[
                &closed.lifecycle_id,
                &derive_fallback_credential_key(d),
                &d.provider,
                &d.slot_id,
                &d.account_id,
                &loaded_at,
                &ended_at,
                &closed.prev_owner,
            ],
        )
        .await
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
             ORDER BY slot_id, loaded_at DESC, created_at DESC",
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
        if let Some(closed) = &d.closed {
            insert_closed_lifecycle(&client, d, closed).await?;
            resolved_lids.push(closed.lifecycle_id.clone());
        } else if let Some(lid) = active_map.get(&d.slot_id) {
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
    let mut billed_requests = Vec::with_capacity(n);
    let mut unbilled_requests = Vec::with_capacity(n);
    let mut image_billed_requests = Vec::with_capacity(n);
    let mut first_billed_ats: Vec<Option<String>> = Vec::with_capacity(n);
    let mut last_billed_ats: Vec<Option<String>> = Vec::with_capacity(n);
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
        billed_requests.push(d.billed_requests);
        unbilled_requests.push(d.unbilled_requests);
        image_billed_requests.push(d.image_billed_requests);
        first_billed_ats.push(d.first_billed_at.clone());
        last_billed_ats.push(d.last_billed_at.clone());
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
                &billed_requests,
                &unbilled_requests,
                &image_billed_requests,
                &first_billed_ats,
                &last_billed_ats,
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
        let day = normalize_evidence_day(&captured_at);
        let evidence_id = format!("ev_{}", Uuid::new_v4());
        let rel_path = format!("{day}/{evidence_id}.json.gz");
        let abs_path = self
            .evidence_root
            .join(day)
            .join(format!("{evidence_id}.json.gz"));

        let max_body_bytes = self.max_body_bytes;
        let prep_evidence_id = evidence_id.clone();
        let prep_kind = input.kind.clone();
        let prep_captured_at = captured_at.clone();
        let prep_body_json = input.inbound_body_json;
        let prep_summary_json = input.summary_json;
        let prepared = tokio::task::spawn_blocking(move || {
            let (body_raw, trim_val) =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serialize_evidence_body(&prep_body_json, max_body_bytes)
                })) {
                    Ok(pair) => pair,
                    Err(_) => return Err("body_panic"),
                };
            let summary_redacted =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    redact_json_value(&prep_summary_json, false)
                })) {
                    Ok(val) => val,
                    Err(_) => return Err("summary_panic"),
                };
            let summary_raw =
                serde_json::to_string(&summary_redacted).unwrap_or_else(|_| "{}".to_string());
            let record = format!(
                r#"{{"schema":1,"evidence_id":{},"kind":{},"captured_at":{},"body_source":"inbound","trim":{},"summary":{},"body":{}}}"#,
                serde_json::to_string(&prep_evidence_id).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(&prep_kind).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(&prep_captured_at).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(&trim_val).unwrap_or_else(|_| "null".to_string()),
                summary_raw,
                body_raw
            );
            let raw_bytes = record.len() as i64;
            let sha256 = sha256_hex(record.as_bytes());
            let gz_bytes = gzip_compress_bytes(record.as_bytes()).map_err(|_| "gzip_err")?;
            Ok((raw_bytes, sha256, gz_bytes))
        })
        .await;

        let (raw_bytes, sha256, gz_bytes) = match prepared {
            Ok(Ok(tuple)) => tuple,
            Ok(Err(reason)) => {
                if reason == "body_panic" {
                    tracing::error!(
                        evidence_id = %evidence_id,
                        kind = %input.kind,
                        "evidence body redaction/serialization panicked; skipping item"
                    );
                } else if reason == "summary_panic" {
                    tracing::error!(
                        evidence_id = %evidence_id,
                        kind = %input.kind,
                        "evidence summary redaction panicked; skipping item"
                    );
                }
                self.counters
                    .evidence_failed
                    .fetch_add(1, Ordering::Relaxed);
                return None;
            }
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

fn normalize_evidence_day(captured_at: &str) -> &str {
    let b = captured_at.as_bytes();
    if b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        &captured_at[..10]
    } else {
        "1970-01-01"
    }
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
            && rest.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ")
            && rest.as_bytes()[7..]
                .iter()
                .take(8)
                .all(|b| !b.is_ascii_whitespace())
        {
            let tok_len = rest.as_bytes()[7..]
                .iter()
                .take_while(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(**b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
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
// 3. Redis `live:recent` payload projection (SSOT; written exclusively by `GatewayLogSink`)
// ============================================================================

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
    format_live_recent_from_usage_log_with_mode(row, completed_at_ms, false)
}

/// Variant of [`format_live_recent_from_usage_log`] that explicitly marks non-persisted
/// (`record_live_recent`) entries with `"_live_recent_only": true` so SSE recheck fallbacks never
/// emit fake terminal frames for normal PG-bound rows.
pub fn format_live_recent_from_usage_log_with_mode(
    row: &UsageLogRow,
    completed_at_ms: u64,
    live_recent_only: bool,
) -> LiveRecentEntry {
    let (request_id, completed_at_ms, summary) =
        live_recent_row_with_mode(row, completed_at_ms, live_recent_only);
    LiveRecentEntry {
        request_id,
        completed_at_ms,
        payload_json: Value::Object(summary).to_string(),
    }
}

pub(crate) fn live_recent_row(
    row: &UsageLogRow,
    completed_at_ms: u64,
) -> (String, u64, Map<String, Value>) {
    live_recent_row_with_mode(row, completed_at_ms, false)
}

pub(crate) fn live_recent_row_with_mode(
    row: &UsageLogRow,
    completed_at_ms: u64,
    live_recent_only: bool,
) -> (String, u64, Map<String, Value>) {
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
    let started_ms = match row.duration_ms.filter(|&d| d >= 0) {
        Some(d) => completed_ms.saturating_sub(d as u64),
        None => completed_ms,
    };
    let created_iso = if row.created_at.trim().is_empty() {
        ms_to_iso(completed_ms)
    } else {
        row.created_at.clone()
    };

    let mut m = Map::with_capacity(64);
    m.insert("request_id".to_string(), Value::String(req_id.clone()));
    m.insert("in_flight".to_string(), Value::Bool(false));
    if live_recent_only {
        m.insert("_live_recent_only".to_string(), Value::Bool(true));
    }
    m.insert("id".to_string(), Value::String(row_id));
    m.insert("created_at".to_string(), Value::String(created_iso));
    m.insert("started_at".to_string(), json!(started_ms));
    m.insert("completed_at".to_string(), json!(completed_ms));

    insert_opt(&mut m, "log_mode", row.log_mode.as_deref());
    insert_opt(&mut m, "user_id", row.user_id.as_deref());
    insert_opt(&mut m, "owner_user_id", row.user_id.as_deref());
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
    if let Some(sk) = clean_opt_str(row.session_id.as_deref())
        .or_else(|| clean_opt_str(row.outbound_session_id.as_deref()))
        .or_else(|| clean_opt_str(row.scheduler_session_id.as_deref()))
    {
        m.insert("session_key".to_string(), Value::String(sk));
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
    insert_opt(
        &mut m,
        "actual_reasoning_effort",
        row.actual_reasoning_effort.as_deref(),
    );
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

    (req_id, completed_ms, m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pg::IsolatedPgSchema;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kin_obs_{tag}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn setup_pg_obs_store(
        tag: &str,
    ) -> Option<(PathBuf, IsolatedPgSchema, Arc<GatewayObservabilityStore>)> {
        let pg = IsolatedPgSchema::open(tag, 4).await?;
        let dir = temp_test_dir(tag);
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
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
                    active_ms BIGINT NOT NULL DEFAULT 0,
                    last_state TEXT,
                    refresh_count BIGINT NOT NULL DEFAULT 0,
                    refresh_fail_count BIGINT NOT NULL DEFAULT 0,
                    last_refreshed_at TEXT,
                    requests BIGINT NOT NULL DEFAULT 0,
                    success_requests BIGINT NOT NULL DEFAULT 0,
                    error_requests BIGINT NOT NULL DEFAULT 0,
                    billed_requests BIGINT NOT NULL DEFAULT 0,
                    unbilled_requests BIGINT NOT NULL DEFAULT 0,
                    image_billed_requests BIGINT NOT NULL DEFAULT 0,
                    first_billed_at TEXT,
                    last_billed_at TEXT,
                    status_429_count BIGINT NOT NULL DEFAULT 0,
                    status_401_count BIGINT NOT NULL DEFAULT 0,
                    status_403_count BIGINT NOT NULL DEFAULT 0,
                    status_5xx_count BIGINT NOT NULL DEFAULT 0,
                    status_529_count BIGINT NOT NULL DEFAULT 0,
                    attempt_errors BIGINT NOT NULL DEFAULT 0,
                    input_tokens BIGINT NOT NULL DEFAULT 0,
                    output_tokens BIGINT NOT NULL DEFAULT 0,
                    cache_read_tokens BIGINT NOT NULL DEFAULT 0,
                    cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
                    total_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
                    actual_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
                    duration_ms_sum BIGINT NOT NULL DEFAULT 0,
                    ttft_ms_sum BIGINT NOT NULL DEFAULT 0,
                    ttft_count BIGINT NOT NULL DEFAULT 0,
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
                    bytes BIGINT NOT NULL DEFAULT 0,
                    raw_bytes BIGINT NOT NULL DEFAULT 0,
                    hold INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    pinned_until TEXT,
                    pinned_at TEXT,
                    pin_reason TEXT,
                    unpinned_at TEXT,
                    unpinned_by TEXT
                );",
            )
            .await
            .unwrap();
        let store = GatewayObservabilityStore::new(pg.db(), None, dir.clone());
        Some((dir, pg, store))
    }

    #[tokio::test]
    async fn credential_lifecycles_accumulates_25_columns_and_canonicalizes_gemini_slots() {
        let Some((dir, pg, store)) = setup_pg_obs_store("obs_lc").await else {
            return;
        };

        // Pre-seed an active Claude slot row + let Gemini slot auto-open on traffic!
        {
            let client = pg.pool.get().await.unwrap();
            client
                .execute(
                    "INSERT INTO credential_lifecycles (
                        lifecycle_id, credential_key, provider, slot_id, status,
                        loaded_at, created_at, updated_at, requests
                     ) VALUES ('lc-vm-01', 'claude:acc-1', 'anthropic', 'vm-01', 'active',
                               '2026-12-07T00:00:00.000Z', '2026-12-07T00:00:00.000Z', '2026-12-07T00:00:00.000Z', 10)",
                    &[],
                )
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

        {
            let client = pg.pool.get().await.unwrap();
            let r = client
                .query_one(
                    "SELECT requests, success_requests, error_requests, status_5xx_count, status_529_count,
                            attempt_errors, input_tokens, ttft_ms_sum, ttft_count, first_used_at, last_used_at
                     FROM credential_lifecycles WHERE lifecycle_id = 'lc-vm-01'",
                    &[],
                )
                .await
                .unwrap();

            assert_eq!(r.get::<_, i64>(0), 11);
            assert_eq!(r.get::<_, i64>(1), 1);
            assert_eq!(r.get::<_, i64>(2), 0);
            assert_eq!(r.get::<_, i64>(3), 1);
            assert_eq!(r.get::<_, i64>(4), 1);
            assert_eq!(r.get::<_, i64>(5), 1);
            assert_eq!(r.get::<_, i64>(6), 1200);
            assert_eq!(r.get::<_, i64>(7), 210);
            assert_eq!(r.get::<_, i64>(8), 1);
            assert_eq!(
                r.get::<_, Option<String>>(9).as_deref(),
                Some("2026-12-07T01:00:02.000Z")
            );
            assert_eq!(
                r.get::<_, Option<String>>(10).as_deref(),
                Some("2026-12-07T01:00:02.000Z")
            );

            let g = client
                .query_one(
                    "SELECT slot_id, credential_key, status_429_count, error_requests
                     FROM credential_lifecycles WHERE slot_id = 'gemini:g-raw-9'",
                    &[],
                )
                .await
                .unwrap();
            assert_eq!(g.get::<_, String>(0), "gemini:g-raw-9");
            assert_eq!(g.get::<_, String>(1), "gemini:sub:sub-999");
            assert_eq!(g.get::<_, i64>(2), 1);
            assert_eq!(g.get::<_, i64>(3), 1);
        }

        pg.cleanup().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn evidence_files_writes_0600_gzip_holds_pre_refusal_snapshot_auto_pins_auth_event_and_cleans_orphan_on_db_error()
     {
        // Classifier parity checks (`isUpstreamRefusal` & `isAccountAuthEvent`) always run.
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

        let Some((dir, pg, store)) = setup_pg_obs_store("obs_ev").await else {
            return;
        };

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

        let rows: Vec<EvidenceFileRow> = {
            let client = pg.pool.get().await.unwrap();
            client
                .query(
                    "SELECT evidence_id, kind, request_id, account_id, vm_id, session_key,
                            status, error_code, error_class, path, sha256, bytes, raw_bytes,
                            hold, created_at, pinned_until, pinned_at, pin_reason, unpinned_at, unpinned_by
                     FROM evidence_files ORDER BY created_at ASC",
                    &[],
                )
                .await
                .unwrap()
                .iter()
                .map(decode_evidence_row_pg)
                .collect()
        };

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
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute("DROP TABLE evidence_files")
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

        pg.cleanup().await;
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
        row.reasoning_effort = Some("ultra".to_string());
        row.actual_reasoning_effort = Some("xhigh".to_string());
        row.session_id = Some("sess-live-1".to_string());
        row.user_id = Some("user-live-1".to_string());
        row.ip_address = Some("203.0.113.9".to_string());

        let recent = format_live_recent_from_usage_log(&row, 1_796_612_400_000);
        assert_eq!(recent.request_id, "req-live-1");
        assert_eq!(recent.completed_at_ms, 1_796_612_400_000);

        let parsed: Value = serde_json::from_str(&recent.payload_json).unwrap();
        assert_eq!(parsed["reasoning_effort"], "ultra");
        assert_eq!(parsed["actual_reasoning_effort"], "xhigh");
        assert_eq!(parsed["in_flight"], false);
        assert_eq!(parsed["ttft_ms"], 110);
        assert_eq!(parsed["session_key"], "sess-live-1");
        assert_eq!(parsed["user_id"], "user-live-1");
        assert_eq!(parsed["owner_user_id"], "user-live-1");
        assert_eq!(parsed["ip_address"], "203.0.113.9");
        assert_eq!(parsed["ip"], "203.0.113.9");
        assert_eq!(parsed["client_ip"], "203.0.113.9");
        assert!(parsed.get("advisor_usage").is_none());
        assert!(parsed.get("image_usage").is_none());
        let jev_out = parsed["jev_state"].as_str().unwrap();
        assert!(jev_out.ends_with("…[truncated]"));
        assert_eq!(
            jev_out.chars().count(),
            MAX_RECENT_JEV_STATE_CHARS + "…[truncated]".chars().count()
        );
    }

    #[test]
    fn redact_secret_tokens_handles_multibyte_utf8_at_byte_7_and_redacts_secrets() {
        // Exact production panic repro: em-dash `—` spans bytes 6..9 inside `DE.md — 全局配置...`
        let chinese_prompt =
            "DE.md — 全局配置（公共层）\nBearer secret_token_12345678\nsk-ant-api03-abcdefghijkl";
        let redacted = redact_secret_tokens_in_str(chinese_prompt);
        assert!(redacted.starts_with("DE.md — 全局配置（公共层）\n"));
        assert!(redacted.contains("Bearer [redacted]"));
        assert!(redacted.contains("[redacted]"));
        assert!(!redacted.contains("secret_token_12345678"));
        assert!(!redacted.contains("sk-ant-api03-abcdefghijkl"));
    }

    #[test]
    fn normalize_evidence_day_handles_multibyte_utf8_and_blocks_path_traversal() {
        // `'中'` spans bytes 9..12, so raw `&captured_at[..10]` previously panicked.
        assert_eq!(normalize_evidence_day("2026-12-0中文"), "1970-01-01");
        // 10-byte traversal prefix `"../../tmp/"` previously escaped `evidence_root`.
        assert_eq!(normalize_evidence_day("../../tmp/evil"), "1970-01-01");
        assert_eq!(
            normalize_evidence_day("2026-12-08T10:42:00.000Z"),
            "2026-12-08"
        );
    }

    #[test]
    fn redact_secret_tokens_handles_multibyte_utf8_at_byte_boundaries() {
        let cases = [
            "DE.md — 全局配置（公共层）",
            "中文测试🎉🚀—长字符串跨越字节偏移3和4和7以及15",
            "a🎉b🚀c—d全局配置（公共层）sk-ant-abcdefgh12345678",
            "Bearer 中文令牌不够长但是跨越边界12345678",
        ];
        for s in cases {
            let redacted = redact_secret_tokens_in_str(s);
            assert!(!redacted.is_empty());
        }
        assert_eq!(
            redact_secret_tokens_in_str("DE.md — 全局配置（公共层）"),
            "DE.md — 全局配置（公共层）"
        );
        assert_eq!(
            redact_secret_tokens_in_str("DE.md — Bearer abcd1234efgh 全局配置"),
            "DE.md — Bearer [redacted] 全局配置"
        );
    }

    #[test]
    fn canonical_gemini_ids_normalize_custom_env_names_and_email_keys() {
        assert_eq!(canonical_gemini_vm_id("celly131417"), "gemini:celly131417");
        assert_eq!(
            canonical_gemini_vm_id("gemini:celly131417"),
            "gemini:celly131417"
        );
        assert_eq!(canonical_gemini_vm_id("  "), "");
        assert_eq!(
            canonical_gemini_usage_account_id("celly131417", "celly131417"),
            "gemini:slot:celly131417"
        );
        assert_eq!(
            canonical_gemini_usage_account_id("gemini:celly131417", "Celly131417@Gmail.com"),
            "gemini:email:celly131417@gmail.com"
        );
        assert_eq!(
            canonical_gemini_usage_account_id("celly131417", "sub-999"),
            "gemini:sub:sub-999"
        );
        assert_eq!(
            canonical_gemini_usage_account_id("celly131417", "gemini:email:already@ok.test"),
            "gemini:email:already@ok.test"
        );
    }

    #[test]
    fn canonical_openai_ids_and_lifecycle_fallback_enforce_openai_prefix() {
        assert_eq!(
            canonical_openai_usage_account_id("vm-09", "acct-uuid-9"),
            "openai:acct-uuid-9"
        );
        assert_eq!(
            canonical_openai_usage_account_id("vm-09", "openai:acct-uuid-9"),
            "openai:acct-uuid-9"
        );
        assert_eq!(
            canonical_openai_usage_account_id("vm-09", "User@Example.COM"),
            "openai:email:user@example.com"
        );
        assert_eq!(canonical_openai_usage_account_id("vm-09", "vm-09"), "");
        assert_eq!(canonical_openai_usage_account_id("vm-09", ""), "");

        // Legacy unprefixed credential_key on OpenAI rows normalizes to `openai:<acct>`, while a
        // bare slot id falls back to `openai:slot:<slot>` instead of polluting with `vm-09`.
        let mut by_slot = BTreeMap::new();
        let row_raw = UsageLogRow {
            vm_id: Some("vm-09".to_owned()),
            via: Some("codex-kernel".to_owned()),
            account_id: Some("acct-uuid-9".to_owned()),
            final_account_id: Some("acct-uuid-9".to_owned()),
            usage_account_id: Some("acct-uuid-9".to_owned()),
            status: Some(200),
            ..UsageLogRow::default()
        };
        merge_raw_delta_into_map(
            &mut by_slot,
            &HashMap::new(),
            CredentialLifecycleDelta::from_usage_log(&row_raw).unwrap(),
            16,
        );
        assert_eq!(
            derive_fallback_credential_key(&by_slot["vm-09"]),
            "openai:acct-uuid-9"
        );

        let mut by_slot_vm = BTreeMap::new();
        let row_vm = UsageLogRow {
            vm_id: Some("vm-09".to_owned()),
            via: Some("codex-kernel".to_owned()),
            account_id: Some("vm-09".to_owned()),
            final_account_id: Some("vm-09".to_owned()),
            usage_account_id: Some("vm-09".to_owned()),
            status: Some(200),
            ..UsageLogRow::default()
        };
        merge_raw_delta_into_map(
            &mut by_slot_vm,
            &HashMap::new(),
            CredentialLifecycleDelta::from_usage_log(&row_vm).unwrap(),
            16,
        );
        assert_eq!(
            derive_fallback_credential_key(&by_slot_vm["vm-09"]),
            "openai:slot:vm-09"
        );
    }

    #[tokio::test]
    async fn session_snapshots_stay_off_until_routing_json_enables_them() {
        use crate::runtime_view::{RuntimeViewConfig, RuntimeViewStore};
        let db = StoreDatabase::Postgres(
            crate::db::build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2)
                .expect("build lazy pg pool"),
        );
        let dir = temp_test_dir("obs_snapshot_switch");
        let routing_file = dir.join("routing.json");
        std::fs::write(&routing_file, r#"{"evidence":{"enabled":true}}"#).unwrap();
        let view = RuntimeViewStore::new(
            RuntimeViewConfig {
                project_root: dir.clone(),
                routing_file: routing_file.clone(),
                mtime_fallback_interval: std::time::Duration::ZERO,
                enable_watcher: false,
            },
            None,
            None,
        )
        .unwrap();
        let store = GatewayObservabilityStore::new(db, None, dir.clone());
        assert!(!store.captures_session_snapshots(), "no routing attached");
        store.attach_routing(view.clone());
        assert!(!store.captures_session_snapshots(), "key omitted");

        for (value, want) in [("true", true), ("false", false), ("\"true\"", false)] {
            let doc = format!(r#"{{"evidence":{{"snapshot_enabled":{value}}}}}"#);
            std::fs::write(&routing_file, doc).unwrap();
            view.reload_routing_now();
            assert_eq!(store.captures_session_snapshots(), want, "{value}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn flush_whose_caller_leaves_is_written_once_and_keeps_its_connection() {
        let Some((dir, pg, store)) = setup_pg_obs_store("obs_cut").await else {
            return;
        };
        store.record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "vm-cut".to_string(),
            provider: "anthropic".to_string(),
            http_status: 200,
            is_success: true,
            timestamp_iso: "2026-12-17T01:00:00.000Z".to_string(),
            ..Default::default()
        });
        let locker = pg.pool.get().await.unwrap();
        locker
            .batch_execute("BEGIN; LOCK TABLE credential_lifecycles IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let mut flush = Box::pin(store.flush());
        let reached = async {
            while locker
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE relation=to_regclass('credential_lifecycles') AND NOT granted",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, i64>(0)
                == 0
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = &mut flush => panic!("the flush did not wait for the lock: {result:?}"),
            () = reached => {}
        }
        drop(flush);
        let (mut busy, mut idle) = (0, Vec::new());
        for _ in 0..pg.pool.status().available {
            let client = pg.pool.get().await.unwrap();
            let answer = client.simple_query("SELECT 1");
            let answer = tokio::time::timeout(std::time::Duration::from_secs(1), answer).await;
            busy += usize::from(answer.is_err());
            idle.push(client);
        }
        drop(idle);
        locker.batch_execute("ROLLBACK").await.unwrap();
        // The final flush of a stop: it has to find the batch, or wait for its writer.
        store.flush().await.unwrap();
        let written: Vec<i64> = locker
            .query(
                "SELECT requests FROM credential_lifecycles WHERE slot_id='vm-cut'",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(
            (busy, written),
            (0, vec![1]),
            "busy clients in the pool; requests per stored row"
        );
        drop(locker);
        drop(store);
        pg.cleanup().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn flush_failure_restores_and_accumulates_lifecycle_deltas_within_max_pending() {
        let lazy_pg = StoreDatabase::Postgres(
            crate::db::build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2)
                .expect("build lazy pg pool"),
        );
        let dir = temp_test_dir("obs_requeue");
        let store = GatewayObservabilityStore::new(lazy_pg, None, dir.clone());

        store.record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "vm-01".to_string(),
            provider: "anthropic".to_string(),
            account_id: Some("acct-1".to_string()),
            http_status: 200,
            is_success: true,
            input_tokens: 100,
            output_tokens: 40,
            total_cost: 0.10,
            actual_cost: 0.12,
            duration_ms: 500,
            first_token_ms: Some(120),
            timestamp_iso: "2026-12-17T01:00:00.000Z".to_string(),
            ..Default::default()
        });

        // PG is unreachable -> flush must fail AND restore delta back into `pending.lifecycle_deltas`.
        assert!(store.flush().await.is_err());
        assert_eq!(store.stats().lifecycle_deltas_flushed, 0);
        assert_eq!(store.pending_counts().0, 1);

        // Record a second delta for the same slot after failure, then flush again (still unreachable):
        // both deltas must remain numerically accumulated rather than overwritten.
        store.record_lifecycle_delta(CredentialLifecycleDelta {
            slot_id: "vm-01".to_string(),
            provider: "anthropic".to_string(),
            account_id: Some("acct-1".to_string()),
            http_status: 200,
            is_success: true,
            input_tokens: 250,
            output_tokens: 60,
            total_cost: 0.35,
            actual_cost: 0.42,
            duration_ms: 700,
            first_token_ms: Some(180),
            timestamp_iso: "2026-12-17T01:05:00.000Z".to_string(),
            ..Default::default()
        });
        assert!(store.flush().await.is_err());
        {
            let p = store.pending.lock();
            let vm01 = p.lifecycle_deltas.get("vm-01").expect("vm-01 restored");
            assert_eq!(vm01.requests, 2);
            assert_eq!(vm01.success_requests, 2);
            assert_eq!(vm01.input_tokens, 350);
            assert_eq!(vm01.output_tokens, 100);
            assert!((vm01.total_cost - 0.45).abs() < 1e-12);
            assert!((vm01.actual_cost - 0.54).abs() < 1e-12);
            assert_eq!(vm01.event_count, 2);
            assert_eq!(
                vm01.first_used_at.as_deref(),
                Some("2026-12-17T01:00:00.000Z")
            );
            assert_eq!(
                vm01.last_used_at.as_deref(),
                Some("2026-12-17T01:05:00.000Z")
            );
        }

        // Concurrent arrival during a failed flush: `restore_failed_lifecycle_deltas` must merge
        // numerically for matching keys AND enforce `max_pending` cap for new keys.
        let mut pending = BTreeMap::new();
        merge_raw_delta_into_map(
            &mut pending,
            &HashMap::new(),
            CredentialLifecycleDelta {
                slot_id: "vm-01".to_string(),
                provider: "anthropic".to_string(),
                http_status: 200,
                is_success: true,
                input_tokens: 50,
                total_cost: 0.05,
                actual_cost: 0.05,
                timestamp_iso: "2026-12-17T02:00:00.000Z".to_string(),
                ..Default::default()
            },
            2,
        );
        merge_raw_delta_into_map(
            &mut pending,
            &HashMap::new(),
            CredentialLifecycleDelta {
                slot_id: "vm-02".to_string(),
                provider: "anthropic".to_string(),
                http_status: 200,
                is_success: true,
                input_tokens: 80,
                total_cost: 0.08,
                actual_cost: 0.08,
                timestamp_iso: "2026-12-17T02:01:00.000Z".to_string(),
                ..Default::default()
            },
            2,
        );

        let mut failed = BTreeMap::new();
        merge_raw_delta_into_map(
            &mut failed,
            &HashMap::new(),
            CredentialLifecycleDelta {
                slot_id: "vm-01".to_string(),
                provider: "anthropic".to_string(),
                http_status: 200,
                is_success: true,
                input_tokens: 150,
                total_cost: 0.15,
                actual_cost: 0.15,
                timestamp_iso: "2026-12-17T01:50:00.000Z".to_string(),
                ..Default::default()
            },
            2,
        );
        merge_raw_delta_into_map(
            &mut failed,
            &HashMap::new(),
            CredentialLifecycleDelta {
                slot_id: "vm-03".to_string(),
                provider: "anthropic".to_string(),
                http_status: 200,
                is_success: true,
                input_tokens: 999,
                total_cost: 0.99,
                actual_cost: 0.99,
                timestamp_iso: "2026-12-17T01:55:00.000Z".to_string(),
                ..Default::default()
            },
            2,
        );

        restore_failed_lifecycle_deltas(&mut pending, failed, 2);
        assert_eq!(pending.len(), 2, "must not exceed max_pending cap");
        let merged_vm01 = pending.get("vm-01").expect("vm-01 present");
        assert_eq!(merged_vm01.requests, 2);
        assert_eq!(merged_vm01.input_tokens, 200);
        assert!((merged_vm01.total_cost - 0.20).abs() < 1e-12);
        assert_eq!(
            merged_vm01.first_used_at.as_deref(),
            Some("2026-12-17T01:50:00.000Z")
        );
        assert_eq!(
            merged_vm01.last_used_at.as_deref(),
            Some("2026-12-17T02:00:00.000Z")
        );
        assert!(pending.contains_key("vm-02"));
        assert!(!pending.contains_key("vm-03"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_evidence_capture_enforces_byte_cap_and_drops_oversized_snapshots() {
        let dir = std::env::temp_dir().join(format!("vm2api-obs-cap-{}", Uuid::new_v4()));
        let db = StoreDatabase::Postgres(
            crate::db::build_pg_pool("postgresql://t:t@127.0.0.1:1/t", 1).expect("lazy pool"),
        );
        let store = GatewayObservabilityStore::new(db, None, dir.clone());

        // Oversized routine session_snapshot (> MAX_STAGED_SESSION_SNAPSHOT_BYTES) is skipped.
        store.record_evidence_capture(EvidenceCaptureInput {
            kind: EVIDENCE_KIND_SESSION_SNAPSHOT.to_string(),
            request_id: "req-giant".to_string(),
            account_id: None,
            vm_id: Some("vm-1".to_string()),
            session_key: Some("sess-giant".to_string()),
            status: Some(200),
            error_code: None,
            error_class: None,
            summary_json: json!({}),
            inbound_body_json: json!({ "big": "x".repeat(MAX_STAGED_SESSION_SNAPSHOT_BYTES + 128) }),
            created_at: now_iso(),
        });
        assert_eq!(store.pending.lock().staged_snapshots.len(), 0);

        // Multiple 4 MiB session snapshots must stay within MAX_PENDING_OBSERVABILITY_BYTES.
        let chunk = "y".repeat(4 * 1024 * 1024);
        for idx in 0..12 {
            store.record_evidence_capture(EvidenceCaptureInput {
                kind: EVIDENCE_KIND_SESSION_SNAPSHOT.to_string(),
                request_id: format!("req-{idx}"),
                account_id: None,
                vm_id: Some("vm-1".to_string()),
                session_key: Some(format!("sess-{idx}")),
                status: Some(200),
                error_code: None,
                error_class: None,
                summary_json: json!({}),
                inbound_body_json: json!({ "payload": chunk }),
                created_at: now_iso(),
            });
        }
        let p = store.pending.lock();
        assert!(p.pending_evidence_bytes <= MAX_PENDING_OBSERVABILITY_BYTES);
        assert!(p.staged_snapshots.len() <= 8);
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn updated_session_snapshot_moves_to_tail_and_remains_evictable_under_byte_pressure() {
        use std::collections::HashSet;

        let dir = std::env::temp_dir().join(format!("vm2api-obs-order-{}", Uuid::new_v4()));
        let db = StoreDatabase::Postgres(
            crate::db::build_pg_pool("postgresql://t:t@127.0.0.1:1/t", 1).expect("lazy pool"),
        );
        let store = GatewayObservabilityStore::new(db, None, dir.clone());

        let record_snapshot = |session_key: &str, req_id: &str, payload_bytes: usize| {
            store.record_evidence_capture(EvidenceCaptureInput {
                kind: EVIDENCE_KIND_SESSION_SNAPSHOT.to_string(),
                request_id: req_id.to_string(),
                account_id: None,
                vm_id: Some("vm-1".to_string()),
                session_key: Some(session_key.to_string()),
                status: Some(200),
                error_code: None,
                error_class: None,
                summary_json: json!({}),
                inbound_body_json: json!({ "payload": "a".repeat(payload_bytes) }),
                created_at: now_iso(),
            });
        };

        let assert_invariants = || {
            let p = store.pending.lock();
            assert_eq!(
                p.snapshot_order.len(),
                p.staged_snapshots.len(),
                "snapshot_order and staged_snapshots must stay 1-to-1"
            );
            let order_set: HashSet<&String> = p.snapshot_order.iter().collect();
            let map_set: HashSet<&String> = p.staged_snapshots.keys().collect();
            assert_eq!(order_set, map_set);
            let expected_bytes: usize = p
                .staged_snapshots
                .values()
                .map(|(_, b)| *b)
                .chain(p.evidence_captures.iter().map(|(_, b)| *b))
                .sum();
            assert_eq!(p.pending_evidence_bytes, expected_bytes);
            assert!(p.pending_evidence_bytes <= MAX_PENDING_OBSERVABILITY_BYTES);
        };

        // Stage 6 sessions x 5 MiB = 30 MiB (fits within 32 MiB cap), with sess-a at the front.
        for key in ["sess-a", "sess-b", "sess-c", "sess-d", "sess-e", "sess-f"] {
            record_snapshot(key, &format!("req-init-{key}"), 5 * 1024 * 1024);
            assert_invariants();
        }

        // Repeatedly update sess-a with 7 MiB (> remaining headroom), triggering eviction.
        // sess-a must move to the tail of snapshot_order instead of getting detached.
        for round in 1..=3 {
            record_snapshot("sess-a", &format!("req-update-{round}"), 7 * 1024 * 1024);
            assert_invariants();
            let p = store.pending.lock();
            assert_eq!(p.snapshot_order.back().map(String::as_str), Some("sess-a"));
            assert!(p.staged_snapshots.contains_key("sess-a"));
        }

        // Apply byte pressure with fresh sessions; sess-a must now be evictable.
        for idx in 0..8 {
            record_snapshot(
                &format!("sess-new-{idx}"),
                &format!("req-new-{idx}"),
                5 * 1024 * 1024,
            );
            assert_invariants();
        }

        let p = store.pending.lock();
        assert!(
            !p.staged_snapshots.contains_key("sess-a"),
            "sess-a must be evicted under subsequent byte pressure"
        );
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lifecycle_delta_excludes_api_direct_and_counts_free_billed_requests() {
        let api_direct = UsageLogRow {
            vm_id: Some("ep-openai-1".to_string()),
            via: Some("api-direct".to_string()),
            status: Some(200),
            created_at: "2026-12-29T10:00:00.000Z".to_string(),
            ..UsageLogRow::default()
        };
        assert!(
            CredentialLifecycleDelta::from_usage_log(&api_direct).is_none(),
            "api-direct endpoints must not pollute OAuth credential_lifecycles"
        );

        let free_ok = UsageLogRow {
            vm_id: Some("vm-01".to_string()),
            via: Some("crag".to_string()),
            status: Some(200),
            actual_cost: Some(0.0),
            total_cost: Some(0.0),
            created_at: "2026-12-29T10:01:00.000Z".to_string(),
            ..UsageLogRow::default()
        };
        let free_delta = CredentialLifecycleDelta::from_usage_log(&free_ok).unwrap();
        assert_eq!(free_delta.is_billed, Some(true));
        assert!(!free_delta.is_image_billed);

        let err_row = UsageLogRow {
            vm_id: Some("vm-01".to_string()),
            via: Some("crag".to_string()),
            status: Some(502),
            error_code: Some("upstream_error".to_string()),
            created_at: "2026-12-29T10:02:00.000Z".to_string(),
            ..UsageLogRow::default()
        };
        let err_delta =
            CredentialLifecycleDelta::from_usage_log_with_billing(&err_row, Some(false), false)
                .unwrap();
        assert_eq!(err_delta.is_billed, Some(false));

        let img_row = UsageLogRow {
            vm_id: Some("vm-01".to_string()),
            via: Some("codex-images".to_string()),
            status: Some(200),
            image_cost: Some(0.04),
            actual_cost: Some(0.04),
            created_at: "2026-12-29T10:03:00.000Z".to_string(),
            ..UsageLogRow::default()
        };
        let img_delta =
            CredentialLifecycleDelta::from_usage_log_with_billing(&img_row, Some(true), true)
                .unwrap();
        assert_eq!(img_delta.is_billed, Some(true));
        assert!(img_delta.is_image_billed);

        let mut map = BTreeMap::new();
        for d in [free_delta, err_delta, img_delta] {
            merge_raw_delta_into_map(&mut map, &HashMap::new(), d, 8);
        }
        let slot = map.get("vm-01").expect("vm-01 coalesced");
        assert_eq!(slot.requests, 3);
        assert_eq!(slot.billed_requests, 2);
        assert_eq!(slot.unbilled_requests, 1);
        assert_eq!(slot.image_billed_requests, 1);
        assert_eq!(
            slot.first_billed_at.as_deref(),
            Some("2026-12-29T10:01:00.000Z")
        );
        assert_eq!(
            slot.last_billed_at.as_deref(),
            Some("2026-12-29T10:03:00.000Z")
        );
    }
}
