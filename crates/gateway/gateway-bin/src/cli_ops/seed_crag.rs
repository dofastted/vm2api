//! Native port of `legacy/scripts/seed-crag.mjs` (`seedCragFactory`).
//!
//! Seeds or safely same-issuer-upgrades the host's CRAG v2 kernel package tree and optional
//! custom-OS shared store without invoking Node during container startup.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use vm2_crag::fsx::{open_read_nofollow, resolve};
use vm2_crag::kernel_catalog::CRAG_PINNED_RELEASES;
use vm2_crag::package::{
    DigestCache, PackageEnv, VerifiedTree, VerifyOpts, docker_platform_arch, normalize_crag_arch,
    resolve_manifest_claude_path, verify_crag_v2_tree,
};
use vm2_crag::store_updater::is_claude_semver;
use vm2_panel::handlers::release::{compare_semver, normalize_version};

const MAX_CACHED_RELEASES: usize = 6;
const DEFAULT_STORE_CRAG_RETAIN: usize = 3;
const CRAG_V2_ENTRY: &str = "crag-v2";
const CRAG_V2_RELEASE_ASSET: &str = "crag-v2-linux-amd64.tar.gz";

pub fn run(args: &[String]) -> i32 {
    let raw_root = args
        .first()
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| {
            std::env::var("KIN_PROJECT_ROOT")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "/opt/vm2api".to_string());
    let raw_image_root = args
        .get(1)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "/opt/vm2api/image-crag".to_string());

    let root = resolve(Path::new(&raw_root));
    let image_root = resolve(Path::new(&raw_image_root));

    match seed_crag_factory(&root, &image_root, &crag_v2_arch()) {
        Ok(result) => {
            println!("{result}");
            0
        }
        Err(err) => {
            eprintln!("CRAG factory initialization failed: {err}");
            1
        }
    }
}

fn crag_v2_arch() -> String {
    let ddp = std::env::var("DOCKER_DEFAULT_PLATFORM").unwrap_or_default();
    let slot_arch = docker_platform_arch(&ddp);
    if !slot_arch.is_empty() {
        return slot_arch;
    }
    normalize_crag_arch(std::env::consts::ARCH)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(hex_encode(&Sha256::digest(&bytes)))
}

fn files_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ba), Ok(bb)) = (fs::read(a), fs::read(b)) else {
        return false;
    };
    ba == bb
}

fn now_iso() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    vm2_store::jscompat_local::iso_from_ms(ms)
}

fn rand_hex(len: usize) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        out.push_str(&Uuid::new_v4().simple().to_string());
    }
    out.truncate(len);
    out
}

fn is_valid_package_rel(arch: &str, rel: &str) -> bool {
    let prefix = format!("packages/{arch}-");
    let Some(rest) = rel.strip_prefix(&prefix) else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9' | b'-'))
}

