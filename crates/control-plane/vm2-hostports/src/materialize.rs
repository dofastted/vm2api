//! Kernel payload layout in a local slot's home (`src/lib/vm/wrap-cli-runtime.mjs`):
//! `materializeSlotDataplane` / `materializeResolvedKernel` → `materializeWrapCli` (:2061) or
//! `materializeCragV2` (:1598), into `<project>/vms/<id>/cli-home/.kin`.
//!
//! Files are replaced by rename over the live path (a file bind mount survives), unchanged files
//! are left alone (byte compare), the tree is chowned to the slot owner. A CRAG tree is staged in
//! a sibling directory, verified (`verify_crag_v2_tree`), then published file by file with a
//! backup for rollback (`stageCragV2Tree` / `publishCragTree`).
//!
//! Not ported (DIFFERENCES H-6): the arm64 native CLI (`KIN_NATIVE_CLI_ROOT`, arm64 hosts only)
//! and `KIN_KVM_CRAG_PREINSTALL`.
//! Cluster (node) slots answer `{ ok, remote: true }` like Node: their tree goes with the push.

use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use vm2_kernelops::wrap::{
    CC_NODE_BIN, WRAP_CLI_BIN, WRAP_GLIBC_DIR, WRAP_KERNEL_BIN, WRAP_KERNEL_WRAPPER, WrapFiles,
};
use vm2_slot::jscompat_local::json::JsValue;

pub const CRAG_V2_DIR: &str = "crag-v2";
const SECRET_NAMES: [&str; 5] = [
    "credentials.json",
    ".credentials.json",
    "oauth.json",
    ".claude.json",
    "internal.token",
];

