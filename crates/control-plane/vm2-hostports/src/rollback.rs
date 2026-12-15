//! CRAG rollback copy — port of `vm/kernel-install.mjs` `prepareCragRollback` (:154) and
//! `restoreCragRollback` (:184), with the pieces they call: `manifestDigest`,
//! `cragVerifyOptsForVm`, `inspectInstalledCragEntry` (vm-runtime.mjs:1928) and
//! `stageCragV2Tree` + `restoreDirectoryContents` (wrap-cli-runtime.mjs:818-881).
//!
//! Before an install replaces a slot's verified CRAG tree, only the *distribution* files
//! (`manifest.json` + every file the manifest hashes — never a license, roster or identity) are
//! copied to `vms/<id>/crag-rollback-XXXXXX/package` and verified (same manifest digest, full
//! tree verification). If the new kernel then fails, the copy is re-verified, staged back over the
//! slot tree, the record's kernel selection restored and the slot booted; it is marked running
//! only after an authenticated kernel health check and an unchanged manifest digest — otherwise
//! the slot is stopped with its restart policy suspended (the backup is kept for an operator).
//!
//! The shared-store CRAG sync of custom-OS slots (`syncSharedStoreCrag`) is not ported (H-6):
//! a custom-erofs KVM slot whose host shared store exists is not restored (Node would refuse when
//! that sync fails; here it is never attempted), other custom-OS slots restore their own tree.
//! Tests: `tests/rollback_golden.rs` (Node oracle, `tests/golden/rollback.json`).

use crate::BoxFut;
use crate::materialize::{CRAG_V2_DIR, copy_tree, publish_tree};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use vm2_crag::package::{DigestCache, FsPackageTrust, PackageEnv, VerifyOpts, verify_crag_v2_tree};
use vm2_kernelops::install::Rollback;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};

pub const UNVERIFIED: &str = "crag_rollback_unverified";

/// `manifestDigest(root)`.
pub fn manifest_digest(root: &Path) -> std::io::Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(
        root.join("manifest.json"),
    )?)))
}

/// `cragVerifyOptsForVm(projectRoot, vm, slotArch)`.
pub fn verify_opts_for_vm(env: &PackageEnv, vm: &Value) -> VerifyOpts {
    let mut o = VerifyOpts::new(&env.slot_arch(vm));
    if env.is_custom_os_slot(Some(vm)) {
        o.allow_unbundled_store = true;
        o.shared_claude_store_root = env.shared_store_dir();
    }
    o
}

/// `inspectInstalledCragEntry(projectRoot, vm).ok`: the slot's CRAG tree exists and its
/// `kin-kernel` selector is the CRAG wrapper (executable regular file, exact bytes).
pub fn inspect_installed_crag_entry(env: &PackageEnv, vm: &Value) -> bool {
    let Some(installed) = env.installed_root(vm) else {
        return false;
    };
    let Some(dir) = installed.parent() else {
        return false;
    };
    let wrapper = dir.join(vm2_kernelops::wrap::WRAP_KERNEL_WRAPPER);
    fs::symlink_metadata(&wrapper).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        && fs::read_to_string(&wrapper)
            .is_ok_and(|c| c == crate::node_boot::crag_v2_kernel_wrapper_script())
}

