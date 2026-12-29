//! Rust `CodexKernelSupervisor` — 1:1 port of:
//! - `src/lib/transport/codex-kernel-selection.mjs`
//! - `src/lib/transport/codex-kernel-supervisor.mjs`
//! - `scripts/codex-kernel-owner.py` detached ownership transfer / stop helper, now
//!   [`crate::cli_ops::codex_kernel_owner`]
//! - `src/server.mjs:3757-3792` startup verified shared ABI 2 account reconciliation
//!
//! Directly reuses `gateway_upstream::codex_uds::{codex_uds_json_request, is_codex_per_slot_mode, read_codex_token_file}`
//! for every UDS HTTP/1.1 call against `kin-codex-kernel` (ABI 2 shared host daemon and ABI 1 per-slot).

use crate::foreign_load::ReaderTimings;
use crate::handover::{GatewayRole, HandoverCoordinator};
use gateway_upstream::codex_uds::{
    CodexUdsJsonResponse, codex_uds_json_request, read_codex_token_file,
};
use http::Method;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};
use uuid::Uuid;
use vm2_slot::lifecycle::{SlotCmd, SlotLifecycle, StartBy};

mod config;
mod selection;
pub use self::config::{
    CodexKernelMode, CodexKernelOpError, CredentialPushAck, PerSlotCodexKernelPaths,
    RefreshPushAck, SharedCodexKernelPaths, build_shared_kernel_config_doc_with_routing,
    codex_kernel_env, credential_put_payload, default_codex_ingress_limits_json,
    default_codex_ws_limits_json, kernel_error_code, local_codex_vm_records,
    normalize_credential_expires_at_ms, resolve_slot_proxy,
};
use self::config::{
    codex_upstream_transport, max_request_bytes_for_routing, resolve_codex_identity,
};
#[cfg(test)]
use self::config::{local_egress_proxy_url_from, looks_like_uuid};
pub use self::selection::{
    CODEX_KERNEL_BIN, CodexKernelSelectionState, bundled_codex_kernel_path, codex_kernel_bin_path,
    codex_maintenance_dir, codex_maintenance_supported, codex_selection_path, installed_codex_path,
    is_codex_digest, selected_codex_kernel_state, write_codex_selection,
};

// ============================================================================
// Constants & Selection (`codex-kernel-selection.mjs`)
// ============================================================================

const SHARED_STOP_TERM_MS: u64 = 15_000;
const SHARED_STOP_KILL_MS: u64 = 5_000;
const PER_SLOT_STOP_TERM_MS: u64 = 4_000;
const PER_SLOT_STOP_KILL_MS: u64 = 2_000;
const STARTUP_TIMEOUT_MS: u64 = 15_000;
const PROBE_TIMEOUT_MS: u64 = 10_000;
const HEALTH_TIMEOUT_MS: u64 = 1_500;
const ADMIN_TIMEOUT_MS: u64 = 10_000;
const RECONCILE_TIMEOUT_MS: u64 = 15_000;
const MAX_RESTARTS_WINDOW: usize = 5;
const RESTART_WINDOW_MS: u64 = 60_000;
pub(crate) const DEFAULT_SHARED_MAX_ACCOUNTS: usize = 1024;
const DEFAULT_BREAKER_COOLDOWN_MS: u64 = 30_000;
const DEFAULT_ACCOUNT_CONCURRENCY: u32 = 8;
const DEFAULT_MAX_REQUEST_BYTES: u64 = 32 * 1024 * 1024;
const ACCOUNT_WARM_CAPABILITY: &str = "ws_account_warm_v1";

struct WarmExpectation {
    generation: u64,
    target: u64,
    effective: u64,
}

impl WarmExpectation {
    fn from_spec(spec: &Value, global: u32) -> Option<Self> {
        let target = spec["ws_warm_target"].as_u64()?;
        let effective = [
            spec["ws_warm_limit"].as_u64()?,
            spec["max_concurrency"].as_u64()?,
            u64::from(global),
        ]
        .into_iter()
        .filter(|n| *n > 0)
        .fold(target, u64::min);
        Some(Self {
            generation: spec["env_generation"].as_u64()?,
            target,
            effective,
        })
    }

    fn matches(&self, row: &Value) -> bool {
        row["env_generation"] == self.generation
            && row["ws_warm_target"] == self.target
            && row["ws_warm_effective"] == self.effective
    }
}
pub(crate) const NODE_EGRESS_MESSAGE: &str = "节点 SOCKS5 出口不可用，请检查节点连接";

fn account_upsert_error(error: String) -> CodexKernelOpError {
    // The credential importer treats a generic upsert failure as permission to write locally.
    if error == "node_egress_unavailable" {
        return CodexKernelOpError::new(503, error, NODE_EGRESS_MESSAGE);
    }
    CodexKernelOpError::new(502, "codex_account_upsert_failed", error)
}

// ============================================================================
// File & Process Utilities
// ============================================================================

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(sha256_hex_bytes(&bytes))
}

pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn atomic_write_file(dest: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_file_name(format!(
        ".{}.{}.{}.tmp",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let write_res = (|| -> std::io::Result<()> {
        fs::write(&tmp, data)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn ensure_random_token_file(path: &Path) -> std::io::Result<String> {
    if let Some(existing) = read_codex_token_file(path) {
        return Ok(existing);
    }
    let tok = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    atomic_write_file(path, format!("{tok}\n").as_bytes(), 0o600)?;
    Ok(tok)
}

/// Retry `Command::spawn()` transiently on Linux `ETXTBSY`, which can happen briefly
/// when another thread writes an executable while a sibling subprocess forks.
async fn spawn_retrying_etxtbsy(cmd: &mut Command) -> std::io::Result<Child> {
    let mut attempt = 0u32;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 15 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 only checks process existence and signalling permission.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn send_signal(pid: u32, sig: libc::c_int) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: standard POSIX kill syscall on validated positive pid.
    unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
}

/// Read the last non-empty log line written to `log_path` since `start_offset` (bounded to 512 bytes)
/// so premature `kin-codex-kernel` exits always surface their concrete diagnostic line.
fn read_log_tail_since(log_path: &Path, start_offset: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(log_path).ok()?;
    let len = f.metadata().ok()?.len();
    if len <= start_offset {
        return None;
    }
    let read_from = start_offset.max(len.saturating_sub(2048));
    f.seek(SeekFrom::Start(read_from)).ok()?;
    let mut buf = Vec::with_capacity((len - read_from).min(2048) as usize);
    let _ = f.take(2048).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let trimmed = if line.len() > 300 {
        &line[..line.floor_char_boundary(300)]
    } else {
        line
    };
    Some(trimmed.to_owned())
}

/// Classify a premature `kin-codex-kernel` exit from its newly written log tail into a small
/// fixed set of safe diagnostic codes. Raw kernel stdout/stderr lines are NEVER surfaced to
/// callers, HTTP diagnostics, or `last_error` metrics so sensitive output cannot leak.
fn classify_kernel_premature_exit(log_tail: Option<&str>) -> &'static str {
    let Some(raw) = log_tail else {
        return "exited_prematurely";
    };
    let lower = raw.to_ascii_lowercase();
    if lower.contains("owned by another process") {
        "socket_owned_by_another_process"
    } else if lower.contains("socket is listening") || lower.contains("address already in use") {
        "socket_already_listening"
    } else if lower.contains("socket path") || lower.contains("sun_path") {
        "invalid_socket_path"
    } else if lower.contains("invalid config")
        || lower.contains("config")
        || lower.contains("parse")
    {
        "config_error"
    } else if lower.contains("bind") || lower.contains("permission denied") {
        "bind_failed"
    } else {
        "exited_prematurely"
    }
}

/// Inspect `<sock_path>` stat `(dev, ino)` for CAS unlink protection.
fn socket_stat_key(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// CAS unlink of a stale socket file — only removes if `(dev, ino)` still matches.
fn cas_unlink_socket(path: &Path, expected: (u64, u64)) -> bool {
    if socket_stat_key(path) != Some(expected) {
        return false;
    }
    fs::remove_file(path).is_ok()
}

/// Parse `codex-kernel-owner` output (`P1-I`): the helper exits with status 0 even on
/// `{"ok": false, "reason": "..."}`, so BOTH exit status 0 AND JSON `{"ok": true}` are strictly
/// required. Malformed JSON, missing `ok`, or `ok: false` all return `false` (fail closed).
fn parse_codex_owner_helper_output(out: &std::process::Output) -> bool {
    if !out.status.success() {
        return false;
    }
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| v.get("ok").and_then(Value::as_bool))
        == Some(true)
}

// ============================================================================
// Supervisor State & Handle Types
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FileFingerprint {
    path: PathBuf,
    mtime_ns: i128,
    size: u64,
    ino: u64,
}

impl FileFingerprint {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let mtime_ns = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
        Some(Self {
            path: path.to_path_buf(),
            mtime_ns,
            size: meta.len(),
            ino: meta.ino(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct CodexKernelHandle {
    pub mode: CodexKernelMode,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub account_ref: String,
    pub env_generation: u64,
    pub pid: Option<u32>,
    pub abi_version: u32,
}

#[derive(Clone, Debug)]
pub struct CodexProbeResult {
    pub ok: bool,
    pub abi_version: u32,
    pub capabilities: Vec<String>,
    pub version: Option<String>,
    pub shared_abi2: bool,
    pub error: Option<String>,
}

/// [`CodexKernelSupervisor::diagnose_kernel`]: the kernel that answered for a slot.
#[derive(Clone, Debug)]
pub struct CodexKernelDiagnosis {
    /// The kernel actually serving the slot (may differ from the configured mode after an ABI 1
    /// fallback).
    pub serving_mode: CodexKernelMode,
    /// That kernel's health answer (shared account health, or per-slot `/internal/health`).
    pub health: CodexUdsJsonResponse,
    /// Shared mode only: the shared daemon's `404` code when it does not know the account.
    pub shared_account_missing: Option<String>,
    /// True when the slot is untracked and no live per-slot listener is running (expected on-demand
    /// idle state rather than a fault).
    pub idle: bool,
    /// Which kernel mode currently tracks this slot in the supervisor, if any.
    pub tracked_owner: Option<CodexKernelMode>,
    /// True only when the probed target passed strict HTTP 200 + JSON `ok === true` AND (for any
    /// per-slot probe) per-slot identity/ABI verification.
    pub healthy: bool,
}

/// True when `candidate` resolves to the same Unix socket as `shared` (exact path, canonical
/// symlink target, `(dev, ino)` identity, or the shared daemon socket basename).
pub fn sockets_alias(candidate: &Path, shared: &Path) -> bool {
    if candidate == shared {
        return true;
    }
    if candidate
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == "codex-shared-kernel.sock")
    {
        return true;
    }
    if let Ok(canon_cand) = fs::canonicalize(candidate) {
        if canon_cand
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "codex-shared-kernel.sock")
        {
            return true;
        }
        if let Ok(canon_shared) = fs::canonicalize(shared) {
            if canon_cand == canon_shared {
                return true;
            }
        }
    }
    if let (Ok(ma), Ok(mb)) = (fs::metadata(candidate), fs::metadata(shared)) {
        if (ma.dev(), ma.ino()) == (mb.dev(), mb.ino()) {
            return true;
        }
    }
    false
}

/// True when a `/internal/health` JSON object identifies an ABI 2 shared daemon rather than an
/// independent ABI 1 per-slot kernel.
pub fn is_shared_daemon_health_json(obj: &Map<String, Value>) -> bool {
    let abi = obj
        .get("abi")
        .or_else(|| obj.get("abi_version"))
        .and_then(Value::as_u64);
    if abi.is_some_and(|v| v >= 2) {
        return true;
    }
    if obj.get("mode").and_then(Value::as_str) == Some("shared") {
        return true;
    }
    if obj.get("registry_state").is_some_and(|v| !v.is_null()) {
        return true;
    }
    // Per-slot 0.5.20 / 0.5.25 kernels also report `accounts`, as their own single account.
    let single_account = abi.is_some()
        && obj.get("accounts").and_then(Value::as_u64) == Some(1)
        && obj
            .get("vm_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
    if !single_account && obj.get("accounts").is_some_and(|v| !v.is_null()) {
        return true;
    }
    match obj.get("capabilities") {
        Some(Value::Array(arr)) => arr.iter().any(|v| {
            matches!(
                v.as_str(),
                Some("multi_account" | "shared_host" | "shared_host_v2")
            )
        }),
        Some(Value::Object(map)) => ["multi_account", "shared_host", "shared_host_v2"]
            .iter()
            .any(|k| map.get(*k) == Some(&Value::Bool(true))),
        _ => false,
    }
}

/// Strict health check for diagnosis & recovery: requires genuine HTTP 200 AND valid JSON object
/// with explicit `ok === true`.
pub fn is_healthy_health_response(resp: &CodexUdsJsonResponse) -> bool {
    resp.status == 200
        && resp.ok
        && resp
            .json
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("ok"))
            == Some(&Value::Bool(true))
}

/// Strict health check for an independent per-slot kernel: requires [`is_healthy_health_response`],
/// rejects shared-daemon `/health` payloads, and validates `vm_id` when reported.
pub fn is_healthy_per_slot_response(resp: &CodexUdsJsonResponse, vm_id: &str) -> bool {
    if !is_healthy_health_response(resp) {
        return false;
    }
    let Some(obj) = resp.json.as_ref().and_then(Value::as_object) else {
        return false;
    };
    if is_shared_daemon_health_json(obj) {
        return false;
    }
    if let Some(reported) = obj
        .get("vm_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if reported != vm_id.trim() {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug)]
pub struct ReconcileOutcome {
    pub ok: bool,
    pub attempted: usize,
    pub registered: usize,
    pub removed: usize,
    pub missing: Vec<String>,
    pub attempts: u32,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RecycleOutcome {
    pub checked: bool,
    pub recycled_shared: bool,
    pub recycled_per_slot: Vec<String>,
    pub deferred: Vec<String>,
    pub failed: Vec<String>,
    pub skipped_reason: Option<String>,
    pub current_digest: Option<String>,
}

impl RecycleOutcome {
    /// True only when recycling/recovery actually checked and completed with zero failures,
    /// zero deferred items, and no skip reason (e.g. `binary_missing`, `inflight_busy`).
    pub fn is_verified_complete(&self) -> bool {
        self.checked
            && self.failed.is_empty()
            && self.deferred.is_empty()
            && self.skipped_reason.is_none()
    }

    /// Convert to the `codexRecycled` payload shape emitted by `handover-exclusive`
    /// (`{ "recycled": [...], "deferred": [...], "failed": [...] }`, matching `src/server.mjs:3319`).
    pub fn to_handover_value(&self) -> Value {
        let mut recycled =
            Vec::with_capacity(usize::from(self.recycled_shared) + self.recycled_per_slot.len());
        if self.recycled_shared {
            recycled.push("shared".to_owned());
        }
        recycled.extend(self.recycled_per_slot.iter().cloned());
        json!({
            "recycled": recycled,
            "deferred": self.deferred,
            "failed": self.failed,
            "checked": self.checked,
            "skipped_reason": self.skipped_reason,
            "verified": self.is_verified_complete(),
        })
    }
}

struct ManagedChild {
    pid: u32,
    child: Option<Child>,
    bin_digest: Option<String>,
    started_at_ms: u64,
    adopted: bool,
    /// `(dev, ino)` of the socket owned by this child at spawn/adopt time, preventing
    /// shutdown or recycle from unlinking a socket replaced by a peer blue/green color.
    socket_key: Option<(u64, u64)>,
}

#[derive(Default)]
struct SharedDaemonState {
    child: Option<ManagedChild>,
    abi_version: u32,
    capabilities: Vec<String>,
    version: Option<String>,
    restart_timestamps: Vec<u64>,
    last_reconcile_at_ms: Option<u64>,
    last_reconcile_ok: Option<bool>,
    last_reconcile_registered: usize,
    last_error: Option<String>,
}

struct SupervisorStats {
    shared_starts: AtomicU64,
    shared_adopts: AtomicU64,
    shared_restarts: AtomicU64,
    shared_failures: AtomicU64,
    per_slot_starts: AtomicU64,
    per_slot_stops: AtomicU64,
    reconcile_runs: AtomicU64,
    reconcile_failures: AtomicU64,
    recycle_runs: AtomicU64,
    recycle_performed: AtomicU64,
    abi1_fallbacks: AtomicU64,
}

impl Default for SupervisorStats {
    fn default() -> Self {
        Self {
            shared_starts: AtomicU64::new(0),
            shared_adopts: AtomicU64::new(0),
            shared_restarts: AtomicU64::new(0),
            shared_failures: AtomicU64::new(0),
            per_slot_starts: AtomicU64::new(0),
            per_slot_stops: AtomicU64::new(0),
            reconcile_runs: AtomicU64::new(0),
            reconcile_failures: AtomicU64::new(0),
            recycle_runs: AtomicU64::new(0),
            recycle_performed: AtomicU64::new(0),
            abi1_fallbacks: AtomicU64::new(0),
        }
    }
}

/// Process supervisor for `kin-codex-kernel` (ABI 2 shared host daemon + ABI 1 per-slot fallback).
pub struct CodexKernelSupervisor {
    shared_run_dir: Option<PathBuf>,
    project_root: PathBuf,
    mode: CodexKernelMode,
    shared: Mutex<SharedDaemonState>,
    shared_lock: tokio::sync::Mutex<()>,
    // A registered-only routing refresh must not PUT an account after DELETE.
    // Independent removals may still run concurrently.
    limit_refresh: tokio::sync::RwLock<()>,
    // Adoption and delayed startup tasks may hold stale or projected routing snapshots.
    routing_file: Option<PathBuf>,
    per_slot: Mutex<HashMap<String, ManagedChild>>,
    /// Slots inside the recovery's start; `true` once that start met a socket it must not replace.
    recovering: Mutex<HashMap<String, bool>>,
    digest_cache: Mutex<HashMap<FileFingerprint, String>>,
    abi2_cap_cache: Mutex<HashMap<FileFingerprint, bool>>,
    account_generations: Mutex<HashMap<String, u64>>,
    /// Lowest `env_generation` a future `PUT` for a ref may use: a `DELETE` leaves a tombstone at
    /// its generation and 0.5.9 refuses any `PUT` at or below it (`stale_generation`), while
    /// `GET /internal/v1/accounts` no longer lists idle tombstones.
    generation_floors: Mutex<HashMap<String, u64>>,
    shutting_down: AtomicBool,
    /// Set when `SIGUSR2`/startup shared Codex reconcile fails (e.g., old color still held
    /// `codex-shared-kernel.sock` with its old token -> `health_timeout`), ensuring the
    /// subsequent `SIGHUP` exclusive pass ALWAYS re-triggers shared startup + full-slot reconcile.
    startup_reconcile_incomplete: AtomicBool,
    /// Track pending stale-binary replacement separately from `startup_reconcile_incomplete`
    /// (`P2-2 / N7`): if a stale daemon stop fails or an exclusive pass re-adopts an old ABI2
    /// daemon whose digest != current binary digest, replacement stays pending and
    /// `recycled_shared` is NEVER reported `true` until a matching current binary digest is live!
    shared_binary_recycle_pending: AtomicBool,
    stats: SupervisorStats,
    #[cfg(test)]
    bin_override: Option<PathBuf>,
    #[cfg(test)]
    owner_stub: Option<PathBuf>,
    #[cfg(test)]
    oauth_token_url: Option<String>,
}

impl CodexKernelSupervisor {
    pub fn new(project_root: PathBuf) -> Self {
        Self {
            shared_run_dir: None,
            project_root,
            mode: CodexKernelMode::from_env(),
            shared: Mutex::new(SharedDaemonState::default()),
            shared_lock: tokio::sync::Mutex::new(()),
            limit_refresh: tokio::sync::RwLock::new(()),
            routing_file: None,
            per_slot: Mutex::new(HashMap::new()),
            recovering: Mutex::new(HashMap::new()),
            digest_cache: Mutex::new(HashMap::new()),
            abi2_cap_cache: Mutex::new(HashMap::new()),
            account_generations: Mutex::new(HashMap::new()),
            generation_floors: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            startup_reconcile_incomplete: AtomicBool::new(false),
            shared_binary_recycle_pending: AtomicBool::new(false),
            stats: SupervisorStats::default(),
            #[cfg(test)]
            bin_override: None,
            #[cfg(test)]
            owner_stub: None,
            #[cfg(test)]
            oauth_token_url: None,
        }
    }

    fn test_oauth_token_url(&self) -> Option<&str> {
        #[cfg(test)]
        {
            self.oauth_token_url.as_deref()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    fn resolve_bin_path(&self) -> (PathBuf, &'static str) {
        #[cfg(test)]
        if let Some(ref p) = self.bin_override {
            return (p.clone(), "test");
        }
        codex_kernel_bin_path(&self.project_root)
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn mode(&self) -> CodexKernelMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn use_per_slot_fixture(&mut self) {
        self.mode = CodexKernelMode::PerSlot;
    }

    /// Own a per-slot kernel that ignores SIGTERM, so its stop takes `PER_SLOT_STOP_TERM_MS`.
    #[cfg(test)]
    pub(crate) fn own_stubborn_per_slot_kernel(&self, vm_id: &str) {
        use std::io::Read as _;
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; exec sleep 60"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Before that line the signal would still end it.
        let mut ready = [0; 6];
        let out = child.stdout.as_mut().unwrap();
        out.read_exact(&mut ready).unwrap();
        self.per_slot.lock().insert(
            vm_id.to_owned(),
            ManagedChild {
                pid: child.id(),
                child: Some(child),
                bin_digest: None,
                started_at_ms: now_ms(),
                adopted: false,
                socket_key: None,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn use_shared_refresh_fixture(&mut self, run_dir: PathBuf) {
        let bin = self.project_root.join("mock-codex-kernel");
        cli_contract_tests::write_strict_mock_kernel(
            &bin,
            &self.project_root.join("kernel-argv.log"),
        );
        self.mode = CodexKernelMode::Shared;
        self.shared_run_dir = Some(run_dir);
        self.bin_override = Some(bin);
    }

    pub(crate) fn for_gateway(cfg: &crate::config::GatewayConfig) -> Self {
        let mut supervisor = Self::new(cfg.project_root.clone());
        supervisor.shared_run_dir = cfg.codex_run_dir();
        supervisor.routing_file = Some(cfg.routing_file.clone());
        supervisor
    }

    pub fn shared_paths(&self) -> SharedCodexKernelPaths {
        if let Some(dir) = &self.shared_run_dir {
            return SharedCodexKernelPaths::in_dir(dir.clone());
        }
        SharedCodexKernelPaths::for_project(&self.project_root)
    }

    pub fn per_slot_paths(&self, vm_id: &str) -> PerSlotCodexKernelPaths {
        PerSlotCodexKernelPaths::for_slot(&self.project_root, vm_id)
    }

    /// Cached SHA-256 digest of the effective `kin-codex-kernel` binary (`codexKernelBinDigest`).
    pub fn current_bin_digest(&self) -> Option<String> {
        let (bin_path, _) = self.resolve_bin_path();
        self.bin_digest_for(&bin_path)
    }

    pub fn bin_digest_for(&self, bin_path: &Path) -> Option<String> {
        let fp = FileFingerprint::of(bin_path)?;
        if let Some(cached) = self.digest_cache.lock().get(&fp).cloned() {
            return Some(cached);
        }
        let digest = sha256_file_hex(bin_path).ok()?;
        let mut cache = self.digest_cache.lock();
        if cache.len() > 32 {
            cache.clear();
        }
        cache.insert(fp, digest.clone());
        Some(digest)
    }

    /// Check whether the current binary supports shared ABI 2 (`kernelSupportsSharedAbi2`).
    pub async fn kernel_supports_shared_abi2(&self) -> bool {
        let (bin_path, _) = self.resolve_bin_path();
        let Some(fp) = FileFingerprint::of(&bin_path) else {
            return false;
        };
        if let Some(&cached) = self.abi2_cap_cache.lock().get(&fp) {
            return cached;
        }
        // Check if an already-running shared daemon on the same binary reports ABI 2.
        let shared = self.shared_paths();
        if shared.sock_path.exists() {
            let tok = read_codex_token_file(&shared.token_path);
            let desc = self
                .describe_socket(&shared.sock_path, tok.as_deref(), HEALTH_TIMEOUT_MS)
                .await;
            if desc.shared_abi2 {
                self.abi2_cap_cache.lock().insert(fp, true);
                return true;
            }
        }
        // Probe candidate binary in an isolated temp socket if executable.
        if !is_executable_file(&bin_path) {
            return false;
        }
        let probe = self.probe_codex_kernel(&bin_path).await;
        self.abi2_cap_cache.lock().insert(fp, probe.shared_abi2);
        probe.shared_abi2
    }

    // ------------------------------------------------------------------------
    // UDS Admin Calls (reusing `gateway_upstream::codex_uds::codex_uds_json_request`)
    // ------------------------------------------------------------------------

    pub async fn health_socket(
        &self,
        sock_path: &Path,
        token: Option<&str>,
        timeout_ms: u64,
    ) -> CodexUdsJsonResponse {
        codex_uds_json_request(
            sock_path,
            Method::GET,
            "/internal/health",
            token,
            None,
            Duration::from_millis(timeout_ms),
        )
        .await
    }

    pub async fn describe_socket(
        &self,
        sock_path: &Path,
        token: Option<&str>,
        timeout_ms: u64,
    ) -> CodexProbeResult {
        let resp = codex_uds_json_request(
            sock_path,
            Method::GET,
            "/internal/v1/describe",
            token,
            None,
            Duration::from_millis(timeout_ms),
        )
        .await;
        parse_describe_response(&resp)
    }

    /// List registered accounts from the shared ABI 2 kernel (`GET /internal/v1/accounts`).
    pub async fn list_shared_accounts(&self) -> Result<Vec<Value>, String> {
        let paths = self.shared_paths();
        let token = read_codex_token_file(&paths.token_path);
        let resp = codex_uds_json_request(
            &paths.sock_path,
            Method::GET,
            "/internal/v1/accounts",
            token.as_deref(),
            None,
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| format!("list_shared_accounts HTTP {}", resp.status)));
        }
        let accounts = resp
            .json
            .as_ref()
            .and_then(|v| v.get("accounts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // Refresh generation cache from live daemon snapshot.
        let mut gens = self.account_generations.lock();
        for item in &accounts {
            if let (Some(r), Some(g)) = (
                item.get("ref").and_then(Value::as_str),
                item.get("env_generation").and_then(Value::as_u64),
            ) {
                if !r.trim().is_empty() && g >= 1 {
                    gens.insert(r.trim().to_owned(), g);
                }
            }
        }
        Ok(accounts)
    }

    /// `GET /internal/v1/accounts/:ref/health` on shared daemon, or `/internal/health` on per-slot.
    pub async fn account_health(&self, vm_id: &str) -> CodexUdsJsonResponse {
        if let Some(resp) = self.shared_account_health(vm_id).await {
            return resp;
        }
        self.per_slot_health(vm_id).await
    }

    /// The shared daemon's answer for `vm_id` (`None`: not shared mode, no shared socket, or the
    /// daemon did not answer at all).
    async fn shared_account_health(&self, vm_id: &str) -> Option<CodexUdsJsonResponse> {
        let shared = self.shared_paths();
        if self.mode != CodexKernelMode::Shared || !shared.sock_path.exists() {
            return None;
        }
        let tok = read_codex_token_file(&shared.token_path);
        let encoded = encode_path_segment(vm_id);
        let path = format!("/internal/v1/accounts/{encoded}/health");
        let resp = codex_uds_json_request(
            &shared.sock_path,
            Method::GET,
            &path,
            tok.as_deref(),
            None,
            Duration::from_millis(HEALTH_TIMEOUT_MS),
        )
        .await;
        (resp.status > 0).then_some(resp)
    }

    /// `/internal/health` of the slot's per-slot socket. Read-only: reads the token, never creates
    /// it, and never unlinks a stale socket.
    async fn per_slot_health(&self, vm_id: &str) -> CodexUdsJsonResponse {
        let ps = self.per_slot_paths(vm_id);
        self.per_slot_health_socket(vm_id, &ps.sock_path).await
    }

    async fn per_slot_health_socket(&self, vm_id: &str, sock_path: &Path) -> CodexUdsJsonResponse {
        let ps = self.per_slot_paths(vm_id);
        let sibling_token = sock_path
            .parent()
            .map(|dir| dir.join("internal.token"))
            .and_then(|p| read_codex_token_file(&p));
        let tok = sibling_token.or_else(|| read_codex_token_file(&ps.token_path));
        self.health_socket(sock_path, tok.as_deref(), HEALTH_TIMEOUT_MS)
            .await
    }

    /// Which live kernel mode currently tracks `vm_id` in this supervisor (`PerSlot`, `Shared`, or
    /// `None` if untracked). Read-only (uses non-blocking `try_wait` to detect exited children).
    pub fn slot_owner(&self, vm_id: &str) -> Option<CodexKernelMode> {
        let id = vm_id.trim();
        if id.is_empty() {
            return None;
        }
        {
            let mut per_slot = self.per_slot.lock();
            if let Some(managed) = per_slot.get_mut(id) {
                let alive = match managed.child.as_mut() {
                    Some(child) => matches!(child.try_wait(), Ok(None)),
                    None => pid_alive(managed.pid),
                };
                if alive {
                    return Some(CodexKernelMode::PerSlot);
                }
            }
        }
        if self.account_generations.lock().contains_key(id) {
            return Some(CodexKernelMode::Shared);
        }
        None
    }

    /// Diagnosis probe (#4550): which kernel actually serves `vm_id`, and its health. In shared
    /// mode an account the shared daemon does not know (`404`) may still be served by a per-slot
    /// kernel ([`Self::ensure_codex_kernel`] falls back to ABI 1); a live one is probed and
    /// reported as `PerSlot` with `shared_account_missing`. Read-only: never starts a kernel,
    /// registers an account, writes a token or unlinks a socket.
    pub async fn diagnose_kernel(&self, vm_id: &str) -> CodexKernelDiagnosis {
        self.diagnose_kernel_with_runtime_socket(vm_id, None).await
    }

    /// Like [`Self::diagnose_kernel`], resolving the effective per-slot socket with the same
    /// precedence as inference (`vm.kernel_socket` -> `vm.runtime.codex_kernel_socket` -> default
    /// per-slot socket) and rejecting shared-socket aliasing and per-slot identity mismatches.
    pub async fn diagnose_kernel_with_runtime_socket(
        &self,
        vm_id: &str,
        runtime_socket: Option<&Path>,
    ) -> CodexKernelDiagnosis {
        let owner = self.slot_owner(vm_id);
        let shared_paths = self.shared_paths();
        let ps_paths = self.per_slot_paths(vm_id);
        let explicit_aliased =
            runtime_socket.is_some_and(|p| sockets_alias(p, &shared_paths.sock_path));
        let explicit_custom_override =
            runtime_socket.is_some_and(|p| p != ps_paths.sock_path.as_path());
        // Mirror `codex_uds.rs:1129-1168` exact inference target selection:
        // - If an explicit socket is configured and exists (and doesn't alias shared), probe it.
        // - If an explicit custom socket is missing while shared mode has a shared socket on disk,
        //   inference routes to shared (never to a stale default per-slot socket).
        // - If an explicit custom socket is missing AND (per-slot mode OR no shared socket exists
        //   on disk), inference falls through to an existing default per-slot socket.
        let shared_socket_present =
            self.mode == CodexKernelMode::Shared && shared_paths.sock_path.exists();
        let effective_per_slot_sock: &Path = match runtime_socket {
            Some(p)
                if !explicit_aliased
                    && !p.exists()
                    && !shared_socket_present
                    && ps_paths.sock_path.exists() =>
            {
                &ps_paths.sock_path
            }
            Some(p) => p,
            None => &ps_paths.sock_path,
        };
        let aliased =
            explicit_aliased || sockets_alias(effective_per_slot_sock, &shared_paths.sock_path);

        if let Some(shared) = self.shared_account_health(vm_id).await {
            if shared.status != 404 {
                let healthy = is_healthy_health_response(&shared);
                return CodexKernelDiagnosis {
                    serving_mode: CodexKernelMode::Shared,
                    health: shared,
                    shared_account_missing: None,
                    idle: false,
                    tracked_owner: owner,
                    healthy,
                };
            }
            let missing =
                kernel_error_code(&shared).unwrap_or_else(|| "account_not_found".to_owned());
            // Never probe or accept a per-slot fallback when the slot is explicitly owned by the
            // shared daemon or its socket path aliases the shared daemon socket.
            if owner == Some(CodexKernelMode::Shared) || aliased {
                return CodexKernelDiagnosis {
                    serving_mode: CodexKernelMode::Shared,
                    health: shared,
                    shared_account_missing: Some(missing),
                    idle: false,
                    tracked_owner: owner,
                    healthy: false,
                };
            }
            if !effective_per_slot_sock.exists() {
                return CodexKernelDiagnosis {
                    serving_mode: CodexKernelMode::Shared,
                    health: shared,
                    shared_account_missing: Some(missing),
                    idle: owner.is_none() && !explicit_custom_override,
                    tracked_owner: owner,
                    healthy: false,
                };
            }
            let per_slot = self
                .per_slot_health_socket(vm_id, effective_per_slot_sock)
                .await;
            if is_healthy_per_slot_response(&per_slot, vm_id) {
                return CodexKernelDiagnosis {
                    serving_mode: CodexKernelMode::PerSlot,
                    health: per_slot,
                    shared_account_missing: Some(missing),
                    idle: false,
                    tracked_owner: owner,
                    healthy: true,
                };
            }
            let idle = owner.is_none() && !explicit_custom_override && per_slot.is_not_listening();
            return CodexKernelDiagnosis {
                serving_mode: CodexKernelMode::Shared,
                health: shared,
                shared_account_missing: Some(missing),
                idle,
                tracked_owner: owner,
                healthy: false,
            };
        }

        if owner == Some(CodexKernelMode::Shared) || aliased {
            return CodexKernelDiagnosis {
                serving_mode: self.mode,
                health: CodexUdsJsonResponse::transport_err(
                    "per-slot socket aliases shared daemon or slot is shared-owned",
                ),
                shared_account_missing: None,
                idle: false,
                tracked_owner: owner,
                healthy: false,
            };
        }
        let mut per_slot = self
            .per_slot_health_socket(vm_id, effective_per_slot_sock)
            .await;
        let per_slot_ok = is_healthy_per_slot_response(&per_slot, vm_id);
        if !per_slot_ok && per_slot.ok {
            let reason = if per_slot
                .json
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(is_shared_daemon_health_json)
            {
                "codex_kernel_shared_mismatch"
            } else if is_healthy_health_response(&per_slot) {
                "codex_kernel_vm_mismatch"
            } else {
                "codex_kernel_unhealthy"
            };
            per_slot.ok = false;
            if per_slot.error.is_none() {
                per_slot.error = Some(reason.to_owned());
            }
        }
        let idle = !per_slot_ok
            && self.mode == CodexKernelMode::PerSlot
            && per_slot.is_not_listening()
            && owner.is_none();
        CodexKernelDiagnosis {
            serving_mode: if per_slot_ok {
                CodexKernelMode::PerSlot
            } else {
                self.mode
            },
            health: per_slot,
            shared_account_missing: None,
            idle,
            tracked_owner: owner,
            healthy: per_slot_ok,
        }
    }

    /// The live `env_generation` of `vm_id` in the shared daemon (`GET /internal/v1/accounts`),
    /// `None` when the ref is unknown or only a draining tombstone.
    async fn live_shared_generation(&self, vm_id: &str) -> Option<u64> {
        let accounts = self.list_shared_accounts().await.ok()?;
        accounts.iter().find_map(|item| {
            let same = item.get("ref").and_then(Value::as_str).map(str::trim) == Some(vm_id);
            let draining = item.get("state").and_then(Value::as_str) == Some("draining");
            (same && !draining)
                .then(|| item.get("env_generation").and_then(Value::as_u64))
                .flatten()
                .filter(|&g| g >= 1)
        })
    }

    /// The registered generation of `vm`'s account, registering it first (`upsert`) when the
    /// shared daemon does not know it yet (Node `tryUpsertSharedCodex` before every account op).
    async fn registered_generation(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<u64, CodexKernelOpError> {
        let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if vm_id.is_empty() {
            return Err(CodexKernelOpError::new(
                400,
                "invalid_request",
                "vm_id required",
            ));
        }
        if let Some(g) = self.live_shared_generation(vm_id).await {
            return Ok(g);
        }
        self.upsert_shared_codex_account(vm, routing)
            .await
            .map_err(account_upsert_error)
    }

    /// `credential_generation` of the account's credential file as the kernel sees it
    /// (`GET /internal/v1/accounts/{ref}/health`): `null` (no file yet) is generation 0.
    async fn shared_credential_generation(
        &self,
        handle: &CodexKernelHandle,
        vm_id: &str,
    ) -> Result<u64, CodexKernelOpError> {
        let path = format!(
            "/internal/v1/accounts/{}/health",
            encode_path_segment(vm_id)
        );
        let resp = codex_uds_json_request(
            &handle.socket_path,
            Method::GET,
            &path,
            handle.token.as_deref(),
            None,
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await;
        if !(200..300).contains(&resp.status) {
            return Err(CodexKernelOpError::from_resp(
                &resp,
                "account_health_failed",
            ));
        }
        match resp
            .json
            .as_ref()
            .and_then(|j| j.as_object())
            .and_then(|o| o.get("credential_generation"))
        {
            Some(Value::Null) => Ok(0),
            Some(v) => v.as_u64().ok_or_else(|| {
                CodexKernelOpError::new(
                    502,
                    "invalid_health_response",
                    "codex kernel health response has an invalid credential_generation",
                )
            }),
            None => Err(CodexKernelOpError::new(
                502,
                "invalid_health_response",
                "codex kernel health response missing credential_generation",
            )),
        }
    }

    /// A package import's Codex credential (`writeCodexPackageCredential`): in shared mode the
    /// kernel commits it (`push_shared_credential`) → `Ok(true)`. `Ok(false)` only where Node
    /// falls back to the per-slot file (per-slot mode, or `upsertSharedCodexAccount` →
    /// `bin_missing` / `abi2_unsupported`: no executable binary, or one without shared ABI 2 —
    /// the same gate as [`Self::ensure_codex_kernel`]); the caller then writes the file itself.
    /// Every other failure (kernel down, upsert or `CredentialPut` refused) is returned and
    /// nothing is written: a shared kernel may own the file.
    pub async fn import_package_credential(
        &self,
        vm: &Value,
        routing: &Value,
        account: &Map<String, Value>,
    ) -> Result<bool, CodexKernelOpError> {
        if self.mode() != CodexKernelMode::Shared {
            return Ok(false);
        }
        if !self.kernel_supports_shared_abi2().await {
            tracing::warn!(
                "codex kernel binary missing or without shared ABI 2; package import writes codex-credentials.json directly"
            );
            return Ok(false);
        }
        self.push_shared_credential(vm, routing, account)
            .await
            .map(|_| true)
    }

    /// Import or replace `vm`'s credential through the shared daemon, the single writer of
    /// `codex-credentials.json` (`PUT /internal/v1/accounts/{ref}/credential`, 0.5.9
    /// `CredentialPut { env_generation, credential, expected_credential_generation }`).
    ///
    /// The account is registered first when the daemon does not know it. `expected_credential_
    /// generation` is read from the account health; one `409` (`generation_conflict` on the
    /// credential CAS, `account_generation_mismatch` on the environment) re-reads the generations
    /// and retries once, like Node `importCodexAccountCredential`.
    pub async fn push_shared_credential(
        &self,
        vm: &Value,
        routing: &Value,
        account: &Map<String, Value>,
    ) -> Result<CredentialPushAck, CodexKernelOpError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let credential = credential_put_payload(account);
        if credential
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            // 0.5.9 `stored::import`: "credential needs an access_token".
            return Err(CodexKernelOpError::new(
                400,
                "invalid_request",
                "credential needs an access_token",
            ));
        }
        // A missing daemon can permit a local credential write. A disconnected
        // node must take precedence, even if its account is already registered.
        crate::cp_routes::vm_codex::node_credential_proxy(vm)
            .map_err(|code| account_upsert_error(code.to_owned()))?;
        let handle = self
            .ensure_shared_codex_kernel(routing)
            .await
            .map_err(|e| CodexKernelOpError::new(503, "codex_kernel_unavailable", e))?;
        let mut env_generation = self.registered_generation(vm, routing).await?;
        let path = format!(
            "/internal/v1/accounts/{}/credential",
            encode_path_segment(&vm_id)
        );
        let mut last: Option<CodexKernelOpError> = None;
        for attempt in 0..2u32 {
            let expected = self.shared_credential_generation(&handle, &vm_id).await?;
            let body = json!({
                "env_generation": env_generation,
                "credential": Value::Object(credential.clone()),
                "expected_credential_generation": expected,
            });
            let resp = codex_uds_json_request(
                &handle.socket_path,
                Method::PUT,
                &path,
                handle.token.as_deref(),
                Some(&body),
                Duration::from_millis(ADMIN_TIMEOUT_MS),
            )
            .await;
            if resp.ok {
                let generation = resp
                    .json
                    .as_ref()
                    .and_then(|j| j.get("credential_generation"))
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        CodexKernelOpError::new(
                            502,
                            "invalid_credential_ack",
                            "codex kernel CredentialAck missing credential_generation",
                        )
                    })?;
                return Ok(CredentialPushAck {
                    env_generation,
                    credential_generation: generation,
                });
            }
            let err = CodexKernelOpError::from_resp(&resp, "codex_credential_import_failed");
            if attempt == 0 && resp.status == 409 {
                match err.code.as_str() {
                    "generation_conflict" => {
                        last = Some(err);
                        continue;
                    }
                    "account_generation_mismatch" => {
                        env_generation = self.registered_generation(vm, routing).await?;
                        last = Some(err);
                        continue;
                    }
                    _ => {}
                }
            }
            if attempt == 0 && resp.status == 404 && err.code == "account_unknown" {
                env_generation = self
                    .upsert_shared_codex_account(vm, routing)
                    .await
                    .map_err(account_upsert_error)?;
                last = Some(err);
                continue;
            }
            return Err(err);
        }
        Err(last.unwrap_or_else(|| {
            CodexKernelOpError::new(502, "codex_credential_import_failed", "retry exhausted")
        }))
    }

    /// Force an OAuth refresh inside the shared daemon (`POST /internal/v1/accounts/{ref}/ops/refresh`,
    /// 0.5.9 `OperationRequest { env_generation }`). The kernel rotates and writes the credential
    /// itself and answers `RefreshAck` without any token.
    ///
    /// Only a `409 account_generation_mismatch` (always `x-kin-upstream-sent: 0`) or a
    /// `404 account_unknown` is retried, once, after re-reading / re-registering the account. A
    /// `refresh_failed` / transport failure is never re-sent: the refresh may have reached the
    /// token endpoint and a second one would burn the rotated refresh token (ABI2.md §4.4).
    pub async fn refresh_shared_account(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<RefreshPushAck, CodexKernelOpError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        // A live registration may predate the control plane's current loopback listener.
        let node_local = vm2_hostports::host::node_id(vm).is_some()
            && crate::cp_routes::vm_codex::is_local_egress_proxy(vm.get("proxy"));
        let node_generation = if node_local {
            Some(
                self.upsert_shared_codex_account(vm, routing)
                    .await
                    .map_err(account_upsert_error)?,
            )
        } else {
            None
        };
        let handle = self
            .ensure_shared_codex_kernel(routing)
            .await
            .map_err(|e| CodexKernelOpError::new(503, "codex_kernel_unavailable", e))?;
        let mut env_generation = match node_generation {
            Some(generation) => generation,
            None => self.registered_generation(vm, routing).await?,
        };
        let path = format!(
            "/internal/v1/accounts/{}/ops/refresh",
            encode_path_segment(&vm_id)
        );
        for attempt in 0..2u32 {
            let body = json!({ "env_generation": env_generation });
            let resp = codex_uds_json_request(
                &handle.socket_path,
                Method::POST,
                &path,
                handle.token.as_deref(),
                Some(&body),
                Duration::from_secs(60),
            )
            .await;
            if resp.ok {
                let j = resp.json.as_ref();
                return Ok(RefreshPushAck {
                    env_generation,
                    credential_generation: j
                        .and_then(|j| j.get("credential_generation"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    expires_at: j.and_then(|j| j.get("expires_at")).and_then(Value::as_u64),
                });
            }
            let err = CodexKernelOpError::from_resp(&resp, "refresh_failed");
            if !node_local
                && attempt == 0
                && resp.status == 409
                && err.code == "account_generation_mismatch"
            {
                if let Some(g) = self.live_shared_generation(&vm_id).await {
                    env_generation = g;
                    continue;
                }
            }
            if attempt == 0 && resp.status == 404 && err.code == "account_unknown" {
                env_generation = self
                    .upsert_shared_codex_account(vm, routing)
                    .await
                    .map_err(account_upsert_error)?;
                continue;
            }
            return Err(err);
        }
        Err(CodexKernelOpError::new(
            502,
            "refresh_failed",
            "codex kernel refresh retry exhausted",
        ))
    }

    // ------------------------------------------------------------------------
    // Single-Writer Red Line & Detached Process Stopping (`codex-kernel-owner`)
    // ------------------------------------------------------------------------

    /// True if a live per-slot `kin-codex-kernel` is still serving `<vm_id>/run/codex-kernel.sock`.
    /// Only unambiguously stale sockets (`ECONNREFUSED`) are cleaned up via CAS `(dev, ino)` unlink;
    /// live, saturated, or ambiguous listeners are treated as alive (`true`) fail-closed (`P1-11`).
    pub async fn has_residual_per_slot_kernel(&self, vm_id: &str) -> bool {
        let paths = self.per_slot_paths(vm_id);
        let Some(stat_key) = socket_stat_key(&paths.sock_path) else {
            return false;
        };
        let tok = read_codex_token_file(&paths.token_path);
        let health = self
            .health_socket(&paths.sock_path, tok.as_deref(), 800)
            .await;
        if health.ok || health.status > 0 {
            return true;
        }
        match tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::UnixStream::connect(&paths.sock_path),
        )
        .await
        {
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                let _ = cas_unlink_socket(&paths.sock_path, stat_key);
                false
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
            _ => true,
        }
    }

    /// Single-writer invariant: stop and wait for any residual per-slot ABI 1 daemon on `vm_id`
    /// before registering or touching `vm_id` in the shared ABI 2 host daemon.
    pub async fn ensure_per_slot_stopped_before_shared(&self, vm_id: &str) -> Result<(), String> {
        if !self.has_residual_per_slot_kernel(vm_id).await {
            return Ok(());
        }
        self.stop_per_slot_codex_kernel(vm_id).await?;
        if self.has_residual_per_slot_kernel(vm_id).await {
            return Err(format!(
                "single-writer red line: residual per-slot codex kernel still alive for {vm_id}"
            ));
        }
        Ok(())
    }

    /// Runs `kin-gateway codex-kernel-owner`. `/proc/self/exe` stays this build even after the
    /// file under `bin/` has been replaced by an upgrade.
    #[cfg(not(test))]
    fn owner_helper(&self) -> Option<Command> {
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg0("kin-gateway")
            .arg(crate::cli_ops::codex_kernel_owner::NAME);
        Some(cmd)
    }

    /// The test binary is not `kin-gateway`: tests supply a stub, or nothing is signalled.
    #[cfg(test)]
    fn owner_helper(&self) -> Option<Command> {
        let mut cmd = Command::new("sh");
        cmd.arg(self.owner_stub.as_ref()?);
        Some(cmd)
    }

    /// Stop a detached `kin-codex-kernel` process via `codex-kernel-owner` when we did
    /// not spawn it directly (e.g., adopted across handover or blue-green switch).
    async fn stop_detached_kernel(
        &self,
        sock_path: &Path,
        cfg_path: &Path,
        term_ms: u64,
        kill_ms: u64,
    ) -> bool {
        let Some(mut cmd) = self.owner_helper() else {
            return false;
        };
        cmd.arg(sock_path.to_string_lossy().as_ref())
            .arg(cfg_path.to_string_lossy().as_ref())
            .arg(term_ms.to_string())
            .arg(kill_ms.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let timeout_dur =
            Duration::from_millis(term_ms.saturating_add(kill_ms).saturating_add(3000));
        let fut = tokio::task::spawn_blocking(move || cmd.output());
        match tokio::time::timeout(timeout_dur, fut).await {
            Ok(Ok(Ok(out))) => parse_codex_owner_helper_output(&out),
            _ => false,
        }
    }

    /// Gracefully stop a verified locally-owned child (SIGTERM -> wait -> SIGKILL) and clean up
    /// its owned socket. Returns `true` if teardown succeeded (or nothing remained to stop),
    /// `false` if termination failed or `codex-kernel-owner` rejected/failed to verify owner.
    ///
    /// Safety (`P0` / `P1-8` / `P1-10` / `P1-11` / `P1-I`):
    /// - Signals ONLY a verified locally-owned `Child` handle (`!mc.adopted && mc.child.is_some()`).
    ///   NEVER sends signals to an adopted peer-reported numeric PID (`mc.adopted == true` or
    ///   `mc.child.is_none()`), which in blue/green containers can collide with an unrelated local
    ///   process in a different PID namespace!
    /// - Only unlinks `sock_path` if `mc.socket_key` matches the current inode on disk after our
    ///   owned child has exited.
    /// - When no locally-owned `Child` handle exists and `allow_detached_stop` is `false` (normal
    ///   shutdown / Standby), never signals detached processes or unlinks `sock_path`.
    /// - When `allow_detached_stop` is `true` (explicit exclusive-Leader stale recycle or
    ///   authorized per-slot cleanup), delegates to `stop_detached_kernel` (which requires BOTH
    ///   exit code 0 AND JSON `{"ok": true}` from `codex-kernel-owner`) and only CAS-unlinks
    ///   `sock_path` if termination succeeded AND the inode still matches `pre_key`.
    async fn finish_codex_recycle(
        &self,
        managed: Option<ManagedChild>,
        sock_path: &Path,
        cfg_path: &Path,
        term_ms: u64,
        kill_ms: u64,
        allow_detached_stop: bool,
    ) -> bool {
        if let Some(mc) = managed
            && !mc.adopted
            && let Some(mut child) = mc.child
        {
            let pid = child.id();
            let owned_key = mc.socket_key;
            let mut exited = matches!(child.try_wait(), Ok(Some(_)));
            if !exited {
                let _ = send_signal(pid, libc::SIGTERM);
                let deadline = Instant::now() + Duration::from_millis(term_ms);
                while Instant::now() < deadline {
                    if let Ok(Some(_)) = child.try_wait() {
                        exited = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            if !exited {
                let _ = send_signal(pid, libc::SIGKILL);
                let kill_deadline = Instant::now() + Duration::from_millis(kill_ms);
                while Instant::now() < kill_deadline {
                    if let Ok(Some(_)) = child.try_wait() {
                        exited = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            if !exited {
                exited = matches!(child.try_wait(), Ok(Some(_)));
            }
            if exited && let Some(key) = owned_key {
                let _ = cas_unlink_socket(sock_path, key);
            }
            return exited;
        }
        // Adopted peer daemon (`adopted == true`, no verified local Child) or untracked residual:
        // NEVER signal a peer-reported numeric PID. Only use local ownership verification when
        // `allow_detached_stop` is explicitly authorized!
        if allow_detached_stop && sock_path.exists() {
            let pre_key = socket_stat_key(sock_path);
            let stopped = self
                .stop_detached_kernel(sock_path, cfg_path, term_ms, kill_ms)
                .await;
            if stopped && let Some(key) = pre_key {
                let _ = cas_unlink_socket(sock_path, key);
            }
            return stopped;
        }
        true
    }

    // ------------------------------------------------------------------------
    // Shared ABI 2 Host Daemon Lifecycle
    // ------------------------------------------------------------------------

    /// Ensure the shared ABI 2 `kin-codex-kernel --shared` daemon is up and healthy.
    ///
    /// Adoption clears legacy prewarming and refreshes registered local account limits.
    pub async fn ensure_shared_codex_kernel(
        &self,
        routing: &Value,
    ) -> Result<CodexKernelHandle, String> {
        if self.shutting_down.load(Ordering::Relaxed) {
            return Err("codex supervisor is shutting down".to_owned());
        }
        let paths = self.shared_paths();
        // Acquire bounded, cancellable cross-process flock BEFORE the async Tokio mutex so we
        // never hold a Tokio mutex across blocking flock I/O or starve shutdown/callers.
        let _cross_proc_flock = acquire_shared_socket_flock_bounded(
            &paths.sock_path,
            Duration::from_secs(10),
            &self.shutting_down,
        )
        .await?;
        let _guard = self.shared_lock.lock().await;
        if self.shutting_down.load(Ordering::Relaxed) {
            return Err("codex supervisor is shutting down".to_owned());
        }
        let (bin_path, _source) = self.resolve_bin_path();
        let token = ensure_random_token_file(&paths.token_path)
            .map_err(|e| format!("create shared codex token failed: {e}"))?;

        // 1. Check if an existing daemon is already alive and healthy on the shared socket.
        // P1-8: Capture socket identity `(dev, ino)` BEFORE probing so we never unlink a newly
        // replaced socket after an ambiguous/stale probe!
        if let Some(pre_stat_key) = socket_stat_key(&paths.sock_path) {
            let health = self
                .health_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                .await;
            if health.ok {
                let desc = self
                    .describe_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                    .await;
                if desc.shared_abi2 {
                    let pid = health
                        .json
                        .as_ref()
                        .and_then(|v| v.get("pid"))
                        .and_then(Value::as_u64)
                        .map(|n| n as u32);
                    let marker_digest = fs::read_to_string(&paths.bin_marker_path)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    let sock_key = socket_stat_key(&paths.sock_path).or(Some(pre_stat_key));
                    if self.shared.lock().child.as_ref().and_then(|c| c.socket_key) != sock_key {
                        let result = self.sync_warm_settings(routing, Some(&desc), None).await;
                        if result["status"] != "applied" {
                            warn!(status = ?result["status"], "shared Codex warm settings not confirmed on adoption");
                        }
                    }
                    let mut st = self.shared.lock();
                    if st.child.is_none() {
                        self.stats.shared_adopts.fetch_add(1, Ordering::Relaxed);
                        st.child = pid.map(|p| ManagedChild {
                            pid: p,
                            child: None,
                            // P2-2 (N7): Never stamp the installed binary's digest onto an
                            // adopted daemon whose marker is missing — treat missing marker as
                            // unknown (`None`) so stale-binary replacement still runs!
                            bin_digest: marker_digest,
                            started_at_ms: now_ms(),
                            adopted: true,
                            socket_key: sock_key,
                        });
                    } else if let Some(ref mut mc) = st.child
                        && mc.socket_key.is_none()
                    {
                        mc.socket_key = sock_key;
                    }
                    st.abi_version = desc.abi_version;
                    st.capabilities = desc.capabilities;
                    st.version = desc.version;
                    st.last_error = None;
                    return Ok(CodexKernelHandle {
                        mode: CodexKernelMode::Shared,
                        socket_path: paths.sock_path,
                        token: Some(token),
                        account_ref: String::new(),
                        env_generation: 0,
                        pid,
                        abi_version: st.abi_version,
                    });
                }
            } else {
                // P1-8: Fail closed on ANY live, saturated, timed-out, or ambiguous connect result!
                // ONLY unlink when connect returns unambiguous `ECONNREFUSED` AND the socket inode
                // STILL matches the `pre_stat_key` captured BEFORE probing.
                match tokio::time::timeout(
                    Duration::from_millis(500),
                    tokio::net::UnixStream::connect(&paths.sock_path),
                )
                .await
                {
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        let _ = cas_unlink_socket(&paths.sock_path, pre_stat_key);
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(Ok(_)) => {
                        self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
                        let msg = "shared codex socket is still held by an active peer".to_owned();
                        self.shared.lock().last_error = Some(msg.clone());
                        return Err(msg);
                    }
                    Err(_) => {
                        self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
                        let msg =
                            "shared codex socket connect timed out (saturated active peer); refusing unlink"
                                .to_owned();
                        self.shared.lock().last_error = Some(msg.clone());
                        return Err(msg);
                    }
                    Ok(Err(e)) => {
                        self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
                        let msg =
                            format!("shared codex socket probe ambiguous ({e}); refusing unlink");
                        self.shared.lock().last_error = Some(msg.clone());
                        return Err(msg);
                    }
                }
            }
        }

        // 2. Check binary exists and is executable.
        if !is_executable_file(&bin_path) {
            self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
            let msg = format!(
                "kin-codex-kernel binary not found or not executable: {}",
                bin_path.display()
            );
            self.shared.lock().last_error = Some(msg.clone());
            return Err(msg);
        }

        // 3. Enforce restart storm circuit breaker (5 restarts in 60s).
        let now = now_ms();
        {
            let mut st = self.shared.lock();
            st.restart_timestamps
                .retain(|&ts| now.saturating_sub(ts) < RESTART_WINDOW_MS);
            if st.restart_timestamps.len() >= MAX_RESTARTS_WINDOW {
                self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
                let msg =
                    "shared codex kernel restart limit exceeded (5 restarts in 60s)".to_owned();
                st.last_error = Some(msg.clone());
                return Err(msg);
            }
            st.restart_timestamps.push(now);
        }

        // 4. Write shared daemon config JSON and spawn detached process.
        fs::create_dir_all(&paths.run_dir)
            .map_err(|e| format!("create shared run dir failed: {e}"))?;
        let saved = self.saved_routing().await?;
        let cfg_doc = build_shared_kernel_config_doc_with_routing(
            &paths.sock_path,
            &token,
            self.test_oauth_token_url(),
            Some(saved.as_ref().unwrap_or(routing)),
        );
        let cfg_bytes = serde_json::to_vec_pretty(&cfg_doc)
            .map_err(|e| format!("serialize shared codex config failed: {e}"))?;
        atomic_write_file(&paths.cfg_path, &cfg_bytes, 0o600)
            .map_err(|e| format!("write shared codex config failed: {e}"))?;

        let log_offset = fs::metadata(&paths.log_path).map(|m| m.len()).unwrap_or(0);
        let log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log_path)
            .ok();
        let stdout_cfg = log_file
            .as_ref()
            .and_then(|f| f.try_clone().ok())
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);
        let stderr_cfg = log_file.map(Stdio::from).unwrap_or_else(Stdio::null);

        let mut cmd = Command::new(&bin_path);
        cmd.arg("--shared")
            .arg(&paths.cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg)
            .process_group(0);

        let mut child = spawn_retrying_etxtbsy(&mut cmd).await.map_err(|e| {
            self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
            let msg = format!("spawn shared kin-codex-kernel failed: {e}");
            self.shared.lock().last_error = Some(msg.clone());
            msg
        })?;
        let pid = child.id();
        self.stats.shared_starts.fetch_add(1, Ordering::Relaxed);

        // 5. Wait for `/internal/health` + `/internal/v1/describe`.
        let deadline = Instant::now() + Duration::from_millis(STARTUP_TIMEOUT_MS);
        let mut desc_ok: Option<CodexProbeResult> = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
                let detail = read_log_tail_since(&paths.log_path, log_offset);
                let reason = classify_kernel_premature_exit(detail.as_deref());
                let msg =
                    format!("shared kin-codex-kernel exited prematurely: {reason} ({status})");
                warn!(
                    pid,
                    status = %status,
                    reason,
                    log_path = %paths.log_path.display(),
                    "shared kin-codex-kernel exited prematurely"
                );
                self.shared.lock().last_error = Some(msg.clone());
                return Err(msg);
            }
            if paths.sock_path.exists() {
                let health = self
                    .health_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                    .await;
                if health.ok {
                    let desc = self
                        .describe_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                        .await;
                    if desc.ok {
                        desc_ok = Some(desc);
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let Some(desc) = desc_ok else {
            let managed = ManagedChild {
                pid,
                child: Some(child),
                bin_digest: None,
                started_at_ms: now,
                adopted: false,
                socket_key: socket_stat_key(&paths.sock_path),
            };
            self.finish_codex_recycle(
                Some(managed),
                &paths.sock_path,
                &paths.cfg_path,
                2_000,
                1_000,
                false,
            )
            .await;
            self.stats.shared_failures.fetch_add(1, Ordering::Relaxed);
            let msg = format!(
                "shared kin-codex-kernel did not become healthy within {STARTUP_TIMEOUT_MS}ms"
            );
            self.shared.lock().last_error = Some(msg.clone());
            return Err(msg);
        };

        let digest = self.bin_digest_for(&bin_path);
        if let Some(ref d) = digest {
            let _ = atomic_write_file(&paths.bin_marker_path, format!("{d}\n").as_bytes(), 0o644);
        }
        if let Some(fp) = FileFingerprint::of(&bin_path) {
            self.abi2_cap_cache.lock().insert(fp, desc.shared_abi2);
        }

        let sock_key = socket_stat_key(&paths.sock_path);
        {
            let mut st = self.shared.lock();
            st.child = Some(ManagedChild {
                pid,
                child: Some(child),
                bin_digest: digest,
                started_at_ms: now,
                adopted: false,
                socket_key: sock_key,
            });
            st.abi_version = desc.abi_version;
            st.capabilities = desc.capabilities.clone();
            st.version = desc.version.clone();
            st.last_error = None;
        }

        info!(
            pid,
            abi_version = desc.abi_version,
            shared_abi2 = desc.shared_abi2,
            socket = %paths.sock_path.display(),
            "shared kin-codex-kernel ready"
        );

        Ok(CodexKernelHandle {
            mode: CodexKernelMode::Shared,
            socket_path: paths.sock_path,
            token: Some(token),
            account_ref: String::new(),
            env_generation: 0,
            pid: Some(pid),
            abi_version: desc.abi_version,
        })
    }

    fn kernel_proxy(vm: &Value) -> Result<(String, bool), &'static str> {
        match crate::cp_routes::vm_codex::node_credential_proxy(vm)? {
            Some(url) => Ok((url, true)),
            None => Ok(resolve_slot_proxy(vm)),
        }
    }

    /// Build the shared ABI 2 `AccountEnv` payload for a Codex VM (`buildSharedAccountEnv`).
    pub fn build_shared_account_spec(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<Value, &'static str> {
        let (proxy_url, proxy_required) = Self::kernel_proxy(vm)?;
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let ps = self.per_slot_paths(&vm_id);
        let identity = resolve_codex_identity(&self.project_root, vm, &ps.installation_id_path);
        let device_id = identity.device_id;
        let enabled = vm.get("enabled").and_then(Value::as_bool) != Some(false);
        let env_generation = vm
            .get("slot_epoch")
            .and_then(Value::as_u64)
            .map(|e| e.saturating_add(1))
            .unwrap_or(1)
            .max(1);

        let mut spec = Map::new();
        spec.insert("ref".into(), json!(vm_id));
        spec.insert("env_generation".into(), json!(env_generation));
        spec.insert("expected_env_generation".into(), json!(0u64));
        spec.insert("enabled".into(), json!(enabled));
        spec.insert(
            "credential_path".into(),
            json!(ps.cred_path.to_string_lossy()),
        );
        spec.insert("device_id".into(), json!(device_id));
        if let Some(tr) = identity.telemetry_runtime {
            spec.insert("telemetry_runtime".into(), tr);
        }
        spec.insert("proxy_url".into(), json!(proxy_url));
        spec.insert("proxy_required".into(), json!(proxy_required));
        Self::account_limits(&mut spec, vm, routing, true);
        Ok(Value::Object(spec))
    }

    fn account_limits(spec: &mut Map<String, Value>, vm: &Value, routing: &Value, capable: bool) {
        let limits = vm2_core::routing::capacity::Capacity::resolve(routing, vm, None, true);
        let concurrency = limits.max_concurrency().as_f64().unwrap_or(0.0);
        let warm = vm2_schedcfg::codex::account_warm(
            routing,
            vm,
            &limits,
            codex_upstream_transport(routing) == "http",
        );
        // Only request admission includes sticky overflow and headroom for cancelled turns.
        let max_concurrency = (concurrency as u32)
            .saturating_add(limits.sticky_overflow())
            .saturating_add(DEFAULT_ACCOUNT_CONCURRENCY);
        spec.insert(
            "max_request_bytes".into(),
            json!(max_request_bytes_for_routing(routing)),
        );
        spec.insert("max_concurrency".into(), json!(max_concurrency));
        spec.insert("ws_warm_limit".into(), json!(warm.limit));
        if capable {
            spec.insert("ws_warm_target".into(), json!(warm.target));
        } else {
            spec.remove("ws_warm_target");
        }
    }

    // An upsert or startup scan can wait behind a panel save. Refresh capacity only,
    // preserving the identity and proxy chosen by the lifecycle operation.
    fn registration_limits(
        &self,
        spec: &mut Value,
        vm: &Value,
        routing: &Value,
    ) -> Result<(), &'static str> {
        let current = if self.routing_file.is_some()
            && let Some(id) = spec["ref"]
                .as_str()
                .filter(|s| vm2_slot::vm_file::is_valid_vm_id(s))
        {
            let store = vm2_slot::vm_file::VmStore::new(
                self.project_root.to_string_lossy(),
                Arc::new(vm2_slot::util::SystemClock),
            );
            store
                .read(id)
                .map_err(|_| "account_policy_unreadable")?
                .map(|raw| {
                    vm2_slot::json_bridge::to_serde(
                        &vm2_slot::jscompat_local::json::JsValue::Object(raw),
                    )
                })
        } else {
            None
        };
        Self::account_limits(
            spec.as_object_mut().ok_or("invalid_account_spec")?,
            current.as_ref().unwrap_or(vm),
            routing,
            self.supports_account_warm(),
        );
        Ok(())
    }

    async fn fetch_shared_registry_snapshot(
        &self,
        sock_path: &Path,
        token: Option<&str>,
    ) -> Option<(Option<String>, String, HashMap<String, u64>)> {
        let resp = codex_uds_json_request(
            sock_path,
            Method::GET,
            "/internal/v1/accounts",
            token,
            None,
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await;
        if !resp.ok {
            return None;
        }
        let json = resp.json.as_ref()?;
        let revision = json
            .get("registry_revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let state = json
            .get("registry_state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut gens = HashMap::new();
        for item in json.get("accounts")?.as_array()? {
            let id = item["ref"].as_str()?.trim();
            let generation = item["env_generation"].as_u64()?;
            if id.is_empty() || generation == 0 || gens.insert(id.to_owned(), generation).is_some()
            {
                return None;
            }
        }
        Some((revision, state, gens))
    }

    async fn saved_routing(&self) -> Result<Option<Value>, &'static str> {
        let Some(path) = &self.routing_file else {
            return Ok(None);
        };
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| "routing_read_failed")?;
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .map(Some)
            .ok_or("routing_invalid")
    }

    fn supports_account_warm(&self) -> bool {
        let state = self.shared.lock();
        state.abi_version == 2
            && state
                .capabilities
                .iter()
                .any(|c| c == ACCOUNT_WARM_CAPABILITY)
    }

    /// Called under the panel's persist queue with the complete, merged routing document.
    /// Never call ensure here: the socket and token must already exist.
    pub(crate) async fn reload_shared_warm_settings(&self, routing: &Value) -> Value {
        let _guard = self.shared_lock.lock().await;
        self.sync_warm_settings(routing, None, None).await
    }

    pub(crate) async fn reload_account_warm(&self, routing: &Value, id: &str) -> Value {
        let _guard = self.shared_lock.lock().await;
        self.sync_warm_settings(routing, None, Some(id)).await
    }

    async fn sync_warm_settings(
        &self,
        routing: &Value,
        adopting: Option<&CodexProbeResult>,
        account: Option<&str>,
    ) -> Value {
        if self.mode != CodexKernelMode::Shared {
            return json!({"status":"unsupported"});
        }
        // Read after acquiring shared_lock. A late older task must not undo a newer save.
        let Ok(saved) = self.saved_routing().await else {
            return json!({"status":"failed"});
        };
        let routing = saved.as_ref().unwrap_or(routing);
        let desired = &Value::Object(config::warm_settings(routing));
        let paths = self.shared_paths();
        let sock = &paths.sock_path;
        let failed = || json!({"status":"failed"});
        if self.shutting_down.load(Ordering::Acquire) {
            return failed();
        }
        if matches!(sock.try_exists(), Ok(false)) {
            return json!({"status":"not_running"});
        }
        let Some(key) = socket_stat_key(sock) else {
            return failed();
        };
        let Some(token) = read_codex_token_file(&paths.token_path) else {
            return failed();
        };
        let probe;
        let desc = match adopting {
            Some(desc) => desc,
            None => {
                probe = self
                    .describe_socket(sock, Some(&token), HEALTH_TIMEOUT_MS)
                    .await;
                &probe
            }
        };
        if !desc.ok {
            return failed();
        }
        if !desc.shared_abi2 {
            return json!({"status":"unsupported"});
        }
        if desc.abi_version != 2 || !desc.capabilities.iter().any(|c| c == "ws_warm_reload") {
            // Keep the legacy request/concurrency limits current even on old ABI 2 hosts.
            if self
                .refresh_registered_limits(routing, false, account)
                .await
                == "failed"
            {
                return failed();
            }
            return json!({"status":"unsupported"});
        }
        // Never forward a kernel response, error string or transport details to the panel.
        let token = token.as_str();
        let request = |method, body| async move {
            let resp = codex_uds_json_request(
                sock,
                method,
                "/internal/v1/ws/warm-settings",
                Some(token),
                body,
                Duration::from_millis(HEALTH_TIMEOUT_MS),
            )
            .await;
            if resp.status != 200 || socket_stat_key(sock) != Some(key) {
                return None;
            }
            let v = resp.json?;
            let target = v["warm_target"].as_u64()?;
            let ttl = v["sticky_ttl_ms"].as_u64()?;
            let limit = v["warm_account_limit"].as_u64()?;
            (target <= 128 && ttl <= 604_800_000 && limit <= u32::MAX as u64).then(
                || json!({"warm_target":target,"sticky_ttl_ms":ttl,"warm_account_limit":limit}),
            )
        };
        let Some(mut live) = request(Method::GET, None).await else {
            return failed();
        };
        if &live != desired {
            if request(Method::PUT, Some(desired)).await.as_ref() != Some(desired) {
                return failed();
            }
            let Some(readback) = request(Method::GET, None).await else {
                return failed();
            };
            live = readback;
        }
        if &live != desired {
            return failed();
        }
        // A reload-only daemon can clear an old pool, but cannot apply per-account policy.
        let capable = desc
            .capabilities
            .iter()
            .any(|c| c == ACCOUNT_WARM_CAPABILITY);
        let updated = self
            .refresh_registered_limits(routing, capable, account)
            .await;
        let status = match updated {
            _ if socket_stat_key(sock) != Some(key) || updated == "failed" => "failed",
            _ if !capable => "unsupported",
            "no_accounts" if account.is_some() => "not_running",
            "updated" | "no_accounts" => "applied",
            other => other,
        };
        json!({"status":status,"effective":live})
    }

    /// Refresh live ABI 2 registrations on a request-size or capacity change. A save must
    /// neither start a kernel nor reconcile (and potentially remove) unrelated slots.
    pub(crate) async fn reload_shared_request_limit(&self, routing: &Value) -> &'static str {
        let _guard = self.shared_lock.lock().await;
        let paths = self.shared_paths();
        if !paths.sock_path.exists() {
            return "not_running";
        }
        let token = read_codex_token_file(&paths.token_path);
        let desc = self
            .describe_socket(&paths.sock_path, token.as_deref(), HEALTH_TIMEOUT_MS)
            .await;
        if !desc.shared_abi2 {
            return "failed";
        }
        let capable = desc.abi_version == 2
            && desc
                .capabilities
                .iter()
                .any(|c| c == ACCOUNT_WARM_CAPABILITY);
        let Ok(saved) = self.saved_routing().await else {
            return "failed";
        };
        self.refresh_registered_limits(saved.as_ref().unwrap_or(routing), capable, None)
            .await
    }

    async fn refresh_registered_limits(
        &self,
        routing: &Value,
        capable: bool,
        account: Option<&str>,
    ) -> &'static str {
        use futures_util::{StreamExt, stream};

        if self.mode != CodexKernelMode::Shared {
            return "unsupported";
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return "failed";
        }
        let paths = self.shared_paths();
        if matches!(paths.sock_path.try_exists(), Ok(false)) {
            return "not_running";
        }
        let refresh = async {
            let _guard = self.limit_refresh.write().await;
            let token = read_codex_token_file(&paths.token_path);
            if token.is_none() {
                return "failed";
            }
            let Some((_, _, gens)) = self
                .fetch_shared_registry_snapshot(&paths.sock_path, token.as_deref())
                .await
            else {
                warn!("could not read shared Codex registry for request limit reload");
                return "failed";
            };
            if gens.is_empty() {
                return "no_accounts";
            }
            let failed = &AtomicBool::new(false);
            let expected = &Mutex::new(HashMap::new());
            let global = vm2_schedcfg::codex::warm_account_limit(routing);
            let records = local_codex_vm_records(&self.project_root, false);
            let gens = &gens;
            let paths = &paths;
            let token = &token;
            stream::iter(records)
                .for_each_concurrent(8, |vm| async move {
                    let Some(id) = vm["id"].as_str() else { return };
                    let Some(&generation) = gens.get(id) else {
                        return;
                    };
                    if account.is_some_and(|selected| selected != id)
                        || vm["status"] != "running"
                        || self.slot_owner(id) == Some(CodexKernelMode::PerSlot)
                    {
                        return;
                    }
                    let Some(next) = generation.checked_add(1) else {
                        failed.store(true, Ordering::Relaxed);
                        return;
                    };
                    let mut spec = match self.build_shared_account_spec(&vm, routing) {
                        Ok(spec) => spec,
                        Err(code) => {
                            failed.store(true, Ordering::Relaxed);
                            warn!(vm_id = %id, code, "shared Codex request limit reload failed");
                            return;
                        }
                    };
                    spec["expected_env_generation"] = json!(generation);
                    spec["env_generation"] = json!(next);
                    if capable {
                        let Some(warm) = WarmExpectation::from_spec(&spec, global) else {
                            failed.store(true, Ordering::Relaxed);
                            return;
                        };
                        expected.lock().insert(id.to_owned(), warm);
                    } else {
                        spec.as_object_mut().unwrap().remove("ws_warm_target");
                    }
                    // Single CAS only: unlike a start, don't retry past a concurrent
                    // removal, rebind or daemon replacement with a stale VM record.
                    let reply = codex_uds_json_request(
                        &paths.sock_path,
                        Method::PUT,
                        &format!("/internal/v1/accounts/{}", encode_path_segment(id)),
                        token.as_deref(),
                        Some(&spec),
                        Duration::from_millis(ADMIN_TIMEOUT_MS),
                    )
                    .await;
                    if !reply.ok {
                        failed.store(true, Ordering::Relaxed);
                        warn!(
                            vm_id = id,
                            status = reply.status,
                            "shared Codex request limit reload failed"
                        );
                        return;
                    }
                    let mut cache = self.account_generations.lock();
                    let cached = cache.entry(id.to_owned()).or_insert(generation);
                    if *cached <= generation {
                        *cached = next;
                    }
                })
                .await;
            if failed.load(Ordering::Relaxed) {
                return "failed";
            }
            if capable {
                let mut pending = std::mem::take(&mut *expected.lock());
                if pending.is_empty() {
                    return "no_accounts";
                }
                let Ok(rows) = self.list_shared_accounts().await else {
                    return "failed";
                };
                for row in rows {
                    if let Some(warm) = row["ref"].as_str().and_then(|id| pending.remove(id))
                        && !warm.matches(&row)
                    {
                        return "failed";
                    }
                }
                if !pending.is_empty() {
                    return "failed";
                }
            }
            "updated"
        };
        tokio::time::timeout(Duration::from_millis(ADMIN_TIMEOUT_MS), refresh)
            .await
            .unwrap_or_else(|_| {
                warn!("shared Codex request limit reload timed out");
                "failed"
            })
    }

    /// Upsert one Codex slot into the shared ABI 2 host daemon (`upsertSharedCodexAccount`).
    ///
    /// * `503 registry_not_ready` (fresh / restarted daemon): reconcile the full local Codex list
    ///   plus this slot — a reconcile replaces the whole registry, so sending only this slot
    ///   would tombstone every other account.
    /// * `409 generation_conflict` / `stale_generation`: re-read the live generation and bump past
    ///   it. When the ref is not listed the conflict comes from a tombstone left by an earlier
    ///   `DELETE` (0.5.9 hides idle tombstones from the list), so the next generation goes past
    ///   the recorded floor and, across gateway restarts, past a wall-clock base.
    pub async fn upsert_shared_codex_account(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<u64, String> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if vm_id.is_empty() {
            return Err("vm_id required".to_owned());
        }
        // Validate egress before stopping or starting either kernel. Registration
        // refreshes the limits below after capability negotiation.
        let mut spec = self.build_shared_account_spec(vm, routing)?;
        self.ensure_per_slot_stopped_before_shared(&vm_id).await?;
        let handle = self.ensure_shared_codex_kernel(routing).await?;
        let floor = self.generation_floors.lock().get(&vm_id).copied();
        if let Some(obj) = spec.as_object_mut() {
            let base = obj
                .get("env_generation")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let cached = self.account_generations.lock().get(&vm_id).copied();
            let next_gen = base
                .max(cached.map_or(0, |g| g.saturating_add(1)))
                .max(floor.map_or(0, |g| g.saturating_add(1)))
                .max(1);
            obj.insert("env_generation".into(), json!(next_gen));
            obj.insert("expected_env_generation".into(), json!(cached.unwrap_or(0)));
        }
        let encoded = encode_path_segment(&vm_id);
        let path = format!("/internal/v1/accounts/{encoded}");

        for attempt in 0..3u32 {
            let guard = self.limit_refresh.read().await;
            let saved = self.saved_routing().await?;
            self.registration_limits(&mut spec, vm, saved.as_ref().unwrap_or(routing))?;
            let resp = codex_uds_json_request(
                &handle.socket_path,
                Method::PUT,
                &path,
                handle.token.as_deref(),
                Some(&spec),
                Duration::from_millis(ADMIN_TIMEOUT_MS),
            )
            .await;
            if resp.ok {
                if let Some(warm) = WarmExpectation::from_spec(
                    &spec,
                    vm2_schedcfg::codex::warm_account_limit(saved.as_ref().unwrap_or(routing)),
                ) && !self
                    .list_shared_accounts()
                    .await?
                    .iter()
                    .any(|row| row["ref"] == vm_id && warm.matches(row))
                {
                    return Err("codex_account_limits_not_confirmed".into());
                }
                let env_gen = resp
                    .json
                    .as_ref()
                    .and_then(|v| v.get("env_generation"))
                    .and_then(Value::as_u64)
                    .or_else(|| spec.get("env_generation").and_then(Value::as_u64))
                    .unwrap_or(1)
                    .max(1);
                self.account_generations
                    .lock()
                    .insert(vm_id.clone(), env_gen);
                self.generation_floors.lock().remove(&vm_id);
                return Ok(env_gen);
            }
            drop(guard);
            let code = kernel_error_code(&resp).unwrap_or_default();
            if resp.status == 503 && attempt < 2 {
                // ABI 2 shared daemon starts with `registry_state == "empty"` and requires an
                // initial full reconcile before single-account PUT is accepted.
                let mut vms: Vec<Value> = local_codex_vm_records(&self.project_root, false)
                    .into_iter()
                    .filter(|other| {
                        other.get("id").and_then(Value::as_str).map(str::trim)
                            != Some(vm_id.as_str())
                    })
                    .collect();
                vms.push(vm.clone());
                let outcome = self.reconcile_shared_codex_accounts(&vms, routing).await;
                if outcome.ok {
                    if let Some(g) = self.live_shared_generation(&vm_id).await {
                        self.generation_floors.lock().remove(&vm_id);
                        return Ok(g);
                    }
                }
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1))).await;
                continue;
            }
            if resp.status == 409
                && attempt < 2
                && (code == "generation_conflict" || code == "stale_generation" || code.is_empty())
            {
                let listed = self
                    .fetch_shared_registry_snapshot(&handle.socket_path, handle.token.as_deref())
                    .await
                    .and_then(|(_, _, gens)| gens.get(&vm_id).copied());
                let sent = spec
                    .get("env_generation")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                let (next_gen, expected) = match listed {
                    Some(current) => (current.saturating_add(1).max(1), current),
                    // Not listed: an idle tombstone at an unknown generation >= `sent`.
                    None => {
                        let floor = self.generation_floors.lock().get(&vm_id).copied();
                        let next = sent
                            .saturating_add(1)
                            .max(floor.map_or(0, |g| g.saturating_add(1)))
                            .max(now_ms());
                        (next, 0)
                    }
                };
                if let Some(obj) = spec.as_object_mut() {
                    obj.insert("expected_env_generation".into(), json!(expected));
                    obj.insert("env_generation".into(), json!(next_gen));
                }
                continue;
            }
            return Err(
                CodexKernelOpError::from_resp(&resp, "codex_account_upsert_failed").to_string(),
            );
        }
        Err(format!(
            "upsert_shared_codex_account exhausted retries for {vm_id}"
        ))
    }

    /// Remove an account from the shared ABI 2 daemon (`removeSharedCodexAccount`,
    /// `DELETE /internal/v1/accounts/{ref}?force=1`).
    ///
    /// The tombstone generation from the `DeleteAck` is kept as the floor for the next `PUT` of
    /// the same ref (stop → start, reset, proxy rebind). A ref the daemon no longer lists is
    /// already gone. An unreachable daemon serves no account, so there is nothing left to remove.
    pub async fn remove_shared_codex_account(&self, vm_id: &str) -> Result<(), String> {
        let _guard = self.limit_refresh.read().await;
        let paths = self.shared_paths();
        let cached_gen = self.account_generations.lock().remove(vm_id);
        if !paths.sock_path.exists() {
            return Ok(());
        }
        let tok = read_codex_token_file(&paths.token_path);
        let Some((_, _, gens)) = self
            .fetch_shared_registry_snapshot(&paths.sock_path, tok.as_deref())
            .await
        else {
            warn!(vm_id = %vm_id, "codex shared kernel unreachable while removing account; nothing to remove");
            return Ok(());
        };
        let Some(live_gen) = gens.get(vm_id).copied() else {
            return Ok(());
        };
        let env_gen = live_gen.max(cached_gen.unwrap_or(0)).max(1);
        let encoded = encode_path_segment(vm_id);
        let path = format!("/internal/v1/accounts/{encoded}?force=1");
        let body = json!({ "env_generation": env_gen });
        let resp = codex_uds_json_request(
            &paths.sock_path,
            Method::DELETE,
            &path,
            tok.as_deref(),
            Some(&body),
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await;
        if resp.ok {
            let tombstone = resp
                .json
                .as_ref()
                .and_then(|v| v.get("tombstone_generation"))
                .and_then(Value::as_u64)
                .unwrap_or(env_gen);
            let mut floors = self.generation_floors.lock();
            let floor = floors.entry(vm_id.to_owned()).or_insert(0);
            *floor = (*floor).max(tombstone);
            return Ok(());
        }
        if resp.status == 404 {
            return Ok(());
        }
        Err(CodexKernelOpError::from_resp(&resp, "codex_account_remove_failed").to_string())
    }

    /// Reconcile the full set of local Codex VMs into the shared ABI 2 daemon
    /// (`reconcileSharedCodexAccounts`).
    pub async fn reconcile_shared_codex_accounts(
        &self,
        codex_vms: &[Value],
        routing: &Value,
    ) -> ReconcileOutcome {
        self.stats.reconcile_runs.fetch_add(1, Ordering::Relaxed);
        let mut specs = Vec::with_capacity(codex_vms.len());
        let mut expected_refs = Vec::with_capacity(codex_vms.len());
        // P1-11: Track slots blocked by unstopped residual per-slot daemons so reconciliation
        // counts them as failed/missing instead of silently omitting them and reporting ok: true!
        let mut blocked_refs: Vec<String> = Vec::new();
        let mut blocked_error: Option<String> = None;
        for vm in codex_vms {
            let Some(id) = vm.get("id").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            // Skip remote cluster slots — only local slots live in the local shared daemon.
            if vm
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                continue;
            }
            if let Err(e) = self.ensure_per_slot_stopped_before_shared(id).await {
                warn!(vm_id = %id, error = %e, "codex slot blocked during shared reconcile by residual per-slot kernel");
                blocked_refs.push(id.to_owned());
                if blocked_error.is_none() {
                    blocked_error = Some(e);
                }
                continue;
            }
            match self.build_shared_account_spec(vm, routing) {
                Ok(spec) => {
                    expected_refs.push(id.to_owned());
                    specs.push((spec, vm));
                }
                Err(code) => {
                    blocked_refs.push(id.to_owned());
                    blocked_error = Some(code.to_owned());
                }
            }
        }

        let total_attempted = expected_refs.len() + blocked_refs.len();
        let handle = match self.ensure_shared_codex_kernel(routing).await {
            Ok(h) => h,
            Err(e) => {
                self.stats
                    .reconcile_failures
                    .fetch_add(1, Ordering::Relaxed);
                let mut st = self.shared.lock();
                st.last_reconcile_at_ms = Some(now_ms());
                st.last_reconcile_ok = Some(false);
                st.last_error = Some(e.clone());
                let mut all_missing = expected_refs;
                all_missing.extend(blocked_refs);
                return ReconcileOutcome {
                    ok: false,
                    attempted: total_attempted,
                    registered: 0,
                    removed: 0,
                    missing: all_missing,
                    attempts: 1,
                    error: Some(e),
                };
            }
        };

        let _guard = self.limit_refresh.read().await;
        let saved = self.saved_routing().await;
        let specs = saved.and_then(|doc| {
            let current = doc.as_ref().unwrap_or(routing);
            let global = vm2_schedcfg::codex::warm_account_limit(current);
            let specs = specs
                .into_iter()
                .map(|(mut spec, vm)| {
                    self.registration_limits(&mut spec, vm, current)?;
                    Ok(spec)
                })
                .collect::<Result<Vec<_>, &'static str>>()?;
            Ok::<_, &'static str>((specs, global))
        });
        let (specs, global) = match specs {
            Ok(specs) => specs,
            Err(code) => {
                self.stats
                    .reconcile_failures
                    .fetch_add(1, Ordering::Relaxed);
                expected_refs.extend(blocked_refs);
                return ReconcileOutcome {
                    ok: false,
                    attempted: total_attempted,
                    registered: 0,
                    removed: 0,
                    missing: expected_refs,
                    attempts: 1,
                    error: Some(code.to_owned()),
                };
            }
        };
        let build_reconcile_body =
            |base_specs: &[Value],
             revision: Option<&str>,
             state: &str,
             kernel_gens: &HashMap<String, u64>| {
                let adjusted: Vec<Value> = base_specs
                    .iter()
                    .cloned()
                    .map(|mut spec| {
                        if let Some(obj) = spec.as_object_mut() {
                            if let Some(r) = obj.get("ref").and_then(Value::as_str) {
                                if let Some(&kgen) = kernel_gens.get(r) {
                                    let cur = obj
                                        .get("env_generation")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(1);
                                    if cur <= kgen {
                                        obj.insert(
                                            "env_generation".into(),
                                            json!(kgen.saturating_add(1)),
                                        );
                                    }
                                    obj.insert("expected_env_generation".into(), json!(kgen));
                                }
                            }
                        }
                        spec
                    })
                    .collect();
                let mut body = Map::new();
                body.insert("accounts".into(), Value::Array(adjusted));
                if state != "empty" {
                    if let Some(rev) = revision {
                        body.insert("expected_registry_revision".into(), json!(rev));
                    }
                }
                Value::Object(body)
            };

        let snap = self
            .fetch_shared_registry_snapshot(&handle.socket_path, handle.token.as_deref())
            .await;
        let (rev, state, kgens) = snap.unwrap_or_else(|| (None, String::new(), HashMap::new()));
        let mut body = build_reconcile_body(&specs, rev.as_deref(), &state, &kgens);
        let mut resp = codex_uds_json_request(
            &handle.socket_path,
            Method::POST,
            "/internal/v1/accounts/reconcile",
            handle.token.as_deref(),
            Some(&body),
            Duration::from_millis(RECONCILE_TIMEOUT_MS),
        )
        .await;
        // Retry once on conditional reconcile CAS conflict (`409 generation_conflict`).
        if !resp.ok && resp.status == 409 {
            if let Some((rev2, state2, kgens2)) = self
                .fetch_shared_registry_snapshot(&handle.socket_path, handle.token.as_deref())
                .await
            {
                body = build_reconcile_body(&specs, rev2.as_deref(), &state2, &kgens2);
                resp = codex_uds_json_request(
                    &handle.socket_path,
                    Method::POST,
                    "/internal/v1/accounts/reconcile",
                    handle.token.as_deref(),
                    Some(&body),
                    Duration::from_millis(RECONCILE_TIMEOUT_MS),
                )
                .await;
            }
        }

        if !resp.ok {
            self.stats
                .reconcile_failures
                .fetch_add(1, Ordering::Relaxed);
            let err_msg = resp
                .error
                .unwrap_or_else(|| format!("reconcile HTTP {}: {}", resp.status, resp.raw));
            let mut st = self.shared.lock();
            st.last_reconcile_at_ms = Some(now_ms());
            st.last_reconcile_ok = Some(false);
            st.last_error = Some(err_msg.clone());
            return ReconcileOutcome {
                ok: false,
                attempted: expected_refs.len(),
                registered: 0,
                removed: 0,
                missing: expected_refs,
                attempts: 1,
                error: Some(err_msg),
            };
        }

        let removed = resp
            .json
            .as_ref()
            .and_then(|v| v.get("removed"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        let expected = body["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|spec| {
                Some((
                    spec["ref"].as_str()?,
                    WarmExpectation::from_spec(spec, global)?,
                ))
            })
            .collect::<HashMap<_, _>>();
        let mut missing = self.unconfirmed_accounts(&expected_refs, &expected).await;
        let registered = expected_refs.len().saturating_sub(missing.len());
        missing.extend(blocked_refs);
        let ok = missing.is_empty();
        {
            let mut st = self.shared.lock();
            st.last_reconcile_at_ms = Some(now_ms());
            st.last_reconcile_ok = Some(ok);
            st.last_reconcile_registered = registered;
            if ok {
                st.last_error = None;
            } else if let Some(ref berr) = blocked_error {
                st.last_error = Some(berr.clone());
            }
        }
        ReconcileOutcome {
            ok,
            attempted: total_attempted,
            registered,
            removed,
            missing,
            attempts: 1,
            error: if ok { None } else { blocked_error },
        }
    }

    /// Verify which expected `account_ref`s are absent from `GET /internal/v1/accounts`.
    pub async fn missing_shared_account_refs(&self, expected: &[String]) -> Vec<String> {
        self.unconfirmed_accounts(expected, &HashMap::new()).await
    }

    async fn unconfirmed_accounts(
        &self,
        expected: &[String],
        warm: &HashMap<&str, WarmExpectation>,
    ) -> Vec<String> {
        if expected.is_empty() {
            return Vec::new();
        }
        let Ok(live) = self.list_shared_accounts().await else {
            return expected.to_vec();
        };
        let present: HashSet<String> = live
            .iter()
            .filter_map(|item| {
                item.get("ref")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| warm.get(id).is_none_or(|w| w.matches(item)))
                    .map(str::to_owned)
            })
            .filter(|s| !s.is_empty())
            .collect();
        expected
            .iter()
            .filter(|id| !present.contains(*id))
            .cloned()
            .collect()
    }

    /// Startup verified shared ABI 2 reconcile (`src/server.mjs:3757-3792`):
    /// up to 3 attempts with backoff until `missing_shared_account_refs` is empty.
    pub async fn reconcile_shared_codex_accounts_verified(
        &self,
        codex_vms: &[Value],
        routing: &Value,
        max_attempts: u32,
    ) -> ReconcileOutcome {
        let attempts_cap = max_attempts.clamp(1, 5);
        let mut last = ReconcileOutcome {
            ok: true,
            attempted: 0,
            registered: 0,
            removed: 0,
            missing: Vec::new(),
            attempts: 0,
            error: None,
        };
        for attempt in 1..=attempts_cap {
            let mut out = self
                .reconcile_shared_codex_accounts(codex_vms, routing)
                .await;
            out.attempts = attempt;
            if out.ok {
                return out;
            }
            last = out;
            if attempt < attempts_cap {
                tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
            }
        }
        last
    }

    // ------------------------------------------------------------------------
    // Per-Slot ABI 1 Fallback & Unified `ensure_codex_kernel`
    // ------------------------------------------------------------------------

    /// Ensure a Codex slot has a reachable kernel (ABI 2 shared when supported & enabled;
    /// automatically downgrades to ABI 1 per-slot when configured or binary lacks ABI 2).
    pub async fn ensure_codex_kernel(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<CodexKernelHandle, String> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if vm_id.is_empty() {
            return Err("vm_id required".to_owned());
        }
        if self.mode == CodexKernelMode::Shared && self.kernel_supports_shared_abi2().await {
            let env_gen = self.upsert_shared_codex_account(vm, routing).await?;
            let paths = self.shared_paths();
            let token = read_codex_token_file(&paths.token_path);
            let (pid, abi) = {
                let st = self.shared.lock();
                (st.child.as_ref().map(|c| c.pid), st.abi_version.max(2))
            };
            return Ok(CodexKernelHandle {
                mode: CodexKernelMode::Shared,
                socket_path: paths.sock_path,
                token,
                account_ref: vm_id,
                env_generation: env_gen,
                pid,
                abi_version: abi,
            });
        }
        if self.mode == CodexKernelMode::Shared {
            self.stats.abi1_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        self.ensure_per_slot_codex_kernel(vm, routing).await
    }

    /// Spawn or adopt a per-slot ABI 1 `kin-codex-kernel` for `vm`.
    pub async fn ensure_per_slot_codex_kernel(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<CodexKernelHandle, String> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if vm_id.is_empty() {
            return Err("vm_id required".to_owned());
        }
        let (proxy_url, proxy_required) = Self::kernel_proxy(vm)?;
        let paths = self.per_slot_paths(&vm_id);
        let token = ensure_random_token_file(&paths.token_path)
            .map_err(|e| format!("create per-slot token failed: {e}"))?;

        if self.recovering.lock().contains_key(&vm_id) {
            // Another process may have bound the socket since the recovery looked. Only a socket
            // that refuses connections is removed; one left afterwards belongs to somebody else.
            if self.has_residual_per_slot_kernel(&vm_id).await
                || socket_stat_key(&paths.sock_path).is_some()
            {
                self.recovering.lock().insert(vm_id.clone(), true);
                return Err(format!("another process bound the codex socket of {vm_id}"));
            }
        } else if paths.sock_path.exists() {
            let health = self
                .health_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                .await;
            if health.ok {
                let pid = health
                    .json
                    .as_ref()
                    .and_then(|v| v.get("pid"))
                    .and_then(Value::as_u64)
                    .map(|n| n as u32);
                return Ok(CodexKernelHandle {
                    mode: CodexKernelMode::PerSlot,
                    socket_path: paths.sock_path,
                    token: Some(token),
                    account_ref: vm_id,
                    env_generation: 1,
                    pid,
                    abi_version: 1,
                });
            }
            if let Some(stat_key) = socket_stat_key(&paths.sock_path) {
                let _ = cas_unlink_socket(&paths.sock_path, stat_key);
            }
        }

        let (bin_path, _) = self.resolve_bin_path();
        if !is_executable_file(&bin_path) {
            return Err(format!(
                "kin-codex-kernel binary not found or not executable: {}",
                bin_path.display()
            ));
        }

        fs::create_dir_all(&paths.run_dir)
            .map_err(|e| format!("create per-slot run dir failed: {e}"))?;
        let identity = resolve_codex_identity(&self.project_root, vm, &paths.installation_id_path);
        let device_id = identity.device_id;
        let max_request_bytes = max_request_bytes_for_routing(routing);
        let upstream_transport = codex_upstream_transport(routing);
        let user_agent = crate::cp_routes::vm_codex::codex_user_agent_override(routing)
            .unwrap_or_else(|| "auto".to_owned());
        let client_features = routing
            .get("codex")
            .and_then(|c| c.get("client_features"))
            .and_then(|f| f.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let analytics = routing
            .get("codex")
            .and_then(|c| c.get("analytics"))
            .and_then(|a| a.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let test_endpoints = std::env::var("KIN_CODEX_TEST_ENDPOINTS").ok().as_deref() == Some("1");
        let mut cfg_map = Map::new();
        cfg_map.insert("vm_id".into(), json!(vm_id));
        cfg_map.insert("device_id".into(), json!(device_id));
        cfg_map.insert(
            "socket_path".into(),
            json!(paths.sock_path.to_string_lossy()),
        );
        cfg_map.insert(
            "credential_path".into(),
            json!(paths.cred_path.to_string_lossy()),
        );
        cfg_map.insert("proxy_url".into(), json!(proxy_url));
        cfg_map.insert("proxy_required".into(), json!(proxy_required));
        cfg_map.insert("internal_token".into(), json!(token));
        cfg_map.insert("max_request_bytes".into(), json!(max_request_bytes));
        cfg_map.insert("upstream_transport".into(), json!(upstream_transport));
        cfg_map.insert("user_agent".into(), json!(user_agent));
        cfg_map.insert("client_features".into(), json!(client_features));
        cfg_map.insert("analytics".into(), json!(analytics));
        if let Some(tr) = identity.telemetry_runtime {
            cfg_map.insert("telemetry_runtime".into(), tr);
        }
        if let Some(ce) = identity.client_environment {
            cfg_map.insert("client_environment".into(), ce);
        }
        cfg_map.insert(
            "ws_limits".into(),
            default_codex_ws_limits_json(Some(routing)),
        );
        cfg_map.insert(
            "ingress_limits".into(),
            default_codex_ingress_limits_json(Some(routing)),
        );
        cfg_map.insert("test_endpoints".into(), json!(test_endpoints));
        let cfg_doc = Value::Object(cfg_map);
        let cfg_bytes = serde_json::to_vec_pretty(&cfg_doc)
            .map_err(|e| format!("serialize per-slot config failed: {e}"))?;
        atomic_write_file(&paths.cfg_path, &cfg_bytes, 0o600)
            .map_err(|e| format!("write per-slot config failed: {e}"))?;

        let log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log_path)
            .ok();
        let stdout_cfg = log_file
            .as_ref()
            .and_then(|f| f.try_clone().ok())
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);
        let stderr_cfg = log_file.map(Stdio::from).unwrap_or_else(Stdio::null);

        let mut cmd = Command::new(&bin_path);
        cmd.arg(&paths.cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg)
            .process_group(0);

        let mut child = spawn_retrying_etxtbsy(&mut cmd)
            .await
            .map_err(|e| format!("spawn per-slot kin-codex-kernel for {vm_id} failed: {e}"))?;
        let pid = child.id();
        self.stats.per_slot_starts.fetch_add(1, Ordering::Relaxed);

        let deadline = Instant::now() + Duration::from_millis(STARTUP_TIMEOUT_MS);
        let mut healthy = false;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "per-slot kin-codex-kernel for {vm_id} exited prematurely: {status}"
                ));
            }
            if paths.sock_path.exists() {
                let health = self
                    .health_socket(&paths.sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                    .await;
                if health.ok {
                    healthy = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if !healthy {
            let managed = ManagedChild {
                pid,
                child: Some(child),
                bin_digest: None,
                started_at_ms: now_ms(),
                adopted: false,
                socket_key: socket_stat_key(&paths.sock_path),
            };
            self.finish_codex_recycle(
                Some(managed),
                &paths.sock_path,
                &paths.cfg_path,
                2_000,
                1_000,
                false,
            )
            .await;
            return Err(format!(
                "per-slot kin-codex-kernel for {vm_id} did not become healthy within {STARTUP_TIMEOUT_MS}ms"
            ));
        }

        let digest = self.bin_digest_for(&bin_path);
        if let Some(ref d) = digest {
            let _ = atomic_write_file(&paths.bin_marker_path, format!("{d}\n").as_bytes(), 0o644);
        }
        let sock_key = socket_stat_key(&paths.sock_path);
        self.per_slot.lock().insert(
            vm_id.clone(),
            ManagedChild {
                pid,
                child: Some(child),
                bin_digest: digest,
                started_at_ms: now_ms(),
                adopted: false,
                socket_key: sock_key,
            },
        );

        Ok(CodexKernelHandle {
            mode: CodexKernelMode::PerSlot,
            socket_path: paths.sock_path,
            token: Some(token),
            account_ref: vm_id,
            env_generation: 1,
            pid: Some(pid),
            abi_version: 1,
        })
    }

    async fn stop_per_slot_codex_kernel_inner(
        &self,
        vm_id: &str,
        allow_detached_stop: bool,
    ) -> Result<(), String> {
        let managed = self.per_slot.lock().remove(vm_id);
        let paths = self.per_slot_paths(vm_id);
        let recycled_ok = self
            .finish_codex_recycle(
                managed,
                &paths.sock_path,
                &paths.cfg_path,
                PER_SLOT_STOP_TERM_MS,
                PER_SLOT_STOP_KILL_MS,
                allow_detached_stop,
            )
            .await;
        self.stats.per_slot_stops.fetch_add(1, Ordering::Relaxed);
        // P1-11 / P1-I: Verify helper JSON `ok: true` AND actual termination after authorized
        // per-slot cleanup so a rejected/unstopped residual daemon reports Err instead of succeeding!
        if allow_detached_stop && (!recycled_ok || self.has_residual_per_slot_kernel(vm_id).await) {
            return Err(format!(
                "residual per-slot codex kernel still alive or unverified after stop for {vm_id}"
            ));
        }
        Ok(())
    }

    /// Explicit authorized per-slot Codex daemon stop (operator stop / shared migration /
    /// reconciliation). Authorizes verified local detached cleanup and fails if still running.
    pub async fn stop_per_slot_codex_kernel(&self, vm_id: &str) -> Result<(), String> {
        self.stop_per_slot_codex_kernel_inner(vm_id, true).await
    }

    pub async fn stop_codex_kernel_and_wait(&self, vm_id: &str) -> Result<(), String> {
        let removed = self.remove_shared_codex_account(vm_id).await;
        let stopped = self.stop_per_slot_codex_kernel(vm_id).await;
        removed.and(stopped)
    }

    /// Mark supervisor as shutting down without tearing down any shared/per-slot Codex daemon
    /// (used when shutting down an unpromoted blue/green `Standby` container so the active color's
    /// shared socket is never touched).
    pub fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    /// Stop the shared Codex daemon under the bounded cross-process flock.
    ///
    /// P1-8: Fails closed (`Err`) if the cross-process flock cannot be acquired (NEVER discards
    /// lock failure and proceeds to stop or unlink!).
    async fn stop_shared_codex_kernel_inner(
        &self,
        allow_detached_stop: bool,
    ) -> Result<(), String> {
        let paths = self.shared_paths();
        let managed_present = self.shared.lock().child.is_some();
        if !managed_present && !allow_detached_stop {
            self.account_generations.lock().clear();
            return Ok(());
        }
        // Bounded flock acquired BEFORE `shared_lock`; fail closed if lock acquisition fails!
        let never_cancel = AtomicBool::new(false);
        let _cross_proc_flock = acquire_shared_socket_flock_bounded(
            &paths.sock_path,
            Duration::from_secs(5),
            &never_cancel,
        )
        .await
        .map_err(|e| {
            warn!(error = %e, "refusing shared codex stop: failed to acquire cross-process socket flock");
            format!("shared_codex_stop_lock_failed: {e}")
        })?;
        let _guard = self.shared_lock.lock().await;
        let managed = self.shared.lock().child.take();
        let recycled_ok = self
            .finish_codex_recycle(
                managed,
                &paths.sock_path,
                &paths.cfg_path,
                SHARED_STOP_TERM_MS,
                SHARED_STOP_KILL_MS,
                allow_detached_stop,
            )
            .await;
        self.account_generations.lock().clear();
        if allow_detached_stop && !recycled_ok {
            return Err("shared_codex_detached_stop_failed".to_owned());
        }
        Ok(())
    }

    pub async fn stop_shared_codex_kernel(&self) {
        let _ = self.stop_shared_codex_kernel_inner(false).await;
    }

    async fn stop_owned_per_slot_kernels(&self) {
        let vm_ids: Vec<String> = self.per_slot.lock().keys().cloned().collect();
        // Together: one that ignores SIGTERM takes seconds, and the whole stop has only a few.
        // Shutdown guard: never stop detached per-slot processes we do not own.
        futures_util::future::join_all(
            vm_ids
                .iter()
                .map(|id| self.stop_per_slot_codex_kernel_inner(id, false)),
        )
        .await;
    }

    /// Only a private color socket is safe to stop after our own requests drain.
    pub(crate) async fn shutdown_after_handover(&self) {
        self.mark_shutting_down();
        self.stop_owned_per_slot_kernels().await;
        if self.shared_run_dir.is_some() {
            self.stop_shared_codex_kernel().await;
        }
    }

    pub async fn stop_all_codex_kernels(&self) {
        self.mark_shutting_down();
        self.stop_owned_per_slot_kernels().await;
        self.stop_shared_codex_kernel().await;
    }

    // ------------------------------------------------------------------------
    // Binary Probe (`probeCodexKernel` for #4057 Maintenance)
    // ------------------------------------------------------------------------

    /// Spawn a candidate `kin-codex-kernel` binary in an isolated temp socket dir with `--shared`,
    /// verify `/internal/health` and `/internal/v1/describe` report ABI 2 + `shared_host_v2`,
    /// then terminate and clean up.
    pub async fn probe_codex_kernel(&self, bin_path: &Path) -> CodexProbeResult {
        if !is_executable_file(bin_path) {
            return CodexProbeResult {
                ok: false,
                abi_version: 0,
                capabilities: Vec::new(),
                version: None,
                shared_abi2: false,
                error: Some("binary_not_executable".to_owned()),
            };
        }
        let tmp_dir = PathBuf::from("/tmp").join(format!(
            "kin-codex-probe-{}",
            &Uuid::new_v4().simple().to_string()[..12]
        ));
        if let Err(e) = fs::create_dir_all(&tmp_dir) {
            return CodexProbeResult {
                ok: false,
                abi_version: 0,
                capabilities: Vec::new(),
                version: None,
                shared_abi2: false,
                error: Some(format!("probe_tmpdir_failed: {e}")),
            };
        }
        let sock_path = tmp_dir.join("probe.sock");
        let cfg_path = tmp_dir.join("probe.json");
        let token = format!("probe-{}", Uuid::new_v4().simple());
        let cfg_doc = build_shared_kernel_config_doc_with_routing(&sock_path, &token, None, None);
        let _ = atomic_write_file(
            &cfg_path,
            serde_json::to_string_pretty(&cfg_doc)
                .unwrap_or_default()
                .as_bytes(),
            0o600,
        );

        let mut cmd = Command::new(bin_path);
        cmd.arg("--shared")
            .arg(&cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);

        let Ok(mut child) = spawn_retrying_etxtbsy(&mut cmd).await else {
            let _ = fs::remove_dir_all(&tmp_dir);
            return CodexProbeResult {
                ok: false,
                abi_version: 0,
                capabilities: Vec::new(),
                version: None,
                shared_abi2: false,
                error: Some("probe_spawn_failed".to_owned()),
            };
        };
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_millis(PROBE_TIMEOUT_MS);
        let mut result = CodexProbeResult {
            ok: false,
            abi_version: 0,
            capabilities: Vec::new(),
            version: None,
            shared_abi2: false,
            error: Some("probe_timeout".to_owned()),
        };

        while Instant::now() < deadline {
            if let Ok(Some(st)) = child.try_wait() {
                result.error = Some(format!("probe_exited_early:{st}"));
                break;
            }
            if sock_path.exists() {
                let health = self
                    .health_socket(&sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                    .await;
                if health.ok {
                    result = self
                        .describe_socket(&sock_path, Some(&token), HEALTH_TIMEOUT_MS)
                        .await;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let managed = ManagedChild {
            pid,
            child: Some(child),
            bin_digest: None,
            started_at_ms: now_ms(),
            adopted: false,
            socket_key: socket_stat_key(&sock_path),
        };
        self.finish_codex_recycle(Some(managed), &sock_path, &cfg_path, 2_000, 1_000, false)
            .await;
        let _ = fs::remove_dir_all(&tmp_dir);
        result
    }

    // ------------------------------------------------------------------------
    // Stale Binary Recycling (`recycleStaleCodexKernels`, SIGHUP / Handover)
    // ------------------------------------------------------------------------

    fn owns_live_shared_listener(&self, socket: &Path) -> bool {
        let Some(key) = socket_stat_key(socket) else {
            return false;
        };
        self.shared.lock().child.as_mut().is_some_and(|managed| {
            !managed.adopted
                && managed.socket_key == Some(key)
                && managed
                    .child
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
        })
    }

    /// Check running shared & per-slot `kin-codex-kernel` processes against the current effective
    /// binary digest (`codex_kernel_bin_path`), recycling any stale idle daemon when running as
    /// exclusive Leader. Re-reconciles `codex_vms` into the fresh shared daemon when provided.
    pub async fn recycle_stale_codex_kernels(
        &self,
        is_exclusive_leader: bool,
        active_inflight: u64,
        codex_vms: &[Value],
        routing: &Value,
    ) -> RecycleOutcome {
        self.stats.recycle_runs.fetch_add(1, Ordering::Relaxed);
        let current_digest = self.current_bin_digest();
        let Some(ref target_digest) = current_digest else {
            return RecycleOutcome {
                checked: false,
                recycled_shared: false,
                recycled_per_slot: Vec::new(),
                deferred: Vec::new(),
                failed: Vec::new(),
                skipped_reason: Some("binary_missing".to_owned()),
                current_digest: None,
            };
        };

        let shared_paths = self.shared_paths();
        let read_running_shared_digest = || {
            fs::read_to_string(&shared_paths.bin_marker_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    self.shared
                        .lock()
                        .child
                        .as_ref()
                        .and_then(|c| c.bin_digest.clone())
                })
        };
        let mut running_shared_digest = read_running_shared_digest();
        // The old container may have owned the adopted daemon. A matching binary
        // marker can outlive its listener. Never signal the old namespace's PID.
        // Also recover when the earlier SIGUSR2 startup reconcile failed (e.g. old
        // color still held `codex-shared-kernel.sock` with its old token -> health_timeout)
        // or when probing the socket timed out.
        let startup_incomplete = self.startup_reconcile_incomplete.load(Ordering::Acquire);
        let needs_shared = is_exclusive_leader
            && self.mode == CodexKernelMode::Shared
            && !codex_vms.is_empty()
            && std::env::var("KIN_CRS_MOCK").ok().as_deref() != Some("1");
        let shared_gone = needs_shared
            && (startup_incomplete
                || matches!(
                    tokio::time::timeout(
                        Duration::from_millis(HEALTH_TIMEOUT_MS),
                        tokio::net::UnixStream::connect(&shared_paths.sock_path),
                    )
                    .await,
                    Err(_) | Ok(Err(_))
                ));
        let mut recycled_shared = false;
        let mut failed = Vec::new();
        if shared_gone {
            // Recovery cannot interrupt a live stream. Unrelated in-flight requests
            // must not suppress the only exclusive pass after a handover.
            // Retry briefly if SIGHUP arrived milliseconds before the old color's kernel
            // finished releasing its socket / `.sock.lock`.
            let mut result = self
                .reconcile_shared_codex_accounts_verified(codex_vms, routing, 3)
                .await;
            for _ in 0..4 {
                if result.ok {
                    break;
                }
                let transient_peer_exit = result.error.as_deref().is_some_and(|e| {
                    e.contains("still held by an active peer")
                        || e.contains("socket_owned_by_another_process")
                        || e.contains("socket_already_listening")
                });
                if !transient_peer_exit || self.shutting_down.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                result = self
                    .reconcile_shared_codex_accounts_verified(codex_vms, routing, 3)
                    .await;
            }
            if result.ok {
                self.startup_reconcile_incomplete
                    .store(false, Ordering::Release);
                // P2-2 (N7): Only report `recycled_shared = true` if the running daemon's
                // binary digest ACTUALLY matches `target_digest` (re-adopting a stale ABI2 daemon
                // must NOT claim recycle success and must keep replacement pending!).
                running_shared_digest = read_running_shared_digest();
                if running_shared_digest.as_deref() == Some(target_digest.as_str()) {
                    self.shared_binary_recycle_pending
                        .store(false, Ordering::Release);
                    if self.owns_live_shared_listener(&shared_paths.sock_path) {
                        recycled_shared = true;
                        self.stats.recycle_performed.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    self.shared_binary_recycle_pending
                        .store(true, Ordering::Release);
                }
            } else {
                self.startup_reconcile_incomplete
                    .store(true, Ordering::Release);
                failed.push("shared".to_owned());
                warn!(
                    missing = result.missing.len(),
                    "shared Codex handover recovery failed"
                );
            }
        }
        let binary_recycle_pending = self.shared_binary_recycle_pending.load(Ordering::Acquire);
        let shared_stale = shared_paths.sock_path.exists()
            && (binary_recycle_pending
                || running_shared_digest.as_deref() != Some(target_digest.as_str()));

        let per_slot_ids: Vec<(String, Option<String>)> = self
            .per_slot
            .lock()
            .iter()
            .map(|(id, mc)| (id.clone(), mc.bin_digest.clone()))
            .collect();
        let mut stale_per_slots = Vec::new();
        for (vm_id, digest) in per_slot_ids {
            let ps = self.per_slot_paths(&vm_id);
            let marker = fs::read_to_string(&ps.bin_marker_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(digest);
            if marker.as_deref() != Some(target_digest.as_str()) {
                stale_per_slots.push(vm_id);
            }
        }

        // An early HUP or heartbeat timeout can find a matching binary still owned by the
        // old color. Keep the exclusive pass retryable until a local child owns the socket.
        let verify_owner = |mut outcome: RecycleOutcome| {
            if needs_shared
                && outcome.is_verified_complete()
                && !self.owns_live_shared_listener(&shared_paths.sock_path)
            {
                outcome.recycled_shared = false;
                outcome.deferred.push("shared".to_owned());
            }
            outcome
        };
        if !is_exclusive_leader || active_inflight > 0 {
            let mut deferred =
                Vec::with_capacity(usize::from(shared_stale) + stale_per_slots.len());
            if shared_stale {
                deferred.push("shared".to_owned());
            }
            deferred.extend(stale_per_slots);
            let skipped_reason = if !is_exclusive_leader {
                Some("not_exclusive_leader".to_owned())
            } else if !deferred.is_empty() {
                Some("inflight_busy".to_owned())
            } else {
                None
            };
            let checked = shared_gone || (is_exclusive_leader && skipped_reason.is_none());
            return verify_owner(RecycleOutcome {
                checked,
                recycled_shared,
                recycled_per_slot: Vec::new(),
                deferred,
                failed,
                skipped_reason,
                current_digest,
            });
        }

        if shared_stale {
            info!(
                from = ?running_shared_digest,
                to = %target_digest,
                "recycling stale shared kin-codex-kernel"
            );
            if let Err(err) = self.stop_shared_codex_kernel_inner(true).await {
                // P2-2 (N7): Track pending binary replacement separately from
                // `startup_reconcile_incomplete` so re-adoption cannot falsely clear it!
                self.shared_binary_recycle_pending
                    .store(true, Ordering::Release);
                if !failed.iter().any(|f| f == "shared") {
                    failed.push("shared".to_owned());
                }
                warn!(error = %err, "stale shared Codex recycle failed");
            } else {
                self.stats.shared_restarts.fetch_add(1, Ordering::Relaxed);
                self.stats.recycle_performed.fetch_add(1, Ordering::Relaxed);
                if !codex_vms.is_empty() && self.mode == CodexKernelMode::Shared {
                    let res = self
                        .reconcile_shared_codex_accounts_verified(codex_vms, routing, 3)
                        .await;
                    let post_digest = read_running_shared_digest();
                    if res.ok && post_digest.as_deref() == Some(target_digest.as_str()) {
                        self.startup_reconcile_incomplete
                            .store(false, Ordering::Release);
                        self.shared_binary_recycle_pending
                            .store(false, Ordering::Release);
                        // P2-4 (N7): Clear any earlier startup-recovery `"shared"` failure from
                        // the same pass once verified replacement succeeded with matching digest,
                        // so `RecycleOutcome` never reports both `recycled_shared=true` and
                        // `failed=["shared"]`.
                        if failed.iter().any(|f| f == "shared") {
                            warn!(
                                "earlier shared Codex startup recovery failure resolved by verified stale-binary replacement in same pass"
                            );
                            failed.retain(|f| f != "shared");
                        }
                        recycled_shared = true;
                    } else {
                        if !res.ok {
                            self.startup_reconcile_incomplete
                                .store(true, Ordering::Release);
                        }
                        self.shared_binary_recycle_pending
                            .store(true, Ordering::Release);
                        if !failed.iter().any(|f| f == "shared") {
                            failed.push("shared".to_owned());
                        }
                        warn!(
                            missing = res.missing.len(),
                            "shared Codex stale-binary re-registration failed or digest still stale"
                        );
                    }
                } else {
                    self.shared_binary_recycle_pending
                        .store(false, Ordering::Release);
                    if failed.iter().any(|f| f == "shared") {
                        warn!(
                            "earlier shared Codex startup recovery failure resolved by shared kernel stop in same pass"
                        );
                        failed.retain(|f| f != "shared");
                    }
                    recycled_shared = true;
                }
            }
        }

        let mut recycled_per_slot = Vec::new();
        for vm_id in stale_per_slots {
            match self.stop_per_slot_codex_kernel(&vm_id).await {
                Ok(()) => {
                    self.stats.recycle_performed.fetch_add(1, Ordering::Relaxed);
                    recycled_per_slot.push(vm_id);
                }
                Err(_) => {
                    failed.push(vm_id);
                }
            }
        }

        verify_owner(RecycleOutcome {
            checked: true,
            recycled_shared,
            recycled_per_slot,
            deferred: Vec::new(),
            failed,
            skipped_reason: None,
            current_digest,
        })
    }

    // ------------------------------------------------------------------------
    // Metrics Snapshots (for `dbmetrics.rs` / `GET /api/panel/database/metrics`)
    // ------------------------------------------------------------------------

    /// Snapshot matching `codex_kernel_supervisor` in `src/lib/db/database-metrics.mjs`.
    pub fn supervisor_stats(&self) -> Value {
        let (bin_path, bin_source) = self.resolve_bin_path();
        let current_digest = self.bin_digest_for(&bin_path);
        let per_slot_running = self.per_slot.lock().len();
        json!({
            "mode": self.mode.as_str(),
            "bin_path": bin_path.to_string_lossy(),
            "bin_source": bin_source,
            "bin_present": is_executable_file(&bin_path),
            "bin_digest": current_digest,
            "per_slot_running": per_slot_running,
            "shared_starts": self.stats.shared_starts.load(Ordering::Relaxed),
            "shared_adopts": self.stats.shared_adopts.load(Ordering::Relaxed),
            "shared_restarts": self.stats.shared_restarts.load(Ordering::Relaxed),
            "shared_failures": self.stats.shared_failures.load(Ordering::Relaxed),
            "per_slot_starts": self.stats.per_slot_starts.load(Ordering::Relaxed),
            "per_slot_stops": self.stats.per_slot_stops.load(Ordering::Relaxed),
            "reconcile_runs": self.stats.reconcile_runs.load(Ordering::Relaxed),
            "reconcile_failures": self.stats.reconcile_failures.load(Ordering::Relaxed),
            "recycle_runs": self.stats.recycle_runs.load(Ordering::Relaxed),
            "recycle_performed": self.stats.recycle_performed.load(Ordering::Relaxed),
            "abi1_fallbacks": self.stats.abi1_fallbacks.load(Ordering::Relaxed),
        })
    }

    /// Snapshot matching `codex_kernel_shared` in `src/lib/db/database-metrics.mjs`.
    pub fn shared_kernel_info(&self) -> Value {
        let paths = self.shared_paths();
        let st = self.shared.lock();
        let pid = st.child.as_ref().map(|c| c.pid);
        let alive = pid.is_some_and(pid_alive);
        let running_digest = fs::read_to_string(&paths.bin_marker_path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| st.child.as_ref().and_then(|c| c.bin_digest.clone()));
        let accounts_cached = self.account_generations.lock().len();
        json!({
            "enabled": self.mode == CodexKernelMode::Shared,
            "socket_path": paths.sock_path.to_string_lossy(),
            "socket_present": paths.sock_path.exists(),
            "pid": pid,
            "alive": alive,
            "adopted": st.child.as_ref().is_some_and(|c| c.adopted),
            "started_at_ms": st.child.as_ref().map(|c| c.started_at_ms),
            "abi_version": st.abi_version,
            "version": st.version,
            "capabilities": st.capabilities,
            "running_digest": running_digest,
            "accounts_registered": st.last_reconcile_registered.max(accounts_cached),
            "last_reconcile_at": st.last_reconcile_at_ms.map(|ms| vm2_store::jscompat_local::iso_from_ms(ms as i64)),
            "last_reconcile_ok": st.last_reconcile_ok,
            "last_error": st.last_error,
        })
    }

    /// Combined snapshot for `dbmetrics.rs` (`codex_runtime`, `codex_kernel_supervisor`,
    /// `codex_kernel_shared`).
    pub fn dbmetrics_bundle(&self) -> Value {
        let shared_info = self.shared_kernel_info();
        let sup_stats = self.supervisor_stats();
        let runtime = json!({
            "mode": self.mode.as_str(),
            "shared_alive": shared_info.get("alive").and_then(Value::as_bool).unwrap_or(false),
            "shared_accounts": shared_info.get("accounts_registered").and_then(Value::as_u64).unwrap_or(0),
            "per_slot_running": sup_stats.get("per_slot_running").and_then(Value::as_u64).unwrap_or(0),
        });
        json!({
            "codex_runtime": runtime,
            "codex_kernel_supervisor": sup_stats,
            "codex_kernel_shared": shared_info,
        })
    }
}

fn parse_describe_response(resp: &CodexUdsJsonResponse) -> CodexProbeResult {
    if !resp.ok {
        return CodexProbeResult {
            ok: false,
            abi_version: 0,
            capabilities: Vec::new(),
            version: None,
            shared_abi2: false,
            error: resp
                .error
                .clone()
                .or_else(|| Some(format!("describe_http_{}", resp.status))),
        };
    }
    let Some(v) = resp.json.as_ref() else {
        return CodexProbeResult {
            ok: false,
            abi_version: 0,
            capabilities: Vec::new(),
            version: None,
            shared_abi2: false,
            error: Some("describe_invalid_json".to_owned()),
        };
    };
    let abi_version = v
        .get("abi_version")
        .or_else(|| v.get("abi"))
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let capabilities: Vec<String> = v
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let version = v
        .get("version")
        .or_else(|| v.get("kernel_version"))
        .or_else(|| v.get("software_version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let has_shared_cap = capabilities
        .iter()
        .any(|c| c == "shared_host_v2" || c == "shared_host" || c == "multi_account");
    let shared_abi2 = abi_version >= 2 || has_shared_cap;
    CodexProbeResult {
        ok: true,
        abi_version,
        capabilities,
        version,
        shared_abi2,
        error: None,
    }
}

fn encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Helper to spawn startup verified shared ABI 2 reconcile non-blockingly (`src/server.mjs:3757-3792`).
pub fn spawn_startup_shared_reconcile(
    supervisor: Arc<CodexKernelSupervisor>,
    codex_vms: Vec<Value>,
    routing: Value,
) {
    if std::env::var("KIN_CRS_MOCK").ok().as_deref() == Some("1") {
        return;
    }
    if supervisor.mode() != CodexKernelMode::Shared {
        return;
    }
    if codex_vms.is_empty() {
        if supervisor.shared_paths().sock_path.exists() {
            tokio::spawn(async move {
                let result = supervisor.reload_shared_warm_settings(&routing).await;
                if result["status"] != "applied" {
                    warn!(status = ?result["status"], "shared Codex warm settings not confirmed at startup");
                }
            });
        }
        return;
    }
    // Mark incomplete BEFORE spawning so an early SIGHUP arriving while startup reconcile is
    // blocked on an old-color socket still knows shared Codex recovery is required.
    supervisor
        .startup_reconcile_incomplete
        .store(true, Ordering::Release);
    tokio::spawn(async move {
        let out = supervisor
            .reconcile_shared_codex_accounts_verified(&codex_vms, &routing, 3)
            .await;
        supervisor
            .startup_reconcile_incomplete
            .store(!out.ok, Ordering::Release);
        if out.ok {
            info!(
                registered = out.registered,
                removed = out.removed,
                attempts = out.attempts,
                "startup shared codex kernel reconcile succeeded"
            );
        } else {
            warn!(
                attempted = out.attempted,
                registered = out.registered,
                missing = ?out.missing,
                attempts = out.attempts,
                error = ?out.error,
                "startup shared codex kernel reconcile incomplete"
            );
        }
    });
}

/// What [`recover_per_slot_codex_kernels`] did, by slot id. Slots whose kernel this process already
/// owns are in no list.
#[derive(Debug, Default)]
pub struct PerSlotRecovery {
    pub started: Vec<String>,
    /// Another process still listens on the slot's socket; retry once it is gone.
    pub deferred: Vec<String>,
    pub failed: Vec<String>,
}

enum SlotRecovery {
    Owned,
    Started,
    Deferred(String),
    Failed(String),
}

/// Local host-runtime Codex slots recorded `running` (per-slot mode only).
fn per_slot_recovery_targets(supervisor: &CodexKernelSupervisor) -> Vec<String> {
    if supervisor.mode() != CodexKernelMode::PerSlot {
        return Vec::new();
    }
    local_codex_vm_records(&supervisor.project_root, false)
        .iter()
        .filter(|vm| {
            vm["status"]
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("running"))
                && vm2_slot::kind::is_host_runtime(&vm2_slot::json_bridge::from_serde(vm))
        })
        .filter_map(|vm| vm["id"].as_str().map(str::to_owned))
        .collect()
}

/// Runs on the slot's queue, so no panel start or stop can come between the check and the start.
async fn recover_per_slot_codex_kernel(
    supervisor: &CodexKernelSupervisor,
    lifecycle: &SlotLifecycle,
    vm_id: &str,
) -> SlotRecovery {
    if supervisor.slot_owner(vm_id) == Some(CodexKernelMode::PerSlot) {
        return SlotRecovery::Owned;
    }
    if supervisor.shutting_down.load(Ordering::Acquire) {
        return SlotRecovery::Deferred("this process is shutting down".to_owned());
    }
    if supervisor.has_residual_per_slot_kernel(vm_id).await {
        let health = supervisor.per_slot_health(vm_id).await;
        return SlotRecovery::Deferred(if is_healthy_per_slot_response(&health, vm_id) {
            "another process still serves the slot".to_owned()
        } else {
            format!(
                "another process still listens but is unhealthy: {}",
                health
                    .error
                    .unwrap_or_else(|| format!("HTTP {}", health.status))
            )
        });
    }
    let start = SlotCmd::Start {
        by: StartBy::Auto,
        bind_subscription: false,
        actor: "system".into(),
    };
    supervisor.recovering.lock().insert(vm_id.to_owned(), false);
    let started = lifecycle.run(vm_id, start).await;
    let socket_taken = supervisor.recovering.lock().remove(vm_id) == Some(true);
    match started {
        Err(e) if socket_taken => SlotRecovery::Deferred(e.message),
        Ok(_) if supervisor.slot_owner(vm_id) == Some(CodexKernelMode::PerSlot) => {
            SlotRecovery::Started
        }
        Ok(_) => SlotRecovery::Deferred("the start launched no kernel".to_owned()),
        Err(e) => SlotRecovery::Failed(format!("{}: {}", e.code, e.message)),
    }
}

/// Start the per-slot kernel of every running local host slot that has none (#4891). A socket with
/// a live listener is left alone, healthy or not: its owner may be a draining blue/green peer.
pub async fn recover_per_slot_codex_kernels(
    supervisor: &Arc<CodexKernelSupervisor>,
    lifecycle: &Arc<SlotLifecycle>,
) -> PerSlotRecovery {
    use futures_util::{StreamExt, stream};

    let results: Vec<(String, SlotRecovery)> = stream::iter(per_slot_recovery_targets(supervisor))
        .map(|vm_id| async move {
            let (sup, lc, id) = (supervisor.clone(), lifecycle.clone(), vm_id.clone());
            let result = lifecycle
                .exec
                .run(&vm_id, move || async move {
                    recover_per_slot_codex_kernel(&sup, &lc, &id).await
                })
                .await
                .unwrap_or_else(|e| SlotRecovery::Failed(e.to_string()));
            (vm_id, result)
        })
        .buffered(8)
        .collect()
        .await;
    let mut out = PerSlotRecovery::default();
    for (vm_id, result) in results {
        match result {
            SlotRecovery::Owned => {}
            SlotRecovery::Started => {
                info!(vm_id = %vm_id, "per-slot codex kernel recovered");
                out.started.push(vm_id);
            }
            SlotRecovery::Deferred(reason) => {
                warn!(vm_id = %vm_id, reason = %reason, "per-slot codex kernel recovery deferred");
                out.deferred.push(vm_id);
            }
            SlotRecovery::Failed(reason) => {
                warn!(vm_id = %vm_id, reason = %reason, "per-slot codex kernel recovery failed");
                out.failed.push(vm_id);
            }
        }
    }
    out
}

/// Startup half of the per-slot recovery. Next to a peer that may still be draining it waits until
/// the peer is gone: a leader that boots directly may never get a peer-gone or `SIGHUP`.
pub async fn startup_per_slot_recovery(
    supervisor: Arc<CodexKernelSupervisor>,
    lifecycle: Arc<SlotLifecycle>,
    handover: Arc<HandoverCoordinator>,
    timings: ReaderTimings,
) {
    if std::env::var("KIN_CRS_MOCK").ok().as_deref() == Some("1") {
        return;
    }
    let targets = per_slot_recovery_targets(&supervisor);
    if !targets.is_empty() && handover.peer_may_be_draining() {
        for vm_id in targets {
            warn!(
                vm_id = %vm_id,
                reason = "a draining blue/green peer may still run",
                "per-slot codex kernel recovery deferred"
            );
        }
        handover.wait_peer_gone(timings).await;
        if handover.role() != GatewayRole::Leader || handover.is_shutting_down() {
            return;
        }
    }
    recover_per_slot_codex_kernels(&supervisor, &lifecycle).await;
}

/// The Codex half of the blue/green exclusive pass: stale-kernel recycle, then per-slot recovery.
/// A deferred or failed slot keeps the pass retryable for the next notification.
pub async fn recycle_and_recover_codex_kernels(
    supervisor: &Arc<CodexKernelSupervisor>,
    lifecycle: &Arc<SlotLifecycle>,
    is_exclusive_leader: bool,
    active_inflight: u64,
    codex_vms: &[Value],
    routing: &Value,
) -> RecycleOutcome {
    let mut outcome = supervisor
        .recycle_stale_codex_kernels(is_exclusive_leader, active_inflight, codex_vms, routing)
        .await;
    if is_exclusive_leader && std::env::var("KIN_CRS_MOCK").ok().as_deref() != Some("1") {
        let recovered = recover_per_slot_codex_kernels(supervisor, lifecycle).await;
        for (ids, into) in [
            (recovered.started, &mut outcome.recycled_per_slot),
            (recovered.deferred, &mut outcome.deferred),
            (recovered.failed, &mut outcome.failed),
        ] {
            for id in ids {
                if !into.contains(&id) {
                    into.push(id);
                }
            }
        }
    }
    outcome
}

/// Cross-process advisory lock guard (`codex-shared-kernel.sock.lock`) serializing shared socket
/// inspection/unlink/spawn across overlapping blue-green colors.
#[cfg(unix)]
struct SharedSocketFlock(std::fs::File);

#[cfg(unix)]
impl Drop for SharedSocketFlock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
async fn acquire_shared_socket_flock_bounded(
    sock_path: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<SharedSocketFlock, String> {
    use std::os::unix::io::AsRawFd;
    // IMPORTANT: NEVER lock `<sock_path>.lock`! `kin-codex-kernel` itself takes `flock(LOCK_EX)`
    // on `<sock_path>.lock` in `listener::locked_bind()`; holding `<sock_path>.lock` here across
    // `Command::spawn()` deadlocks the spawned child with `"kernel socket is owned by another process"`.
    // Use a separate supervisor coordination lock `<sock_path>.supervisor.lock` instead.
    let lock_path = sock_path.with_extension("sock.supervisor.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create shared codex lock dir failed: {e}"))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("open shared codex lock failed: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("shared codex lock acquisition cancelled by shutdown".to_owned());
        }
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(SharedSocketFlock(file));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EINTR)
        {
            return Err(format!("flock shared codex lock failed: {err}"));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting {}ms for shared codex socket flock",
                timeout.as_millis()
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(not(unix))]
struct SharedSocketFlock;

#[cfg(not(unix))]
async fn acquire_shared_socket_flock_bounded(
    _sock_path: &Path,
    _timeout: Duration,
    _cancel: &AtomicBool,
) -> Result<SharedSocketFlock, String> {
    Ok(SharedSocketFlock)
}

#[cfg(test)]
/// Serializes `UnixListener::drop()` + `connect()` probes in `handover_tests` (write lock)
/// against subprocess `fork()`/`execve()` in `cli_contract_tests` (read lock) so a sibling
/// child between `fork()` and `execve()` never transiently keeps the dropped listener FD open.
pub(crate) static TEST_FORK_LISTENER_GATE: tokio::sync::RwLock<()> =
    tokio::sync::RwLock::const_new(());

#[cfg(test)]
mod handover_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[tokio::test]
    async fn handover_recovers_a_dead_same_digest_socket_only_when_exclusive() {
        let _exclusive_no_fork = TEST_FORK_LISTENER_GATE.write().await;
        let root = std::env::temp_dir().join(format!("bg-{}", Uuid::new_v4().simple()));
        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        let paths = supervisor.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        // Deliberately non-executable: recovery must surface the failed restart.
        fs::write(bin, b"stub").unwrap();
        fs::write(
            &paths.bin_marker_path,
            supervisor.current_bin_digest().unwrap(),
        )
        .unwrap();
        let listener = UnixListener::bind(&paths.sock_path).unwrap();
        let slots = [json!({"id":"local"})];
        let routing = json!({});
        let run = |leader| supervisor.recycle_stale_codex_kernels(leader, 1, &slots, &routing);
        assert!(run(true).await.failed.is_empty());
        assert_eq!(supervisor.stats.reconcile_runs.load(Ordering::Relaxed), 0);
        drop(listener);
        assert!(run(false).await.failed.is_empty());
        assert_eq!(supervisor.stats.reconcile_runs.load(Ordering::Relaxed), 0);
        let result = run(true).await;
        assert_eq!(result.failed, ["shared"]);
        assert!(!result.recycled_shared);
        assert!(supervisor.stats.reconcile_runs.load(Ordering::Relaxed) > 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sighup_exclusive_reconciles_after_sigusr2_health_timeout_race() {
        let _exclusive_no_fork = TEST_FORK_LISTENER_GATE.write().await;
        let root = std::env::temp_dir().join(format!("bg-race-{}", Uuid::new_v4().simple()));
        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        let paths = supervisor.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"stub").unwrap();
        fs::write(
            &paths.bin_marker_path,
            supervisor.current_bin_digest().unwrap(),
        )
        .unwrap();

        // Step 1: Old color still holds `codex-shared-kernel.sock` on SIGUSR2; our startup
        // reconcile saw health_timeout / failure and marked `startup_reconcile_incomplete = true`.
        let old_listener = UnixListener::bind(&paths.sock_path).unwrap();
        supervisor
            .startup_reconcile_incomplete
            .store(true, Ordering::Release);
        let slots = [json!({"id":"codex-slot-1"})];
        let routing = json!({});

        // While NOT exclusive leader yet, SIGHUP pass must not recover.
        let non_exclusive = supervisor
            .recycle_stale_codex_kernels(false, 0, &slots, &routing)
            .await;
        assert!(non_exclusive.failed.is_empty());
        assert_eq!(supervisor.stats.reconcile_runs.load(Ordering::Relaxed), 0);

        // Step 2: Old color exits (drops listener) or even if socket file lingered, SIGHUP
        // exclusive pass MUST re-trigger shared startup & full-slot reconcile despite matching
        // bin digest and even with active_inflight > 0!
        drop(old_listener);
        let exclusive_after_exit = supervisor
            .recycle_stale_codex_kernels(true, 2, &slots, &routing)
            .await;
        assert_eq!(exclusive_after_exit.failed, ["shared"]);
        assert!(
            supervisor.stats.reconcile_runs.load(Ordering::Relaxed) > 0,
            "SIGHUP exclusive pass must re-run shared Codex reconcile after SIGUSR2 race"
        );
        assert!(
            supervisor
                .startup_reconcile_incomplete
                .load(Ordering::Acquire),
            "incomplete flag stays armed for retry until reconcile succeeds"
        );

        // Also verify: even while a socket is STILL bound (e.g. lingering old-token listener),
        // `startup_reconcile_incomplete == true` still forces reconcile on exclusive SIGHUP!
        let runs_before = supervisor.stats.reconcile_runs.load(Ordering::Relaxed);
        let _lingering = UnixListener::bind(&paths.sock_path).unwrap();
        let exclusive_lingering = supervisor
            .recycle_stale_codex_kernels(true, 1, &slots, &routing)
            .await;
        assert_eq!(exclusive_lingering.failed, ["shared"]);
        assert!(
            supervisor.stats.reconcile_runs.load(Ordering::Relaxed) > runs_before,
            "SIGHUP exclusive pass must re-run reconcile even if a stale socket lingers"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod diagnose_kernel_tests {
    //! #4550: shared mode, the shared daemon answers `404` for an account that a per-slot kernel
    //! still serves. [`CodexKernelSupervisor::diagnose_kernel`] must report the serving kernel
    //! and stay read-only.
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    /// Serves `reply(first request line)` on `sock` until dropped; counts connections.
    fn serve(
        sock: &Path,
        reply: impl Fn(&str) -> (u16, &'static str) + Send + Sync + 'static,
    ) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = UnixListener::bind(sock).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = reply(req.lines().next().unwrap_or(""));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (hits, task)
    }

    struct Fixture {
        root: PathBuf,
        sup: CodexKernelSupervisor,
    }

    impl Fixture {
        fn new() -> Self {
            // Short root: macOS `sun_path` is ~104 bytes.
            let root = std::env::temp_dir()
                .join(format!("dk{}", &Uuid::new_v4().simple().to_string()[..8]));
            let mut sup = CodexKernelSupervisor::new(root.clone());
            sup.mode = CodexKernelMode::Shared;
            let shared = sup.shared_paths();
            fs::create_dir_all(&shared.run_dir).unwrap();
            fs::write(&shared.token_path, "tok-shared").unwrap();
            fs::create_dir_all(sup.per_slot_paths("vm-a").run_dir).unwrap();
            Self { root, sup }
        }

        fn shared(
            &self,
            account: (u16, &'static str),
        ) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            serve(&self.sup.shared_paths().sock_path, move |line| {
                if line.starts_with("GET /internal/v1/accounts/vm-a/health ") {
                    account
                } else {
                    (200, r#"{"ok":true,"abi":2,"registry_state":"ready"}"#)
                }
            })
        }

        fn per_slot(
            &self,
            reply: (u16, &'static str),
        ) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            serve(&self.sup.per_slot_paths("vm-a").sock_path, move |_| reply)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    const READY: &str =
        r#"{"ok":true,"ref":"vm-a","state":"ready","credential":"ok","proxy_ok":true}"#;
    const UNKNOWN: &str = r#"{"ok":false,"code":"account_unknown"}"#;
    const PER_SLOT_OK: &str = r#"{"ok":true,"abi":1,"proxy_ok":true}"#;

    #[tokio::test]
    async fn per_slot_requires_connected_node_for_node_local_exit() {
        let fx = Fixture::new();
        let vm = json!({"id":"vm-a", "node_id":"disconnected-test-node",
            "proxy":{"id":"px-local", "host":"local", "port":0}});
        let result = fx.sup.ensure_per_slot_codex_kernel(&vm, &json!({})).await;
        assert_eq!(result.err().as_deref(), Some("node_egress_unavailable"));
    }

    #[tokio::test]
    async fn registered_shared_account_never_probes_the_per_slot_socket() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        for (account, healthy) in [
            ((200, READY), true),
            (
                (200, r#"{"ok":false,"state":"failing","proxy_ok":false}"#),
                false,
            ),
        ] {
            let (shared_hits, shared_task) = fx.shared(account);
            let (per_slot_hits, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));
            let d = fx.sup.diagnose_kernel("vm-a").await;
            assert_eq!(d.serving_mode, CodexKernelMode::Shared);
            assert_eq!(d.health.status, 200);
            assert_eq!(
                d.health.json.as_ref().and_then(|j| j.get("ok")) == Some(&Value::Bool(true)),
                healthy
            );
            assert!(d.shared_account_missing.is_none());
            assert_eq!(shared_hits.load(Ordering::SeqCst), 1);
            assert_eq!(
                per_slot_hits.load(Ordering::SeqCst),
                0,
                "#3858: no per-slot probe"
            );
            shared_task.abort();
            per_slot_task.abort();
            let _ = fs::remove_file(fx.sup.shared_paths().sock_path);
            let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        }
    }

    #[tokio::test]
    async fn shared_404_with_a_live_per_slot_kernel_reports_the_per_slot_kernel() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((404, UNKNOWN));
        let (per_slot_hits, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::PerSlot);
        assert_eq!(d.health.status, 200);
        assert!(d.health.ok);
        assert_eq!(d.shared_account_missing.as_deref(), Some("account_unknown"));
        assert_eq!(per_slot_hits.load(Ordering::SeqCst), 1);
        // The old probe reports the shared 404 as-is (the #4550 false `down`).
        assert_eq!(fx.sup.account_health("vm-a").await.status, 404);
        shared_task.abort();
        per_slot_task.abort();
    }

    /// End to end through the diagnose fact and check: the exact #4550 combination (shared daemon
    /// up, account `404 account_unknown`, per-slot kernel `200`) is a warning, not a failure.
    #[tokio::test]
    async fn issue_4550_repro_is_not_a_kernel_failure() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((404, UNKNOWN));
        let (_p, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));
        let fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
        let c = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(c["status"], "warn", "{c}");
        assert_eq!(c["code"], "codex_kernel_per_slot_fallback");
        assert_eq!(c["detail"]["mode"], "per-slot");
        assert_eq!(c["detail"]["configured_mode"], "shared");
        assert_eq!(c["detail"]["shared_account"], "account_unknown");
        per_slot_task.abort();

        // Same shared answer, no per-slot kernel left:
        // - Untracked slot -> idle warning (on-demand).
        // - Tracked slot -> error (`codex_kernel_unhealthy`).
        let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        let idle_fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
        let idle_check = crate::cp_wire::diagnose::kernel_check("codex", true, &idle_fact, false);
        assert_eq!(idle_check["status"], "warn", "{idle_check}");
        assert_eq!(idle_check["code"], "codex_kernel_idle");

        fx.sup.account_generations.lock().insert("vm-a".into(), 1);
        let fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
        let c = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(c["status"], "error", "{c}");
        assert_eq!(c["code"], "codex_kernel_unhealthy");
        assert_eq!(fact["mode"], "shared");
        assert_eq!(fact["status"], 404);
        shared_task.abort();
    }

    #[tokio::test]
    async fn shared_404_without_a_live_per_slot_kernel_stays_a_shared_failure() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((404, UNKNOWN));
        let ps = fx.sup.per_slot_paths("vm-a");

        // No per-slot socket at all.
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::Shared);
        assert_eq!(d.health.status, 404);
        assert!(!d.health.ok);
        assert_eq!(d.shared_account_missing.as_deref(), Some("account_unknown"));

        // A stale socket path nobody listens on: still a failure, and diagnosis leaves it (and the
        // missing token) alone — no unlink, no token creation.
        fs::write(&ps.sock_path, b"").unwrap();
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::Shared);
        assert_eq!(d.health.status, 404);
        assert!(
            ps.sock_path.exists(),
            "diagnosis must not unlink the socket"
        );
        assert!(!ps.token_path.exists(), "diagnosis must not create a token");
        fs::remove_file(&ps.sock_path).unwrap();

        // A per-slot kernel that answers but is unhealthy.
        let (per_slot_hits, per_slot_task) = fx.per_slot((503, r#"{"ok":false}"#));
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::Shared);
        assert_eq!(d.health.status, 404);
        assert_eq!(per_slot_hits.load(Ordering::SeqCst), 1);
        per_slot_task.abort();
        shared_task.abort();
    }

    #[tokio::test]
    async fn p1_1_rejects_shared_owner_socket_alias_and_shared_abi2_health() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((
            404,
            r#"{"error":{"code":"account_unknown","message":"unknown account vm-a","type":"kin_error"}}"#,
        ));

        // 1. Tracked shared owner must not probe or accept per-slot fallback.
        fx.sup.account_generations.lock().insert("vm-a".into(), 1);
        let (per_slot_hits, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::Shared);
        assert_eq!(d.health.status, 404);
        assert_eq!(
            per_slot_hits.load(Ordering::SeqCst),
            0,
            "shared owner must not probe per-slot socket"
        );
        per_slot_task.abort();
        let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        fx.sup.account_generations.lock().clear();

        // 2. runtime.codex_kernel_socket aliased to shared socket must be rejected even when
        //    a separate per-slot listener exists.
        let (per_slot_hits, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));
        let aliased_vm = json!({
            "id": "vm-a",
            "runtime": {
                "type": "host",
                "codex_kernel_socket": fx.sup.shared_paths().sock_path.to_string_lossy(),
            }
        });
        let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &aliased_vm).await;
        assert_eq!(
            fact["ok"], false,
            "aliased runtime socket must fail: {fact}"
        );
        assert_eq!(fact["mode"], "shared");
        assert_ne!(fact["idle"], true, "aliased runtime socket is not idle");
        let (slotexec_ok, slotexec_st, slotexec_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
        assert!(!slotexec_ok);
        assert_eq!(slotexec_st, "error");
        assert_eq!(slotexec_code, Some("codex_kernel_unhealthy"));
        assert_eq!(per_slot_hits.load(Ordering::SeqCst), 0);
        per_slot_task.abort();
        let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);

        // 3. Symlink at per-slot socket pointing to shared socket must be rejected.
        std::os::unix::fs::symlink(
            fx.sup.shared_paths().sock_path,
            fx.sup.per_slot_paths("vm-a").sock_path,
        )
        .unwrap();
        let d = fx.sup.diagnose_kernel("vm-a").await;
        assert_eq!(d.serving_mode, CodexKernelMode::Shared);
        assert_eq!(d.health.status, 404);
        let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);

        // 3. Per-slot listener answering shared ABI 2 health or wrong vm_id must be rejected.
        for (label, body) in [
            (
                "shared abi 2 response",
                r#"{"ok":true,"abi":2,"registry_state":"ready","accounts":{"total":0}}"#,
            ),
            (
                "mismatched vm_id",
                r#"{"ok":true,"abi":1,"vm_id":"vm-other"}"#,
            ),
        ] {
            let (_h, task) = fx.per_slot((200, body));
            let d = fx.sup.diagnose_kernel("vm-a").await;
            assert_eq!(d.serving_mode, CodexKernelMode::Shared, "{label}");
            assert_eq!(d.health.status, 404, "{label}");
            task.abort();
            let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        }

        shared_task.abort();
    }

    #[tokio::test]
    async fn p1_2_rejects_503_ok_true_204_and_200_invalid_or_empty_json() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((404, UNKNOWN));

        for (label, reply) in [
            ("503 with ok:true", (503, r#"{"ok":true,"abi":1}"#)),
            ("204 empty body", (204, "")),
            ("200 invalid json", (200, "<html>not-json</html>")),
            ("200 empty body", (200, "")),
            ("200 missing ok", (200, r#"{"abi":1,"proxy_ok":true}"#)),
        ] {
            let (_h, task) = fx.per_slot(reply);
            let d = fx.sup.diagnose_kernel("vm-a").await;
            assert_eq!(d.serving_mode, CodexKernelMode::Shared, "{label}");
            assert_eq!(d.health.status, 404, "{label}");
            let fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
            assert_eq!(fact["ok"], false, "{label}: {fact}");
            let (slotexec_ok, slotexec_st, slotexec_code) =
                crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
            assert!(
                !slotexec_ok,
                "{label}: slotexec recovery diagnosis must reject unhealthy kernel"
            );
            assert_eq!(slotexec_st, "error", "{label}");
            assert_eq!(slotexec_code, Some("codex_kernel_unhealthy"), "{label}");
            task.abort();
            let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        }

        shared_task.abort();
    }

    #[tokio::test]
    async fn p2_1_untracked_credentialed_slot_with_shared_404_and_no_listener_is_idle() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((
            404,
            r#"{"error":{"code":"account_unknown","message":"unknown account vm-a","type":"kin_error"}}"#,
        ));

        // Untracked + no per-slot listener -> idle (warn), NOT error, and NOT no-credential skip.
        let fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
        assert_eq!(fact["idle"], true, "{fact}");
        let cred_check = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(cred_check["status"], "warn", "{cred_check}");
        assert_eq!(cred_check["code"], "codex_kernel_idle", "{cred_check}");
        let no_cred_check = crate::cp_wire::diagnose::kernel_check("codex", false, &fact, false);
        assert_eq!(no_cred_check["status"], "skip", "{no_cred_check}");

        // Once tracked by shared supervisor, the same 404 with no per-slot listener IS an error.
        fx.sup.account_generations.lock().insert("vm-a".into(), 1);
        let tracked_fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
        assert_ne!(tracked_fact["idle"], true, "{tracked_fact}");
        let err_check = crate::cp_wire::diagnose::kernel_check("codex", true, &tracked_fact, false);
        assert_eq!(err_check["status"], "error", "{err_check}");
        assert_eq!(err_check["code"], "codex_kernel_unhealthy", "{err_check}");

        shared_task.abort();
    }

    #[tokio::test]
    async fn p2_2_preserves_error_code_for_both_nested_059_and_top_level_shapes() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_p, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));

        for (label, body) in [
            (
                "0.5.9 nested error.code",
                r#"{"error":{"code":"account_unknown","message":"unknown account vm-a","type":"kin_error"}}"#,
            ),
            ("top-level code", r#"{"ok":false,"code":"account_unknown"}"#),
        ] {
            let (_s, shared_task) = fx.shared((404, body));
            let d = fx.sup.diagnose_kernel("vm-a").await;
            assert_eq!(d.serving_mode, CodexKernelMode::PerSlot, "{label}");
            assert_eq!(
                d.shared_account_missing.as_deref(),
                Some("account_unknown"),
                "{label}"
            );
            let fact = crate::cp_wire::diagnose::codex_kernel_health(&fx.sup, "vm-a").await;
            assert_eq!(fact["shared_account"], "account_unknown", "{label}");
            shared_task.abort();
            let _ = fs::remove_file(fx.sup.shared_paths().sock_path);
        }

        per_slot_task.abort();
    }

    #[tokio::test]
    async fn followup_p1_missing_shared_socket_still_enforces_per_slot_identity_and_blocks_slotexec()
     {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        // Deliberately NO shared socket on disk while mode == Shared.
        assert!(!fx.sup.shared_paths().sock_path.exists());
        let vm = json!({
            "id": "vm-a",
            "runtime": { "type": "host" }
        });

        for (label, body) in [
            ("wrong vm_id", r#"{"ok":true,"abi":1,"vm_id":"vm-other"}"#),
            (
                "shared ABI 2 daemon",
                r#"{"ok":true,"abi":2,"registry_state":"ready","accounts":{"total":1}}"#,
            ),
        ] {
            let (_h, per_slot_task) = fx.per_slot((200, body));
            let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
            assert_eq!(fact["ok"], false, "{label}: {fact}");
            let check = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
            assert_eq!(check["status"], "error", "{label}: {check}");
            assert_eq!(check["code"], "codex_kernel_unhealthy", "{label}: {check}");
            let (slotexec_ok, slotexec_st, slotexec_code) =
                crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
            assert!(!slotexec_ok, "{label}: slotexec must not mark ready");
            assert_eq!(slotexec_st, "error", "{label}");
            assert_eq!(slotexec_code, Some("codex_kernel_unhealthy"), "{label}");
            per_slot_task.abort();
            let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        }
    }

    #[tokio::test]
    async fn followup_p1_top_level_kernel_socket_shared_alias_rejects_stale_per_slot_listener() {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((
            404,
            r#"{"error":{"code":"account_unknown","message":"unknown account vm-a","type":"kin_error"}}"#,
        ));
        let (per_slot_hits, per_slot_task) = fx.per_slot((200, PER_SLOT_OK));

        // Top-level `kernel_socket` (inference's highest-priority field) points to shared daemon.
        let vm_top_ks = json!({
            "id": "vm-a",
            "kernel_socket": fx.sup.shared_paths().sock_path.to_string_lossy(),
            "runtime": { "type": "host" }
        });
        let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm_top_ks).await;
        assert_eq!(
            fact["ok"], false,
            "top-level kernel_socket pointing to shared daemon must fail: {fact}"
        );
        assert_eq!(fact["mode"], "shared", "{fact}");
        assert_ne!(fact["idle"], true, "{fact}");
        assert_eq!(
            per_slot_hits.load(Ordering::SeqCst),
            0,
            "stale default per-slot socket must not be probed"
        );
        let (slotexec_ok, slotexec_st, slotexec_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
        assert!(!slotexec_ok);
        assert_eq!(slotexec_st, "error");
        assert_eq!(slotexec_code, Some("codex_kernel_unhealthy"));

        // Explicit custom non-shared top-level `kernel_socket` that exists is probed directly
        // instead of the default per-slot socket (matching inference).
        let custom_sock = fx.root.join("custom-vm-a.sock");
        let (custom_hits, custom_task) = serve(&custom_sock, |_| {
            (200, r#"{"ok":true,"abi":1,"vm_id":"vm-a","proxy_ok":true}"#)
        });
        let vm_custom_ks = json!({
            "id": "vm-a",
            "kernel_socket": custom_sock.to_string_lossy(),
            "runtime": { "type": "host" }
        });
        let custom_fact =
            crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm_custom_ks).await;
        assert_eq!(custom_fact["ok"], true, "{custom_fact}");
        assert_eq!(custom_fact["mode"], "per-slot", "{custom_fact}");
        assert_eq!(custom_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            per_slot_hits.load(Ordering::SeqCst),
            0,
            "default per-slot socket must not be probed when explicit custom kernel_socket exists"
        );

        custom_task.abort();
        per_slot_task.abort();
        shared_task.abort();
    }

    #[tokio::test]
    async fn followup_p1_missing_explicit_custom_kernel_socket_does_not_fall_back_to_stale_default_socket()
     {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        let (_s, shared_task) = fx.shared((
            404,
            r#"{"error":{"code":"account_unknown","message":"unknown account vm-a","type":"kin_error"}}"#,
        ));
        let (per_slot_hits, per_slot_task) =
            fx.per_slot((200, r#"{"ok":true,"abi":1,"vm_id":"vm-a","proxy_ok":true}"#));

        // Explicit custom `kernel_socket` does NOT exist on disk. Inference (`codex_uds.rs`) routes
        // to the live shared daemon (404), never to the stale default per-slot socket.
        let missing_custom = fx.root.join("missing-custom.sock");
        assert!(!missing_custom.exists());
        let vm = json!({
            "id": "vm-a",
            "kernel_socket": missing_custom.to_string_lossy(),
            "runtime": { "type": "host" }
        });

        let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
        assert_eq!(
            fact["ok"], false,
            "missing custom kernel_socket must not report healthy via stale default socket: {fact}"
        );
        assert_eq!(fact["mode"], "shared", "{fact}");
        assert_ne!(fact["idle"], true, "{fact}");
        assert_eq!(
            per_slot_hits.load(Ordering::SeqCst),
            0,
            "stale default per-slot socket must not be probed when explicit custom socket is missing"
        );
        let check = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(check["status"], "error", "{check}");
        assert_eq!(check["code"], "codex_kernel_unhealthy", "{check}");
        let (slotexec_ok, slotexec_st, slotexec_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
        assert!(!slotexec_ok, "slotexec must not mark ready");
        assert_eq!(slotexec_st, "error");
        assert_eq!(slotexec_code, Some("codex_kernel_unhealthy"));

        per_slot_task.abort();
        shared_task.abort();
    }

    #[tokio::test]
    async fn followup_p1_round2_per_slot_mode_missing_custom_socket_falls_back_to_live_default_per_slot_kernel()
     {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let mut fx = Fixture::new();
        fx.sup.mode = CodexKernelMode::PerSlot;
        let (per_slot_hits, per_slot_task) =
            fx.per_slot((200, r#"{"ok":true,"abi":1,"vm_id":"vm-a","proxy_ok":true}"#));

        let missing_custom = fx.root.join("missing-custom.sock");
        assert!(!missing_custom.exists());
        let vm = json!({
            "id": "vm-a",
            "kernel_socket": missing_custom.to_string_lossy(),
            "runtime": { "type": "host" }
        });

        let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
        assert_eq!(
            fact["ok"], true,
            "per-slot mode should probe live default per-slot socket: {fact}"
        );
        assert_eq!(fact["mode"], "per-slot", "{fact}");
        assert_eq!(per_slot_hits.load(Ordering::SeqCst), 1);
        let check = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(check["status"], "ok", "{check}");
        let (slotexec_ok, slotexec_st, slotexec_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
        assert!(slotexec_ok, "slotexec must mark ready");
        assert_eq!(slotexec_st, "ok");
        assert_eq!(slotexec_code, None);

        per_slot_task.abort();

        // #4889: 0.5.20 / 0.5.25 per-slot kernels report `accounts: 1`; every other shared-daemon
        // trait next to it still marks the listener as shared.
        for (body, healthy) in [
            (
                r#"{"uds_packed_v1":true,"ok":true,"engine":"codex","version":"0.5.20","abi":1,"vm_id":"vm-a","accounts":1,"reachable":true,"proxy_ok":true}"#,
                true,
            ),
            (r#"{"ok":true,"abi":2,"vm_id":"vm-a","accounts":1}"#, false),
            (r#"{"ok":true,"abi":1,"vm_id":"","accounts":1}"#, false),
            (r#"{"ok":true,"abi":1,"accounts":1}"#, false),
            (r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":2}"#, false),
            (
                r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":[{}]}"#,
                false,
            ),
            (
                r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":{"total":1}}"#,
                false,
            ),
            (
                r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":1,"mode":"shared"}"#,
                false,
            ),
            (
                r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":1,"registry_state":"ready"}"#,
                false,
            ),
            (
                r#"{"ok":true,"abi":1,"vm_id":"vm-a","accounts":1,"capabilities":["multi_account"]}"#,
                false,
            ),
        ] {
            let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
            let (_h, task) = fx.per_slot((200, body));
            let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
            assert_eq!(fact["ok"], healthy, "{body}: {fact}");
            assert_eq!(
                fact["error"] == "codex_kernel_shared_mismatch",
                !healthy,
                "{body}: {fact}"
            );
            task.abort();
        }
    }

    #[tokio::test]
    async fn followup_p1_round2_shared_mode_missing_shared_and_custom_socket_falls_back_to_live_default_per_slot_kernel()
     {
        let _gate = TEST_FORK_LISTENER_GATE.write().await;
        let fx = Fixture::new();
        assert_eq!(fx.sup.mode(), CodexKernelMode::Shared);
        assert!(!fx.sup.shared_paths().sock_path.exists());
        let (per_slot_hits, per_slot_task) =
            fx.per_slot((200, r#"{"ok":true,"abi":1,"vm_id":"vm-a","proxy_ok":true}"#));

        let missing_custom = fx.root.join("missing-custom.sock");
        assert!(!missing_custom.exists());
        let vm = json!({
            "id": "vm-a",
            "kernel_socket": missing_custom.to_string_lossy(),
            "runtime": { "type": "host" }
        });

        let fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
        assert_eq!(
            fact["ok"], true,
            "shared mode without shared socket should probe live default per-slot socket: {fact}"
        );
        assert_eq!(fact["mode"], "per-slot", "{fact}");
        assert_eq!(per_slot_hits.load(Ordering::SeqCst), 1);
        let check = crate::cp_wire::diagnose::kernel_check("codex", true, &fact, false);
        assert_eq!(check["status"], "ok", "{check}");
        let (slotexec_ok, slotexec_st, slotexec_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&fact);
        assert!(slotexec_ok, "slotexec must mark ready");
        assert_eq!(slotexec_st, "ok");
        assert_eq!(slotexec_code, None);

        // Identity verification is still enforced on the fallback default per-slot socket.
        per_slot_task.abort();
        let _ = fs::remove_file(fx.sup.per_slot_paths("vm-a").sock_path);
        let (_wrong_hits, wrong_task) = fx.per_slot((
            200,
            r#"{"ok":true,"abi":1,"vm_id":"vm-other","proxy_ok":true}"#,
        ));
        let bad_fact = crate::cp_wire::diagnose::codex_kernel_health_for_vm(&fx.sup, &vm).await;
        assert_eq!(
            bad_fact["ok"], false,
            "wrong vm_id must still fail: {bad_fact}"
        );
        let (bad_ok, bad_st, bad_code) =
            crate::cp_wire::slotexec::codex_kernel_slotexec_check(&bad_fact);
        assert!(!bad_ok);
        assert_eq!(bad_st, "error");
        assert_eq!(bad_code, Some("codex_kernel_unhealthy"));

        wrong_task.abort();
    }

    #[tokio::test]
    async fn p0_standby_and_unowned_shutdown_never_unlink_live_shared_codex_socket() {
        let _exclusive_no_fork = TEST_FORK_LISTENER_GATE.write().await;
        let root = std::env::temp_dir().join(format!("p0-codex-{}", Uuid::new_v4().simple()));
        let mut standby_sup = CodexKernelSupervisor::new(root.clone());
        standby_sup.mode = CodexKernelMode::Shared;
        let paths = standby_sup.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();

        // Simulate live active color A holding a real listening UDS on the shared socket path.
        let active_listener = std::os::unix::net::UnixListener::bind(&paths.sock_path).unwrap();
        let active_key = socket_stat_key(&paths.sock_path).unwrap();

        // 1. Unpromoted Standby supervisor shuts down -> MUST NOT touch or unlink active color's socket.
        standby_sup.stop_all_codex_kernels().await;
        assert!(
            paths.sock_path.exists(),
            "Standby shutdown must NEVER unlink live color's shared socket"
        );
        assert_eq!(socket_stat_key(&paths.sock_path), Some(active_key));
        assert!(
            std::os::unix::net::UnixStream::connect(&paths.sock_path).is_ok(),
            "active color's shared listener must remain reachable"
        );

        // 2. Old-color shutdown AFTER new color already replaced the socket with a new inode:
        // old color owns `stale_key != active_key` -> MUST NOT unlink new color's socket!
        let mut old_color_sup = CodexKernelSupervisor::new(root.clone());
        old_color_sup.mode = CodexKernelMode::Shared;
        old_color_sup.shared.lock().child = Some(ManagedChild {
            pid: 999_999_999, // dead PID
            child: None,
            bin_digest: Some("old-digest".into()),
            started_at_ms: now_ms(),
            adopted: false,
            socket_key: Some((active_key.0, active_key.1.wrapping_add(1))),
        });
        old_color_sup.stop_all_codex_kernels().await;
        assert!(
            paths.sock_path.exists(),
            "old-color shutdown must NEVER unlink replacement color's socket"
        );
        assert_eq!(socket_stat_key(&paths.sock_path), Some(active_key));
        assert!(std::os::unix::net::UnixStream::connect(&paths.sock_path).is_ok());

        // 3. P1-H: ensure_shared_codex_kernel MUST NOT unlink a live listening peer socket when
        // health fails (e.g. peer color holds a different token).
        let mut new_color_sup = CodexKernelSupervisor::new(root.clone());
        new_color_sup.mode = CodexKernelMode::Shared;
        let err = new_color_sup
            .ensure_shared_codex_kernel(&json!({}))
            .await
            .unwrap_err();
        assert!(
            err.contains("active peer"),
            "expected active-peer guard error, got: {err}"
        );
        assert!(
            paths.sock_path.exists(),
            "ensure_shared_codex_kernel must not unlink live peer socket"
        );
        assert_eq!(socket_stat_key(&paths.sock_path), Some(active_key));

        drop(active_listener);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p1_8_p1_10_p1_11_flock_fail_closed_adopted_pid_safe_and_per_slot_reconcile_blocks() {
        let _exclusive_no_fork = TEST_FORK_LISTENER_GATE.write().await;
        let root = std::env::temp_dir().join(format!("r3-codex-{}", Uuid::new_v4().simple()));
        let mut sup = CodexKernelSupervisor::new(root.clone());
        sup.mode = CodexKernelMode::Shared;
        let paths = sup.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();

        // 1. P1-10: Spawn a benign local child (`sleep 30`) to simulate an unrelated local PID
        // that happens to equal a peer-reported numeric PID stored as `adopted: true, child: None`.
        // Shutdown AND stale recycle MUST NEVER signal that unrelated local PID!
        let mut unrelated_proc = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let unrelated_pid = unrelated_proc.id();
        let active_listener = std::os::unix::net::UnixListener::bind(&paths.sock_path).unwrap();
        let active_key = socket_stat_key(&paths.sock_path).unwrap();
        sup.shared.lock().child = Some(ManagedChild {
            pid: unrelated_pid,
            child: None,
            bin_digest: Some("peer-digest".into()),
            started_at_ms: now_ms(),
            adopted: true,
            socket_key: Some(active_key),
        });

        // Shutdown with adopted peer daemon: must NOT signal `unrelated_pid` and must NOT unlink socket!
        sup.stop_shared_codex_kernel().await;
        assert!(
            unrelated_proc.try_wait().unwrap().is_none(),
            "P1-10: shutdown of adopted peer daemon must NEVER signal unrelated local PID"
        );
        assert!(paths.sock_path.exists());
        assert_eq!(socket_stat_key(&paths.sock_path), Some(active_key));

        // Even explicit stale recycle (`allow_detached_stop = true`) with adopted peer daemon must
        // NEVER signal `unrelated_pid` directly!
        sup.finish_codex_recycle(
            Some(ManagedChild {
                pid: unrelated_pid,
                child: None,
                bin_digest: Some("peer-digest".into()),
                started_at_ms: now_ms(),
                adopted: true,
                socket_key: Some(active_key),
            }),
            &paths.sock_path,
            &paths.cfg_path,
            300,
            200,
            true,
        )
        .await;
        assert!(
            unrelated_proc.try_wait().unwrap().is_none(),
            "P1-10: stale recycle of adopted peer daemon must NEVER signal unrelated local PID"
        );
        let _ = unrelated_proc.kill();
        let _ = unrelated_proc.wait();

        // 2. P1-8: Flock failure in `stop_shared_codex_kernel_inner` MUST fail closed without
        // taking child or unlinking socket!
        // Create a directory at `<sock>.supervisor.lock` so opening the supervisor lock file fails immediately (`EISDIR`).
        let lock_path = paths.sock_path.with_extension("sock.supervisor.lock");
        let _ = fs::remove_file(&lock_path);
        fs::create_dir_all(&lock_path).unwrap();
        sup.shared.lock().child = Some(ManagedChild {
            pid: 999_999_999,
            child: None,
            bin_digest: None,
            started_at_ms: now_ms(),
            adopted: false,
            socket_key: Some(active_key),
        });
        let lock_err = sup.stop_shared_codex_kernel_inner(true).await.unwrap_err();
        assert!(
            lock_err.contains("shared_codex_stop_lock_failed"),
            "expected fail-closed lock error, got: {lock_err}"
        );
        assert!(
            sup.shared.lock().child.is_some(),
            "lock failure must not take managed child"
        );
        assert!(
            paths.sock_path.exists(),
            "lock failure must not unlink socket"
        );
        let _ = fs::remove_dir_all(&lock_path);

        // 3. P1-8: Unresponsive/ambiguous non-ECONNREFUSED socket error (directory blocking or
        // live listener that accepts without answering health) must fail closed and NOT unlink!
        let err = sup
            .ensure_shared_codex_kernel(&json!({}))
            .await
            .unwrap_err();
        assert!(
            err.contains("active peer") || err.contains("refusing unlink"),
            "expected fail-closed peer error, got: {err}"
        );
        assert!(paths.sock_path.exists());
        drop(active_listener);

        // 4. P1-11: Live residual per-slot daemon cannot be silently bypassed during shared
        // reconciliation — `stop_per_slot_codex_kernel` returns Err and
        // `reconcile_shared_codex_accounts` marks the slot missing (`ok: false`)!
        let ps_paths = sup.per_slot_paths("vm-res-1");
        fs::create_dir_all(&ps_paths.run_dir).unwrap();
        let ps_listener = std::os::unix::net::UnixListener::bind(&ps_paths.sock_path).unwrap();
        let stop_res = sup.stop_per_slot_codex_kernel("vm-res-1").await;
        assert!(
            stop_res.is_err(),
            "unstopped residual per-slot listener must return Err, got: {stop_res:?}"
        );
        assert!(ps_paths.sock_path.exists());

        // Now test reconcile_shared_codex_accounts with a stub healthy shared listener + blocked
        // residual per-slot daemon -> MUST report `ok: false` and include `vm-res-1` in `missing`!
        let _ = fs::remove_file(&paths.sock_path);
        let shared_stub = tokio::net::UnixListener::bind(&paths.sock_path).unwrap();
        let stub_task = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = shared_stub.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/internal/health") {
                    r#"{"ok":true,"pid":424242}"#
                } else if req.contains("/internal/v1/describe") {
                    r#"{"abi_version":2,"capabilities":["shared_host_v2"],"version":"test"}"#
                } else if req.contains("/internal/v1/accounts/reconcile") {
                    r#"{"ok":true,"removed":0}"#
                } else {
                    r#"{"accounts":[]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let outcome = sup
            .reconcile_shared_codex_accounts(
                &[json!({ "id": "vm-res-1", "platform": "openai", "codex_kernel": true })],
                &json!({}),
            )
            .await;
        assert!(
            !outcome.ok,
            "P1-11: reconcile must fail when a residual per-slot daemon could not be stopped"
        );
        assert!(
            outcome.missing.contains(&"vm-res-1".to_owned()),
            "blocked slot must appear in missing: {outcome:?}"
        );
        assert_eq!(outcome.attempted, 1);

        stub_task.abort();
        drop(ps_listener);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p1_i_codex_owner_helper_requires_json_ok_true_not_just_exit_0() {
        let root =
            std::env::temp_dir().join(format!("vm2-codex-p1i-{}-{}", std::process::id(), now_ms()));
        let vms_dir = root.join("vms");
        fs::create_dir_all(&vms_dir).unwrap();
        let helper = root.join("owner-stub.sh");

        let mut sup = CodexKernelSupervisor::new(root.clone());
        sup.owner_stub = Some(helper.clone());
        let ps_paths = sup.per_slot_paths("vm-helper-1");
        fs::create_dir_all(&ps_paths.run_dir).unwrap();
        // Even a stale socket file (without an active listener) MUST NOT be unlinked if helper
        // exits 0 with `{"ok": false}` or malformed JSON!
        let _listener = std::os::unix::net::UnixListener::bind(&ps_paths.sock_path).unwrap();

        // 1. Helper exits 0 with `{"ok": false, "reason": "unverified_kernel_owner"}` -> MUST fail
        // closed, NOT unlink socket, and return Err from `stop_per_slot_codex_kernel`!
        fs::write(
            &helper,
            "echo '{\"ok\":false,\"reason\":\"unverified_kernel_owner\"}'\n",
        )
        .unwrap();
        assert!(
            !sup.stop_detached_kernel(&ps_paths.sock_path, &ps_paths.cfg_path, 200, 100)
                .await
        );
        let err = sup.stop_per_slot_codex_kernel("vm-helper-1").await;
        assert!(
            err.is_err(),
            "exit 0 with ok:false must fail stop_per_slot_codex_kernel: {err:?}"
        );
        assert!(
            ps_paths.sock_path.exists(),
            "exit 0 with ok:false must NEVER unlink socket"
        );

        // 2. Helper exits 0 with malformed non-JSON stdout -> MUST fail closed & NOT unlink socket!
        fs::write(&helper, "echo not-json-output\n").unwrap();
        assert!(
            !sup.stop_detached_kernel(&ps_paths.sock_path, &ps_paths.cfg_path, 200, 100)
                .await
        );
        let err2 = sup.stop_per_slot_codex_kernel("vm-helper-1").await;
        assert!(
            err2.is_err(),
            "exit 0 with malformed JSON must fail stop_per_slot_codex_kernel: {err2:?}"
        );
        assert!(
            ps_paths.sock_path.exists(),
            "exit 0 with malformed JSON must NEVER unlink socket"
        );

        // 3. Helper exits 0 with `{"ok": true}` (after listener drops) -> succeeds & unlinks socket!
        drop(_listener);
        fs::write(&helper, "echo '{\"ok\":true,\"pid\":123}'\n").unwrap();
        assert!(
            sup.stop_per_slot_codex_kernel("vm-helper-1").await.is_ok(),
            "exit 0 with ok:true should succeed"
        );
        assert!(
            !ps_paths.sock_path.exists(),
            "exit 0 with ok:true should CAS-unlink socket"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p2_2_stale_binary_readoption_keeps_replacement_pending_and_reports_recycled_false() {
        let root =
            std::env::temp_dir().join(format!("vm2-codex-p22-{}-{}", std::process::id(), now_ms()));
        let vms_dir = root.join("vms");
        let fake_bin = root.join("bin/kin-codex-kernel");
        fs::create_dir_all(&vms_dir).unwrap();
        fs::create_dir_all(fake_bin.parent().unwrap()).unwrap();
        fs::write(&fake_bin, b"#!/bin/sh\necho new-binary-v2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Helper refuses detached stop so stale binary cannot be stopped!
        fs::write(
            root.join("owner-stub.sh"),
            "echo '{\"ok\":false,\"reason\":\"still_owned_by_peer\"}'\n",
        )
        .unwrap();

        let mut sup = CodexKernelSupervisor::new(root.clone());
        sup.mode = CodexKernelMode::Shared;
        sup.owner_stub = Some(root.join("owner-stub.sh"));
        sup.bin_override = Some(fake_bin.clone());
        sup.startup_reconcile_incomplete
            .store(true, Ordering::Release);

        let paths = sup.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();
        // Write a STALE binary marker digest different from `fake_bin`'s current digest.
        fs::write(&paths.bin_marker_path, "stale-old-digest-0000\n").unwrap();

        // Stub healthy old ABI2 daemon that answers health/describe/accounts OK!
        let listener = tokio::net::UnixListener::bind(&paths.sock_path).unwrap();
        let stub = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/internal/health") {
                    r#"{"ok":true,"pid":777777}"#
                } else if req.contains("/internal/v1/describe") {
                    r#"{"abi_version":2,"capabilities":["shared_host_v2"],"version":"old"}"#
                } else if req.contains("/internal/v1/accounts/reconcile") {
                    r#"{"ok":true,"removed":0}"#
                } else if req.contains("PUT /internal/v1/accounts/") {
                    r#"{"ok":true}"#
                } else {
                    r#"{"accounts":[{"account_ref":"vm-stale-1"}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let out = sup
            .recycle_stale_codex_kernels(
                true,
                0,
                &[json!({
                    "id": "vm-stale-1",
                    "platform": "openai",
                    "codex_kernel": true,
                    "status": "running"
                })],
                &json!({}),
            )
            .await;
        assert!(
            !out.recycled_shared,
            "P2-2/N7: re-adopting a stale ABI2 daemon must NEVER report recycled_shared=true: {out:?}"
        );
        assert!(
            sup.shared_binary_recycle_pending.load(Ordering::Acquire),
            "P2-2/N7: stale binary replacement must remain pending"
        );
        assert!(
            out.failed.contains(&"shared".to_owned()),
            "P2-2/N7: failed stale stop must appear in outcome.failed: {out:?}"
        );

        // P2-2 (Round 6): Adopted ABI2 daemon with NO `bin_marker_path` MUST treat its digest as
        // unknown (`None`), NEVER substituting the installed binary's digest!
        let _ = fs::remove_file(&paths.bin_marker_path);
        sup.shared.lock().child = None;
        sup.startup_reconcile_incomplete
            .store(true, Ordering::Release);
        sup.shared_binary_recycle_pending
            .store(false, Ordering::Release);
        let out_no_marker = sup
            .recycle_stale_codex_kernels(
                true,
                0,
                &[json!({
                    "id": "vm-stale-1",
                    "platform": "openai",
                    "codex_kernel": true,
                    "status": "running"
                })],
                &json!({}),
            )
            .await;
        assert!(
            !out_no_marker.recycled_shared,
            "P2-2 (Round 6): adopted daemon without marker must NOT report recycled_shared=true: {out_no_marker:?}"
        );
        assert!(
            sup.shared_binary_recycle_pending.load(Ordering::Acquire),
            "P2-2 (Round 6): adopted daemon without marker must keep replacement pending"
        );
        assert!(
            sup.shared
                .lock()
                .child
                .as_ref()
                .is_none_or(|c| c.bin_digest.is_none()),
            "P2-2 (Round 6): adopted daemon without marker must keep bin_digest=None"
        );

        stub.abort();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p2_4_verified_replacement_clears_earlier_shared_failure_in_same_pass() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root =
            std::env::temp_dir().join(format!("vm2-codex-p24-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Executable stub `kin-codex-kernel` that reads `socket_path` from `--shared <cfg_path>`,
        // serves healthy ABI2 + accounts endpoints, and exits cleanly on SIGTERM.
        let fake_bin = root.join("fake-codex-kernel-new");
        let py_script = r#"#!/usr/bin/env python3
import os, sys, socket, signal, json

args = sys.argv[1:]
cfg_path = None
for i, a in enumerate(args):
    if a == "--shared" and i + 1 < len(args):
        cfg_path = args[i + 1]
if not cfg_path:
    sys.exit(2)
with open(cfg_path, "r", encoding="utf-8") as f:
    cfg = json.load(f)
sock_path = cfg.get("socket_path")
if not sock_path:
    sys.exit(2)
try:
    os.unlink(sock_path)
except FileNotFoundError:
    pass
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(16)
running = True
def stop_handler(_sig, _frm):
    global running
    running = False
    try:
        srv.close()
    except Exception:
        pass
    sys.exit(0)
signal.signal(signal.SIGTERM, stop_handler)
signal.signal(signal.SIGINT, stop_handler)
pid = os.getpid()
while running:
    try:
        conn, _ = srv.accept()
    except Exception:
        break
    data = conn.recv(4096).decode("utf-8", "ignore")
    if "/internal/health" in data:
        body = json.dumps({"ok": True, "pid": pid})
    elif "/internal/v1/describe" in data:
        body = json.dumps({"abi_version": 2, "capabilities": ["shared_host_v2"], "version": "new"})
    elif "/internal/v1/accounts/reconcile" in data:
        body = json.dumps({"ok": True, "removed": 0})
    else:
        body = json.dumps({"accounts": [{"ref": "vm-p24-1"}]})
    resp = f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}"
    try:
        conn.sendall(resp.encode("utf-8"))
    finally:
        conn.close()
"#;
        fs::write(&fake_bin, py_script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut sup = CodexKernelSupervisor::new(root.clone());
        sup.mode = CodexKernelMode::Shared;
        sup.bin_override = Some(fake_bin.clone());
        sup.startup_reconcile_incomplete
            .store(true, Ordering::Release);

        let paths = sup.shared_paths();
        fs::create_dir_all(&paths.run_dir).unwrap();
        // Write a STALE binary marker so `shared_stale == true` after startup recovery fails!
        fs::write(&paths.bin_marker_path, "stale-old-digest-p24\n").unwrap();

        // Spawn an owned old child (`sleep 30`) so `stop_shared_codex_kernel_inner(true)` can
        // cleanly terminate it and unlink the socket, then launch `fake_bin`!
        let old_child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn dummy old child");
        let old_pid = old_child.id();

        // Old socket answers health + describe OK, but FAILS `PUT /internal/v1/accounts/` with 500
        // so the initial `shared_gone` startup recovery pushes `"shared"` to `failed`!
        let listener = tokio::net::UnixListener::bind(&paths.sock_path).unwrap();
        let sock_key = socket_stat_key(&paths.sock_path);
        sup.shared.lock().child = Some(ManagedChild {
            pid: old_pid,
            child: Some(old_child),
            bin_digest: Some("stale-old-digest-p24".to_owned()),
            started_at_ms: now_ms(),
            adopted: false,
            socket_key: sock_key,
        });
        let stub = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.contains("/internal/health") {
                    ("200 OK", format!(r#"{{"ok":true,"pid":{old_pid}}}"#))
                } else if req.contains("/internal/v1/describe") {
                    (
                        "200 OK",
                        r#"{"abi_version":2,"capabilities":["shared_host_v2"],"version":"old"}"#
                            .to_owned(),
                    )
                } else if req.contains("/internal/v1/accounts/reconcile") {
                    ("500 Internal Server Error", r#"{"ok":false}"#.to_owned())
                } else {
                    ("200 OK", r#"{"accounts":[]}"#.to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let out = sup
            .recycle_stale_codex_kernels(
                true,
                0,
                &[json!({
                    "id": "vm-p24-1",
                    "platform": "openai",
                    "codex_kernel": true,
                    "status": "running"
                })],
                &json!({}),
            )
            .await;

        let pending_after = sup.shared_binary_recycle_pending.load(Ordering::Acquire);
        let _ = sup.stop_all_codex_kernels().await;
        stub.abort();
        let _ = fs::remove_dir_all(&root);

        assert!(
            out.recycled_shared,
            "P2-4: verified replacement in same pass must succeed: {out:?}"
        );
        assert!(
            !out.failed.contains(&"shared".to_owned()),
            "P2-4: RecycleOutcome must NOT simultaneously report recycled_shared=true and failed=[\"shared\"]: {out:?}"
        );
        assert!(
            !pending_after,
            "P2-4: pending flag must be cleared after verified replacement"
        );
    }
}

#[cfg(test)]
mod cli_contract_tests;
