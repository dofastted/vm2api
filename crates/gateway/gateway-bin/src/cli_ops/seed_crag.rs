//! Native port of `legacy/scripts/seed-crag.mjs` (`seedCragFactory`).
//!
//! Seeds or safely same-issuer-upgrades the host's CRAG v2 kernel package tree and optional
//! custom-OS shared store without invoking Node during container startup.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use vm2_crag::fsx::resolve;
use vm2_crag::kernel_catalog::CRAG_PINNED_RELEASES;
use vm2_crag::package::{
    DigestCache, PackageEnv, VerifyOpts, resolve_manifest_claude_path, verify_crag_v2_tree,
};
use vm2_crag::shared_store::{
    StoreSyncOptions, StoreSyncOutcome, shared_store_crag_would_change, sync_shared_store_crag,
};
use vm2_panel::handlers::release::{compare_semver, normalize_version};

const MAX_CACHED_RELEASES: usize = 6;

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

    let target = PackageEnv::from_process(root.clone()).target_arch();
    let other = if target == "arm64" { "amd64" } else { "arm64" };
    // A fresh bind mount must also serve workers with a different CPU.
    if image_root.join("kernels/v2").join(other).is_dir() {
        if let Err(err) = seed_crag_factory(&root, &image_root, other) {
            eprintln!("CRAG {other} factory initialization failed: {err}");
            return 1;
        }
    }
    match seed_crag_factory(&root, &image_root, &target) {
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

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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
    obj.insert(
        "asset".into(),
        json!(format!("crag-v2-licensed-{arch}.tar.gz")),
    );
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
// Shared store sync (delegated to SSOT `vm2_crag::shared_store`)

fn sync_shared_store_if_present(
    root: &Path,
    arch: &str,
    src_dir: &Path,
    digests: &DigestCache,
) -> Result<StoreSyncOutcome, String> {
    let env = PackageEnv::from_process(root.to_path_buf());
    let store_root_str = env.store_for_arch(arch);
    if store_root_str.is_empty() {
        return Ok(StoreSyncOutcome::skipped());
    }
    let store_root = PathBuf::from(&store_root_str);
    if !Path::new(&env.shared_store_dir()).is_dir() {
        return Ok(StoreSyncOutcome::skipped());
    }
    let mut verify_opts = VerifyOpts::new(arch);
    verify_opts.allow_unbundled_store = true;
    verify_opts.shared_claude_store_root = store_root_str;
    if !shared_store_crag_would_change(src_dir, &store_root, &verify_opts, digests) {
        return Ok(StoreSyncOutcome::default());
    }
    sync_shared_store_crag(
        &store_root,
        arch,
        src_dir,
        digests,
        &StoreSyncOptions {
            create_if_missing: arch == "arm64",
            ..Default::default()
        },
    )
    .map_err(|e| e.code)
}

fn non_empty_opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

// ---------------------------------------------------------------------------
// Main `seedCragFactory(root, imageRoot, { arch })` entry

pub fn seed_crag_factory(root: &Path, image_root: &Path, arch: &str) -> Result<Value, String> {
    if !matches!(arch, "amd64" | "arm64") {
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
    if arch == "arm64" && !image_pkg.exists() {
        if !destination.exists() && !pointer.exists {
            eprintln!(
                "CRAG: missing crag-v2-licensed-arm64.tar.gz; select a release with a native Linux ARM64 package in /wrap"
            );
        }
        return Ok(
            json!({"ok":true, "seeded":false, "changed":false, "reason":"image_package_missing"}),
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_root(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vm2-seed-crag-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_elf64(tag: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&3u16.to_le_bytes());
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[64..64 + tag.len().min(64)].copy_from_slice(&tag[..tag.len().min(64)]);
        b
    }

    fn seed_signed_crag_pkg(dir: &Path) {
        fs::create_dir_all(dir.join("claude-code-2.1.321")).unwrap();
        let crag_bin = fake_elf64(b"crag-5.0.3");
        let claude_bin = fake_elf64(b"claude-2.1.321");
        let mut payload_enc = b"CRAGV2E1".to_vec();
        payload_enc.extend_from_slice(&[0x42u8; 64]);
        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=\n-----END PUBLIC KEY-----\n";

        fs::write(dir.join("crag-v2"), &crag_bin).unwrap();
        fs::set_permissions(dir.join("crag-v2"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("crag-v2.payload.enc"), &payload_enc).unwrap();
        fs::write(dir.join("crag-license-public.pem"), pem).unwrap();
        let claude_path = dir.join("claude-code-2.1.321/claude");
        fs::write(&claude_path, &claude_bin).unwrap();
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = json!({
            "family": "crag",
            "version": "v2",
            "software_version": "5.0.3",
            "arch": "amd64",
            "runtime": "native",
            "entrypoint": "crag-v2",
            "encrypted": true,
            "authorization": {
                "scheme": "ed25519-x25519-v1",
                "product": "crag-v2",
                "public_key": "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw",
                "public_key_id": "fe812c12f3ab4ce6ac5db69ac352f906cb1b11ef43fb33e252ef7ff552263889",
            },
            "payload": {
                "path": "crag-v2.payload.enc",
                "format": "CRAGV2E1",
                "algorithm": "aes-256-gcm",
                "key_id": "26a7b94c20fd44867de7c7f211d490a70fb562c417d58eb7ced7af1588cbd073",
                "plaintext_sha256": "a0048eab957e905de426e9af3a412075c0579a9bc711dd92242d0b57a1ccde83",
                "ciphertext_sha256": "6b9a269d2b7a23ff779bcd2a942ec0d92518b41053029fd73bb07505405ab5fc",
                "signature": "r9Lm5tZiOZxhJe0iocWtN-e-ureuR2qwmV1AQdr2r9Sw-cBpKv2rYKf_Pq-OWQAY8ZwdbUZGT2JRul9AhpTyBQ",
            },
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude",
                "sha256": "a1e52e03e98af6b15ee2e35a883b72169a295c12d057267212096f04871542af",
                "signature": "zm_-l4sEnB5RWJQoQ04M9isRd-K2pOOChgMOwfwymXzho4KSyYYeEZGwJ2W8z557k9QQIYbIesmnLB5Z6w32Bw",
                "elf": { "format": "ELF64", "endian": "little", "machine": 62 },
            },
            "capabilities": [
                "official_full",
                "zero",
                "cancel",
                "telemetry",
                "unix_socket_envelope",
                "headless_claude_bridge_v1",
            ],
            "sha256": {
                "crag-v2": "402764fd39d7044f09bdd993add030f202bdaf7b4fe71d12f302fe62c3c2c080",
                "crag-v2.payload.enc": "6b9a269d2b7a23ff779bcd2a942ec0d92518b41053029fd73bb07505405ab5fc",
                "crag-license-public.pem": "5cc558a6d81dbb983bb823d90d832fe06569c2cd75488b299986fc36b3d5306f",
                "claude-code-2.1.321/claude": "a1e52e03e98af6b15ee2e35a883b72169a295c12d057267212096f04871542af",
            }
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn seed_crag_factory_syncs_and_heals_shared_store_when_present() {
        let base = temp_root("sync");
        let root = base.join("proj");
        let image_root = base.join("image-crag");
        fs::create_dir_all(&root).unwrap();
        seed_signed_crag_pkg(&image_root.join("kernels/v2/amd64"));

        // 1. Without `<root>/store`, seeding succeeds and skips store creation.
        let r1 = seed_crag_factory(&root, &image_root, "amd64").expect("initial seed failed");
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["seeded"], true);
        assert_eq!(r1["store_changed"], false);
        assert!(!root.join("store").exists());

        // 2. Once `<root>/store` exists (e.g. Docker Compose bind mount `./store:/opt/vm2api/store`),
        // even with restrictive 0700 mode, seed-crag populates it and fixes permissions to 0755/0555.
        let store = root.join("store");
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        let r2 = seed_crag_factory(&root, &image_root, "amd64").expect("store sync failed");
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["store_changed"], true);
        assert_eq!(r2["reason"], "store_synced");
        assert_eq!(r2["claude_version"], "2.1.321");
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let claude_bin = vm2_crag::shared_store::resolve_shared_store_claude_current_bin(&store)
            .expect("store/claude/current must resolve");
        assert_eq!(
            fs::metadata(&claude_bin).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // 3. Idempotent re-run reports up_to_date / store_changed=false.
        let r3 = seed_crag_factory(&root, &image_root, "amd64").expect("idempotent seed failed");
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["changed"], false);
        assert_eq!(r3["store_changed"], false);
        assert_eq!(r3["reason"], "up_to_date");

        // 4. Restrictive 0500 permission drift on Claude binary is detected and healed.
        fs::set_permissions(&claude_bin, fs::Permissions::from_mode(0o500)).unwrap();
        let r4 = seed_crag_factory(&root, &image_root, "amd64").expect("heal seed failed");
        assert_eq!(r4["store_changed"], true);
        assert_eq!(r4["reason"], "store_synced");
        assert_eq!(
            fs::metadata(&claude_bin).unwrap().permissions().mode() & 0o777,
            0o555
        );

        remove_staged(&base);
    }
}
