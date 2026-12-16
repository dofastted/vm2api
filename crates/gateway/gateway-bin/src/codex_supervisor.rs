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
const DEFAULT_SHARED_MAX_ACCOUNTS: usize = 1024;
const DEFAULT_BREAKER_COOLDOWN_MS: u64 = 30_000;
const DEFAULT_ACCOUNT_CONCURRENCY: u32 = 8;
const DEFAULT_MAX_REQUEST_BYTES: u64 = 32 * 1024 * 1024;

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
            token_path: run_dir.join("internal.token"),
            cred_path: vm_dir.join("codex-credentials.json"),
            installation_id_path: run_dir.join("codex-installation-id"),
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

fn looks_like_uuid(value: &str) -> bool {
    let mut groups = value.split('-');
    let lens = [8usize, 4, 4, 4, 12];
    for expected in lens {
        let Some(group) = groups.next() else {
            return false;
        };
        if group.len() != expected || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    groups.next().is_none()
}

fn resolve_device_id(vm: &Value, path: &Path, preferred_id: Option<&str>) -> String {
    if let Some(pref) = preferred_id.map(str::trim).filter(|s| looks_like_uuid(s)) {
        return pref.to_owned();
    }
    if let Ok(raw) = fs::read_to_string(path) {
        let trimmed = raw.trim();
        if looks_like_uuid(trimmed) {
            return trimmed.to_owned();
        }
    }
    let vm_candidate = vm
        .get("codex")
        .and_then(|c| c.get("installation_id"))
        .or_else(|| vm.get("device_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| looks_like_uuid(s))
        .map(str::to_owned);
    let id = vm_candidate.unwrap_or_else(|| Uuid::new_v4().to_string());
    let _ = atomic_write_file(path, format!("{id}\n").as_bytes(), 0o600);
    id
}

#[derive(Clone, Debug)]
struct CodexResolvedIdentity {
    device_id: String,
    client_environment: Option<Value>,
    telemetry_runtime: Option<Value>,
}

/// Resolve Codex slot identity (`device_id`, `client_environment`, `telemetry_runtime`)
/// from `<project_root>/data/computers/<vm_id>/computer-profile.json` via `vm2-slot` SSOT
/// (`codex-kernel-supervisor.mjs:resolveCodexIdentity`).
fn resolve_codex_identity(
    project_root: &Path,
    vm: &Value,
    installation_id_path: &Path,
) -> CodexResolvedIdentity {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if !vm_id.is_empty() {
        let comp_dir = project_root.join("data").join("computers").join(vm_id);
        let comp_dir_s = comp_dir.to_string_lossy().to_string();
        if let Some(profile) = vm2_slot::identity::unified::read_computer_profile(&comp_dir_s) {
            let existing_id = fs::read_to_string(installation_id_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let profile_js = vm2_slot::jscompat_local::json::JsValue::Object(profile.clone());
            let fallback_js = existing_id.as_deref().map(|eid| {
                let mut o = vm2_slot::jscompat_local::json::JsObject::new();
                o.set("installationId", eid);
                vm2_slot::jscompat_local::json::JsValue::Object(o)
            });
            let derived = vm2_slot::identity::native::derive_codex_identity_from_computer_profile(
                Some(&profile_js),
                fallback_js.as_ref(),
            );
            let derived_serde = vm2_slot::json_bridge::to_serde(
                &vm2_slot::jscompat_local::json::JsValue::Object(derived),
            );
            let preferred_id = derived_serde
                .get("deviceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| looks_like_uuid(s));
            let device_id = resolve_device_id(vm, installation_id_path, preferred_id);
            let profile_serde = vm2_slot::json_bridge::to_serde(&profile_js);
            let mut client_env = derived_serde.get("clientEnvironment").cloned();
            if let Some(explicit) = profile_serde
                .get("codex")
                .and_then(|c| c.get("client_environment"))
                .and_then(Value::as_object)
            {
                let mut merged = client_env
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                if let Some(os_rel) = explicit.get("os_release").and_then(Value::as_object) {
                    let mut cur_os = merged
                        .get("os_release")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    for k in ["id", "version_id"] {
                        if let Some(v) = os_rel
                            .get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            cur_os.insert(k.into(), json!(v));
                        }
                    }
                    merged.insert("os_release".into(), Value::Object(cur_os));
                }
                for k in ["machine", "term", "term_program", "term_program_version"] {
                    if let Some(v) = explicit
                        .get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        merged.insert(k.into(), json!(v));
                    }
                }
                client_env = Some(Value::Object(merged));
            }
            let telemetry_runtime = derived_serde
                .get("telemetryRuntime")
                .filter(|v| v.is_object())
                .cloned()
                .or_else(|| telemetry_runtime_for_vm(vm));
            return CodexResolvedIdentity {
                device_id,
                client_environment: client_env.filter(|v| v.is_object()),
                telemetry_runtime,
            };
        }
    }
    CodexResolvedIdentity {
        device_id: resolve_device_id(vm, installation_id_path, None),
        client_environment: None,
        telemetry_runtime: telemetry_runtime_for_vm(vm),
    }
}

fn max_request_bytes_for_routing(routing: &Value) -> u64 {
    let bytes =
        vm2_core::config::max_request_bytes(Some(routing), DEFAULT_MAX_REQUEST_BYTES as f64);
    if bytes.is_finite() && bytes > 0.0 {
        bytes as u64
    } else {
        DEFAULT_MAX_REQUEST_BYTES
    }
}

fn codex_upstream_transport(routing: &Value) -> &'static str {
    let root = routing
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing);
    let ws_off = root
        .get("websocket")
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let codex_ws_off = root
        .get("codex")
        .and_then(|c| c.get("websocket"))
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let explicit_http = root
        .get("codex")
        .and_then(|c| c.get("upstream_transport"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("http"));
    if ws_off || codex_ws_off || explicit_http {
        "http"
    } else {
        "prefer_websocket"
    }
}

fn telemetry_runtime_for_vm(vm: &Value) -> Option<Value> {
    let rt = vm.get("runtime")?.as_object()?;
    let collected = rt.get("identity_collected_at")?;
    if collected.is_null() || collected == &Value::Bool(false) || collected.as_str() == Some("") {
        return None;
    }
    let os = rt
        .get("guest_platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let version = rt
        .get("guest_os_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let arch = rt
        .get("guest_arch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(json!({
        "runtime_os": os,
        "runtime_os_version": version,
        "runtime_arch": arch,
    }))
}

/// The error code of a `kin-codex-kernel` answer: `{"error":{"code":...}}` (0.5.9 `ErrorBody`),
/// falling back to a top-level `code`.
pub fn kernel_error_code(resp: &CodexUdsJsonResponse) -> Option<String> {
    let json = resp.json.as_ref()?;
    json.get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| json.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn kernel_error_message(resp: &CodexUdsJsonResponse) -> String {
    resp.json
        .as_ref()
        .and_then(|j| {
            j.get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| j.get("error").filter(|e| e.is_string()))
                .or_else(|| j.get("message"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| resp.error.clone())
        .unwrap_or_else(|| format!("codex kernel HTTP {}", resp.status))
}

/// A failed `kin-codex-kernel` account command (credential import / forced refresh).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexKernelOpError {
    /// Kernel HTTP status; `0` = transport failure (result unknown).
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl CodexKernelOpError {
    fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    fn from_resp(resp: &CodexUdsJsonResponse, fallback: &str) -> Self {
        Self {
            status: resp.status,
            code: kernel_error_code(resp).unwrap_or_else(|| {
                if resp.status == 0 {
                    "codex_kernel_unreachable".to_owned()
                } else {
                    fallback.to_owned()
                }
            }),
            message: kernel_error_message(resp),
        }
    }
}

impl std::fmt::Display for CodexKernelOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {}): {}", self.code, self.status, self.message)
    }
}

/// `CredentialAck` of `PUT /internal/v1/accounts/{ref}/credential`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialPushAck {
    pub env_generation: u64,
    pub credential_generation: u64,
}

/// `RefreshAck` of `POST /internal/v1/accounts/{ref}/ops/refresh` (no token is returned).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshPushAck {
    pub env_generation: u64,
    pub credential_generation: u64,
    /// Unix milliseconds of the new access token, when the kernel could read it.
    pub expires_at: Option<u64>,
}

/// `credential.expires_at` for `CredentialPut`: the kernel only takes integer Unix milliseconds
/// (`crates/credentials/src/stored.rs` `import`); seconds are scaled, ISO strings parsed, anything
/// else dropped (the kernel then derives it from the JWT `exp`).
pub fn normalize_credential_expires_at_ms(raw: Option<&Value>) -> Option<u64> {
    let scale = |n: f64| -> Option<u64> {
        (n.is_finite() && n > 0.0).then_some(if n > 1e11 {
            n as u64
        } else {
            (n * 1000.0) as u64
        })
    };
    match raw? {
        Value::Number(n) => scale(n.as_f64()?),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(n) = t.parse::<f64>() {
                return scale(n);
            }
            vm2_core::jscompat_local::time::date_parse(t)
                .filter(|ms| ms.is_finite() && *ms > 0.0)
                .map(|ms| ms as u64)
        }
        _ => None,
    }
}