fn fail(code: &str, error: impl Into<String>) -> Value {
    json!({ "ok": false, "code": code, "error": error.into() })
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn is_dir(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

/// `wrapCliHomeDir(projectRoot, vmId)`.
pub fn wrap_cli_home_dir(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root
        .join("vms")
        .join(vm_id)
        .join("cli-home")
        .join(".kin")
}

/// `filesEqual(a, b)`: same size and bytes.
pub fn files_equal(a: &Path, b: &Path) -> bool {
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let (Ok(ma), Ok(mb)) = (fa.metadata(), fb.metadata()) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let (Ok(na), Ok(nb)) = (fa.read(&mut ba), fb.read(&mut bb)) else {
            return false;
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// `replaceFile(src, dest)` → changed. Copies to a sibling temp file and renames over the live
/// path (never unlink first: a file bind mount would be dropped).
pub fn replace_file(src: &Path, dest: &Path) -> std::io::Result<bool> {
    if src == dest || same_file(src, dest) || files_equal(src, dest) {
        return Ok(false);
    }
    let parent = dest.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.new",
        dest.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    fs::copy(src, &tmp)?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(true)
}

/// `copyDir(src, dest, { exclude })` (secrets never copied).
fn copy_dir(src: &Path, dest: &Path, exclude: &[&str]) -> std::io::Result<()> {
    if !is_dir(src) {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if SECRET_NAMES.contains(&name.as_str()) || exclude.contains(&name.as_str()) {
            continue;
        }
        let ft = e.file_type()?;
        if ft.is_dir() {
            copy_dir(&e.path(), &dest.join(&name), exclude)?;
        } else if ft.is_file() {
            replace_file(&e.path(), &dest.join(&name))?;
        }
    }
    Ok(())
}

/// `chownTree(root, uid, gid)` (best effort, no symlink follow).
pub fn chown_tree(root: &Path, uid: Option<u32>, gid: Option<u32>) {
    let (Some(u), Some(g)) = (uid, gid) else {
        return;
    };
    fn walk(p: &Path, u: u32, g: u32) {
        let _ = std::os::unix::fs::lchown(p, Some(u), Some(g));
        let Ok(st) = fs::symlink_metadata(p) else {
            return;
        };
        if !st.is_dir() {
            return;
        }
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                walk(&e.path(), u, g);
            }
        }
    }
    walk(root, u, g);
}

/// `writeWrapper(destDir)`: the kin-kernel wrapper, rewritten only when it differs.
fn write_wrapper(dest: &Path) -> std::io::Result<()> {
    let wrapper = dest.join(WRAP_KERNEL_WRAPPER);
    let body = vm2_kernelops::wrap::wrap_kernel_wrapper_script();
    if fs::read_to_string(&wrapper).is_ok_and(|c| c == body) {
        return Ok(());
    }
    let tmp = dest.join(format!(".{WRAP_KERNEL_WRAPPER}.{}.new", std::process::id()));
    fs::write(&tmp, &body)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    if let Err(e) = fs::remove_file(&wrapper) {
        if e.kind() != std::io::ErrorKind::NotFound {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    fs::rename(&tmp, &wrapper)
}

/// The slot facts the layout reads.
pub struct LayoutCtx<'a> {
    pub project_root: &'a Path,
    pub wrap: &'a WrapFiles,
    pub package: &'a vm2_crag::package::FsPackageTrust,
    /// `checkCragLicense(projectRoot, {...vm, dataplane:'crag', crag_kernel_version:'v2'}, {},
    /// { preferInstalled: false })` (a payload-key downgrade refuses a select).
    pub check_license: &'a dyn Fn(&Value) -> Value,
    /// `resolveSlotRouting(projectRoot)`: what a slot without its own dataplane inherits.
    pub routing: &'a JsValue,
}

/// Whether a local slot is configured or installed to run CRAG v2 as its active inference
/// dataplane (as opposed to a `wrap` / `cc` slot that only stages `.kin/crag-v2` for the
/// bundled Claude Code auth CLI).
pub fn is_crag_inference_slot(
    env: &vm2_crag::package::PackageEnv,
    vm: &Value,
    routing: &JsValue,
) -> bool {
    vm2_slot::engine::is_active_crag_slot(&vm2_slot::json_bridge::from_serde(vm), routing)
        || crate::rollback::inspect_installed_crag_entry(env, vm)
}

/// Whether the slot has a published CRAG tree that is its inference kernel: only a kernel sync may
/// replace it. Custom-OS slots repair the shared store instead.
pub(crate) fn protects_installed_crag(
    env: &vm2_crag::package::PackageEnv,
    vm: &Value,
    routing: &JsValue,
) -> bool {
    !env.is_custom_os_slot(Some(vm))
        && env
            .installed_root(vm)
            .is_some_and(|p| p.join("manifest.json").is_file())
        && is_crag_inference_slot(env, vm, routing)
}

/// `materializeWrapCli(projectRoot, vm, { uid, gid })`.
pub fn materialize_wrap_cli(
    ctx: &LayoutCtx<'_>,
    vm: &Value,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Value {
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return fail("vm_required", "projectRoot and vm id required");
    }
    let src = match ctx.wrap.template_dir() {
        Ok(d) => d,
        Err(v) => return v,
    };
    let status = vm2_kernelops::wrap::inspect_wrap_cli_dir(&src.to_string_lossy());
    if status.get("ok") != Some(&Value::Bool(true)) {
        return status;
    }
    let dest = wrap_cli_home_dir(ctx.project_root, id);
    // Read before `write_wrapper` below replaces the entry it looks at.
    let active_crag = is_crag_inference_slot(ctx.package.env(), vm, ctx.routing);
    if let Err(e) = fs::create_dir_all(&dest) {
        return fail("wrap_cli_write_failed", e.to_string());
    }
    let r = (|| -> std::io::Result<bool> {
        // installKernelPayload(src, dest, projectRoot)
        let dir_kernel = ctx
            .wrap
            .describe_kernel_payload(&src)
            .ok()
            .and_then(|v| v["path"].as_str().map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty());
        let bin_src = dir_kernel.unwrap_or_else(|| src.join(WRAP_KERNEL_BIN));
        let kernel_changed = if is_file(&bin_src) {
            replace_file(&bin_src, &dest.join(WRAP_KERNEL_BIN))?
        } else {
            false
        };
        let selected_glibc = src.join(WRAP_GLIBC_DIR);
        let glibc_src = if is_dir(&selected_glibc) {
            selected_glibc
        } else {
            ctx.project_root
                .join("share")
                .join("wrap-cli")
                .join(WRAP_GLIBC_DIR)
        };
        if is_dir(&glibc_src) {
            copy_dir(&glibc_src, &dest.join(WRAP_GLIBC_DIR), &["arm64"])?;
        }
        write_wrapper(&dest)?;
        let mut changed = kernel_changed;
        for name in [WRAP_CLI_BIN, CC_NODE_BIN] {
            let from = ctx.wrap.cli_payload_path(name, &src);
            if name == CC_NODE_BIN && !is_file(&from) {
                continue;
            }
            changed = replace_file(&from, &dest.join(name))? || changed;
        }
        Ok(changed)
    })();
    let changed = match r {
        Ok(c) => c,
        Err(e) => return fail("wrap_cli_write_failed", e.to_string()),
    };
    chown_tree(&dest, uid, gid);
    let mut auth_cli_changed = false;
    if !active_crag
        && crate::host::node_id(vm).is_none()
        && !vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm))
        && is_dir(&dest.join(CRAG_V2_DIR))
    {
        let pkg_env = ctx.package.env();
        let arch = pkg_env.slot_arch(vm);
        if pkg_env.package_root(&arch).ok().flatten().is_some() {
            let refreshed = materialize_crag_v2(ctx, vm, uid, gid, false);
            if refreshed.get("ok") == Some(&Value::Bool(true)) {
                auth_cli_changed = refreshed.get("changed") == Some(&Value::Bool(true));
            } else {
                tracing::warn!(
                    vm = %id,
                    code = refreshed["code"].as_str().unwrap_or(""),
                    error = %vm2_cluster::migration::redact_secrets(
                        refreshed["error"].as_str().unwrap_or("")
                    ),
                    "[wrap-cli] CRAG auth CLI refresh failed; the wrap install goes on"
                );
            }
        }
    }
    json!({
        "ok": true,
        "dest": dest.to_string_lossy(),
        "src": src.to_string_lossy(),
        "changed": changed,
        "kernel_changed": changed,
        "auth_cli_changed": auth_cli_changed,
        "glibc_shim": is_dir(&dest.join(WRAP_GLIBC_DIR)),
        "wrapper": is_file(&dest.join(WRAP_KERNEL_WRAPPER)),
        "kernel_bin": is_file(&dest.join(WRAP_KERNEL_BIN)),
    })
}

/// Every regular file under `dir` (`listCragV2Files`), `/`-separated, symlinks refused.
fn list_files(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), Value> {
    let rd = fs::read_dir(dir).map_err(|_| {
        fail(
            "crag_v2_package_missing",
            "CRAG v2 package directory is missing",
        )
    })?;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let st = fs::symlink_metadata(e.path()).map_err(|_| {
            fail(
                "crag_v2_package_missing",
                format!("CRAG v2 package missing {rel}"),
            )
        })?;
        if st.file_type().is_symlink() {
            return Err(fail(
                "crag_v2_symlink",
                format!("CRAG v2 package symlink is not allowed: {rel}"),
            ));
        }
        if st.is_dir() {
            list_files(&e.path(), &rel, out)?;
        } else if st.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

pub(crate) fn copy_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let to = dest.join(e.file_name());
        let ft = e.file_type()?;
        if ft.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else if ft.is_file() {
            fs::copy(e.path(), &to)?;
        }
    }
    Ok(())
}

