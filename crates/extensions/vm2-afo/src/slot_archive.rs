//! Slot archive persistence and lifecycle view projection.
//!
//! Ports `2.0.214-slot-lifecycle/vm/slot-archive.mjs` and the `lifecycleView` / `isRetiring` /
//! `isQuarantined` helpers from `slot-retire.mjs`.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Default retention age for slot archives (180 days).
pub const DEFAULT_ARCHIVE_MAX_AGE_DAYS: u64 = 180;
/// Default max total archive footprint (2 GiB).
pub const DEFAULT_ARCHIVE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Recent window for `GET /api/panel/vms?include=archived` (7 days).
pub const RECENT_ARCHIVED_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Root archive directory under `<data_dir>/archive/slots`.
pub fn slot_archive_root(data_dir: &Path) -> PathBuf {
    data_dir.join("archive").join("slots")
}

/// Whether `vm.lifecycle.state == "retiring"`.
pub fn is_retiring(vm: &Value) -> bool {
    vm.get("lifecycle")
        .and_then(|l| l.get("state"))
        .and_then(Value::as_str)
        == Some("retiring")
}

/// Whether `vm.lifecycle.state == "quarantined"`.
pub fn is_quarantined(vm: &Value) -> bool {
    vm.get("lifecycle")
        .and_then(|l| l.get("state"))
        .and_then(Value::as_str)
        == Some("quarantined")
}

/// Normalized public lifecycle summary for a VM record (`lifecycleView(vm)`).
pub fn lifecycle_view(vm: &Value) -> Option<Value> {
    let lc = vm.get("lifecycle")?.as_object()?;
    let state = lc.get("state").and_then(Value::as_str)?;
    if state.is_empty() {
        return None;
    }
    let mut out = Map::new();
    out.insert("state".into(), json!(state));
    out.insert(
        "since".into(),
        lc.get("since").cloned().unwrap_or(Value::Null),
    );
    if let Some(reason) = lc.get("reason").filter(|v| !v.is_null()) {
        out.insert("reason".into(), reason.clone());
    }
    if let Some(note) = lc.get("note").filter(|v| !v.is_null()) {
        out.insert("note".into(), note.clone());
    }
    if let Some(retire) = lc.get("retire").filter(|v| v.is_object()) {
        out.insert("retire".into(), retire.clone());
    }
    Some(Value::Object(out))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn redact_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                let lower = k.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "access_token"
                        | "accesstoken"
                        | "refresh_token"
                        | "refreshtoken"
                        | "api_key"
                        | "apikey"
                        | "password"
                        | "client_secret"
                        | "session_key"
                        | "token"
                ) && val.as_str().is_some_and(|s| !s.is_empty())
                {
                    out.insert(k.clone(), json!("[redacted]"));
                } else {
                    out.insert(k.clone(), redact_value(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(redact_value).collect()),
        other => other.clone(),
    }
}

fn yyyymmdd_utc(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    let days = secs / 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}")
}

fn iso_utc(ms: i64) -> String {
    vm2_panel::jscompat_local::iso_from_ms(ms)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

fn write_verified(path: &Path, bytes: &[u8]) -> Result<String, String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    set_mode(&tmp, 0o600);
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    let expected = sha256_hex(bytes);
    let readback = fs::read(path).map_err(|e| format!("readback {}: {e}", path.display()))?;
    if sha256_hex(&readback) != expected {
        return Err(format!("sha256 mismatch on {}", path.display()));
    }
    Ok(expected)
}

/// Output of archiving a single slot.
#[derive(Clone, Debug)]
pub struct ArchiveResult {
    pub dir: PathBuf,
    pub record_sha256: String,
    pub package_sha256: String,
    pub credential_sha256: Option<String>,
    pub missing: Vec<String>,
    pub bytes: u64,
}

/// True when the slot metadata indicates a live credential/account that MUST be archived before
/// destruction (`slotHas(vm)` in `2.0.214-retire-recheck/vm/slot-retire.mjs`).
pub fn slot_expects_credential(vm: &Value) -> bool {
    let has_str = |ptr: &str| {
        vm.pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    };
    let has_bool = |ptr: &str| vm.pointer(ptr).and_then(Value::as_bool) == Some(true);
    let has_arr = |ptr: &str| {
        vm.pointer(ptr)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    };
    has_str("/claude/email")
        || has_str("/claude/account_uuid")
        || has_bool("/claude/authenticated")
        || has_bool("/claude/credentials_present")
        || has_bool("/claude/has_credentials")
        || has_str("/codex/email")
        || has_str("/codex/account_id")
        || has_bool("/codex/authenticated")
        || has_arr("/codex/accounts")
        || has_str("/account_uuid")
        || has_str("/email")
}

