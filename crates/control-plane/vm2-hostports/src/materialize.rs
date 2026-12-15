//! Kernel payload layout in a local slot's home (`src/lib/vm/wrap-cli-runtime.mjs`):
//! `materializeSlotDataplane` / `materializeResolvedKernel` → `materializeWrapCli` (:2061) or
//! `materializeCragV2` (:1598), into `<project>/vms/<id>/cli-home/.kin`.
//!
//! Files are replaced by rename over the live path (a file bind mount survives), unchanged files
//! are left alone (byte compare), the tree is chowned to the slot owner. A CRAG tree is staged in
//! a sibling directory, verified (`verify_crag_v2_tree`), then published file by file with a
//! backup for rollback (`stageCragV2Tree` / `publishCragTree`).
//!
//! Not ported (DIFFERENCES H-6): the arm64 native CLI (`KIN_NATIVE_CLI_ROOT`, arm64 hosts only),
//! the custom-OS shared-store CRAG sync (`syncSharedStoreCrag`) and `KIN_KVM_CRAG_PREINSTALL`.
//! Cluster (node) slots answer `{ ok, remote: true }` like Node: their tree goes with the push.

use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use vm2_kernelops::wrap::{
    CC_NODE_BIN, WRAP_CLI_BIN, WRAP_GLIBC_DIR, WRAP_KERNEL_BIN, WRAP_KERNEL_WRAPPER, WrapFiles,
};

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
    json!({
        "ok": true,
        "dest": dest.to_string_lossy(),
        "src": src.to_string_lossy(),
        "changed": changed,
        "kernel_changed": changed,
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
                    format!("CRAG v2 arch amd64 does not match {arch}"),
                );
            }
            return fail(
                "crag_v2_package_missing",
                "CRAG v2 package missing (share/crag/kernels/v2/<arch> or KIN_CRAG_V2_ROOT)",
            );
        }
        Ok(Some(s)) => s,
    };
    let opts = vm2_crag::package::VerifyOpts::new(&arch);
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
                let mut o = vm2_crag::package::VerifyOpts::new(&arch);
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
            vm2_crag::package::verify_crag_v2_tree(
                &staging,
                &vm2_crag::package::VerifyOpts::new(&arch),
                ctx.package.digests(),
            )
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
    json!({
        "ok": true,
        "dest": dest.to_string_lossy(),
        "src": src.to_string_lossy(),
        "dataplane": "crag",
        "kernel_version": "v2",
        "runtime_variant": "crag-v2",
        "changed": would_change,
        "kernel_changed": select && would_change,
        "glibc_shim": false,
        "wrapper": if would_change { is_file(&dest.join(WRAP_KERNEL_WRAPPER)) } else { true },
        "kernel_bin": if would_change { is_file(&tree.join("crag-v2")) } else { true },
    })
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
/// without `id` / `dataplane`, which the fleet adds). Native CLI capture and the custom-OS shared
/// store are not ported (H-6): an arm64 native CLI slot or a shared-store slot is reported from
/// its own tree only.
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
        let mut opts = vm2_crag::package::VerifyOpts::new(&arch);
        if env.is_custom_os_slot(Some(vm)) {
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = env.shared_store_dir();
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
            !files_equal(&src.join("manifest.json"), &tree.join("manifest.json"))
                || vm2_crag::package::verify_crag_v2_tree(&tree, &prev, ctx.package.digests())
                    .is_err()
                || !(fs::symlink_metadata(&wrapper)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    && fs::read_to_string(&wrapper)
                        .is_ok_and(|c| c == crate::node_boot::crag_v2_kernel_wrapper_script()))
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
