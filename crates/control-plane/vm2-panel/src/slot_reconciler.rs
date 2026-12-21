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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const CONFIRM_AGE_MS: i64 = 10 * 60 * 1000;
pub const DRAIN_MAX_ROUNDS: usize = 30;
const HOUR_MS: i64 = 60 * 60 * 1000;
const MAX_LAST_REPORT_BYTES: u64 = 4 * 1024 * 1024;

static LAST_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct RunningGuard(Arc<AtomicUsize>);

impl RunningGuard {
    fn acquire(running: &Arc<AtomicUsize>) -> Result<Self, String> {
        running
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "reconciler_already_running".to_owned())?;
        Ok(Self(running.clone()))
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Validate that a JSON payload loaded from `<data_dir>/slot-inventory/last.json` matches the
/// slot inventory report contract (both Node `slot-inventory-runner.mjs` and Rust `scan_once`).
/// Rejects arbitrary non-report JSON objects so untrusted/unexpected files are never surfaced.
fn is_valid_inventory_report(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    let version_ok = obj
        .get("version")
        .and_then(Value::as_u64)
        .is_some_and(|n| n >= 1);
    let generated_ok = obj
        .get("generated_at")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let totals_ok = obj.get("totals").is_some_and(Value::is_object);
    let items_ok = obj.get("items").is_some_and(Value::is_array);
    version_ok && generated_ok && totals_ok && items_ok
}

#[cfg(unix)]
mod safe_inventory_io {
    use super::*;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn cstr_path(p: &Path) -> std::io::Result<CString> {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul byte in path"))
    }

    fn cstr_name(name: &str) -> std::io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul byte in name"))
    }

    /// Open `<data_dir>/slot-inventory` without following symlinks on either `data_dir` or
    /// `slot-inventory`. When `create` is true, creates `slot-inventory` via `mkdirat` and sets
    /// mode `0700` via `fchmod` on the verified directory FD (never path-based `chmod`).
    fn open_inventory_dir_with(
        data_dir: &Path,
        create: bool,
        fchmod_fn: &dyn Fn(libc::c_int, libc::mode_t) -> std::io::Result<()>,
    ) -> std::io::Result<OwnedFd> {
        let data_c = cstr_path(data_dir)?;
        let data_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `data_c` is a valid NUL-terminated path and flags do not require a mode arg.
        let data_raw = unsafe { libc::open(data_c.as_ptr(), data_flags) };
        if data_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `data_raw` is a freshly opened valid FD owned exclusively here.
        let data_fd = unsafe { OwnedFd::from_raw_fd(data_raw) };

        let inv_name = cstr_name("slot-inventory")?;
        if create {
            // SAFETY: `data_fd` is a valid directory FD and `inv_name` is a single component.
            let mk = unsafe {
                libc::mkdirat(
                    data_fd.as_raw_fd(),
                    inv_name.as_ptr(),
                    0o700 as libc::mode_t,
                )
            };
            if mk < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
        }

        // SAFETY: `data_fd` is a valid directory FD; `O_NOFOLLOW | O_DIRECTORY` refuses symlinks.
        let dir_raw = unsafe { libc::openat(data_fd.as_raw_fd(), inv_name.as_ptr(), data_flags) };
        if dir_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `dir_raw` is a freshly opened valid FD owned exclusively here.
        let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is a valid open FD.
        if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut st) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "slot-inventory is not a directory",
            ));
        }
        if create {
            // P1-3: Propagate directory permission tightening failure instead of publishing
            // into a directory whose permissions could not be locked to 0700.
            fchmod_fn(dir_fd.as_raw_fd(), 0o700 as libc::mode_t)?;
        }
        Ok(dir_fd)
    }

    fn real_fchmod(fd: libc::c_int, mode: libc::mode_t) -> std::io::Result<()> {
        // SAFETY: caller passes a verified open FD.
        if unsafe { libc::fchmod(fd, mode) } < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn real_fstatat(
        dir_fd: libc::c_int,
        name: *const libc::c_char,
        st: *mut libc::stat,
    ) -> std::io::Result<()> {
        // SAFETY: `dir_fd` is a verified directory FD and `AT_SYMLINK_NOFOLLOW` inspects the entry itself.
        if unsafe { libc::fstatat(dir_fd, name, st, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(super) fn read_last_json(data_dir: &Path) -> Option<Value> {
        let dir_fd = open_inventory_dir_with(data_dir, false, &real_fchmod).ok()?;
        let name = cstr_name("last.json").ok()?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `dir_fd` is a verified directory FD; `O_NOFOLLOW | O_NONBLOCK` prevents
        // following symlinks or blocking on a FIFO.
        let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), name.as_ptr(), flags) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a freshly opened FD owned exclusively by `file`.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_LAST_REPORT_BYTES {
            return None;
        }
        let mut buf = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
        file.take(MAX_LAST_REPORT_BYTES + 1)
            .read_to_end(&mut buf)
            .ok()?;
        if (buf.len() as u64) > MAX_LAST_REPORT_BYTES {
            return None;
        }
        let val = serde_json::from_slice::<Value>(&buf).ok()?;
        is_valid_inventory_report(&val).then_some(val)
    }

    pub(super) fn write_last_json(
        data_dir: &Path,
        bytes: &[u8],
        leader_check: &dyn Fn() -> bool,
    ) -> std::io::Result<()> {
        write_last_json_with(data_dir, bytes, leader_check, &real_fchmod, &real_fstatat)
    }

    pub(super) fn write_last_json_with(
        data_dir: &Path,
        bytes: &[u8],
        leader_check: &dyn Fn() -> bool,
        fchmod_fn: &dyn Fn(libc::c_int, libc::mode_t) -> std::io::Result<()>,
        fstatat_fn: &dyn Fn(
            libc::c_int,
            *const libc::c_char,
            *mut libc::stat,
        ) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if !leader_check() {
            return Ok(());
        }
        let dir_fd = open_inventory_dir_with(data_dir, true, fchmod_fn)?;
        let target = cstr_name("last.json")?;

        // Refuse to replace or touch an existing non-regular entry (symlink, FIFO, dir) at
        // `last.json`, and allow ONLY `ENOENT` for a missing target (`P1-3`).
        let mut target_st: libc::stat = unsafe { std::mem::zeroed() };
        match fstatat_fn(dir_fd.as_raw_fd(), target.as_ptr(), &mut target_st) {
            Ok(()) => {
                if (target_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "refusing to overwrite non-regular last.json",
                    ));
                }
            }
            Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {}
            Err(err) => return Err(err),
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = LAST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".last.json.tmp.{}.{}.{}", std::process::id(), nanos, seq);
        let tmp_c = cstr_name(&tmp_name)?;

        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `dir_fd` is a verified directory FD; `O_CREAT | O_EXCL | O_NOFOLLOW` guarantees
        // exclusive creation of a brand-new regular file without following any symlink.
        let tmp_raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                tmp_c.as_ptr(),
                flags,
                0o600 as libc::c_uint,
            )
        };
        if tmp_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `tmp_raw` is a freshly created FD owned exclusively by `tmp_file`.
        let mut tmp_file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(tmp_raw) });
        let write_res = (|| -> std::io::Result<()> {
            // P1-3: Propagate temp-file chmod failure and unlink temp file without publishing.
            fchmod_fn(tmp_file.as_raw_fd(), 0o600 as libc::mode_t)?;
            tmp_file.write_all(bytes)?;
            tmp_file.sync_all()?;
            Ok(())
        })();
        drop(tmp_file);
        if let Err(e) = write_res {
            // SAFETY: best-effort cleanup of our own unique temp file inside `dir_fd`.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0);
            }
            return Err(e);
        }

        // Re-check leadership fence immediately before atomic publication so a color demoted
        // mid-scan NEVER overwrites the new Leader's `last.json`.
        if !leader_check() {
            // SAFETY: discard temp file without publishing after demotion.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0);
            }
            return Ok(());
        }

        // SAFETY: both entries are single filenames anchored in verified `dir_fd`.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                tmp_c.as_ptr(),
                dir_fd.as_raw_fd(),
                target.as_ptr(),
            )
        } < 0
        {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0);
            }
            return Err(err);
        }
        Ok(())
    }
}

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