/// Build the `CredentialPut.credential` map (the kernel's `accounts[0]`) from a flat account row:
/// token / identity fields only, `expires_at` as integer milliseconds.
pub fn credential_put_payload(account: &Map<String, Value>) -> Map<String, Value> {
    const KEYS: [&str; 9] = [
        "access_token",
        "refresh_token",
        "id_token",
        "chatgpt_account_id",
        "email",
        "account_id",
        "chatgpt_plan_type",
        "chatgpt_subscription_active_until",
        "id",
    ];
    let mut out = Map::new();
    for k in KEYS {
        if let Some(v) = account.get(k).filter(|v| match v {
            Value::String(s) => !s.trim().is_empty(),
            Value::Null => false,
            _ => true,
        }) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    if let Some(ms) = normalize_credential_expires_at_ms(account.get("expires_at")) {
        out.insert("expires_at".to_owned(), json!(ms));
    }
    out
}

/// Slot statuses that do not keep a registration in the shared daemon (`HARD_DOWN_CODEX`,
/// `src/server.mjs` startup reconcile).
const HARD_DOWN_CODEX: [&str; 4] = ["stopped", "dead", "error", "disabled"];

/// Local (non-node) Codex slot records under `<project_root>/vms`, optionally without the
/// hard-down ones (startup / registry-empty reconcile, `server.mjs:3761`).
pub fn local_codex_vm_records(project_root: &Path, include_down: bool) -> Vec<Value> {
    let dir = project_root.join("vms");
    vm2_slot::vm_file::scan_vm_records(&dir.to_string_lossy())
        .0
        .into_iter()
        .filter_map(|(_, vm)| {
            let js = vm2_slot::jscompat_local::json::JsValue::Object(vm);
            if !vm2_slot::kind::is_codex_vm(&js) {
                return None;
            }
            let val = vm2_slot::json_bridge::to_serde(&js);
            let remote = val
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let status = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let down = HARD_DOWN_CODEX.contains(&status.as_str());
            (!remote && (include_down || !down)).then_some(val)
        })
        .collect()
}

/// Deployment proxy behind a host-local egress slot (`localEgressProxyUrl`): the kernel runs
/// with ambient proxy variables stripped (`codex_kernel_env`), so the slot's exit must be passed
/// explicitly as its `proxy_url`.
fn local_egress_proxy_url_from(lookup: impl Fn(&str) -> Option<String>) -> String {
    for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Some(v) = lookup(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            return match v.get(..9) {
                Some(head) if head.eq_ignore_ascii_case("socks5://") => {
                    format!("socks5h://{}", &v[9..])
                }
                _ => v,
            };
        }
    }
    String::new()
}

/// `resolveSlotProxy` for a local Codex slot: `(proxy_url, proxy_required)`.
///
/// A host-local egress binding exits through the deployment proxy and requires it when one is
/// configured; a bound proxy is the slot's exit and is always required (fail closed instead of
/// going direct). No binding at all registers a direct account — callers unbinding a running
/// slot remove its account instead (`rebind_exit`).
pub fn resolve_slot_proxy(vm: &Value) -> (String, bool) {
    let local_exit = crate::cp_routes::vm_codex::is_local_egress_proxy(vm.get("proxy"));
    if local_exit && vm2_hostports::host::node_id(vm).is_none() {
        let url = local_egress_proxy_url_from(|k| std::env::var(k).ok());
        let required = !url.is_empty();
        return (url, required);
    }
    let url = crate::cp_routes::vm_codex::host_proxy_url_for_vm(vm).unwrap_or_default();
    let required = !url.is_empty();
    (url, required)
}

pub fn default_codex_ws_limits_json(routing: Option<&Value>) -> Value {
    let mut map = Map::new();
    map.insert("global_connecting".into(), json!(0u64));
    map.insert("proxy_connecting".into(), json!(0u64));
    map.insert("proxy_retries_per_second".into(), json!(8u64));
    map.insert("proxy_connections".into(), json!(0u64));
    map.insert("fallback_after_ms".into(), json!(800u64));
    map.insert("read_idle_ms".into(), json!(300_000u64));
    map.insert("max_age_ms".into(), json!(3_300_000u64));
    map.insert("idle_ttl_ms".into(), json!(240_000u64));
    map.insert("idle_limit".into(), json!(0u64));
    if let Some(overrides) = routing
        .and_then(|r| r.get("codex"))
        .and_then(|c| c.get("ws_limits"))
        .and_then(Value::as_object)
    {
        for key in [
            "global_connecting",
            "proxy_connecting",
            "proxy_retries_per_second",
            "proxy_connections",
            "fallback_after_ms",
            "read_idle_ms",
            "max_age_ms",
            "idle_ttl_ms",
            "idle_limit",
        ] {
            if let Some(v) = overrides.get(key).and_then(Value::as_u64) {
                map.insert(key.into(), json!(v));
            }
        }
    }
    Value::Object(map)
}

pub fn default_codex_ingress_limits_json(routing: Option<&Value>) -> Value {
    let mut map = Map::new();
    map.insert("requests".into(), json!(128u64));
    map.insert("body_mib".into(), json!(256u64));
    map.insert("images".into(), json!(4u64));
    if let Some(overrides) = routing
        .and_then(|r| r.get("codex"))
        .and_then(|c| c.get("ingress_limits"))
        .and_then(Value::as_object)
    {
        for key in ["requests", "body_mib", "images"] {
            if let Some(v) = overrides.get(key).and_then(Value::as_u64) {
                map.insert(key.into(), json!(v));
            }
        }
    }
    Value::Object(map)
}

/// `SharedConfig`. `oauth_token_url` is the contract-test token endpoint (Node `oauthTokenUrl`);
/// the kernel honours it only with `test_endpoints` on, which also forces it here.
fn build_shared_kernel_config_doc(
    sock_path: &Path,
    token: &str,
    oauth_token_url: Option<&str>,
) -> Value {
    build_shared_kernel_config_doc_with_routing(sock_path, token, oauth_token_url, None)
}

