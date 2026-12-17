//! I1b: the slot-side port implementations of vm2-hostports (I2) and the CRAG / kernel services
//! of vm2-crag + vm2-kernelops (S8 / S6c), assembled once per process.
//!
//! [`HostPlane`] is built right after the slot lifecycle exists (the subscription host reads the
//! lifecycle's registry, the lifecycle's runtime reads the subscription — the cycle is closed by
//! the late cells in [`crate::cp_wire::slotexec`]).
//!
//! Stores: the AFO backend-mode and supplier-tag stores persist through one `PgSettingsKv`
//! (H-1): read once here, `reload()` when a standby becomes the leader, `flush()` before the lock
//! is released and at shutdown.

use crate::cp_wire::telemetry::WorkerHealthCache;
use scheduler_core::SchedulerEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use vm2_core::EnvMap;
use vm2_crag::license::slot::{FsLicense, FsLicenseConfig};
use vm2_crag::package::{FsPackageTrust, PackageEnv};
use vm2_crag::subscription::HostSubscription;
use vm2_hostports::host::DockerHosts;
use vm2_hostports::kernel::{KernelHooks, KernelSupervisor};
use vm2_hostports::stores::{AfoBackendModeStore, SupplierTagStore};
use vm2_kernelops::installer::{SharedRouting, SlotKernelInstaller};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::from_serde;

/// Everything the slot-side ports are made of.
pub struct HostPlane {
    pub docker: Arc<dyn DockerHosts>,
    pub kv: Option<Arc<vm2_hostports::settings::PgSettingsKv>>,
    pub afo: Arc<AfoBackendModeStore>,
    pub tags: Arc<SupplierTagStore>,
    pub package: Arc<FsPackageTrust>,
    pub license: Arc<FsLicense>,
    pub catalog: vm2_crag::kernel_catalog::CatalogEnv,
    pub wrap: vm2_kernelops::wrap::WrapFiles,
    pub kvm: Arc<vm2_crag::kvm::KvmProjection>,
    pub subscription: Arc<HostSubscription>,
    pub supervisor: Arc<KernelSupervisor>,
    /// PR #4294 Codex kernel supervisor (ABI 2 shared / ABI 1 per-slot) for clean delegation on
    /// Codex slots without touching Claude's `KernelSupervisor`.
    pub codex_supervisor: Arc<crate::codex_supervisor::CodexKernelSupervisor>,
    pub kvm_probe: Arc<vm2_hostports::create_env::LocalKvmProbe>,
    pub exec: Arc<vm2_hostports::execution::HostKernelExecution>,
    pub exec_deps: Arc<vm2_hostports::execution::ExecDeps>,
    pub installer: Arc<SlotKernelInstaller>,
    pub kernel_routing: Arc<SharedRouting>,
    pub official_cc_jobs: Arc<vm2_slot::official_cc::OfficialCcJobs>,
    pub remote_grant: Arc<vm2_kernelops::remote_grant::ClusterRemoteGrant>,
    pub desktop: Arc<vm2_hostports::desktop::SlotDesktop>,
    pub node_boot: Arc<vm2_hostports::node_boot::HostNodeBootEnv>,
    /// Cluster-node slot runtime populated by [`attach`] and shared with `HostCredentialsService`
    /// for remote RFPUB / custom-erofs KVM credential projection and wiping.
    pub node_runtime: OnceLock<Arc<vm2_cluster::node_runtime::NodeSlotRuntime>>,
    pub fetch: Arc<dyn vm2_crag::fetch::Fetch>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub project_root: PathBuf,
    pub env: vm2_slot::env::SlotEnv,
    /// The supervisor's hooks (the node `run/` push is attached in [`attach`]).
    pub supervisor_hooks: OnceLock<Arc<SupervisorHooks>>,
    /// `getModelPolicy().models` for kernel.json `model_effort`.
    pub model_policy_models: parking_lot::RwLock<Option<Value>>,
    /// The exit executor (I2b): builds the plumbing of a slot's bound exit on the start path and
    /// runs the proxy routes' ensure / stop.
    pub egress: Arc<vm2_hostports::egress::HostEgressExec>,
}

impl HostPlane {
    /// P6's store-backed / slot-side halves (`desktop` + `kvm` attached).
    pub fn p6(&self) -> vm2_hostports::p6::P6Host {
        let root = self.project_root.clone();
        vm2_hostports::p6::P6Host {
            afo: self.afo.clone(),
            tags: self.tags.clone(),
            desktop: Some(self.desktop.clone()),
            kvm: Some(self.kvm_probe.clone()),
            crag_supported: crag_supported(&self.package),
            crag_debian13_assets: Arc::new(move || crag_debian13_assets(&root)),
            routing: self.routing.clone(),
        }
    }

