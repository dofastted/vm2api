//! Slot inventory reconciler with risk-tiered drain & 2-scan confirmation
//! (`2.0.214-reconcile-drain/vm/slot-reconciler.mjs` + `slot-inventory-runner.mjs`).
//!
//! Safety posture (1:1 parity with `claudeify` production):
//! - Exact Node check classes:
//!   - `E1` (`db_row_without_file`): STRICTLY report-only (`fixable = false` ALWAYS). Never
//!     deleted by any automatic or explicit repair class.
//!   - `A1`: Stale proxy binding for a missing slot (split per `(proxy_id, vm_id)`). Reserves
//!     `retired_for` for the missing slot's account before unbinding, persisted to PG first.
//!   - `A2`: Local idle proxy egress (`host == "local"`, 0 bound slots, helper still running).
//!   - `A2_full`: Deleted-proxy egress residue (disabled in `claudeify` prod by default).
//!   - `B4`: Deferred remote slot teardown.
//!   - `C2`: Watchdog tracking a slot that no longer exists.
//!   - `D1`: Orphan child DB rows for non-Gemini slots that are gone AND NOT in `E1`.
//!   - `D3`: Stale `test_schedule` or `active_vm:<scope>` pointers for a missing slot.
//!   - `H1`: Slot archive exceeding cap or retention window (`prune_slot_archives`).
//! - Reads `settings['slot_lifecycle'].reconcile.autofix` dynamically (all OFF by default).
//! - Requires 2 consecutive scans separated by >= 10 minutes before confirming an anomaly.
//! - Enforces Node `scanUnsafe` guard: zero inventory (`total_slots == 0`) OR sudden >20%
//!   inventory drop (`total_slots < prev_total_slots * 0.8`) disables ALL fixes for the scan.
//! - Respects `SlotJudge::breaker_tripped()`.

use crate::slot_judge::SlotJudge;
use crate::store::SettingsStore;
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CONFIRM_AGE_MS: i64 = 10 * 60 * 1000;
pub const DRAIN_MAX_ROUNDS: usize = 30;
const HOUR_MS: i64 = 60 * 60 * 1000;

/// Exact set of Node autofixable check classes (`E1` is NEVER in this set).
pub const AUTOFIX_CLASSES: &[&str] = &["A1", "A2", "A2_full", "B4", "C2", "D1", "D3", "H1"];

/// All 8 Node autofix classes have full Rust scanner + repair implementations (`P1-3`).
/// `E1` remains strictly report-only and is refused on all repair paths.
pub const SUPPORTED_REPAIR_CLASSES: &[&str] = AUTOFIX_CLASSES;

/// Exact 6 child tables `removeVmFromDb` deletes for a slot ID (`slot-reconciler.mjs:47-54`);
/// `vms`, `accounts`, and `slot_identities` are NEVER deleted by `D1`.
pub const D1_FIX_TABLES: &[&str] = &[
    "vm_pool_members",
    "account_runtime",
    "sticky_sessions",
    "scheduler_node_penalties",
    "scheduler_sticky_bindings",
    "scheduler_pool_members",
];

/// Risk-tiered per-scan and per-hour limits (`slot-reconciler.mjs`).
pub fn class_limits(cls: &str) -> (usize, usize) {
    match cls {
        "A2" | "A2_full" | "C2" | "H1" => (100, 1000),
        "A1" | "B4" | "D1" | "D3" => (10, 60),
        _ => (10, 60),
    }
}

fn is_gemini_id(id: &str) -> bool {
    id.starts_with("gemini-") || id.starts_with("gemini:")
}

