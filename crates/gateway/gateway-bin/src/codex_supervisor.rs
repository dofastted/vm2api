//! Rust `CodexKernelSupervisor` — 1:1 port of:
//! - `src/lib/transport/codex-kernel-selection.mjs`
//! - `src/lib/transport/codex-kernel-supervisor.mjs`
//! - `scripts/codex-kernel-owner.py` detached ownership transfer / stop helper
//! - `src/server.mjs:3757-3792` startup verified shared ABI 2 account reconciliation
//!
//! Directly reuses `gateway_upstream::codex_uds::{codex_uds_json_request, is_codex_per_slot_mode, read_codex_token_file}`
//! for every UDS HTTP/1.1 call against `kin-codex-kernel` (ABI 2 shared host daemon and ABI 1 per-slot).

use gateway_upstream::codex_uds::{
    CodexUdsJsonResponse, codex_uds_json_request, is_codex_per_slot_mode, read_codex_token_file,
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

// ============================================================================
// Constants & Selection (`codex-kernel-selection.mjs`)
// ============================================================================

pub const CODEX_KERNEL_PLATFORM: &str = "linux";
pub const CODEX_KERNEL_ARCH: &str = "x64";
pub const CODEX_KERNEL_BIN: &str = "kin-codex-kernel";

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

/// True when `value` is a 64-char lowercase hex SHA-256 digest (`isCodexDigest`).
pub fn is_codex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `<KIN_DATA_DIR || <project_root>/data>/codex-kernels` (`codexMaintenanceDir`).
pub fn codex_maintenance_dir(project_root: &Path) -> PathBuf {
    let base = std::env::var("KIN_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.join("data"));
    base.join("codex-kernels")
}

/// True on Linux x86_64 when `bundled` resolves to `<project_root>/bin/kin-codex-kernel`
/// (`codexMaintenanceSupported`).
pub fn codex_maintenance_supported(project_root: &Path, bundled: &Path) -> bool {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return false;
    }
    let expected = project_root.join("bin").join(CODEX_KERNEL_BIN);
    let norm = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    norm(bundled) == norm(&expected)
}

/// `<codexMaintenanceDir>/selection.json`.
pub fn codex_selection_path(project_root: &Path) -> PathBuf {
    codex_maintenance_dir(project_root).join("selection.json")
}

/// `<codexMaintenanceDir>/<sha256>/kin-codex-kernel` (`installedCodexPath`).
pub fn installed_codex_path(project_root: &Path, sha256: &str) -> Option<PathBuf> {
    if !is_codex_digest(sha256) {
        return None;
    }
    Some(
        codex_maintenance_dir(project_root)
            .join(sha256)
            .join(CODEX_KERNEL_BIN),
    )
}

#[derive(Clone, Debug, Default)]
pub struct CodexKernelSelectionState {
    pub bin: PathBuf,
    pub bundle: Option<String>,
    pub active: Option<String>,
    pub previous: Option<String>,
    pub controller: Option<String>,
}

/// Atomically persist `selection.json` (`writeCodexSelection`).
pub fn write_codex_selection(
    project_root: &Path,
    controller: &str,
    bundle: &str,
    active: Option<&str>,
    previous: Option<&str>,
) -> std::io::Result<()> {
    let dir = codex_maintenance_dir(project_root);
    fs::create_dir_all(&dir)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let norm_active = active
        .map(str::trim)
        .filter(|s| is_codex_digest(s))
        .map(str::to_owned);
    let norm_prev = previous
        .map(str::trim)
        .filter(|s| is_codex_digest(s))
        .map(str::to_owned);
    let doc = json!({
        "controller": controller,
        "bundle": bundle,
        "active": norm_active,
        "previous": norm_prev,
    });
    let payload = serde_json::to_vec(&doc).map_err(std::io::Error::other)?;
    let sel_path = codex_selection_path(project_root);
    atomic_write_file(&sel_path, &payload, 0o600)?;
    Ok(())
}

/// Resolve operator-selected Codex kernel state matching `selectedCodexKernel(bundled, digest)`.
pub fn selected_codex_kernel_state(
    project_root: &Path,
    bundled: &Path,
) -> CodexKernelSelectionState {
    let empty = CodexKernelSelectionState {
        bin: bundled.to_path_buf(),
        bundle: None,
        active: None,
        previous: None,
        controller: None,
    };
    if !codex_maintenance_supported(project_root, bundled) {
        return empty;
    }
    let controller = match fs::read_to_string(project_root.join("VERSION")) {
        Ok(s) => {
            let t = s.trim().to_owned();
            if t.is_empty() {
                return empty;
            }
            t
        }
        Err(_) => return empty,
    };
    let bundle = match sha256_file_hex(bundled) {
        Ok(d) if is_codex_digest(&d) => d,
        _ => return empty,
    };
    let base = CodexKernelSelectionState {
        bin: bundled.to_path_buf(),
        bundle: Some(bundle.clone()),
        active: None,
        previous: None,
        controller: Some(controller.clone()),
    };
    let raw = match fs::read_to_string(codex_selection_path(project_root)) {
        Ok(s) => s,
        Err(_) => return base,
    };
    let Ok(sel) = serde_json::from_str::<Value>(&raw) else {
        return base;
    };
    if sel.get("controller").and_then(Value::as_str) != Some(controller.as_str())
        || sel.get("bundle").and_then(Value::as_str) != Some(bundle.as_str())
    {
        return base;
    }
    let valid_id = |field: &str| -> Option<String> {
        let id = sel.get(field).and_then(Value::as_str)?.trim();
        if !is_codex_digest(id) || id == bundle {
            return None;
        }
        let cand = installed_codex_path(project_root, id)?;
        if !is_executable_file(&cand) {
            return None;
        }
        (sha256_file_hex(&cand).ok().as_deref() == Some(id)).then(|| id.to_owned())
    };
    let active = valid_id("active");
    let previous = valid_id("previous");
    let bin = active
        .as_deref()
        .and_then(|id| installed_codex_path(project_root, id))
        .unwrap_or_else(|| bundled.to_path_buf());
    CodexKernelSelectionState {
        bin,
        bundle: Some(bundle),
        active,
        previous,
        controller: Some(controller),
    }
}

/// Bundled `kin-codex-kernel` binary path inside the repo (`bundledCodexKernelPath`).
pub fn bundled_codex_kernel_path(project_root: &Path) -> PathBuf {
    let candidates = [
        project_root.join("bin").join(CODEX_KERNEL_BIN),
        project_root
            .join("scheduler")
            .join("target")
            .join("release")
            .join(CODEX_KERNEL_BIN),
        project_root
            .join("codex-kernel")
            .join("target")
            .join("release")
            .join(CODEX_KERNEL_BIN),
    ];
    for c in &candidates {
        if is_executable_file(c) {
            return c.clone();
        }
    }
    candidates[0].clone()
}

/// Effective `kin-codex-kernel` binary path respecting env override > installed selection > bundled
/// (`codexKernelBinPath`).
pub fn codex_kernel_bin_path(project_root: &Path) -> (PathBuf, &'static str) {
    if let Ok(raw) = std::env::var("KIN_CODEX_KERNEL_BIN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), "env");
        }
    }
    let bundled = bundled_codex_kernel_path(project_root);
    let sel = selected_codex_kernel_state(project_root, &bundled);
    if sel.active.is_some() {
        return (sel.bin, "installed");
    }
    (bundled, "bundled")
}

