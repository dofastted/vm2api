use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::StepError;
use vm2_slot::vm_file::Patch;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type PatchFn = Box<dyn FnOnce(&mut JsObject) -> Patch + Send>;

pub trait SlotRecords: Send + Sync {
    fn list(&self) -> Arc<Vec<Arc<JsObject>>>;
    fn get(&self, id: &str) -> Option<JsObject>;
    fn patch<'a>(&'a self, id: &'a str, f: PatchFn) -> BoxFut<'a, Option<JsObject>>;
    fn run_serial<'a>(&'a self, id: &'a str, job: BoxFut<'static, ()>) -> BoxFut<'a, bool>;
    fn pending_deletes(&self) -> Vec<String>;
    fn routing(&self) -> Arc<JsValue>;
}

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
    pub fn down(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::Stopped { .. } | Self::Restarting
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspected {
    pub exists: bool,
    pub running: bool,
    pub status: Option<String>,
}

pub trait ContainerPort: Send + Sync {
    fn observe<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ContainerState>;
    fn inspect<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<Inspected, String>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnsureOpts {
    pub timeout_ms: u64,
    pub health_timeout_ms: Option<u64>,
    pub force: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ensured {
    pub ok: bool,
    pub reason: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthError {
    Timeout,
    Connect,
    Reset,
    TooLarge,
}

pub trait KernelPort: Send + Sync {
    fn health<'a>(&'a self, vm: &'a JsObject, timeout_ms: u64) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move { self.probe(vm, timeout_ms).await.ok() })
    }
    fn probe<'a>(
        &'a self,
        vm: &'a JsObject,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<Value, HealthError>>;
    fn ensure<'a>(
        &'a self,
        vm: &'a JsObject,
        opts: EnsureOpts,
    ) -> BoxFut<'a, Result<Ensured, String>>;
    fn restart<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Value>;
    fn slot_mismatch(&self, _vm: &JsObject, _health: &Value, _routing: &JsValue) -> Option<f64> {
        None
    }
    fn uses_cc_node(&self, _vm: &JsObject) -> bool {
        false
    }
    fn configured_slots(&self, _vm: &JsObject) -> Option<f64> {
        None
    }
    fn hop_inflight(&self, _vm_id: &str) -> u32 {
        0
    }
    fn starting(&self, _vm_id: &str) -> bool {
        false
    }
}

/// Boot a recorded-running slot via exit-safe lifecycle: keep bound exit or refuse, never rebind.
pub trait BootPort: Send + Sync {
    fn boot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>>;
    /// Full VM reboot for a wedged local KVM guest: stop then exit-safe boot only while
    /// still recorded running (never rebinds).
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

pub trait CragGate: Send + Sync {
    fn license_ok(&self, _vm: &JsObject, _routing: &JsValue) -> bool {
        true
    }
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStatus {
    pub link_ready: bool,
    pub alive: bool,
}

pub trait NodeHooks: Send + Sync {
    fn link_ready(&self, _node_id: &str) -> bool {
        true
    }
    fn kernel_reachable(&self, _vm: &JsObject) -> bool {
        true
    }
    fn bridge_status(&self, _node_id: &str, _vm_id: &str) -> Option<BridgeStatus> {
        None
    }
    fn heal_bridges<'a>(
        &'a self,
        _node_id: &'a str,
        _vm_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn node_memory(&self, _node_id: &str) -> Option<(f64, f64, i64)> {
        None
    }
    fn node_ids(&self) -> Vec<String> {
        Vec::new()
    }
}

pub trait EgressPort: Send + Sync {
    fn alive<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, bool>;
    fn ensure<'a>(&'a self, proxy: &'a JsValue) -> BoxFut<'a, bool>;
    fn reload_shared<'a>(&'a self) -> BoxFut<'a, bool>;
    fn ipv6_enabled(&self) -> bool {
        false
    }
}

pub trait SchedulerHooks: Send + Sync {
    fn timeout_fault_hold_until(&self, _vm_id: &str, _now_ms: i64) -> i64 {
        0
    }
    fn timeout_reset(&self, _vm_id: &str) {}
    fn wait_drained<'a>(&'a self, _vm_id: &'a str, _timeout_ms: u64) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
    fn push_unschedulable(&self, _node_key: &str, _reason: &str) {}
    fn inflight(&self, _vm_id: &str) -> u32 {
        0
    }
}

pub struct Noop;
impl CragGate for Noop {}
impl NodeHooks for Noop {}
impl SchedulerHooks for Noop {}
