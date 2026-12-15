//! Native `claude` store updater for the Custom Debian 13 shared store (`vm/claude-store-updater.mjs`):
//! layout, ELF64 / GLIBC ceiling check, Ed25519 light-manifest verification, the four shadow
//! canary gates, version locks, A/B `current`/`previous` symlinks, pruning, seed / upgrade /
//! rollback. The shadow probe runner and the optional `readelf` replacement are injected.
//!
//! Every result is the Node object shape (`{ ok, code?, error?, … }`) so the panel can pass it on.

use crate::js;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const MAX_SUPPORTED_GLIBC: [u64; 2] = [2, 41];
pub const DEFAULT_MAX_IDLE_PSS_MIB: f64 = 80.0;
pub const DEFAULT_WORKER_READY_TIMEOUT_MS: f64 = 3000.0;
pub const DEFAULT_RETAIN_VERSIONS: usize = 2;

/// `CRAG_CLAUDE_SEMVER_RE`: `^\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?$`.
pub fn is_claude_semver(v: &str) -> bool {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

fn fail(code: &str, error: String) -> Value {
    json!({ "ok": false, "code": code, "error": error })
}

/// `storePaths(storeRoot)`.
#[derive(Clone, Debug)]
pub struct StorePaths {
    pub root: PathBuf,
    pub claude_dir: PathBuf,
    pub versions_dir: PathBuf,
    pub staging_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub profiles_dir: PathBuf,
    pub manifests_dir: PathBuf,
    pub current_link: PathBuf,
    pub previous_link: PathBuf,
    pub state_file: PathBuf,
}

pub fn store_paths(store_root: &Path) -> StorePaths {
    let root = crate::fsx::resolve(store_root);
    let claude = root.join("claude");
    StorePaths {
        versions_dir: claude.join("versions"),
        staging_dir: claude.join("staging"),
        locks_dir: claude.join("locks"),
        profiles_dir: root.join("profiles"),
        manifests_dir: root.join("manifests"),
        current_link: claude.join("current"),
        previous_link: claude.join("previous"),
        state_file: claude.join("store-state.json"),
        claude_dir: claude,
        root,
    }
}

/// `ensureStoreLayout(storeRoot)`.
pub fn ensure_store_layout(store_root: &Path) -> std::io::Result<StorePaths> {
    let p = store_paths(store_root);
    for d in [
        &p.root,
        &p.claude_dir,
        &p.versions_dir,
        &p.staging_dir,
        &p.locks_dir,
        &p.profiles_dir,
        &p.manifests_dir,
    ] {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(d)?;
    }
    Ok(p)
}

/// `compareGlibcTuple(a, b)`.
pub fn compare_glibc(a: &[u64; 3], b: &[u64; 3]) -> std::cmp::Ordering {
    a.cmp(b)
}

/// `/GLIBC_(\d+)\.(\d+)(?:\.(\d+))?/g` (and with a trailing NUL for the raw scan).
fn parse_glibc(text: &[u8], nul_terminated: bool) -> Vec<[u64; 3]> {
    let mut out = Vec::new();
    let needle = b"GLIBC_";
    let mut i = 0;
    while i + needle.len() <= text.len() {
        if &text[i..i + needle.len()] != needle {
            i += 1;
            continue;
        }
        let mut j = i + needle.len();
        let num = |j: &mut usize| -> Option<u64> {
            let s = *j;
            while *j < text.len() && text[*j].is_ascii_digit() {
                *j += 1;
            }
            if *j == s {
                return None;
            }
            std::str::from_utf8(&text[s..*j])
                .ok()?
                .parse::<f64>()
                .ok()
                .map(|f| f as u64)
        };
        let Some(major) = num(&mut j) else {
            i += 1;
            continue;
        };
        if j >= text.len() || text[j] != b'.' {
            i += 1;
            continue;
        }
        j += 1;
        let Some(minor) = num(&mut j) else {
            i += 1;
            continue;
        };
        let mut patch = 0;
        let mut k = j;
        if k < text.len() && text[k] == b'.' {
            let mut kk = k + 1;
            if let Some(p) = num(&mut kk) {
                patch = p;
                k = kk;
            }
        }
        if nul_terminated {
            // Backtracking: `(?:\.(\d+))?\0` may also match without the patch.
            if k < text.len() && text[k] == 0 {
                out.push([major, minor, patch]);
                i = k + 1;
                continue;
            }
            if j < text.len() && text[j] == 0 {
                out.push([major, minor, 0]);
                i = j + 1;
                continue;
            }
            i += 1;
            continue;
        }
        out.push([major, minor, patch]);
        i = k;
    }
    out
}

fn fmt_glibc(t: &[u64; 3]) -> String {
    if t[2] != 0 {
        format!("{}.{}.{}", t[0], t[1], t[2])
    } else {
        format!("{}.{}", t[0], t[1])
    }
}

/// What `inspectGlibc(binaryPath, bytes)` returns: strings to scan or tuples.
pub enum GlibcItem {
    Text(String),
    Tuple([u64; 3]),
}

pub type InspectGlibc = dyn Fn(&Path, &[u8]) -> Option<Vec<GlibcItem>> + Send + Sync;

/// `inspectElfAndGlibc(binaryPath, { arch, maxGlibc, inspectGlibc })`. Without `inspect_glibc`
/// it runs `readelf -V` when the binary has section headers and falls back to the raw scan.
pub fn inspect_elf_and_glibc(
    path: &Path,
    arch: &str,
    max_glibc: [u64; 2],
    inspect: Option<&InspectGlibc>,
) -> Value {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return fail(
                "claude_binary_unreadable",
                format!("cannot read binary: {e}"),
            );
        }
    };
    let u16le = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
    if bytes.len() < 64
        || bytes[0..4] != [0x7f, b'E', b'L', b'F']
        || bytes[4] != 2
        || bytes[5] != 1
        || bytes[6] != 1
        || ![2, 3].contains(&u16le(16))
    {
        return fail(
            "claude_elf_invalid",
            "staged binary is not a valid Linux ELF64 executable".into(),
        );
    }
    let expected = if arch == "arm64" { 183 } else { 62 };
    let actual = u16le(18);
    if actual != expected {
        return fail(
            "claude_arch_mismatch",
            format!("ELF machine {actual} does not match {arch} ({expected})"),
        );
    }
    let mut versions: Vec<[u64; 3]> = Vec::new();
    if let Some(f) = inspect {
        for item in f(path, &bytes).unwrap_or_default() {
            match item {
                GlibcItem::Text(s) => versions.extend(parse_glibc(s.as_bytes(), false)),
                GlibcItem::Tuple(t) => versions.push(t),
            }
        }
    } else {
        let shoff = u64::from_le_bytes(bytes[40..48].try_into().unwrap_or([0; 8]));
        let shnum = u16le(60);
        let mut used = false;
        if shoff > 0 && shnum > 0 {
            if let Ok(out) = std::process::Command::new("readelf")
                .arg("-V")
                .arg(path)
                .output()
            {
                if out.status.success() {
                    versions = parse_glibc(&out.stdout, false);
                    used = true;
                }
            }
        }
        if !used {
            versions = parse_glibc(&bytes, true);
        }
    }
    let highest = versions.iter().copied().max_by(compare_glibc);
    let max3 = [max_glibc[0], max_glibc[1], 0];
    if let Some(h) = highest {
        if compare_glibc(&h, &max3).is_gt() {
            return json!({
                "ok": false,
                "code": "claude_glibc_incompatible",
                "error": format!("binary requires GLIBC_{}, exceeding Debian 13 ceiling GLIBC_{}", fmt_glibc(&h), fmt_glibc(&max3)),
                "maxGlibcDetected": fmt_glibc(&h),
            });
        }
    }
    json!({
        "ok": true,
        "sha256": hex::encode(Sha256::digest(&bytes)),
        "size": bytes.len(),
        "maxGlibcDetected": highest.map(|h| fmt_glibc(&h)),
    })
}

