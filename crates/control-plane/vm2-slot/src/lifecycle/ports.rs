use std::future::Future;
use std::pin::Pin;

use crate::exit_control::{BootKind, ControlError, ExitAudit};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::maintain::ContainerFacts;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartOpts {
    pub recreate: bool,
    pub bind_subscription: bool,
    pub by: &'static str,
    pub pinned_image_id: Option<String>,
    pub allow_missing_credential: bool,
    pub use_installed_crag: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Boot {
    pub ok: bool,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub error: Option<String>,
    pub runtime: Option<JsObject>,
    pub kernel_ok: Option<bool>,
    pub kernel_code: Option<String>,
    pub kernel_error: Option<String>,
    pub kernel_skipped: Option<String>,
    pub public_view: Option<JsObject>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Halt {
    pub ok: bool,
    pub error: Option<String>,
    pub action: String,
    pub runtime: Option<JsObject>,
    pub public_view: Option<JsObject>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reloaded {
    pub ok: bool,
    pub code: Option<String>,
    pub error: Option<String>,
    pub action: String,
    pub runtime: Option<JsObject>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Destroy {
    pub ok: bool,
    pub http_status: Option<u16>,
    pub code: Option<String>,
    pub error: Option<String>,
    pub action: String,
    pub reclaim_pending: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagnosis {
    pub ok: bool,
    pub checks: Vec<(String, String, Option<String>)>,
    pub raw: JsValue,
}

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

pub trait SlotRuntime: Send + Sync {
    fn start_ready<'a>(&'a self, vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot>;
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt>;
    fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded>;
    /// `reclaim_seat = true` (delete / traits reset) reclaims the CRAG H2 seat after confirmed destroy; keep-reset passes false.
    fn destroy<'a>(&'a self, vm: &'a JsObject, reclaim_seat: bool) -> BoxFut<'a, Destroy>;
    fn release_stopped_seat<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        let _ = vm;
        Box::pin(async {})
    }
    fn diagnose<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Diagnosis>;
    fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>>;
    fn seed_fresh_home_with<'a>(
        &'a self,
        vm: &'a JsObject,
        preinstall_both: bool,
    ) -> BoxFut<'a, Result<(), StepError>> {
        let _ = preinstall_both;
        self.seed_fresh_home(vm)
    }
    fn check_crag_license(&self, vm: &JsObject) -> Result<(), StepError>;
    fn fill_timezone<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()>;
    fn wait_drained<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>>;
    fn maintain(&self) -> Option<&dyn MaintainPort> {
        None
    }
    fn validate_machine(&self, vm: &JsObject) -> Result<(), StepError> {
        let _ = vm;
        Ok(())
    }
}

pub trait MaintainPort: Send + Sync {
    fn routing(&self) -> JsValue;
    fn container<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<ContainerFacts>, String>>;
    fn guest_df<'a>(&'a self, vm: &'a JsObject, path: &'a str) -> BoxFut<'a, Option<String>>;
    fn resize_overlay<'a>(
        &'a self,
        vm: &'a JsObject,
        target_gb: u64,
    ) -> BoxFut<'a, Result<(), String>>;
    fn runner_without_boot_expand<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<String>, String>>;
    fn wrap_cli_missing(&self, vm: &JsObject) -> bool;
    fn materialize_wrap_cli(&self, vm: &JsObject) -> Result<(), String>;
    fn expand_wait(&self) -> std::time::Duration {
        std::time::Duration::from_secs(180)
    }
}

pub trait ExitPort: Send + Sync {
    fn boot(
        &self,
        vm_id: &str,
        kind: BootKind,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError>;
    fn check_boot(&self, vm_id: &str, owner: Option<&str>) -> Result<(), ControlError>;
    fn create_exit(
        &self,
        vm_id: &str,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError>;
    fn slot_deleted(&self, vm_id: &str);
    fn release_create(&self, vm_id: &str);
    fn create_bind(&self, vm_id: &str, proxy_id: &str) -> Result<Option<ExitAudit>, ControlError> {
        let _ = (vm_id, proxy_id);
        Err(ControlError::Pool("proxy_bind_failed".into()))
    }
    fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
        let _ = proxy_id;
        None
    }
}

pub trait VmPgMirror: Send + Sync {
    fn upsert<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), String>>;
    /// Failed deletes must be queued persistently; a leftover PG row resurrects the slot on reconcile.
    fn delete<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>>;
    /// IDs with queued PG deletes must not be reallocated or resurrected on startup reconcile.
    fn pending_deletes(&self) -> Vec<String> {
        Vec::new()
    }
}

pub trait LifecycleSink: Send + Sync {
    fn record_event(&self, event: JsObject);
    fn credential_state_change(&self, event: JsObject);
    fn credential_ended(&self, event: JsObject);
}

pub trait SchedulerPort: Send + Sync {
    fn unrest_node(&self, node_key: &str);
    /// Recovery crosses I/O; only release the original Codex grant.
    fn unrest_codex(&self, _id: &str, _original: &JsObject) -> bool {
        false
    }
    fn notify_capacity(&self, key: &str);
    fn delete_sticky(&self, node_type: &str, node_id: &str);
    fn mark_slot_inactive(&self, vm_id: &str, provider: &str);
    fn reset_session_state(&self, vm_id: &str, account_id: Option<&str>, epoch: Option<f64>);
}

pub trait WatchdogPort: Send + Sync {
    fn hold(&self, vm_id: &str, tag: &str);
    fn release(&self, vm_id: &str, tag: &str);
    fn is_held(&self, _vm_id: &str) -> bool {
        false
    }
    fn reset(&self, vm_id: &str) -> bool;
    fn release_install_hold(&self, vm_id: &str);
    fn tracked_ids(&self) -> Vec<String> {
        Vec::new()
    }
    fn forget(&self, vm_id: &str) -> bool {
        self.reset(vm_id)
    }
}

pub trait CredentialPort: Send + Sync {
    fn has_schedulable_credential(&self, vm: &JsObject) -> bool;
    fn invalidate_live_cache(&self);
}

pub trait ClusterPort: Send + Sync {
    fn ensure_link_ready<'a>(&'a self, node_id: &'a str) -> BoxFut<'a, Result<(), StepError>>;
    fn heal_slot_bridges<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, StepError>>;
    fn confirm_node_unreachable<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFut<'a, Result<String, StepError>>;
    fn drop_slot_relays(&self, vm_id: &str);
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

pub trait PanelPort: Send + Sync {
    fn supplier_tag_remove(&self, vm_id: &str);
    fn test_schedule_remove(&self, vm_id: &str);
    fn test_schedule_vm_ids(&self) -> Vec<String> {
        Vec::new()
    }
    fn active_cleared(&self);
    fn activate(&self, vm_id: &str) {
        let _ = vm_id;
    }
}
