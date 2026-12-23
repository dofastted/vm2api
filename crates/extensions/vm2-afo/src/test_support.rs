use std::sync::Arc;
use vm2_slot::env::SlotEnv;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::remove::IdentitySource;
use vm2_slot::lifecycle::{
    Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt,
    LifecycleSink as SlotLifecycleSink, PanelPort, Reloaded, SchedulerPort, SlotLifecycle,
    SlotRuntime, StartOpts, StepError, VmPgMirror, WatchdogPort,
};
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::SystemClock;
use vm2_slot::vm_file::VmStore;

struct NoopRt;
impl SlotRuntime for NoopRt {
    fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async { Boot::default() })
    }
    fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async { Halt::default() })
    }
    fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async { Reloaded::default() })
    }
    fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async { Destroy::default() })
    }
    fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async {
            Diagnosis {
                ok: true,
                checks: Vec::new(),
                raw: JsValue::Null,
            }
        })
    }
    fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
    fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
        Ok(())
    }
    fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
}

struct NoopExit;
impl ExitPort for NoopExit {
    fn boot(
        &self,
        _vm_id: &str,
        _kind: BootKind,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
    }
    fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
        Ok(())
    }
    fn create_exit(
        &self,
        _vm_id: &str,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
    }
    fn slot_deleted(&self, _vm_id: &str) {}
    fn release_create(&self, _vm_id: &str) {}
}

struct NoopMirror;
impl VmPgMirror for NoopMirror {
    fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct NoopSlotEvents;
impl SlotLifecycleSink for NoopSlotEvents {
    fn record_event(&self, _event: JsObject) {}
    fn credential_state_change(&self, _event: JsObject) {}
    fn credential_ended(&self, _event: JsObject) {}
}

struct NoopSched;
impl SchedulerPort for NoopSched {
    fn unrest_node(&self, _node_key: &str) {}
    fn notify_capacity(&self, _key: &str) {}
    fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
    fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: Option<f64>) {}
}

struct NoopWd;
impl WatchdogPort for NoopWd {
    fn hold(&self, _vm_id: &str, _tag: &str) {}
    fn release(&self, _vm_id: &str, _tag: &str) {}
    fn reset(&self, _vm_id: &str) -> bool {
        false
    }
    fn release_install_hold(&self, _vm_id: &str) {}
}

struct NoopCredPort;
impl CredentialPort for NoopCredPort {
    fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
        false
    }
    fn invalidate_live_cache(&self) {}
}

struct NoopPanel;
impl PanelPort for NoopPanel {
    fn supplier_tag_remove(&self, _vm_id: &str) {}
    fn test_schedule_remove(&self, _vm_id: &str) {}
    fn active_cleared(&self) {}
}

struct NoopId;
impl IdentitySource for NoopId {
    fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
        Ok(JsObject::new())
    }
    fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
        JsObject::new()
    }
    fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
        fp.clone()
    }
    fn rotate_machine_profile(
        &self,
        _prev: &JsObject,
        _nonce: &str,
        _tz: &JsValue,
        _loc: Option<&JsValue>,
    ) -> JsObject {
        JsObject::new()
    }
    fn nonce_hex(&self) -> String {
        "0123456789abcdef".into()
    }
}

pub(crate) fn stub_lifecycle_for_test(dir: &std::path::Path) -> Arc<SlotLifecycle> {
    let root_str = dir.to_string_lossy().to_string();
    let clock = Arc::new(SystemClock);
    let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
    let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
    SlotLifecycle::new(Deps {
        project_root: root_str,
        store,
        trash,
        runtime: Arc::new(NoopRt),
        exit: Arc::new(NoopExit),
        mirror: Arc::new(NoopMirror),
        events: Arc::new(NoopSlotEvents),
        scheduler: Arc::new(NoopSched),
        watchdog: Arc::new(NoopWd),
        credentials: Arc::new(NoopCredPort),
        panel: Arc::new(NoopPanel),
        identity: Arc::new(NoopId),
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    })
}