fn str_field(m: &Value, k: &str) -> String {
    match m.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) if !js::truthy(Some(v)) => String::new(),
        Some(v) => js::stringify(v),
    }
}

/// `verifyOfficialClaudeLightManifest(manifest, { issuerPublicKeyPem, expectedIssuerPublicKeyId, expectedArch })`.
pub fn verify_light_manifest(
    manifest: &Value,
    pem: Option<&str>,
    expected_issuer: Option<&str>,
    expected_arch: &str,
) -> Value {
    if !manifest.is_object() {
        return fail(
            "manifest_invalid",
            "official Claude light manifest must be an object".into(),
        );
    }
    let version = crate::host_id::js_trim(&str_field(manifest, "version")).to_string();
    if !is_claude_semver(&version) {
        return fail(
            "manifest_version_invalid",
            format!("invalid semver version: {version}"),
        );
    }
    let arch_raw = if js::truthy(manifest.get("arch")) {
        str_field(manifest, "arch")
    } else {
        expected_arch.to_string()
    };
    let arch = crate::host_id::js_trim(&arch_raw).to_string();
    if !["amd64", "arm64"].contains(&arch.as_str()) || arch != expected_arch {
        return fail(
            "manifest_arch_mismatch",
            format!("manifest arch {arch} does not match {expected_arch}"),
        );
    }
    let expected_rel = format!("claude-code-{version}/claude");
    let rel_raw = if js::truthy(manifest.get("path")) {
        str_field(manifest, "path")
    } else {
        expected_rel.clone()
    };
    let rel = crate::host_id::js_trim(&rel_raw).to_string();
    if rel != expected_rel {
        return fail(
            "manifest_path_invalid",
            format!("manifest path must be {expected_rel}"),
        );
    }
    let sha = crate::host_id::js_trim(&str_field(manifest, "sha256")).to_string();
    if !crate::subscription::is_digest(&sha) {
        return fail(
            "manifest_sha256_invalid",
            "manifest sha256 must be 64 lowercase hex chars".into(),
        );
    }
    let sig = manifest
        .get("signature")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let Some(sig) = sig else {
        return fail(
            "manifest_signature_missing",
            "light manifest Ed25519 signature is required".into(),
        );
    };
    let pem_ok = pem.is_some_and(|p| {
        let t = p.trim_end();
        t.starts_with("-----BEGIN PUBLIC KEY-----")
            && t.ends_with("-----END PUBLIC KEY-----")
            && t["-----BEGIN PUBLIC KEY-----".len()..t.len() - "-----END PUBLIC KEY-----".len()]
                .chars()
                .all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '+' | '/' | '=' | '\r' | '\n' | ' ' | '\t')
                })
            && p["-----BEGIN PUBLIC KEY-----".len()..].starts_with(|c: char| c.is_whitespace())
    });
    if !pem_ok {
        return fail(
            "issuer_pubkey_invalid",
            "issuer public key PEM is missing or malformed".into(),
        );
    }
    let Some(key) = crate::license::token::ed25519_from_pem(pem.unwrap_or("")) else {
        return fail(
            "issuer_pubkey_invalid",
            "issuer public key must be Ed25519".into(),
        );
    };
    let issuer_id = hex::encode(Sha256::digest(key.as_bytes()));
    if let Some(e) = expected_issuer.filter(|e| !e.is_empty()) {
        if issuer_id != e {
            return fail(
                "issuer_identity_mismatch",
                format!("issuer public key id {issuer_id} does not match expected {e}"),
            );
        }
    }
    let Ok(sig_bytes) = crate::license::token::decode_license_bytes(sig, Some(64)) else {
        return fail(
            "manifest_signature_invalid",
            "signature is not valid unpadded base64url(64)".into(),
        );
    };
    let payload = json!({ "product": "crag-v2", "arch": arch, "version": version, "path": rel, "sha256": sha });
    let mut msg = b"CRAG-OFFICIAL-CLAUDE-V1\0".to_vec();
    msg.extend_from_slice(js::stringify(&payload).as_bytes());
    let ok = ed25519_dalek::Signature::from_slice(&sig_bytes)
        .ok()
        .is_some_and(|s| ed25519_dalek::Verifier::verify(&key, &msg, &s).is_ok());
    if !ok {
        return fail(
            "manifest_signature_invalid",
            "Ed25519 signature verification failed".into(),
        );
    }
    json!({ "ok": true, "version": version, "arch": arch, "path": rel, "sha256": sha, "issuerPublicKeyId": issuer_id })
}