fn is_safe_store_crag_version(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn mkdtemp(prefix: &Path) -> std::io::Result<PathBuf> {
    let template = format!("{}XXXXXX", prefix.to_string_lossy());
    let mut buf = std::ffi::CString::new(template)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?
        .into_bytes_with_nul();
    // SAFETY: `buf` is a writable NUL-terminated buffer ending in `XXXXXX`.
    let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
    if ptr.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    buf.pop();
    Ok(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

fn copy_tree_no_deref(src: &Path, dst: &Path) -> std::io::Result<()> {
    let st = fs::symlink_metadata(src)?;
    if st.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if st.is_dir() {
        fs::create_dir_all(dst)?;
        fs::set_permissions(dst, fs::Permissions::from_mode(0o755))?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_tree_no_deref(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if st.is_file() {
        fs::copy(src, dst)?;
        let mode = st.permissions().mode() & 0o777;
        fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "unsupported file type in CRAG tree: {}",
        src.display()
    )))
}

fn make_readonly(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let st = fs::symlink_metadata(&path)?;
        if st.is_dir() {
            make_readonly(&path)?;
        } else if st.is_file() {
            let mode = if st.permissions().mode() & 0o111 != 0 {
                0o555
            } else {
                0o444
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555))?;
    Ok(())
}

fn remove_staged(dir: &Path) {
    if !dir.exists() && fs::symlink_metadata(dir).is_err() {
        return;
    }
    fn chmod_writable_dirs(path: &Path) {
        if let Ok(st) = fs::symlink_metadata(path) {
            if st.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                if let Ok(entries) = fs::read_dir(path) {
                    for entry in entries.flatten() {
                        chmod_writable_dirs(&entry.path());
                    }
                }
            }
        }
    }
    chmod_writable_dirs(dir);
    let _ = fs::remove_dir_all(dir);
}

fn read_json_file(file: &Path, max_bytes: u64) -> Option<Value> {
    let st = fs::symlink_metadata(file).ok()?;
    if st.file_type().is_symlink() || !st.is_file() || st.len() > max_bytes {
        return None;
    }
    let raw = fs::read_to_string(file).ok()?;
    serde_json::from_str(&raw).ok()
}

struct PointerState {
    exists: bool,
    valid: bool,
    package: Option<String>,
}

fn read_pointer(base: &Path, arch: &str) -> PointerState {
    let file = base.join(format!("current-{arch}.json"));
    if !file.exists() {
        return PointerState {
            exists: false,
            valid: false,
            package: None,
        };
    }
    let value = read_json_file(&file, 4096);
    let pkg = value
        .as_ref()
        .and_then(|v| v.get("package"))
        .and_then(Value::as_str)
        .filter(|p| is_valid_package_rel(arch, p) && base.join(p).exists())
        .map(str::to_owned);
    PointerState {
        exists: true,
        valid: pkg.is_some(),
        package: pkg,
    }
}

fn write_file_atomic_wx(tmp: &Path, dest: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(tmp)?;
    f.write_all(data)?;
    f.flush()?;
    drop(f);
    fs::rename(tmp, dest)
}

fn infer_image_release(
    root: &Path,
    image_root: &Path,
    image_pkg: &Path,
    arch: &str,
    manifest: &Value,
) -> Value {
    let version = normalize_version(
        manifest
            .get("software_version")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let mut payload_tag = String::new();
    if let Some(manifest_sha) = sha256_file_hex(&image_pkg.join("manifest.json")) {
        if let Some(pinned) = CRAG_PINNED_RELEASES
            .iter()
            .find(|entry| entry.manifest_sha256 == manifest_sha)
        {
            payload_tag = pinned.tag.to_string();
        }
        if payload_tag.is_empty() {
            let candidates = [
                root.join("deploy/payload.json"),
                resolve(&image_root.join("../deploy/payload.json")),
            ];
            let target_path = format!("share/crag/kernels/v2/{arch}/manifest.json");
            for candidate in candidates {
                let Some(doc) = read_json_file(&candidate, 512 * 1024) else {
                    continue;
                };
                let matched = doc
                    .get("files")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find(|item| {
                            item.get("path").and_then(Value::as_str) == Some(target_path.as_str())
                        })
                    })
                    .and_then(|item| item.get("sha256"))
                    .and_then(Value::as_str)
                    == Some(manifest_sha.as_str());
                if matched {
                    if let Some(tag) = doc
                        .get("crag_release")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        payload_tag = tag.to_string();
                        break;
                    }
                }
            }
        }
    }

    let mut obj = Map::new();
    if !version.is_empty() {
        obj.insert("tag".into(), Value::String(format!("v{version}")));
        obj.insert("version".into(), Value::String(version));
    }
    obj.insert("asset".into(), Value::String(CRAG_V2_RELEASE_ASSET.into()));
    if !payload_tag.is_empty() {
        obj.insert("payload_tag".into(), Value::String(payload_tag));
    }
    obj.insert("source".into(), Value::String("image".into()));
    Value::Object(obj)
}