/// Inspect actual credential files on disk for `vm`, covering the canonical Claude and Codex paths:
/// - `vms/<id>/cli-home/.claude/credentials.json` (and official `.credentials.json` symlink inside `.claude`)
/// - `vms/<id>/cli-home/.claude/.slot-credentials.json`
/// - `vms/<id>/home/.claude/credentials.json` (and `.credentials.json` symlink inside `.claude`)
/// - `vms/<id>/codex-credentials.json` (canonical Codex accounts store read by `export_vm_package`)
/// - `vms/<id>/codex/auth.json` and `data/codex-auth/<id>/auth.json`
///
/// P1-4: Accepts the normal `.credentials.json -> credentials.json` relative symlink (while
/// rejecting symlinks escaping the slot's `.claude` directory or dangling) and fails closed
/// (`Err("credential_file_unreadable: ...")`) whenever any present credential file is unreadable
/// or contains malformed JSON, even on sparse VM records lacking metadata emails/flags.
pub fn slot_disk_credential_presence(project_root: &Path, vm: &Value) -> Result<bool, String> {
    let Some(id) = vm
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };
    let slot_dir = project_root.join("vms").join(id);
    let cli_home = slot_dir.join("cli-home");
    if fs::symlink_metadata(&cli_home).is_ok() {
        vm2_oauth::credfile::assert_safe_slot_credential_paths(&cli_home)
            .map_err(|e| format!("credential_file_unreadable: {}", e.message))?;
    }
    let candidates: [(PathBuf, bool, bool); 8] = [
        // (path, allow_in_dir_symlink, is_codex_accounts_file)
        (
            cli_home
                .join(".claude")
                .join(vm2_oauth::credfile::CREDENTIAL_FILE),
            false,
            false,
        ),
        (
            cli_home
                .join(".claude")
                .join(vm2_oauth::credfile::OFFICIAL_ALIAS),
            true,
            false,
        ),
        (
            cli_home.join(".claude").join(".slot-credentials.json"),
            false,
            false,
        ),
        (
            slot_dir
                .join("home")
                .join(".claude")
                .join(vm2_oauth::credfile::CREDENTIAL_FILE),
            false,
            false,
        ),
        (
            slot_dir
                .join("home")
                .join(".claude")
                .join(vm2_oauth::credfile::OFFICIAL_ALIAS),
            true,
            false,
        ),
        (slot_dir.join("codex-credentials.json"), false, true),
        (slot_dir.join("codex").join("auth.json"), false, false),
        (
            project_root
                .join("data")
                .join("codex-auth")
                .join(id)
                .join("auth.json"),
            false,
            false,
        ),
    ];
    let mut found = false;
    for (path, allow_in_dir_symlink, is_codex_accounts) in &candidates {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => continue,
            Err(e) => {
                return Err(format!(
                    "credential_file_unreadable: stat {} failed: {e}",
                    path.display()
                ));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if !*allow_in_dir_symlink {
                        return Err(format!(
                            "credential_file_unreadable: {} symlink not allowed",
                            path.display()
                        ));
                    }
                    let Some(parent) = path.parent() else {
                        return Err(format!(
                            "credential_file_unreadable: {} has no parent directory",
                            path.display()
                        ));
                    };
                    let canon_parent = fs::canonicalize(parent).map_err(|e| {
                        format!(
                            "credential_file_unreadable: canonicalize parent {} failed: {e}",
                            parent.display()
                        )
                    })?;
                    let canon_target = fs::canonicalize(path).map_err(|e| {
                        format!(
                            "credential_file_unreadable: symlink target {} invalid: {e}",
                            path.display()
                        )
                    })?;
                    if !canon_target.starts_with(&canon_parent) {
                        return Err(format!(
                            "credential_file_unreadable: symlink {} escapes slot directory",
                            path.display()
                        ));
                    }
                    let target_meta = fs::metadata(&canon_target).map_err(|e| {
                        format!(
                            "credential_file_unreadable: stat symlink target {} failed: {e}",
                            canon_target.display()
                        )
                    })?;
                    if !target_meta.is_file() {
                        return Err(format!(
                            "credential_file_unreadable: symlink target {} is not a regular file",
                            canon_target.display()
                        ));
                    }
                } else if !meta.is_file() {
                    return Err(format!(
                        "credential_file_unreadable: {} is not a regular file",
                        path.display()
                    ));
                }

                let raw = fs::read(path).map_err(|e| {
                    format!(
                        "credential_file_unreadable: read {} failed: {e}",
                        path.display()
                    )
                })?;
                let parsed = serde_json::from_slice::<Value>(&raw).map_err(|e| {
                    format!(
                        "credential_file_unreadable: invalid JSON in {}: {e}",
                        path.display()
                    )
                })?;
                let Some(obj) = parsed.as_object() else {
                    return Err(format!(
                        "credential_file_unreadable: {} must be a JSON object",
                        path.display()
                    ));
                };
                if *is_codex_accounts {
                    let has_accounts = obj
                        .get("accounts")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    let has_token = obj
                        .get("access_token")
                        .or_else(|| obj.get("refresh_token"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    if has_accounts || has_token {
                        found = true;
                    }
                } else if !obj.is_empty() {
                    found = true;
                }
            }
        }
    }
    Ok(found)
}

fn package_has_credential(pkg: &Value) -> bool {
    for key in ["credential", "credentials", "claude_cred", "claude"] {
        if pkg
            .get(key)
            .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
        {
            return true;
        }
    }
    for key in ["accounts", "codex_accounts"] {
        if pkg
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return true;
        }
    }
    false
}

fn package_has_fingerprint(pkg: &Value) -> bool {
    pkg.pointer("/environment/fingerprint")
        .is_some_and(|v| !v.is_null())
        || pkg
            .pointer("/environment/machine_profile")
            .is_some_and(|v| !v.is_null())
        || pkg
            .pointer("/vm/computer_profile")
            .is_some_and(|v| !v.is_null())
}