fn nonempty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| !crate::host_id::js_trim(s).is_empty())
}

fn finite_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// `validateShadowCanaryResult(report, { expectedSha256, maxIdlePssMib, workerReadyTimeoutMs })`.
pub fn validate_shadow_canary(
    report: &Value,
    expected_sha: &str,
    max_pss: f64,
    ready_timeout: f64,
) -> Value {
    if !report.is_object() {
        return json!({ "ok": false, "code": "shadow_canary_failed", "failedGates": ["probe_result_missing"] });
    }
    let mut failed: Vec<&str> = Vec::new();
    let p = report.get("wireProfile").filter(|p| p.is_object());
    let profile_ok = p.is_some_and(|p| {
        p.get("schema_version").and_then(Value::as_f64) == Some(2.0)
            && p.get("probe_mode").and_then(Value::as_str) == Some("tui")
            && p.get("elf_sha256").and_then(Value::as_str) == Some(expected_sha)
            && nonempty_str(p.get("claude_version"))
            && nonempty_str(p.get("user_agent"))
            && nonempty_str(p.get("anthropic_version"))
            && p.get("header_order")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            && p.get("anthropic_beta")
                .and_then(|b| b.get("default"))
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| x.as_str() == Some("oauth-2025-04-20")))
            && nonempty_str(p.get("billing_header").and_then(|b| b.get("prefix")))
            && nonempty_str(
                p.get("billing_header")
                    .and_then(|b| b.get("cc_version_base")),
            )
            && p.get("tui_system_template")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
    });
    if !profile_ok {
        failed.push("gate1_wire_profile_invalid");
    }
    let ready_ms = finite_num(report.get("workerReadyMs"));
    if !(report.get("workerReady") == Some(&Value::Bool(true))
        && ready_ms.is_some_and(|m| m >= 0.0 && m <= ready_timeout))
    {
        failed.push("gate2_worker_ready_failed");
    }
    let cch = report
        .get("cchObserved")
        .and_then(Value::as_str)
        .map(|s| crate::host_id::js_trim(s).to_string())
        .unwrap_or_default();
    let t = |k: &str| report.get(k) == Some(&Value::Bool(true));
    if !(t("sseOk")
        && t("abortOk")
        && t("cchReplaced")
        && !cch.is_empty()
        && cch != "00000"
        && !cch.contains("cch=00000"))
    {
        failed.push("gate3_sse_abort_cch_failed");
    }
    let pss = finite_num(report.get("idlePssMib"));
    if !(t("managedSettingsActive")
        && t("autoUpdatesDisabled")
        && t("selfProbeConflictFree")
        && pss.is_some_and(|p| p > 0.0 && p <= max_pss))
    {
        failed.push("gate4_managed_settings_or_pss_failed");
    }
    if !failed.is_empty() {
        return json!({
            "ok": false,
            "code": "shadow_canary_failed",
            "failedGates": failed,
            "error": format!("shadow canary failed closed on gates: {}", failed.join(", ")),
        });
    }
    json!({ "ok": true, "failedGates": [] })
}