fn release_row_key(row: &Value) -> &str {
    if let Some(s) = row
        .get("release")
        .and_then(|r| r.get("payload_tag"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return s;
    }
    if let Some(s) = row
        .get("release")
        .and_then(|r| r.get("tag"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return s;
    }
    row.get("package").and_then(Value::as_str).unwrap_or("")
}

fn update_release_index(base: &Path, arch: &str, current: &str, added: Value) {
    let index_file = base.join(format!("releases-{arch}.json"));
    let existing = read_json_file(&index_file, 64 * 1024);
    let rows = existing
        .as_ref()
        .and_then(|v| v.get("releases"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let added_pkg = added
        .get("package")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let added_key = release_row_key(&added).to_string();

    let mut keep = Vec::with_capacity(rows.len() + 1);
    keep.push(added);
    for row in rows {
        let Some(pkg) = row.get("package").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_package_rel(arch, pkg) {
            continue;
        }
        if pkg == added_pkg {
            continue;
        }
        if !added_key.is_empty() && release_row_key(&row) == added_key {
            continue;
        }
        if !base.join(pkg).exists() {
            continue;
        }
        keep.push(row);
    }

    while keep.len() > MAX_CACHED_RELEASES {
        let Some(victim) = keep
            .iter()
            .rposition(|row| row.get("package").and_then(Value::as_str) != Some(current))
        else {
            break;
        };
        keep.remove(victim);
    }

    let tmp = base.join(format!("releases-{arch}.json.{}.tmp", Uuid::new_v4()));
    let body = serde_json::to_vec(&json!({ "releases": keep })).unwrap_or_default();
    if write_file_atomic_wx(&tmp, &index_file, &body, 0o644).is_err() {
        let _ = fs::remove_file(&tmp);
    }

    let mut kept = HashSet::new();
    kept.insert(current.to_string());
    for row in &keep {
        if let Some(pkg) = row.get("package").and_then(Value::as_str) {
            kept.insert(pkg.to_string());
        }
    }

    if let Ok(entries) = fs::read_dir(base.join("packages")) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let relative = format!("packages/{}", entry.file_name().to_string_lossy());
            if !is_valid_package_rel(arch, &relative) {
                continue;
            }
            if !kept.contains(&relative) {
                remove_staged(&base.join(&relative));
            }
        }
    }
}

fn same_issuer(dir_a: &Path, manifest_a: &Value, dir_b: &Path, manifest_b: &Value) -> bool {
    let key_id_a = manifest_a
        .get("authorization")
        .and_then(|a| a.get("public_key_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let key_id_b = manifest_b
        .get("authorization")
        .and_then(|a| a.get("public_key_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (Some(ka), Some(kb)) = (key_id_a, key_id_b) else {
        return false;
    };
    if ka != kb {
        return false;
    }
    files_equal(
        &dir_a.join("crag-license-public.pem"),
        &dir_b.join("crag-license-public.pem"),
    )
}

fn stage_fresh_crag_tree(
    src: &Path,
    dest: &Path,
    arch: &str,
    digests: &DigestCache,
) -> Result<(), String> {
    let parent = dest.parent().unwrap_or(Path::new("/"));
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staging = mkdtemp(&parent.join(format!(".{name}.new-")))
        .map_err(|_| "crag_v2_stage_failed".to_string())?;
    let res = (|| -> Result<(), String> {
        copy_tree_no_deref(src, &staging).map_err(|_| "crag_v2_stage_failed".to_string())?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
            .map_err(|_| "crag_v2_stage_failed".to_string())?;
        verify_crag_v2_tree(&staging, &VerifyOpts::new(arch), digests).map_err(|e| e.code)?;
        fs::rename(&staging, dest).map_err(|_| "crag_v2_stage_failed".to_string())?;
        Ok(())
    })();
    if res.is_err() {
        remove_staged(&staging);
    }
    res
}

// ---------------------------------------------------------------------------
// Shared store sync (`syncSharedStoreIfPresent`, `sharedStoreCragWouldChange`,
// `syncSharedStoreCrag`, `syncSharedStoreClaude`)

struct StoreSyncOutcome {
    changed: bool,
    claude_version: Option<String>,
}

fn read_shared_store_crag_symlink(link_path: &Path) -> Option<String> {
    let st = fs::symlink_metadata(link_path).ok()?;
    if !st.file_type().is_symlink() {
        return None;
    }
    let raw = fs::read_link(link_path)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let ver = raw.strip_prefix("versions/")?;
    if ver.contains('/') || !is_safe_store_crag_version(ver) {
        return None;
    }
    Some(format!("versions/{ver}"))
}

fn read_shared_store_claude_symlink(link_path: &Path) -> Option<String> {
    let st = fs::symlink_metadata(link_path).ok()?;
    if !st.file_type().is_symlink() {
        return None;
    }
    let raw = fs::read_link(link_path)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let mid = raw.strip_prefix("versions/")?.strip_suffix("/claude")?;
    if !is_claude_semver(mid) {
        return None;
    }
    Some(format!("versions/{mid}/claude"))
}

fn resolve_shared_store_crag_current_dir(store_root: &Path) -> Option<PathBuf> {
    let crag_dir = store_root.join("crag");
    let current_path = crag_dir.join("current");
    let st = fs::symlink_metadata(&current_path).ok()?;
    if st.file_type().is_symlink() {
        let rel = read_shared_store_crag_symlink(&current_path)?;
        let versions_dir = crag_dir.join("versions");
        let vst = fs::symlink_metadata(&versions_dir).ok()?;
        if vst.file_type().is_symlink() || !vst.is_dir() {
            return None;
        }
        let target = versions_dir.join(rel.strip_prefix("versions/")?);
        let tst = fs::symlink_metadata(&target).ok()?;
        return (!tst.file_type().is_symlink() && tst.is_dir()).then_some(target);
    }
    st.is_dir().then_some(current_path)
}

fn validate_read_only_no_follow(
    target: &Path,
    allowed_prefix: &Path,
    require_executable: bool,
    require_not_writable: bool,
) -> Option<PathBuf> {
    let pst = fs::symlink_metadata(allowed_prefix).ok()?;
    if pst.file_type().is_symlink() || !pst.is_dir() {
        return None;
    }
    let real_prefix = fs::canonicalize(allowed_prefix).ok()?;
    let resolved_target = resolve(target);
    let rel = resolved_target.strip_prefix(&real_prefix).ok()?;
    let parts: Vec<_> = rel.components().collect();
    if parts.is_empty() {
        return None;
    }
    let mut current = real_prefix;
    for (i, part) in parts.iter().enumerate() {
        current.push(part.as_os_str());
        let st = fs::symlink_metadata(&current).ok()?;
        if st.file_type().is_symlink() {
            return None;
        }
        let is_last = i + 1 == parts.len();
        if !is_last && !st.is_dir() {
            return None;
        }
        if is_last {
            if !st.is_file() {
                return None;
            }
            let mode = st.permissions().mode();
            if require_executable && (mode & 0o111 == 0) {
                return None;
            }
            if require_not_writable && (mode & 0o222 != 0) {
                return None;
            }
        }
    }
    let f = open_read_nofollow(&current).ok()?;
    f.metadata().ok().filter(|m| m.is_file())?;
    Some(current)
}

fn expected_official_claude_sha256(verified: &VerifiedTree, src_dir: &Path) -> Option<String> {
    if let Some(s) = verified
        .manifest
        .get("officialClaude")
        .and_then(|o| o.get("sha256"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_hex64(s))
    {
        return Some(s.to_string());
    }
    if let Some(s) = verified
        .manifest
        .get("sha256")
        .and_then(|m| m.get(&verified.claude_path))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_hex64(s))
    {
        return Some(s.to_string());
    }
    if verified.bundled_claude && !verified.claude_path.is_empty() {
        return sha256_file_hex(&src_dir.join(&verified.claude_path));
    }
    None
}

fn shared_store_claude_matches(store_root: &Path, verified: &VerifiedTree, src_dir: &Path) -> bool {
    let claude_version = verified.claude_version.trim();
    if !is_claude_semver(claude_version) {
        return false;
    }
    let claude_dir = store_root.join("claude");
    let versions_dir = claude_dir.join("versions");
    let current_link = claude_dir.join("current");
    let target_rel = format!("versions/{claude_version}/claude");
    if read_shared_store_claude_symlink(&current_link).as_deref() != Some(target_rel.as_str()) {
        return false;
    }
    let target_bin = versions_dir.join(claude_version).join("claude");
    let Some(checked) = validate_read_only_no_follow(&target_bin, &versions_dir, true, true) else {
        return false;
    };
    if let Some(expected_sha) = expected_official_claude_sha256(verified, src_dir) {
        return sha256_file_hex(&checked).as_deref() == Some(expected_sha.as_str());
    }
    if verified.bundled_claude && !verified.claude_path.is_empty() {
        return files_equal(&src_dir.join(&verified.claude_path), &checked);
    }
    true
}

fn atomic_replace_relative_symlink(link_path: &Path, relative_target: &str) -> std::io::Result<()> {
    let dir = link_path.parent().unwrap_or(Path::new("/"));
    let base = link_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "link".into());
    let tmp_link = dir.join(format!(".{base}.next.{}", rand_hex(12)));
    std::os::unix::fs::symlink(relative_target, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err);
    }
    Ok(())
}

fn list_active_shared_store_claude_locks(locks_dir: &Path) -> HashSet<String> {
    let mut active = HashSet::new();
    let Ok(entries) = fs::read_dir(locks_dir) else {
        return active;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".lock") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(pid) = parsed.get("pid").and_then(Value::as_i64).filter(|&p| p > 0) else {
            continue;
        };
        let Some(version) = parsed
            .get("version")
            .and_then(Value::as_str)
            .filter(|v| is_claude_semver(v))
        else {
            continue;
        };
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            continue;
        };
        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
        let rc = unsafe { libc::kill(pid_t, 0) };
        if rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
            active.insert(version.to_string());
        }
    }
    active
}

