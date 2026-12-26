//! Maintenance and power cycles: record updates and the order of runner and disk operations.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use vm2_slot::env::SlotEnv;
use vm2_slot::exit::ExitError;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::lifecycle::kernel_switch::{
    KernelRestart, KernelSwitchRuntime, LayoutFailure, ReleaseOutcome, SwitchCtx, SwitchJobs,
};
use vm2_slot::lifecycle::ports::MaintainPort;
use vm2_slot::lifecycle::remove::IdentitySource;
use vm2_slot::lifecycle::{
    Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink,
    PanelPort, Reloaded, SchedulerPort, SlotCmd, SlotLifecycle, SlotRuntime, StartOpts, StepError,
    VmPgMirror, WatchdogPort,
};
use vm2_slot::maintain::{ContainerFacts, Options, normalize_components};
use vm2_slot::naming::InspectInfo;
use vm2_slot::recreate::InspectedContainer;
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::{Clock, FixedClock};
use vm2_slot::vm_file::{Patch, VmStore};

const GIB: u64 = 1 << 30;
const ID: &str = "vm-a-01";

/// What the fake host did, in order.
type Log = Arc<Mutex<Vec<String>>>;

struct Host {
    log: Log,
    root: PathBuf,
    running: Mutex<bool>,
    start_ok: bool,
    needs_binding: bool,
    resize_ok: bool,
    /// The runner expands `slot-state.ext4` while booting (as `kin-kvm-entry` does).
    boot_expands: bool,
    /// An operator write landing while the slot is stopped for maintenance.
    during_stop: Mutex<Option<Arc<VmStore>>>,
    /// In-flight requests never finish.
    drain_stuck: bool,
    /// The daemon stops answering inspects once the runner is down.
    inspect_fails_when_stopped: bool,
    /// The runner was created without its KVM machine identity: maintenance rebuilds it.
    outdated: bool,
    /// What the check of the image the next boot would use answers.
    runner_check: Result<Option<String>, String>,
}

impl Host {
    fn note(&self, what: impl Into<String>) {
        self.log.lock().unwrap().push(what.into());
    }

    fn kvm(&self, file: &str) -> PathBuf {
        self.root.join("vms").join(ID).join("kvm").join(file)
    }
}

impl SlotRuntime for Host {
    fn start_ready<'a>(&'a self, vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async move {
            if self.needs_binding {
                assert!(opts.bind_subscription);
            }
            let disk = vm
                .get("machine")
                .and_then(|m| m.get("disk_gb"))
                .and_then(JsValue::as_f64)
                .unwrap_or(0.0) as u64;
            self.note(format!("start disk_gb={disk} recreate={}", opts.recreate));
            if self.boot_expands && self.start_ok {
                let img = fs::File::options()
                    .write(true)
                    .open(self.kvm("slot-state.ext4"))
                    .unwrap();
                img.set_len(disk * GIB).unwrap();
            }
            *self.running.lock().unwrap() = self.start_ok;
            Boot {
                ok: self.start_ok,
                error: (!self.start_ok).then(|| "boot refused".into()),
                ..Boot::default()
            }
        })
    }

    fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async move {
            self.note("stop");
            *self.running.lock().unwrap() = false;
            if let Some(store) = self.during_stop.lock().unwrap().take() {
                store
                    .patch(ID, |r| {
                        r.set("name", "renamed during maintenance");
                        Patch::Mutated
                    })
                    .unwrap();
            }
            Halt {
                ok: true,
                action: "stopped".into(),
                ..Halt::default()
            }
        })
    }

    fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async { Reloaded::default() })
    }
    fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async { Destroy::default() })
    }
    fn release_stopped_seat<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let status = vm.get("status").and_then(JsValue::as_str).unwrap_or("");
            self.note(format!("release seat status={status}"));
        })
    }
    fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async {
            Diagnosis {
                ok: true,
                checks: vec![],
                raw: JsValue::Null,
            }
        })
    }
    fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
    fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
        if self.needs_binding {
            return Err(StepError::new(409, "license_required", "not bound"));
        }
        Ok(())
    }
    fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async move {
            self.note("drain");
            if self.drain_stuck {
                return Err(StepError::new(
                    409,
                    "slot_drain_timeout",
                    "slot still has requests in flight",
                ));
            }
            Ok(())
        })
    }
    fn maintain(&self) -> Option<&dyn MaintainPort> {
        Some(self)
    }
}