/// Archive a slot using the exported portable package (`vm2_slot::package::export_vm_package`),
/// writing and SHA-256 verifying the complete portable package into **`credential.pkg.json`**
/// (exact Node `2.0.214-slot-lifecycle/vm/slot-archive.mjs:49,59,89` filename & schema for BOTH
/// credential-bearing and credential-free slots) alongside `record.json`.
///
/// When `expect_credential` is true and the exported package lacks a credential payload, fails with
/// `archive_missing_credential` and removes any partial archive directory so retirement halts
/// before destructive teardown.
pub fn archive_slot_from_package(
    data_dir: &Path,
    vm: &Value,
    pkg: &Value,
    proxy: Option<&Value>,
    retire_meta: &Value,
    expect_credential: bool,
    now_ms: i64,
) -> Result<ArchiveResult, String> {
    let id = vm
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing vm id".to_owned())?;
    if !pkg.is_object() {
        return Err("archive_export_invalid: package must be a JSON object".to_owned());
    }
    let has_cred = package_has_credential(pkg);
    if expect_credential && !has_cred {
        return Err(
            "archive_missing_credential: exported package lacks expected credential".to_owned(),
        );
    }

    let root = slot_archive_root(data_dir);
    let day_dir = root.join(yyyymmdd_utc(now_ms));
    let target_dir = day_dir.join(format!("{id}-{now_ms}"));
    fs::create_dir_all(&target_dir).map_err(|e| format!("mkdir {}: {e}", target_dir.display()))?;
    set_mode(&day_dir, 0o700);
    set_mode(&target_dir, 0o700);

    let mut missing = Vec::new();
    if !has_cred {
        missing.push("credential".into());
    }
    if !package_has_fingerprint(pkg) {
        missing.push("fingerprint".into());
    }

    let mut total_bytes: u64 = 0;

    // P1-D: Write the complete portable package export into `credential.pkg.json` matching Node's
    // exact filename and restore schema for both credential-bearing and credential-free slots.
    let pkg_bytes = serde_json::to_vec_pretty(pkg).map_err(|e| e.to_string())?;
    total_bytes += pkg_bytes.len() as u64;
    let package_sha256 = match write_verified(&target_dir.join("credential.pkg.json"), &pkg_bytes) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(e);
        }
    };
    let credential_sha256 = has_cred.then(|| package_sha256.clone());

    let record = json!({
        "slot_id": id,
        "retired_at": iso_utc(now_ms),
        "retired_at_ms": now_ms,
        "retire": retire_meta,
        "vm": redact_value(vm),
        "proxy": proxy.map(redact_value).unwrap_or(Value::Null),
        "missing": missing,
        "package_file": "credential.pkg.json",
        "package_sha256": package_sha256,
        "credential_sha256": credential_sha256,
        "bytes": total_bytes,
    });
    let rec_bytes = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
    total_bytes += rec_bytes.len() as u64;
    let record_sha256 = match write_verified(&target_dir.join("record.json"), &rec_bytes) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(e);
        }
    };

    Ok(ArchiveResult {
        dir: target_dir,
        record_sha256,
        package_sha256,
        credential_sha256,
        missing,
        bytes: total_bytes,
    })
}