fn mtime_ns(st: &fs::Metadata) -> i128 {
    st.mtime() as i128 * 1_000_000_000 + st.mtime_nsec() as i128
}

fn prune_shared_store_claude_versions(
    claude_dir: &Path,
    protected_versions: &HashSet<String>,
    retain_count: usize,
) {
    let versions_dir = claude_dir.join("versions");
    let keep_total = retain_count.max(2);
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return;
    };
    let locked = list_active_shared_store_claude_locks(&claude_dir.join("locks"));
    let mut rows: Vec<(String, PathBuf, i128)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_claude_semver(&name) {
            continue;
        }
        let full = entry.path();
        if let Ok(st) = fs::symlink_metadata(&full) {
            if !st.file_type().is_symlink() && st.is_dir() {
                rows.push((name, full, mtime_ns(&st)));
            }
        }
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    let is_protected = |name: &str| protected_versions.contains(name) || locked.contains(name);
    let kept = rows.iter().filter(|(n, _, _)| is_protected(n)).count();
    let extra_limit = keep_total.saturating_sub(kept);
    let mut extra_kept = 0usize;
    for (name, dir, _) in rows {
        if is_protected(&name) {
            continue;
        }
        if extra_kept < extra_limit {
            extra_kept += 1;
            continue;
        }
        let bin_path = dir.join("claude");
        if bin_path.exists() {
            let _ = fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o600));
        }
        remove_staged(&dir);
    }
}

fn prune_shared_store_crag_versions(
    versions_dir: &Path,
    protected_names: &HashSet<String>,
    retain_count: usize,
) {
    let keep_total = retain_count.max(2);
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    let mut rows: Vec<(String, PathBuf, i128)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_store_crag_version(&name) {
            continue;
        }
        let full = entry.path();
        if let Ok(st) = fs::symlink_metadata(&full) {
            if !st.file_type().is_symlink() && st.is_dir() {
                rows.push((name, full, mtime_ns(&st)));
            }
        }
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    let kept = rows
        .iter()
        .filter(|(n, _, _)| protected_names.contains(n))
        .count();
    let extra_limit = keep_total.saturating_sub(kept);
    let mut extra_kept = 0usize;
    for (name, dir, _) in rows {
        if protected_names.contains(&name) {
            continue;
        }
        if extra_kept < extra_limit {
            extra_kept += 1;
            continue;
        }
        remove_staged(&dir);
    }
}