/// Node `last.json` key order: the 9 `buildInventory` keys, `root`, `collect_errors`,
/// `duration_ms`, then `reconcile`. Missing CLI keys default to `null` / `{}`.
fn node_report_order(report: Value, reconcile: Value) -> Value {
    const KEYS: [&str; 12] = [
        "version",
        "generated_at",
        "totals",
        "coverage",
        "not_covered",
        "summary",
        "dead_by_class",
        "items",
        "dead",
        "root",
        "collect_errors",
        "duration_ms",
    ];
    let mut src = match report {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    let mut out = Map::new();
    for k in KEYS {
        let v = src.remove(k).unwrap_or_else(|| match k {
            "collect_errors" | "coverage" | "not_covered" | "summary" | "dead_by_class" => {
                json!({})
            }
            "items" | "dead" => json!([]),
            _ => Value::Null,
        });
        out.insert(k.to_owned(), v);
    }
    out.insert("reconcile".into(), reconcile);
    Value::Object(out)
}

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for inventory scan & single-item fixes.
#[async_trait]
pub trait SlotReconcileRuntime: Send + Sync {
    /// Scan files, PG rows, proxy pool bindings, egress, watchdog, and archive; return total
    /// slot count and raw anomaly items using exact Node check classes (`A1`, `A2`, `A2_full`,
    /// `B4`, `C2`, `D1`, `D3`, `E1`, `H1`). Must return `Err` if a required source could not be
    /// reliably read.
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String>;
    /// The whole read-only inventory report (`scripts/slot-inventory.mjs` `buildInventory` at
    /// `now_ms` + `root` + `collect_errors` + `duration_ms`).
    /// The default adapts [`Self::scan_inventory`] for runtimes that only list anomaly items.
    async fn collect_inventory(&self, now_ms: i64) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let (total_slots, items) = self.scan_inventory().await?;
        let summary = crate::slot_inventory::summarize(&items);
        Ok(json!({
            "version": crate::slot_inventory::INVENTORY_VERSION,
            "generated_at": crate::jscompat_local::iso_from_ms(now_ms),
            "totals": { "vms": total_slots, "gemini_environments": null, "proxies": null, "hosts": null },
            "coverage": {},
            "not_covered": crate::slot_inventory::not_covered(),
            "summary": summary,
            "dead_by_class": {},
            "items": items,
            "dead": [],
            "root": null,
            "collect_errors": {},
            "duration_ms": started.elapsed().as_millis() as u64,
        }))
    }
    /// Apply one confirmed anomaly fix (`A1`, `A2`, `A2_full`, `B4`, `C2`, `D1`, `D3`, `H1`).
    /// Must NEVER delete PG rows for `E1`.
    async fn fix_item(&self, item: &Value) -> Result<Value, String>;
}

#[derive(Clone, Debug)]
struct PendingSeen {
    first_seen_ms: i64,
    scans: u32,
    last_scan: u64,
}