    /// Borrow the attached cluster-node slot runtime (`Some` after [`attach`]).
    pub fn node_runtime(&self) -> Option<Arc<vm2_cluster::node_runtime::NodeSlotRuntime>> {
        self.node_runtime.get().cloned()
    }

    /// Standby → leader: re-read the settings rows the stores persist (H-1).
    pub async fn reload_stores(&self) {
        if let Some(kv) = &self.kv {
            if let Err(e) = kv.reload().await {
                tracing::warn!(error = %e, "[hostports] settings reload failed");
            }
        }
    }

    /// Before the lock is released / at shutdown: write what the stores still hold.
    pub async fn flush_stores(&self) {
        if let Some(kv) = &self.kv {
            kv.flush().await;
        }
    }
}

/// `process.platform === 'linux' && cragTargetArch(project) === 'amd64'`.
pub fn crag_supported(package: &FsPackageTrust) -> bool {
    cfg!(target_os = "linux") && package.env().host_arch == "amd64"
}

/// `hasCragDebian13ErofsAssets(projectRoot)`.
pub fn crag_debian13_assets(root: &Path) -> bool {
    let dir = root.join("share/os/crag-debian13");
    ["rootfs.erofs", "vmlinuz", "initrd.img"]
        .iter()
        .all(|f| dir.join(f).is_file())
}

fn env_str(env: &EnvMap, k: &str) -> String {
    env.get(k).map(str::trim).unwrap_or("").to_owned()
}

fn opt_path(env: &EnvMap, k: &str) -> Option<PathBuf> {
    env.get(k)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `PackageEnv` from the process environment snapshot (Node reads `process.env`).
pub fn package_env(env: &EnvMap, project_root: &Path) -> PackageEnv {
    PackageEnv {
        project_root: project_root.to_path_buf(),
        host_arch: vm2_crag::package::normalize_crag_arch(std::env::consts::ARCH),
        docker_default_platform: env_str(env, "DOCKER_DEFAULT_PLATFORM"),
        crag_v2_root: env_str(env, "KIN_CRAG_V2_ROOT"),
        os_runtime_mode: env_str(env, "KIN_OS_RUNTIME_MODE"),
        shared_store_dir: env_str(env, "KIN_SHARED_STORE_DIR"),
    }
}

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
}

/// `routing.json` as the slot side reads it (`resolveSlotRouting`).
pub type RoutingFn = Arc<dyn Fn() -> Value + Send + Sync>;

/// Routing patch persister (`persistRoutingPatch(patch)`).
pub type PersistPatchFn = Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;

/// The kernel supervisor's slot-side hooks (vm2-hostports README §5).
pub struct SupervisorHooks {
    pub project_root: PathBuf,
    pub license: Arc<FsLicense>,
    pub kvm: OnceLock<Arc<vm2_crag::kvm::KvmProjection>>,
    pub node_kvm: OnceLock<Arc<vm2_hostports::node_boot::NodeKvmLicensePublisher>>,
    /// Node slots: push `run/` to the node before the kernel restarts (`host.syncRun`).
    pub node_sync: OnceLock<NodeSync>,
}

/// `host.syncRun(vm, slotDir)` of a node slot.
pub type NodeSync =
    Arc<dyn Fn(Value) -> vm2_hostports::BoxFut<'static, Result<(), String>> + Send + Sync>;

fn guest_file(root: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(root.join("docker/kin-kvm/guest").join(name)).ok()
}