fn sync_shared_store_claude(
    store_host: &Path,
    src_dir: &Path,
    verified: &VerifiedTree,
) -> Result<(bool, String), String> {
    let claude_version = verified.claude_version.trim().to_string();
    if !is_claude_semver(&claude_version) {
        return Err("crag_v2_store_claude_sync_failed".into());
    }
    let claude_dir = store_host.join("claude");
    let versions_dir = claude_dir.join("versions");
    let current_link = claude_dir.join("current");
    let previous_link = claude_dir.join("previous");
    let target_rel = format!("versions/{claude_version}/claude");
    let target_dir = versions_dir.join(&claude_version);
    let target_bin = target_dir.join("claude");
    let expected_sha = expected_official_claude_sha256(verified, src_dir);

    if shared_store_claude_matches(store_host, verified, src_dir) {
        return Ok((false, claude_version));
    }

    let mut tmp_bin: Option<PathBuf> = None;
    let res = (|| -> Result<(), String> {
        fs::create_dir_all(&versions_dir).map_err(|_| "crag_v2_store_claude_sync_failed")?;
        fs::set_permissions(&claude_dir, fs::Permissions::from_mode(0o755))
            .map_err(|_| "crag_v2_store_claude_sync_failed")?;
        fs::set_permissions(&versions_dir, fs::Permissions::from_mode(0o755))
            .map_err(|_| "crag_v2_store_claude_sync_failed")?;

        let existing_matches = validate_read_only_no_follow(&target_bin, &versions_dir, true, true)
            .is_some_and(|checked| {
                if let Some(ref sha) = expected_sha {
                    sha256_file_hex(&checked).as_deref() == Some(sha.as_str())
                } else {
                    verified.bundled_claude
                        && files_equal(&src_dir.join(&verified.claude_path), &checked)
                }
            });

        if !existing_matches {
            if !verified.bundled_claude {
                return Err("crag_v2_store_claude_sync_failed".into());
            }
            let src_claude = src_dir.join(&verified.claude_path);
            fs::create_dir_all(&target_dir).map_err(|_| "crag_v2_store_claude_sync_failed")?;
            fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o755))
                .map_err(|_| "crag_v2_store_claude_sync_failed")?;
            let tmp = target_dir.join(format!(".claude.tmp-{}", rand_hex(12)));
            tmp_bin = Some(tmp.clone());
            fs::copy(&src_claude, &tmp).map_err(|_| "crag_v2_store_claude_sync_failed")?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o555))
                .map_err(|_| "crag_v2_store_claude_sync_failed")?;
            fs::rename(&tmp, &target_bin).map_err(|_| "crag_v2_store_claude_sync_failed")?;
            tmp_bin = None;
            fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o555))
                .map_err(|_| "crag_v2_store_claude_sync_failed")?;

            let Some(post_checked) =
                validate_read_only_no_follow(&target_bin, &versions_dir, true, true)
            else {
                return Err("crag_v2_store_claude_sync_failed".into());
            };
            if let Some(ref sha) = expected_sha {
                if sha256_file_hex(&post_checked).as_deref() != Some(sha.as_str()) {
                    return Err("crag_v2_store_claude_sync_failed".into());
                }
            }
        }

        let prev_rel = read_shared_store_claude_symlink(&current_link);
        if let Ok(st) = fs::symlink_metadata(&current_link) {
            if !st.file_type().is_symlink() {
                if st.is_dir() {
                    let legacy = versions_dir.join(format!("legacy-{}", rand_hex(8)));
                    fs::rename(&current_link, &legacy)
                        .map_err(|_| "crag_v2_store_claude_sync_failed")?;
                } else {
                    let _ = fs::remove_file(&current_link);
                }
            }
        }
        if let Some(prev) = prev_rel.as_deref().filter(|p| *p != target_rel) {
            atomic_replace_relative_symlink(&previous_link, prev)
                .map_err(|_| "crag_v2_store_claude_sync_failed")?;
        }
        atomic_replace_relative_symlink(&current_link, &target_rel)
            .map_err(|_| "crag_v2_store_claude_sync_failed")?;
        Ok(())
    })();

    if let Err(err) = res {
        if let Some(tmp) = tmp_bin {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_file(&tmp);
        }
        return Err(err);
    }

    let mut protected = HashSet::new();
    protected.insert(claude_version.clone());
    if let Some(prev) = read_shared_store_claude_symlink(&previous_link) {
        if let Some(v) = prev
            .strip_prefix("versions/")
            .and_then(|s| s.strip_suffix("/claude"))
        {
            protected.insert(v.to_string());
        }
    }
    prune_shared_store_claude_versions(&claude_dir, &protected, DEFAULT_STORE_CRAG_RETAIN);
    Ok((true, claude_version))
}

fn shared_store_crag_would_change(
    src: &Path,
    store_root: &Path,
    verify_opts: &VerifyOpts,
    digests: &DigestCache,
) -> bool {
    let current_link = store_root.join("crag/current");
    if read_shared_store_crag_symlink(&current_link).is_none() {
        return true;
    }
    let Some(current_dir) = resolve_shared_store_crag_current_dir(store_root) else {
        return true;
    };
    if !files_equal(
        &src.join("manifest.json"),
        &current_dir.join("manifest.json"),
    ) {
        return true;
    }
    let mut check_opts = verify_opts.clone();
    check_opts.allow_previous_claude = true;
    let Ok(verified) = verify_crag_v2_tree(&current_dir, &check_opts, digests) else {
        return true;
    };
    !shared_store_claude_matches(store_root, &verified, src)
}