fn iso_now() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    crate::shop::iso_millis(ms)
}

fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    crate::env::Rng::fill(&crate::env::OsRng, &mut b);
    hex::encode(b)
}

/// `acquireVersionLock(storeRoot, version, { pid })`.
pub fn acquire_version_lock(store_root: &Path, version: &str, pid: u32) -> Result<PathBuf, String> {
    if !is_claude_semver(version) {
        return Err(format!("invalid version for lock: {version}"));
    }
    let p = ensure_store_layout(store_root).map_err(|e| e.to_string())?;
    let lock = p.locks_dir.join(format!("{version}.{pid}.lock"));
    let body = format!(
        "{}\n",
        js::stringify(&json!({ "version": version, "pid": pid, "acquired_at": iso_now() }))
    );
    let tmp = PathBuf::from(format!("{}.tmp.{}", lock.display(), rand_hex(4)));
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &lock).map_err(|e| e.to_string())?;
    Ok(lock)
}

/// `releaseVersionLock(lockFile)`.
pub fn release_version_lock(lock: &Path) {
    let _ = std::fs::remove_file(lock);
}

/// `defaultIsProcessAlive(pid)`.
pub fn process_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks existence/permission.
    let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `listActiveLockedVersions(storeRoot, { isProcessAlive })` (stale or broken locks are removed).
pub fn list_active_locked_versions(store_root: &Path, alive: &dyn Fn(i64) -> bool) -> Vec<String> {
    let p = store_paths(store_root);
    let mut active: Vec<String> = Vec::new();
    let Ok(rd) = std::fs::read_dir(&p.locks_dir) else {
        return active;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if !name.ends_with(".lock") {
            continue;
        }
        let full = p.locks_dir.join(&name);
        let parsed = std::fs::read_to_string(&full)
            .ok()
            .and_then(|t| js::parse(&t));
        match parsed {
            Some(v) => {
                let pid = match v.get("pid") {
                    Some(Value::Number(n)) => n.as_f64().map(|f| f as i64).unwrap_or(-1),
                    Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(-1),
                    _ => -1,
                };
                let version = v
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if is_claude_semver(&version) && alive(pid) {
                    if !active.contains(&version) {
                        active.push(version);
                    }
                } else {
                    let _ = std::fs::remove_file(&full);
                }
            }
            None => {
                let _ = std::fs::remove_file(&full);
            }
        }
    }
    active
}

/// `readSymlinkVersion(linkPath)`: `versions/<semver>/claude`.
fn read_symlink_version(link: &Path) -> Option<String> {
    let raw = std::fs::read_link(link).ok()?;
    let s = raw.to_string_lossy().replace('\\', "/");
    let v = s.strip_prefix("versions/")?.strip_suffix("/claude")?;
    is_claude_semver(v).then(|| v.to_string())
}