pub fn build_shared_kernel_config_doc_with_routing(
    sock_path: &Path,
    token: &str,
    oauth_token_url: Option<&str>,
    routing: Option<&Value>,
) -> Value {
    let test_endpoints = oauth_token_url.is_some()
        || std::env::var("KIN_CODEX_TEST_ENDPOINTS").ok().as_deref() == Some("1");
    let mut doc = json!({
        "socket_path": sock_path.to_string_lossy(),
        "internal_token": token,
        "max_accounts": DEFAULT_SHARED_MAX_ACCOUNTS,
        "breaker_cooldown_ms": DEFAULT_BREAKER_COOLDOWN_MS,
        "ws_limits": default_codex_ws_limits_json(routing),
        "ingress_limits": default_codex_ingress_limits_json(routing),
        "test_endpoints": test_endpoints,
    });
    if let Some(url) = oauth_token_url {
        doc["oauth_token_url"] = json!(url);
    }
    doc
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
    /// Lowest `env_generation` a future `PUT` for a ref may use: a `DELETE` leaves a tombstone at
    /// its generation and 0.5.9 refuses any `PUT` at or below it (`stale_generation`), while
    /// `GET /internal/v1/accounts` no longer lists idle tombstones.
    generation_floors: Mutex<HashMap<String, u64>>,
    shutting_down: AtomicBool,
    stats: SupervisorStats,
    #[cfg(test)]
    bin_override: Option<PathBuf>,
    #[cfg(test)]
    oauth_token_url: Option<String>,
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
            generation_floors: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            stats: SupervisorStats::default(),
            #[cfg(test)]
            bin_override: None,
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

    pub fn shared_paths(&self) -> SharedCodexKernelPaths {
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
            .map_err(|e| CodexKernelOpError::new(502, "codex_account_upsert_failed", e))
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
        let handle = self
            .ensure_shared_codex_kernel()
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
                    .map_err(|e| CodexKernelOpError::new(502, "codex_account_upsert_failed", e))?;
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
        let handle = self
            .ensure_shared_codex_kernel()
            .await
            .map_err(|e| CodexKernelOpError::new(503, "codex_kernel_unavailable", e))?;
        let mut env_generation = self.registered_generation(vm, routing).await?;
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
            if attempt == 0 && resp.status == 409 && err.code == "account_generation_mismatch" {
                if let Some(g) = self.live_shared_generation(&vm_id).await {
                    env_generation = g;
                    continue;
                }
            }
            if attempt == 0 && resp.status == 404 && err.code == "account_unknown" {
                env_generation = self
                    .upsert_shared_codex_account(vm, routing)
                    .await
                    .map_err(|e| CodexKernelOpError::new(502, "codex_account_upsert_failed", e))?;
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
        let (bin_path, _source) = self.resolve_bin_path();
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
        let cfg_doc =
            build_shared_kernel_config_doc(&paths.sock_path, &token, self.test_oauth_token_url());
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

    /// Build the shared ABI 2 `AccountEnv` payload for a Codex VM (`buildSharedAccountEnv`).
    pub fn build_shared_account_spec(&self, vm: &Value, routing: &Value) -> Value {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let ps = self.per_slot_paths(&vm_id);
        let identity = resolve_codex_identity(&self.project_root, vm, &ps.installation_id_path);
        let device_id = identity.device_id;
        let (proxy_url, proxy_required) = resolve_slot_proxy(vm);
        let enabled = vm.get("enabled").and_then(Value::as_bool) != Some(false);
        let max_request_bytes = max_request_bytes_for_routing(routing);
        let max_concurrency = vm
            .get("max_concurrency")
            .or_else(|| vm.get("codex").and_then(|c| c.get("max_concurrency")))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_ACCOUNT_CONCURRENCY);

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
        spec.insert("max_request_bytes".into(), json!(max_request_bytes));
        spec.insert("max_concurrency".into(), json!(max_concurrency));
        Value::Object(spec)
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
        if let Some(arr) = json.get("accounts").and_then(Value::as_array) {
            for item in arr {
                if let (Some(r), Some(g)) = (
                    item.get("ref").and_then(Value::as_str).map(str::trim),
                    item.get("env_generation").and_then(Value::as_u64),
                ) {
                    if !r.is_empty() && g >= 1 {
                        gens.insert(r.to_owned(), g);
                    }
                }
            }
        }
        Some((revision, state, gens))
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
        self.ensure_per_slot_stopped_before_shared(&vm_id).await?;
        let handle = self.ensure_shared_codex_kernel().await?;
        let mut spec = self.build_shared_account_spec(vm, routing);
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
                self.account_generations
                    .lock()
                    .insert(vm_id.clone(), env_gen);
                self.generation_floors.lock().remove(&vm_id);
                return Ok(env_gen);
            }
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
                                    if cur < kgen {
                                        obj.insert("env_generation".into(), json!(kgen));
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
        let body = build_reconcile_body(&specs, rev.as_deref(), &state, &kgens);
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
                let body2 = build_reconcile_body(&specs, rev2.as_deref(), &state2, &kgens2);
                resp = codex_uds_json_request(
                    &handle.socket_path,
                    Method::POST,
                    "/internal/v1/accounts/reconcile",
                    handle.token.as_deref(),
                    Some(&body2),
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
        let (proxy_url, proxy_required) = resolve_slot_proxy(vm);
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
        let removed = self.remove_shared_codex_account(vm_id).await;
        let stopped = self.stop_per_slot_codex_kernel(vm_id).await;
        removed.and(stopped)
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
        let cfg_doc = build_shared_kernel_config_doc(&sock_path, &token, None);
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
/// Serializes `UnixListener::drop()` + `connect()` probes in `handover_tests` (write lock)
/// against subprocess `fork()`/`execve()` in `cli_contract_tests` (read lock) so a sibling
/// child between `fork()` and `execve()` never transiently keeps the dropped listener FD open.
static TEST_FORK_LISTENER_GATE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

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
}

#[cfg(test)]
mod cli_contract_tests {
    use super::*;

    /// Strict mock of `kin-codex-kernel 0.5.9`:
    /// - Enforces exact CLI syntax: `<config.json>` | `--shared <shared.json>` | `--version`.
    ///   Any `--config` flag, unknown flag, or wrong arity prints `usage:` to stderr and exits `2`.
    /// - Enforces `SharedConfig`, `SingleAccountConfig`, `AccountEnv`, and `AccountDelete` schemas.
    /// - Records every invocation's argv JSON line to `argv_log`.
    fn write_strict_mock_kernel(bin_path: &Path, argv_log: &Path) {
        if let Some(parent) = bin_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let log_str = argv_log
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\'', "\\'");
        let script = format!(
            r#"#!/usr/bin/env python3
import http.server
import json
import os
import signal
import socket
import socketserver
import sys
import threading

ARGV_LOG = '{log_str}'
args = sys.argv[1:]
with open(ARGV_LOG, 'a', encoding='utf-8') as f:
    f.write(json.dumps(args) + '\n')

def usage_exit():
    sys.stderr.write('usage: kin-codex-kernel <config.json> | --shared <shared.json> | --version\n')
    sys.stderr.flush()
    sys.exit(2)

if args == ['--version']:
    sys.stdout.write('kin-codex-kernel 0.5.9 (mock)\n')
    sys.exit(0)
elif len(args) == 2 and args[0] == '--shared' and not args[1].startswith('-'):
    mode = 'shared'
    cfg_path = args[1]
elif len(args) == 1 and not args[0].startswith('-'):
    mode = 'per-slot'
    cfg_path = args[0]
else:
    usage_exit()

with open(cfg_path, 'r', encoding='utf-8') as f:
    cfg = json.load(f)

def fail_cfg(msg):
    sys.stderr.write(f'config error: {{msg}}\n')
    sys.stderr.flush()
    sys.exit(1)

if mode == 'shared':
    sock_path = cfg.get('socket_path')
    token = cfg.get('internal_token')
    max_accounts = cfg.get('max_accounts', 1024)
    if not isinstance(sock_path, str) or not sock_path.strip():
        fail_cfg('missing socket_path')
    if not isinstance(token, str) or not token.strip():
        fail_cfg('missing internal_token')
    if not isinstance(max_accounts, int) or max_accounts <= 0:
        fail_cfg('invalid max_accounts')
else:
    for req in ('vm_id', 'device_id', 'socket_path', 'credential_path', 'internal_token'):
        val = cfg.get(req)
        if not isinstance(val, str) or not val.strip():
            fail_cfg(f'missing or empty {{req}}')
    if 'proxy_url' in cfg and not isinstance(cfg['proxy_url'], str):
        fail_cfg('proxy_url must be string, not null')
    if 'proxy_required' in cfg and not isinstance(cfg['proxy_required'], bool):
        fail_cfg('proxy_required must be bool')
    if cfg.get('proxy_required') and not cfg.get('proxy_url', '').strip():
        fail_cfg('proxy required')
    sock_path = cfg['socket_path']
    token = cfg['internal_token']

if os.path.exists(sock_path):
    os.unlink(sock_path)

state_lock = threading.Lock()
registry_state = 'empty'
registry_rev = 1
accounts = {{}}
tombstones = {{}}
ENV_KEYS = ('ref', 'env_generation', 'enabled', 'credential_path', 'device_id', 'telemetry_runtime',
            'proxy_url', 'proxy_required', 'proxy_max_ws_connections', 'max_request_bytes', 'max_concurrency')

def same_content(a, b):
    return all(a.get(k) == b.get(k) for k in ENV_KEYS)

def validate_account_env(item):
    if not isinstance(item, dict):
        return 'account entry must be object'
    for req in ('ref', 'credential_path', 'device_id'):
        val = item.get(req)
        if not isinstance(val, str) or not val.strip():
            return f'missing field `{{req}}`'
    gen = item.get('env_generation')
    if not isinstance(gen, int) or gen < 1:
        return 'env_generation must be at least 1'
    exp = item.get('expected_env_generation', 0)
    if not isinstance(exp, int) or exp < 0:
        return 'invalid expected_env_generation'
    mc = item.get('max_concurrency')
    if not isinstance(mc, int) or mc < 1:
        return 'missing or invalid max_concurrency'
    if 'proxy_url' in item and not isinstance(item['proxy_url'], str):
        return 'proxy_url must be string'
    if 'proxy_required' in item and not isinstance(item['proxy_required'], bool):
        return 'proxy_required must be bool'
    if item.get('proxy_required') and not item.get('proxy_url', '').strip():
        return 'proxy required'
    return None

def read_cred(path):
    try:
        with open(path, 'r', encoding='utf-8') as f:
            return json.load(f)
    except (OSError, ValueError):
        return None

def write_cred(path, doc):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        json.dump(doc, f)
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)

class UnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    allow_reuse_address = True

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, format, *args):
        return

    def send_json(self, code, payload, sent=None):
        raw = json.dumps(payload).encode('utf-8')
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        if sent is not None:
            self.send_header('x-kin-upstream-sent', sent)
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(raw)

    def send_err(self, status, code, message='', sent='0'):
        # 0.5.9 error envelope: `{{"error":{{"code","message","type"}}}}` + `x-kin-upstream-sent`.
        self.send_json(status, {{'error': {{'code': code, 'message': message or code, 'type': 'kin_error'}}}}, sent)

    def check_auth(self):
        kin_tok = self.headers.get('X-Kin-Internal-Token', '')
        int_tok = self.headers.get('X-Internal-Token', '')
        if kin_tok != token and int_tok != token:
            self.send_err(401, 'unauthorized')
            return False
        return True

    def read_json_body(self):
        length = int(self.headers.get('Content-Length', '0') or '0')
        if length <= 0:
            return None
        try:
            return json.loads(self.rfile.read(length).decode('utf-8'))
        except ValueError:
            return None

    def account_route(self, path):
        rest = path[len('/internal/v1/accounts/'):]
        parts = rest.split('/')
        return parts[0], '/'.join(parts[1:])

    def managed(self, ref):
        # `registry.managed`: not ready -> 503, unknown/tombstone -> 404.
        if registry_state != 'ready':
            self.send_err(503, 'registry_not_ready')
            return None
        acct = accounts.get(ref)
        if acct is None:
            self.send_err(404, 'account_unknown', f'unknown account {{ref}}')
            return None
        return acct

    def do_GET(self):
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path == '/internal/health':
            if mode == 'shared':
                with state_lock:
                    rs = registry_state
                    cnt = len(accounts)
                self.send_json(200, {{
                    'ok': True,
                    'abi': 2,
                    'pid': os.getpid(),
                    'version': '0.5.9',
                    'registry_state': rs,
                    'accounts': {{'total': cnt, 'ready': cnt, 'failing': 0}},
                }})
            else:
                self.send_json(200, {{
                    'ok': True,
                    'abi': 1,
                    'pid': os.getpid(),
                    'vm_id': cfg['vm_id'],
                    'device_id': cfg['device_id'],
                    'version': '0.5.9',
                }})
            return
        if path == '/internal/v1/describe':
            if mode == 'shared':
                self.send_json(200, {{
                    'abi': 2,
                    'kernel': 'kin-codex-kernel',
                    'kernel_version': '0.5.9',
                    'capabilities': ['multi_account', 'uds_packed_v1', 'account_ops'],
                }})
            else:
                self.send_json(200, {{
                    'abi': 1,
                    'kernel': 'kin-codex-kernel',
                    'kernel_version': '0.5.9',
                    'capabilities': ['responses', 'uds_packed_v1'],
                }})
            return
        if path == '/internal/v1/accounts' and mode == 'shared':
            with state_lock:
                # Idle tombstones are not listed (`versioned_list` + `draining(gate)?`).
                rows = [
                    {{'ref': k, 'env_generation': v['env_generation'], 'state': 'ready'}}
                    for k, v in accounts.items()
                ]
                self.send_json(200, {{
                    'registry_revision': f'{{registry_rev:016x}}',
                    'registry_state': registry_state,
                    'accounts': rows,
                }})
            return
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            if sub == 'health':
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    doc = read_cred(acct['credential_path'])
                    gen = None if doc is None else doc.get('kin_credential_generation', 0)
                    self.send_json(200, {{
                        'ok': True,
                        'ref': ref,
                        'env_generation': acct['env_generation'],
                        'credential_generation': gen,
                        'state': 'ready',
                    }})
                return
        self.send_err(404, 'not_found')

    def do_POST(self):
        global registry_state, registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path == '/internal/v1/accounts/reconcile' and mode == 'shared':
            body = self.read_json_body()
            if not isinstance(body, dict) or not isinstance(body.get('accounts'), list):
                self.send_err(400, 'invalid_request', 'accounts required')
                return
            for item in body['accounts']:
                err = validate_account_env(item)
                if err:
                    self.send_err(400, 'invalid_request', err)
                    return
            with state_lock:
                exp = body.get('expected_registry_revision')
                cur_rev = f'{{registry_rev:016x}}'
                if exp is not None and exp != cur_rev:
                    self.send_err(409, 'generation_conflict')
                    return
                listed = {{item['ref'] for item in body['accounts']}}
                for k, v in list(accounts.items()):
                    if k not in listed:
                        tombstones[k] = v['env_generation']
                accounts.clear()
                for item in body['accounts']:
                    accounts[item['ref']] = item
                    tombstones.pop(item['ref'], None)
                registry_state = 'ready'
                registry_rev += 1
                self.send_json(200, {{
                    'ok': True,
                    'registry_state': 'ready',
                    'accounts': len(accounts),
                }})
            return
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            if sub == 'ops/refresh':
                body = self.read_json_body()
                # `OperationRequest`: env_generation is required, no default.
                if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int):
                    self.send_err(400, 'invalid_request', 'missing field `env_generation`')
                    return
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    if acct.get('enabled') is False:
                        self.send_err(409, 'account_disabled')
                        return
                    if body['env_generation'] != acct['env_generation']:
                        self.send_err(409, 'account_generation_mismatch')
                        return
                    doc = read_cred(acct['credential_path'])
                    first = (doc or {{}}).get('accounts', [{{}}])[0] if doc else {{}}
                    if not first.get('refresh_token'):
                        self.send_err(401, 'reauth_required', 'no refresh token', sent='0')
                        return
                    gen = int(doc.get('kin_credential_generation', 0)) + 1
                    first['access_token'] = 'mock-rotated-' + str(gen)
                    first['expires_at'] = 1900000000000
                    write_cred(acct['credential_path'], {{'accounts': [first], 'kin_credential_generation': gen}})
                    self.send_json(200, {{'ok': True, 'ref': ref, 'expires_at': 1900000000000, 'credential_generation': gen}})
                return
        self.send_err(404, 'not_found')

    def do_PUT(self):
        global registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            body = self.read_json_body()
            if sub == 'credential':
                if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int) \
                        or not isinstance(body.get('credential'), dict):
                    self.send_err(400, 'invalid_request', 'CredentialPut requires env_generation and credential')
                    return
                expected = body.get('expected_credential_generation', 0)
                cred = body['credential']
                if not isinstance(cred.get('access_token'), str) or not cred['access_token'].strip():
                    self.send_err(400, 'invalid_request', 'credential needs an access_token')
                    return
                if 'expires_at' in cred and cred['expires_at'] is not None and not isinstance(cred['expires_at'], int):
                    self.send_err(400, 'invalid_request', 'expires_at must be integer milliseconds')
                    return
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    if body['env_generation'] != acct['env_generation']:
                        self.send_err(409, 'account_generation_mismatch')
                        return
                    doc = read_cred(acct['credential_path'])
                    current = 0 if doc is None else int(doc.get('kin_credential_generation', 0))
                    if expected != current:
                        self.send_err(409, 'generation_conflict')
                        return
                    write_cred(acct['credential_path'], {{'accounts': [cred], 'kin_credential_generation': current + 1}})
                    self.send_json(200, {{'ok': True, 'ref': ref, 'credential_generation': current + 1}})
                return
            if sub:
                self.send_err(404, 'not_found')
                return
            err = validate_account_env(body)
            if err:
                self.send_err(400, 'invalid_request', err)
                return
            with state_lock:
                if registry_state != 'ready':
                    self.send_err(503, 'registry_not_ready')
                    return
                gen = body['env_generation']
                existing = accounts.get(ref)
                if existing is not None:
                    cur = existing['env_generation']
                    if gen < cur:
                        self.send_err(409, 'stale_generation')
                        return
                    if gen == cur:
                        if same_content(body, existing):
                            self.send_json(200, {{'ok': True, 'ref': ref, 'env_generation': cur}})
                        else:
                            self.send_err(409, 'generation_conflict')
                        return
                    if body.get('expected_env_generation', 0) != cur:
                        self.send_err(409, 'generation_conflict')
                        return
                elif ref in tombstones and gen <= tombstones[ref]:
                    self.send_err(409, 'stale_generation')
                    return
                accounts[ref] = body
                tombstones.pop(ref, None)
                registry_rev += 1
                status = 200 if existing else 201
                self.send_json(status, {{
                    'ok': True,
                    'ref': ref,
                    'env_generation': gen,
                }})
            return
        self.send_err(404, 'not_found')

    def do_DELETE(self):
        global registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, _ = self.account_route(path)
            body = self.read_json_body()
            if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int):
                self.send_err(400, 'invalid_request', 'missing field `env_generation`')
                return
            gen = body['env_generation']
            with state_lock:
                if registry_state != 'ready':
                    self.send_err(503, 'registry_not_ready')
                    return
                live = accounts.get(ref)
                if live is not None:
                    if gen < live['env_generation']:
                        self.send_err(409, 'stale_generation')
                        return
                    tomb = gen
                elif ref in tombstones:
                    if gen < tombstones[ref]:
                        self.send_err(409, 'stale_generation')
                        return
                    tomb = max(gen, tombstones[ref])
                else:
                    tomb = gen
                accounts.pop(ref, None)
                tombstones[ref] = tomb
                registry_rev += 1
                self.send_json(200, {{
                    'ok': True,
                    'ref': ref,
                    'tombstone_generation': tomb,
                    'inflight': 0,
                }})
            return
        self.send_err(404, 'not_found')