/// `fs.mkdtempSync(prefix)`: `<prefix>XXXXXX`, mode 0700.
fn mkdtemp(prefix: &Path) -> std::io::Result<PathBuf> {
    let template = format!("{}XXXXXX", prefix.to_string_lossy());
    let mut buf = std::ffi::CString::new(template)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?
        .into_bytes_with_nul();
    // SAFETY: `buf` is a writable NUL-terminated template ending in XXXXXX.
    let p = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
    if p.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    buf.pop();
    Ok(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

/// `prepareCragRollback(projectRoot, vm, routing, licenseCheck)`: `Ok(None)` when the slot has
/// no CRAG to fall back to; `Err(crag_rollback_unverified)` when it has one that cannot be
/// verified (the install must not proceed without a way back).
pub fn prepare_crag_rollback(
    project_root: &Path,
    trust: &FsPackageTrust,
    vm: &Value,
    license_check: &dyn Fn(&Value) -> Value,
) -> Result<Option<Rollback>, String> {
    let env = trust.env();
    let dest = env.installed_root(vm);
    let crag_selected = vm
        .get("kernel_installation")
        .and_then(|k| k.get("kernel"))
        .and_then(Value::as_str)
        == Some("crag");
    if dest.is_none() && !crag_selected {
        return Ok(None);
    }
    let opts = verify_opts_for_vm(env, vm);
    let verified = dest.as_ref().and_then(|d| {
        let mut o = opts.clone();
        o.allow_previous_claude = true;
        verify_crag_v2_tree(d, &o, trust.digests()).ok()
    });
    let grant = license_check(vm);
    let (Some(dest), Some(verified)) = (dest, verified) else {
        return Err(UNVERIFIED.into());
    };
    if grant.get("ok") != Some(&Value::Bool(true)) || !inspect_installed_crag_entry(env, vm) {
        return Err(UNVERIFIED.into());
    }
    let digest = manifest_digest(&dest).map_err(|_| UNVERIFIED.to_owned())?;
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let backup = mkdtemp(&project_root.join("vms").join(id).join("crag-rollback-"))
        .map_err(|_| UNVERIFIED.to_owned())?;
    let pkg = backup.join("package");
    let copied = (|| -> Result<(), String> {
        let mut rels = vec!["manifest.json".to_owned()];
        if let Some(m) = verified.manifest.get("sha256").and_then(Value::as_object) {
            rels.extend(m.keys().cloned());
        }
        for rel in rels {
            let out = pkg.join(&rel);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::copy(dest.join(&rel), &out).map_err(|e| e.to_string())?;
        }
        let same = manifest_digest(&pkg).is_ok_and(|d| d == digest);
        if !same || verify_crag_v2_tree(&pkg, &opts, trust.digests()).is_err() {
            return Err(UNVERIFIED.into());
        }
        Ok(())
    })();
    match copied {
        Ok(()) => Ok(Some(Rollback { backup, digest })),
        Err(e) => {
            let _ = fs::remove_dir_all(&backup);
            Err(if e == UNVERIFIED {
                e
            } else {
                UNVERIFIED.into()
            })
        }
    }
}

/// `restoreDirectoryContents(backup, dest)`.
fn restore_directory_contents(backup: &Path, dest: &Path) -> std::io::Result<()> {
    for e in fs::read_dir(dest)? {
        let p = e?.path();
        let _ = if p.is_dir() && !p.is_symlink() {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
    }
    copy_tree(backup, dest)
}

/// `stageCragV2Tree(src, dest, opts)` followed by `commit()`: copy to a sibling, verify, then
/// publish over the live tree (its contents restored on a failed publish).
pub fn stage_crag_v2_tree(
    src: &Path,
    dest: &Path,
    opts: &VerifyOpts,
    digests: &DigestCache,
) -> Result<(), String> {
    let parent = dest.parent().unwrap_or(Path::new("/"));
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staging = mkdtemp(&parent.join(format!(".{name}.new-"))).map_err(|e| e.to_string())?;
    let r = (|| -> Result<(), String> {
        copy_tree(src, &staging).map_err(|e| e.to_string())?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let verified = verify_crag_v2_tree(&staging, opts, digests).map_err(|e| e.code)?;
        if fs::symlink_metadata(dest).is_err() {
            return fs::rename(&staging, dest).map_err(|e| e.to_string());
        }
        let backup = PathBuf::from(format!("{}.bak", staging.to_string_lossy()));
        copy_tree(dest, &backup).map_err(|e| e.to_string())?;
        if let Err(e) = publish_tree(&staging, dest, &verified.claude_path) {
            let _ = restore_directory_contents(&backup, dest);
            let _ = fs::remove_dir_all(&backup);
            return Err(e
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("crag_v2_stage_failed")
                .to_owned());
        }
        // commit(): the published tree stays, the backup goes.
        let _ = fs::remove_dir_all(&backup);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging);
    r
}

/// What `restoreCragRollback` drives (Node's `ops.*` and the module functions it falls back to).
pub trait RestoreOps: Send + Sync {
    /// `getVm(projectRoot, id)`.
    fn read_record(&self, id: &str) -> Option<Value>;
    /// `patchVmRecord(projectRoot, id, fn)` → the saved record (`None` = no record / failed).
    fn patch_record<'a>(
        &'a self,
        id: &'a str,
        f: Box<dyn FnOnce(&mut JsObject) + Send + 'a>,
    ) -> BoxFut<'a, Option<Value>>;
    /// `stopSlot(vm)`.
    fn stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `suspendVmRuntimeRestart(vm)`.
    fn suspend_restart<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `checkCragLicense(projectRoot, vm, routing, { preferInstalled: true })`.
    fn check_license(&self, vm: &Value) -> Value;
    /// `startSlotReady(vm, projectRoot, { routing, allowMissingCredential, useInstalledCrag })`.
    fn start<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `restartRustKernel(slotExec(projectRoot, vm), { allowMissingCredential: true })`.
    fn restart_kernel<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `rustKernelHealth(slotExec(projectRoot, vm), { requireInternalToken: true })`.
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `vmHasSchedulableCredential(record, projectRoot)`.
    fn has_credential(&self, record: &Value) -> bool;
    /// `isCustomKvmMode({ vm })`.
    fn is_custom_kvm(&self, vm: &Value) -> bool;
    fn now_ms(&self) -> i64;
}

/// `restoreCragRollback({ projectRoot, vm, rollback, routing, ops, bootAttempted, hotReload })`
/// → the running record, or `None` (slot left stopped with restarts suspended when it was booted).
pub async fn restore_crag_rollback(
    trust: &FsPackageTrust,
    ops: &dyn RestoreOps,
    vm: &Value,
    rollback: &Rollback,
    boot_attempted: bool,
    hot_reload: bool,
) -> Option<Value> {
    let env = trust.env();
    let id = vm
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let current = ops.read_record(&id)?;
    if boot_attempted && !hot_reload {
        if ops.stop(&current).await.get("ok") != Some(&Value::Bool(true)) {
            return None;
        }
        if ops.suspend_restart(&current).await.get("ok") != Some(&Value::Bool(true)) {
            return None;
        }
    }
    let pkg = rollback.backup.join("package");
    let dest = crate::materialize::wrap_cli_home_dir(&env.project_root, &id).join(CRAG_V2_DIR);
    let opts = verify_opts_for_vm(env, vm);
    if verify_crag_v2_tree(&pkg, &opts, trust.digests()).is_err()
        || manifest_digest(&pkg).ok().as_deref() != Some(rollback.digest.as_str())
    {
        return None;
    }
    stage_crag_v2_tree(&pkg, &dest, &opts, trust.digests()).ok()?;
    let node = vm
        .get("node_id")
        .is_some_and(|n| !matches!(n, Value::Null | Value::Bool(false)) && n != "");
    if env.is_custom_os_slot(Some(vm)) && !node {
        let store = env.shared_store_dir();
        if !store.is_empty() && Path::new(&store).exists() && ops.is_custom_kvm(vm) {
            // syncSharedStoreCrag is not ported (H-6): never boot a custom-erofs guest whose
            // shared store still carries the failed CRAG.
            return None;
        }
    }
    let checked = ops.check_license(vm);
    if checked.get("ok") != Some(&Value::Bool(true))
        || manifest_digest(&dest).ok().as_deref() != Some(rollback.digest.as_str())
    {
        return None;
    }
    let original = from_serde(vm);
    let prior = ops
        .patch_record(
            &id,
            Box::new(move |record: &mut JsObject| {
                for key in ["dataplane", "crag_kernel_version", "kernel_installation"] {
                    match original.get(key) {
                        Some(v) => record.set(key, v.clone()),
                        None => {
                            record.remove(key);
                        }
                    }
                }
            }),
        )
        .await?;
    let boot = if hot_reload {
        let rust = ops.restart_kernel(&prior).await;
        let ok = rust.get("ok") == Some(&Value::Bool(true));
        serde_json::json!({ "ok": ok, "rust_ok": ok, "rust": rust })
    } else {
        ops.start(&prior).await
    };
    let rust_ok = boot.get("rust").and_then(|r| r.get("ok")) == Some(&Value::Bool(true))
        && boot.get("rust").and_then(|r| r.get("skipped")) != Some(&Value::Bool(true));
    if vm2_kernelops::install::healthy(&boot)
        && rust_ok
        && manifest_digest(&dest).ok().as_deref() == Some(rollback.digest.as_str())
    {
        let mut probe = prior.clone();
        let rt = boot
            .get("runtime")
            .filter(|v| truthy(v))
            .or_else(|| {
                boot.get("docker")
                    .and_then(|d| d.get("runtime"))
                    .filter(|v| truthy(v))
            })
            .or_else(|| prior.get("runtime"))
            .cloned();
        if let (Some(rt), Some(o)) = (rt, probe.as_object_mut()) {
            o.insert("runtime".into(), rt);
        }
        let health = ops.health(&probe).await;
        let cli_pid = health.get("cli_pid").map(js_number).unwrap_or(f64::NAN);
        if health.get("internalTokenAuthenticated") == Some(&Value::Bool(true))
            && vm2_kernelops::health::reachable(&health)
            && (health.get("execution_mode").and_then(Value::as_str) == Some("v2_process_pool")
                || cli_pid > 0.0)
        {
            let now = ops.now_ms();
            let boot2 = boot.clone();
            let running = ops
                .patch_record(
                    &id,
                    Box::new(move |record: &mut JsObject| {
                        let has = ops.has_credential(&to_serde(&JsValue::Object(record.clone())));
                        vm2_kernelops::install::mark_running(record, &boot2, has, now);
                    }),
                )
                .await;
            if running.is_some() {
                return running;
            }
        }
    }
    if ops.stop(&prior).await.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    let _ = ops.suspend_restart(&prior).await;
    None
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `Number(v)`.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => vm2_slot::jscompat_local::json::js_string_to_number(s),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}