fn atomic_replace_symlink(link: &Path, target: &str) -> std::io::Result<()> {
    let dir = link.parent().unwrap_or(Path::new("/"));
    let base = link
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{base}.next.{}", rand_hex(6)));
    let r = std::os::unix::fs::symlink(target, &tmp).and_then(|_| std::fs::rename(&tmp, link));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// `writeJsonAtomic(filePath, value, { mode })`: `JSON.stringify(value, null, 2) + "\n"`.
fn write_json_atomic(file: &Path, value: &Value, mode: u32) -> std::io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let name = file
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.tmp.{}", rand_hex(6)));
    std::fs::write(&tmp, format!("{}\n", pretty2(value)))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, file)
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty2(v: &Value) -> String {
    fn go(v: &Value, ind: usize, out: &mut String) {
        let pad = |n: usize| " ".repeat(n);
        match v {
            Value::Array(a) if !a.is_empty() => {
                out.push_str("[\n");
                for (i, x) in a.iter().enumerate() {
                    out.push_str(&pad(ind + 2));
                    go(x, ind + 2, out);
                    if i + 1 < a.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad(ind));
                out.push(']');
            }
            Value::Object(m) if !m.is_empty() => {
                out.push_str("{\n");
                for (i, (k, x)) in m.iter().enumerate() {
                    out.push_str(&pad(ind + 2));
                    js::write_string(out, k);
                    out.push_str(": ");
                    go(x, ind + 2, out);
                    if i + 1 < m.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad(ind));
                out.push('}');
            }
            other => out.push_str(&js::stringify(other)),
        }
    }
    let mut s = String::new();
    go(v, 0, &mut s);
    s
}

fn read_store_state(store_root: &Path) -> Value {
    let p = store_paths(store_root);
    std::fs::read_to_string(&p.state_file)
        .ok()
        .and_then(|t| js::parse(&t))
        .unwrap_or_else(|| json!({ "current": read_symlink_version(&p.current_link), "previous": read_symlink_version(&p.previous_link), "history": [] }))
}

/// `atomicSwitchCurrent(storeRoot, nextVersion)`.
pub fn atomic_switch_current(store_root: &Path, next: &str) -> Value {
    if !is_claude_semver(next) {
        return fail("invalid_version", format!("invalid version: {next}"));
    }
    let p = match ensure_store_layout(store_root) {
        Ok(p) => p,
        Err(e) => return fail("store_unavailable", e.to_string()),
    };
    let target_rel = format!("versions/{next}/claude");
    let target_abs = p.claude_dir.join(&target_rel);
    if !target_abs.exists() {
        return fail(
            "target_version_missing",
            format!("target version binary missing: {}", target_abs.display()),
        );
    }
    let prev = read_symlink_version(&p.current_link);
    let r: std::io::Result<Value> = (|| {
        if let Some(pv) = prev.as_deref().filter(|pv| *pv != next) {
            atomic_replace_symlink(&p.previous_link, &format!("versions/{pv}/claude"))?;
        }
        atomic_replace_symlink(&p.current_link, &target_rel)?;
        let state = read_store_state(store_root);
        let history: Vec<Value> = state
            .get("history")
            .and_then(Value::as_array)
            .map(|h| h[h.len().saturating_sub(19)..].to_vec())
            .unwrap_or_default();
        let now = iso_now();
        let previous = match prev.as_deref() {
            Some(pv) if pv != next => Value::String(pv.into()),
            _ => state
                .get("previous")
                .filter(|v| js::truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
        };
        let mut h = history;
        h.push(json!({ "action": "switch", "from": prev, "to": next, "at": now }));
        let next_state =
            json!({ "current": next, "previous": previous, "updated_at": now, "history": h });
        write_json_atomic(&p.state_file, &next_state, 0o644)?;
        Ok(json!({
            "ok": true,
            "fromVersion": prev,
            "toVersion": next,
            "currentTarget": target_rel,
            "previousTarget": previous.as_str().map(|v| format!("versions/{v}/claude")),
        }))
    })();
    r.unwrap_or_else(|e| fail("store_switch_failed", e.to_string()))
}

/// `pruneUnusedVersions(storeRoot, { retainCount, isProcessAlive })`.
pub fn prune_unused_versions(
    store_root: &Path,
    retain: usize,
    alive: &dyn Fn(i64) -> bool,
) -> Value {
    let p = store_paths(store_root);
    if !p.versions_dir.exists() {
        return json!({ "removed": [], "kept": [] });
    }
    let current = read_symlink_version(&p.current_link);
    let previous = read_symlink_version(&p.previous_link);
    let locked = list_active_locked_versions(store_root, alive);
    let mut versions: Vec<(String, PathBuf, f64)> = std::fs::read_dir(&p.versions_dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !is_claude_semver(&name) {
                        return None;
                    }
                    let md = std::fs::metadata(e.path()).ok()?;
                    let mtime = md
                        .modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    Some((name, e.path(), mtime))
                })
                .collect()
        })
        .unwrap_or_default();
    versions.sort_by(|a, b| b.2.total_cmp(&a.2));
    let mut protected: Vec<String> = locked.clone();
    protected.extend(current.clone());
    protected.extend(previous.clone());
    let extra = retain.saturating_sub(
        usize::from(current.is_some())
            + usize::from(
                previous
                    .as_ref()
                    .is_some_and(|pv| Some(pv) != current.as_ref()),
            ),
    );
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    let mut non_protected_kept = 0;
    for (v, dir, _) in versions {
        if protected.contains(&v) {
            kept.push(v);
            continue;
        }
        if non_protected_kept < extra {
            non_protected_kept += 1;
            kept.push(v);
            continue;
        }
        let bin = dir.join("claude");
        if bin.exists() {
            let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o600));
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(v),
            Err(_) => kept.push(v),
        }
    }
    json!({ "removed": removed, "kept": kept, "locked": locked })
}