impl MaintainPort for Host {
    fn routing(&self) -> JsValue {
        from_serde(&serde_json::json!({ "vm": { "disk_gb": 1 } }))
    }
    fn container<'a>(
        &'a self,
        _vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<ContainerFacts>, String>> {
        Box::pin(async move {
            let running = *self.running.lock().unwrap();
            if self.inspect_fails_when_stopped && !running {
                return Err("daemon unreachable".into());
            }
            Ok(Some(ContainerFacts {
                inspected: InspectedContainer {
                    info: InspectInfo {
                        name: ID.into(),
                        running,
                        restarting: false,
                        pid: 0.0,
                        ip: None,
                        network_mode: None,
                        started_at: None,
                        image: Some("runner".into()),
                        image_id: None,
                        hostname: None,
                        runtime: Some("kvm".into()),
                        role: None,
                        restart_policy: None,
                        security_opts: JsValue::Null,
                        init: false,
                    },
                    env: self.outdated.then(Vec::new),
                    mounts: None,
                },
                target_image_id: None,
            }))
        })
    }
    fn runner_without_boot_expand<'a>(
        &'a self,
        _vm: &'a JsObject,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move { self.runner_check.clone() })
    }
    fn guest_df<'a>(&'a self, _vm: &'a JsObject, _path: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn resize_overlay<'a>(
        &'a self,
        _vm: &'a JsObject,
        target_gb: u64,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.note(format!("resize {target_gb}G"));
            if self.resize_ok {
                Ok(())
            } else {
                Err("qemu-img resize failed (exit=1)".into())
            }
        })
    }
    fn wrap_cli_missing(&self, _vm: &JsObject) -> bool {
        false
    }
    fn materialize_wrap_cli(&self, _vm: &JsObject) -> Result<(), String> {
        Ok(())
    }
    fn expand_wait(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

struct Nop;

struct Exit {
    error: Option<ControlError>,
}
impl ExitPort for Exit {
    fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(())
    }
    fn boot(
        &self,
        _vm_id: &str,
        _kind: BootKind,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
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
impl VmPgMirror for Nop {
    fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}
impl LifecycleSink for Nop {
    fn record_event(&self, _event: JsObject) {}
    fn credential_state_change(&self, _event: JsObject) {}
    fn credential_ended(&self, _event: JsObject) {}
}
impl SchedulerPort for Nop {
    fn unrest_node(&self, _node_key: &str) {}
    fn notify_capacity(&self, _key: &str) {}
    fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
    fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: Option<f64>) {}
}
impl WatchdogPort for Nop {
    fn hold(&self, _vm_id: &str, _tag: &str) {}
    fn release(&self, _vm_id: &str, _tag: &str) {}
    fn reset(&self, _vm_id: &str) -> bool {
        false
    }
    fn release_install_hold(&self, _vm_id: &str) {}
}
impl CredentialPort for Nop {
    fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
        true
    }
    fn invalidate_live_cache(&self) {}
}
impl PanelPort for Nop {
    fn supplier_tag_remove(&self, _vm_id: &str) {}
    fn test_schedule_remove(&self, _vm_id: &str) {}
    fn active_cleared(&self) {}
}
impl IdentitySource for Nop {
    fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
        Ok(JsObject::new())
    }
    fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
        JsObject::new()
    }
    fn project_profile(&self, _profile: &JsObject, fingerprint: &JsObject) -> JsObject {
        fingerprint.clone()
    }
    fn rotate_machine_profile(
        &self,
        _prev: &JsObject,
        _reseed_nonce: &str,
        _timezone: &JsValue,
        _locale: Option<&JsValue>,
    ) -> JsObject {
        JsObject::new()
    }
    fn nonce_hex(&self) -> String {
        "0123456789abcdef".into()
    }
}

