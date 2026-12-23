//! Exercise the real installer, slot queue and on-disk journal with a fake host.

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use vm2_kernelops::install::{
    BoxFut, InstallOps, InstallRegistry, InstallReq, Installer, Rollback, StartOpts,
};
use vm2_slot::env::SlotEnv;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::kernel_op::{
    KernelTarget, ResumeDecision, begin_journal, resume_decision,
};
use vm2_slot::lifecycle::remove::IdentitySource;
use vm2_slot::lifecycle::{
    Boot, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink, PanelPort,
    Reloaded, SchedulerPort, SlotLifecycle, SlotRuntime, StepError, VmPgMirror, WatchdogPort,
};
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::FixedClock;
use vm2_slot::vm_file::VmStore;

const ID: &str = "vm-a-01";
const OLD: &str = "payload-2026.12.22-crag-6.0.42";
const TAG: &str = "payload-2026.12.22-crag-6.0.43";

struct Host(PathBuf);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn install(update: bool, resume: bool) -> (Value, Value, String) {
    let root = std::env::temp_dir().join(vm2_slot::lifecycle::power::uuid_v4());
    fs::create_dir_all(root.join("vms")).unwrap();
    let host = Arc::new(Host(root.clone()));
    let project_root = root.to_string_lossy().into_owned();
    let clock = Arc::new(FixedClock(host.now_ms()));
    let store = Arc::new(VmStore::new(project_root.clone(), clock.clone()));
    let ports = Arc::new(Unused);
    let lifecycle = SlotLifecycle::new(Deps {
        trash: Arc::new(SlotTrash::new(project_root.clone(), clock.clone())),
        project_root,
        store: store.clone(),
        runtime: ports.clone(),
        exit: ports.clone(),
        mirror: ports.clone(),
        events: ports.clone(),
        scheduler: ports.clone(),
        watchdog: ports.clone(),
        credentials: ports.clone(),
        panel: ports.clone(),
        identity: ports,
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    });
    let installer = Arc::new(Installer::new(lifecycle, InstallRegistry::new()));
    let mut record = from_serde(&json!({
        "id": ID, "status": "stopped", "dataplane": "crag", "crag_kernel_version": "v2",
        "schedule_off": true, "schedule_off_reason": "stopped",
        "kernel_installation": {"kernel": "crag", "payload_tag": OLD}
    }))
    .as_object()
    .unwrap()
    .clone();
    fs::write(root.join("package"), OLD).unwrap();
    let mut target = json!({"id": ID, "kernel": "crag", "payload_tag": TAG});
    if update {
        target["update_existing"] = json!(true);
    }
    if resume {
        let pending = KernelTarget {
            kernel: "crag".into(),
            payload_tag: Some(TAG.into()),
            update_existing: true,
            keep_stopped: true,
            ..Default::default()
        };
        begin_journal(
            &mut record,
            "pending-update",
            &pending,
            false,
            host.now_ms(),
        );
    }
    store.write(ID, &record).unwrap();
    let resume_id = resume.then(|| {
        let saved = store.read(ID).unwrap().unwrap();
        let decision = resume_decision(&saved, |_| true);
        let ResumeDecision::Resume {
            operation_id,
            target: pending,
        } = decision
        else {
            panic!("stopped update must resume: {decision:?}");
        };
        assert!(pending.update_existing && pending.keep_stopped);
        assert_eq!(pending.payload_tag.as_deref(), Some(TAG));
        operation_id
    });
    let request = InstallReq {
        targets: json!([target]),
        resume_id,
        ..Default::default()
    };
    let report = installer.install(host.clone(), request).await;
    assert_eq!(report["ok"], true, "{report}");
    let saved = to_serde(&JsValue::Object(store.read(ID).unwrap().unwrap()));
    assert_eq!(saved["status"], "stopped");
    assert_eq!(saved["schedule_off"], true);
    assert!(saved["kernel_operation"].is_null());
    assert!(saved["schedule_hold"].is_null());
    assert!(!installer.registry.cache_installing(&root, "crag"));
    (
        report["items"][0].clone(),
        saved,
        fs::read_to_string(root.join("package")).unwrap(),
    )
}