#[derive(Default)]
struct ReconcilerInner {
    last_report: Option<Value>,
    last_error: Option<String>,
    prev_total_slots: Option<usize>,
    pending: HashMap<String, PendingSeen>,
    /// `trackSightings` scan counter (an item seen in the previous scan counts as "in a row").
    scan_seq: u64,
    hourly_fixes: HashMap<String, VecDeque<i64>>,
    /// Why fixes are off for the last scan (`scanUnsafe`), kept out of the published report.
    last_unsafe: Option<&'static str>,
    /// `reconciler.lastTick` for `GET /api/panel/lifecycle/reconcile`.
    last_tick: Option<Value>,
}

/// Write `<data_dir>/slot-inventory/last.json` (blocking; see `persist_last_report`).
fn persist_last_blocking(
    data_dir: &Path,
    bytes: &[u8],
    leader_check: &(dyn Fn() -> bool + Send + Sync),
) {
    if !leader_check() {
        return;
    }
    #[cfg(unix)]
    {
        if let Err(e) = safe_inventory_io::write_last_json(data_dir, bytes, leader_check) {
            tracing::warn!(error = %e, "[slot-reconciler] failed to persist last.json safely");
        }
    }
    #[cfg(not(unix))]
    {
        let parent = data_dir.join("slot-inventory");
        if let Err(e) = std::fs::create_dir_all(&parent) {
            tracing::warn!(error = %e, "[slot-reconciler] failed to create slot-inventory dir");
            return;
        }
        let seq = LAST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".last.json.tmp.{}.{seq}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, bytes) {
            tracing::warn!(error = %e, "[slot-reconciler] failed to write last.json.tmp");
            return;
        }
        if !leader_check() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, parent.join("last.json")) {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(error = %e, "[slot-reconciler] failed to rename last.json");
        }
    }
}

pub struct SlotReconciler {
    settings: Arc<dyn SettingsStore>,
    judge: Arc<SlotJudge>,
    runtime: Arc<dyn SlotReconcileRuntime>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    leader_check: Arc<dyn Fn() -> bool + Send + Sync>,
    data_dir: Option<PathBuf>,
    /// Serializes `last.json` publication (held on the blocking pool, never on an async worker).
    publish_lock: Arc<Mutex<()>>,
    running: Arc<AtomicUsize>,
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
            leader_check: Arc::new(|| true),
            data_dir: None,
            publish_lock: Arc::new(Mutex::new(())),
            running: Arc::default(),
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

    /// Attach a leadership fence checked immediately before persisting `slot-inventory/last.json`
    /// so a demoted Standby color can never overwrite the active Leader's persisted inventory.
    pub fn with_leader_check(mut self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.leader_check = check;
        self
    }

    /// Publish `last.json` on the blocking pool (`sync_all` and the rename are file I/O). The
    /// job owns a share of the run even if the scheduler cancels its async parent while the
    /// job is queued or waiting for the publication lock.
    async fn persist_last_report(&self, report: &Value) {
        let Some(data_dir) = self.data_dir.clone() else {
            return;
        };
        if !(self.leader_check)() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(report) else {
            return;
        };
        let lock = Arc::clone(&self.publish_lock);
        let leader_check = Arc::clone(&self.leader_check);
        self.running.fetch_add(1, Ordering::AcqRel);
        let publishing = RunningGuard(self.running.clone());
        let job = tokio::task::spawn_blocking(move || {
            let _running = publishing;
            let _pub_guard = lock.lock();
            persist_last_blocking(&data_dir, &bytes, leader_check.as_ref());
        });
        if let Err(e) = job.await {
            tracing::warn!(error = %e, "[slot-reconciler] last.json publication job failed");
        }
    }

    fn read_last_from_disk(&self) -> Option<Value> {
        let data_dir = self.data_dir.as_ref()?;
        #[cfg(unix)]
        {
            safe_inventory_io::read_last_json(data_dir)
        }
        #[cfg(not(unix))]
        {
            let path = data_dir.join("slot-inventory").join("last.json");
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_file() || meta.len() > MAX_LAST_REPORT_BYTES {
                return None;
            }
            let bytes = std::fs::read(&path).ok()?;
            let val = serde_json::from_slice::<Value>(&bytes).ok()?;
            is_valid_inventory_report(&val).then_some(val)
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire) != 0
    }

    pub fn read_last(&self) -> (Option<Value>, bool, Option<String>) {
        let (in_mem, last_err) = {
            let g = self.inner.lock();
            (g.last_report.clone(), g.last_error.clone())
        };
        let report = in_mem.or_else(|| self.read_last_from_disk());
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
        self.scan_report(false).await
    }