struct Fixture {
    root: PathBuf,
    store: Arc<VmStore>,
    host: Arc<Host>,
    lc: Arc<SlotLifecycle>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Setup {
    custom: bool,
    running: bool,
    start_ok: bool,
    resize_ok: bool,
    boot_expands: bool,
    exit_error: Option<ControlError>,
    needs_binding: bool,
    drain_stuck: bool,
    inspect_fails_when_stopped: bool,
    outdated: bool,
    runner_check: Result<Option<String>, String>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            custom: false,
            running: true,
            start_ok: true,
            resize_ok: true,
            boot_expands: true,
            exit_error: None,
            needs_binding: false,
            drain_stuck: false,
            inspect_fails_when_stopped: false,
            outdated: false,
            runner_check: Ok(None),
        }
    }
}

/// A legacy KVM slot with a 4G overlay (floor 10G), or a custom-erofs one with a 1G state
/// disk and `disk_gb` 2.
fn fixture(tag: &str, setup: Setup) -> Fixture {
    let root = std::env::temp_dir().join(format!("vm2-maintain-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let kvm = root.join("vms").join(ID).join("kvm");
    fs::create_dir_all(&kvm).unwrap();
    let mut record = serde_json::json!({
        "id": ID,
        "status": if setup.running { "running" } else { "stopped" },
        "runtime": { "type": "kvm" },
        "proxy_cli_enabled": false,
        "schedule_off": true,
        "schedule_off_reason": "manual",
        "schedulable": false,
        "auto_stop": { "at": "2030-01-01T00:00:00.000Z" },
        "machine": {
            "mac": "52:54:00:00:00:01",
            "disk_serial": "serial-0001",
            "smbios": { "manufacturer": "m", "product": "p", "family": "f" },
        },
    });
    if setup.custom {
        record["kernel"] = "crag-debian13".into();
        record["machine"]["disk_gb"] = 2.into();
        let img = fs::File::create(kvm.join("slot-state.ext4")).unwrap();
        img.set_len(GIB).unwrap();
    } else {
        record["kernel"] = "debian-12".into();
        record["machine"]["disk_gb"] = 4.into();
        let mut header = vec![0u8; 72];
        header[..4].copy_from_slice(b"QFI\xfb");
        header[24..32].copy_from_slice(&(4 * GIB).to_be_bytes());
        fs::write(kvm.join("disk.qcow2"), header).unwrap();
        fs::write(kvm.join("overlay.size"), "4\n").unwrap();
    }
    fs::write(
        root.join("vms").join(format!("{ID}.json")),
        jsjson::stringify_pretty(&from_serde(&record)),
    )
    .unwrap();
    let text = root.to_string_lossy().to_string();
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(1_770_000_000_000));
    let store = Arc::new(VmStore::new(text.clone(), clock.clone()));
    let host = Arc::new(Host {
        log: Log::default(),
        root: root.clone(),
        running: Mutex::new(setup.running),
        start_ok: setup.start_ok,
        needs_binding: setup.needs_binding,
        resize_ok: setup.resize_ok,
        boot_expands: setup.custom && setup.boot_expands,
        during_stop: Mutex::new(None),
        runner_check: setup.runner_check,
        drain_stuck: setup.drain_stuck,
        inspect_fails_when_stopped: setup.inspect_fails_when_stopped,
        outdated: setup.outdated,
    });
    let nop = Arc::new(Nop);
    let lc = SlotLifecycle::new(Deps {
        project_root: text.clone(),
        store: store.clone(),
        trash: Arc::new(SlotTrash::new(text, clock.clone())),
        runtime: host.clone(),
        exit: Arc::new(Exit {
            error: setup.exit_error,
        }),
        mirror: nop.clone(),
        events: nop.clone(),
        scheduler: nop.clone(),
        watchdog: nop.clone(),
        credentials: nop.clone(),
        panel: nop.clone(),
        identity: nop,
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    });
    Fixture {
        root,
        store,
        host,
        lc,
    }
}

impl Fixture {
    async fn maintain(&self, apply: bool) -> serde_json::Value {
        self.run(Options {
            apply,
            components: normalize_components(None).unwrap(),
            disk_warn_pct: 80.0,
            no_resize: false,
            recreate_outdated: false,
        })
        .await
    }

    async fn run(&self, options: Options) -> serde_json::Value {
        let done = self
            .lc
            .execute(ID, SlotCmd::Maintain { options })
            .await
            .unwrap();
        vm2_slot::json_bridge::to_serde(done.extra.get("item").unwrap())
    }

    fn record(&self) -> serde_json::Value {
        vm2_slot::json_bridge::to_serde(&JsValue::Object(self.store.read(ID).unwrap().unwrap()))
    }

    fn log(&self) -> Vec<String> {
        self.host.log.lock().unwrap().clone()
    }

    fn overlay_size(&self) -> String {
        fs::read_to_string(self.host.kvm("overlay.size")).unwrap()
    }

    fn schedule(&self) -> serde_json::Value {
        let r = self.record();
        serde_json::json!([r["schedule_off"], r["schedule_off_reason"], r["auto_stop"]])
    }
}

fn applied(item: &serde_json::Value) -> Vec<&str> {
    item["applied_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn preview_changes_neither_the_record_nor_the_runner() {
    let f = fixture("preview", Setup::default());
    let before = f.record();
    let item = f.maintain(false).await;
    assert_eq!(f.record(), before);
    assert!(f.log().is_empty());
    assert_eq!(item["disk"]["target_gb"], 10);
    assert_eq!(
        item["planned_actions"],
        serde_json::json!(["fix_disk_gb_config", "resize_qcow2"])
    );
}

#[tokio::test]
async fn legacy_resize_keeps_schedule_switches_and_concurrent_writes() {
    let f = fixture("qcow2", Setup::default());
    let schedule = f.schedule();
    *f.host.during_stop.lock().unwrap() = Some(f.store.clone());
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], true, "{item}");
    assert_eq!(
        f.log(),
        [
            "drain",
            "stop",
            "resize 10G",
            "start disk_gb=10 recreate=false"
        ]
    );
    assert_eq!(f.overlay_size(), "10\n");
    assert_eq!(f.schedule(), schedule);
    let record = f.record();
    assert_eq!(record["machine"]["disk_gb"], 10);
    assert_eq!(record["name"], "renamed during maintenance");
    assert_eq!(record["schedule_hold"], serde_json::Value::Null);
    assert!(applied(&item).contains(&"resize_qcow2"));
}