#[tokio::test]
async fn stopped_crag_update_installs_pinned_package_without_starting() {
    for resume in [false, true] {
        let (item, saved, package) = install(true, resume).await;
        assert_eq!(item["payload_tag"], TAG, "{item}");
        assert_eq!(item["status"], "stopped");
        assert_eq!(item["restarted"], false);
        assert_eq!(saved["kernel_installation"]["payload_tag"], TAG);
        assert_eq!(package, TAG);
    }
}

#[tokio::test]
async fn ordinary_install_skips_stopped_slot() {
    let (item, saved, package) = install(false, false).await;
    assert_eq!(item["skipped"], true);
    assert_eq!(item["code"], "slot_stopped_preserved");
    assert_eq!(saved["kernel_installation"]["payload_tag"], OLD);
    assert_eq!(package, OLD);
}

impl InstallOps for Host {
    fn linux(&self) -> bool {
        true
    }
    fn dataplane(&self, vm: &Value) -> Option<String> {
        vm["dataplane"].as_str().map(str::to_owned)
    }
    fn is_custom_kvm(&self, _: &Value) -> bool {
        false
    }
    fn catalog(&self, _: &Value) -> Vec<Value> {
        vec![json!({"id":"crag", "ready":true, "version":"6.0.43", "payload_tag":TAG})]
    }
    fn check_license(&self, _: &Value, _: bool) -> Value {
        json!({"ok":true})
    }
    fn wait_drain<'a>(&'a self, _: &'a str) -> BoxFut<'a, Value> {
        Box::pin(async { json!({"ok":true}) })
    }
    fn kernel_health<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Value> {
        unreachable!()
    }
    fn native_drained<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async { json!({"ok":true}) })
    }
    fn prepare_rollback(&self, _: &Value) -> Result<Option<Rollback>, String> {
        unreachable!()
    }
    fn restore_rollback<'a>(
        &'a self,
        _: &'a Value,
        _: &'a Rollback,
        _: bool,
        _: bool,
    ) -> BoxFut<'a, Option<Value>> {
        unreachable!()
    }
    fn inspect_container(&self, _: &Value) -> Option<Value> {
        unreachable!()
    }
    fn image_outdated(&self, _: Option<&Value>, _: &Value) -> bool {
        false
    }
    fn stop<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async { json!({"ok":true}) })
    }
    fn suspend_restart<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async { json!({"ok":true}) })
    }
    fn materialize<'a>(&'a self, vm: &'a Value, _: f64, _: f64) -> BoxFut<'a, Value> {
        Box::pin(async move {
            assert_eq!(vm["status"], "stopped");
            assert_eq!(vm["kernel_operation"]["keep_stopped"], true);
            fs::write(self.0.join("package"), TAG).unwrap();
            json!({"ok":true})
        })
    }
    fn deploy_baked<'a>(&'a self, _: &'a Value, _: &'a str) -> BoxFut<'a, Value> {
        unreachable!()
    }
    fn seed<'a>(&'a self, _: &'a Value, _: bool) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn write_kernel_config(&self, _: &Value) -> Result<Option<(String, String)>, String> {
        Ok(Some(("config".into(), "run".into())))
    }
    fn prepare_native_dirs(&self, _: &str, _: f64, _: f64) -> Result<(), String> {
        Ok(())
    }
    fn active_manifest(&self, _: &Value) -> Option<Value> {
        None
    }
    fn start<'a>(&'a self, _: &'a Value, _: StartOpts) -> BoxFut<'a, Value> {
        panic!("must not start stopped slot")
    }
    fn restart_kernel<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Value> {
        panic!("must not restart stopped kernel")
    }
    fn cancel_kernel_start(&self, _: &str) {
        unreachable!()
    }
    fn has_schedulable_credential(&self, _: &Value) -> bool {
        unreachable!()
    }
    fn runtime_admission<'a>(&'a self, _: &'a Value, _: BoxFut<'a, Value>) -> BoxFut<'a, Value> {
        unreachable!()
    }
    fn authorize_install<'a>(
        &'a self,
        _: &'a Value,
        _: bool,
    ) -> Option<BoxFut<'a, Result<(), String>>> {
        unreachable!()
    }
    fn release_stopped_binding<'a>(
        &'a self,
        _: &'a Value,
    ) -> Option<BoxFut<'a, Result<Value, String>>> {
        unreachable!()
    }
    fn watchdog_hold<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn watchdog_release(&self, _: &str, _: &str) {}
    fn watchdog_reset(&self, _: &str) {
        unreachable!()
    }
    fn reset_health(&self, _: &str) {
        unreachable!()
    }
    fn now_ms(&self) -> i64 {
        1_770_000_000_000
    }
}

