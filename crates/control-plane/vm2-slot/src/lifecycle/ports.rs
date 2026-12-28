//! What the lifecycle orchestrator drives. Each port names the Node function
//! it stands for; the implementations live in other packages:
//!
//! | port | Node | implemented by |
//! |---|---|---|
//! | [`SlotRuntime`] | `startSlotReady` / `stopSlot` / `reloadSlotReady` / `destroySlot` (+ CRAG subscription teardown) / `diagnoseSlotServices` / `seedFreshCliHome` / `checkCragLicense` / `fillVmTimezoneFromExit` / drain checks | rust/slotexec (Docker Engine, guest-exec, KVM agent) over [`crate::docker_api::DockerApi`], [`crate::teardown`], [`crate::spec`] |
//! | [`ExitPort`] | `proxyPool.ensureBoundToVm` / `allocateForVm` / `unbindVm` + `bindVmProxy` | [`crate::exit_control::ExitController`] (no silent rebind) |
//! | [`VmPgMirror`] | vm-db-sync write-through + `removeVmFromDb` | [`crate::pg_mirror::PgVmMirror`] |
//! | [`LifecycleSink`] | `lifecycleTracker.recordEvent` / `onCredentialStateChange` / `onCredentialEnded` | vm2-oauth `LifecycleTracker` |
//! | [`SchedulerPort`] | `schedulerRuntime.unrestNode` / `deleteSticky`, `poolScheduler.notifyCapacity`, `slotRegistry.markSlotInactive`, `resetSlotSessionState` | scheduler engine glue (vm2d) |
//! | [`WatchdogPort`] | `kernelWatchdog.hold` / `release` / `reset`, `releaseKernelInstallSafetyHold` | S9 background jobs |
//! | [`CredentialPort`] | `vmHasSchedulableCredential`, `invalidateLiveCredentialCache` | vm2-oauth (single writer of credentials) |
//! | [`PanelPort`] | supplier tags, VM test schedule, active VM pointer in PG | panel package |
//! | [`ClusterPort`] | `ClusterManager.ensureLinkReady` / `healSlotBridges` / `confirmNodeUnreachable` / `dropSlotRelays` | vm2-cluster (S10) |

use std::future::Future;
use std::pin::Pin;

use crate::exit_control::{BootKind, ControlError, ExitAudit};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::maintain::ContainerFacts;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An error of one step, with Node's code and message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl StepError {
    pub fn new(status: u16, code: &str, message: &str) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: message.to_string(),
        }
    }
}

/// `startSlotReady(vm, projectRoot, opts)` options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartOpts {
    /// `recreate: true` (reset rebuild): the container is rebuilt.
    pub recreate: bool,
    /// `runtimeOptions.bindSubscription` (operator start from the panel).
    pub bind_subscription: bool,
    /// Which lifecycle step asks (for logs/metrics; Node has no such field).
    pub by: &'static str,
    /// `runtimeOptions.pinnedImageId`: a cold migration boots this exact image id (node slots).
    pub pinned_image_id: Option<String>,
    /// `opts.allowMissingCredential` (kernel install / CRAG rollback boot, kernel-install.mjs:240,866):
    /// the kernel is started and judged ready without a slot credential.
    pub allow_missing_credential: bool,
    /// `opts.useInstalledCrag` (kernel-install.mjs:241,868): boot the CRAG tree already installed in
    /// the slot home (no layout over it; vm-runtime.mjs:1948, slot-runtime.mjs:298).
    pub use_installed_crag: bool,
}

/// Result of `startSlotReady` (the fields `powerOnSlot` and the routes read).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Boot {
    pub ok: bool,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub error: Option<String>,
    /// `boot.runtime || boot.docker.runtime`.
    pub runtime: Option<JsObject>,
    /// `boot.rust_ok === false || boot.rust?.ok === false || boot.kernel?.ok === false` → `Some(false)`.
    pub kernel_ok: Option<bool>,
    pub kernel_code: Option<String>,
    pub kernel_error: Option<String>,
    /// `kernel.skipped && kernel.reason` (e.g. `no_credential`).
    pub kernel_skipped: Option<String>,
    /// `publicSlotBoot(boot)` (panel-api.mjs:206) as the execution layer reports it, for the panel's
    /// `POST /start` answer (`boot.rust_ok`, `boot.rust.{code,error,reason}` are what the console
    /// reads). `None` = the execution layer did not provide one (the panel answers `{ ok }`).
    pub public_view: Option<JsObject>,
}

