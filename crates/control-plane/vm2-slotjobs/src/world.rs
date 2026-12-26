//! What the loops touch, as traits. vm2d implements them over vm2-slot (records, serial queue, runtime,
//! exit-safe boot), the kernel socket client, the Docker Engine client and S10's cluster hooks; the tests
//! implement them as a scripted fake world (tests/common).
//!
//! Every method that can block on I/O returns a future; nothing here may block a runtime thread.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::StepError;
use vm2_slot::vm_file::Patch;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type PatchFn = Box<dyn FnOnce(&mut JsObject) -> Patch + Send>;

/// Slot records (vms/*.json, `active.json` excluded) and the slot queue.
pub trait SlotRecords: Send + Sync {
    /// Current records. Must be cheap (served from the registry / mtime cache, not re-parsed per call).
    fn list(&self) -> Arc<Vec<Arc<JsObject>>>;
    /// Fresh read of one record (`getVm`).
    fn get(&self, id: &str) -> Option<JsObject>;
    /// `patchVmRecord` + PG write-through, without taking the slot queue (callers that need Node's
    /// `withVmLock` wrap the call in [`SlotRecords::run_serial`]).
    fn patch<'a>(&'a self, id: &'a str, f: PatchFn) -> BoxFut<'a, Option<JsObject>>;
    /// Run `job` on the slot's serial queue (`withVmLock`). `false` when the queue refused it
    /// (exclusive job such as a migration or reset in progress).
    fn run_serial<'a>(&'a self, id: &'a str, job: BoxFut<'static, ()>) -> BoxFut<'a, bool>;
    /// Ids whose PG row delete is still queued (`PgVmMirror::pending_deletes()`): deleted slots that
    /// no loop may boot, restart or stop.
    fn pending_deletes(&self) -> Vec<String>;
    /// The loaded routing.json.
    fn routing(&self) -> Arc<JsValue>;
}

/// Container state as the watchdog reads it (`observeWatchdogContainer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    Missing,
    Stopped {
        restart_disabled: bool,
    },
    Restarting,
    Paused,
    /// Daemon/permission/transport failure: never evidence of a dead container.
    Unknown,
}

impl ContainerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Missing => "missing",
            Self::Stopped { .. } => "stopped",
            Self::Restarting => "restarting",
            Self::Paused => "paused",
            Self::Unknown => "unknown",
        }
    }
    /// `['missing', 'stopped', 'restarting'].includes(state)`: the container is really down.
    pub fn down(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::Stopped { .. } | Self::Restarting
        )
    }
}

/// `inspectSlotContainer(vm)` (the fields revive reads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspected {
    pub exists: bool,
    pub running: bool,
    pub status: Option<String>,
}

pub trait ContainerPort: Send + Sync {
    /// `observeWatchdogContainer(vm)` with its 1.5 s bound.
    fn observe<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ContainerState>;
    /// `inspectSlotContainer(vm)`; `Err` when the daemon could not answer.
    fn inspect<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<Inspected, String>>;
}

/// `ensureRustKernel(exec, { timeoutMs, healthTimeoutMs, force })` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnsureOpts {
    pub timeout_ms: u64,
    pub health_timeout_ms: Option<u64>,
    pub force: bool,
}

/// `ensureRustKernel` result (`reason`: `restarted`, `already_up`, `busy`, `container_unavailable`, …).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ensured {
    pub ok: bool,
    pub reason: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

/// Keep transport failures distinct without passing socket paths to the action log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthError {
    Timeout,
    Connect,
    Reset,
    TooLarge,
}

/// The slot kernel (kin-kernel / CRAG gateway) over its socket.
pub trait KernelPort: Send + Sync {
    /// `rustKernelHealth(exec, { timeoutMs })`; `None` when the socket is gone / unreachable.
    fn health<'a>(&'a self, vm: &'a JsObject, timeout_ms: u64) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move { self.probe(vm, timeout_ms).await.ok() })
    }
    fn probe<'a>(
        &'a self,
        vm: &'a JsObject,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<Value, HealthError>>;
    /// `ensureRustKernel`; `Err` = it threw.
    fn ensure<'a>(
        &'a self,
        vm: &'a JsObject,
        opts: EnsureOpts,
    ) -> BoxFut<'a, Result<Ensured, String>>;
    /// `restartRustKernel(exec)` (idle reload); the result's `ok` / `reason`.
    fn restart<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Value>;
    /// `kernelSlotMismatch(exec, health, routing)`: the slot count the settings ask for when the
    /// running kernel reports another one. Only compares: `ensure` / `restart` write kernel.json.
    fn slot_mismatch(&self, _vm: &JsObject, _health: &Value, _routing: &JsValue) -> Option<f64> {
        None
    }
    /// `dataplaneUsesCcNode(exec)` (kernel.json `dataplane` is cc / cc-node).
    fn uses_cc_node(&self, _vm: &JsObject) -> bool {
        false
    }
    /// kernel.json `slots_per_worker` (`kernelJobsRunning`).
    fn configured_slots(&self, _vm: &JsObject) -> Option<f64> {
        None
    }
    /// `wrapHopInflight(exec)`: requests of this process on the slot.
    fn hop_inflight(&self, _vm_id: &str) -> u32 {
        0
    }
    /// `starts.get(vmId)` (rust-kernel-supervisor.mjs:529): a kernel start of this process is in
    /// flight for the slot (a create / credential import / install boot). `ensureRustKernel`
    /// without `force` joins that start instead of launching (and cancelling) another one.
    fn starting(&self, _vm_id: &str) -> bool {
        false
    }
}