// ============================================================================
// Mode, Paths & File Utilities
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexKernelMode {
    Shared,
    PerSlot,
}

impl CodexKernelMode {
    pub fn from_env() -> Self {
        if is_codex_per_slot_mode() {
            Self::PerSlot
        } else {
            Self::Shared
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PerSlot => "per-slot",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SharedCodexKernelPaths {
    pub run_dir: PathBuf,
    pub sock_path: PathBuf,
    pub cfg_path: PathBuf,
    pub token_path: PathBuf,
    pub bin_marker_path: PathBuf,
    pub log_path: PathBuf,
}

impl SharedCodexKernelPaths {
    pub fn for_project(project_root: &Path) -> Self {
        let run_dir = project_root.join("vms").join("run");
        Self {
            sock_path: run_dir.join("codex-shared-kernel.sock"),
            cfg_path: run_dir.join("codex-shared-kernel.json"),
            token_path: run_dir.join("codex-shared-kernel.token"),
            bin_marker_path: run_dir.join("codex-shared-kernel.bin"),
            log_path: run_dir.join("codex-shared-kernel.log"),
            run_dir,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerSlotCodexKernelPaths {
    pub vm_dir: PathBuf,
    pub run_dir: PathBuf,
    pub sock_path: PathBuf,
    pub cfg_path: PathBuf,
    pub limit_path: PathBuf,
    pub bin_marker_path: PathBuf,
    pub token_path: PathBuf,
    pub cred_path: PathBuf,
    pub installation_id_path: PathBuf,
    pub log_path: PathBuf,
}

impl PerSlotCodexKernelPaths {
    pub fn for_slot(project_root: &Path, vm_id: &str) -> Self {
        let vm_dir = project_root.join("vms").join(vm_id);
        let run_dir = vm_dir.join("run");
        Self {
            sock_path: run_dir.join("codex-kernel.sock"),
            cfg_path: run_dir.join("codex-kernel.json"),
            limit_path: run_dir.join("codex-kernel.limit"),
            bin_marker_path: run_dir.join("codex-kernel.bin"),
            token_path: vm_dir.join("internal.token"),
            cred_path: vm_dir.join("codex-credentials.json"),
            installation_id_path: vm_dir.join("codex-installation-id"),
            log_path: run_dir.join("codex-kernel.log"),
            vm_dir,
            run_dir,
        }
    }
}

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

fn ensure_installation_id(path: &Path) -> String {
    if let Ok(raw) = fs::read_to_string(path) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let id = Uuid::new_v4().to_string();
    let _ = atomic_write_file(path, format!("{id}\n").as_bytes(), 0o600);
    id
}

/// Build clean environment for `kin-codex-kernel` (strips ambient proxy env vars so outbound
/// egress strictly follows per-account `proxy_url` / direct config).
pub fn codex_kernel_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy"
            )
        })
        .collect()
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
        })
    }
}