/// Legacy local-file fallback helper kept for standalone unit tests.
pub fn archive_slot(
    project_root: &Path,
    data_dir: &Path,
    vm: &Value,
    proxy: Option<&Value>,
    retire_meta: &Value,
    now_ms: i64,
) -> Result<ArchiveResult, String> {
    let id = vm
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing vm id".to_owned())?;
    let claude_worker_cred = project_root
        .join("vms")
        .join(id)
        .join("cli-home")
        .join(".claude")
        .join(vm2_oauth::credfile::CREDENTIAL_FILE);
    let claude_cred = project_root
        .join("vms")
        .join(id)
        .join("cli-home")
        .join(".claude")
        .join(vm2_oauth::credfile::OFFICIAL_ALIAS);
    let codex_accounts = project_root
        .join("vms")
        .join(id)
        .join("codex-credentials.json");
    let codex_cred = project_root
        .join("vms")
        .join(id)
        .join("codex")
        .join("auth.json");
    let disk_has_cred = slot_disk_credential_presence(project_root, vm)?;
    let cred_val = if claude_worker_cred.is_file() {
        let raw = fs::read(&claude_worker_cred)
            .map_err(|e| format!("read {}: {e}", claude_worker_cred.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .map_err(|e| format!("parse {}: {e}", claude_worker_cred.display()))?
    } else if claude_cred.is_file() {
        let raw =
            fs::read(&claude_cred).map_err(|e| format!("read {}: {e}", claude_cred.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .map_err(|e| format!("parse {}: {e}", claude_cred.display()))?
    } else if codex_accounts.is_file() {
        let raw = fs::read(&codex_accounts)
            .map_err(|e| format!("read {}: {e}", codex_accounts.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .map_err(|e| format!("parse {}: {e}", codex_accounts.display()))?
    } else if codex_cred.is_file() {
        let raw =
            fs::read(&codex_cred).map_err(|e| format!("read {}: {e}", codex_cred.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .map_err(|e| format!("parse {}: {e}", codex_cred.display()))?
    } else {
        Value::Null
    };
    let pkg = json!({
        "type": "vm2api-vm-package",
        "version": 2,
        "vm": redact_value(vm),
        "credential": cred_val,
    });
    let expect_cred = slot_expects_credential(vm) || disk_has_cred;
    archive_slot_from_package(data_dir, vm, &pkg, proxy, retire_meta, expect_cred, now_ms)
}

/// One parsed entry from `<data_dir>/archive/slots/`.
const ARCHIVE_LOCK_STRIPES: usize = 64;

fn archive_dir_lock(dir: &Path) -> std::sync::MutexGuard<'static, ()> {
    static LOCKS: std::sync::OnceLock<Vec<std::sync::Mutex<()>>> = std::sync::OnceLock::new();
    let table = LOCKS.get_or_init(|| {
        (0..ARCHIVE_LOCK_STRIPES)
            .map(|_| std::sync::Mutex::new(()))
            .collect()
    });
    let key = dir.to_string_lossy();
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in key.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    table[(h as usize) % ARCHIVE_LOCK_STRIPES]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Structured archive record error carrying a stable HTTP-safe `code` (ZERO filesystem paths!)
/// and server-log-only `detail` (`P1-3` + `P2-2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveRecordError {
    pub code: &'static str,
    pub detail: String,
}

fn archive_id_of(dir: &Path) -> String {
    dir.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_owned()
}

fn parse_valid_iso_ts(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    vm2_panel::jscompat_local::parse_iso_ms(trimmed).filter(|&ms| ms > 0)
}

fn read_archive_record_strict(rec_path: &Path) -> Result<Value, ArchiveRecordError> {
    let raw = fs::read_to_string(rec_path).map_err(|e| ArchiveRecordError {
        code: "archive_record_read_failed",
        detail: format!("read {} failed: {e}", rec_path.display()),
    })?;
    let doc: Value = serde_json::from_str(&raw).map_err(|e| ArchiveRecordError {
        code: "archive_record_corrupt_json",
        detail: format!("parse {} failed: {e}", rec_path.display()),
    })?;
    if !doc.is_object() {
        return Err(ArchiveRecordError {
            code: "archive_record_not_object",
            detail: format!("archive record {} is not a JSON object", rec_path.display()),
        });
    }
    Ok(doc)
}

#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub slot_id: String,
    pub at_ms: i64,
    pub dir: PathBuf,
    /// Explicitly represents readable & structurally valid JSON object records (`Ok`) vs
    /// unreadable/corrupt/invalid archive records (`Err`) so BOTH archive listing endpoints and
    /// retention pruning share ONE structural validator and NEVER leak filesystem paths (`P1-3`/`P2-2`).
    pub record: Result<Value, ArchiveRecordError>,
    pub bytes: u64,
}

/// Structured outcome of [`prune_slot_archives_checked`] (`P1-4` + `P2-1` + `P2-2`).
#[derive(Clone, Debug, Default)]
pub struct PruneReport {
    pub removed: usize,
    pub freed: u64,
    pub skipped_pending: usize,
    pub unlink_errors: usize,
    /// HTTP-safe `"{code}:{archive_id}"` error tokens (NEVER contains internal directory paths).
    pub skipped_errors: Vec<String>,
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn parse_archive_dir_name(name: &str) -> Option<(String, i64)> {
    let idx = name.rfind('-')?;
    let ts: i64 = name[idx + 1..].parse().ok()?;
    let id = name[..idx].to_owned();
    if id.is_empty() {
        return None;
    }
    Some((id, ts))
}

/// List archived slot records (newest first when `newest_first` is true).
pub fn list_slot_archive_records(
    root: &Path,
    newest_first: bool,
    limit: usize,
) -> Vec<ArchiveEntry> {
    let Ok(days) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for day in days.filter_map(Result::ok) {
        if !day.path().is_dir() {
            continue;
        }
        let Ok(slots) = fs::read_dir(day.path()) else {
            continue;
        };
        for slot in slots.filter_map(Result::ok) {
            let path = slot.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((slot_id, at_ms)) = parse_archive_dir_name(name) else {
                continue;
            };
            let rec_path = path.join("record.json");
            let record = read_archive_record_strict(&rec_path)
                .and_then(|doc| validate_archive_record_for_prune(&doc, &slot_id).map(|_| doc));
            let bytes = dir_size_bytes(&path);
            entries.push(ArchiveEntry {
                slot_id,
                at_ms,
                dir: path,
                record,
                bytes,
            });
        }
    }
    if newest_first {
        entries.sort_by(|a, b| b.at_ms.cmp(&a.at_ms));
    } else {
        entries.sort_by(|a, b| a.at_ms.cmp(&b.at_ms));
    }
    if limit > 0 && entries.len() > limit {
        entries.truncate(limit);
    }
    entries
}

/// Summarize total archive count and footprint.
pub fn slot_archive_usage(root: &Path) -> Value {
    slot_archive_usage_of(&list_slot_archive_records(root, true, 0))
}

/// [`slot_archive_usage`] of an archive listing already taken.
pub fn slot_archive_usage_of(all: &[ArchiveEntry]) -> Value {
    let total_bytes: u64 = all.iter().map(|e| e.bytes).sum();
    json!({
        "count": all.len(),
        "bytes": total_bytes,
        "max_bytes": DEFAULT_ARCHIVE_MAX_BYTES,
        "max_age_days": DEFAULT_ARCHIVE_MAX_AGE_DAYS,
    })
}

/// Unified structural validator shared across archive listing endpoints AND both retention pruning
/// passes (`P1-3` + `P1-4`):
/// - requires valid object matching `expected_slot_id`;
/// - requires at least one valid parseable retirement timestamp (positive finite `retired_at_ms`
///   and/or RFC3339/ISO parseable `retired_at`; rejects unparseable strings like `"not-a-date"`!);
/// - for any non-null `deferred_remote`, validates required `node_id` BEFORE checking `cleared_at`,
///   and requires `cleared_at` (when present) to be a genuinely parseable RFC3339/ISO timestamp!
///
/// Returns:
/// - `Ok(true)` if structurally valid with a pending (uncleared) B4 `deferred_remote` marker;
/// - `Ok(false)` if structurally valid with NO pending B4 marker;
/// - `Err(ArchiveRecordError)` with stable HTTP-safe `code` (ZERO paths) on any structural error.
pub fn validate_archive_record_for_prune(
    record: &Value,
    expected_slot_id: &str,
) -> Result<bool, ArchiveRecordError> {
    let Some(obj) = record.as_object() else {
        return Err(ArchiveRecordError {
            code: "archive_record_not_object",
            detail: format!("{expected_slot_id}: record is not a JSON object"),
        });
    };
    let doc_slot_id = obj
        .get("slot_id")
        .or_else(|| record.pointer("/vm/id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if doc_slot_id != Some(expected_slot_id) {
        return Err(ArchiveRecordError {
            code: "archive_record_slot_id_mismatch",
            detail: format!("expected slot_id={expected_slot_id}, got {doc_slot_id:?}"),
        });
    }
    let mut has_valid_ts = false;
    if let Some(raw_ms) = obj.get("retired_at_ms")
        && !raw_ms.is_null()
    {
        if raw_ms.as_i64().is_some_and(|n| n > 0) {
            has_valid_ts = true;
        } else {
            return Err(ArchiveRecordError {
                code: "archive_record_invalid_timestamp",
                detail: format!("{expected_slot_id}: invalid retired_at_ms={raw_ms}"),
            });
        }
    }
    if let Some(raw_iso) = obj.get("retired_at")
        && !raw_iso.is_null()
    {
        if raw_iso.as_str().and_then(parse_valid_iso_ts).is_some() {
            has_valid_ts = true;
        } else {
            return Err(ArchiveRecordError {
                code: "archive_record_invalid_timestamp",
                detail: format!("{expected_slot_id}: unparseable retired_at={raw_iso}"),
            });
        }
    }
    if !has_valid_ts {
        return Err(ArchiveRecordError {
            code: "archive_record_missing_timestamp",
            detail: format!("{expected_slot_id}: missing retired_at/retired_at_ms"),
        });
    }
    let mut pending = false;
    for ptr in ["/retire/deferred_remote", "/deferred_remote"] {
        let Some(v) = record.pointer(ptr) else {
            continue;
        };
        if v.is_null() {
            continue;
        }
        let Some(dr) = v.as_object() else {
            return Err(ArchiveRecordError {
                code: "archive_deferred_remote_malformed",
                detail: format!("{expected_slot_id}: {ptr} is not an object"),
            });
        };
        // P1-3: Validate required `node_id` BEFORE inspecting `cleared_at`!
        let has_node = dr
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_node {
            return Err(ArchiveRecordError {
                code: "archive_deferred_remote_missing_node",
                detail: format!("{expected_slot_id}: {ptr} missing required node_id"),
            });
        }
        match dr.get("cleared_at") {
            None | Some(Value::Null) => {
                pending = true;
            }
            Some(raw_cleared) => {
                if raw_cleared.as_str().and_then(parse_valid_iso_ts).is_none() {
                    return Err(ArchiveRecordError {
                        code: "archive_deferred_remote_invalid_cleared_at",
                        detail: format!(
                            "{expected_slot_id}: {ptr}.cleared_at is unparseable ({raw_cleared})"
                        ),
                    });
                }
            }
        }
    }
    Ok(pending)
}

/// Whether an archive record still has pending (uncleared) B4 deferred remote teardown work.
pub fn has_pending_deferred_remote(record: &Value) -> bool {
    for ptr in ["/retire/deferred_remote", "/deferred_remote"] {
        let Some(v) = record.pointer(ptr) else {
            continue;
        };
        if v.is_null() {
            continue;
        }
        let Some(obj) = v.as_object() else {
            return true;
        };
        let cleared = obj
            .get("cleared_at")
            .and_then(Value::as_str)
            .and_then(parse_valid_iso_ts)
            .is_some();
        if !cleared {
            return true;
        }
    }
    false
}

/// Prune archive directories older than `max_age_days` or exceeding `max_bytes`, returning a
/// full [`PruneReport`] including any unreadable/corrupt/indeterminate archive errors AND
/// directory removal failures with sanitized HTTP-safe error tokens (`P1-3` + `P2-1` + `P2-2`).
pub fn prune_slot_archives_checked(
    root: &Path,
    now_ms: i64,
    max_age_days: u64,
    max_bytes: u64,
) -> PruneReport {
    let cutoff = now_ms.saturating_sub((max_age_days as i64) * 86_400 * 1000);
    let mut entries = list_slot_archive_records(root, false, 0); // oldest first
    let mut report = PruneReport::default();
    let mut remaining_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    for entry in entries.drain(..) {
        let over_limit = entry.at_ms < cutoff || remaining_bytes > max_bytes;
        let archive_id = archive_id_of(&entry.dir);
        let doc = match &entry.record {
            Ok(doc) => doc,
            Err(err) => {
                tracing::warn!(
                    dir = %entry.dir.display(),
                    code = err.code,
                    detail = %err.detail,
                    "[slot-archive] keeping unreadable/corrupt/invalid archive fail-closed during retention pruning"
                );
                report
                    .skipped_errors
                    .push(format!("{}:{archive_id}", err.code));
                continue;
            }
        };
        match validate_archive_record_for_prune(doc, &entry.slot_id) {
            Ok(true) => {
                if over_limit {
                    report.skipped_pending += 1;
                }
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    dir = %entry.dir.display(),
                    code = err.code,
                    detail = %err.detail,
                    "[slot-archive] keeping structurally invalid/indeterminate archive fail-closed during retention pruning"
                );
                report
                    .skipped_errors
                    .push(format!("{}:{archive_id}", err.code));
                continue;
            }
            Ok(false) => {}
        }
        if over_limit {
            let _guard = archive_dir_lock(&entry.dir);
            if !entry.dir.exists() {
                continue;
            }
            let fresh_doc = match read_archive_record_strict(&entry.dir.join("record.json")) {
                Ok(doc) => doc,
                Err(err) => {
                    tracing::warn!(
                        dir = %entry.dir.display(),
                        code = err.code,
                        detail = %err.detail,
                        "[slot-archive] keeping archive fail-closed: recheck read/parse failed before prune"
                    );
                    report
                        .skipped_errors
                        .push(format!("{}:{archive_id}", err.code));
                    continue;
                }
            };
            match validate_archive_record_for_prune(&fresh_doc, &entry.slot_id) {
                Ok(true) => {
                    report.skipped_pending += 1;
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        dir = %entry.dir.display(),
                        code = err.code,
                        detail = %err.detail,
                        "[slot-archive] keeping archive fail-closed: recheck validation failed before prune"
                    );
                    report
                        .skipped_errors
                        .push(format!("{}:{archive_id}", err.code));
                    continue;
                }
                Ok(false) => {}
            }
            match fs::remove_dir_all(&entry.dir) {
                Ok(()) => {
                    report.removed += 1;
                    report.freed += entry.bytes;
                    remaining_bytes = remaining_bytes.saturating_sub(entry.bytes);
                }
                Err(e) => {
                    tracing::warn!(
                        dir = %entry.dir.display(),
                        error = %e,
                        "[slot-archive] failed to remove pruned archive directory"
                    );
                    report.unlink_errors += 1;
                    report
                        .skipped_errors
                        .push(format!("archive_remove_failed:{archive_id}"));
                }
            }
        }
    }
    report
}

/// Prune archive directories older than `max_age_days` or exceeding `max_bytes`.
pub fn prune_slot_archives(
    root: &Path,
    now_ms: i64,
    max_age_days: u64,
    max_bytes: u64,
) -> (usize, u64) {
    let rep = prune_slot_archives_checked(root, now_ms, max_age_days, max_bytes);
    (rep.removed, rep.freed)
}

/// List archived slots that still have an uncleared `deferred_remote` marker (`B4` reconciler).
pub fn list_deferred_remote_records(archive_root: &Path) -> Vec<Value> {
    deferred_remote_records_of(&list_slot_archive_records(archive_root, true, 0))
}

/// [`list_deferred_remote_records`] of an archive listing already taken.
pub fn deferred_remote_records_of<'a>(
    entries: impl IntoIterator<Item = &'a ArchiveEntry>,
) -> Vec<Value> {
    let mut out = Vec::new();
    for entry in entries {
        let Ok(ref record) = entry.record else {
            continue;
        };
        let dr = record
            .pointer("/retire/deferred_remote")
            .or_else(|| record.get("deferred_remote"));
        let Some(obj) = dr.and_then(Value::as_object) else {
            continue;
        };
        if obj
            .get("cleared_at")
            .and_then(Value::as_str)
            .and_then(parse_valid_iso_ts)
            .is_some()
        {
            continue;
        }
        let Some(node_id) = obj
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        out.push(json!({
            "id": entry.slot_id,
            "node_id": node_id,
            "archive_dir": entry.dir.display().to_string(),
            "since": obj.get("at").cloned().unwrap_or(Value::Null),
        }));
    }
    out
}

/// Mark an archive directory's `deferred_remote` entry cleared once B4 destroys the remote slot.
pub fn mark_deferred_remote_cleared(archive_dir: &Path, now_ms: i64) -> Result<bool, String> {
    let _guard = archive_dir_lock(archive_dir);
    let rec_path = archive_dir.join("record.json");
    let raw = fs::read_to_string(&rec_path)
        .map_err(|e| format!("read {} failed: {e}", rec_path.display()))?;
    let mut doc: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {} failed: {e}", rec_path.display()))?;
    let iso = iso_utc(now_ms);
    let mut updated = false;
    if let Some(dr) = doc
        .pointer_mut("/retire/deferred_remote")
        .and_then(Value::as_object_mut)
    {
        dr.insert("cleared_at".into(), json!(iso));
        updated = true;
    }
    if let Some(dr) = doc
        .get_mut("deferred_remote")
        .and_then(Value::as_object_mut)
    {
        dr.insert("cleared_at".into(), json!(iso));
        updated = true;
    }
    if !updated {
        return Ok(false);
    }
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    let _ = write_verified(&rec_path, &bytes)?;
    Ok(true)
}

/// Update an existing archive directory's `record.json` with final retirement metadata and any
/// `deferred_remote` B4 pending-remote-cleanup marker (`slot-retire.mjs:394-397`, `P1-A`).
pub fn update_slot_archive_record(
    archive_dir: &Path,
    final_meta: Option<&Value>,
    deferred_remote: Option<&Value>,
) -> Result<(), String> {
    let _guard = archive_dir_lock(archive_dir);
    let rec_path = archive_dir.join("record.json");
    let raw = fs::read_to_string(&rec_path)
        .map_err(|e| format!("read {} failed: {e}", rec_path.display()))?;
    let mut doc: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse {} failed: {e}", rec_path.display()))?;
    let Some(obj) = doc.as_object_mut() else {
        return Err(format!(
            "archive record {} is not a JSON object",
            rec_path.display()
        ));
    };
    if let Some(f) = final_meta {
        obj.insert("final".into(), f.clone());
    }
    if let Some(dr) = deferred_remote {
        obj.insert("deferred_remote".into(), dr.clone());
        if let Some(retire_obj) = obj.get_mut("retire").and_then(Value::as_object_mut) {
            retire_obj.insert("deferred_remote".into(), dr.clone());
        }
    }
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    let _ = write_verified(&rec_path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_round_trip_redacts_secrets_and_lists_newest_first() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-archive-test-{}-{}",
            std::process::id(),
            vm2_panel::jscompat_local::now_ms()
        ));
        let _ = fs::create_dir_all(&tmp);
        let vm = json!({
            "id": "vm-arch-1",
            "name": "test-slot",
            "claude": { "email": "u@example.com", "access_token": "secret-tok" },
            "proxy": { "id": "px-1", "password": "pw" },
            "lifecycle": { "state": "retiring", "since": "2026-01-01T00:00:00Z" }
        });
        assert!(is_retiring(&vm));
        assert!(!is_quarantined(&vm));
        // P1-3: Missing expected credential must fail archive instead of silently advancing.
        let missing = archive_slot(
            &tmp,
            &tmp,
            &vm,
            vm.get("proxy"),
            &json!({ "actor": "admin", "source": "test" }),
            1_750_000_000_000,
        );
        assert!(
            missing
                .as_ref()
                .err()
                .is_some_and(|e| e.contains("archive_missing_credential")),
            "expected archive_missing_credential, got {missing:?}"
        );
        let cred_dir = tmp
            .join("vms")
            .join("vm-arch-1")
            .join("cli-home")
            .join(".claude");
        let _ = fs::create_dir_all(&cred_dir);
        fs::write(
            cred_dir.join("credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok-1"}}"#,
        )
        .unwrap();
        // P1-4: Normal `.credentials.json -> credentials.json` symlink MUST be accepted by preflight!
        #[cfg(unix)]
        std::os::unix::fs::symlink("credentials.json", cred_dir.join(".credentials.json")).unwrap();
        assert_eq!(slot_disk_credential_presence(&tmp, &vm), Ok(true));
        let res = archive_slot(
            &tmp,
            &tmp,
            &vm,
            vm.get("proxy"),
            &json!({ "actor": "admin", "source": "test" }),
            1_750_000_000_000,
        )
        .unwrap();
        assert!(res.dir.join("record.json").is_file());
        let listed = list_slot_archive_records(&slot_archive_root(&tmp), true, 10);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slot_id, "vm-arch-1");
        let rec0 = listed[0].record.as_ref().unwrap();
        assert_eq!(rec0["vm"]["claude"]["access_token"], json!("[redacted]"));
        assert_eq!(rec0["proxy"]["password"], json!("[redacted]"));
        // P1-D: Complete portable package export lives at `credential.pkg.json` matching Node schema!
        assert!(res.dir.join("credential.pkg.json").is_file());
        let pkg_on_disk: Value =
            serde_json::from_slice(&fs::read(res.dir.join("credential.pkg.json")).unwrap())
                .unwrap();
        assert_eq!(pkg_on_disk["type"], json!("vm2api-vm-package"));
        assert!(pkg_on_disk["credential"].is_object());

        // P1-D: Credential-free slot STILL writes complete portable export into `credential.pkg.json`.
        let free_vm = json!({ "id": "vm-free-1", "name": "empty" });
        let free_pkg =
            json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-free-1" } });
        let free_res = archive_slot_from_package(
            &tmp,
            &free_vm,
            &free_pkg,
            None,
            &json!({ "actor": "admin" }),
            false,
            1_750_000_000_001,
        )
        .unwrap();
        assert!(free_res.dir.join("credential.pkg.json").is_file());
        assert!(free_res.missing.contains(&"credential".to_owned()));
        assert!(free_res.missing.contains(&"fingerprint".to_owned()));

        // P1-4: Escaping `.credentials.json` symlink outside `.claude` MUST fail closed.
        #[cfg(unix)]
        {
            let outside = tmp.join("outside-secret.json");
            fs::write(&outside, r#"{"claudeAiOauth":{"accessToken":"leak"}}"#).unwrap();
            let esc_dir = tmp
                .join("vms")
                .join("vm-esc-1")
                .join("cli-home")
                .join(".claude");
            fs::create_dir_all(&esc_dir).unwrap();
            std::os::unix::fs::symlink(&outside, esc_dir.join(".credentials.json")).unwrap();
            let err =
                slot_disk_credential_presence(&tmp, &json!({ "id": "vm-esc-1" })).unwrap_err();
            assert!(
                err.contains("escapes slot directory"),
                "expected escaping symlink error, got: {err}"
            );
        }

        // P1-4: Malformed `credentials.json` and `codex-credentials.json` on sparse records MUST
        // fail closed (never silently treated as missing).
        let bad_claude_dir = tmp
            .join("vms")
            .join("vm-badcred-1")
            .join("cli-home")
            .join(".claude");
        fs::create_dir_all(&bad_claude_dir).unwrap();
        fs::write(bad_claude_dir.join("credentials.json"), b"{corrupt json").unwrap();
        let err =
            slot_disk_credential_presence(&tmp, &json!({ "id": "vm-badcred-1" })).unwrap_err();
        assert!(
            err.contains("credential_file_unreadable"),
            "expected credential_file_unreadable for credentials.json, got: {err}"
        );

        let bad_codex_dir = tmp.join("vms").join("vm-badcodex-1");
        fs::create_dir_all(&bad_codex_dir).unwrap();
        fs::write(bad_codex_dir.join("codex-credentials.json"), b"{bad codex").unwrap();
        let err =
            slot_disk_credential_presence(&tmp, &json!({ "id": "vm-badcodex-1" })).unwrap_err();
        assert!(
            err.contains("credential_file_unreadable"),
            "expected credential_file_unreadable for codex-credentials.json, got: {err}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn p1_4_prune_slot_archives_retains_pending_b4_records() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-prune-b4-r8-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_ts = 1_577_836_800_000i64;
        let pending = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-pending", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-pending" } }),
            None,
            &json!({
                "run_id": "run-pend",
                "deferred_remote": { "node_id": "node-1", "at": "2020-01-01T00:00:00Z" }
            }),
            false,
            old_ts,
        )
        .unwrap();
        let cleared = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-cleared", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-cleared" } }),
            None,
            &json!({
                "run_id": "run-clear",
                "deferred_remote": {
                    "node_id": "node-1",
                    "at": "2020-01-01T00:00:00Z",
                    "cleared_at": "2020-01-02T00:00:00Z"
                }
            }),
            false,
            old_ts,
        )
        .unwrap();

        let root = slot_archive_root(&tmp);
        // Round 9 P1-6 (N2): Corrupt/unreadable archive record MUST be preserved fail-closed even
        // when over-age AND over-budget, and the error MUST be surfaced!
        let corrupt = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-corrupt-rec", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-corrupt-rec" } }),
            None,
            &json!({ "run_id": "run-corrupt" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(corrupt.dir.join("record.json"), b"{corrupt json").unwrap();

        // Round 10 P1-4: Over-age & over-budget archives with:
        // (a) damaged/indeterminate `deferred_remote` (`{"deferred_remote":{"pending_network":{"id":"n"}}}` missing `node_id`), AND
        // (b) structurally invalid archive record (missing `retired_at`/`retired_at_ms`)
        // MUST BOTH be preserved untouched AND report errors in `PruneReport.skipped_errors`!
        let damaged_dr = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-damaged-dr", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-damaged-dr" } }),
            None,
            &json!({ "run_id": "run-dmg" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            damaged_dr.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-damaged-dr",
                "retired_at_ms": old_ts,
                "deferred_remote": { "pending_network": { "id": "n" } }
            }))
            .unwrap(),
        )
        .unwrap();

        let bad_struct = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-bad-struct", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-bad-struct" } }),
            None,
            &json!({ "run_id": "run-badstruct" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            bad_struct.dir.join("record.json"),
            serde_json::to_vec(&json!({ "slot_id": "vm-bad-struct" })).unwrap(),
        )
        .unwrap();

        // Round 11 P1-3:
        // (a) Missing `node_id` + `"cleared_at":"broken"` -> preserved untouched & flagged invalid!
        // (b) Arbitrary unparseable `"retired_at":"not-a-date"` -> preserved untouched & flagged invalid!
        let bad_cleared = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-bad-cleared", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-bad-cleared" } }),
            None,
            &json!({ "run_id": "run-badclear" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            bad_cleared.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-bad-cleared",
                "retired_at_ms": old_ts,
                "deferred_remote": { "cleared_at": "broken" }
            }))
            .unwrap(),
        )
        .unwrap();

        let bad_retired_at = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-bad-date", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-bad-date" } }),
            None,
            &json!({ "run_id": "run-baddate" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            bad_retired_at.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-bad-date",
                "retired_at": "not-a-date"
            }))
            .unwrap(),
        )
        .unwrap();

        let listed_before = list_slot_archive_records(&root, true, 0);
        let find_listed = |sid: &str| {
            listed_before
                .iter()
                .find(|e| e.slot_id == sid)
                .unwrap_or_else(|| panic!("missing listed entry {sid}"))
        };
        assert_eq!(
            find_listed("vm-bad-cleared")
                .record
                .as_ref()
                .unwrap_err()
                .code,
            "archive_deferred_remote_missing_node"
        );
        assert_eq!(
            find_listed("vm-bad-date").record.as_ref().unwrap_err().code,
            "archive_record_invalid_timestamp"
        );

        let now_ms = 1_800_000_000_000i64;
        let report = prune_slot_archives_checked(&root, now_ms, 1, 0);
        assert_eq!(
            report.removed, 1,
            "only cleared structurally valid archive may be pruned"
        );
        assert_eq!(report.skipped_pending, 1);
        assert_eq!(report.unlink_errors, 0);
        assert!(
            report.skipped_errors.len() >= 5,
            "P1-3/P1-4: corrupt JSON, damaged deferred_remote, missing ts, bad cleared_at, and unparseable retired_at must ALL be reported: {:?}",
            report.skipped_errors
        );
        // Round 11 P2-2: ZERO internal filesystem paths in `report.skipped_errors`!
        let tmp_str = tmp.to_string_lossy().to_string();
        for tok in &report.skipped_errors {
            assert!(
                !tok.contains(&tmp_str) && !tok.contains('/'),
                "Round 11 P2-2: skipped_errors token must not leak filesystem paths: {tok}"
            );
        }
        assert!(
            pending.dir.exists(),
            "P1-4: pending B4 archive must be retained through age & size pruning"
        );
        assert!(
            corrupt.dir.exists(),
            "P1-6/N2: corrupt/unreadable archive must be preserved fail-closed through pruning"
        );
        assert!(
            damaged_dr.dir.exists(),
            "Round 10 P1-4: damaged deferred_remote missing node_id must be preserved fail-closed"
        );
        assert!(
            bad_struct.dir.exists(),
            "Round 10 P1-4: structurally invalid archive record must be preserved fail-closed"
        );
        assert!(
            bad_cleared.dir.exists(),
            "Round 11 P1-3: missing node_id + cleared_at=broken must be preserved fail-closed"
        );
        assert!(
            bad_retired_at.dir.exists(),
            "Round 11 P1-3: unparseable retired_at='not-a-date' must be preserved fail-closed"
        );
        assert!(
            !cleared.dir.exists(),
            "cleared old archive should be pruned"
        );

        // Round 12 P1-1 & P1-2: Strict RFC3339/ISO timestamp validation (reject out-of-range
        // offsets `+99:99`, out-of-range hours `24:59:00Z`, impossible calendar dates like
        // `2026-02-30`, and non-ASCII UTF-8 strings like `"2026-01-01T12:3é"` with ZERO panic!)
        // WITH a valid `node_id` -> both listing flags `invalid: true` AND pruning preserves untouched!
        let bad_offset = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-r12-bad-offset", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-r12-bad-offset" } }),
            None,
            &json!({ "run_id": "run-r12-1" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            bad_offset.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-r12-bad-offset",
                "retired_at_ms": old_ts,
                "deferred_remote": {
                    "node_id": "node-1",
                    "cleared_at": "2026-01-01T00:00:00+99:99"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let bad_hour = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-r12-bad-hour", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-r12-bad-hour" } }),
            None,
            &json!({ "run_id": "run-r12-2" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            bad_hour.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-r12-bad-hour",
                "retired_at_ms": old_ts,
                "deferred_remote": {
                    "node_id": "node-1",
                    "cleared_at": "2026-01-01T24:59:00Z"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let non_ascii_retired = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-r12-nonascii-ret" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-r12-nonascii-ret" } }),
            None,
            &json!({ "run_id": "run-r12-3" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            non_ascii_retired.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-r12-nonascii-ret",
                "retired_at": "2026-01-01T12:3é"
            }))
            .unwrap(),
        )
        .unwrap();

        let non_ascii_cleared = archive_slot_from_package(
            &tmp,
            &json!({ "id": "vm-r12-nonascii-clr", "node_id": "node-1" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": "vm-r12-nonascii-clr" } }),
            None,
            &json!({ "run_id": "run-r12-4" }),
            false,
            old_ts,
        )
        .unwrap();
        fs::write(
            non_ascii_cleared.dir.join("record.json"),
            serde_json::to_vec(&json!({
                "slot_id": "vm-r12-nonascii-clr",
                "retired_at_ms": old_ts,
                "deferred_remote": {
                    "node_id": "node-1",
                    "cleared_at": "2026-01-01T12:3é"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let listed_r12 = list_slot_archive_records(&root, true, 0);
        let find_r12 = |sid: &str| {
            listed_r12
                .iter()
                .find(|e| e.slot_id == sid)
                .unwrap_or_else(|| panic!("missing listed entry {sid}"))
        };
        assert_eq!(
            find_r12("vm-r12-bad-offset")
                .record
                .as_ref()
                .unwrap_err()
                .code,
            "archive_deferred_remote_invalid_cleared_at"
        );
        assert_eq!(
            find_r12("vm-r12-bad-hour")
                .record
                .as_ref()
                .unwrap_err()
                .code,
            "archive_deferred_remote_invalid_cleared_at"
        );
        assert_eq!(
            find_r12("vm-r12-nonascii-ret")
                .record
                .as_ref()
                .unwrap_err()
                .code,
            "archive_record_invalid_timestamp"
        );
        assert_eq!(
            find_r12("vm-r12-nonascii-clr")
                .record
                .as_ref()
                .unwrap_err()
                .code,
            "archive_deferred_remote_invalid_cleared_at"
        );
        assert!(parse_valid_iso_ts("2026-02-30T00:00:00Z").is_none());
        assert!(parse_valid_iso_ts("2024-02-29T23:59:59+08:00").is_some());
        assert!(parse_valid_iso_ts("2025-02-29T00:00:00Z").is_none());

        let rep_r12 = prune_slot_archives_checked(&root, now_ms, 1, 0);
        assert_eq!(rep_r12.removed, 0);
        assert!(bad_offset.dir.exists());
        assert!(bad_hour.dir.exists());
        assert!(non_ascii_retired.dir.exists());
        assert!(non_ascii_cleared.dir.exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}