impl KernelHooks for SupervisorHooks {
    fn sync_run<'a>(&'a self, vm: &'a Value) -> vm2_hostports::BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if vm2_hostports::host::node_id(vm).is_none() {
                return Ok(());
            }
            match self.node_sync.get() {
                Some(f) => f(vm.clone()).await,
                None => Err("node_run_sync_unavailable".into()),
            }
        })
    }

    fn publish_kvm_license<'a>(
        &'a self,
        vm: &'a Value,
    ) -> vm2_hostports::BoxFut<'a, Result<bool, (String, String, bool)>> {
        Box::pin(async move {
            if vm2_hostports::host::node_id(vm).is_some() {
                if let Some(node_kvm) = self.node_kvm.get() {
                    return node_kvm
                        .publish(vm, true)
                        .await
                        .map_err(|e| (e.code, e.message, e.retryable.unwrap_or(false)));
                }
            }
            let Some(kvm) = self.kvm.get() else {
                return Err((
                    "crag_kvm_projection_unavailable".into(),
                    "KVM CRAG projection is not configured".into(),
                    false,
                ));
            };
            kvm.publish_license(vm, true)
                .await
                .map_err(|e| (e.code, e.message, e.retryable.unwrap_or(false)))
        })
    }

    fn clear_kvm_subscription<'a>(
        &'a self,
        vm: &'a Value,
    ) -> vm2_hostports::BoxFut<'a, Result<(), (String, String)>> {
        Box::pin(async move {
            let Some(kvm) = self.kvm.get() else {
                return Ok(());
            };
            kvm.clear(vm)
                .await
                .map(|_| ())
                .map_err(|e| (e.code, e.message))
        })
    }

    fn check_license(&self, vm: &Value, dataplane: &str) -> Value {
        self.license.check_license(vm, dataplane, true)
    }

    fn kernel_cpu_script(&self) -> Option<String> {
        guest_file(&self.project_root, "kin-kernel-cpu")
    }

    fn apparmor_script(&self) -> Option<String> {
        guest_file(&self.project_root, "kin-crag-apparmor")
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }
}

/// Inputs of [`assemble`].
pub struct HostInputs<'a> {
    pub env: &'a EnvMap,
    pub project_root: PathBuf,
    pub store: &'a vm2_store::Store,
    pub plane: &'a crate::cp_wire::slots::SlotPlane,
    pub routing: RoutingFn,
    pub routing_file: PathBuf,
    /// Shared embedded scheduler engine (drain waits, health resets).
    pub sched: Arc<SchedulerEngine>,
    /// Shared worker health cache (`reset_slot_health` → `WorkerHealthCache::forget`).
    pub health: Arc<WorkerHealthCache>,
    /// Shared Codex kernel supervisor (`CodexKernelSupervisor`) for Codex slot delegation.
    pub codex_supervisor: Arc<crate::codex_supervisor::CodexKernelSupervisor>,
    /// Live `getModelPolicy().models` for every kernel.json write.
    pub model_policy_models: vm2_hostports::execution::ModelPolicyModels,
    /// Optional `persistRoutingPatch(patch)` hook routed through `RoutingRuntime`.
    pub persist_patch: Option<PersistPatchFn>,
    /// Optional callback fired whenever supplier tags change.
    pub tags_on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Read `routing.json` (`resolveSlotRouting`): the file wins, the boot snapshot is the fallback.
pub fn file_routing(path: PathBuf, fallback: Value) -> RoutingFn {
    Arc::new(move || {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| fallback.clone())
    })
}

/// `saveRoutingConfig(doc)`: `JSON.stringify(doc, null, 2) + "\n"`, tmp + rename.
pub fn write_routing(path: &Path, doc: &Value) -> Result<(), String> {
    let text = vm2_slot::jscompat_local::json::stringify_pretty(&from_serde(doc));
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&tmp, format!("{text}\n")).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

/// Control start (Node: `refreshSlotGuestBinDir`, server.mjs:933): drop the retired `kin-worker`
/// from an existing `data/run/slot-guest-bin` (vm2-slot D22).
pub fn prune_retired_guest_bins(project_root: &Path) {
    let dir = vm2_slot::naming::slot_guest_bin_dir(&project_root.to_string_lossy());
    if !Path::new(&dir).is_dir() {
        return;
    }
    match vm2_slot::guest_bin::prune_retired_guest_bins(&dir) {
        Ok(removed) if !removed.is_empty() => {
            tracing::info!(dir = %dir, removed = ?removed, "[hostports] retired slot guest binaries removed");
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(dir = %dir, error = %e, "[hostports] retired slot guest binaries could not be removed");
        }
    }
}