/// Result of `stopSlot(vm)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Halt {
    pub ok: bool,
    pub error: Option<String>,
    /// `absent` / `already-stopped` / `stopped`.
    pub action: String,
    pub runtime: Option<JsObject>,
    /// `publicSlotBoot(halt)` for the panel's `POST /stop` answer (`None` → `{ ok, action }`).
    pub public_view: Option<JsObject>,
}

/// Result of `reloadSlotReady(vm, projectRoot, { routing })`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reloaded {
    pub ok: bool,
    pub code: Option<String>,
    pub error: Option<String>,
    pub action: String,
    pub runtime: Option<JsObject>,
}

/// Result of a teardown (`destroySlot`, through the CRAG subscription when
/// one is attached). `ok` only when the container is confirmed gone (404).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Destroy {
    pub ok: bool,
    pub http_status: Option<u16>,
    pub code: Option<String>,
    pub error: Option<String>,
    /// `removed` / `absent`.
    pub action: String,
    pub reclaim_pending: bool,
}

/// `diagnoseSlotServices(vm)` (only `ok` and the failing checks matter here).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagnosis {
    pub ok: bool,
    /// `(id, status, code)` per check.
    pub checks: Vec<(String, String, Option<String>)>,
    pub raw: JsValue,
}

/// `publicSlotBoot(boot)` (panel-api.mjs:206): the panel-safe view of a boot / halt result
/// (no host paths, container ids, IPs or PIDs). `undefined` fields are left out.
pub fn public_slot_boot(boot: &JsValue) -> Option<JsObject> {
    let b = boot.as_object()?;
    let mut out = JsObject::new();
    for k in ["ok", "action", "engine", "rust_ok"] {
        if let Some(v) = b.get(k) {
            out.set(k, v.clone());
        }
    }
    for k in ["code", "error"] {
        if let Some(v) = b.get(k).filter(|v| v.truthy()) {
            out.set(k, v.clone());
        }
    }
    if let Some(v) = b.get("skipped").filter(|v| !v.is_null()) {
        out.set("skipped", v.clone());
    }
    if let Some(v) = b.get("reason").filter(|v| v.truthy()) {
        out.set("reason", v.clone());
    }
    if let Some(JsValue::Object(r)) = b.get("rust") {
        let mut rr = JsObject::new();
        for k in ["ok", "skipped", "reason", "engine", "code", "error"] {
            if let Some(v) = r.get(k) {
                rr.set(k, v.clone());
            }
        }
        out.set("rust", rr);
    }
    Some(out)
}

/// The execution layer of one slot (see module docs).
pub trait SlotRuntime: Send + Sync {
    fn start_ready<'a>(&'a self, vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot>;
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt>;
    fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded>;
    /// `teardownSlot(vm, subscription)`: `reclaim_seat` = pass the CRAG
    /// subscription (delete, traits reset) so its H2 seat is reclaimed after a
    /// confirmed destroy; keep-mode reset passes none.
    fn destroy<'a>(&'a self, vm: &'a JsObject, reclaim_seat: bool) -> BoxFut<'a, Destroy>;
    /// The slot was stopped on request and is recorded `stopped`: give its CRAG host-subscription
    /// seat back. A failure is left to the subscription's own pass; the stop stands.
    fn release_stopped_seat<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        let _ = vm;
        Box::pin(async {})
    }
    fn diagnose<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Diagnosis>;
    /// `seedFreshCliHome(projectRoot, vm, runtimeOptions)`: seed files and the
    /// resolved kernel payload of a rebuilt home.
    fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>>;
    /// `seedFreshCliHome(projectRoot, vm, { routing, preinstallBoth })` of a create
    /// (`preinstallBoth`: lay out cli-node and the CRAG package together).
    fn seed_fresh_home_with<'a>(
        &'a self,
        vm: &'a JsObject,
        preinstall_both: bool,
    ) -> BoxFut<'a, Result<(), StepError>> {
        let _ = preinstall_both;
        self.seed_fresh_home(vm)
    }
    /// `checkCragLicense(projectRoot, vm, routing)`.
    fn check_crag_license(&self, vm: &JsObject) -> Result<(), StepError>;
    /// `fillVmTimezoneFromExit(projectRoot, proxyPool, id)` (reads saved proxy geo).
    fn fill_timezone<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()>;
    /// `waitForSlotDrain` + `checkNativeSlotDrained` under the maintenance hold.
    fn wait_drained<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>>;
    /// Probes and disk operations of slot maintenance (`None`: maintenance answers 503).
    fn maintain(&self) -> Option<&dyn MaintainPort> {
        None
    }
    /// `slotDockerCpus(vm)` validation for a Docker slot (400 `invalid_machine`).
    fn validate_machine(&self, vm: &JsObject) -> Result<(), StepError> {
        let _ = vm;
        Ok(())
    }
}