struct ManagedChild {
    pid: u32,
    child: Option<Child>,
    bin_digest: Option<String>,
    started_at_ms: u64,
    adopted: bool,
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
    project_root: PathBuf,
    mode: CodexKernelMode,
    shared: Mutex<SharedDaemonState>,
    shared_lock: tokio::sync::Mutex<()>,
    per_slot: Mutex<HashMap<String, ManagedChild>>,
    digest_cache: Mutex<HashMap<FileFingerprint, String>>,
    abi2_cap_cache: Mutex<HashMap<FileFingerprint, bool>>,
    account_generations: Mutex<HashMap<String, u64>>,
    shutting_down: AtomicBool,
    stats: SupervisorStats,
}

impl CodexKernelSupervisor {
    pub fn new(project_root: PathBuf) -> Self {
        Self {
            project_root,
            mode: CodexKernelMode::from_env(),
            shared: Mutex::new(SharedDaemonState::default()),
            shared_lock: tokio::sync::Mutex::new(()),
            per_slot: Mutex::new(HashMap::new()),
            digest_cache: Mutex::new(HashMap::new()),
            abi2_cap_cache: Mutex::new(HashMap::new()),
            account_generations: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            stats: SupervisorStats::default(),
        }
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn mode(&self) -> CodexKernelMode {
        self.mode
    }

    pub fn shared_paths(&self) -> SharedCodexKernelPaths {
        SharedCodexKernelPaths::for_project(&self.project_root)
    }

    pub fn per_slot_paths(&self, vm_id: &str) -> PerSlotCodexKernelPaths {
        PerSlotCodexKernelPaths::for_slot(&self.project_root, vm_id)
    }

    /// Cached SHA-256 digest of the effective `kin-codex-kernel` binary (`codexKernelBinDigest`).
    pub fn current_bin_digest(&self) -> Option<String> {
        let (bin_path, _) = codex_kernel_bin_path(&self.project_root);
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
        let (bin_path, _) = codex_kernel_bin_path(&self.project_root);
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
        let shared = self.shared_paths();
        if self.mode == CodexKernelMode::Shared && shared.sock_path.exists() {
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
            if resp.status > 0 {
                return resp;
            }
        }
        let ps = self.per_slot_paths(vm_id);
        let tok = read_codex_token_file(&ps.token_path);
        self.health_socket(&ps.sock_path, tok.as_deref(), HEALTH_TIMEOUT_MS)
            .await
    }

    /// Push updated credential to shared daemon (`PUT /internal/v1/accounts/:ref/credential`).
    pub async fn push_shared_credential(
        &self,
        vm_id: &str,
        payload: &Value,
    ) -> CodexUdsJsonResponse {
        let shared = self.shared_paths();
        let tok = read_codex_token_file(&shared.token_path);
        let encoded = encode_path_segment(vm_id);
        let path = format!("/internal/v1/accounts/{encoded}/credential");
        codex_uds_json_request(
            &shared.sock_path,
            Method::PUT,
            &path,
            tok.as_deref(),
            Some(payload),
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await
    }

    /// Trigger an OAuth refresh inside the shared daemon (`POST /internal/v1/accounts/:ref/ops/refresh`).
    pub async fn refresh_shared_account(&self, vm_id: &str, force: bool) -> CodexUdsJsonResponse {
        let shared = self.shared_paths();
        let tok = read_codex_token_file(&shared.token_path);
        let encoded = encode_path_segment(vm_id);
        let path = format!("/internal/v1/accounts/{encoded}/ops/refresh");
        let body = json!({ "force": force });
        codex_uds_json_request(
            &shared.sock_path,
            Method::POST,
            &path,
            tok.as_deref(),
            Some(&body),
            Duration::from_secs(30),
        )
        .await
    }

    // ------------------------------------------------------------------------
    // Single-Writer Red Line & Detached Process Stopping (`codex-kernel-owner.py`)
    // ------------------------------------------------------------------------

    /// True if a live per-slot `kin-codex-kernel` is still serving `<vm_id>/run/codex-kernel.sock`.
    /// Stale sockets whose process is dead are cleaned up via CAS `(dev, ino)` unlink.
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
        // Socket exists but refuses connections: CAS unlink stale socket.
        let _ = cas_unlink_socket(&paths.sock_path, stat_key);
        false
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

    /// Stop a detached `kin-codex-kernel` process via `scripts/codex-kernel-owner.py` when we did
    /// not spawn it directly (e.g., adopted across handover or blue-green switch).
    async fn stop_detached_kernel(
        &self,
        sock_path: &Path,
        cfg_path: &Path,
        term_ms: u64,
        kill_ms: u64,
    ) -> bool {
        let helper = self
            .project_root
            .join("scripts")
            .join("codex-kernel-owner.py");
        if !helper.is_file() {
            return false;
        }
        let sock_s = sock_path.to_string_lossy().into_owned();
        let cfg_s = cfg_path.to_string_lossy().into_owned();
        let helper_s = helper.to_string_lossy().into_owned();
        let timeout_dur =
            Duration::from_millis(term_ms.saturating_add(kill_ms).saturating_add(3000));
        let fut = tokio::task::spawn_blocking(move || {
            Command::new("python3")
                .arg(&helper_s)
                .arg(&sock_s)
                .arg(&cfg_s)
                .arg(term_ms.to_string())
                .arg(kill_ms.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
        });
        match tokio::time::timeout(timeout_dur, fut).await {
            Ok(Ok(Ok(out))) => out.status.success(),
            _ => false,
        }
    }

    /// Gracefully stop a managed child (SIGTERM -> wait -> SIGKILL) and clean up its socket.
    async fn finish_codex_recycle(
        &self,
        managed: Option<ManagedChild>,
        sock_path: &Path,
        cfg_path: &Path,
        term_ms: u64,
        kill_ms: u64,
    ) {
        if let Some(mut mc) = managed {
            let pid = mc.pid;
            if pid_alive(pid) {
                let _ = send_signal(pid, libc::SIGTERM);
                let deadline = Instant::now() + Duration::from_millis(term_ms);
                while Instant::now() < deadline {
                    if let Some(ref mut child) = mc.child {
                        if let Ok(Some(_)) = child.try_wait() {
                            break;
                        }
                    } else if !pid_alive(pid) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if pid_alive(pid) {
                    let _ = send_signal(pid, libc::SIGKILL);
                    let kill_deadline = Instant::now() + Duration::from_millis(kill_ms);
                    while Instant::now() < kill_deadline {
                        if let Some(ref mut child) = mc.child {
                            if let Ok(Some(_)) = child.try_wait() {
                                break;
                            }
                        } else if !pid_alive(pid) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                if let Some(ref mut child) = mc.child {
                    let _ = child.try_wait();
                }
            }
        } else if sock_path.exists() {
            let _ = self
                .stop_detached_kernel(sock_path, cfg_path, term_ms, kill_ms)
                .await;
        }
        if let Some(key) = socket_stat_key(sock_path) {
            let _ = cas_unlink_socket(sock_path, key);
        }
    }

    // ------------------------------------------------------------------------
    // Shared ABI 2 Host Daemon Lifecycle
    // ------------------------------------------------------------------------

    /// Ensure the shared ABI 2 `kin-codex-kernel --shared` daemon is up and healthy.
    pub async fn ensure_shared_codex_kernel(&self) -> Result<CodexKernelHandle, String> {
        if self.shutting_down.load(Ordering::Relaxed) {
            return Err("codex supervisor is shutting down".to_owned());
        }
        let _guard = self.shared_lock.lock().await;
        let paths = self.shared_paths();
        let (bin_path, _source) = codex_kernel_bin_path(&self.project_root);
        let token = ensure_random_token_file(&paths.token_path)
            .map_err(|e| format!("create shared codex token failed: {e}"))?;

        // 1. Check if an existing daemon is already alive and healthy on the shared socket.
        if paths.sock_path.exists() {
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
                    let mut st = self.shared.lock();
                    if st.child.is_none() {
                        self.stats.shared_adopts.fetch_add(1, Ordering::Relaxed);
                        st.child = pid.map(|p| ManagedChild {
                            pid: p,
                            child: None,
                            bin_digest: marker_digest.or_else(|| self.bin_digest_for(&bin_path)),
                            started_at_ms: now_ms(),
                            adopted: true,
                        });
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
            } else if let Some(stat_key) = socket_stat_key(&paths.sock_path) {
                let _ = cas_unlink_socket(&paths.sock_path, stat_key);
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
        let cfg_doc = json!({
            "mode": "shared",
            "socket_path": paths.sock_path.to_string_lossy(),
            "internal_token": token,
            "project_root": self.project_root.to_string_lossy(),
        });
        let cfg_bytes = serde_json::to_vec_pretty(&cfg_doc)
            .map_err(|e| format!("serialize shared codex config failed: {e}"))?;
        atomic_write_file(&paths.cfg_path, &cfg_bytes, 0o600)
            .map_err(|e| format!("write shared codex config failed: {e}"))?;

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
            .arg("--config")
            .arg(&paths.cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg)
            .process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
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
                let msg = format!("shared kin-codex-kernel exited prematurely: {status}");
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
            };
            self.finish_codex_recycle(
                Some(managed),
                &paths.sock_path,
                &paths.cfg_path,
                2_000,
                1_000,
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

        {
            let mut st = self.shared.lock();
            st.child = Some(ManagedChild {
                pid,
                child: Some(child),
                bin_digest: digest,
                started_at_ms: now,
                adopted: false,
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

    /// Build the shared ABI 2 account spec payload for a Codex VM (`buildSharedAccountSpec`).
    pub fn build_shared_account_spec(&self, vm: &Value, routing: &Value) -> Value {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let ps = self.per_slot_paths(&vm_id);
        let installation_id = ensure_installation_id(&ps.installation_id_path);
        let proxy_url = crate::cp_routes::vm_codex::host_proxy_url_for_vm(vm);
        let user_agent = crate::cp_routes::vm_codex::codex_user_agent_override(routing)
            .unwrap_or_else(|| crate::cp_routes::vm_codex::CODEX_DEFAULT_USER_AGENT.to_owned());

        let env_generation = vm
            .get("slot_epoch")
            .and_then(Value::as_u64)
            .map(|e| e.saturating_add(1))
            .unwrap_or(1)
            .max(1);

        let computer_dir = self.project_root.join("vms").join(&vm_id).join("computer");
        let computer_profile =
            vm2_slot::identity::unified::read_computer_profile(&computer_dir.to_string_lossy())
                .map(|o| {
                    vm2_slot::json_bridge::to_serde(
                        &vm2_slot::jscompat_local::json::JsValue::Object(o),
                    )
                });

        let account_email = vm
            .get("codex")
            .and_then(|c| c.get("email"))
            .or_else(|| vm.get("email"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut spec = Map::new();
        spec.insert("ref".into(), json!(vm_id));
        spec.insert("vm_id".into(), json!(vm_id));
        spec.insert("env_generation".into(), json!(env_generation));
        spec.insert("cred_file".into(), json!(ps.cred_path.to_string_lossy()));
        spec.insert("installation_id".into(), json!(installation_id));
        spec.insert("user_agent".into(), json!(user_agent));
        if let Some(px) = proxy_url {
            spec.insert("proxy_url".into(), json!(px));
        }
        if let Some(em) = account_email {
            spec.insert("email".into(), json!(em));
        }
        if let Some(cp) = computer_profile {
            spec.insert("computer_profile".into(), cp);
        }
        if let Some(tz) = vm
            .get("timezone")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            spec.insert("timezone".into(), json!(tz));
        }
        let spec_val = Value::Object(spec.clone());
        let config_hash = sha256_hex_bytes(
            serde_json::to_string(&spec_val)
                .unwrap_or_default()
                .as_bytes(),
        );
        spec.insert("config_hash".into(), json!(config_hash));
        Value::Object(spec)
    }

    /// Upsert one Codex slot into the shared ABI 2 host daemon (`upsertSharedCodexAccount`).
    /// Handles `503 registry_not_ready` and `409 generation_conflict` retries cleanly.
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
        self.ensure_per_slot_stopped_before_shared(&vm_id).await?;
        let handle = self.ensure_shared_codex_kernel().await?;
        let mut spec = self.build_shared_account_spec(vm, routing);
        let encoded = encode_path_segment(&vm_id);
        let path = format!("/internal/v1/accounts/{encoded}");

        for attempt in 0..3u32 {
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
                let env_gen = resp
                    .json
                    .as_ref()
                    .and_then(|v| v.get("env_generation"))
                    .and_then(Value::as_u64)
                    .or_else(|| spec.get("env_generation").and_then(Value::as_u64))
                    .unwrap_or(1)
                    .max(1);
                self.account_generations.lock().insert(vm_id, env_gen);
                return Ok(env_gen);
            }
            if resp.status == 503 && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1))).await;
                continue;
            }
            if resp.status == 409 && attempt < 2 {
                if let Some(current_gen) = resp
                    .json
                    .as_ref()
                    .and_then(|v| {
                        v.get("current_generation")
                            .or_else(|| v.get("env_generation"))
                            .or_else(|| v.get("error").and_then(|e| e.get("env_generation")))
                    })
                    .and_then(Value::as_u64)
                {
                    let next_gen = current_gen.saturating_add(1).max(1);
                    if let Some(obj) = spec.as_object_mut() {
                        obj.insert("env_generation".into(), json!(next_gen));
                    }
                    continue;
                }
            }
            return Err(resp.error.unwrap_or_else(|| {
                format!(
                    "upsert_shared_codex_account HTTP {}: {}",
                    resp.status, resp.raw
                )
            }));
        }
        Err(format!(
            "upsert_shared_codex_account exhausted retries for {vm_id}"
        ))
    }

    /// Remove an account from the shared ABI 2 daemon (`removeSharedCodexAccount`).
    pub async fn remove_shared_codex_account(&self, vm_id: &str) -> Result<(), String> {
        let paths = self.shared_paths();
        if !paths.sock_path.exists() {
            self.account_generations.lock().remove(vm_id);
            return Ok(());
        }
        let tok = read_codex_token_file(&paths.token_path);
        let encoded = encode_path_segment(vm_id);
        let path = format!("/internal/v1/accounts/{encoded}");
        let resp = codex_uds_json_request(
            &paths.sock_path,
            Method::DELETE,
            &path,
            tok.as_deref(),
            None,
            Duration::from_millis(ADMIN_TIMEOUT_MS),
        )
        .await;
        self.account_generations.lock().remove(vm_id);
        if resp.ok || resp.status == 404 {
            Ok(())
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| format!("remove_shared_codex_account HTTP {}", resp.status)))
        }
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
                warn!(vm_id = %id, error = %e, "skipping codex slot during shared reconcile due to residual per-slot kernel");
                continue;
            }
            expected_refs.push(id.to_owned());
            specs.push(self.build_shared_account_spec(vm, routing));
        }

        let handle = match self.ensure_shared_codex_kernel().await {
            Ok(h) => h,
            Err(e) => {
                self.stats
                    .reconcile_failures
                    .fetch_add(1, Ordering::Relaxed);
                let mut st = self.shared.lock();
                st.last_reconcile_at_ms = Some(now_ms());
                st.last_reconcile_ok = Some(false);
                st.last_error = Some(e.clone());
                return ReconcileOutcome {
                    ok: false,
                    attempted: expected_refs.len(),
                    registered: 0,
                    removed: 0,
                    missing: expected_refs,
                    attempts: 1,
                    error: Some(e),
                };
            }
        };

        let body = json!({ "accounts": specs });
        let resp = codex_uds_json_request(
            &handle.socket_path,
            Method::POST,
            "/internal/v1/accounts/reconcile",
            handle.token.as_deref(),
            Some(&body),
            Duration::from_millis(RECONCILE_TIMEOUT_MS),
        )
        .await;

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

        let missing = self.missing_shared_account_refs(&expected_refs).await;
        let registered = expected_refs.len().saturating_sub(missing.len());
        let ok = missing.is_empty();
        {
            let mut st = self.shared.lock();
            st.last_reconcile_at_ms = Some(now_ms());
            st.last_reconcile_ok = Some(ok);
            st.last_reconcile_registered = registered;
            if ok {
                st.last_error = None;
            }
        }
        ReconcileOutcome {
            ok,
            attempted: expected_refs.len(),
            registered,
            removed,
            missing,
            attempts: 1,
            error: None,
        }
    }

    /// Verify which expected `account_ref`s are absent from `GET /internal/v1/accounts`.
    pub async fn missing_shared_account_refs(&self, expected: &[String]) -> Vec<String> {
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
                    .map(|s| s.trim().to_owned())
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
        let paths = self.per_slot_paths(&vm_id);
        let token = ensure_random_token_file(&paths.token_path)
            .map_err(|e| format!("create per-slot token failed: {e}"))?;

        if paths.sock_path.exists() {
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

        let (bin_path, _) = codex_kernel_bin_path(&self.project_root);
        if !is_executable_file(&bin_path) {
            return Err(format!(
                "kin-codex-kernel binary not found or not executable: {}",
                bin_path.display()
            ));
        }

        fs::create_dir_all(&paths.run_dir)
            .map_err(|e| format!("create per-slot run dir failed: {e}"))?;
        let spec = self.build_shared_account_spec(vm, routing);
        let cfg_doc = json!({
            "mode": "per-slot",
            "vm_id": vm_id,
            "socket_path": paths.sock_path.to_string_lossy(),
            "internal_token": token,
            "cred_file": paths.cred_path.to_string_lossy(),
            "installation_id": spec.get("installation_id"),
            "proxy_url": spec.get("proxy_url"),
            "user_agent": spec.get("user_agent"),
            "computer_profile": spec.get("computer_profile"),
        });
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
        cmd.arg("--config")
            .arg(&paths.cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg)
            .process_group(0);

        let mut child = cmd
            .spawn()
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
            };
            self.finish_codex_recycle(
                Some(managed),
                &paths.sock_path,
                &paths.cfg_path,
                2_000,
                1_000,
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
        self.per_slot.lock().insert(
            vm_id.clone(),
            ManagedChild {
                pid,
                child: Some(child),
                bin_digest: digest,
                started_at_ms: now_ms(),
                adopted: false,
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

    pub async fn stop_per_slot_codex_kernel(&self, vm_id: &str) -> Result<(), String> {
        let managed = self.per_slot.lock().remove(vm_id);
        let paths = self.per_slot_paths(vm_id);
        self.finish_codex_recycle(
            managed,
            &paths.sock_path,
            &paths.cfg_path,
            PER_SLOT_STOP_TERM_MS,
            PER_SLOT_STOP_KILL_MS,
        )
        .await;
        self.stats.per_slot_stops.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub async fn stop_codex_kernel_and_wait(&self, vm_id: &str) -> Result<(), String> {
        let _ = self.remove_shared_codex_account(vm_id).await;
        self.stop_per_slot_codex_kernel(vm_id).await
    }

    pub async fn stop_shared_codex_kernel(&self) {
        let _guard = self.shared_lock.lock().await;
        let managed = self.shared.lock().child.take();
        let paths = self.shared_paths();
        self.finish_codex_recycle(
            managed,
            &paths.sock_path,
            &paths.cfg_path,
            SHARED_STOP_TERM_MS,
            SHARED_STOP_KILL_MS,
        )
        .await;
        self.account_generations.lock().clear();
    }

    pub async fn stop_all_codex_kernels(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        let vm_ids: Vec<String> = self.per_slot.lock().keys().cloned().collect();
        for id in vm_ids {
            let _ = self.stop_per_slot_codex_kernel(&id).await;
        }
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
        let cfg_doc = json!({
            "mode": "shared",
            "socket_path": sock_path.to_string_lossy(),
            "internal_token": token,
            "project_root": tmp_dir.to_string_lossy(),
        });
        let _ = atomic_write_file(
            &cfg_path,
            serde_json::to_string_pretty(&cfg_doc)
                .unwrap_or_default()
                .as_bytes(),
            0o600,
        );

        let mut cmd = Command::new(bin_path);
        cmd.arg("--shared")
            .arg("--config")
            .arg(&cfg_path)
            .env_clear()
            .envs(codex_kernel_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);

        let Ok(mut child) = cmd.spawn() else {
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
        };
        self.finish_codex_recycle(Some(managed), &sock_path, &cfg_path, 2_000, 1_000)
            .await;
        let _ = fs::remove_dir_all(&tmp_dir);
        result
    }

    // ------------------------------------------------------------------------
    // Stale Binary Recycling (`recycleStaleCodexKernels`, SIGHUP / Handover)
    // ------------------------------------------------------------------------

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
        let running_shared_digest = fs::read_to_string(&shared_paths.bin_marker_path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.shared
                    .lock()
                    .child
                    .as_ref()
                    .and_then(|c| c.bin_digest.clone())
            });
        // The old container may have owned the adopted daemon. A matching binary
        // marker can outlive its listener. Never signal the old namespace's PID.
        let shared_gone = is_exclusive_leader
            && self.mode == CodexKernelMode::Shared
            && !codex_vms.is_empty()
            && std::env::var("KIN_CRS_MOCK").ok().as_deref() != Some("1")
            && matches!(
                tokio::time::timeout(
                    Duration::from_millis(HEALTH_TIMEOUT_MS),
                    tokio::net::UnixStream::connect(&shared_paths.sock_path),
                ).await,
                Ok(Err(e)) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
            );
        let mut recycled_shared = false;
        let mut failed = Vec::new();
        if shared_gone {
            // Recovery cannot interrupt a live stream. Unrelated in-flight requests
            // must not suppress the only exclusive pass after a handover.
            let result = self
                .reconcile_shared_codex_accounts_verified(codex_vms, routing, 3)
                .await;
            if result.ok {
                recycled_shared = true;
                self.stats.recycle_performed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.push("shared".to_owned());
                warn!(
                    missing = result.missing.len(),
                    "shared Codex handover recovery failed"
                );
            }
        }
        let shared_stale = !shared_gone
            && shared_paths.sock_path.exists()
            && running_shared_digest.as_deref() != Some(target_digest.as_str());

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

        if !is_exclusive_leader || active_inflight > 0 {
            let mut deferred =
                Vec::with_capacity(usize::from(shared_stale) + stale_per_slots.len());
            if shared_stale {
                deferred.push("shared".to_owned());
            }
            deferred.extend(stale_per_slots);
            let reason = if !is_exclusive_leader {
                "not_exclusive_leader"
            } else {
                "inflight_busy"
            };
            return RecycleOutcome {
                checked: shared_gone,
                recycled_shared,
                recycled_per_slot: Vec::new(),
                deferred,
                failed,
                skipped_reason: Some(reason.to_owned()),
                current_digest,
            };
        }

        if shared_stale {
            info!(
                from = ?running_shared_digest,
                to = %target_digest,
                "recycling stale shared kin-codex-kernel"
            );
            self.stop_shared_codex_kernel().await;
            self.stats.shared_restarts.fetch_add(1, Ordering::Relaxed);
            self.stats.recycle_performed.fetch_add(1, Ordering::Relaxed);
            recycled_shared = true;
            if !codex_vms.is_empty() && self.mode == CodexKernelMode::Shared {
                let _ = self
                    .reconcile_shared_codex_accounts_verified(codex_vms, routing, 3)
                    .await;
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

        RecycleOutcome {
            checked: true,
            recycled_shared,
            recycled_per_slot,
            deferred: Vec::new(),
            failed,
            skipped_reason: None,
            current_digest,
        }
    }

    // ------------------------------------------------------------------------
    // Metrics Snapshots (for `dbmetrics.rs` / `GET /api/panel/database/metrics`)
    // ------------------------------------------------------------------------

    /// Snapshot matching `codex_kernel_supervisor` in `src/lib/db/database-metrics.mjs`.
    pub fn supervisor_stats(&self) -> Value {
        let (bin_path, bin_source) = codex_kernel_bin_path(&self.project_root);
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
    if supervisor.mode() != CodexKernelMode::Shared || codex_vms.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let out = supervisor
            .reconcile_shared_codex_accounts_verified(&codex_vms, &routing, 3)
            .await;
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

#[cfg(test)]
mod handover_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[tokio::test]
    async fn handover_recovers_a_dead_same_digest_socket_only_when_exclusive() {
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
}