/// Boot of a recorded-running slot (`bootSlot` → `powerOnSlot(..., by: null)`). The implementation must
/// go through the lifecycle's exit port: the bound exit is kept or the boot is refused
/// (`proxy_unavailable`); it never rebinds.
pub trait BootPort: Send + Sync {
    fn boot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>>;
    /// H12-KVMREBOOT (no Node counterpart): full VM reboot of a local KVM slot whose container
    /// runs but whose guest kernel does not come back — runtime stop, then the same boot as
    /// [`BootPort::boot`] (bound exit kept or the boot refused, never rebound), on the slot's queue,
    /// only while the slot is still recorded `running` (`revive_not_running` otherwise). The record
    /// is not marked `stopped` and `schedule_off` is not touched. Default: `unsupported` (ports
    /// that cannot reboot never do).
    fn reboot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
        let _ = vm_id;
        Box::pin(async {
            Err(StepError::new(
                501,
                "unsupported",
                "this boot port cannot reboot a slot",
            ))
        })
    }
}

/// CRAG gates of a recovery.
pub trait CragGate: Send + Sync {
    /// `checkCragLicense(root, vm, routing).ok`.
    fn license_ok(&self, _vm: &JsObject, _routing: &JsValue) -> bool {
        true
    }
    /// `withCragRuntimeAdmission(vm, root, { routing, action: 'recovery' }, run)`: `run` goes only
    /// when admitted, inside the admission (a host-bound CRAG slot's seat stays reserved while it
    /// runs; a slot whose start is in flight is refused with `crag_slot_start_busy`).
    /// `Err(code)` = refused: `run` did not run.
    fn admitted<'a>(
        &'a self,
        _vm: &'a JsObject,
        run: BoxFut<'a, ()>,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            run.await;
            Ok(())
        })
    }
}

/// Cluster parts owned by S10 (remote slots reach their kernel through a local relay).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStatus {
    pub link_ready: bool,
    /// bridge + kernel relay + worker relay all alive.
    pub alive: bool,
}

pub trait NodeHooks: Send + Sync {
    /// `cluster.get(nodeId).link.state === 'ready'`.
    fn link_ready(&self, _node_id: &str) -> bool {
        true
    }
    /// `watchdogProbeVm(vm) !== null`: a node slot's kernel relay socket exists.
    fn kernel_reachable(&self, _vm: &JsObject) -> bool {
        true
    }
    /// `cluster.slotBridgeStatus(nodeId, vmId)`.
    fn bridge_status(&self, _node_id: &str, _vm_id: &str) -> Option<BridgeStatus> {
        None
    }
    /// `cluster.healSlotBridges(nodeId, vmId)` → names rebuilt.
    fn heal_bridges<'a>(
        &'a self,
        _node_id: &'a str,
        _vm_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The node's memory from its last health probe: `(total_bytes, available_bytes, at_ms)`.
    fn node_memory(&self, _node_id: &str) -> Option<(f64, f64, i64)> {
        None
    }
    /// Cluster node ids (host memory pressure samples them).
    fn node_ids(&self) -> Vec<String> {
        Vec::new()
    }
}

/// kin-egress helpers of bound exits (bridge heal). Never changes a binding.
pub trait EgressPort: Send + Sync {
    fn alive<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, bool>;
    /// `ensureProxyEgress(projectRoot, proxy)` for the record's own proxy object.
    fn ensure<'a>(&'a self, proxy: &'a JsValue) -> BoxFut<'a, bool>;
    /// `reloadSharedEgress(projectRoot, { nodeId: '' })`.
    fn reload_shared<'a>(&'a self) -> BoxFut<'a, bool>;
    /// `configuredIpv6Enabled()` (settings → SOCKS5 IPv6).
    fn ipv6_enabled(&self) -> bool {
        false
    }
}

/// The scheduler side (`vmTimeoutTracker`, telemetry push, drain).
pub trait SchedulerHooks: Send + Sync {
    /// `vmTimeoutTracker.faultHoldUntil(id, now)`.
    fn timeout_fault_hold_until(&self, _vm_id: &str, _now_ms: i64) -> i64 {
        0
    }
    /// `vmTimeoutTracker.reset(id)`.
    fn timeout_reset(&self, _vm_id: &str) {}
    /// `waitForSlotDrain(poolScheduler, [id], { timeoutMs })` → drained.
    fn wait_drained<'a>(&'a self, _vm_id: &'a str, _timeout_ms: u64) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
    /// `schedulerRuntime.enqueueTelemetry([{ node_key, schedulable, unschedulable_reason }])`.
    fn push_unschedulable(&self, _node_key: &str, _reason: &str) {}
    /// Requests in flight on the slot (scheduler + dataplane, `totalVmInflight`).
    fn inflight(&self, _vm_id: &str) -> u32 {
        0
    }
}

/// A port that does nothing (defaults everywhere).
pub struct Noop;
impl CragGate for Noop {}
impl NodeHooks for Noop {}
impl SchedulerHooks for Noop {}