#[tokio::test]
async fn failed_qcow2_resize_keeps_overlay_size_and_boots_the_slot_again() {
    let f = fixture(
        "qcow2-fail",
        Setup {
            resize_ok: false,
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], false);
    assert_eq!(f.overlay_size(), "4\n");
    assert_eq!(
        f.log(),
        [
            "drain",
            "stop",
            "resize 10G",
            "start disk_gb=10 recreate=false"
        ]
    );
}

#[tokio::test]
async fn stopped_legacy_slot_is_resized_and_stays_stopped() {
    let f = fixture(
        "qcow2-stopped",
        Setup {
            running: false,
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert_eq!(f.log(), ["drain", "resize 10G"]);
    assert_eq!(f.overlay_size(), "10\n");
    assert_eq!(f.record()["status"], "stopped");
    assert!(applied(&item).contains(&"resize_qcow2"));
}

#[tokio::test]
async fn custom_resize_writes_disk_gb_before_the_boot() {
    let f = fixture(
        "ext4",
        Setup {
            custom: true,
            ..Setup::default()
        },
    );
    let schedule = f.schedule();
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], true, "{item}");
    assert_eq!(f.log(), ["drain", "stop", "start disk_gb=2 recreate=false"]);
    assert_eq!(f.schedule(), schedule);
    assert!(applied(&item).contains(&"resize_state_ext4"));
}