fn sync_shared_store_crag(
    store_host: &Path,
    arch: &str,
    src_dir: &Path,
    digests: &DigestCache,
) -> Result<StoreSyncOutcome, String> {
    let mut verify_opts = VerifyOpts::new(arch);
    verify_opts.allow_unbundled_store = true;
    verify_opts.shared_claude_store_root = store_host.to_string_lossy().into_owned();

    let verified = verify_crag_v2_tree(src_dir, &verify_opts, digests).map_err(|e| e.code)?;
    let (claude_changed, claude_version) =
        sync_shared_store_claude(store_host, src_dir, &verified)?;

    let src_manifest = src_dir.join("manifest.json");
    let manifest_sha =
        sha256_file_hex(&src_manifest).ok_or_else(|| "crag_v2_store_sync_failed".to_string())?;
    let crag_dir = store_host.join("crag");
    let versions_dir = crag_dir.join("versions");
    let current_link = crag_dir.join("current");
    let previous_link = crag_dir.join("previous");

    let prev_rel = read_shared_store_crag_symlink(&current_link);
    let cur_dir = resolve_shared_store_crag_current_dir(store_host);
    if prev_rel.is_some()
        && cur_dir.as_ref().is_some_and(|d| {
            let mut opts = verify_opts.clone();
            opts.allow_previous_claude = true;
            files_equal(&src_manifest, &d.join("manifest.json"))
                && verify_crag_v2_tree(d, &opts, digests).is_ok()
        })
    {
        return Ok(StoreSyncOutcome {
            changed: claude_changed,
            claude_version: Some(claude_version),
        });
    }

    let raw_ver = verified
        .manifest
        .get("software_version")
        .or_else(|| verified.manifest.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("v2");
    let base_version = if is_safe_store_crag_version(raw_ver) {
        raw_ver
    } else {
        "v2"
    };
    let sha8 = &manifest_sha[..manifest_sha.len().min(8)];

    let matches_verified_dir = |dir: &Path| -> bool {
        let Ok(st) = fs::symlink_metadata(dir) else {
            return false;
        };
        if st.file_type().is_symlink() || !st.is_dir() {
            return false;
        }
        files_equal(&src_manifest, &dir.join("manifest.json"))
            && verify_crag_v2_tree(dir, &verify_opts, digests).is_ok()
    };

    let candidates = [base_version.to_string(), format!("{base_version}-{sha8}")];
    let mut target_name = String::new();
    let mut reuse_existing = false;
    for candidate in &candidates {
        if matches_verified_dir(&versions_dir.join(candidate)) {
            target_name = candidate.clone();
            reuse_existing = true;
            break;
        }
    }
    if target_name.is_empty() {
        for candidate in &candidates {
            if fs::symlink_metadata(versions_dir.join(candidate)).is_err() {
                target_name = candidate.clone();
                break;
            }
        }
    }
    if target_name.is_empty() {
        target_name = format!("{base_version}-{sha8}-{}", rand_hex(6));
    }

    let target_dir = versions_dir.join(&target_name);
    if !reuse_existing {
        fs::create_dir_all(&versions_dir).map_err(|_| "crag_v2_store_sync_failed")?;
        fs::set_permissions(&crag_dir, fs::Permissions::from_mode(0o755))
            .map_err(|_| "crag_v2_store_sync_failed")?;
        fs::set_permissions(&versions_dir, fs::Permissions::from_mode(0o755))
            .map_err(|_| "crag_v2_store_sync_failed")?;

        let mut listed = vec!["manifest.json".to_string()];
        if let Some(sha_map) = verified.manifest.get("sha256").and_then(Value::as_object) {
            listed.extend(sha_map.keys().cloned());
        }

        let staging = mkdtemp(&versions_dir.join(format!(".{target_name}.tmp-")))
            .map_err(|_| "crag_v2_store_sync_failed")?;
        let stage_res = (|| -> Result<(), String> {
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
                .map_err(|_| "crag_v2_store_sync_failed")?;
            let mut created_dirs = HashSet::new();
            created_dirs.insert(staging.clone());
            for rel in &listed {
                let src_file = src_dir.join(rel);
                let dst_file = staging.join(rel);
                if let Some(parent) = dst_file.parent() {
                    if !created_dirs.contains(parent) {
                        fs::create_dir_all(parent).map_err(|_| "crag_v2_store_sync_failed")?;
                        let mut cur = parent.to_path_buf();
                        while cur.starts_with(&staging) && !created_dirs.contains(&cur) {
                            fs::set_permissions(&cur, fs::Permissions::from_mode(0o755))
                                .map_err(|_| "crag_v2_store_sync_failed")?;
                            created_dirs.insert(cur.clone());
                            let Some(p) = cur.parent() else { break };
                            cur = p.to_path_buf();
                        }
                    }
                }
                fs::copy(&src_file, &dst_file).map_err(|_| "crag_v2_store_sync_failed")?;
                let is_exec = rel == CRAG_V2_ENTRY
                    || (verified.bundled_claude && rel == &verified.claude_path);
                let mode = if is_exec { 0o555 } else { 0o444 };
                fs::set_permissions(&dst_file, fs::Permissions::from_mode(mode))
                    .map_err(|_| "crag_v2_store_sync_failed")?;
            }
            verify_crag_v2_tree(&staging, &verify_opts, digests).map_err(|e| e.code)?;
            match fs::rename(&staging, &target_dir) {
                Ok(()) => Ok(()),
                Err(e)
                    if matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY))
                        && matches_verified_dir(&target_dir) =>
                {
                    remove_staged(&staging);
                    Ok(())
                }
                Err(_) => Err("crag_v2_store_sync_failed".into()),
            }
        })();
        if let Err(err) = stage_res {
            remove_staged(&staging);
            return Err(err);
        }
    }

    let target_rel = format!("versions/{target_name}");
    if let Ok(st) = fs::symlink_metadata(&current_link) {
        if !st.file_type().is_symlink() && st.is_dir() {
            let legacy_dest = versions_dir.join(format!("legacy-{}", rand_hex(8)));
            fs::rename(&current_link, &legacy_dest).map_err(|_| "crag_v2_store_sync_failed")?;
        }
    }
    if let Some(prev) = prev_rel.as_deref().filter(|p| *p != target_rel) {
        atomic_replace_relative_symlink(&previous_link, prev)
            .map_err(|_| "crag_v2_store_sync_failed")?;
    }
    atomic_replace_relative_symlink(&current_link, &target_rel)
        .map_err(|_| "crag_v2_store_sync_failed")?;

    let mut protected = HashSet::new();
    protected.insert(target_name);
    if let Some(prev) = read_shared_store_crag_symlink(&previous_link) {
        if let Some(name) = prev.strip_prefix("versions/") {
            protected.insert(name.to_string());
        }
    }
    prune_shared_store_crag_versions(&versions_dir, &protected, DEFAULT_STORE_CRAG_RETAIN);

    Ok(StoreSyncOutcome {
        changed: true,
        claude_version: Some(claude_version),
    })
}