    /// `reconcileOnce` minus the fixes: collect the inventory, split A1 per slot, merge the
    /// in-process checks, count sightings (`trackSightings`), mark `fixable`, and publish the
    /// report in Node's `last.json` shape (13 top-level keys, `reconcile` block with
    /// `fixed: null` until a fix pass fills it).
    async fn scan_report(&self, manual: bool) -> Result<Value, String> {
        let now = (self.clock)();
        let mut report = self.runtime.collect_inventory(now).await?;
        let Some(obj) = report.as_object_mut() else {
            return Err("inventory_report_not_object".into());
        };
        let items = obj
            .get_mut("items")
            .map(Value::take)
            .and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            })
            .unwrap_or_default();
        let raw_items = Self::split_a1(items);
        let total_slots = obj
            .get("totals")
            .and_then(|t| t.get("vms"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let files_unreadable = obj
            .get("collect_errors")
            .and_then(|e| e.get("files"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());

        let db_row_ids: HashSet<String> = raw_items
            .iter()
            .filter(|it| {
                it.get("check").and_then(Value::as_str) == Some("E1")
                    && it.get("kind").and_then(Value::as_str) == Some("db_row_without_file")
            })
            .filter_map(|it| it.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let coverage = obj.get("coverage").cloned().unwrap_or_else(|| json!({}));
        // `trackSightings`: checks this scan could not run keep their entries as they were.
        let ran = |check: &str| {
            let v = coverage.get(check).and_then(Value::as_str).unwrap_or("ok");
            v == "ok" || v.starts_with("partial")
        };

        let prev_total = self.inner.lock().prev_total_slots;
        let unsafe_reason = scan_unsafe_reason(total_slots, prev_total).or(if files_unreadable {
            // An unreadable slot file must never look like a missing slot to A1/D1/D3 fixes.
            Some("slot_files_unreadable")
        } else {
            None
        });

        let mut enriched = Vec::with_capacity(raw_items.len());
        let mut fresh = 0usize;
        if unsafe_reason.is_some() {
            // An incomplete or implausible scan (unreadable slot files, a slot count drop) neither
            // counts as a sighting nor resets one: its items are reported unconfirmed, and the
            // pending table and scan counter stay as the last sane scan left them.
            let mut g = self.inner.lock();
            for mut item in raw_items {
                let key = Self::item_key(&item);
                let (scans, first_seen_ms) = match g.pending.get(&key) {
                    Some(before) => (before.scans, before.first_seen_ms),
                    None => {
                        fresh += 1;
                        (0, now)
                    }
                };
                let fixable = fixable_item(&item, &db_row_ids);
                if let Some(o) = item.as_object_mut() {
                    o.insert("seen_count".into(), json!(scans));
                    o.insert(
                        "first_seen".into(),
                        json!(crate::jscompat_local::iso_from_ms(first_seen_ms)),
                    );
                    o.insert("confirmed".into(), json!(false));
                    o.insert("fixable".into(), json!(fixable));
                }
                enriched.push(item);
            }
            g.last_unsafe = unsafe_reason;
        } else {
            let mut g = self.inner.lock();
            let prev_scan = g.scan_seq;
            let scan = prev_scan + 1;
            g.scan_seq = scan;
            let mut seen_keys = HashSet::new();
            for mut item in raw_items {
                let key = Self::item_key(&item);
                seen_keys.insert(key.clone());
                let entry = match g.pending.get(&key).cloned() {
                    Some(before) if before.last_scan == prev_scan => PendingSeen {
                        first_seen_ms: before.first_seen_ms,
                        scans: before.scans.saturating_add(1),
                        last_scan: scan,
                    },
                    before => {
                        if before.is_none() {
                            fresh += 1;
                        }
                        PendingSeen {
                            first_seen_ms: now,
                            scans: 1,
                            last_scan: scan,
                        }
                    }
                };
                g.pending.insert(key, entry.clone());
                let confirmed = entry.scans >= 2 && (now - entry.first_seen_ms) >= CONFIRM_AGE_MS;
                let fixable = fixable_item(&item, &db_row_ids);
                if let Some(o) = item.as_object_mut() {
                    o.insert("seen_count".into(), json!(entry.scans));
                    o.insert(
                        "first_seen".into(),
                        json!(crate::jscompat_local::iso_from_ms(entry.first_seen_ms)),
                    );
                    o.insert("confirmed".into(), json!(confirmed));
                    o.insert("fixable".into(), json!(fixable));
                }
                enriched.push(item);
            }
            g.pending.retain(|k, v| {
                if seen_keys.contains(k) {
                    return true;
                }
                let check = k.split('|').next().unwrap_or("");
                if ran(check) || v.last_scan != prev_scan {
                    return false;
                }
                v.last_scan = scan;
                true
            });
            // Only a sane scan advances the baseline (a zero-slot glitch cannot reset the guard).
            g.prev_total_slots = Some(total_slots);
            g.last_unsafe = None;
        }

        obj.insert(
            "summary".into(),
            Value::Object(crate::slot_inventory::summarize(&enriched)),
        );
        obj.insert("items".into(), Value::Array(enriched));
        let autofix = self.autofix_flags().await;
        let reconcile = json!({
            "at": crate::jscompat_local::iso_from_ms(now),
            "duration_ms": ((self.clock)() - now).max(0),
            "manual": manual,
            "autofix": AUTOFIX_CLASSES
                .iter()
                .map(|c| ((*c).to_owned(), json!(autofix.get(*c) == Some(&true))))
                .collect::<Map<String, Value>>(),
            "fixes_skipped": unsafe_reason,
            "fixed": null,
            "new_orphans": fresh,
        });
        let report = node_report_order(report, reconcile);
        {
            let mut g = self.inner.lock();
            g.last_report = Some(report.clone());
            g.last_error = None;
            g.last_tick = Some(json!({
                "at": crate::jscompat_local::iso_from_ms(now),
                "fixed": null,
                "new_orphans": fresh,
            }));
        }
        self.persist_last_report(&report).await;
        Ok(report)
    }

    /// `reconciler.lastTick`.
    pub fn last_tick(&self) -> Option<Value> {
        self.inner.lock().last_tick.clone()
    }

    /// Run a read-only inventory scan guarded by the same single-flight `running` lock as
    /// `run_now()` (used by `GET /api/panel/lifecycle/reconcile?run=1` so concurrent `?run=1`
    /// requests and scheduled/fix runs never race on `last.json` publication).
    pub async fn scan_once_guarded(&self) -> Result<Value, String> {
        let _guard = RunningGuard::acquire(&self.running)?;
        let res = self.scan_once().await;
        if let Err(ref e) = res {
            tracing::warn!(error = %e, "[slot-reconciler] guarded scan failed");
            self.inner.lock().last_error = Some(sanitize_error_for_http(e));
        }
        res
    }

    /// Run a scan + bounded autofix (background leader tick) or explicit drain (`explicit_classes`).
    pub async fn run_now(&self, explicit_classes: Option<Vec<String>>) -> Result<Value, String> {
        let _guard = RunningGuard::acquire(&self.running)?;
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
        let started = (self.clock)();
        let mut last_report = self.scan_report(is_explicit).await?;
        let mut unsafe_now = self.inner.lock().last_unsafe;

        if allowed_classes.is_empty() || self.judge.breaker_tripped() {
            return Ok(self
                .publish_fix_block(
                    last_report,
                    &allowed_classes,
                    is_explicit,
                    started,
                    unsafe_now,
                    None,
                )
                .await);
        }

        for round in 0..max_rounds {
            if self.judge.breaker_tripped() {
                break;
            }
            if round > 0 {
                last_report = self.scan_report(is_explicit).await?;
                unsafe_now = self.inner.lock().last_unsafe;
            }
            if unsafe_now.is_some() {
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
        let fixed_classes: Map<String, Value> = AUTOFIX_CLASSES
            .iter()
            .map(|c| {
                (
                    (*c).to_owned(),
                    by_class.get(*c).cloned().unwrap_or_else(|| json!(0)),
                )
            })
            .collect();
        let mut last_report = self
            .publish_fix_block(
                last_report,
                &allowed_classes,
                is_explicit,
                started,
                unsafe_now,
                Some(Value::Object(fixed_classes)),
            )
            .await;
        if let Some(rec) = last_report
            .get_mut("reconcile")
            .and_then(Value::as_object_mut)
        {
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
        }
        self.inner.lock().last_report = Some(last_report.clone());
        self.persist_last_report(&last_report).await;
        Ok(last_report)
    }

    /// Node's `reconcile` block after a fix pass: `fixed` is the per-class count object over
    /// [`AUTOFIX_CLASSES`] (`null` when the scan was unsafe and no fix ran), `autofix` the classes
    /// this pass may fix, `operator_fix` the explicit classes of an operator run.
    async fn publish_fix_block(
        &self,
        mut report: Value,
        allowed: &HashSet<String>,
        explicit: bool,
        started: i64,
        unsafe_reason: Option<&'static str>,
        fixed: Option<Value>,
    ) -> Value {
        let now = (self.clock)();
        let fixed = if unsafe_reason.is_some() {
            Value::Null
        } else {
            fixed.unwrap_or_else(|| {
                Value::Object(
                    AUTOFIX_CLASSES
                        .iter()
                        .map(|c| ((*c).to_owned(), json!(0)))
                        .collect(),
                )
            })
        };
        let new_orphans = report
            .pointer("/reconcile/new_orphans")
            .cloned()
            .unwrap_or(json!(0));
        let mut rec = Map::new();
        rec.insert(
            "at".into(),
            json!(crate::jscompat_local::iso_from_ms(started)),
        );
        rec.insert("duration_ms".into(), json!((now - started).max(0)));
        rec.insert("manual".into(), json!(explicit));
        if explicit {
            let mut classes: Vec<&String> = allowed.iter().collect();
            classes.sort_by_key(|c| AUTOFIX_CLASSES.iter().position(|a| a == c));
            rec.insert("operator_fix".into(), json!(classes));
        }
        rec.insert(
            "autofix".into(),
            Value::Object(
                AUTOFIX_CLASSES
                    .iter()
                    .map(|c| ((*c).to_owned(), json!(allowed.contains(*c))))
                    .collect(),
            ),
        );
        rec.insert("fixes_skipped".into(), json!(unsafe_reason));
        rec.insert("fixed".into(), fixed.clone());
        rec.insert("new_orphans".into(), new_orphans.clone());
        if let Some(o) = report.as_object_mut() {
            o.insert("reconcile".into(), Value::Object(rec.clone()));
        }
        {
            let mut g = self.inner.lock();
            g.last_report = Some(report.clone());
            g.last_tick = Some(json!({
                "at": rec["at"],
                "fixed": fixed,
                "new_orphans": new_orphans,
            }));
        }
        self.persist_last_report(&report).await;
        report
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
    use std::sync::atomic::{AtomicBool, AtomicI64};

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
        assert_eq!(r2["reconcile"]["fixed"]["D3"], json!(3));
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

    fn publishing_reconciler(tmp: &Path) -> SlotReconciler {
        struct Sane;
        #[async_trait]
        impl SlotReconcileRuntime for Sane {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                Ok((4, Vec::new()))
            }
            async fn fix_item(&self, _item: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
        }
        let data = tmp.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                tmp,
            );
        let settings: Arc<dyn SettingsStore> = Arc::new(MemorySettings::default());
        let judge = Arc::new(SlotJudge::new(
            lc,
            settings.clone(),
            Arc::new(NoopJudgeRt),
            None,
        ));
        SlotReconciler::new(
            settings,
            judge,
            Arc::new(Sane),
            Arc::new(|| 1_800_000_000_000),
        )
        .with_data_dir(data)
    }

    #[tokio::test]
    async fn r26_p2_4_cancelled_scan_keeps_ownership_until_publish_exits() {
        use futures_util::FutureExt as _;

        let tmp = std::env::temp_dir().join(format!(
            "vm2-r26-p24-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let rec = Arc::new(publishing_reconciler(&tmp));
        let running = {
            let _lock = rec.publish_lock.lock();
            // Poll once and cancel at the first suspension, while publication is blocked.
            assert!(rec.scan_once_guarded().now_or_never().is_none());
            assert!(Arc::strong_count(&rec.publish_lock) > 1);
            rec.is_running()
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while rec.is_running() || Arc::strong_count(&rec.publish_lock) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(tmp.join("data/slot-inventory/last.json").exists());
        std::fs::remove_dir_all(tmp).unwrap();
        assert!(running, "blocking publication must retain the run permit");
    }

    /// R25 P2-6: `last.json` publication (`sync_all` + rename) runs on the blocking pool, and its
    /// pre-rename leader check runs there too, never on the async worker that drives the scan.
    #[tokio::test(flavor = "current_thread")]
    async fn r25_p2_6_last_json_is_published_off_the_async_worker() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconciler-r25-p26-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let data = tmp.join("data");
        let checks: Arc<Mutex<Vec<std::thread::ThreadId>>> = Arc::default();
        let seen = Arc::clone(&checks);
        let rec = publishing_reconciler(&tmp).with_leader_check(Arc::new(move || {
            seen.lock().push(std::thread::current().id());
            true
        }));
        rec.scan_once_guarded().await.expect("scan");
        let worker = std::thread::current().id();
        let ids = checks.lock().clone();
        assert!(ids.len() >= 2, "{ids:?}");
        assert_ne!(
            *ids.last().unwrap(),
            worker,
            "the pre-rename leader check (and the write) must run on the blocking pool"
        );
        let disk: Value =
            serde_json::from_slice(&std::fs::read(data.join("slot-inventory/last.json")).unwrap())
                .unwrap();
        assert_eq!(disk["totals"]["vms"], json!(4));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// R25 P2-3: a scan whose slot files could not all be read (or whose slot count collapsed)
    /// neither counts toward nor resets a sighting: its items are unconfirmed, the confirmation
    /// clock keeps the last sane scan's state, and a later sane scan continues from there.
    #[tokio::test]
    async fn r25_p2_3_incomplete_scans_do_not_advance_confirmations() {
        struct FlakyFiles {
            unreadable: Mutex<Vec<bool>>,
        }
        #[async_trait]
        impl SlotReconcileRuntime for FlakyFiles {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                unreachable!()
            }
            async fn collect_inventory(&self, _now_ms: i64) -> Result<Value, String> {
                let bad = self.unreadable.lock().remove(0);
                Ok(json!({
                    "totals": { "vms": 5 },
                    "coverage": { "D3": "ok" },
                    "items": [{ "check": "D3", "id": "vm-x", "kind": "test_schedule" }],
                    "collect_errors": { "files": if bad { json!(["vm-y.json: no id"]) } else { json!([]) } },
                }))
            }
            async fn fix_item(&self, _item: &Value) -> Result<Value, String> {
                Ok(json!({ "fixed": true }))
            }
        }
        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconciler-r25-{}-{}",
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
        let clock = Arc::new(AtomicI64::new(1_750_000_000_000));
        let c = Arc::clone(&clock);
        let rec = SlotReconciler::new(
            settings,
            judge,
            Arc::new(FlakyFiles {
                // unreadable, unreadable, sane, unreadable, sane
                unreadable: Mutex::new(vec![true, true, false, true, false]),
            }),
            Arc::new(move || c.load(Ordering::Acquire)),
        );
        let step = CONFIRM_AGE_MS + 1_000;
        let item = |r: &Value| r["items"][0].clone();

        // Two incomplete scans 10+ minutes apart: never a sighting, never confirmed.
        let r1 = rec.scan_once().await.unwrap();
        clock.fetch_add(step, Ordering::AcqRel);
        let r2 = rec.scan_once().await.unwrap();
        assert_eq!(
            r1["reconcile"]["fixes_skipped"],
            json!("slot_files_unreadable")
        );
        assert_eq!(item(&r2)["confirmed"], json!(false));
        assert_eq!(item(&r2)["seen_count"], json!(0));
        assert!(rec.inner.lock().pending.is_empty(), "no sighting recorded");
        assert_eq!(rec.inner.lock().scan_seq, 0, "scan counter not advanced");

        // First sane scan: sighting #1.
        clock.fetch_add(step, Ordering::AcqRel);
        let r3 = rec.scan_once().await.unwrap();
        assert_eq!(item(&r3)["seen_count"], json!(1));
        assert_eq!(item(&r3)["confirmed"], json!(false));
        // An incomplete scan in between: still unconfirmed, sighting #1 kept as it was.
        clock.fetch_add(step, Ordering::AcqRel);
        let r4 = rec.scan_once().await.unwrap();
        assert_eq!(item(&r4)["seen_count"], json!(1));
        assert_eq!(item(&r4)["confirmed"], json!(false));
        // The next sane scan continues the streak: sighting #2, confirmed.
        clock.fetch_add(step, Ordering::AcqRel);
        let r5 = rec.scan_once().await.unwrap();
        assert_eq!(item(&r5)["seen_count"], json!(2));
        assert_eq!(item(&r5)["confirmed"], json!(true));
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
            r["reconcile"]["fixed"]["H1"],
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
        assert_eq!(
            r["reconcile"]["fixed"]["H1"],
            json!(1),
            "1 prunable pass fixed"
        );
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
        assert_eq!(r2["reconcile"]["fixed"]["H1"], json!(0));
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
        assert_eq!(rep["reconcile"]["fixed"]["H1"], json!(0));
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
        assert_eq!(r_resolved["reconcile"]["fixed"]["H1"], json!(2));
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
        assert_eq!(r_persist["reconcile"]["fixed"]["H1"], json!(1));
        assert_eq!(r_persist["reconcile"]["skipped"], json!(1));
        assert_eq!(r_persist["reconcile"]["unlink_errors"], json!(1));
        assert_eq!(
            r_persist["reconcile"]["skipped_errors"],
            json!(["archive_remove_failed:vm-B-1000"])
        );
        assert_eq!(r_persist["reconcile"]["error_count"], json!(1));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_4_and_p2_1_inventory_io_rejects_symlinks_non_reports_concurrent_runs_and_demoted_writes()
     {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::AtomicUsize;

        struct SlowCountRuntime {
            scans: Arc<AtomicUsize>,
            delay_ms: u64,
            total_slots: usize,
        }
        #[async_trait]
        impl SlotReconcileRuntime for SlowCountRuntime {
            async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
                self.scans.fetch_add(1, Ordering::SeqCst);
                if self.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
                }
                Ok((self.total_slots, Vec::new()))
            }
            async fn fix_item(&self, _item: &Value) -> Result<Value, String> {
                Ok(json!({ "fixed": false }))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-p14-p21-{}-{}",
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

        // 1. Symlinked `slot-inventory` parent dir MUST NOT be followed for read or write!
        let outside = tmp.join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let valid_report = json!({
            "version": 2,
            "generated_at": "2026-04-17T08:00:00.000Z",
            "totals": { "vms": 99 },
            "items": []
        });
        std::fs::write(
            outside.join("last.json"),
            serde_json::to_vec(&valid_report).unwrap(),
        )
        .unwrap();
        let sym_data = tmp.join("data-symdir");
        std::fs::create_dir_all(&sym_data).unwrap();
        symlink(&outside, sym_data.join("slot-inventory")).unwrap();

        let rec_sym = SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(SlowCountRuntime {
                scans: Arc::new(AtomicUsize::new(0)),
                delay_ms: 0,
                total_slots: 7,
            }),
            Arc::new(|| 1_800_000_000_000),
        )
        .with_data_dir(sym_data.clone());
        assert!(
            rec_sym.read_last().0.is_none(),
            "P1-4: must refuse reading through symlinked slot-inventory dir"
        );
        let _ = rec_sym.scan_once().await.unwrap();
        let outside_after: Value =
            serde_json::from_slice(&std::fs::read(outside.join("last.json")).unwrap()).unwrap();
        assert_eq!(
            outside_after["totals"]["vms"],
            json!(99),
            "P1-4: must NOT write through symlinked slot-inventory dir"
        );

        // 2. Symlinked `last.json` MUST NOT be read or overwritten!
        let sym_file_data = tmp.join("data-symfile");
        std::fs::create_dir_all(sym_file_data.join("slot-inventory")).unwrap();
        let secret_target = tmp.join("secret-target.json");
        std::fs::write(&secret_target, serde_json::to_vec(&valid_report).unwrap()).unwrap();
        symlink(
            &secret_target,
            sym_file_data.join("slot-inventory/last.json"),
        )
        .unwrap();
        let rec_symfile = SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(SlowCountRuntime {
                scans: Arc::new(AtomicUsize::new(0)),
                delay_ms: 0,
                total_slots: 12,
            }),
            Arc::new(|| 1_800_000_000_000),
        )
        .with_data_dir(sym_file_data.clone());
        assert!(
            rec_symfile.read_last().0.is_none(),
            "P1-4: must refuse reading symlinked last.json"
        );
        let _ = rec_symfile.scan_once().await.unwrap();
        let secret_after: Value =
            serde_json::from_slice(&std::fs::read(&secret_target).unwrap()).unwrap();
        assert_eq!(
            secret_after["totals"]["vms"],
            json!(99),
            "P1-4: must NOT overwrite target of symlinked last.json"
        );

        // 3. Non-report JSON shape MUST be rejected by `read_last()`.
        let bad_shape_data = tmp.join("data-badshape");
        std::fs::create_dir_all(bad_shape_data.join("slot-inventory")).unwrap();
        std::fs::write(
            bad_shape_data.join("slot-inventory/last.json"),
            br#"{"secret":"do-not-expose"}"#,
        )
        .unwrap();
        let rec_bad = SlotReconciler::new(
            settings.clone(),
            judge.clone(),
            Arc::new(SlowCountRuntime {
                scans: Arc::new(AtomicUsize::new(0)),
                delay_ms: 0,
                total_slots: 1,
            }),
            Arc::new(|| 1_800_000_000_000),
        )
        .with_data_dir(bad_shape_data.clone());
        assert!(
            rec_bad.read_last().0.is_none(),
            "P1-4: non-report JSON must be rejected"
        );

        // 4. P2-1: `scan_once_guarded` enforces single-flight `running` guard (no concurrent publish race).
        let live_data = tmp.join("data-live");
        std::fs::create_dir_all(&live_data).unwrap();
        let leader = Arc::new(AtomicBool::new(true));
        let leader_ref = Arc::clone(&leader);
        let scans = Arc::new(AtomicUsize::new(0));
        let rec_live = Arc::new(
            SlotReconciler::new(
                settings.clone(),
                judge.clone(),
                Arc::new(SlowCountRuntime {
                    scans: Arc::clone(&scans),
                    delay_ms: 80,
                    total_slots: 42,
                }),
                Arc::new(|| 1_800_000_000_000),
            )
            .with_data_dir(live_data.clone())
            .with_leader_check(Arc::new(move || leader_ref.load(Ordering::Acquire))),
        );
        let r_a = Arc::clone(&rec_live);
        let r_b = Arc::clone(&rec_live);
        let (res_a, res_b) = tokio::join!(r_a.scan_once_guarded(), r_b.scan_once_guarded());
        let ok_count = usize::from(res_a.is_ok()) + usize::from(res_b.is_ok());
        let busy_count = usize::from(
            res_a.as_ref().err().map(String::as_str) == Some("reconciler_already_running"),
        ) + usize::from(
            res_b.as_ref().err().map(String::as_str) == Some("reconciler_already_running"),
        );
        assert_eq!(
            ok_count, 1,
            "exactly one concurrent scan_once_guarded may run"
        );
        assert_eq!(
            busy_count, 1,
            "second concurrent scan_once_guarded must fail fast with reconciler_already_running"
        );
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        let disk_after_leader: Value = serde_json::from_slice(
            &std::fs::read(live_data.join("slot-inventory/last.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(disk_after_leader["totals"]["vms"], json!(42));

        // 5. P2-1: Demoted Standby (`leader == false`) MUST NOT overwrite `last.json` on disk!
        leader.store(false, Ordering::Release);
        let rec_demoted = SlotReconciler::new(
            settings,
            judge,
            Arc::new(SlowCountRuntime {
                scans: Arc::new(AtomicUsize::new(0)),
                delay_ms: 0,
                total_slots: 3,
            }),
            Arc::new(|| 1_800_000_999_000),
        )
        .with_data_dir(live_data.clone())
        .with_leader_check(Arc::new(move || leader.load(Ordering::Acquire)));
        let _ = rec_demoted.scan_once_guarded().await.unwrap();
        let disk_after_demoted: Value = serde_json::from_slice(
            &std::fs::read(live_data.join("slot-inventory/last.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            disk_after_demoted["totals"]["vms"],
            json!(42),
            "P2-1: demoted color must NEVER overwrite active leader's last.json"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn p1_3_permission_and_fstatat_failures_abort_publish_and_preserve_previous_report() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-reconcile-p13-perm-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let prev = json!({
            "version": 2,
            "generated_at": "2026-04-17T08:00:00.000Z",
            "totals": { "vms": 55 },
            "items": []
        });
        let next = json!({
            "version": 2,
            "generated_at": "2026-04-17T09:00:00.000Z",
            "totals": { "vms": 1 },
            "items": []
        });
        let prev_bytes = serde_json::to_vec(&prev).unwrap();
        let next_bytes = serde_json::to_vec(&next).unwrap();

        // Baseline publish succeeds.
        safe_inventory_io::write_last_json(&tmp, &prev_bytes, &|| true).unwrap();
        assert_eq!(
            safe_inventory_io::read_last_json(&tmp).unwrap()["totals"]["vms"],
            json!(55)
        );

        let inv_dir = tmp.join("slot-inventory");
        let leftover_tmps = || -> usize {
            std::fs::read_dir(&inv_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".last.json.tmp.")
                })
                .count()
        };

        // 1. Directory `fchmod(0700)` failure (EPERM) must abort BEFORE creating temp/renaming.
        let dir_err = safe_inventory_io::write_last_json_with(
            &tmp,
            &next_bytes,
            &|| true,
            &|_fd, mode| {
                if mode == 0o700 as libc::mode_t {
                    Err(std::io::Error::from_raw_os_error(libc::EPERM))
                } else {
                    Ok(())
                }
            },
            &|_dfd, _name, _st| Err(std::io::Error::from_raw_os_error(libc::ENOENT)),
        )
        .unwrap_err();
        assert_eq!(dir_err.raw_os_error(), Some(libc::EPERM));
        assert_eq!(
            safe_inventory_io::read_last_json(&tmp).unwrap()["totals"]["vms"],
            json!(55),
            "previous report must remain intact after dir fchmod failure"
        );
        assert_eq!(leftover_tmps(), 0);

        // 2. Non-ENOENT `fstatat` failure (EACCES) must abort without publishing.
        let stat_err = safe_inventory_io::write_last_json_with(
            &tmp,
            &next_bytes,
            &|| true,
            &|_fd, _mode| Ok(()),
            &|_dfd, _name, _st| Err(std::io::Error::from_raw_os_error(libc::EACCES)),
        )
        .unwrap_err();
        assert_eq!(stat_err.raw_os_error(), Some(libc::EACCES));
        assert_eq!(
            safe_inventory_io::read_last_json(&tmp).unwrap()["totals"]["vms"],
            json!(55),
            "previous report must remain intact after non-ENOENT fstatat failure"
        );
        assert_eq!(leftover_tmps(), 0);

        // 3. Temp-file `fchmod(0600)` failure (EPERM) must abort, unlink temp file, and preserve previous report.
        let file_err = safe_inventory_io::write_last_json_with(
            &tmp,
            &next_bytes,
            &|| true,
            &|_fd, mode| {
                if mode == 0o600 as libc::mode_t {
                    Err(std::io::Error::from_raw_os_error(libc::EPERM))
                } else {
                    Ok(())
                }
            },
            &|dfd, name, st| {
                if unsafe { libc::fstatat(dfd, name, st, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(file_err.raw_os_error(), Some(libc::EPERM));
        assert_eq!(
            safe_inventory_io::read_last_json(&tmp).unwrap()["totals"]["vms"],
            json!(55),
            "previous report must remain intact after temp fchmod failure"
        );
        assert_eq!(
            leftover_tmps(),
            0,
            "temp file must be unlinked when temp fchmod fails"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