/// Exact Node `fixableItem(it, { dbRowIds })` predicate (`slot-reconciler.mjs:82-99`).
/// `E1` is strictly report-only, and `D1` is refused whenever `id` appears in `db_row_ids` (E1).
pub fn fixable_item(it: &Value, db_row_ids: &HashSet<String>) -> bool {
    let check = it.get("check").and_then(Value::as_str).unwrap_or("");
    let id = it.get("id").and_then(Value::as_str).unwrap_or("");
    let kind = it.get("kind").and_then(Value::as_str).unwrap_or("");
    match check {
        "A1" => {
            it.get("vm_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || it
                    .get("missing_vm_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
        }
        "A2" => !id.is_empty() && it.get("host").and_then(Value::as_str) == Some("local"),
        "A2_full" => !id.is_empty() && !kind.is_empty(),
        "B4" | "C2" | "H1" => !id.is_empty(),
        "D3" => {
            !id.is_empty()
                && (kind == "test_schedule"
                    || kind == "active_vm_file"
                    || kind == "active_vm_setting"
                    || kind.starts_with("active_vm:"))
        }
        "D1" => {
            let table = it.get("table").and_then(Value::as_str).unwrap_or("");
            let node_type_ok = match it.get("node_type").and_then(Value::as_str) {
                None | Some("") => true,
                Some("claude_vm" | "codex_vm") => true,
                Some(_) => false,
            };
            !id.is_empty()
                && D1_FIX_TABLES.contains(&table)
                && !is_gemini_id(id)
                && node_type_ok
                && !db_row_ids.contains(id)
        }
        // E1 and any unknown check are strictly report-only.
        _ => false,
    }
}

/// Exact Node `scanUnsafe(report, prev)` (`slot-reconciler.mjs:218-223`).
pub fn scan_unsafe_reason(
    total_slots: usize,
    prev_total_slots: Option<usize>,
) -> Option<&'static str> {
    if total_slots == 0 {
        return Some("no_slots_read");
    }
    if let Some(prev) = prev_total_slots
        && prev > 0
        && (total_slots as f64) < (prev as f64) * 0.8
    {
        return Some("slot_count_dropped");
    }
    None
}

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for inventory scan & single-item fixes.
#[async_trait]
pub trait SlotReconcileRuntime: Send + Sync {
    /// Scan files, PG rows, proxy pool bindings, egress, watchdog, and archive; return total
    /// slot count and raw anomaly items using exact Node check classes (`A1`, `A2`, `A2_full`,
    /// `B4`, `C2`, `D1`, `D3`, `E1`, `H1`). Must return `Err` if a required source could not be
    /// reliably read.
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String>;
    /// Apply one confirmed anomaly fix (`A1`, `A2`, `A2_full`, `B4`, `C2`, `D1`, `D3`, `H1`).
    /// Must NEVER delete PG rows for `E1`.
    async fn fix_item(&self, item: &Value) -> Result<Value, String>;
}

#[derive(Clone, Debug)]
struct PendingSeen {
    first_seen_ms: i64,
    scans: u32,
}

#[derive(Default)]
struct ReconcilerInner {
    last_report: Option<Value>,
    last_error: Option<String>,
    prev_total_slots: Option<usize>,
    pending: HashMap<String, PendingSeen>,
    hourly_fixes: HashMap<String, VecDeque<i64>>,
}

pub struct SlotReconciler {
    settings: Arc<dyn SettingsStore>,
    judge: Arc<SlotJudge>,
    runtime: Arc<dyn SlotReconcileRuntime>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    data_dir: Option<PathBuf>,
    running: AtomicBool,
    inner: Mutex<ReconcilerInner>,
}

impl SlotReconciler {
    pub fn new(
        settings: Arc<dyn SettingsStore>,
        judge: Arc<SlotJudge>,
        runtime: Arc<dyn SlotReconcileRuntime>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            settings,
            judge,
            runtime,
            clock,
            data_dir: None,
            running: AtomicBool::new(false),
            inner: Mutex::new(ReconcilerInner::default()),
        }
    }

    /// Attach `<data_dir>` so `read_last()` / `scan_once()` / `run_now()` share
    /// `<data_dir>/slot-inventory/last.json` across restarts and blue-green colors
    /// (matching Node `slot-inventory-runner.mjs`).
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    fn last_report_path(&self) -> Option<PathBuf> {
        self.data_dir
            .as_ref()
            .map(|d| d.join("slot-inventory").join("last.json"))
    }

    fn persist_last_report(&self, report: &Value) {
        let Some(path) = self.last_report_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(error = %e, "[slot-reconciler] failed to create slot-inventory dir");
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let Ok(bytes) = serde_json::to_vec(report) else {
            return;
        };
        let tmp = parent.join(format!("last.json.tmp.{}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, &bytes) {
            tracing::warn!(error = %e, "[slot-reconciler] failed to write last.json.tmp");
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(error = %e, "[slot-reconciler] failed to rename last.json");
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn read_last(&self) -> (Option<Value>, bool, Option<String>) {
        let (in_mem, last_err) = {
            let g = self.inner.lock();
            (g.last_report.clone(), g.last_error.clone())
        };
        let report = in_mem.or_else(|| {
            let path = self.last_report_path()?;
            let bytes = std::fs::read(&path).ok()?;
            serde_json::from_slice::<Value>(&bytes).ok()
        });
        (report, self.is_running(), last_err)
    }

    /// Read `settings['slot_lifecycle'].reconcile.autofix` map; defaults to all OFF.
    pub async fn autofix_flags(&self) -> HashMap<String, bool> {
        let mut out = HashMap::new();
        let cfg = self
            .settings
            .get("slot_lifecycle")
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        if let Some(map) = cfg.pointer("/reconcile/autofix").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(b) = v.as_bool() {
                    out.insert(k.clone(), b);
                }
            }
        }
        out
    }

    /// Exact Node `itemKey(it)` (`slot-reconciler.mjs:59-64`), extended with `setting_key` for
    /// PG-backed D3 items so multiple scoped `active_vm:*` settings targeting the same orphan slot
    /// never collide (`P1-4 / P1-9`).
    pub fn item_key(item: &Value) -> String {
        let check = item.get("check").and_then(Value::as_str).unwrap_or("");
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        if check == "A1" {
            let vm_id = item.get("vm_id").and_then(Value::as_str).unwrap_or("");
            return format!("A1|{id}|{vm_id}");
        }
        if check == "D3" {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let setting_key = item
                .get("setting_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !setting_key.is_empty() {
                return format!("D3|{id}|{kind}|{setting_key}");
            }
            return format!("D3|{id}|{kind}");
        }
        let extra = item
            .get("table")
            .or_else(|| item.get("kind"))
            .or_else(|| item.get("host"))
            .or_else(|| item.get("scope"))
            .and_then(Value::as_str)
            .unwrap_or("");
        format!("{check}|{id}|{extra}")
    }

    fn split_a1(items: Vec<Value>) -> Vec<Value> {
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            let is_a1 = it.get("check").and_then(Value::as_str) == Some("A1");
            let has_vm_id = it
                .get("vm_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if is_a1 && !has_vm_id {
                if let Some(arr) = it.get("missing_vm_ids").and_then(Value::as_array) {
                    if !arr.is_empty() {
                        for vm in arr {
                            let Some(vm_id) = vm.as_str() else { continue };
                            let mut cloned = it.clone();
                            if let Some(obj) = cloned.as_object_mut() {
                                obj.insert("vm_id".into(), json!(vm_id));
                                obj.insert("missing_vm_ids".into(), json!([vm_id]));
                            }
                            out.push(cloned);
                        }
                        continue;
                    }
                }
            }
            out.push(it);
        }
        out
    }

    fn hourly_remaining(&self, cls: &str, now_ms: i64) -> usize {
        let (_, per_hour) = class_limits(cls);
        let mut g = self.inner.lock();
        let q = g.hourly_fixes.entry(cls.to_owned()).or_default();
        let cutoff = now_ms - HOUR_MS;
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        per_hour.saturating_sub(q.len())
    }

    fn record_fix(&self, cls: &str, now_ms: i64) {
        let mut g = self.inner.lock();
        g.hourly_fixes
            .entry(cls.to_owned())
            .or_default()
            .push_back(now_ms);
    }

    /// Run a read-only inventory scan (updates 2-scan confirmations and `last_report`).
    pub async fn scan_once(&self) -> Result<Value, String> {
        let now = (self.clock)();
        let (total_slots, raw_items) = self.runtime.scan_inventory().await?;
        let raw_items = Self::split_a1(raw_items);

        let db_row_ids: HashSet<String> = raw_items
            .iter()
            .filter(|it| {
                it.get("check").and_then(Value::as_str) == Some("E1")
                    && it.get("kind").and_then(Value::as_str) == Some("db_row_without_file")
            })
            .filter_map(|it| it.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();

        let prev_total = self.inner.lock().prev_total_slots;
        let unsafe_reason = scan_unsafe_reason(total_slots, prev_total);
        let scan_unsafe = unsafe_reason.is_some();

        let mut seen_keys = HashSet::new();
        let mut enriched = Vec::with_capacity(raw_items.len());
        let mut summary: Map<String, Value> = Map::new();
        {
            let mut g = self.inner.lock();
            for mut item in raw_items {
                let key = Self::item_key(&item);
                seen_keys.insert(key.clone());
                let entry = g.pending.entry(key).or_insert(PendingSeen {
                    first_seen_ms: now,
                    scans: 0,
                });
                entry.scans = entry.scans.saturating_add(1);
                let confirmed = !scan_unsafe
                    && entry.scans >= 2
                    && (now - entry.first_seen_ms) >= CONFIRM_AGE_MS;
                let fixable = fixable_item(&item, &db_row_ids);
                if let Some(check) = item.get("check").and_then(Value::as_str) {
                    let c = summary.entry(check.to_owned()).or_insert_with(|| json!(0));
                    *c = json!(c.as_u64().unwrap_or(0) + 1);
                }
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("fixable".into(), json!(fixable));
                    obj.insert("confirmed".into(), json!(confirmed));
                    obj.insert("seen_count".into(), json!(entry.scans));
                    obj.insert("scans".into(), json!(entry.scans));
                    obj.insert(
                        "first_seen".into(),
                        json!(crate::jscompat_local::iso_from_ms(entry.first_seen_ms)),
                    );
                    obj.insert(
                        "first_seen_at".into(),
                        json!(crate::jscompat_local::iso_from_ms(entry.first_seen_ms)),
                    );
                }
                enriched.push(item);
            }
            g.pending.retain(|k, _| seen_keys.contains(k));
            // Only advance baseline when scan is sane (so a zero-slot glitch cannot reset the drop guard).
            if !scan_unsafe {
                g.prev_total_slots = Some(total_slots);
            }
        }

        let autofix = self.autofix_flags().await;
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let report = json!({
            "version": 2,
            "generated_at": now_iso,
            "at": now_iso,
            "totals": { "vms": total_slots },
            "total_slots": total_slots,
            "scan_unsafe": scan_unsafe,
            "scan_unsafe_reason": unsafe_reason,
            "summary": summary,
            "items": enriched,
            "reconcile": {
                "at": now_iso,
                "autofix": autofix,
                "breaker_tripped": self.judge.breaker_tripped(),
                "fixed": 0,
                "failed": 0,
                "rounds": 0,
            }
        });
        {
            let mut g = self.inner.lock();
            g.last_report = Some(report.clone());
            g.last_error = None;
        }
        self.persist_last_report(&report);
        Ok(report)
    }

    /// Run a scan + bounded autofix (background leader tick) or explicit drain (`explicit_classes`).
    pub async fn run_now(&self, explicit_classes: Option<Vec<String>>) -> Result<Value, String> {
        if self.running.swap(true, Ordering::AcqRel) {
            return Err("reconciler_already_running".into());
        }
        // P1-2: RAII guard ensures `running` is ALWAYS cleared on normal return, error return,
        // future cancellation, or panic unwind so the reconciler can never wedge.
        struct RunningGuard<'a>(&'a AtomicBool);
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = RunningGuard(&self.running);
        let res = self.run_inner(explicit_classes).await;
        if let Err(ref e) = res {
            tracing::warn!(error = %e, "[slot-reconciler] run failed");
            self.inner.lock().last_error = Some(sanitize_error_for_http(e));
        }
        res
    }

    async fn run_inner(&self, explicit_classes: Option<Vec<String>>) -> Result<Value, String> {
        let is_explicit = explicit_classes.is_some();
        let allowed_classes: HashSet<String> = match explicit_classes {
            Some(list) => list
                .into_iter()
                .filter(|c| AUTOFIX_CLASSES.contains(&c.as_str()))
                .collect(),
            None => self
                .autofix_flags()
                .await
                .into_iter()
                .filter(|(k, enabled)| *enabled && AUTOFIX_CLASSES.contains(&k.as_str()))
                .map(|(k, _)| k)
                .collect(),
        };

        let max_rounds = if is_explicit { DRAIN_MAX_ROUNDS } else { 1 };
        let mut total_fixed = 0usize;
        let mut total_failed = 0usize;
        let mut total_skipped = 0usize;
        let mut skipped_pending_by_check: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut unlink_errors_by_check: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut skipped_errors_by_check: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        let mut rounds = 0usize;
        let mut by_class: Map<String, Value> = Map::new();
        let mut last_report = self.scan_once().await?;

        if allowed_classes.is_empty() || self.judge.breaker_tripped() {
            return Ok(last_report);
        }

        for round in 0..max_rounds {
            if self.judge.breaker_tripped() {
                break;
            }
            if round > 0 {
                last_report = self.scan_once().await?;
            }
            if last_report
                .get("scan_unsafe")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                break;
            }
            let items = last_report
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let db_row_ids: HashSet<String> = items
                .iter()
                .filter(|it| {
                    it.get("check").and_then(Value::as_str) == Some("E1")
                        && it.get("kind").and_then(Value::as_str) == Some("db_row_without_file")
                })
                .filter_map(|it| it.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();

            let mut fixed_this_round = 0usize;
            let mut per_class_scan: HashMap<String, usize> = HashMap::new();
            let now = (self.clock)();

            for item in &items {
                let check = item
                    .get("check")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !allowed_classes.contains(&check) {
                    continue;
                }
                if !fixable_item(item, &db_row_ids) {
                    continue;
                }
                let confirmed = item
                    .get("confirmed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !confirmed {
                    continue;
                }
                let (per_scan, _) = class_limits(&check);
                let used_scan = per_class_scan.get(&check).copied().unwrap_or(0);
                if used_scan >= per_scan || self.hourly_remaining(&check, now) == 0 {
                    continue;
                }
                *per_class_scan.entry(check.clone()).or_insert(0) += 1;
                match self.runtime.fix_item(item).await {
                    Ok(res) => {
                        let did_fix = res.get("fixed").and_then(Value::as_bool).unwrap_or(true);
                        if let Some(n) = res.get("skipped_pending").and_then(Value::as_u64) {
                            skipped_pending_by_check.insert(check.clone(), n as usize);
                        }
                        if res.get("unlink_errors").is_some() || res.get("skipped_errors").is_some()
                        {
                            // P2-1 (N3): Replace per-check latest error state together so
                            // `unlink_errors` and `skipped_errors` always agree across rounds
                            // (if archive B fails in round 1 and succeeds in round 2, BOTH clear;
                            // if B fails in both rounds, BOTH report deduplicated count 1).
                            let mut round_errs = Vec::new();
                            if let Some(errs) = res.get("skipped_errors").and_then(Value::as_array)
                            {
                                for e in errs.iter().filter_map(Value::as_str) {
                                    let safe = sanitize_error_for_http(e);
                                    if !round_errs.contains(&safe) {
                                        round_errs.push(safe);
                                    }
                                }
                            }
                            let unlink_from_errs = round_errs
                                .iter()
                                .filter(|e| e.starts_with("archive_remove_failed:"))
                                .count();
                            let unlink_count = res
                                .get("unlink_errors")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize)
                                .unwrap_or(unlink_from_errs);
                            let effective_unlink = if unlink_from_errs > 0 {
                                unlink_from_errs
                            } else {
                                unlink_count
                            };
                            unlink_errors_by_check.insert(check.clone(), effective_unlink);
                            skipped_errors_by_check.insert(check.clone(), round_errs);
                        }
                        if did_fix {
                            self.record_fix(&check, now);
                            fixed_this_round += 1;
                            total_fixed += 1;
                            let c = by_class.entry(check).or_insert_with(|| json!(0));
                            *c = json!(c.as_u64().unwrap_or(0) + 1);
                        } else {
                            total_skipped += 1;
                        }
                    }
                    Err(e) => {
                        total_failed += 1;
                        tracing::warn!(check = %check, error = %e, "[slot-reconciler] fix failed");
                    }
                }
            }
            rounds += 1;
            if fixed_this_round == 0 {
                break;
            }
        }

        let total_skipped_pending: usize = skipped_pending_by_check.values().sum();
        let total_unlink_errors: usize = unlink_errors_by_check.values().sum();
        let mut skipped_errors: Vec<String> = Vec::new();
        for errs in skipped_errors_by_check.values() {
            for e in errs {
                if !skipped_errors.contains(e) {
                    skipped_errors.push(e.clone());
                }
            }
        }
        if let Some(rec) = last_report
            .get_mut("reconcile")
            .and_then(Value::as_object_mut)
        {
            rec.insert("fixed".into(), json!(total_fixed));
            rec.insert("failed".into(), json!(total_failed));
            rec.insert("skipped".into(), json!(total_skipped));
            rec.insert("skipped_pending".into(), json!(total_skipped_pending));
            rec.insert("unlink_errors".into(), json!(total_unlink_errors));
            rec.insert(
                "error_count".into(),
                json!(total_failed + skipped_errors.len()),
            );
            rec.insert("skipped_errors".into(), json!(skipped_errors));
            rec.insert("rounds".into(), json!(rounds));
            rec.insert("by_class".into(), Value::Object(by_class));
        }
        self.inner.lock().last_report = Some(last_report.clone());
        self.persist_last_report(&last_report);
        Ok(last_report)
    }
}