fn install_binary_read_only(src: &Path, dest: &Path) -> std::io::Result<()> {
    let dir = dest.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".claude.tmp.{}", rand_hex(6)));
    let r = std::fs::copy(src, &tmp)
        .and_then(|_| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555)))
        .and_then(|_| std::fs::rename(&tmp, dest))
        .and_then(|_| std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o555)));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Inputs shared by seed and upgrade.
pub struct StoreRelease<'a> {
    pub store_root: &'a Path,
    pub source_binary: &'a Path,
    pub manifest: &'a Value,
    pub issuer_pem: Option<&'a str>,
    pub expected_issuer_id: Option<&'a str>,
    pub arch: &'a str,
    pub inspect_glibc: Option<&'a InspectGlibc>,
}

fn signed_manifest_json(check: &Value, signature: &Value) -> Value {
    json!({
        "product": "crag-v2",
        "arch": check["arch"],
        "version": check["version"],
        "path": check["path"],
        "sha256": check["sha256"],
        "signature": signature,
        "issuer_public_key_id": check["issuerPublicKeyId"],
    })
}

/// `seedInitialClaudeVersion({...})`.
pub fn seed_initial_claude_version(
    r: &StoreRelease<'_>,
    version: &str,
    wire_profile: Option<&Value>,
) -> Value {
    let p = match ensure_store_layout(r.store_root) {
        Ok(p) => p,
        Err(e) => return fail("store_unavailable", e.to_string()),
    };
    let mut m = r.manifest.as_object().cloned().unwrap_or_default();
    if !js::truthy(m.get("version")) {
        m.insert("version".into(), json!(version));
    }
    if !js::truthy(m.get("arch")) {
        m.insert("arch".into(), json!(r.arch));
    }
    let check = verify_light_manifest(
        &Value::Object(m),
        r.issuer_pem,
        r.expected_issuer_id,
        r.arch,
    );
    if check["ok"] != json!(true) {
        return check;
    }
    let elf = inspect_elf_and_glibc(
        r.source_binary,
        r.arch,
        MAX_SUPPORTED_GLIBC,
        r.inspect_glibc,
    );
    if elf["ok"] != json!(true) {
        return elf;
    }
    if elf["sha256"] != check["sha256"] {
        return fail(
            "claude_sha256_mismatch",
            format!(
                "binary SHA-256 {} does not match signed manifest {}",
                elf["sha256"].as_str().unwrap_or(""),
                check["sha256"].as_str().unwrap_or("")
            ),
        );
    }
    let ver = check["version"].as_str().unwrap_or("").to_string();
    let dest = p.versions_dir.join(&ver).join("claude");
    let r2: std::io::Result<Value> = (|| {
        install_binary_read_only(r.source_binary, &dest)?;
        write_json_atomic(
            &p.manifests_dir
                .join(format!("claude-official-{ver}.sig.json")),
            &signed_manifest_json(&check, r.manifest.get("signature").unwrap_or(&Value::Null)),
            0o444,
        )?;
        let mut profile_path = Value::Null;
        if let Some(wp) = wire_profile.filter(|w| w.is_object() || w.is_array()) {
            let pp = p
                .profiles_dir
                .join(format!("{}.json", check["sha256"].as_str().unwrap_or("")));
            write_json_atomic(&pp, wp, 0o444)?;
            profile_path = json!(pp.to_string_lossy());
        }
        Ok(profile_path)
    })();
    let profile_path = match r2 {
        Ok(pp) => pp,
        Err(e) => return fail("store_write_failed", e.to_string()),
    };
    let switched = atomic_switch_current(r.store_root, &ver);
    if switched["ok"] != json!(true) {
        return switched;
    }
    json!({
        "ok": true,
        "version": ver,
        "sha256": check["sha256"],
        "binaryPath": dest.to_string_lossy(),
        "profilePath": profile_path,
        "currentTarget": switched["currentTarget"],
        "maxGlibcDetected": elf["maxGlibcDetected"],
    })
}