/// Daemon and guest access of [`crate::maintain`].
pub trait MaintainPort: Send + Sync {
    /// The routing document (disk defaults, data plane).
    fn routing(&self) -> JsValue;
    /// The slot container; `Ok(None)` = absent, `Err` = the daemon could not answer.
    fn container<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<ContainerFacts>, String>>;
    /// stdout of `df -kP <path>` inside the running slot.
    fn guest_df<'a>(&'a self, vm: &'a JsObject, path: &'a str) -> BoxFut<'a, Option<String>>;
    /// `qemu-img resize kvm/disk.qcow2 <gb>G` in a one-shot runner. The slot is stopped.
    fn resize_overlay<'a>(
        &'a self,
        vm: &'a JsObject,
        target_gb: u64,
    ) -> BoxFut<'a, Result<(), String>>;
    /// The image the next boot of this custom-erofs slot would use, when its `kin-kvm-entry`
    /// cannot expand an existing state disk. `Ok(None)`: it can.
    fn runner_without_boot_expand<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<String>, String>>;
    /// A wrap-dataplane slot whose CLI payload is missing or incomplete.
    fn wrap_cli_missing(&self, vm: &JsObject) -> bool;
    fn materialize_wrap_cli(&self, vm: &JsObject) -> Result<(), String>;
    /// How long a booting runner may take to finish expanding its state disk.
    fn expand_wait(&self) -> std::time::Duration {
        std::time::Duration::from_secs(180)
    }
}

