use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_crag::CragResult;
use vm2_crag::subscription::{
    BoxFut, HostSubscription, ReadyOpts, RuntimeSnapshot, SnapshotArgs, SubscriptionConfig,
    SubscriptionHost,
};

pub const CRAG_HOST_MOUNT: &str = "/run/kin/crag-host";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub ok: bool,
    pub stdout: String,
}

pub trait ReadinessDocker: Send + Sync {
    fn running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<bool>>;
    fn mounts<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Step>;
    fn exec<'a>(
        &'a self,
        vm: &'a Value,
        argv: Vec<String>,
        user: Option<&'a str>,
        timeout_ms: u64,
    ) -> BoxFut<'a, Step>;
}

pub trait ClusterPublisher: Send + Sync {
    fn publish<'a>(&'a self, vm: &'a Value, force: bool) -> BoxFut<'a, CragResult<bool>>;
}

pub trait SlotTrust: Send + Sync {
    fn kvm_machine_id(&self, vm: &Value, allow_missing: bool) -> Result<String, String>;
    fn target_ids_ok(&self, vm: &Value) -> bool;
    fn installed_root(&self, vm: &Value) -> bool;
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value;
}

pub struct FsTrust {
    pub license: Arc<vm2_crag::license::slot::FsLicense>,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
}

impl SlotTrust for FsTrust {
    fn kvm_machine_id(&self, vm: &Value, allow_missing: bool) -> Result<String, String> {
        self.license
            .read_kvm_subscription_machine_id(vm, allow_missing)
            .map_err(|e| e.code)
    }
    fn target_ids_ok(&self, vm: &Value) -> bool {
        use vm2_crag::license::LicenseBackend;
        self.license.target_ids(Some(vm), true).is_ok()
    }
    fn installed_root(&self, vm: &Value) -> bool {
        self.package.env().installed_root(vm).is_some()
    }
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value {
        self.license.check_license(vm, dataplane, true)
    }
}

pub trait SlotRegistry: Send + Sync {
    fn list(&self) -> Vec<Value>;
    fn get(&self, id: &str) -> Option<Value>;
    fn lock_busy(&self, id: &str) -> bool;
}

pub struct LifecycleRegistry(pub Arc<vm2_slot::lifecycle::SlotLifecycle>);

impl SlotRegistry for LifecycleRegistry {
    fn list(&self) -> Vec<Value> {
        let dir = self.0.deps.store.vms_dir();
        vm2_slot::vm_file::list_slot_ids(&dir)
            .into_iter()
            .filter_map(|id| self.get(&id))
            .collect()
    }
    fn get(&self, id: &str) -> Option<Value> {
        self.0.read_record(id).map(|r| {
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(r))
        })
    }
    fn lock_busy(&self, id: &str) -> bool {
        self.0.exec.busy(id)
    }
}

pub struct SlotSubscriptionHost {
    pub project_root: PathBuf,
    pub registry: Arc<dyn SlotRegistry>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub trust: Arc<dyn SlotTrust>,
    pub kvm: Arc<vm2_crag::kvm::KvmProjection>,
    pub inventory: Option<Arc<vm2_crag::inventory::RuntimeInventory>>,
    pub cluster: Option<Arc<dyn ClusterPublisher>>,
    pub node_kvm: Option<Arc<dyn ClusterPublisher>>,
    pub docker: Arc<dyn ReadinessDocker>,
    pub public_dir: PathBuf,
    pub linux: bool,
    pub slot_env: vm2_slot::env::SlotEnv,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_crag::js::truthy(v)
}

fn js(v: &Value) -> vm2_slot::jscompat_local::json::JsValue {
    vm2_slot::json_bridge::from_serde(v)
}

fn unready() -> vm2_crag::CragError {
    vm2_crag::CragError::new("crag_subscription_target_unready", 409)
}