/// Sanitize a reconciler/archive error string for HTTP responses so internal filesystem paths
/// are NEVER leaked to API clients (`P2-2`). Preserves clean `code` or `code:archive_id` tokens.
pub(crate) fn sanitize_error_for_http(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "reconcile_error".into();
    }
    let is_safe_tok = |s: &str| {
        !s.is_empty()
            && !s.contains('/')
            && !s.contains('\\')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    };
    if is_safe_tok(trimmed) {
        return trimmed.to_owned();
    }
    if let Some(head) = trimmed
        .split(|c: char| c.is_whitespace() || c == ':')
        .next()
        && is_safe_tok(head)
    {
        return head.to_owned();
    }
    "reconcile_error".into()
}

#[cfg(test)]
mod p1_4_d3_reconciler_tests {
    use super::*;
    use crate::slot_judge::SlotJudgeRuntime;
    use crate::store::MemorySettings;
    use std::sync::atomic::AtomicI64;

    struct NoopJudgeRt;
    #[async_trait]
    impl SlotJudgeRuntime for NoopJudgeRt {
        async fn live_nodes(&self) -> HashMap<String, Value> {
            HashMap::new()
        }
        async fn unrest_node(&self, _vm_id: &str) {}
        async fn probe_slot(&self, _vm_id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn refresh_slot(&self, _vm_id: &str) -> Value {
            json!({ "ok": true })
        }
        async fn record_event(&self, _event: Value) {}
    }

