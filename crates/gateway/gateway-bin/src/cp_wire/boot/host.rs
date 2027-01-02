use super::*;

pub trait BootHost: Send + Sync {
    fn routing(&self) -> Value;
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value;
    fn project_universal(&self, vm: &Value);
    fn installed_crag_entry(&self, vm: &Value) -> Value;
    fn kvm_probe<'a>(&'a self, routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value>;
    fn layout(&self, vm: &Value, dataplane: &str, uid: Option<u32>, gid: Option<u32>) -> Value;
    fn sync_shared_store(
        &self,
        _vm: &Value,
        _store_dir: &Path,
        _src_override: Option<&Path>,
        _create_if_missing: bool,
        _allow_previous_claude: bool,
    ) -> Result<(), (String, String)> {
        Ok(())
    }
    fn claude_ownership(&self, home: &Path, uid: u32, gid: u32) -> Result<(), String>;
    fn host_facts(&self) -> HostFacts;
    fn dev_kvm(&self) -> bool;
    fn model_policy_models(&self) -> Option<Value>;
    fn process_arch(&self) -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }
    }
    fn privilege(&self) -> vm2_slot::runfiles::Privilege {
        vm2_slot::runfiles::Privilege::current()
    }
}

pub struct HostBoot(pub Arc<HostPlane>);

fn crag_wrapper_ok(wrapper: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(md) = std::fs::symlink_metadata(wrapper) else {
        return false;
    };
    md.is_file()
        && md.permissions().mode() & 0o111 != 0
        && std::fs::read_to_string(wrapper).ok()
            == Some(vm2_hostports::node_boot::crag_v2_kernel_wrapper_script())
}

impl BootHost for HostBoot {
    fn routing(&self) -> Value {
        (self.0.routing)()
    }
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value {
        self.0.license.check_license(vm, dataplane, true)
    }
    fn project_universal(&self, vm: &Value) {
        if let Ok(Some(code)) = self.0.license.read_universal_code() {
            let _ = self.0.license.project_local_grant(vm, &code);
        }
    }
    fn installed_crag_entry(&self, vm: &Value) -> Value {
        let ok = self
            .0
            .package
            .env()
            .installed_root(vm)
            .and_then(|root| root.parent().map(|d| d.join("kin-kernel")))
            .is_some_and(|w| crag_wrapper_ok(&w));
        if ok {
            json!({ "ok": true, "wrapper": true })
        } else {
            json!({ "ok": false, "code": "crag_v2_package_missing", "error": "Installed CRAG package or selector is missing" })
        }
    }
    fn kvm_probe<'a>(&'a self, routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value> {
        Box::pin(async move {
            let p = self.0.kvm_probe.probe(routing, false).await;
            json!({ "ok": p.ok, "accel": p.accel, "error": p.error })
        })
    }
    fn layout(&self, vm: &Value, dataplane: &str, uid: Option<u32>, gid: Option<u32>) -> Value {
        self.0.exec_deps_layout(vm, dataplane, uid, gid)
    }
    fn sync_shared_store(
        &self,
        vm: &Value,
        store_dir: &Path,
        src_override: Option<&Path>,
        create_if_missing: bool,
        allow_previous_claude: bool,
    ) -> Result<(), (String, String)> {
        let env = self.0.package.env();
        let arch = env.slot_arch(vm);
        let src = match src_override {
            Some(p) => p.to_path_buf(),
            None => match env.package_root(&arch) {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return Err((
                        "crag_v2_package_missing".into(),
                        "CRAG v2 package missing".into(),
                    ));
                }
                Err(e) => return Err((e, "CRAG 缓存缺少发行清单，请重新拉取".into())),
            },
        };
        vm2_crag::shared_store::sync_shared_store_crag(
            store_dir,
            &arch,
            &src,
            self.0.package.digests(),
            &vm2_crag::shared_store::StoreSyncOptions {
                create_if_missing,
                allow_previous_claude,
                ..Default::default()
            },
        )
        .map_err(|e| (e.code, e.error))?;
        if store_dir.is_dir() {
            let oauth_env = self.0.env.trimmed("KIN_OAUTH_AUTH_BIN");
            let oauth_bin = if !oauth_env.is_empty() {
                PathBuf::from(oauth_env)
            } else {
                self.0.project_root.join("bin").join("kin-oauth-auth")
            };
            let _ = vm2_crag::shared_store::sync_shared_store_guest_bins(
                store_dir,
                &[("kin-oauth-auth", oauth_bin.as_path())],
            );
        }
        Ok(())
    }
    fn claude_ownership(&self, home: &Path, uid: u32, gid: u32) -> Result<(), String> {
        vm2_slot::kernel_config::ensure_slot_claude_ownership(&home.to_string_lossy(), uid, gid)
            .map_err(|e| e.to_string())
    }
    fn host_facts(&self) -> HostFacts {
        crate::cp_wire::slotexec::host_facts(&self.0.project_root, &self.0.env)
    }
    fn dev_kvm(&self) -> bool {
        Path::new(concat!("/dev", "/kvm")).exists()
    }
    fn model_policy_models(&self) -> Option<Value> {
        self.0
            .exec_deps
            .model_policy_models
            .0
            .as_ref()
            .and_then(|f| f())
            .or_else(|| self.0.model_policy_models.read().clone())
    }
}