fn active_claude_dir(dir: &Path) -> String {
    fs::read_to_string(dir.join("manifest.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|m| vm2_crag::package::resolve_manifest_claude_path(&m))
        .map(|(_, _, d)| d)
        .unwrap_or_default()
}

/// `publishCragTree(src, dest, nextClaudePath)`.
pub(crate) fn publish_tree(src: &Path, dest: &Path, next_claude: &str) -> Result<(), Value> {
    let prev_dir = active_claude_dir(dest);
    let next_dir = next_claude.split('/').next().unwrap_or("").to_owned();
    let upgraded = !prev_dir.is_empty() && !next_dir.is_empty() && prev_dir != next_dir;
    let mut next = Vec::new();
    list_files(src, "", &mut next)?;
    for rel in &next {
        replace_file(&src.join(rel), &dest.join(rel))
            .map_err(|e| fail("crag_v2_stage_failed", e.to_string()))?;
    }
    let mut cur = Vec::new();
    list_files(dest, "", &mut cur)?;
    for rel in cur {
        if next.contains(&rel) {
            continue;
        }
        let keep = if upgraded {
            vm2_crag::package::retained_claude_path(&rel, next_claude)
                && rel.starts_with(&format!("{prev_dir}/"))
        } else {
            vm2_crag::package::retained_claude_path(&rel, next_claude)
        };
        if !keep {
            let _ = fs::remove_file(dest.join(&rel));
        }
    }
    if upgraded {
        if let Ok(rd) = fs::read_dir(dest) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let is_claude_dir = n.starts_with("claude-code-") && e.path().is_dir();
                if is_claude_dir && n != next_dir && n != prev_dir {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
        }
    }
    Ok(())
}

/// `materializeCragV2(projectRoot, vm, { uid, gid, select })` for a local slot.
pub fn materialize_crag_v2(
    ctx: &LayoutCtx<'_>,
    vm: &Value,
    uid: Option<u32>,
    gid: Option<u32>,
    select: bool,
) -> Value {
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return fail("vm_required", "projectRoot and vm id required");
    }
    if vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm)) {
        return fail("kernel_codex_unsupported", "请选择 Claude 虚拟机");
    }
    let env = ctx.package.env();
    let arch = env.slot_arch(vm);
    let src = match env.package_root(&arch) {
        Err(e) => return fail(&e, "CRAG 缓存缺少发行清单，请重新拉取"),
        Ok(None) => {
            if arch != "amd64" && env.package_root("amd64").ok().flatten().is_some() {
                return fail(
                    "crag_v2_arch_mismatch",
                    format!(
                        "CRAG v2 arch amd64 does not match {arch}. Select crag-v2-licensed-{arch}.tar.gz in /wrap"
                    ),
                );
            }
            return fail(
                "crag_v2_package_missing",
                format!("CRAG v2 package missing. Select crag-v2-licensed-{arch}.tar.gz in /wrap"),
            );
        }
        Ok(Some(s)) => s,
    };
    let custom_os = env.is_custom_os_slot(Some(vm));
    let store_root_str = env.store_for_arch(&arch);
    let mut opts = vm2_crag::package::VerifyOpts::new(&arch);
    if custom_os {
        opts.allow_unbundled_store = true;
        opts.shared_claude_store_root = store_root_str.clone();
    }
    let verified = match vm2_crag::package::verify_crag_v2_tree(&src, &opts, ctx.package.digests())
    {
        Ok(v) => v,
        Err(e) => return fail(&e.code, e.error),
    };
    if select {
        let mut probe = vm.clone();
        probe["dataplane"] = json!("crag");
        probe["crag_kernel_version"] = json!("v2");
        let licensed = (ctx.check_license)(&probe);
        if licensed.get("ok") != Some(&Value::Bool(true))
            && licensed.get("code").and_then(Value::as_str) == Some("license_payload_key_mismatch")
        {
            return licensed;
        }
    }
    if crate::host::node_id(vm).is_some() {
        return json!({
            "ok": true, "remote": true, "dest": "", "src": src.to_string_lossy(),
            "dataplane": "crag", "kernel_version": "v2", "runtime_variant": "crag-v2",
            "claude_bin": verified.claude_path, "changed": false, "kernel_changed": false,
            "glibc_shim": false, "wrapper": true, "kernel_bin": true,
        });
    }
    let dest = wrap_cli_home_dir(ctx.project_root, id);
    if let Err(e) = fs::create_dir_all(&dest) {
        return fail("crag_v2_stage_failed", e.to_string());
    }
    let tree = dest.join(CRAG_V2_DIR);
    let wrapper_ok = || {
        let w = dest.join(WRAP_KERNEL_WRAPPER);
        fs::symlink_metadata(&w).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            && fs::read_to_string(&w)
                .is_ok_and(|c| c == crate::node_boot::crag_v2_kernel_wrapper_script())
    };
    let would_change = !files_equal(&src.join("manifest.json"), &tree.join("manifest.json"))
        || vm2_crag::package::verify_crag_v2_tree(
            &tree,
            &{
                let mut o = opts.clone();
                o.allow_previous_claude = true;
                o
            },
            ctx.package.digests(),
        )
        .is_err()
        || (select && !wrapper_ok());
    if would_change {
        // stageCragV2Tree: copy to a sibling, verify, then publish over the live tree.
        let staging = dest.join(format!(".{CRAG_V2_DIR}.new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        let staged = (|| -> Result<(), Value> {
            copy_tree(&src, &staging).map_err(|e| fail("crag_v2_stage_failed", e.to_string()))?;
            let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o755));
            vm2_crag::package::verify_crag_v2_tree(&staging, &opts, ctx.package.digests())
                .map_err(|e| fail(&e.code, e.error))?;
            if fs::symlink_metadata(&tree).is_err() {
                fs::rename(&staging, &tree)
                    .map_err(|e| fail("crag_v2_stage_failed", e.to_string()))?;
                return Ok(());
            }
            let backup = dest.join(format!(".{CRAG_V2_DIR}.bak-{}", std::process::id()));
            let _ = fs::remove_dir_all(&backup);
            copy_tree(&tree, &backup).map_err(|e| fail("crag_v2_stage_failed", e.to_string()))?;
            let published = publish_tree(&staging, &tree, &verified.claude_path).and_then(|()| {
                if select {
                    write_crag_wrapper(&dest)
                        .map_err(|e| fail("crag_v2_stage_failed", e.to_string()))
                } else {
                    Ok(())
                }
            });
            if let Err(e) = published {
                let _ = fs::remove_dir_all(&tree);
                let _ = fs::rename(&backup, &tree);
                return Err(e);
            }
            let _ = fs::remove_dir_all(&backup);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&staging);
        if let Err(e) = staged {
            return e;
        }
        if select {
            if let Err(e) = write_crag_wrapper(&dest) {
                return fail("crag_v2_stage_failed", e.to_string());
            }
        }
    } else {
        let _ = fs::set_permissions(&tree, fs::Permissions::from_mode(0o755));
    }
    chown_tree(&dest, uid, gid);
    let kernel = vm.get("kernel").and_then(Value::as_str).unwrap_or("");
    let is_debian13 = vm2_slot::kind::is_crag_debian13_kernel(kernel);
    let sync_store = custom_os
        && !store_root_str.is_empty()
        && (fs::symlink_metadata(&store_root_str).is_ok() || is_debian13);
    let mut store_changed = false;
    let mut store_claude_changed = false;
    let mut store_claude_version = String::new();
    if sync_store {
        match vm2_crag::shared_store::sync_shared_store_crag(
            Path::new(&store_root_str),
            &arch,
            &src,
            ctx.package.digests(),
            &vm2_crag::shared_store::StoreSyncOptions {
                create_if_missing: is_debian13,
                ..Default::default()
            },
        ) {
            Ok(outcome) => {
                store_changed = outcome.changed;
                store_claude_changed = outcome.claude_changed;
                store_claude_version = outcome.claude_version.unwrap_or_default();
            }
            Err(e) => return fail(&e.code, e.error),
        }
    }
    let changed = would_change || store_changed;
    let kernel_changed = select && (would_change || (custom_os && store_changed));
    let mut out = json!({
        "ok": true,
        "dest": dest.to_string_lossy(),
        "src": src.to_string_lossy(),
        "dataplane": "crag",
        "kernel_version": "v2",
        "runtime_variant": "crag-v2",
        "changed": changed,
        "kernel_changed": kernel_changed,
        "glibc_shim": false,
        "wrapper": if would_change { is_file(&dest.join(WRAP_KERNEL_WRAPPER)) } else { true },
        "kernel_bin": if would_change { is_file(&tree.join("crag-v2")) } else { true },
    });
    if sync_store {
        if let Some(m) = out.as_object_mut() {
            m.insert("shared_store_crag_changed".into(), json!(store_changed));
            m.insert(
                "shared_store_claude_changed".into(),
                json!(store_claude_changed),
            );
            if !store_claude_version.is_empty() {
                m.insert(
                    "shared_store_claude_version".into(),
                    json!(store_claude_version),
                );
            }
        }
    }
    out
}