#[tokio::test]
async fn stopped_custom_slot_is_deferred_to_its_next_start() {
    let f = fixture(
        "ext4-stopped",
        Setup {
            custom: true,
            running: false,
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert!(f.log().is_empty());
    assert_eq!(item["deferred"], true);
}

#[tokio::test]
async fn unconfirmed_expansion_is_reported_and_a_rerun_boots_the_slot_again() {
    let f = fixture(
        "ext4-pending",
        Setup {
            custom: true,
            boot_expands: false,
            ..Setup::default()
        },
    );
    fs::write(f.host.kvm("slot-state.ext4.resize-pending"), "x").unwrap();
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], false);
    let error = item["error"].as_str().unwrap();
    assert!(
        error.contains("data is kept") && error.contains("--ids=vm-a-01"),
        "{error}"
    );

    // The runner died: the record still says running, so the rerun boots it again.
    *f.host.running.lock().unwrap() = false;
    f.host.log.lock().unwrap().clear();
    f.maintain(true).await;
    assert_eq!(f.log(), ["drain", "start disk_gb=2 recreate=false"]);
}

fn finding<'a>(item: &'a serde_json::Value, code: &str) -> Option<&'a str> {
    item["findings"]
        .as_array()?
        .iter()
        .find(|f| f["code"] == code)?["detail"]
        .as_str()
}

fn disabled_proxy() -> Setup {
    Setup {
        exit_error: Some(ControlError::Exit(ExitError::ProxyUnavailable {
            proxy_id: "private-proxy-id".into(),
            reason: "disabled".into(),
        })),
        ..Setup::default()
    }
}

#[tokio::test]
async fn manual_restart_refuses_before_stop_even_when_binding() {
    for bind_subscription in [false, true] {
        let f = fixture("restart-refused", disabled_proxy());
        let before = f.record();
        let err =
            f.lc.execute(ID, SlotCmd::Restart { bind_subscription })
                .await
                .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "proxy_unavailable");
        assert!(!err.message.contains("private-proxy-id"));
        assert!(f.log().is_empty(), "{:?}", f.log());
        assert_eq!(f.record(), before);
    }
}

#[tokio::test]
async fn manual_recover_refuses_before_maintenance_and_hides_proxy_details() {
    let f = fixture("recover-refused", disabled_proxy());
    let before = f.record();
    for internal in [false, true] {
        let err =
            f.lc.execute(ID, SlotCmd::Recover { internal })
                .await
                .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "proxy_unavailable");
        assert_eq!(err.message.contains("private-proxy-id"), internal);
        if !internal {
            assert!(err.message.contains("详情请联系管理员查看"));
        }
        assert!(f.log().is_empty(), "{:?}", f.log());
        assert_eq!(f.record(), before);
    }
}

#[tokio::test]
async fn manual_restart_can_bind_a_missing_subscription_during_start() {
    let f = fixture(
        "restart-bind",
        Setup {
            needs_binding: true,
            ..Setup::default()
        },
    );
    f.lc.execute(
        ID,
        SlotCmd::Restart {
            bind_subscription: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(f.log(), ["stop", "start disk_gb=4 recreate=false"]);
}

/// A stop gives the seat back once the slot is recorded stopped. A restart keeps it.
#[tokio::test]
async fn stop_releases_the_seat_and_restart_does_not() {
    let f = fixture("stop-release", Setup::default());
    let bind_subscription = false;
    f.lc.execute(ID, SlotCmd::Restart { bind_subscription })
        .await
        .unwrap();
    assert_eq!(f.log(), ["stop", "start disk_gb=4 recreate=false"]);
    f.host.log.lock().unwrap().clear();
    let actor = "admin".into();
    f.lc.execute(ID, SlotCmd::Stop { actor }).await.unwrap();
    assert_eq!(f.log(), ["stop", "release seat status=stopped"]);
}

/// The host subscription as the kernel switch sees it: it releases the seat of a slot that is
/// confirmed stopped only.
struct Switch(Arc<Host>);

impl KernelSwitchRuntime for Switch {
    fn project_crag_license<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn initialize_seed<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, Result<(), ()>> {
        Box::pin(async { Ok(()) })
    }
    fn materialize_dataplane<'a>(
        &'a self,
        _: &'a JsObject,
        dataplane: &'a str,
    ) -> BoxFut<'a, Result<(), LayoutFailure>> {
        Box::pin(async move {
            self.0.note(format!("lay out {dataplane}"));
            Ok(())
        })
    }
    fn write_kernel_config<'a>(&'a self, _: &'a JsObject) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn restart_kernel<'a>(&'a self, _: &'a JsObject, _: bool) -> BoxFut<'a, KernelRestart> {
        Box::pin(async { (true, None, None) })
    }
    fn release_supported(&self) -> bool {
        true
    }
    fn release_stopped_binding<'a>(
        &'a self,
        _: &'a JsObject,
    ) -> BoxFut<'a, Result<ReleaseOutcome, String>> {
        Box::pin(async {
            if *self.0.running.lock().unwrap() {
                return Err("crag_subscription_stop_unconfirmed".into());
            }
            self.0.note("release seat");
            Ok(ReleaseOutcome {
                released: true,
                ..ReleaseOutcome::default()
            })
        })
    }
}