    struct D3ScanFixRuntime {
        fixed: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl SlotReconcileRuntime for D3ScanFixRuntime {
        async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
            let done = self.fixed.lock();
            let mut items = Vec::new();
            let all = vec![
                json!({
                    "check": "D3",
                    "id": "vm-orphan-1",
                    "source": "file",
                    "kind": "active_vm_file",
                }),
                json!({
                    "check": "D3",
                    "id": "vm-orphan-1",
                    "source": "pg_setting",
                    "kind": "active_vm_setting",
                    "setting_key": "active_vm:default",
                    "raw_value": "\"vm-orphan-1\"",
                }),
                json!({
                    "check": "D3",
                    "id": "vm-orphan-1",
                    "source": "pg_setting",
                    "kind": "active_vm_setting",
                    "setting_key": "active_vm:u2",
                    "raw_value": "{\"active_vm\":\"vm-orphan-1\"}",
                }),
            ];
            for it in all {
                let k = SlotReconciler::item_key(&it);
                if !done.iter().any(|f| SlotReconciler::item_key(f) == k) {
                    items.push(it);
                }
            }
            Ok((5, items))
        }

        async fn fix_item(&self, item: &Value) -> Result<Value, String> {
            self.fixed.lock().push(item.clone());
            Ok(json!({ "fixed": true }))
        }
    }