/// Upgrade limits.
pub struct UpgradeOpts<'a> {
    pub max_idle_pss_mib: f64,
    pub worker_ready_timeout_ms: f64,
    pub retain_versions: usize,
    pub is_process_alive: &'a dyn Fn(i64) -> bool,
}

/// `upgradeClaudeStore({...})`: stage → ELF/GLIBC → sha256 → shadow probe (4 gates) → install,
/// profile, signed manifest → switch → prune. The staging directory is always removed.
pub async fn upgrade_claude_store<F, Fut>(
    r: &StoreRelease<'_>,
    probe: Option<F>,
    o: &UpgradeOpts<'_>,
) -> Value
where
    F: FnOnce(Value) -> Fut,
    Fut: Future<Output = Result<Value, String>>,
{
    let Some(probe) = probe else {
        return fail(
            "shadow_probe_runner_required",
            "upgradeClaudeStore requires a fail-closed runShadowProbe runner".into(),
        );
    };
    let p = match ensure_store_layout(r.store_root) {
        Ok(p) => p,
        Err(e) => return fail("store_unavailable", e.to_string()),
    };
    let check = verify_light_manifest(r.manifest, r.issuer_pem, r.expected_issuer_id, r.arch);
    if check["ok"] != json!(true) {
        return check;
    }
    let ver = check["version"].as_str().unwrap_or("").to_string();
    let stage = p.staging_dir.join(format!("{ver}-{}", rand_hex(3)));
    if let Err(e) = std::fs::create_dir(&stage) {
        return fail("store_unavailable", e.to_string());
    }
    let staged = stage.join("claude");
    let out = async {
        if let Err(e) = std::fs::copy(r.source_binary, &staged).and_then(|_| std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o555))) {
            return fail("claude_binary_unreadable", format!("cannot stage binary: {e}"));
        }
        let elf = inspect_elf_and_glibc(&staged, r.arch, MAX_SUPPORTED_GLIBC, r.inspect_glibc);
        if elf["ok"] != json!(true) {
            return elf;
        }
        if elf["sha256"] != check["sha256"] {
            return fail(
                "claude_sha256_mismatch",
                format!("staged binary SHA-256 {} does not match signed manifest {}", elf["sha256"].as_str().unwrap_or(""), check["sha256"].as_str().unwrap_or("")),
            );
        }
        let report = match probe(json!({
            "binaryPath": staged.to_string_lossy(),
            "version": ver,
            "sha256": check["sha256"],
            "arch": r.arch,
            "storeRoot": p.root.to_string_lossy(),
        }))
        .await
        {
            Ok(r) => r,
            Err(e) => {
                return json!({ "ok": false, "code": "shadow_canary_failed", "failedGates": ["probe_execution_error"], "error": format!("shadow canary execution threw: {e}") })
            }
        };
        let gate = validate_shadow_canary(&report, check["sha256"].as_str().unwrap_or(""), o.max_idle_pss_mib, o.worker_ready_timeout_ms);
        if gate["ok"] != json!(true) {
            return gate;
        }
        let dest = p.versions_dir.join(&ver).join("claude");
        let profile_path = p.profiles_dir.join(format!("{}.json", check["sha256"].as_str().unwrap_or("")));
        let manifest_path = p.manifests_dir.join(format!("claude-official-{ver}.sig.json"));
        let w: std::io::Result<()> = (|| {
            install_binary_read_only(&staged, &dest)?;
            write_json_atomic(&profile_path, report.get("wireProfile").unwrap_or(&Value::Null), 0o444)?;
            write_json_atomic(&manifest_path, &signed_manifest_json(&check, r.manifest.get("signature").unwrap_or(&Value::Null)), 0o444)
        })();
        if let Err(e) = w {
            return fail("store_write_failed", e.to_string());
        }
        let switched = atomic_switch_current(r.store_root, &ver);
        if switched["ok"] != json!(true) {
            return switched;
        }
        let pruned = prune_unused_versions(r.store_root, o.retain_versions, o.is_process_alive);
        json!({
            "ok": true,
            "version": ver,
            "fromVersion": switched["fromVersion"],
            "toVersion": switched["toVersion"],
            "sha256": check["sha256"],
            "binaryPath": dest.to_string_lossy(),
            "profilePath": profile_path.to_string_lossy(),
            "manifestPath": manifest_path.to_string_lossy(),
            "currentTarget": switched["currentTarget"],
            "previousTarget": switched["previousTarget"],
            "pruned": pruned,
            "requiresDrainRestart": true,
        })
    }
    .await;
    if staged.exists() {
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::remove_dir_all(&stage);
    out
}