/// Leaving CRAG frees the seat of a running slot too: it is stopped, released, then started on
/// `cli-node`.
#[tokio::test]
async fn running_crag_slot_switched_to_cli_node_releases_its_seat() {
    let f = fixture("switch-release", Setup::default());
    f.store
        .patch(ID, |r| {
            r.set("dataplane", "crag");
            Patch::Mutated
        })
        .unwrap();
    let jobs = SwitchJobs::default();
    let mut body = JsObject::new();
    body.set("dataplane", "wrap");
    let ctx = SwitchCtx {
        runtime: Arc::new(Switch(f.host.clone())),
        previous_routing: JsValue::Null,
        routing: JsValue::Null,
        bind_subscription: false,
        release_binding: None,
        maintenance: false,
        crag_license_projected: false,
    };
    f.lc.kernel_switch(ID, &body, &jobs, ctx).await.unwrap();
    let job = vm2_slot::json_bridge::to_serde(&JsValue::Object(jobs.get(ID).unwrap()));
    assert_eq!(job["status"], "succeeded", "{job}");
    assert_eq!(
        f.log(),
        [
            "drain",
            "stop",
            "release seat",
            "lay out wrap",
            "start disk_gb=4 recreate=false"
        ]
    );
    let record = f.record();
    assert_eq!(record["dataplane"], "wrap");
    assert_eq!(record["status"], "running");
}

#[tokio::test]
async fn watchdog_reboot_keeps_the_runner_up_when_boot_is_refused() {
    let f = fixture(
        "reboot-refused",
        Setup {
            exit_error: Some(ControlError::ProxyRequired),
            ..Setup::default()
        },
    );
    f.store
        .patch(ID, |record| {
            record.remove("schedule_off");
            record.remove("schedule_off_reason");
            record.set("schedulable", true);
            Patch::Mutated
        })
        .unwrap();

    let err = f.lc.execute(ID, SlotCmd::Reboot).await.unwrap_err();
    assert_eq!(err.code, "proxy_required");
    assert!(f.log().is_empty(), "{:?}", f.log());
    let record = f.record();
    assert_eq!(record["status"], "running");
    assert_eq!(record["schedulable"], false);
    assert_eq!(record["unschedulable"]["reason"], "runtime_start_failed");
    assert_eq!(record["unschedulable"]["detail"]["code"], err.code);
}

#[tokio::test]
async fn watchdog_reboot_stops_then_starts_when_boot_is_allowed() {
    let f = fixture("reboot", Setup::default());
    f.lc.execute(ID, SlotCmd::Reboot).await.unwrap();
    assert_eq!(f.log(), ["stop", "start disk_gb=4 recreate=false"]);
}

#[tokio::test]
async fn a_slot_that_could_not_boot_again_is_not_stopped() {
    for custom in [false, true] {
        let f = fixture(
            if custom { "refused-ext4" } else { "refused" },
            Setup {
                custom,
                exit_error: Some(ControlError::ProxyRequired),
                ..Setup::default()
            },
        );
        let item = f.maintain(true).await;
        assert!(f.log().is_empty(), "{:?}", f.log());
        assert_eq!(item["deferred"], true);
        assert_eq!(item["ok"], true, "{item}");
        let why = finding(&item, "maintain_boot_refused").unwrap();
        assert!(why.starts_with("proxy_required"), "{why}");
        assert_eq!(f.record()["unschedulable"], serde_json::Value::Null);
        if !custom {
            assert_eq!(f.overlay_size(), "4\n");
        }
    }
}