/// `writeCragV2Wrapper(destDir)`.
fn write_crag_wrapper(dest: &Path) -> std::io::Result<()> {
    let wrapper = dest.join(WRAP_KERNEL_WRAPPER);
    let body = crate::node_boot::crag_v2_kernel_wrapper_script();
    if fs::symlink_metadata(&wrapper)
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        && fs::read_to_string(&wrapper).is_ok_and(|c| c == body)
    {
        return Ok(());
    }
    let tmp = dest.join(format!(".{WRAP_KERNEL_WRAPPER}.{}.new", std::process::id()));
    fs::write(&tmp, &body)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    fs::rename(&tmp, &wrapper)
}

/// `materializeSlotDataplane(projectRoot, vm, dataplane, { routing, uid, gid })`.
pub fn materialize_dataplane(
    ctx: &LayoutCtx<'_>,
    vm: &Value,
    dataplane: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Value {
    if dataplane == "crag" {
        materialize_crag_v2(ctx, vm, uid, gid, true)
    } else {
        materialize_wrap_cli(ctx, vm, uid, gid)
    }
}

/// `kernelWouldChange(src, dest)`.
fn kernel_would_change(src: &Path, dest: &Path) -> bool {
    if src.as_os_str().is_empty() || !is_file(src) {
        return false;
    }
    if !is_file(dest) {
        return true;
    }
    if same_file(src, dest) {
        return false;
    }
    !files_equal(src, dest)
}

/// `inspectKernelChanges(projectRoot, [vm], { routing })` for one slot (check-only; the item
/// without `id` / `dataplane`, which the fleet adds). Native arm64 CLI capture is not ported
/// (H-6); local custom-OS shared-store drift is checked via `shared_store_crag_would_change`.
pub fn inspect_kernel_change(ctx: &LayoutCtx<'_>, vm: &Value, dataplane: &str) -> Value {
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let dest = wrap_cli_home_dir(ctx.project_root, id);
    let pending = vm
        .get("kernel_restart_pending")
        .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v != "" && v != 0);
    if dataplane == "crag" {
        let fail = |code: &str| json!({ "kernel_version": "v2", "ok": false, "code": code, "kernel_changed": false });
        let env = ctx.package.env();
        let arch = env.slot_arch(vm);
        // Node's order: the package-root throw, then the placement, then a missing package.
        let src = match env.package_root(&arch) {
            Err(code) => return fail(&code),
            Ok(_) if vm.get("node_platform").and_then(Value::as_str) == Some("darwin") => {
                return fail("crag_v2_unsupported_placement");
            }
            Ok(None) => {
                let code = if arch != "amd64" && env.package_root("amd64").ok().flatten().is_some()
                {
                    "crag_v2_arch_mismatch"
                } else {
                    "crag_v2_package_missing"
                };
                return fail(code);
            }
            Ok(Some(s)) => s,
        };
        let custom_os = env.is_custom_os_slot(Some(vm));
        let store_root_str = env.store_for_arch(&arch);
        let mut opts = vm2_crag::package::VerifyOpts::new(&arch);
        if custom_os {
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = store_root_str.clone();
        }
        if let Err(e) = vm2_crag::package::verify_crag_v2_tree(&src, &opts, ctx.package.digests()) {
            return fail(&e.code);
        }
        let cluster = crate::host::node_id(vm).is_some();
        let changed = if cluster {
            false
        } else {
            let tree = dest.join(CRAG_V2_DIR);
            let mut prev = opts.clone();
            prev.allow_previous_claude = true;
            let wrapper = dest.join(WRAP_KERNEL_WRAPPER);
            let kernel = vm.get("kernel").and_then(Value::as_str).unwrap_or("");
            let is_debian13 = vm2_slot::kind::is_crag_debian13_kernel(kernel);
            let store_changed = custom_os
                && !store_root_str.is_empty()
                && (fs::symlink_metadata(&store_root_str).is_ok() || is_debian13)
                && vm2_crag::shared_store::shared_store_crag_would_change(
                    &src,
                    Path::new(&store_root_str),
                    &opts,
                    ctx.package.digests(),
                );
            !files_equal(&src.join("manifest.json"), &tree.join("manifest.json"))
                || vm2_crag::package::verify_crag_v2_tree(&tree, &prev, ctx.package.digests())
                    .is_err()
                || !(fs::symlink_metadata(&wrapper)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    && fs::read_to_string(&wrapper)
                        .is_ok_and(|c| c == crate::node_boot::crag_v2_kernel_wrapper_script()))
                || store_changed
                || pending
        };
        return json!({ "kernel_version": "v2", "ok": true, "kernel_changed": changed });
    }
    let sample = ctx.wrap.describe();
    if sample.get("ok") != Some(&Value::Bool(true)) {
        return json!({ "ok": false, "code": sample.get("code").cloned().unwrap_or(Value::Null), "kernel_changed": false });
    }
    let dir = std::path::PathBuf::from(sample.get("dir").and_then(Value::as_str).unwrap_or(""));
    let mut pairs: Vec<(std::path::PathBuf, std::path::PathBuf)> =
        vm2_kernelops::wrap::WRAP_CLI_FILES
            .iter()
            .map(|n| (dir.join(n), dest.join(n)))
            .collect();
    let kernel_src = ctx.wrap.kernel_payload_path(&dir).unwrap_or_default();
    pairs.push((kernel_src, dest.join(WRAP_KERNEL_BIN)));
    let changed = pairs.iter().any(|(s, d)| kernel_would_change(s, d)) || pending;
    json!({ "ok": true, "kernel_changed": changed })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_crag::kernel_catalog::CatalogEnv;
    use vm2_crag::package::{FsPackageTrust, PackageEnv};

    fn temp_root(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vm2-mat-{tag}-{}-{}",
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

    pub(crate) fn seed_signed_crag_pkg(dir: &Path) {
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

    fn make_pkg_and_wrap(root: &Path) -> (FsPackageTrust, WrapFiles) {
        let pkg_env = PackageEnv {
            project_root: root.to_path_buf(),
            host_arch: "amd64".into(),
            docker_default_platform: String::new(),
            crag_v2_root: String::new(),
            os_runtime_mode: String::new(),
            shared_store_dir: String::new(),
        };
        let wrap = WrapFiles {
            catalog: CatalogEnv {
                package: pkg_env.clone(),
                wrap_cli_root: String::new(),
                kernel_bin: String::new(),
            },
            native_cli_capture: false,
            now_ms: || 1_700_000_000_000,
        };
        (FsPackageTrust::new(pkg_env), wrap)
    }

    #[test]
    fn docker_platform_selects_the_same_crag_package_store_and_image() {
        let platform = "linux/arm64/v8";
        let env = vm2_slot::env::SlotEnv::empty().with("DOCKER_DEFAULT_PLATFORM", platform);
        let package = vm2_crag::package::PackageEnv {
            host_arch: "amd64".into(),
            docker_default_platform: platform.into(),
            ..vm2_crag::package::PackageEnv::from_process(std::path::PathBuf::new())
        };
        let vm = json!({"dataplane": "crag", "kernel": "debian-12", "runtime": {"type": "docker"}});
        let image = vm2_slot::naming::docker_slot_image(
            &vm2_slot::json_bridge::from_serde(&vm),
            &vm2_slot::jscompat_local::json::JsValue::Null,
            &env,
        );
        assert_eq!(package.slot_arch(&vm), "arm64");
        assert!(image.ends_with("-arm64"));
        assert!(
            package
                .store_for_arch(&package.slot_arch(&vm))
                .ends_with("/arm64")
        );
        assert_eq!(package.slot_arch(&json!({"node_id": "remote"})), "amd64");
    }

    #[test]
    fn materialize_crag_v2_auto_creates_and_heals_shared_store_for_local_crag_debian13_docker() {
        let root = temp_root("sync");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let vm = json!({
            "id": "slot-d13",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
        });

        let store = root.join("store");
        assert!(!store.exists(), "store must start absent");

        // 1. Fresh materialize auto-creates <project>/store and syncs crag + claude
        let r1 = materialize_crag_v2(&ctx, &vm, None, None, true);
        assert_eq!(r1["ok"], true, "materialize failed: {r1}");
        assert_eq!(r1["changed"], true);
        assert_eq!(r1["kernel_changed"], true);
        assert_eq!(r1["shared_store_crag_changed"], true);
        assert_eq!(r1["shared_store_claude_changed"], true);
        assert_eq!(r1["shared_store_claude_version"], "2.1.321");
        let claude_bin = vm2_crag::shared_store::resolve_shared_store_claude_current_bin(&store)
            .expect("store/claude/current must resolve after materialize");
        assert_eq!(
            fs::metadata(&claude_bin).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // 2. Idempotent inspect and re-materialize
        let i1 = inspect_kernel_change(&ctx, &vm, "crag");
        assert_eq!(i1["ok"], true);
        assert_eq!(i1["kernel_changed"], false);
        let r2 = materialize_crag_v2(&ctx, &vm, None, None, true);
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["changed"], false);
        assert_eq!(r2["shared_store_crag_changed"], false);
        assert_eq!(r2["shared_store_claude_changed"], false);

        // 3. Removing store/claude/current is detected by inspect_kernel_change and healed by materialize(select=false)
        fs::remove_file(store.join("claude/current")).unwrap();
        let i2 = inspect_kernel_change(&ctx, &vm, "crag");
        assert_eq!(i2["ok"], true);
        assert_eq!(
            i2["kernel_changed"], true,
            "missing store/claude/current must be reported as drift"
        );
        let r3 = materialize_crag_v2(&ctx, &vm, None, None, false);
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["changed"], true);
        assert_eq!(r3["shared_store_claude_changed"], true);
        assert!(vm2_crag::shared_store::resolve_shared_store_claude_current_bin(&store).is_some());
        let i3 = inspect_kernel_change(&ctx, &vm, "crag");
        assert_eq!(i3["kernel_changed"], false);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn materialize_crag_v2_surfaces_shared_store_error_when_store_path_blocked() {
        let root = temp_root("blocked");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        fs::write(root.join("store"), b"not-a-dir").unwrap();

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let vm = json!({
            "id": "slot-blocked",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
        });

        let r = materialize_crag_v2(&ctx, &vm, None, None, true);
        assert_eq!(r["ok"], false, "blocked store must fail closed: {r}");
        assert_eq!(r["code"], "crag_v2_store_claude_sync_failed");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn materialize_wrap_cli_refreshes_existing_auth_crag_without_kernel_changed() {
        let root = temp_root("wrap-auth-refresh");
        let wrap_src = root.join("share/wrap-cli");
        fs::create_dir_all(&wrap_src).unwrap();
        fs::write(wrap_src.join(WRAP_CLI_BIN), b"#!/bin/sh\necho cli\n").unwrap();
        fs::write(wrap_src.join(WRAP_KERNEL_BIN), fake_elf64(b"wrap-kernel")).unwrap();

        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let vm = json!({
            "id": "slot-wrap-refresh",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
        });

        // First materialize installs wrap files; no .kin/crag-v2 exists yet.
        let r1 = materialize_wrap_cli(&ctx, &vm, None, None);
        assert_eq!(r1["ok"], true, "{r1}");
        assert_eq!(r1["kernel_changed"], true);
        assert_eq!(r1["auth_cli_changed"], false);

        // Seed a legacy unsigned .kin/crag-v2 tree (like an older auth staging).
        let dest = wrap_cli_home_dir(&root, "slot-wrap-refresh");
        let crag_tree = dest.join(CRAG_V2_DIR);
        fs::create_dir_all(crag_tree.join("claude-code-2.1.321")).unwrap();
        fs::write(crag_tree.join("crag-v2"), fake_elf64(b"legacy")).unwrap();
        fs::write(
            crag_tree.join("claude-code-2.1.321/claude"),
            fake_elf64(b"legacy-claude"),
        )
        .unwrap();
        fs::write(
            crag_tree.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "family": "crag",
                "version": "v2",
                "software_version": "3.1.3",
                "arch": "amd64",
                "entrypoint": "crag-v2",
                "encrypted": true,
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude",
                },
                "sha256": {}
            }))
            .unwrap(),
        )
        .unwrap();

        // Second materialize refreshes .kin/crag-v2 without flipping kernel_changed or kin-kernel.
        let r2 = materialize_wrap_cli(&ctx, &vm, None, None);
        assert_eq!(r2["ok"], true, "{r2}");
        assert_eq!(
            r2["kernel_changed"], false,
            "refreshing auth CLI must not report kernel_changed"
        );
        assert_eq!(r2["auth_cli_changed"], true);
        assert_eq!(
            fs::read_to_string(dest.join(WRAP_KERNEL_WRAPPER)).unwrap(),
            vm2_kernelops::wrap::wrap_kernel_wrapper_script(),
            "wrap kin-kernel wrapper must stay intact"
        );
        let mut opts = vm2_crag::package::VerifyOpts::new("amd64");
        opts.allow_previous_claude = true;
        vm2_crag::package::verify_crag_v2_tree(&crag_tree, &opts, package.digests())
            .expect("refreshed auth CRAG tree must verify");

        // The same drift on a slot that runs CRAG through the global routing is left alone: that
        // tree is its inference kernel.
        let stale = b"{\"family\":\"crag\"}";
        fs::write(crag_tree.join("manifest.json"), stale).unwrap();
        let crag_routing =
            vm2_slot::json_bridge::from_serde(&json!({ "inference": { "dataplane": "crag" } }));
        let ctx = LayoutCtx {
            routing: &crag_routing,
            ..ctx
        };
        let inherited = json!({
            "id": "slot-wrap-refresh",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
        });
        let r3 = materialize_wrap_cli(&ctx, &inherited, None, None);
        assert_eq!(r3["ok"], true, "{r3}");
        assert_eq!(r3["auth_cli_changed"], false);
        assert_eq!(fs::read(crag_tree.join("manifest.json")).unwrap(), stale);

        let _ = fs::remove_dir_all(&root);
    }

    /// The kernel switch keeps `kernel_installation`; the slot's CRAG tree is only the auth CLI
    /// again, for the official Claude Code bootstrap and for a wrap sync.
    #[test]
    fn a_slot_switched_back_to_wrap_gets_its_auth_crag_repaired() {
        let root = temp_root("wrap-again");
        let wrap_src = root.join("share/wrap-cli");
        fs::create_dir_all(&wrap_src).unwrap();
        fs::write(wrap_src.join(WRAP_CLI_BIN), b"#!/bin/sh\necho cli\n").unwrap();
        fs::write(wrap_src.join(WRAP_KERNEL_BIN), fake_elf64(b"wrap-kernel")).unwrap();
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let mut vm = json!({
            "id": "slot-wrap-again",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "crag",
            "kernel_installation": { "kernel": "crag" },
        });
        let r = materialize_crag_v2(&ctx, &vm, None, None, true);
        assert_eq!(r["ok"], true, "{r}");
        assert!(protects_installed_crag(package.env(), &vm, ctx.routing));

        vm["dataplane"] = json!("wrap");
        let r = materialize_wrap_cli(&ctx, &vm, None, None);
        assert_eq!(r["ok"], true, "{r}");

        // Official Claude Code bootstrap: the native binary is gone and may be staged again.
        let tree = wrap_cli_home_dir(&root, "slot-wrap-again").join(CRAG_V2_DIR);
        let claude = tree.join("claude-code-2.1.321/claude");
        fs::remove_file(&claude).unwrap();
        assert!(!protects_installed_crag(package.env(), &vm, ctx.routing));
        let r = materialize_crag_v2(&ctx, &vm, None, None, false);
        assert_eq!(r["ok"], true, "{r}");
        assert!(claude.is_file());

        // Wrap sync: the same damage is repaired along with the wrap files.
        fs::remove_file(&claude).unwrap();
        let r = materialize_wrap_cli(&ctx, &vm, None, None);
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["auth_cli_changed"], true);
        assert!(claude.is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