fn sync_shared_store_if_present(
    root: &Path,
    arch: &str,
    src_dir: &Path,
    digests: &DigestCache,
) -> Result<StoreSyncOutcome, String> {
    let env = PackageEnv::from_process(root.to_path_buf());
    let store_root_str = env.shared_store_dir();
    if store_root_str.is_empty() {
        return Ok(StoreSyncOutcome {
            changed: false,
            claude_version: None,
        });
    }
    let store_root = PathBuf::from(&store_root_str);
    if !store_root.exists() {
        return Ok(StoreSyncOutcome {
            changed: false,
            claude_version: None,
        });
    }
    let mut verify_opts = VerifyOpts::new(arch);
    verify_opts.allow_unbundled_store = true;
    verify_opts.shared_claude_store_root = store_root_str;
    if !shared_store_crag_would_change(src_dir, &store_root, &verify_opts, digests) {
        return Ok(StoreSyncOutcome {
            changed: false,
            claude_version: None,
        });
    }
    sync_shared_store_crag(&store_root, arch, src_dir, digests)
}

fn non_empty_opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

// ---------------------------------------------------------------------------
// Main `seedCragFactory(root, imageRoot, { arch })` entry

pub fn seed_crag_factory(root: &Path, image_root: &Path, arch: &str) -> Result<Value, String> {
    if arch != "amd64" {
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": false,
            "store_changed": false,
            "reason": "unsupported_arch",
        }));
    }
    if std::env::var("KIN_CRAG_V2_ROOT")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": false,
            "store_changed": false,
            "reason": "custom_package",
        }));
    }

    let base = root.join("share/crag/kernels/v2");
    let destination = base.join(arch);
    let image_pkg = image_root.join("kernels/v2").join(arch);
    let pointer = read_pointer(&base, arch);
    let digests = DigestCache::default();

    if !destination.exists() && !pointer.exists {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        stage_fresh_crag_tree(&image_pkg, &destination, arch, &digests)?;
        let verified = verify_crag_v2_tree(&destination, &VerifyOpts::new(arch), &digests)
            .map_err(|e| e.code)?;
        let store_sync = sync_shared_store_if_present(root, arch, &destination, &digests)?;
        let version = non_empty_opt(&normalize_version(
            verified
                .manifest
                .get("software_version")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ));
        let claude_version = resolve_manifest_claude_path(&verified.manifest)
            .map(|(_, _, v)| v)
            .filter(|v| !v.is_empty());
        return Ok(json!({
            "ok": true,
            "seeded": true,
            "upgraded": false,
            "changed": true,
            "store_changed": store_sync.changed,
            "version": version,
            "claude_version": claude_version,
        }));
    }

    if !image_pkg.exists() {
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": false,
            "store_changed": false,
            "reason": "image_package_missing",
        }));
    }

    let img_verified =
        verify_crag_v2_tree(&image_pkg, &VerifyOpts::new(arch), &digests).map_err(|e| e.code)?;

    if pointer.exists && !pointer.valid {
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": false,
            "store_changed": false,
            "reason": "factory_exists",
        }));
    }

    let active_dir = match pointer.package.as_deref() {
        Some(rel) if pointer.valid => base.join(rel),
        _ => destination.clone(),
    };
    let cur_verified = if active_dir.exists() {
        verify_crag_v2_tree(&active_dir, &VerifyOpts::new(arch), &digests).ok()
    } else {
        None
    };
    let Some(cur_verified) = cur_verified.filter(|cur| {
        same_issuer(
            &image_pkg,
            &img_verified.manifest,
            &active_dir,
            &cur.manifest,
        )
    }) else {
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": false,
            "store_changed": false,
            "reason": "factory_exists",
        }));
    };

    let img_sw = normalize_version(
        img_verified
            .manifest
            .get("software_version")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let cur_sw = normalize_version(
        cur_verified
            .manifest
            .get("software_version")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let img_cc = normalize_version(
        &resolve_manifest_claude_path(&img_verified.manifest)
            .map(|(_, _, v)| v)
            .unwrap_or_default(),
    );
    let cur_cc = normalize_version(
        &resolve_manifest_claude_path(&cur_verified.manifest)
            .map(|(_, _, v)| v)
            .unwrap_or_default(),
    );

    let mut should_upgrade = false;
    let mut reason = "up_to_date";
    if !img_sw.is_empty() && !cur_sw.is_empty() {
        let sw_cmp = compare_semver(&img_sw, &cur_sw);
        if sw_cmp > 0 {
            should_upgrade = true;
        } else if sw_cmp < 0 {
            reason = "current_newer";
        } else if !img_cc.is_empty() && !cur_cc.is_empty() && compare_semver(&img_cc, &cur_cc) > 0 {
            should_upgrade = true;
        }
    } else if !img_cc.is_empty() && !cur_cc.is_empty() && compare_semver(&img_cc, &cur_cc) > 0 {
        should_upgrade = true;
    }

    if !should_upgrade {
        let store_sync = sync_shared_store_if_present(root, arch, &active_dir, &digests)?;
        let out_reason = if store_sync.changed && reason == "up_to_date" {
            "store_synced"
        } else {
            reason
        };
        let out_claude = store_sync
            .claude_version
            .filter(|v| !v.is_empty())
            .or_else(|| non_empty_opt(&cur_cc));
        return Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": false,
            "changed": store_sync.changed,
            "store_changed": store_sync.changed,
            "reason": out_reason,
            "version": non_empty_opt(&cur_sw),
            "claude_version": out_claude,
        }));
    }

    let packages_dir = base.join("packages");
    fs::create_dir_all(&packages_dir).map_err(|e| e.to_string())?;
    if fs::symlink_metadata(&packages_dir)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("kernel_cache_invalid".into());
    }

    let stage = mkdtemp(&packages_dir.join(".stage-")).map_err(|e| e.to_string())?;
    let relative = format!("packages/{arch}-{}", Uuid::new_v4());
    let published = base.join(&relative);
    let pointer_file = base.join(format!("current-{arch}.json"));
    let mut pointer_temp: Option<PathBuf> = None;
    let mut committed_package = false;

    let upgrade_res = (|| -> Result<Value, String> {
        copy_tree_no_deref(&image_pkg, &stage).map_err(|e| e.to_string())?;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        verify_crag_v2_tree(&stage, &VerifyOpts::new(arch), &digests).map_err(|e| e.code)?;
        make_readonly(&stage).map_err(|e| e.to_string())?;
        fs::rename(&stage, &published).map_err(|e| e.to_string())?;
        committed_package = true;

        let release =
            infer_image_release(root, image_root, &image_pkg, arch, &img_verified.manifest);
        let updated_at = now_iso();
        let tmp = base.join(format!("current-{arch}.json.{}.tmp", Uuid::new_v4()));
        pointer_temp = Some(tmp.clone());
        let ptr_payload = json!({
            "package": relative,
            "release": release,
            "updated_at": updated_at,
        });
        let ptr_bytes = serde_json::to_vec(&ptr_payload).map_err(|e| e.to_string())?;
        write_file_atomic_wx(&tmp, &pointer_file, &ptr_bytes, 0o644).map_err(|e| e.to_string())?;
        pointer_temp = None;
        update_release_index(&base, arch, &relative, ptr_payload);

        // Keep the factory tree cleanly aligned (without stale claude-code-<old> dirs).
        let factory_stage =
            mkdtemp(&base.join(format!(".{arch}.new-"))).map_err(|e| e.to_string())?;
        let factory_backup = destination
            .exists()
            .then(|| PathBuf::from(format!("{}.bak", factory_stage.to_string_lossy())));
        let factory_res = (|| -> Result<(), String> {
            copy_tree_no_deref(&image_pkg, &factory_stage).map_err(|e| e.to_string())?;
            fs::set_permissions(&factory_stage, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            verify_crag_v2_tree(&factory_stage, &VerifyOpts::new(arch), &digests)
                .map_err(|e| e.code)?;
            if let Some(ref backup) = factory_backup {
                fs::rename(&destination, backup).map_err(|e| e.to_string())?;
            }
            if let Err(rename_err) = fs::rename(&factory_stage, &destination) {
                if let Some(ref backup) = factory_backup {
                    if backup.exists() {
                        let _ = fs::rename(backup, &destination);
                    }
                }
                return Err(rename_err.to_string());
            }
            if let Some(ref backup) = factory_backup {
                remove_staged(backup);
            }
            Ok(())
        })();
        if let Err(err) = factory_res {
            remove_staged(&factory_stage);
            return Err(err);
        }

        let store_sync = sync_shared_store_if_present(root, arch, &published, &digests)?;
        Ok(json!({
            "ok": true,
            "seeded": false,
            "upgraded": true,
            "changed": true,
            "store_changed": store_sync.changed,
            "version": non_empty_opt(&img_sw),
            "claude_version": non_empty_opt(&img_cc),
            "package": relative,
            "release": release,
        }))
    })();

    if upgrade_res.is_err() {
        if let Some(tmp) = pointer_temp {
            let _ = fs::remove_file(tmp);
        }
        if !committed_package {
            remove_staged(&stage);
        }
    }
    upgrade_res
}