server = UnixHTTPServer(sock_path, Handler)

def stop_handler(_signum, _frame):
    threading.Thread(target=server.shutdown, daemon=True).start()

signal.signal(signal.SIGTERM, stop_handler)
signal.signal(signal.SIGINT, stop_handler)
try:
    server.serve_forever()
finally:
    server.server_close()
    if os.path.exists(sock_path):
        try:
            os.unlink(sock_path)
        except OSError:
            pass
"#
        );
        fs::write(bin_path, script).unwrap();
        fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read_recorded_argvs(argv_log: &Path) -> Vec<Vec<String>> {
        fs::read_to_string(argv_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Vec<String>>(l).unwrap())
            .collect()
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn short_test_root(tag: &str) -> TempDirGuard {
        let dir = PathBuf::from("/tmp").join(format!(
            "kck-{tag}-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[tokio::test]
    async fn shared_start_uses_strict_cli_args_and_reconciles_account_env() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("shared");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin);

        let handle = supervisor
            .ensure_shared_codex_kernel()
            .await
            .expect("shared kernel must start without --config flag");
        assert_eq!(handle.mode, CodexKernelMode::Shared);
        assert_eq!(handle.abi_version, 2);

        let argvs = read_recorded_argvs(&argv_log);
        let expected_cfg = supervisor
            .shared_paths()
            .cfg_path
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            argvs,
            vec![vec!["--shared".to_owned(), expected_cfg.clone()]],
            "shared start must invoke `kin-codex-kernel --shared <cfg_path>` with no `--config`"
        );

        let cfg_raw: Value =
            serde_json::from_str(&fs::read_to_string(&expected_cfg).unwrap()).unwrap();
        assert_eq!(
            cfg_raw.get("socket_path").and_then(Value::as_str),
            Some(
                supervisor
                    .shared_paths()
                    .sock_path
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert!(
            cfg_raw
                .get("internal_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(
            cfg_raw.get("max_accounts").and_then(Value::as_u64),
            Some(DEFAULT_SHARED_MAX_ACCOUNTS as u64)
        );
        assert_eq!(
            cfg_raw.get("breaker_cooldown_ms").and_then(Value::as_u64),
            Some(DEFAULT_BREAKER_COOLDOWN_MS)
        );

        let info = supervisor.shared_kernel_info();
        assert_eq!(info.get("version").and_then(Value::as_str), Some("0.5.9"));

        let vms = vec![
            json!({"id": "vm-01", "enabled": true}),
            json!({"id": "vm-codex-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}}),
        ];
        let routing = json!({});
        let outcome = supervisor
            .reconcile_shared_codex_accounts_verified(&vms, &routing, 2)
            .await;
        assert!(
            outcome.ok,
            "verified reconcile must succeed against strict AccountEnv schema: {outcome:?}"
        );
        assert_eq!(outcome.registered, 2);
        assert!(outcome.missing.is_empty());

        let upserted_gen = supervisor
            .upsert_shared_codex_account(&vms[0], &routing)
            .await
            .expect("PUT upsert must succeed after reconcile");
        assert!(upserted_gen >= 2);

        supervisor
            .remove_shared_codex_account("vm-codex-01")
            .await
            .expect("DELETE account with env_generation body must succeed");

        supervisor.stop_shared_codex_kernel().await;
    }

    #[tokio::test]
    async fn per_slot_start_uses_strict_cli_args_and_single_account_config() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("slot");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::PerSlot;
        supervisor.bin_override = Some(bin);

        let vm = json!({
            "id": "vm-slot-1",
            "runtime": {
                "identity_collected_at": "2026-12-16T00:00:00Z",
                "guest_platform": "linux",
                "guest_os_version": "24.04",
                "guest_arch": "x86_64"
            }
        });
        let routing = json!({
            "codex": {
                "upstream_transport": "http",
                "analytics": { "enabled": true }
            }
        });

        let handle = supervisor
            .ensure_per_slot_codex_kernel(&vm, &routing)
            .await
            .expect("per-slot kernel must start without --config flag");
        assert_eq!(handle.mode, CodexKernelMode::PerSlot);
        assert_eq!(handle.abi_version, 1);

        let paths = supervisor.per_slot_paths("vm-slot-1");
        let expected_cfg = paths.cfg_path.to_string_lossy().into_owned();
        let argvs = read_recorded_argvs(&argv_log);
        assert_eq!(
            argvs,
            vec![vec![expected_cfg.clone()]],
            "per-slot start must invoke `kin-codex-kernel <cfg_path>` with no `--config`"
        );
        assert_eq!(paths.token_path, paths.run_dir.join("internal.token"));
        assert_eq!(
            paths.installation_id_path,
            paths.run_dir.join("codex-installation-id")
        );

        let cfg_raw: Value =
            serde_json::from_str(&fs::read_to_string(&expected_cfg).unwrap()).unwrap();
        assert_eq!(
            cfg_raw.get("vm_id").and_then(Value::as_str),
            Some("vm-slot-1")
        );
        assert!(
            cfg_raw
                .get("device_id")
                .and_then(Value::as_str)
                .is_some_and(looks_like_uuid)
        );
        assert_eq!(
            cfg_raw.get("credential_path").and_then(Value::as_str),
            Some(paths.cred_path.to_string_lossy().as_ref())
        );
        assert_eq!(cfg_raw.get("proxy_url").and_then(Value::as_str), Some(""));
        assert_eq!(
            cfg_raw.get("proxy_required").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            cfg_raw.get("upstream_transport").and_then(Value::as_str),
            Some("http")
        );
        assert_eq!(
            cfg_raw.get("analytics").and_then(Value::as_bool),
            Some(true)
        );
        assert!(cfg_raw.get("cred_file").is_none());

        supervisor
            .stop_per_slot_codex_kernel("vm-slot-1")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn probe_uses_strict_cli_args_and_detects_abi2() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("probe");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let supervisor = CodexKernelSupervisor::new(root);
        let probe = supervisor.probe_codex_kernel(&bin).await;
        assert!(
            probe.ok && probe.shared_abi2,
            "probe_codex_kernel must pass strict CLI parsing and report ABI 2: {probe:?}"
        );
        assert_eq!(probe.abi_version, 2);
        assert_eq!(probe.version.as_deref(), Some("0.5.9"));

        let argvs = read_recorded_argvs(&argv_log);
        assert_eq!(argvs.len(), 1);
        assert_eq!(
            argvs[0].len(),
            2,
            "probe must pass exactly 2 args [`--shared`, `<probe.json>`], got {:?}",
            argvs[0]
        );
        assert_eq!(argvs[0][0], "--shared");
        assert!(
            argvs[0][1].ends_with("/probe.json"),
            "second arg must be probe.json path, got {:?}",
            argvs[0][1]
        );
    }

    #[tokio::test]
    async fn upsert_on_empty_shared_registry_reconciles_cleanly() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("upsert");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut supervisor = CodexKernelSupervisor::new(root);
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin);

        let vm = json!({"id": "vm-fresh-01"});
        let routing = json!({});
        let handle = supervisor
            .ensure_codex_kernel(&vm, &routing)
            .await
            .expect("ensure_codex_kernel on fresh empty shared daemon must reconcile and succeed");
        assert_eq!(handle.mode, CodexKernelMode::Shared);
        assert_eq!(handle.account_ref, "vm-fresh-01");
        assert_eq!(handle.env_generation, 1);

        supervisor.stop_shared_codex_kernel().await;
    }

    fn test_credential(token: &str) -> Map<String, Value> {
        json!({
            "access_token": token,
            "refresh_token": format!("rt-{token}"),
            "id_token": "",
            "chatgpt_account_id": "acct-1",
            "email": "slot@example.invalid",
            "expires_at": 1_900_000_000u64,
            "bogus": "dropped",
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    /// Package import (`writeCodexPackageCredential`): shared mode hands the credential to the
    /// kernel, which writes the file; per-slot mode leaves the write to the commit.
    #[tokio::test]
    async fn package_import_credential_goes_through_the_shared_kernel() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("pkg");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);
        let routing = json!({});
        let vm = json!({"id": "vm-pkg-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});

        let mut per_slot = CodexKernelSupervisor::new(root.clone());
        per_slot.mode = CodexKernelMode::PerSlot;
        assert!(
            !per_slot
                .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
                .await
                .unwrap(),
            "per-slot mode: the commit writes the file"
        );
        let cred_path = per_slot.per_slot_paths("vm-pkg-01").cred_path;
        assert!(!cred_path.exists(), "per-slot mode does not touch the file");

        // Shared mode without a kernel binary (`bin_missing`): Node's per-slot fallback.
        let mut no_bin = CodexKernelSupervisor::new(root.clone());
        no_bin.mode = CodexKernelMode::Shared;
        no_bin.bin_override = Some(root.join("missing").join(CODEX_KERNEL_BIN));
        assert!(
            !no_bin
                .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
                .await
                .unwrap(),
            "bin_missing: the commit writes the file"
        );

        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin.clone());
        assert!(
            supervisor
                .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
                .await
                .expect("shared import"),
            "shared mode: the kernel committed the credential"
        );
        let doc: Value = serde_json::from_str(&fs::read_to_string(&cred_path).unwrap()).unwrap();
        assert_eq!(doc["kin_credential_generation"], json!(1));
        assert_eq!(doc["accounts"][0]["access_token"], json!("at-pkg"));

        // A credential the kernel refuses is an error, never a silent direct write.
        let mut bad = test_credential("x");
        bad.remove("access_token");
        let err = supervisor
            .import_package_credential(&vm, &routing, &bad)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_request");
        supervisor.stop_shared_codex_kernel().await;

        // An ABI 2 binary whose shared kernel cannot be brought up is not Node's per-slot
        // fallback (only `bin_missing` / `abi2_unsupported` are): an error, no direct write.
        supervisor.shutting_down.store(true, Ordering::Relaxed);
        let other = json!({"id": "vm-pkg-02", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});
        let err = supervisor
            .import_package_credential(&other, &routing, &test_credential("at-down"))
            .await
            .unwrap_err();
        assert_eq!(err.code, "codex_kernel_unavailable");
        assert!(!supervisor.per_slot_paths("vm-pkg-02").cred_path.exists());
    }

    /// The shared-mode account protocol against the 0.5.9 contract: unknown account is registered
    /// before the credential import, `CredentialPut` carries the CAS generation from health, the
    /// refresh carries `OperationRequest.env_generation`, and DELETE → re-PUT of the same ref
    /// (stop → start) clears the tombstone, also from a fresh supervisor (gateway restart).
    #[tokio::test]
    async fn shared_credential_refresh_and_tombstone_roundtrip_follow_059_contract() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("proto");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin.clone());
        let routing = json!({});
        let vm = json!({"id": "vm-proto-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});

        // Account not registered yet (empty registry): push registers it, then imports.
        let ack = supervisor
            .push_shared_credential(&vm, &routing, &test_credential("at-1"))
            .await
            .expect("first credential import");
        assert_eq!(ack.credential_generation, 1);
        let cred_path = supervisor.per_slot_paths("vm-proto-01").cred_path;
        let doc: Value = serde_json::from_str(&fs::read_to_string(&cred_path).unwrap()).unwrap();
        assert_eq!(doc["kin_credential_generation"], json!(1));
        let first = &doc["accounts"][0];
        assert_eq!(first["access_token"], json!("at-1"));
        assert_eq!(
            first["expires_at"],
            json!(1_900_000_000_000u64),
            "seconds normalized to ms"
        );
        assert!(first.get("bogus").is_none() && first.get("id_token").is_none());

        // Second import uses the current CAS generation.
        let ack2 = supervisor
            .push_shared_credential(&vm, &routing, &test_credential("at-2"))
            .await
            .expect("second credential import");
        assert_eq!(ack2.credential_generation, 2);

        // A credential without access token is refused before reaching the kernel.
        let mut bad = test_credential("x");
        bad.remove("access_token");
        let err = supervisor
            .push_shared_credential(&vm, &routing, &bad)
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (400, "invalid_request"));

        // Forced refresh: `OperationRequest { env_generation }` is accepted.
        let refreshed = supervisor
            .refresh_shared_account(&vm, &routing)
            .await
            .expect("refresh with env_generation");
        assert_eq!(refreshed.credential_generation, 3);
        assert_eq!(refreshed.expires_at, Some(1_900_000_000_000));

        // A drifted cached generation (another writer bumped the env) is retried once.
        let live = supervisor
            .live_shared_generation("vm-proto-01")
            .await
            .unwrap();
        supervisor
            .account_generations
            .lock()
            .insert("vm-proto-01".into(), live + 5);
        let drift = json!({"id": "vm-proto-01", "enabled": true, "max_concurrency": 2,
            "proxy": {"url": "socks5h://127.0.0.1:1080"}});
        let regen = supervisor
            .upsert_shared_codex_account(&drift, &routing)
            .await
            .expect("upsert recovers from a stale cached generation");
        assert!(regen > live);

        // stop → start: DELETE leaves a tombstone; the same ref must register again.
        supervisor
            .stop_codex_kernel_and_wait("vm-proto-01")
            .await
            .expect("remove + stop");
        assert!(
            supervisor
                .live_shared_generation("vm-proto-01")
                .await
                .is_none()
        );
        let floor = *supervisor
            .generation_floors
            .lock()
            .get("vm-proto-01")
            .unwrap();
        assert!(floor >= regen);
        let again = supervisor
            .upsert_shared_codex_account(&vm, &routing)
            .await
            .expect("re-register after tombstone");
        assert!(again > floor);

        // Gateway restart: a fresh supervisor adopts the daemon with no floor in memory.
        supervisor
            .remove_shared_codex_account("vm-proto-01")
            .await
            .unwrap();
        let mut restarted = CodexKernelSupervisor::new(root.clone());
        restarted.mode = CodexKernelMode::Shared;
        restarted.bin_override = Some(bin);
        let after_restart = restarted
            .upsert_shared_codex_account(&vm, &routing)
            .await
            .expect("re-register over an unknown tombstone from a fresh supervisor");
        assert!(after_restart > again);
        assert!(
            restarted
                .live_shared_generation("vm-proto-01")
                .await
                .is_some()
        );

        supervisor.stop_shared_codex_kernel().await;
        restarted.stop_shared_codex_kernel().await;
    }

    /// A refresh without refresh token surfaces the kernel's `reauth_required` instead of retrying.
    #[tokio::test]
    async fn shared_refresh_does_not_retry_terminal_errors() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("reauth");
        let root = root_guard.0.clone();
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &root.join("argv.log"));
        let mut supervisor = CodexKernelSupervisor::new(root);
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin);
        let routing = json!({});
        let vm = json!({"id": "vm-reauth-01"});
        let mut cred = test_credential("at-1");
        cred.remove("refresh_token");
        supervisor
            .push_shared_credential(&vm, &routing, &cred)
            .await
            .unwrap();
        let err = supervisor
            .refresh_shared_account(&vm, &routing)
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (401, "reauth_required"));
        supervisor.stop_shared_codex_kernel().await;
    }

    /// The 503 path reconciles every local Codex slot, not only the one being upserted.
    #[tokio::test]
    async fn upsert_on_empty_registry_keeps_other_local_codex_slots() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("full");
        let root = root_guard.0.clone();
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &root.join("argv.log"));
        for (id, status) in [("vm-a", "running"), ("vm-b", "stopped")] {
            // Slot records are flat `vms/<id>.json` files (`vm_file::scan_vm_records`).
            let dir = root.join("vms");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(format!("{id}.json")),
                json!({"id": id, "platform": "openai", "codex": {}, "status": status}).to_string(),
            )
            .unwrap();
        }
        let mut supervisor = CodexKernelSupervisor::new(root);
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin);
        supervisor
            .upsert_shared_codex_account(&json!({"id": "vm-new"}), &json!({}))
            .await
            .unwrap();
        let mut refs: Vec<String> = supervisor
            .list_shared_accounts()
            .await
            .unwrap()
            .iter()
            .filter_map(|a| a.get("ref").and_then(Value::as_str).map(str::to_owned))
            .collect();
        refs.sort();
        assert_eq!(refs, vec!["vm-a".to_owned(), "vm-new".to_owned()]);
        supervisor.stop_shared_codex_kernel().await;
    }

    #[test]
    fn credential_payload_keeps_contract_fields_and_ms_expiry() {
        let mut acc = test_credential("at");
        acc.insert("expires_at".into(), json!("2030-01-01T00:00:00Z"));
        let out = credential_put_payload(&acc);
        assert_eq!(out["expires_at"], json!(1_893_456_000_000u64));
        assert!(!out.contains_key("bogus") && !out.contains_key("id_token"));
        acc.insert("expires_at".into(), json!(1_893_456_000_000u64));
        assert_eq!(
            credential_put_payload(&acc)["expires_at"],
            json!(1_893_456_000_000u64)
        );
        acc.insert("expires_at".into(), Value::Null);
        assert!(!credential_put_payload(&acc).contains_key("expires_at"));
    }

    #[test]
    fn slot_proxy_follows_resolve_slot_proxy() {
        let bound = json!({"proxy": {"url": "socks5h://u:p@h:1"}});
        assert_eq!(
            resolve_slot_proxy(&bound),
            ("socks5h://u:p@h:1".into(), true)
        );
        assert_eq!(resolve_slot_proxy(&json!({})), (String::new(), false));
        let env = |k: &str| (k == "ALL_PROXY").then(|| "socks5://10.0.0.1:7".to_owned());
        assert_eq!(local_egress_proxy_url_from(env), "socks5h://10.0.0.1:7");
        assert_eq!(local_egress_proxy_url_from(|_| None), "");
    }

    /// Local OAuth token endpoint for the real-kernel refresh (`test_endpoints` +
    /// `oauth_token_url`): never reaches auth.openai.com. Answers every POST with a rotated
    /// token pair and counts the calls.
    async fn spawn_token_stub() -> (String, Arc<AtomicU64>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    let _ = sock.read(&mut buf).await;
                    // The kernel reads the new expiry from the access token's JWT `exp`
                    // (`RefreshAck.expires_at`), so the stub hands out a JWT.
                    let exp = now_ms() / 1000 + 3600;
                    let b64 = |raw: &str| {
                        use base64::Engine as _;
                        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes())
                    };
                    let jwt = format!(
                        "{}.{}.sig",
                        b64(r#"{"alg":"none"}"#),
                        b64(&json!({"exp": exp, "n": n}).to_string())
                    );
                    let body = json!({
                        "access_token": jwt,
                        "refresh_token": format!("rt-rotated-{n}"),
                        "expires_in": 3600,
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/oauth/token"), calls)
    }

    #[tokio::test]
    #[ignore = "requires KIN_CODEX_REAL_KERNEL_TEST_BIN pointing to a real kin-codex-kernel 0.5.9+ binary"]
    async fn real_kin_codex_kernel_binary_end_to_end_smoke() {
        let bin = PathBuf::from(
            std::env::var("KIN_CODEX_REAL_KERNEL_TEST_BIN")
                .expect("KIN_CODEX_REAL_KERNEL_TEST_BIN must be set"),
        );
        assert!(
            is_executable_file(&bin),
            "binary not executable: {}",
            bin.display()
        );

        let root_guard = short_test_root("real");
        let root = root_guard.0.clone();
        let (token_url, token_calls) = spawn_token_stub().await;
        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        supervisor.mode = CodexKernelMode::Shared;
        supervisor.bin_override = Some(bin.clone());
        supervisor.oauth_token_url = Some(token_url.clone());

        // 1. Probe real binary
        let probe = supervisor.probe_codex_kernel(&bin).await;
        assert!(
            probe.ok && probe.shared_abi2,
            "real probe failed: {probe:?}"
        );
        assert_eq!(probe.abi_version, 2);
        eprintln!(
            "[e2e] probe ok version={:?} abi={}",
            probe.version, probe.abi_version
        );

        // 2. Shared start + verified reconcile + PUT upsert
        let shared_handle = supervisor
            .ensure_shared_codex_kernel()
            .await
            .expect("real shared start failed");
        assert_eq!(shared_handle.abi_version, 2);
        eprintln!("[e2e] ensure_shared ok pid={:?}", shared_handle.pid);

        let vms = vec![
            json!({"id": "vm-01", "enabled": true}),
            json!({"id": "vm-codex-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:9"}}),
        ];
        let routing = json!({});
        let rec = supervisor
            .reconcile_shared_codex_accounts_verified(&vms, &routing, 2)
            .await;
        assert!(rec.ok, "real reconcile failed: {rec:?}");
        assert_eq!(rec.registered, 2);
        eprintln!("[e2e] reconcile ok registered={}", rec.registered);

        let gen_after_put = supervisor
            .upsert_shared_codex_account(&vms[0], &routing)
            .await
            .expect("real PUT upsert failed");
        assert!(gen_after_put >= 1);
        eprintln!("[e2e] upsert ok env_generation={gen_after_put}");

        // 3. Credential import (`CredentialPut`) → `CredentialAck`, twice (CAS generation).
        let ack1 = supervisor
            .push_shared_credential(&vms[0], &routing, &test_credential("at-real-1"))
            .await
            .expect("real CredentialPut #1 failed");
        assert_eq!(ack1.credential_generation, 1);
        let ack2 = supervisor
            .push_shared_credential(&vms[0], &routing, &test_credential("at-real-2"))
            .await
            .expect("real CredentialPut #2 failed");
        assert_eq!(ack2.credential_generation, 2);
        eprintln!(
            "[e2e] push_shared_credential ok generations={} -> {}",
            ack1.credential_generation, ack2.credential_generation
        );
        let health = supervisor.account_health("vm-01").await;
        assert_eq!(
            health
                .json
                .as_ref()
                .and_then(|j| j.get("credential_generation")),
            Some(&json!(2)),
            "health after import: {}",
            health.raw
        );

        // 4. Forced refresh (`OperationRequest { env_generation }`) against the local stub.
        let refreshed = supervisor
            .refresh_shared_account(&vms[0], &routing)
            .await
            .expect("real ops/refresh failed");
        assert_eq!(refreshed.credential_generation, 3);
        assert!(refreshed.expires_at.is_some_and(|ms| ms > now_ms()));
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        let cred_doc: Value = serde_json::from_str(
            &fs::read_to_string(supervisor.per_slot_paths("vm-01").cred_path).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cred_doc["accounts"][0]["refresh_token"],
            json!("rt-rotated-1")
        );
        // The gateway reads the refreshed access token back from this file (single writer):
        // it must be the new token whose JWT `exp` is the ack's `expires_at`.
        let access = cred_doc["accounts"][0]["access_token"].as_str().unwrap();
        let claims: Value = {
            use base64::Engine as _;
            let payload = access
                .split('.')
                .nth(1)
                .expect("refreshed access token is a JWT");
            serde_json::from_slice(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(payload)
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            claims.get("exp").and_then(Value::as_u64).map(|s| s * 1000),
            refreshed.expires_at,
            "read-back access token is not the refreshed one"
        );
        eprintln!(
            "[e2e] refresh_shared_account ok credential_generation={} expires_at={:?}",
            refreshed.credential_generation, refreshed.expires_at
        );

        // 5. remove → same ref re-registers (tombstone), then from a fresh supervisor too.
        supervisor
            .stop_codex_kernel_and_wait("vm-codex-01")
            .await
            .expect("real DELETE account failed");
        let floor = *supervisor
            .generation_floors
            .lock()
            .get("vm-codex-01")
            .unwrap();
        let regen = supervisor
            .upsert_shared_codex_account(&vms[1], &routing)
            .await
            .expect("real re-PUT after tombstone failed");
        assert!(regen > floor);
        supervisor
            .remove_shared_codex_account("vm-codex-01")
            .await
            .unwrap();
        let mut restarted = CodexKernelSupervisor::new(root.clone());
        restarted.mode = CodexKernelMode::Shared;
        restarted.bin_override = Some(bin.clone());
        restarted.oauth_token_url = Some(token_url);
        let regen2 = restarted
            .upsert_shared_codex_account(&vms[1], &routing)
            .await
            .expect("real re-PUT over tombstone from a fresh supervisor failed");
        assert!(regen2 > regen);
        eprintln!("[e2e] remove + re-upsert ok floor={floor} regen={regen} after_restart={regen2}");

        supervisor.stop_shared_codex_kernel().await;
        eprintln!("[e2e] stop ok");

        // 3. Per-slot ABI 1 start + stop
        let ps_handle = supervisor
            .ensure_per_slot_codex_kernel(&json!({"id": "vm-perslot-01"}), &routing)
            .await
            .expect("real per-slot start failed");
        assert_eq!(ps_handle.mode, CodexKernelMode::PerSlot);
        assert_eq!(ps_handle.abi_version, 1);
        supervisor
            .stop_per_slot_codex_kernel("vm-perslot-01")
            .await
            .expect("real per-slot stop failed");
    }

    #[test]
    fn build_shared_account_spec_normalizes_socks5_proxy_urls_and_local_egress() {
        let root_guard = short_test_root("spec-proxy");
        let supervisor = CodexKernelSupervisor::new(root_guard.0.clone());
        let routing = json!({});

        let cases = [
            (
                "vm-socks5-url",
                json!({
                    "id": "vm-socks5-url",
                    "proxy": { "url": "socks5://alice:s3cr%40t@proxy.example.com:1080" }
                }),
                "socks5h://alice:s3cr%40t@proxy.example.com:1080",
                true,
            ),
            (
                "vm-socks5-host-port",
                json!({
                    "id": "vm-socks5-host-port",
                    "proxy": {
                        "host": "2001:DB8::1",
                        "port": 1080,
                        "scheme": "SOCKS5",
                        "username": "u1",
                        "password": "p@1"
                    }
                }),
                "socks5h://u1:p%401@[2001:db8::1]:1080",
                true,
            ),
            (
                "vm-http-url",
                json!({
                    "id": "vm-http-url",
                    "proxy": { "url": "http://10.0.0.2:8080" }
                }),
                "http://10.0.0.2:8080",
                true,
            ),
            (
                "vm-local-egress",
                json!({
                    "id": "vm-local-egress",
                    "proxy": { "id": "px-local", "host": "local", "port": 0 }
                }),
                "",
                false,
            ),
        ];

        for (_name, vm, expected_url, expected_required) in cases {
            let spec = supervisor.build_shared_account_spec(&vm, &routing);
            assert_eq!(
                spec.get("proxy_url").and_then(Value::as_str),
                Some(expected_url),
                "unexpected proxy_url for {vm}"
            );
            assert_eq!(
                spec.get("proxy_required").and_then(Value::as_bool),
                Some(expected_required),
                "unexpected proxy_required for {vm}"
            );
        }
    }

    #[test]
    fn build_shared_account_spec_does_not_disable_invalid_bound_proxy() {
        let root_guard = short_test_root("spec-invalid-proxy");
        let supervisor = CodexKernelSupervisor::new(root_guard.0.clone());
        let raw_url = "socks5://proxy.example.com:65536";
        let vm = json!({
            "id": "vm-invalid-bound-proxy",
            "proxy": { "id": "px-invalid", "url": raw_url }
        });
        let spec = supervisor.build_shared_account_spec(&vm, &json!({}));
        assert_eq!(spec["proxy_required"], true);
        assert_eq!(spec["proxy_url"], raw_url);
    }

    #[tokio::test]
    async fn per_slot_start_normalizes_socks5_proxy_url_in_codex_kernel_json() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("slot-proxy");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut supervisor = CodexKernelSupervisor::new(root);
        supervisor.mode = CodexKernelMode::PerSlot;
        supervisor.bin_override = Some(bin);

        let vm = json!({
            "id": "vm-slot-socks5",
            "proxy": { "url": "socks5://user:p%40ss@127.0.0.1:1080" }
        });
        let routing = json!({});

        let _handle = supervisor
            .ensure_per_slot_codex_kernel(&vm, &routing)
            .await
            .expect("per-slot kernel with socks5 proxy must start");
        let cfg_raw: Value = serde_json::from_str(
            &fs::read_to_string(&supervisor.per_slot_paths("vm-slot-socks5").cfg_path).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cfg_raw.get("proxy_url").and_then(Value::as_str),
            Some("socks5h://user:p%40ss@127.0.0.1:1080")
        );
        assert_eq!(
            cfg_raw.get("proxy_required").and_then(Value::as_bool),
            Some(true)
        );

        supervisor
            .stop_per_slot_codex_kernel("vm-slot-socks5")
            .await
            .unwrap();
    }

    /// End-to-end pure Rust control plane Codex closure:
    /// create Codex host slot (`SlotLifecycle::create` + `BodyFactory`) -> panel projection
    /// (`summarize_vm_with_routing`) -> shared `CodexKernelSupervisor` registration + `CredentialPut`
    /// + `account_health` + `ops/refresh` -> `stop` + `delete` (no `CodexUnsupported` / `invalid_runtime_type`).
    #[tokio::test]
    async fn codex_pure_rust_create_project_register_refresh_delete_closure() {
        use vm2_slot::jscompat_local::json::{JsObject, JsValue};
        use vm2_slot::json_bridge::to_serde;
        use vm2_slot::lifecycle::create::{
            BodyFactory, Caller, CreateDefaults, CreateEnv, CreateSpec,
        };
        use vm2_slot::lifecycle::remove::IdentitySource;
        use vm2_slot::lifecycle::{
            Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink,
            PanelPort, Reloaded, SchedulerPort, SlotCmd, SlotLifecycle, SlotRuntime, StepError,
            VmPgMirror, WatchdogPort,
        };
        use vm2_slot::machine_spec::{MachineRandom, SystemRandom};
        use vm2_slot::trash::SlotTrash;
        use vm2_slot::util::SystemClock;
        use vm2_slot::vm_file::VmStore;

        struct E2eEnv;
        impl CreateEnv for E2eEnv {
            fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn local_crag_supported(&self) -> bool {
                false
            }
            fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
                Ok(())
            }
            fn computer_pack(
                &self,
                _probe: &JsObject,
                _live: &[JsObject],
            ) -> Result<JsObject, (String, String)> {
                Ok(JsObject::new())
            }
            fn ensure_slot(
                &self,
                id: &str,
                display_name: Option<&str>,
                created_at: &str,
            ) -> Option<(String, f64)> {
                self.ensure_slot_for_provider(id, "anthropic", display_name, created_at)
            }
            fn ensure_slot_for_provider(
                &self,
                _id: &str,
                provider: &str,
                _display_name: Option<&str>,
                _created_at: &str,
            ) -> Option<(String, f64)> {
                Some((
                    if provider == "openai" {
                        "vm-c-01".into()
                    } else {
                        "vm-a-01".into()
                    },
                    1.0,
                ))
            }
            fn picked_proxy_state(
                &self,
                proxy_id: &str,
                _owner: Option<&str>,
                _role: &str,
            ) -> Option<bool> {
                Some(proxy_id == "px-e2e")
            }
            fn random(&self) -> &dyn MachineRandom {
                &SystemRandom
            }
        }

        struct SupRuntime {
            sup: Arc<CodexKernelSupervisor>,
            routing: Value,
        }
        impl SlotRuntime for SupRuntime {
            fn start_ready<'a>(
                &'a self,
                vm: &'a JsObject,
                _opts: vm2_slot::lifecycle::StartOpts,
            ) -> BoxFut<'a, Boot> {
                let v = to_serde(&JsValue::Object(vm.clone()));
                Box::pin(async move {
                    match self.sup.ensure_codex_kernel(&v, &self.routing).await {
                        Ok(_) => {
                            let mut rt = JsObject::new();
                            rt.set("type", "host");
                            rt.set("stopped", false);
                            Boot {
                                ok: true,
                                runtime: Some(rt),
                                ..Boot::default()
                            }
                        }
                        Err(e) => Boot {
                            ok: false,
                            code: Some("codex_kernel_start_failed".into()),
                            error: Some(e),
                            ..Boot::default()
                        },
                    }
                })
            }
            fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
                let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
                Box::pin(async move {
                    match self.sup.stop_codex_kernel_and_wait(&id).await {
                        Ok(()) => {
                            let mut rt = JsObject::new();
                            rt.set("type", "host");
                            rt.set("stopped", true);
                            Halt {
                                ok: true,
                                action: "stopped".into(),
                                runtime: Some(rt),
                                ..Halt::default()
                            }
                        }
                        Err(e) => Halt {
                            ok: false,
                            error: Some(e),
                            ..Halt::default()
                        },
                    }
                })
            }
            fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
                let v = to_serde(&JsValue::Object(vm.clone()));
                let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
                Box::pin(async move {
                    if let Err(e) = self.sup.stop_codex_kernel_and_wait(&id).await {
                        return Reloaded {
                            ok: false,
                            code: Some("codex_kernel_reload_failed".into()),
                            error: Some(e),
                            ..Reloaded::default()
                        };
                    }
                    match self.sup.ensure_codex_kernel(&v, &self.routing).await {
                        Ok(_) => Reloaded {
                            ok: true,
                            action: "reloaded".into(),
                            ..Reloaded::default()
                        },
                        Err(e) => Reloaded {
                            ok: false,
                            code: Some("codex_kernel_start_failed".into()),
                            error: Some(e),
                            ..Reloaded::default()
                        },
                    }
                })
            }
            fn destroy<'a>(&'a self, vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
                let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
                Box::pin(async move {
                    match self.sup.stop_codex_kernel_and_wait(&id).await {
                        Ok(()) => Destroy {
                            ok: true,
                            action: "absent".into(),
                            ..Destroy::default()
                        },
                        Err(e) => Destroy {
                            ok: false,
                            http_status: Some(500),
                            code: Some("codex_kernel_stop_failed".into()),
                            error: Some(e),
                            ..Destroy::default()
                        },
                    }
                })
            }
            fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
                Box::pin(async {
                    Diagnosis {
                        ok: true,
                        ..Diagnosis::default()
                    }
                })
            }
            fn seed_fresh_home<'a>(
                &'a self,
                _vm: &'a JsObject,
            ) -> BoxFut<'a, Result<(), StepError>> {
                Box::pin(async { Ok(()) })
            }
            fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
                Ok(())
            }
            fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
                Box::pin(async {})
            }
            fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct E2eExit(Arc<VmStore>);
        impl ExitPort for E2eExit {
            fn boot(
                &self,
                _vm_id: &str,
                _kind: vm2_slot::exit_control::BootKind,
                _owner: Option<&str>,
            ) -> Result<
                Option<vm2_slot::exit_control::ExitAudit>,
                vm2_slot::exit_control::ControlError,
            > {
                Ok(None)
            }
            fn create_exit(
                &self,
                vm_id: &str,
                _owner: Option<&str>,
            ) -> Result<
                Option<vm2_slot::exit_control::ExitAudit>,
                vm2_slot::exit_control::ControlError,
            > {
                self.create_bind(vm_id, "px-e2e")
            }
            fn create_bind(
                &self,
                vm_id: &str,
                proxy_id: &str,
            ) -> Result<
                Option<vm2_slot::exit_control::ExitAudit>,
                vm2_slot::exit_control::ControlError,
            > {
                let pid = proxy_id.to_owned();
                if let Ok(Some(mut r)) = self.0.read(vm_id) {
                    let mut p = JsObject::new();
                    p.set("id", pid.as_str());
                    p.set("url", "socks5://127.0.0.1:1080");
                    r.set("proxy", p);
                    let _ = self.0.write_exit(vm_id, &r);
                }
                Ok(None)
            }
            fn slot_deleted(&self, _vm_id: &str) {}
            fn release_create(&self, _vm_id: &str) {}
        }

        struct Noop;
        impl VmPgMirror for Noop {
            fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }
        impl LifecycleSink for Noop {
            fn record_event(&self, _event: JsObject) {}
            fn credential_state_change(&self, _event: JsObject) {}
            fn credential_ended(&self, _event: JsObject) {}
        }
        impl SchedulerPort for Noop {
            fn unrest_node(&self, _node_key: &str) {}
            fn notify_capacity(&self, _key: &str) {}
            fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
            fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
            fn reset_session_state(
                &self,
                _vm_id: &str,
                _account_id: Option<&str>,
                _epoch: Option<f64>,
            ) {
            }
        }
        impl WatchdogPort for Noop {
            fn hold(&self, _vm_id: &str, _tag: &str) {}
            fn release(&self, _vm_id: &str, _tag: &str) {}
            fn reset(&self, _vm_id: &str) -> bool {
                false
            }
            fn release_install_hold(&self, _vm_id: &str) {}
        }
        impl CredentialPort for Noop {
            fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
                false
            }
            fn invalidate_live_cache(&self) {}
        }
        impl PanelPort for Noop {
            fn supplier_tag_remove(&self, _vm_id: &str) {}
            fn test_schedule_remove(&self, _vm_id: &str) {}
            fn active_cleared(&self) {}
        }
        impl IdentitySource for Noop {
            fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
                Ok(JsObject::new())
            }
            fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
                JsObject::new()
            }
            fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
                fp.clone()
            }
            fn rotate_machine_profile(
                &self,
                _prev: &JsObject,
                _nonce: &str,
                _tz: &JsValue,
                _loc: Option<&JsValue>,
            ) -> JsObject {
                JsObject::new()
            }
            fn nonce_hex(&self) -> String {
                "deadbeef01234567".into()
            }
        }

        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("cp-e2e");
        let root = root_guard.0.clone();
        fs::create_dir_all(root.join("vms")).unwrap();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let mut sup_inner = CodexKernelSupervisor::new(root.clone());
        sup_inner.mode = CodexKernelMode::Shared;
        sup_inner.bin_override = Some(bin);
        let sup = Arc::new(sup_inner);

        let clock = Arc::new(SystemClock);
        let root_str = root.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let noop = Arc::new(Noop);
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash: Arc::new(SlotTrash::new(
                root.to_string_lossy().to_string(),
                clock.clone(),
            )),
            runtime: Arc::new(SupRuntime {
                sup: Arc::clone(&sup),
                routing: json!({}),
            }),
            exit: Arc::new(E2eExit(store.clone())),
            mirror: noop.clone(),
            events: noop.clone(),
            scheduler: noop.clone(),
            watchdog: noop.clone(),
            credentials: noop.clone(),
            panel: noop.clone(),
            identity: noop,
            clock,
            env: vm2_slot::env::SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });

        // 1. Create Codex slot via pure-Rust BodyFactory + SlotLifecycle::create.
        let mut body = JsObject::new();
        body.set("platform", "openai");
        body.set("proxy_id", "px-e2e");
        body.set("max_concurrency", 3.0);
        body.set("max_sessions", 6.0);
        let factory = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &E2eEnv,
            now_ms: now_ms() as i64,
            defaults: CreateDefaults::default(),
        };
        let done = lc
            .create(CreateSpec::default(), &factory)
            .await
            .expect("create codex slot");
        let vm_obj = done.vm.expect("vm created");
        let vm_val = to_serde(&JsValue::Object(vm_obj));
        let vm_id = vm_val["id"].as_str().unwrap().to_owned();
        assert_eq!(vm_val["status"], json!("running"));
        assert_eq!(vm_val["slot_code"], json!("vm-c-01"));

        // 2. Project slot summary through vm2-panel `summarize_vm_with_routing`.
        let summary = vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
            &vm_val,
            now_ms() as f64,
            Some(&json!({})),
        );
        assert_eq!(summary["platform"], json!("openai"));
        assert_eq!(summary["family"], json!("codex"));
        assert_eq!(summary["codex_kernel"], json!(true));
        assert_eq!(summary["runtime_type"], json!("host"));
        assert_eq!(summary["slot_code"], json!("vm-c-01"));

        // 3. Verify the slot was registered in the shared 0.5.9 daemon and push + refresh credentials.
        let health0 = sup.account_health(&vm_id).await;
        assert!(health0.ok, "shared daemon account health: {}", health0.raw);
        let ack = sup
            .push_shared_credential(&vm_val, &json!({}), &test_credential("at-cp-1"))
            .await
            .expect("push credential to shared daemon");
        assert_eq!(ack.credential_generation, 1);
        assert!(crate::cp_wire::slotexec::has_schedulable_credential(
            &root, &vm_val
        ));
        let refreshed = sup
            .refresh_shared_account(&vm_val, &json!({}))
            .await
            .expect("refresh via shared daemon");
        assert_eq!(refreshed.credential_generation, 2);

        // 4. Reload (re-upsert) -> Stop (remove from shared daemon) -> Delete cleanly.
        lc.execute(&vm_id, SlotCmd::Reload)
            .await
            .expect("reload codex slot");
        lc.execute(
            &vm_id,
            SlotCmd::Stop {
                actor: "admin".into(),
            },
        )
        .await
        .expect("stop codex slot");
        let del = lc
            .execute(
                &vm_id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("delete codex slot");
        assert_eq!(del.status, 200);
        assert!(!store.exists(&vm_id));
        sup.stop_shared_codex_kernel().await;
    }

    #[tokio::test]
    async fn shared_spec_and_per_slot_config_resolve_client_environment_from_computer_profile() {
        let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
        let root_guard = short_test_root("profile-identity");
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);

        let install_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let comp_dir = root.join("data").join("computers").join("vm-prof-01");
        fs::create_dir_all(&comp_dir).unwrap();
        fs::write(
            comp_dir.join("computer-profile.json"),
            json!({
                "schema_version": 2,
                "provider": "codex",
                "platform": "linux",
                "env_id": "vm-prof-01",
                "device": {
                    "installation_id": install_id,
                    "os_id": "fedora",
                    "os_version": "41",
                    "os_release": { "id": "fedora", "version_id": "41" },
                    "machine": "x86_64",
                    "term": "xterm-256color"
                },
                "codex": {
                    "client_environment": {
                        "term_program": "WezTerm"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut supervisor = CodexKernelSupervisor::new(root.clone());
        let vm = json!({
            "id": "vm-prof-01",
            "proxy": { "id": "px-local", "kind": "local" }
        });
        let routing = json!({});

        // Shared AccountEnv picks up installation_id + telemetry_runtime from computer-profile.json.
        let spec = supervisor.build_shared_account_spec(&vm, &routing);
        assert_eq!(spec["device_id"], install_id);
        assert_eq!(
            spec["telemetry_runtime"],
            json!({
                "runtime_os": "linux",
                "runtime_os_version": "41",
                "runtime_arch": "x86_64"
            })
        );

        // Per-slot codex-kernel.json also includes client_environment with codex override.
        supervisor.mode = CodexKernelMode::PerSlot;
        supervisor.bin_override = Some(bin);
        let _handle = supervisor
            .ensure_per_slot_codex_kernel(&vm, &routing)
            .await
            .expect("per-slot kernel with computer profile must start");
        let cfg_raw: Value = serde_json::from_str(
            &fs::read_to_string(&supervisor.per_slot_paths("vm-prof-01").cfg_path).unwrap(),
        )
        .unwrap();
        assert_eq!(cfg_raw["device_id"], install_id);
        assert_eq!(
            cfg_raw["client_environment"],
            json!({
                "os_release": { "id": "fedora", "version_id": "41" },
                "machine": "x86_64",
                "term": "xterm-256color",
                "term_program": "WezTerm"
            })
        );
        assert_eq!(
            cfg_raw["telemetry_runtime"],
            json!({
                "runtime_os": "linux",
                "runtime_os_version": "41",
                "runtime_arch": "x86_64"
            })
        );
        supervisor
            .stop_per_slot_codex_kernel("vm-prof-01")
            .await
            .unwrap();
    }

    #[test]
    fn shared_and_per_slot_kernel_config_emit_ws_and_ingress_limits() {
        let cfg = build_shared_kernel_config_doc(Path::new("/tmp/codex.sock"), "tok-1", None);
        assert_eq!(cfg["ws_limits"]["fallback_after_ms"], 800);
        assert_eq!(cfg["ws_limits"]["proxy_retries_per_second"], 8);
        assert_eq!(cfg["ws_limits"]["read_idle_ms"], 300_000);
        assert_eq!(cfg["ws_limits"]["max_age_ms"], 3_300_000);
        assert_eq!(cfg["ws_limits"]["idle_ttl_ms"], 240_000);
        assert_eq!(cfg["ingress_limits"]["requests"], 128);
        assert_eq!(cfg["ingress_limits"]["body_mib"], 256);
        assert_eq!(cfg["ingress_limits"]["images"], 4);

        let routing = json!({
            "codex": {
                "ws_limits": {"fallback_after_ms": 650, "proxy_retries_per_second": 12},
                "ingress_limits": {"requests": 256, "images": 8}
            }
        });
        let ws = default_codex_ws_limits_json(Some(&routing));
        assert_eq!(ws["fallback_after_ms"], 650);
        assert_eq!(ws["proxy_retries_per_second"], 12);
        assert_eq!(ws["idle_ttl_ms"], 240_000);
        let ing = default_codex_ingress_limits_json(Some(&routing));
        assert_eq!(ing["requests"], 256);
        assert_eq!(ing["body_mib"], 256);
        assert_eq!(ing["images"], 8);
    }
}