/// `validateReadOnlyNoFollowPath(target, allowedPrefix, { requireExecutable, requireNotWritable })`.
pub fn validate_read_only_no_follow(
    target: &Path,
    prefix: &Path,
    require_exec: bool,
    require_not_writable: bool,
) -> Value {
    let real_prefix = match std::fs::symlink_metadata(prefix) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => match std::fs::canonicalize(prefix) {
            Ok(r) => r,
            Err(_) => {
                return fail(
                    "shared_store_prefix_missing",
                    "store prefix directory is missing".into(),
                );
            }
        },
        Ok(_) => {
            return fail(
                "shared_store_prefix_invalid",
                "store prefix must be a real directory".into(),
            );
        }
        Err(_) => {
            return fail(
                "shared_store_prefix_missing",
                "store prefix directory is missing".into(),
            );
        }
    };
    let resolved = crate::fsx::resolve(target);
    let Ok(rel) = resolved.strip_prefix(&real_prefix) else {
        return fail(
            "shared_store_path_escape",
            format!(
                "target path escapes read-only store whitelist: {}",
                target.display()
            ),
        );
    };
    let parts: Vec<String> = rel
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        return fail(
            "shared_store_path_escape",
            format!(
                "target path escapes read-only store whitelist: {}",
                target.display()
            ),
        );
    }
    let mut current = real_prefix.clone();
    for (i, part) in parts.iter().enumerate() {
        current.push(part);
        let Ok(st) = std::fs::symlink_metadata(&current) else {
            return fail(
                "shared_store_target_missing",
                format!("missing store path: {}", current.display()),
            );
        };
        if st.file_type().is_symlink() {
            return fail(
                "shared_store_symlink_rejected",
                format!(
                    "symlink rejected inside read-only store path: {}",
                    current.display()
                ),
            );
        }
        let last = i + 1 == parts.len();
        if !last && !st.is_dir() {
            return fail(
                "shared_store_path_invalid",
                format!("expected directory component: {}", current.display()),
            );
        }
        if last {
            if !st.is_file() {
                return fail(
                    "shared_store_path_invalid",
                    format!("target must be a regular file: {}", current.display()),
                );
            }
            let mode = st.permissions().mode();
            if require_exec && mode & 0o111 == 0 {
                return fail(
                    "shared_store_not_executable",
                    format!(
                        "shared store binary is missing executable permission: {}",
                        current.display()
                    ),
                );
            }
            if require_not_writable && mode & 0o222 != 0 {
                return fail(
                    "shared_store_writable_rejected",
                    format!(
                        "shared store binary must be read-only (non-writable): {}",
                        current.display()
                    ),
                );
            }
        }
    }
    match crate::fsx::open_read_nofollow(&current) {
        Ok(f) => match f.metadata() {
            Ok(m) if m.is_file() => json!({ "ok": true, "path": current.to_string_lossy() }),
            _ => fail(
                "shared_store_path_invalid",
                "opened target is not a regular file".into(),
            ),
        },
        Err(e) => fail(
            if e.raw_os_error() == Some(libc::ELOOP) {
                "shared_store_symlink_rejected"
            } else {
                "shared_store_open_failed"
            },
            format!("O_NOFOLLOW open failed: {e}"),
        ),
    }
}

/// `rollbackClaudeStore(storeRoot, { requireReadOnly })`.
pub fn rollback_claude_store(store_root: &Path, require_read_only: bool) -> Value {
    let p = store_paths(store_root);
    let current = read_symlink_version(&p.current_link);
    let Some(previous) = read_symlink_version(&p.previous_link) else {
        return fail(
            "rollback_previous_missing",
            "no previous Claude version recorded for rollback".into(),
        );
    };
    let target = p.versions_dir.join(&previous).join("claude");
    let check = validate_read_only_no_follow(&target, &p.versions_dir, true, require_read_only);
    if check["ok"] != json!(true) {
        return fail(
            check["code"].as_str().unwrap_or(""),
            format!(
                "rollback target invalid: {}",
                check["error"].as_str().unwrap_or("")
            ),
        );
    }
    let switched = atomic_switch_current(store_root, &previous);
    if switched["ok"] != json!(true) {
        return switched;
    }
    let sha = std::fs::read(&target)
        .map(|b| hex::encode(Sha256::digest(&b)))
        .unwrap_or_default();
    json!({
        "ok": true,
        "rolledBackFrom": current,
        "activeVersion": previous,
        "sha256": sha,
        "currentTarget": switched["currentTarget"],
        "previousTarget": switched["previousTarget"],
        "requiresDrainRestart": true,
    })
}