// SlotLifecycle requires these ports even when an install only patches the record.
struct Unused;
impl SlotRuntime for Unused {
    fn start_ready<'a>(
        &'a self,
        _: &'a JsObject,
        _: vm2_slot::lifecycle::StartOpts,
    ) -> BoxFut<'a, Boot> {
        unreachable!()
    }
    fn stop<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Halt> {
        unreachable!()
    }
    fn reload<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Reloaded> {
        unreachable!()
    }
    fn destroy<'a>(&'a self, _: &'a JsObject, _: bool) -> BoxFut<'a, Destroy> {
        unreachable!()
    }
    fn diagnose<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        unreachable!()
    }
    fn seed_fresh_home<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        unreachable!()
    }
    fn check_crag_license(&self, _: &JsObject) -> Result<(), StepError> {
        unreachable!()
    }
    fn fill_timezone<'a>(&'a self, _: &'a str) -> BoxFut<'a, ()> {
        unreachable!()
    }
    fn wait_drained<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        unreachable!()
    }
}

impl ExitPort for Unused {
    fn boot(
        &self,
        _: &str,
        _: BootKind,
        _: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        unreachable!()
    }
    fn check_boot(&self, _: &str, _: Option<&str>) -> Result<(), ControlError> {
        unreachable!()
    }
    fn create_exit(&self, _: &str, _: Option<&str>) -> Result<Option<ExitAudit>, ControlError> {
        unreachable!()
    }
    fn slot_deleted(&self, _: &str) {}
    fn release_create(&self, _: &str) {}
}

impl VmPgMirror for Unused {
    fn upsert<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn delete<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<(), String>> {
        unreachable!()
    }
}

impl LifecycleSink for Unused {
    fn record_event(&self, _: JsObject) {}
    fn credential_state_change(&self, _: JsObject) {}
    fn credential_ended(&self, _: JsObject) {}
}

impl SchedulerPort for Unused {
    fn unrest_node(&self, _: &str) {}
    fn notify_capacity(&self, _: &str) {}
    fn delete_sticky(&self, _: &str, _: &str) {}
    fn mark_slot_inactive(&self, _: &str, _: &str) {}
    fn reset_session_state(&self, _: &str, _: Option<&str>, _: Option<f64>) {
        unreachable!()
    }
}

impl WatchdogPort for Unused {
    fn hold(&self, _: &str, _: &str) {}
    fn release(&self, _: &str, _: &str) {}
    fn reset(&self, _: &str) -> bool {
        unreachable!()
    }
    fn release_install_hold(&self, _: &str) {}
}

impl CredentialPort for Unused {
    fn has_schedulable_credential(&self, _: &JsObject) -> bool {
        unreachable!()
    }
    fn invalidate_live_cache(&self) {}
}

impl PanelPort for Unused {
    fn supplier_tag_remove(&self, _: &str) {}
    fn test_schedule_remove(&self, _: &str) {}
    fn active_cleared(&self) {}
}

impl IdentitySource for Unused {
    fn computer_pack(&self, _: &JsObject) -> Result<JsObject, StepError> {
        unreachable!()
    }
    fn regenerate_machine(&self, _: Option<&JsObject>) -> JsObject {
        unreachable!()
    }
    fn project_profile(&self, _: &JsObject, _: &JsObject) -> JsObject {
        unreachable!()
    }
    fn rotate_machine_profile(
        &self,
        _: &JsObject,
        _: &str,
        _: &JsValue,
        _: Option<&JsValue>,
    ) -> JsObject {
        unreachable!()
    }
    fn nonce_hex(&self) -> String {
        unreachable!()
    }
}