/// Exit operations (all through the exit controller; never a silent rebind).
pub trait ExitPort: Send + Sync {
    /// Boot of an existing slot (start / recover / reset rebuild): keep the
    /// bound exit, refuse an unusable one, first-assign only an exit-less slot.
    fn boot(
        &self,
        vm_id: &str,
        kind: BootKind,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError>;
    /// Whether [`Self::boot`] would accept the slot, without changing the record or the pool.
    fn check_boot(&self, vm_id: &str, owner: Option<&str>) -> Result<(), ControlError>;
    /// Create: the new record gets its first exit.
    fn create_exit(
        &self,
        vm_id: &str,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError>;
    /// The slot was deleted (container confirmed gone): leave every row.
    fn slot_deleted(&self, vm_id: &str);
    /// Create rollback: release the exit the failed create received.
    fn release_create(&self, vm_id: &str);
    /// Create with an operator-picked exit (`proxyPool.bind(pickedProxyId, id)` +
    /// `bindVmProxy`): the new, exit-less record gets that row. `Pool(code)` on refusal.
    fn create_bind(&self, vm_id: &str, proxy_id: &str) -> Result<Option<ExitAudit>, ControlError> {
        let _ = (vm_id, proxy_id);
        Err(ControlError::Pool("proxy_bind_failed".into()))
    }
    /// The pool row of an exit (`proxyPool.snapshot().proxies.find(p => p.id === id)`): its
    /// `geo` / `geo_*` / `exit_ip` columns, which `vm.proxy` does not carry.
    fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
        let _ = proxy_id;
        None
    }
}

/// PG `vms` mirror (write-through after every record write, delete on removal).
pub trait VmPgMirror: Send + Sync {
    fn upsert<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), String>>;
    /// Delete the row; a failure must be queued persistently and retried
    /// (a row left behind resurrects the slot when Node reconciles).
    fn delete<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>>;
    /// Ids whose row delete is still queued: those slots are deleted, so a
    /// create must not hand their id out again (the write-through of the new
    /// record would be refused) and the startup reconcile must not rebuild them.
    fn pending_deletes(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Lifecycle tracker calls (payloads are Node's objects, camelCase keys).
pub trait LifecycleSink: Send + Sync {
    fn record_event(&self, event: JsObject);
    fn credential_state_change(&self, event: JsObject);
    fn credential_ended(&self, event: JsObject);
}

pub trait SchedulerPort: Send + Sync {
    /// `schedulerRuntime.unrestNode(formatNodeKey('claude_vm', id))`.
    fn unrest_node(&self, node_key: &str);
    /// Recovery crosses I/O. Only the original Codex grant may be released.
    fn unrest_codex(&self, _id: &str, _original: &JsObject) -> bool {
        false
    }
    /// `poolScheduler.notifyCapacity(account_uuid || id)`.
    fn notify_capacity(&self, key: &str);
    /// `schedulerRuntime.deleteSticky({ node_type, node_id })`.
    fn delete_sticky(&self, node_type: &str, node_id: &str);
    /// `slotRegistry.markSlotInactive(id, provider)`.
    fn mark_slot_inactive(&self, vm_id: &str, provider: &str);
    /// `resetSlotSessionState({ vmId, accountId, vmEpoch })` (tool replay tables).
    fn reset_session_state(&self, vm_id: &str, account_id: Option<&str>, epoch: Option<f64>);
}

pub trait WatchdogPort: Send + Sync {
    fn hold(&self, vm_id: &str, tag: &str);
    fn release(&self, vm_id: &str, tag: &str);
    /// Whether any in-process watchdog hold currently protects this slot.
    fn is_held(&self, _vm_id: &str) -> bool {
        false
    }
    /// `watchdog.reset(id)` → `faulted`.
    fn reset(&self, vm_id: &str) -> bool;
    /// `releaseKernelInstallSafetyHold(projectRoot, id, watchdog)`.
    fn release_install_hold(&self, vm_id: &str);
    /// `watchdog.trackedIds()` for `C2` reconciler check.
    fn tracked_ids(&self) -> Vec<String> {
        Vec::new()
    }
    /// `watchdog.forget(id)` for `C2` reconciler repair.
    fn forget(&self, vm_id: &str) -> bool {
        self.reset(vm_id)
    }
}

pub trait CredentialPort: Send + Sync {
    /// `vmHasSchedulableCredential(vm, projectRoot)`.
    fn has_schedulable_credential(&self, vm: &JsObject) -> bool;
    /// `invalidateLiveCredentialCache()`.
    fn invalidate_live_cache(&self);
}

/// Cluster steps of node slots (S10). Absent = Node's "cluster not initialised" (503
/// `cluster_unavailable` on recover's `node_link` step and on a forced delete).
pub trait ClusterPort: Send + Sync {
    /// `manager.ensureLinkReady(nodeId)`.
    fn ensure_link_ready<'a>(&'a self, node_id: &'a str) -> BoxFut<'a, Result<(), StepError>>;
    /// `manager.healSlotBridges(nodeId, vmId, { force: true })` → `bridge` / `relay`.
    fn heal_slot_bridges<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, StepError>>;
    /// `manager.confirmNodeUnreachable(nodeId)` → the node state (`missing` / `backoff` / `error`).
    fn confirm_node_unreachable<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFut<'a, Result<String, StepError>>;
    /// `manager.dropSlotRelays(vmId)` (local sockets only).
    fn drop_slot_relays(&self, vm_id: &str);
    /// Validate & preflight a cluster node for `POST /vms/create` (`panel-routes.mjs:9191-9220`).
    /// Returns `Ok(crag_capable)` on success.
    fn preflight_create<'a>(
        &'a self,
        node_id: &'a str,
        codex_create: bool,
        crag_selected: bool,
        runtime: &'a str,
        kernel: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, StepError>> {
        let _ = (node_id, codex_create, crag_selected, runtime, kernel);
        Box::pin(async { Ok(false) })
    }
}

/// Panel-side bookkeeping the delete route also clears.
pub trait PanelPort: Send + Sync {
    fn supplier_tag_remove(&self, vm_id: &str);
    fn test_schedule_remove(&self, vm_id: &str);
    /// List all slot IDs currently having saved test schedules (`D3` reconciler scan).
    fn test_schedule_vm_ids(&self) -> Vec<String> {
        Vec::new()
    }
    /// `clearActiveVmFromDb()` + `reloadActiveVm(cfg)`.
    fn active_cleared(&self);
    /// `activateVmSlot(id)` after `vms/active.json` was written: `reloadActiveVm`
    /// and `accountQuota.ensure(...)`.
    fn activate(&self, vm_id: &str) {
        let _ = vm_id;
    }
}