impl SlotSubscriptionHost {
    fn dataplane(&self, vm: &Value) -> Option<&'static str> {
        vm2_slot::engine::resolve_kernel_dataplane(&js(vm), &js(&(self.routing)()))
    }

    fn crag_v2(&self, vm: &Value) -> bool {
        self.dataplane(vm) == Some("crag")
            && vm2_slot::engine::resolve_crag_kernel_version(&js(vm), &js(&(self.routing)()))
                == Some("v2")
    }

    fn is_kvm(vm: &Value) -> bool {
        vm2_slot::kind::is_kvm_runtime(&js(vm))
    }

    fn is_codex(vm: &Value) -> bool {
        vm2_slot::kind::is_codex_vm(&js(vm))
    }

    pub async fn target_checks(&self, vm: &Value, opts: ReadyOpts) -> CragResult<bool> {
        let id = s(vm, "id");
        let runtime_type = {
            let t = vm
                .get("runtime")
                .and_then(|r| r.get("type"))
                .filter(|v| truthy(Some(v)))
                .or_else(|| vm.get("runtime_type").filter(|v| truthy(Some(v))))
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_else(|| "docker".into());
            t.trim().to_lowercase()
        };
        if !self.linux
            || !vm.get("id").is_some_and(Value::is_string)
            || !vm2_slot::vm_file::is_valid_vm_id(id)
            || matches!(s(vm, "node_platform"), "darwin" | "macos")
            || Self::is_codex(vm)
            || (!Self::is_kvm(vm) && runtime_type != "docker")
        {
            return Err(unready());
        }
        let node = truthy(vm.get("node_id"));
        let mut guest_machine = String::new();
        if Self::is_kvm(vm) && !node {
            guest_machine = self
                .trust
                .kvm_machine_id(vm, opts.allow_prepared && !opts.reclaim)
                .map_err(|_| unready())?;
        }
        if opts.allow_prepared && !opts.reclaim {
            return self.target_ids(vm).map(|_| true).map_err(|_| unready());
        }
        if node || !self.crag_v2(vm) {
            return Ok(false);
        }
        if self.docker.running(vm).await != Some(true) {
            return Err(unready());
        }
        if Self::is_kvm(vm) {
            let argv = self.kvm_status_command(vm, &guest_machine);
            let projected = self.docker.exec(vm, argv, Some("0"), 5000).await;
            if !projected.ok {
                return Err(unready());
            }
        } else {
            let mounts = self.docker.mounts(vm).await;
            if !self.host_mount_matches(&mounts) {
                return Err(unready());
            }
        }
        if !self.trust.installed_root(vm) || self.target_ids(vm).is_err() {
            return Err(unready());
        }
        let home = vm2_slot::kind::slot_home(&js(vm), &Default::default(), &self.slot_env);
        let caps = self
            .docker
            .exec(
                vm,
                vec![
                    format!("{home}/.kin/crag-v2/crag-v2"),
                    "--license-capabilities".into(),
                ],
                None,
                5000,
            )
            .await;
        if caps.ok {
            if let Some(flags) = vm2_crag::js::parse(&caps.stdout) {
                let one = |k: &str| flags.get(k) == Some(&json!(1));
                if one("host_subscription") && (!opts.reclaim || one("host_subscription_reclaim")) {
                    return Ok(true);
                }
            }
        }
        Err(unready())
    }

    fn target_ids(&self, vm: &Value) -> Result<(), ()> {
        if self.trust.target_ids_ok(vm) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn kvm_status_command(&self, vm: &Value, machine: &str) -> Vec<String> {
        let id = s(vm, "id").to_string();
        if (self.kvm.is_custom)(vm) {
            return vec![
                "python3".into(),
                "-c".into(),
                vm2_crag::kvm::CUSTOM_STATUS_SCRIPT.into(),
                machine.into(),
                id,
            ];
        }
        vec![
            "python3".into(),
            "-c".into(),
            self.kvm.subscription_script().to_string(),
            "--status".into(),
            machine.into(),
            id,
        ]
    }

    fn host_mount_matches(&self, r: &Step) -> bool {
        if !r.ok {
            return false;
        }
        let Some(Value::Array(mounts)) = vm2_crag::js::parse(&r.stdout) else {
            return false;
        };
        let source = self.public_dir.to_string_lossy();
        mounts
            .iter()
            .find(|m| s(m, "Destination") == CRAG_HOST_MOUNT)
            .is_some_and(|m| {
                s(m, "Type") == "bind"
                    && m.get("RW") == Some(&Value::Bool(false))
                    && s(m, "Source") == source
            })
    }

    pub async fn slot_enabled(&self, vm: &Value, opts: ReadyOpts) -> CragResult<bool> {
        if s(vm, "status") != "running" || truthy(vm.get("node_id")) || Self::is_codex(vm) {
            return Ok(false);
        }
        let dp = self.dataplane(vm).unwrap_or("");
        let check = self.trust.check_license(vm, dp);
        let host_scope = check
            .get("license")
            .and_then(|l| l.get("scope"))
            .and_then(Value::as_str)
            == Some("host");
        if check.get("ok") != Some(&Value::Bool(true)) || (dp == "crag" && !host_scope) {
            return Ok(false);
        }
        match self.target_checks(vm, opts).await {
            Ok(v) => Ok(v),
            Err(e) if e.code == "crag_subscription_target_unready" => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl SubscriptionHost for SlotSubscriptionHost {
    fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>> {
        Box::pin(async move { Ok(self.registry.list()) })
    }
    fn get_target<'a>(&'a self, id: &'a str) -> Option<BoxFut<'a, CragResult<Option<Value>>>> {
        Some(Box::pin(async move { Ok(self.registry.get(id)) }))
    }
    fn assert_ready<'a>(&'a self, vm: &'a Value, opts: ReadyOpts) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(self.target_checks(vm, opts))
    }
    fn is_slot_enabled<'a>(
        &'a self,
        vm: &'a Value,
        opts: ReadyOpts,
    ) -> Option<BoxFut<'a, CragResult<bool>>> {
        Some(Box::pin(self.slot_enabled(vm, opts)))
    }
    fn has_local_crag_slot_filter(&self) -> bool {
        true
    }
    fn is_local_crag_slot(&self, vm: &Value) -> bool {
        !Self::is_codex(vm)
            && (truthy(vm.get("node_id")) || Self::is_kvm(vm) || self.trust.installed_root(vm))
    }
    fn has_subscription_slot_filter(&self) -> bool {
        true
    }
    fn is_subscription_slot(&self, vm: &Value) -> bool {
        !Self::is_codex(vm) && self.dataplane(vm) == Some("crag")
    }
    fn is_cli_node_slot(&self, vm: &Value) -> bool {
        !Self::is_codex(vm) && self.dataplane(vm) == Some("wrap")
    }
    fn has_slot_enabled_probe(&self) -> bool {
        true
    }
    fn publish_kvm_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(async move {
            if truthy(vm.get("node_id")) {
                if Self::is_kvm(vm) {
                    if let Some(p) = &self.node_kvm {
                        return p.publish(vm, force).await;
                    }
                }
                return match &self.cluster {
                    Some(c) => c.publish(vm, force).await,
                    None => Ok(false),
                };
            }
            self.kvm.publish_license(vm, force).await
        })
    }
    fn block_kvm_binding<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(self.kvm.block(vm))
    }
    fn publish_cluster_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(async move {
            match &self.cluster {
                Some(c) => c.publish(vm, force).await,
                None => Err(vm2_crag::CragError::new("cluster_unavailable", 503)),
            }
        })
    }
    fn hold_publications(&self) -> Box<dyn FnOnce() + Send> {
        self.kvm.hold()
    }
    fn forget_kvm_publications(&self) {
        self.kvm.forget_publications();
    }
    fn running_since<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<i64>> {
        Box::pin(async move {
            match &self.inventory {
                Some(inv) => inv.running_since(vm).await,
                None => None,
            }
        })
    }
    fn vm_lock_busy(&self, vm_id: &str) -> bool {
        self.registry.lock_busy(vm_id)
    }
    fn resolve_dataplane(&self, vm: &Value) -> String {
        self.dataplane(vm).unwrap_or("").to_string()
    }
    fn has_runtime_inventory(&self) -> bool {
        self.inventory.is_some()
    }
    fn runtime_snapshot(&self, args: SnapshotArgs) -> BoxFut<'_, CragResult<RuntimeSnapshot>> {
        Box::pin(async move {
            let Some(inv) = &self.inventory else {
                return Err(vm2_crag::CragError::new(
                    "crag_runtime_inventory_unavailable",
                    503,
                ));
            };
            inv.snapshot(args, None)
                .await
                .map_err(|code| vm2_crag::CragError::new(&code, 503))
        })
    }
    fn confirm_reclaimable_stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match &self.inventory {
                Some(inv) => inv.confirm_reclaimable_stop(vm).await,
                None => false,
            }
        })
    }
}

pub struct HostParts {
    pub project_root: PathBuf,
    pub kin_data_dir: Option<PathBuf>,
    pub origin: String,
    pub sources: vm2_crag::host_id::IdentitySources,
    pub env: vm2_crag::env::HostEnv,
    pub fetch: Arc<dyn vm2_crag::fetch::Fetch>,
    pub host: Arc<SlotSubscriptionHost>,
    pub license: Arc<dyn vm2_crag::license::LicenseBackend>,
}

pub fn build_host_subscription(p: HostParts) -> CragResult<Arc<HostSubscription>> {
    let license = p.license;
    let host: Arc<dyn SubscriptionHost> = p.host.clone();
    HostSubscription::new(
        SubscriptionConfig {
            project_root: p.project_root,
            kin_data_dir: p.kin_data_dir,
            origin: p.origin,
            sources: p.sources,
        },
        p.env,
        p.fetch,
        host,
        license,
    )
    .map(Arc::new)
}

pub fn public_directory(project_root: &Path, kin_data_dir: Option<&Path>) -> PathBuf {
    vm2_crag::subscription::files::SubPaths::new(project_root, kin_data_dir).public_dir
}