    #[tokio::test]
    async fn p1_4_d3_scan_through_repair_executes_file_and_multi_setting_items() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconciler-p14-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc,
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));
        let rt = Arc::new(D3ScanFixRuntime {
            fixed: Mutex::new(Vec::new()),
        });
        let clock = Arc::new(AtomicI64::new(1_750_000_000_000));
        let clock_ref = Arc::clone(&clock);
        let rec = SlotReconciler::new(
            settings,
            judge,
            rt.clone(),
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );

        let r1 = rec.scan_once().await.expect("scan 1");
        assert_eq!(r1["items"].as_array().unwrap().len(), 3);
        assert!(
            r1["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|it| it["fixable"] == json!(true)),
            "all 3 emitted D3 items (active_vm_file + 2 active_vm_setting) must be fixable"
        );

        // Advance past CONFIRM_AGE_MS (10 min) and run explicit D3 drain -> all 3 items execute!
        clock.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r2 = rec
            .run_now(Some(vec!["D3".to_owned()]))
            .await
            .expect("run D3 repair");
        assert_eq!(r2["reconcile"]["fixed"], json!(3));
        let fixed = rt.fixed.lock().clone();
        assert_eq!(fixed.len(), 3);
        assert!(fixed.iter().any(|it| it["kind"] == json!("active_vm_file")));
        assert!(
            fixed
                .iter()
                .any(|it| it["setting_key"] == json!("active_vm:default"))
        );
        assert!(
            fixed
                .iter()
                .any(|it| it["setting_key"] == json!("active_vm:u2"))
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_2_h1_reconcile_reports_skipped_and_errors_when_zero_archives_pruned() {
        struct H1SkippedRuntime {
            archive_root: std::path::PathBuf,
        }
        #[async_trait]
        impl SlotReconcileRuntime for H1SkippedRuntime {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                Ok((
                    1,
                    vec![json!({
                        "check": "H1",
                        "id": "archive",
                        "expired": 1,
                        "detail": "slot archive exceeds cap or retention window"
                    })],
                ))
            }
            async fn fix_item(&self, item: &Value) -> Result<Value, String> {
                if item.get("check").and_then(Value::as_str) == Some("H1") {
                    let rep = crate::slot_archive::prune_slot_archives_checked(
                        &self.archive_root,
                        1_800_000_000_000,
                        1,
                        0,
                    );
                    let fixed = rep.removed > 0;
                    return Ok(json!({
                        "fixed": fixed,
                        "skipped": !fixed,
                        "check": "H1",
                        "pruned": [rep.removed, rep.freed],
                        "skipped_pending": rep.skipped_pending,
                        "unlink_errors": rep.unlink_errors,
                        "skipped_errors": rep.skipped_errors,
                    }));
                }
                Ok(json!({ "fixed": false, "skipped": true }))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-h1-p22-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let corrupt = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-h1-corrupt" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-h1-corrupt" } }),
            None,
            &json!({ "run_id": "run-h1" }),
            false,
            1_577_836_800_000,
        )
        .unwrap();
        std::fs::write(corrupt.dir.join("record.json"), b"{corrupt").unwrap();

        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc,
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));
        let rt = Arc::new(H1SkippedRuntime {
            archive_root: crate::slot_archive::slot_archive_root(&tmp),
        });
        let clock = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock_ref = Arc::clone(&clock);
        let rec = SlotReconciler::new(
            settings,
            judge,
            rt,
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );
        let _ = rec.scan_once().await.unwrap();
        clock.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r = rec.run_now(Some(vec!["H1".to_owned()])).await.unwrap();
        assert_eq!(
            r["reconcile"]["fixed"],
            json!(0),
            "P2-2: zero pruned archives must NOT be counted as fixed: {r}"
        );
        assert_eq!(r["reconcile"]["skipped"], json!(1));
        assert!(
            r["reconcile"]["error_count"].as_u64().unwrap_or(0) >= 1,
            "P2-2: unreadable archive error must be surfaced in error_count: {r}"
        );
        assert_eq!(
            r["reconcile"]["rounds"],
            json!(1),
            "P2-2: reconciler must stop after 1 round when 0 items were fixed"
        );
        assert!(corrupt.dir.exists());
        // Round 11 P2-2: H1 reconciliation report MUST NEVER leak internal filesystem paths!
        let report_json = serde_json::to_string(&r).unwrap();
        let tmp_str = tmp.to_string_lossy().to_string();
        assert!(
            !report_json.contains(&tmp_str),
            "Round 11 P2-2: H1 reconcile response leaked internal path {tmp_str}: {report_json}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_1_h1_reconcile_preserves_skipped_pending_and_unlink_errors() {
        struct H1MixedRuntime {
            archive_root: std::path::PathBuf,
            inject_unlink_err: bool,
        }
        #[async_trait]
        impl SlotReconcileRuntime for H1MixedRuntime {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                Ok((
                    1,
                    vec![json!({
                        "check": "H1",
                        "id": "archive",
                        "expired": 1,
                        "detail": "slot archive exceeds cap or retention window"
                    })],
                ))
            }
            async fn fix_item(&self, item: &Value) -> Result<Value, String> {
                if item.get("check").and_then(Value::as_str) == Some("H1") {
                    let mut rep = crate::slot_archive::prune_slot_archives_checked(
                        &self.archive_root,
                        1_800_000_000_000,
                        1,
                        0,
                    );
                    if self.inject_unlink_err {
                        rep.unlink_errors += 1;
                        rep.skipped_errors
                            .push("archive_remove_failed:vm-ro-1577836800000".into());
                    }
                    let fixed = rep.removed > 0;
                    return Ok(json!({
                        "fixed": fixed,
                        "skipped": !fixed,
                        "check": "H1",
                        "pruned": [rep.removed, rep.freed],
                        "skipped_pending": rep.skipped_pending,
                        "unlink_errors": rep.unlink_errors,
                        "skipped_errors": rep.skipped_errors,
                    }));
                }
                Ok(json!({ "fixed": false, "skipped": true }))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-h1-p21-mixed-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let old_ts = 1_577_836_800_000i64;
        // 1 prunable archive + 2 pending B4 archives!
        let prunable = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-h1-ok" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-h1-ok" } }),
            None,
            &json!({ "run_id": "run-ok" }),
            false,
            old_ts,
        )
        .unwrap();
        let pend1 = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-h1-pend1", "node_id": "n1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-h1-pend1" } }),
            None,
            &json!({ "run_id": "run-p1", "deferred_remote": { "node_id": "n1" } }),
            false,
            old_ts,
        )
        .unwrap();
        let pend2 = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-h1-pend2", "node_id": "n2" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-h1-pend2" } }),
            None,
            &json!({ "run_id": "run-p2", "deferred_remote": { "node_id": "n2" } }),
            false,
            old_ts,
        )
        .unwrap();

        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc.clone(),
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));
        let clock = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock_ref = Arc::clone(&clock);
        let rec = SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(H1MixedRuntime {
                archive_root: crate::slot_archive::slot_archive_root(&tmp),
                inject_unlink_err: false,
            }),
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );
        let _ = rec.scan_once().await.unwrap();
        clock.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r = rec.run_now(Some(vec!["H1".to_owned()])).await.unwrap();
        assert_eq!(r["reconcile"]["fixed"], json!(1), "1 prunable pass fixed");
        assert_eq!(
            r["reconcile"]["skipped_pending"],
            json!(2),
            "Round 11 P2-1: mixed pass must preserve exact skipped_pending=2 without double counting: {r}"
        );
        assert_eq!(r["reconcile"]["unlink_errors"], json!(0));
        assert!(!prunable.dir.exists());
        assert!(pend1.dir.exists() && pend2.dir.exists());

        // Case 2: Unlink failure surfaced in `unlink_errors` + `error_count` + sanitized `skipped_errors`!
        let clock2 = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock2_ref = Arc::clone(&clock2);
        let rec2 = SlotReconciler::new(
            settings,
            judge,
            Arc::new(H1MixedRuntime {
                archive_root: crate::slot_archive::slot_archive_root(&tmp),
                inject_unlink_err: true,
            }),
            Arc::new(move || clock2_ref.load(Ordering::Acquire)),
        );
        let _ = rec2.scan_once().await.unwrap();
        clock2.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r2 = rec2.run_now(Some(vec!["H1".to_owned()])).await.unwrap();
        assert_eq!(r2["reconcile"]["fixed"], json!(0));
        assert_eq!(r2["reconcile"]["skipped"], json!(1));
        assert_eq!(r2["reconcile"]["skipped_pending"], json!(2));
        assert_eq!(r2["reconcile"]["unlink_errors"], json!(1));
        assert_eq!(r2["reconcile"]["error_count"], json!(1));
        assert_eq!(
            r2["reconcile"]["skipped_errors"],
            json!(["archive_remove_failed:vm-ro-1577836800000"])
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_2_non_ascii_archive_and_reconciler_raii_running_guard() {
        use std::sync::atomic::AtomicBool as StdAtomicBool;

        struct PanicOnceRuntime {
            archive_root: std::path::PathBuf,
            panic_first: StdAtomicBool,
        }
        #[async_trait]
        impl SlotReconcileRuntime for PanicOnceRuntime {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                if self.panic_first.swap(false, Ordering::AcqRel) {
                    panic!("simulated unwind during scan_inventory");
                }
                let entries =
                    crate::slot_archive::list_slot_archive_records(&self.archive_root, true, 0);
                Ok((
                    entries.len(),
                    vec![json!({
                        "check": "H1",
                        "id": "archive",
                        "expired": entries.len(),
                        "detail": "slot archive exceeds cap or retention window"
                    })],
                ))
            }
            async fn fix_item(&self, _item: &Value) -> Result<Value, String> {
                let rep = crate::slot_archive::prune_slot_archives_checked(
                    &self.archive_root,
                    1_800_000_000_000,
                    1,
                    0,
                );
                let fixed = rep.removed > 0;
                Ok(json!({
                    "fixed": fixed,
                    "skipped": !fixed,
                    "check": "H1",
                    "pruned": [rep.removed, rep.freed],
                    "skipped_pending": rep.skipped_pending,
                    "unlink_errors": rep.unlink_errors,
                    "skipped_errors": rep.skipped_errors,
                }))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-p12-raii-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let old_ts = 1_577_836_800_000i64;
        // Seed archives containing non-ASCII date strings (`"2026-01-01T12:3é"`).
        let a1 = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-nonascii-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-nonascii-1" } }),
            None,
            &json!({ "run_id": "r1" }),
            false,
            old_ts,
        )
        .unwrap();
        std::fs::write(
            a1.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-nonascii-1",
                "retired_at": "2026-01-01T12:3é"
            }))
            .unwrap(),
        )
        .unwrap();
        let a2 = crate::slot_archive::archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-nonascii-2", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-nonascii-2" } }),
            None,
            &json!({ "run_id": "r2" }),
            false,
            old_ts,
        )
        .unwrap();
        std::fs::write(
            a2.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-nonascii-2",
                "retired_at_ms": old_ts,
                "deferred_remote": {
                    "node_id": "node-1",
                    "cleared_at": "2026-01-01T12:3é"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc,
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));
        let clock = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock_ref = Arc::clone(&clock);
        let rec = Arc::new(SlotReconciler::new(
            settings,
            judge,
            Arc::new(PanicOnceRuntime {
                archive_root: crate::slot_archive::slot_archive_root(&tmp),
                panic_first: StdAtomicBool::new(true),
            }),
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        ));

        // 1. Spawn a panicking `run_now` -> RAII Drop guard MUST clear `running = false`!
        let rec_clone = Arc::clone(&rec);
        let join =
            tokio::spawn(async move { rec_clone.run_now(Some(vec!["H1".into()])).await }).await;
        assert!(join.is_err(), "expected simulated panic");

        // 2. Subsequent scan & `run_now` MUST succeed (no `reconciler_already_running`) and
        //    handle non-ASCII timestamps without panicking!
        let _ = rec.scan_once().await.unwrap();
        clock.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let rep = rec
            .run_now(Some(vec!["H1".into()]))
            .await
            .expect("P1-2: RAII guard must allow subsequent run_now after unwind");
        assert_eq!(rep["reconcile"]["fixed"], json!(0));
        assert_eq!(rep["reconcile"]["error_count"], json!(2));
        assert!(a1.dir.exists() && a2.dir.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_1_h1_cross_round_deduplication_unlink_errors_and_skipped_errors_agree() {
        use std::sync::atomic::AtomicUsize;

        struct MultiRoundH1Runtime {
            /// Sequence of `(fixed, unlink_errors, skipped_errors)` returned per H1 call.
            rounds: Vec<(bool, usize, Vec<&'static str>)>,
            idx: AtomicUsize,
        }
        #[async_trait]
        impl SlotReconcileRuntime for MultiRoundH1Runtime {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                let i = self.idx.load(Ordering::Acquire);
                if i >= self.rounds.len() {
                    return Ok((1, Vec::new()));
                }
                Ok((
                    1,
                    vec![json!({
                        "check": "H1",
                        "id": "archive",
                        "expired": 1,
                        "detail": "slot archive exceeds cap or retention window"
                    })],
                ))
            }
            async fn fix_item(&self, _item: &Value) -> Result<Value, String> {
                let i = self.idx.fetch_add(1, Ordering::AcqRel);
                let (fixed, unlink_errs, ref errs) = self.rounds[i];
                Ok(json!({
                    "fixed": fixed,
                    "skipped": !fixed,
                    "check": "H1",
                    "skipped_pending": 0,
                    "unlink_errors": unlink_errs,
                    "skipped_errors": errs,
                }))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-p21-xround-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc,
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));

        // Case [1, 0]: Archive B fails unlink in round 1 (`fixed=true` for A), then succeeds in
        // round 2 (`fixed=true` for B, `unlink_errors=0`, `skipped_errors=[]`).
        // Both `unlink_errors` and `skipped_errors` MUST clear consistently to 0 / []!
        let clock1 = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock1_ref = Arc::clone(&clock1);
        let rec1 = SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(MultiRoundH1Runtime {
                rounds: vec![
                    (true, 1, vec!["archive_remove_failed:vm-B-1000"]),
                    (true, 0, vec![]),
                ],
                idx: AtomicUsize::new(0),
            }),
            Arc::new(move || clock1_ref.load(Ordering::Acquire)),
        );
        let _ = rec1.scan_once().await.unwrap();
        clock1.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r_resolved = rec1.run_now(Some(vec!["H1".into()])).await.unwrap();
        assert_eq!(r_resolved["reconcile"]["fixed"], json!(2));
        assert_eq!(
            r_resolved["reconcile"]["unlink_errors"],
            json!(0),
            "Round 12 P2-1 [1,0]: resolved unlink error must be 0: {r_resolved}"
        );
        assert_eq!(
            r_resolved["reconcile"]["skipped_errors"],
            json!([]),
            "Round 12 P2-1 [1,0]: resolved skipped_errors must agree with unlink_errors=0: {r_resolved}"
        );
        assert_eq!(r_resolved["reconcile"]["error_count"], json!(0));

        // Case [1, 1]: Archive B fails unlink in BOTH rounds -> deduplicated consistently to 1!
        let clock2 = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock2_ref = Arc::clone(&clock2);
        let rec2 = SlotReconciler::new(
            settings,
            judge,
            Arc::new(MultiRoundH1Runtime {
                rounds: vec![
                    (true, 1, vec!["archive_remove_failed:vm-B-1000"]),
                    (false, 1, vec!["archive_remove_failed:vm-B-1000"]),
                ],
                idx: AtomicUsize::new(0),
            }),
            Arc::new(move || clock2_ref.load(Ordering::Acquire)),
        );
        let _ = rec2.scan_once().await.unwrap();
        clock2.fetch_add(CONFIRM_AGE_MS + 1_000, Ordering::AcqRel);
        let r_persist = rec2.run_now(Some(vec!["H1".into()])).await.unwrap();
        assert_eq!(r_persist["reconcile"]["fixed"], json!(1));
        assert_eq!(r_persist["reconcile"]["skipped"], json!(1));
        assert_eq!(r_persist["reconcile"]["unlink_errors"], json!(1));
        assert_eq!(
            r_persist["reconcile"]["skipped_errors"],
            json!(["archive_remove_failed:vm-B-1000"])
        );
        assert_eq!(r_persist["reconcile"]["error_count"], json!(1));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