#[tokio::test]
async fn a_rebuild_is_not_started_when_the_boot_would_be_refused() {
    let options = || Options {
        apply: true,
        components: normalize_components(Some(&["runtime".to_string()])).unwrap(),
        disk_warn_pct: 80.0,
        no_resize: false,
        recreate_outdated: true,
    };
    let setup = |exit_refuses: bool| Setup {
        outdated: true,
        exit_error: exit_refuses.then_some(ControlError::ProxyRequired),
        ..Setup::default()
    };
    let f = fixture("rebuild-refused", setup(true));
    let item = f.run(options()).await;
    assert!(f.log().is_empty(), "{:?}", f.log());
    assert_eq!(item["deferred"], true, "{item}");

    let f = fixture("rebuild", setup(false));
    let item = f.run(options()).await;
    assert_eq!(f.log(), ["drain", "stop", "start disk_gb=4 recreate=true"]);
    assert!(applied(&item).contains(&"recreate_container"), "{item}");
}

#[tokio::test]
async fn a_busy_slot_is_deferred_not_failed() {
    let f = fixture(
        "drain",
        Setup {
            drain_stuck: true,
            ..Setup::default()
        },
    );
    let schedule = f.schedule();
    let item = f.maintain(true).await;
    assert_eq!(f.log(), ["drain"]);
    assert_eq!(item["ok"], true, "{item}");
    assert_eq!(item["deferred"], true);
    assert_eq!(item["error"], serde_json::Value::Null);
    assert!(finding(&item, "slot_drain_timeout").is_some());
    assert_eq!(f.record()["schedule_hold"], serde_json::Value::Null);
    assert_eq!(f.schedule(), schedule);
}

#[tokio::test]
async fn a_docker_error_after_the_stop_still_boots_the_slot_again() {
    let f = fixture(
        "inspect-fail",
        Setup {
            inspect_fails_when_stopped: true,
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert_eq!(
        f.log(),
        ["drain", "stop", "start disk_gb=10 recreate=false"]
    );
    let error = item["error"].as_str().unwrap();
    assert!(error.starts_with("docker_inspect_error"), "{error}");
    assert_eq!(f.overlay_size(), "4\n");
}

#[tokio::test]
async fn a_record_that_cannot_be_written_stops_everything_and_reports_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture("readonly", Setup::default());
    let vms = f.root.join("vms");
    fs::set_permissions(&vms, fs::Permissions::from_mode(0o555)).unwrap();
    // Permissions do not stop root: nothing to test then.
    if fs::write(vms.join(".probe"), "x").is_ok() {
        fs::set_permissions(&vms, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let item = f.maintain(true).await;
    fs::set_permissions(&vms, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(item["ok"], false, "{item}");
    let error = item["error"].as_str().unwrap();
    assert!(error.starts_with("vm record write failed"), "{error}");
    assert!(applied(&item).is_empty(), "{item}");
    assert!(f.log().is_empty(), "{:?}", f.log());
    assert_eq!(f.overlay_size(), "4\n");
}

#[tokio::test]
async fn a_custom_slot_on_a_runner_that_cannot_expand_is_left_running() {
    let f = fixture(
        "old-runner",
        Setup {
            custom: true,
            runner_check: Ok(Some("sha256:old".into())),
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], true, "{item}");
    assert_eq!(item["deferred"], true, "{item}");
    let detail = finding(&item, "state_disk_runner_too_old").unwrap();
    assert!(detail.contains("sha256:old"), "{detail}");
    assert!(f.log().is_empty(), "{:?}", f.log());
}

#[tokio::test]
async fn an_unreadable_runner_image_fails_without_stopping_the_slot() {
    let f = fixture(
        "runner-unknown",
        Setup {
            custom: true,
            runner_check: Err("daemon unreachable".into()),
            ..Setup::default()
        },
    );
    let item = f.maintain(true).await;
    assert_eq!(item["ok"], false, "{item}");
    assert!(
        item["error"]
            .as_str()
            .unwrap()
            .contains("daemon unreachable")
    );
    assert!(f.log().is_empty(), "{:?}", f.log());
}