/// Build the host plane (see module docs).
pub async fn assemble(i: HostInputs<'_>) -> HostPlane {
    let env = i.env;
    let root = i.project_root.clone();
    prune_retired_guest_bins(&root);
    let senv = crate::cp_wire::slots::slot_env(env);
    let plane = i.plane;
    let routing = i.routing.clone();
    let docker: Arc<dyn DockerHosts> = Arc::new(vm2_hostports::host::LocalAndNodes {
        local: plane.engine.clone(),
        cluster: Some(plane.cluster.clone()),
    });

    // 1. Stores (H-1): one settings kv for both keys.
    let now: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(now_ms);
    let kv = match vm2_hostports::settings::PgSettingsKv::load(
        i.store.clone(),
        &[
            vm2_hostports::stores::AFO_BACKEND_MODE_KEY,
            vm2_hostports::stores::AFO_SUPPLIER_TAGS_KEY,
        ],
    )
    .await
    {
        Ok(kv) => Some(kv),
        Err(e) => {
            tracing::warn!(error = %e, "[hostports] settings kv load failed; stores run in memory");
            None
        }
    };
    let kv_dyn = kv
        .clone()
        .map(|k| k as Arc<dyn vm2_hostports::settings::SettingsKv>);
    let afo = Arc::new(AfoBackendModeStore::from_process_env(
        kv_dyn.clone(),
        now.clone(),
    ));
    let tags = Arc::new(SupplierTagStore::new(kv_dyn, i.tags_on_change, now.clone()));

    // 2. CRAG package trust, license layer, catalog, wrap files.
    let pkg_env = package_env(env, &root);
    let package = Arc::new(FsPackageTrust::new(pkg_env.clone()));
    let records = plane.vm_store.clone();
    let list_vms: Arc<dyn Fn() -> Vec<Value> + Send + Sync> = Arc::new(move || {
        vm2_slot::vm_file::scan_vm_records(&records.vms_dir())
            .0
            .into_iter()
            .map(|(_, vm)| vm2_slot::json_bridge::to_serde(&JsValue::Object(vm)))
            .collect()
    });
    let fetch: Arc<dyn vm2_crag::fetch::Fetch> = Arc::new(vm2_crag::fetch::NodeFetch);
    let host_env = vm2_crag::env::HostEnv::system();
    let license = Arc::new(FsLicense::new(
        FsLicenseConfig {
            project_root: root.clone(),
            run_root: opt_path(env, "KIN_SLOT_RUN_ROOT"),
            kin_data_dir: opt_path(env, "KIN_DATA_DIR"),
            owner: Arc::new(vm2_crag::license::slot::default_slot_owner),
            list_vms: list_vms.clone(),
            device_activation_url: vm2_crag::license::slot::DEVICE_ACTIVATION_URL.into(),
        },
        host_env.clone(),
        package.clone() as Arc<dyn vm2_crag::license::PackageTrust>,
        fetch.clone(),
    ));
    let catalog = vm2_crag::kernel_catalog::CatalogEnv {
        package: pkg_env.clone(),
        wrap_cli_root: env_str(env, "KIN_WRAP_CLI_ROOT"),
        kernel_bin: env_str(env, "KIN_KERNEL_BIN"),
    };
    let wrap = vm2_kernelops::wrap::WrapFiles {
        catalog: catalog.clone(),
        native_cli_capture: false,
        now_ms,
    };

    // 3. CRAG guest transport, KVM projection, runtime inventory, readiness.
    let transport = Arc::new(vm2_hostports::crag::HostGuestTransport {
        docker: docker.clone(),
        project_root: root.clone(),
    });
    let scripts = match vm2_crag::kvm::GuestScripts::load(&root) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "[crag] docker/kin-kvm/guest scripts missing; KVM CRAG projection refuses");
            vm2_crag::kvm::GuestScripts {
                subscription: String::new(),
                license: String::new(),
            }
        }
    };
    let mut kvm = vm2_crag::kvm::KvmProjection::new(
        &root,
        transport.clone(),
        license.clone() as Arc<dyn vm2_crag::kvm::GuestFiles>,
        scripts,
    );
    let kvm_env = senv.clone();
    kvm.is_custom = Arc::new(move |vm: &Value| {
        vm2_slot::kind::is_custom_kvm_mode(&from_serde(vm), &Default::default(), &kvm_env)
    });
    let kvm = Arc::new(kvm);
    let run_root = env_str(env, "KIN_SLOT_RUN_ROOT");
    let mgr = plane.cluster.clone();
    let lic_check = license.clone();
    let kernel_health = Arc::new(vm2_kernelops::kernel_health::SlotKernelHealth {
        project_root: root.clone(),
        list: list_vms.clone(),
        routing: routing.clone(),
        run_root: run_root.clone(),
        relay_paths: Some(Arc::new(move |node: &str, vm: &str| {
            Some(mgr.slot_relay_paths(node, vm))
        })),
        check: Arc::new(move |vm: &Value| {
            let mut v = vm.clone();
            v["dataplane"] = json!("crag");
            v["crag_kernel_version"] = json!("v2");
            lic_check.check_license(&v, "crag", true)
        }),
        linux: cfg!(target_os = "linux"),
        now_ms: Arc::new(vm2_jscompat::time::now_millis),
    });
    let inventory = Arc::new(vm2_crag::inventory::RuntimeInventory::new(
        Arc::new(vm2_hostports::crag::HostInventoryProbe {
            docker: docker.clone(),
            kernel: kernel_health.clone(),
            run_root: run_root.clone(),
        }),
        license.clone() as Arc<dyn vm2_crag::license::LicenseBackend>,
        host_env.clone(),
    ));
    let kin_data_dir = opt_path(env, "KIN_DATA_DIR");
    let node_kvm = Arc::new(vm2_hostports::node_boot::NodeKvmLicensePublisher {
        project_root: root.clone(),
        projection: kvm.clone(),
        license: license.clone() as Arc<dyn vm2_crag::kvm::GuestFiles>,
        guest: transport.clone() as Arc<dyn vm2_crag::kvm::GuestTransport>,
        state: Arc::new(vm2_hostports::node_boot::NodeLicensePublishing::default()),
    });
    let sub_host = Arc::new(vm2_kernelops::subhost::SlotSubscriptionHost {
        project_root: root.clone(),
        registry: Arc::new(vm2_kernelops::subhost::LifecycleRegistry(
            plane.lifecycle.clone(),
        )),
        routing: routing.clone(),
        trust: Arc::new(vm2_kernelops::subhost::FsTrust {
            license: license.clone(),
            package: package.clone(),
        }),
        kvm: kvm.clone(),
        inventory: Some(inventory),
        cluster: Some(Arc::new(
            vm2_kernelops::cluster_publish::ClusterSubscriptionPublisher::new(
                Arc::new(vm2_kernelops::remote_grant::ManagerSessions {
                    mgr: plane.cluster.clone(),
                    env: senv.clone(),
                }),
                license.clone(),
            ),
        )),
        node_kvm: Some(node_kvm.clone()),
        docker: Arc::new(vm2_hostports::readiness::HostReadiness {
            docker: docker.clone(),
        }),
        public_dir: vm2_kernelops::subhost::public_directory(&root, kin_data_dir.as_deref()),
        linux: cfg!(target_os = "linux"),
        slot_env: senv.clone(),
    });
    let origin = env
        .get("VM2API_CRAG_AUTHORITY_ORIGIN")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(vm2_crag::authority::AUTHORITY)
        .to_owned();
    let subscription =
        vm2_kernelops::subhost::build_host_subscription(vm2_kernelops::subhost::HostParts {
            project_root: root.clone(),
            kin_data_dir: kin_data_dir.clone(),
            origin,
            sources: vm2_crag::host_id::IdentitySources::system(),
            env: host_env.clone(),
            fetch: fetch.clone(),
            host: sub_host,
            license: license.clone() as Arc<dyn vm2_crag::license::LicenseBackend>,
        })
        .unwrap_or_else(|e| {
            panic!(
                "kin-gateway: CRAG host subscription could not be built ({}: {})",
                e.code, e.message
            )
        });

    // 4. Kernel supervisor (restartRustKernel) on the slot's own host.
    let hooks = Arc::new(SupervisorHooks {
        project_root: root.clone(),
        license: license.clone(),
        kvm: OnceLock::new(),
        node_kvm: OnceLock::new(),
        node_sync: OnceLock::new(),
    });
    let _ = hooks.kvm.set(kvm.clone());
    let _ = hooks.node_kvm.set(node_kvm.clone());
    let supervisor = Arc::new(KernelSupervisor::new(
        root.clone(),
        senv.clone(),
        docker.clone(),
        hooks.clone(),
    ));
    let kvm_probe = Arc::new(vm2_hostports::create_env::LocalKvmProbe::new(
        Arc::new(vm2_hostports::create_env::SystemKvmHost {
            container_name: env
                .get("VM2API_CONTAINER_NAME")
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            docker_socket: PathBuf::from(
                env.get("VM2D_DOCKER_SOCKET")
                    .filter(|v| !v.is_empty())
                    .unwrap_or(vm2_slot::docker_engine::DOCKER_SOCKET_PATH),
            ),
        }),
        vm2_hostports::host::SlotDocker::Local(plane.engine.clone()),
    ));

    // 5. Kernel execution (S6c) and the installer.
    let lifecycle = plane.lifecycle.clone();
    let sched = i.sched.clone();
    let sched2 = i.sched.clone();
    let health2 = i.health.clone();
    let cred_root = root.clone();
    let engine = plane.engine.clone();
    let img_env = senv.clone();
    let sched3 = i.sched.clone();
    let proxies_for_tel = plane.proxies.clone();
    let store_for_tel = i.store.clone();
    let cluster_for_tel = plane.cluster.clone();
    let telemetry_hooks = Arc::new(OnceLock::new());
    let _ = telemetry_hooks.set(vm2_hostports::telemetry::TelemetryHooks {
        apply_fn: Some(Arc::new(
            |root: PathBuf, vm: Value, body: Value, timeout_ms: u64| {
                Box::pin(async move {
                    crate::cp_wire::panel::kernel_telemetry_apply(&root, &vm, &body, timeout_ms)
                        .await
                })
            },
        )),
        geo_lookup: Some(Arc::new(move |vm: Value| {
            let proxies = proxies_for_tel.clone();
            let store = store_for_tel.clone();
            Box::pin(async move {
                crate::cp_wire::p6r::lookup_recorded_proxy_geo(&proxies, &store, &vm).await
            })
        })),
        inflight_fn: Some(Arc::new(move |vm: &Value| {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let key = if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
                format!("codex_vm:{id}")
            } else {
                format!("claude_vm:{id}")
            };
            f64::from(sched3.node_inflight(&key))
        })),
        host_native: Some(Arc::new(move |vm: &Value| {
            vm2_hostports::host::node_id(vm).is_some_and(|nid| {
                cluster_for_tel
                    .node_host_facts(&nid)
                    .is_some_and(|f| f.platform == "darwin")
            })
        })),
    });
    let exec_deps = Arc::new(vm2_hostports::execution::ExecDeps {
        project_root: root.clone(),
        env: senv.clone(),
        docker: docker.clone(),
        kernel: supervisor.clone(),
        wrap: wrap.clone(),
        package: package.clone(),
        license: license.clone(),
        subscription: Some(subscription.clone()),
        lifecycle: lifecycle.clone(),
        routing: routing.clone(),
        wait_drain: Arc::new(move |id: String| {
            let s = sched.clone();
            Box::pin(async move { crate::cp_wire::slotexec::wait_slot_drain(&s, &id).await })
        }),
        reset_health: Arc::new(move |id: &str| {
            crate::cp_wire::slotexec::reset_slot_health(&sched2, &health2, id);
        }),
        schedulable_credential: Arc::new(move |vm: &Value| {
            crate::cp_wire::slotexec::has_schedulable_credential(&cred_root, vm)
        }),
        target_image_id: Arc::new(move |vm: &Value| {
            crate::cp_wire::slotexec::local_target_image_id(&engine, vm, &img_env)
        }),
        now_ms: Arc::new(now_ms),
        seed_hosts: Arc::new(vm2_hostports::seed::SeedHosts::default()),
        model_policy_models: i.model_policy_models.clone(),
        telemetry_hooks,
        official_cc_hooks: Arc::new(OnceLock::new()),
    });
    let registry = vm2_kernelops::install::InstallRegistry::new();
    let installer_cell: Arc<OnceLock<Arc<SlotKernelInstaller>>> = Arc::new(OnceLock::new());
    let cell = installer_cell.clone();
    let install_fn: vm2_hostports::execution::InstallFn = Arc::new(move |targets: Vec<Value>| {
        let cell = cell.clone();
        Box::pin(async move {
            match cell.get() {
                Some(ki) => {
                    vm2_panel::p8::wiring::KernelInstaller::install(
                        ki.as_ref(),
                        targets,
                        false,
                        false,
                    )
                    .await
                }
                None => json!({ "ok": false, "code": "kernel_installer_unavailable" }),
            }
        })
    });
    let cell = installer_cell.clone();
    let kernel_sync: vm2_hostports::execution::KernelSyncFn =
        Arc::new(move |ids: Vec<String>, routing_cfg: Value| {
            let cell = cell.clone();
            Box::pin(async move {
                match cell.get() {
                    Some(ki) => {
                        vm2_panel::p8::wiring::KernelInstaller::sync(
                            ki.as_ref(),
                            &json!({ "ids": ids, "routingConfig": routing_cfg }),
                        )
                        .await
                    }
                    None => json!({ "ok": false, "code": "kernel_installer_unavailable" }),
                }
            })
        });
    let dataplane_ops = Arc::new(vm2_hostports::execution::HostDataplaneOps {
        deps: exec_deps.clone(),
        kernel_sync: Some(kernel_sync),
    });
    let exec = Arc::new(vm2_hostports::execution::HostKernelExecution {
        deps: exec_deps.clone(),
        fleet: Arc::new(vm2_hostports::execution::HostFleetOps {
            deps: exec_deps.clone(),
            installer: Some(install_fn),
        }),
        dataplane: dataplane_ops.clone(),
    });
    let routing_file = i.routing_file.clone();
    let kernel_routing = Arc::new(SharedRouting {
        cur: parking_lot::RwLock::new(routing()),
        persist: match i.persist_patch.clone() {
            Some(persist) => persist,
            None => Arc::new(move |patch: &Value| {
                let mut doc = std::fs::read_to_string(&routing_file)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| serde_json::json!({}));
                if let (Some(d), Some(p)) = (doc.as_object_mut(), patch.as_object()) {
                    for (k, v) in p {
                        d.insert(k.clone(), v.clone());
                    }
                }
                write_routing(&routing_file, &doc)
            }),
        },
    });
    let token = env
        .get("GITHUB_TOKEN")
        .or_else(|| env.get("VM2API_GITHUB_TOKEN"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let official_routing = routing.clone();
    let installer = Arc::new(SlotKernelInstaller {
        lifecycle: lifecycle.clone(),
        installer: Arc::new(vm2_kernelops::install::Installer::new(
            lifecycle.clone(),
            registry.clone(),
        )),
        registry: registry.clone(),
        pull: Arc::new(vm2_kernelops::release::PullEnv {
            project_root: root.clone(),
            package: FsPackageTrust::new(pkg_env.clone()),
            crag_v2_root: pkg_env.crag_v2_root.clone(),
            wrap_cli_root: catalog.wrap_cli_root.clone(),
            kernel_bin: catalog.kernel_bin.clone(),
            registry: registry.clone(),
            now_ms,
            uuid: Arc::new(vm2_slot::lifecycle::power::uuid_v4),
        }),
        release: vm2_kernelops::release::ReleaseSource::github(fetch.clone(), token),
        wrap: wrap.clone(),
        dataplane: Arc::new(vm2_kernelops::dataplane::DataplaneSwitch {
            lifecycle: lifecycle.clone(),
            routing: kernel_routing.clone(),
            ops: dataplane_ops,
            batch_lock: tokio::sync::Mutex::new(()),
        }),
        routing: kernel_routing.clone(),
        exec: exec.clone(),
        official_cc_config: Arc::new(move || {
            official_routing()
                .get("official_cc")
                .cloned()
                .unwrap_or_else(|| json!({}))
        }),
    });
    let _ = installer_cell.set(installer.clone());
    let remote_grant = Arc::new(vm2_kernelops::remote_grant::ClusterRemoteGrant::new(
        Arc::new(vm2_kernelops::remote_grant::ManagerSessions {
            mgr: plane.cluster.clone(),
            env: senv.clone(),
        }),
    ));

    // 6. Desktop companion (P2 / P6) and the node boot environment (S10b).
    let desktop = Arc::new(vm2_hostports::desktop::SlotDesktop::new(
        Arc::new(crate::cp_wire::slotexec::RecordsDesktop {
            vm_store: plane.vm_store.clone(),
            mirror: plane.mirror.clone(),
        }),
        docker.clone(),
        vm2_hostports::desktop::DesktopConfig::from_env(&senv, |k| env.get(k).map(str::to_owned)),
    ));
    let egress_exec = crate::cp_wire::egress::host_executor(env, &root, plane.engine.clone());
    let (egress_bin, egress_go) = crate::cp_wire::egress::resolve_egress_bin(env, &root, true);
    let persist_store = plane.vm_store.clone();
    let node_boot = Arc::new(vm2_hostports::node_boot::HostNodeBootEnv {
        env: senv.clone(),
        project_root: root.clone(),
        routing: routing.clone(),
        wrap: wrap.clone(),
        package: package.clone(),
        license: license.clone(),
        remote_grant: Some(remote_grant.clone() as vm2_hostports::node_boot::RemoteGrantFn),
        node_kvm,
        egress_bin,
        egress_go,
        pool_config: None,
        ipv6: false,
        allow_tcg: plane.allow_tcg,
        persist_machine: Arc::new(move |id: &str, machine: &Value| {
            let m = from_serde(machine);
            let _ = persist_store.patch(id, |vm| {
                let mut out = vm.clone();
                out.set("machine", m.clone());
                vm2_slot::vm_file::Patch::Assign(out)
            });
        }),
        after_credentials: Arc::new(|_vm: &Value, _present: bool| {}),
        now_ms: Arc::new(now_ms),
    });

    let supervisor_hooks = OnceLock::new();
    let _ = supervisor_hooks.set(hooks);
    HostPlane {
        supervisor_hooks,
        model_policy_models: parking_lot::RwLock::new(None),
        egress: egress_exec,
        docker,
        kv,
        afo,
        tags,
        package,
        license,
        catalog,
        wrap,
        kvm,
        subscription,
        supervisor,
        codex_supervisor: i.codex_supervisor,
        kvm_probe,
        exec,
        exec_deps,
        installer,
        kernel_routing,
        official_cc_jobs: Arc::new(Default::default()),
        remote_grant,
        desktop,
        node_boot,
        node_runtime: OnceLock::new(),
        fetch,
        routing,
        project_root: root,
        env: senv,
    }
}

/// `persistVmRuntime(projectRoot, id, runtime)` for node boots.
pub struct FileRuntimeWriter(pub Arc<vm2_slot::vm_file::VmStore>);

impl vm2_cluster::node_runtime::RecordWriter for FileRuntimeWriter {
    fn persist_runtime(&self, vm_id: &str, runtime: &vm2_slot::jscompat_local::json::JsObject) {
        let rt = JsValue::Object(runtime.clone());
        let _ = self.0.patch(vm_id, |vm| {
            let mut out = vm.clone();
            out.set("runtime", rt.clone());
            vm2_slot::vm_file::Patch::Assign(out)
        });
    }
}

/// Close the lifecycle ↔ host cycle: the runtime's host / local / node halves, `HostPlane.node_runtime`,
/// the panel port's supplier tags and the supervisor's node `run/` push.
pub fn attach(plane: &crate::cp_wire::slots::SlotPlane, host: &Arc<HostPlane>) {
    let rt = plane.runtime.clone();
    let _ = rt.host.set(host.clone());
    let _ = rt.local.set(Arc::new(crate::cp_wire::boot::LocalSlots {
        project_root: plane.project_root.clone(),
        env: host.env.clone(),
        engine: plane.engine.clone(),
        identity: plane.identity.clone(),
        vm_store: plane.vm_store.clone(),
        host: Arc::new(crate::cp_wire::boot::HostBoot(host.clone())),
        egress: Arc::new(crate::cp_wire::egress::EgressHost {
            engine: plane.engine.clone(),
            exec: Some(host.egress.clone() as Arc<dyn vm2_hostports::egress::VmEgress>),
            pool_config: Some(crate::cp_wire::slots::pool_config_fn(plane.proxies.clone())),
        }),
        clock: Arc::new(vm2_slot::util::SystemClock),
        self_mounts: tokio::sync::OnceCell::new(),
    }));
    let node = vm2_cluster::node_runtime::NodeSlotRuntime::new(
        plane.cluster.clone(),
        host.node_boot.clone() as Arc<dyn vm2_cluster::node_boot::NodeBootEnv>,
        Arc::new(vm2_cluster::node_boot::JobsImageSource(
            plane.images.clone(),
        )),
        Arc::new(FileRuntimeWriter(plane.vm_store.clone())),
        rt.clone() as Arc<dyn vm2_slot::lifecycle::SlotRuntime>,
    );
    let _ = rt.node.set(node.clone());
    let _ = host.node_runtime.set(node.clone());
    // Seed publication of node slots goes to their node (slot-host.mjs nodeHost seedFiles/syncSeed).
    let _ = host.exec_deps.seed_hosts.node.set(node.clone());
    let _ = plane.panel_port.tags.set(host.tags.clone());
    // The proxy routes' exit runner gets the same executor as the start path.
    plane.egress_runner.attach(
        host.egress.clone() as Arc<dyn vm2_hostports::egress::VmEgress>,
        &plane.proxies,
        &plane.lifecycle,
    );
    let mgr = plane.cluster.clone();
    let env = host.node_boot.clone();
    let sync: Arc<
        dyn Fn(Value) -> vm2_hostports::BoxFut<'static, Result<(), String>> + Send + Sync,
    > = Arc::new(move |vm: Value| {
        let (mgr, env, node) = (mgr.clone(), env.clone(), node.clone());
        Box::pin(async move {
            let node_id = vm2_hostports::host::node_id(&vm).unwrap_or_default();
            let ns = vm2_cluster::remote_slot::NodeSession::open(&mgr, &node_id)
                .await
                .map_err(|e| e.message)?;
            let rng = vm2_cluster::remote_fs::OsRng;
            let bs = vm2_cluster::node_boot::BootSession { ns: &ns, rng: &rng };
            vm2_cluster::node_boot::push_slot_files(
                &bs,
                &node.state,
                env.as_ref(),
                &from_serde(&vm),
                &["run"],
            )
            .await
            .map(|_| ())
            .map_err(|e| e.message)
        })
    });
    if let Some(h) = host.supervisor_hooks.get() {
        let _ = h.node_sync.set(sync);
    }
}
