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
    crate::jscompat_local::iso_from_ms(ms)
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

/// Inspect actual credential files on disk for `vm` (`vms/<id>/cli-home/.claude/.credentials.json`,
/// `.slot-credentials.json`, `home/.claude/.credentials.json`, `codex/auth.json`, `data/codex-auth/<id>/auth.json`).
///
/// P1-D: Never swallows unreadable/corrupt credential files as `None` — returns `Err` when a
/// credential file exists on disk but cannot be read or parsed as non-empty JSON/text, and returns
/// `Ok(true)` when a readable credential file exists on disk even if VM metadata lacks an email.
pub fn slot_disk_credential_presence(project_root: &Path, vm: &Value) -> Result<bool, String> {
    let Some(id) = vm
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };
    let candidates = [
        project_root
            .join("vms")
            .join(id)
            .join("cli-home")
            .join(".claude")
            .join(".credentials.json"),
        project_root
            .join("vms")
            .join(id)
            .join("cli-home")
            .join(".claude")
            .join(".slot-credentials.json"),
        project_root
            .join("vms")
            .join(id)
            .join("home")
            .join(".claude")
            .join(".credentials.json"),
        project_root
            .join("vms")
            .join(id)
            .join("codex")
            .join("auth.json"),
        project_root
            .join("data")
            .join("codex-auth")
            .join(id)
            .join("auth.json"),
    ];
    let mut found = false;
    for path in &candidates {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "credential_file_unreadable: stat {} failed: {e}",
                    path.display()
                ));
            }
            Ok(meta) => {
                if !meta.is_file() {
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
                if raw.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                if path.extension().and_then(|s| s.to_str()) == Some("json")
                    && serde_json::from_slice::<Value>(&raw).is_err()
                {
                    return Err(format!(
                        "credential_file_unreadable: invalid JSON in {}",
                        path.display()
                    ));
                }
                found = true;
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
    let claude_cred = project_root
        .join("vms")
        .join(id)
        .join("cli-home")
        .join(".claude")
        .join(".credentials.json");
    let codex_cred = project_root
        .join("vms")
        .join(id)
        .join("codex")
        .join("auth.json");
    let cred_val = if claude_cred.is_file() {
        let raw =
            fs::read(&claude_cred).map_err(|e| format!("read {}: {e}", claude_cred.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&raw).to_string()))
    } else if codex_cred.is_file() {
        let raw =
            fs::read(&codex_cred).map_err(|e| format!("read {}: {e}", codex_cred.display()))?;
        serde_json::from_slice::<Value>(&raw)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&raw).to_string()))
    } else {
        Value::Null
    };
    let pkg = json!({
        "type": "vm2api-vm-package",
        "version": 2,
        "vm": redact_value(vm),
        "credential": cred_val,
    });
    let disk_has_cred = slot_disk_credential_presence(project_root, vm)?;
    let expect_cred = slot_expects_credential(vm) || disk_has_cred;
    archive_slot_from_package(data_dir, vm, &pkg, proxy, retire_meta, expect_cred, now_ms)
}

/// One parsed entry from `<data_dir>/archive/slots/`.
#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub slot_id: String,
    pub at_ms: i64,
    pub dir: PathBuf,
    pub record: Value,
    pub bytes: u64,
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
            let record = fs::read_to_string(&rec_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or_else(|| json!({ "slot_id": slot_id }));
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
    let all = list_slot_archive_records(root, true, 0);
    let total_bytes: u64 = all.iter().map(|e| e.bytes).sum();
    json!({
        "count": all.len(),
        "bytes": total_bytes,
        "max_bytes": DEFAULT_ARCHIVE_MAX_BYTES,
        "max_age_days": DEFAULT_ARCHIVE_MAX_AGE_DAYS,
    })
}

/// Prune archive directories older than `max_age_days` or exceeding `max_bytes`.
pub fn prune_slot_archives(
    root: &Path,
    now_ms: i64,
    max_age_days: u64,
    max_bytes: u64,
) -> (usize, u64) {
    let cutoff = now_ms.saturating_sub((max_age_days as i64) * 86_400 * 1000);
    let mut entries = list_slot_archive_records(root, false, 0); // oldest first
    let mut removed = 0usize;
    let mut freed = 0u64;
    let mut remaining_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    for entry in entries.drain(..) {
        if entry.at_ms < cutoff || remaining_bytes > max_bytes {
            if fs::remove_dir_all(&entry.dir).is_ok() {
                removed += 1;
                freed += entry.bytes;
                remaining_bytes = remaining_bytes.saturating_sub(entry.bytes);
            }
        }
    }
    (removed, freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_round_trip_redacts_secrets_and_lists_newest_first() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-archive-test-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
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
            cred_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok-1"}}"#,
        )
        .unwrap();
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
        assert_eq!(
            listed[0].record["vm"]["claude"]["access_token"],
            json!("[redacted]")
        );
        assert_eq!(listed[0].record["proxy"]["password"], json!("[redacted]"));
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

        // P1-D: Corrupt/unreadable credential file on disk MUST fail hard (never swallowed as None).
        let bad_dir = tmp
            .join("vms")
            .join("vm-badcred-1")
            .join("cli-home")
            .join(".claude");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join(".credentials.json"), b"{corrupt json").unwrap();
        let bad_vm = json!({ "id": "vm-badcred-1" });
        let err = slot_disk_credential_presence(&tmp, &bad_vm).unwrap_err();
        assert!(
            err.contains("credential_file_unreadable"),
            "expected credential_file_unreadable, got: {err}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
