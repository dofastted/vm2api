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

pub fn manifest_digest(root: &Path) -> std::io::Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(
        root.join("manifest.json"),
    )?)))
}

pub fn verify_opts_for_vm(env: &PackageEnv, vm: &Value) -> VerifyOpts {
    let mut o = VerifyOpts::new(&env.slot_arch(vm));
    if env.is_custom_os_slot(Some(vm)) {
        o.allow_unbundled_store = true;
        o.shared_claude_store_root = env.store_for_arch(&env.slot_arch(vm));
    }
    o
}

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

/// `Ok(None)` if no CRAG to back up; `Err` if installed CRAG fails verification (block upgrade).
pub fn prepare_crag_rollback(
    project_root: &Path,
    trust: &FsPackageTrust,
    vm: &Value,
    routing: &JsValue,
    license_check: &dyn Fn(&Value) -> Value,
) -> Result<Option<Rollback>, String> {
    let env = trust.env();
    let dest = env.installed_root(vm);
    let crag_slot = crate::materialize::is_crag_inference_slot(env, vm, routing);
    if !crag_slot {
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
        let _ = fs::remove_dir_all(&backup);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging);
    r
}

pub trait RestoreOps: Send + Sync {
    fn read_record(&self, id: &str) -> Option<Value>;
    fn patch_record<'a>(
        &'a self,
        id: &'a str,
        f: Box<dyn FnOnce(&mut JsObject) + Send + 'a>,
    ) -> BoxFut<'a, Option<Value>>;
    fn stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    fn suspend_restart<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    fn check_license(&self, vm: &Value) -> Value;
    fn start<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    fn restart_kernel<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    fn has_credential(&self, record: &Value) -> bool;
    fn is_custom_kvm(&self, vm: &Value) -> bool;
    fn now_ms(&self) -> i64;
}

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
        let store = env.store_for_arch(&env.slot_arch(vm));
        let kernel = vm.get("kernel").and_then(Value::as_str).unwrap_or("");
        let is_debian13 = vm2_slot::kind::is_crag_debian13_kernel(kernel);
        if !store.is_empty() && (fs::symlink_metadata(&store).is_ok() || is_debian13) {
            let sync = vm2_crag::shared_store::sync_shared_store_crag(
                Path::new(&store),
                &env.slot_arch(vm),
                &pkg,
                trust.digests(),
                &vm2_crag::shared_store::StoreSyncOptions {
                    create_if_missing: is_debian13,
                    allow_previous_claude: true,
                    ..Default::default()
                },
            );
            if sync.is_err() && (ops.is_custom_kvm(vm) || is_debian13) {
                return None;
            }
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

fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => vm2_slot::jscompat_local::json::js_string_to_number(s),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_crag::package::PackageEnv;

    fn temp_root(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vm2-rollback-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct StubRestoreOps {
        record: Mutex<Value>,
        observed_claude_on_start: Mutex<Option<String>>,
        store_dir: PathBuf,
    }

    impl RestoreOps for StubRestoreOps {
        fn read_record(&self, _id: &str) -> Option<Value> {
            Some(self.record.lock().unwrap().clone())
        }
        fn patch_record<'a>(
            &'a self,
            _id: &'a str,
            f: Box<dyn FnOnce(&mut JsObject) + Send + 'a>,
        ) -> BoxFut<'a, Option<Value>> {
            Box::pin(async move {
                let mut g = self.record.lock().unwrap();
                let mut o = match from_serde(&g) {
                    JsValue::Object(o) => o,
                    _ => JsObject::new(),
                };
                f(&mut o);
                *g = to_serde(&JsValue::Object(o));
                Some(g.clone())
            })
        }
        fn stop<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": true }) })
        }
        fn suspend_restart<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": true }) })
        }
        fn check_license(&self, _vm: &Value) -> Value {
            json!({ "ok": true })
        }
        fn start<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async move {
                let link = vm2_crag::shared_store::read_shared_store_claude_symlink(
                    &self.store_dir.join("claude/current"),
                );
                *self.observed_claude_on_start.lock().unwrap() = link;
                json!({
                    "ok": true,
                    "rust_ok": true,
                    "rust": { "ok": true },
                    "runtime": { "stopped": false }
                })
            })
        }
        fn restart_kernel<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": true }) })
        }
        fn health<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async {
                json!({
                    "ok": true,
                    "healthy": true,
                    "internalTokenAuthenticated": true,
                    "execution_mode": "v2_process_pool",
                    "cli_pid": 4242
                })
            })
        }
        fn has_credential(&self, _record: &Value) -> bool {
            true
        }
        fn is_custom_kvm(&self, _vm: &Value) -> bool {
            false
        }
        fn now_ms(&self) -> i64 {
            1_700_000_000_000
        }
    }

    #[tokio::test]
    async fn restore_crag_rollback_resyncs_shared_store_and_fails_closed_when_blocked_for_debian13_docker()
     {
        let root = temp_root("debian13-docker");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        crate::materialize::tests::seed_signed_crag_pkg(&pkg_dir);

        let vm = json!({
            "id": "vm-rb1",
            "kernel": "crag-debian13",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "runtime": { "type": "docker", "arch": "amd64" },
        });
        let trust = FsPackageTrust::new(PackageEnv {
            project_root: root.clone(),
            host_arch: "amd64".into(),
            docker_default_platform: String::new(),
            crag_v2_root: String::new(),
            os_runtime_mode: String::new(),
            shared_store_dir: String::new(),
        });

        let kin_dir = crate::materialize::wrap_cli_home_dir(&root, "vm-rb1");
        let installed = kin_dir.join(CRAG_V2_DIR);
        crate::materialize::copy_tree(&pkg_dir, &installed).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        fs::write(&wrapper, crate::node_boot::crag_v2_kernel_wrapper_script()).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let allow_license = |_: &Value| json!({ "ok": true });
        let rb = prepare_crag_rollback(&root, &trust, &vm, &JsValue::Null, &allow_license)
            .expect("prepare_crag_rollback must succeed")
            .expect("prepare_crag_rollback must return Some(Rollback)");

        let store = root.join("store");
        assert!(!store.exists());
        let ops = StubRestoreOps {
            record: Mutex::new(vm.clone()),
            observed_claude_on_start: Mutex::new(None),
            store_dir: store.clone(),
        };
        let restored = restore_crag_rollback(&trust, &ops, &vm, &rb, false, false).await;
        assert!(
            restored.is_some(),
            "rollback must succeed and re-sync store"
        );
        assert_eq!(
            ops.observed_claude_on_start.lock().unwrap().as_deref(),
            Some("versions/2.1.321/claude"),
            "shared store claude/current must be re-synced before rollback boots the container"
        );
        assert_eq!(
            vm2_crag::shared_store::read_shared_store_crag_symlink(&store.join("crag/current"))
                .as_deref(),
            Some("versions/5.0.3")
        );

        fn make_writable_tree(p: &Path) {
            if let Ok(st) = fs::symlink_metadata(p) {
                if st.is_dir() {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
                    if let Ok(rd) = fs::read_dir(p) {
                        for e in rd.flatten() {
                            make_writable_tree(&e.path());
                        }
                    }
                }
            }
        }
        make_writable_tree(&store);
        fs::remove_dir_all(&store).unwrap();
        fs::write(&store, b"blocked").unwrap();
        let failed = restore_crag_rollback(&trust, &ops, &vm, &rb, false, false).await;
        assert!(
            failed.is_none(),
            "rollback must fail closed when crag-debian13 Docker shared store sync fails"
        );

        make_writable_tree(&root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_crag_rollback_ignores_auth_staged_crag_tree_on_wrap_slot() {
        let root = temp_root("wrap-auth-staged");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        crate::materialize::tests::seed_signed_crag_pkg(&pkg_dir);

        let trust = FsPackageTrust::new(PackageEnv {
            project_root: root.clone(),
            host_arch: "amd64".into(),
            docker_default_platform: String::new(),
            crag_v2_root: String::new(),
            os_runtime_mode: String::new(),
            shared_store_dir: String::new(),
        });
        let allow_license = |_: &Value| json!({ "ok": true });

        let wrap_vm = json!({
            "id": "vm-wrap-rb",
            "kernel": "ubuntu-24.04",
            "dataplane": "wrap",
            "runtime": { "type": "docker", "arch": "amd64" },
        });
        let kin_dir = crate::materialize::wrap_cli_home_dir(&root, "vm-wrap-rb");
        crate::materialize::copy_tree(&pkg_dir, &kin_dir.join(CRAG_V2_DIR)).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        fs::write(&wrapper, vm2_kernelops::wrap::wrap_kernel_wrapper_script()).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let rb = prepare_crag_rollback(&root, &trust, &wrap_vm, &JsValue::Null, &allow_license)
            .expect(
                "wrap slot with auth-only CRAG tree must not fail with crag_rollback_unverified",
            );
        assert!(rb.is_none());

        let crag_vm = json!({
            "id": "vm-wrap-rb",
            "kernel": "ubuntu-24.04",
            "dataplane": "crag",
            "runtime": { "type": "docker", "arch": "amd64" },
        });
        let mut inherited = crag_vm.clone();
        inherited["dataplane"] = json!("inherit");
        let crag_routing = from_serde(&json!({ "inference": { "dataplane": "crag" } }));
        for (vm, routing) in [(&crag_vm, &JsValue::Null), (&inherited, &crag_routing)] {
            let err = prepare_crag_rollback(&root, &trust, vm, routing, &allow_license)
                .expect_err("active CRAG slot with non-CRAG wrapper must fail closed");
            assert_eq!(err, UNVERIFIED);
        }

        let _ = fs::remove_dir_all(&root);
    }
}
