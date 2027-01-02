use crate::identity::custom_spec::{ComputerSource, ComputerSpecStore, SourceRequest, SpecError};
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::machine_spec::MachineRandom;
use crate::naming::os_spec;

use super::{BoxFut, ClusterPort, SlotLifecycle, StepError, power, remove};

mod assemble;
mod commit;

pub use commit::sanitize_requested_id;

#[derive(Clone, Debug, Default)]
pub struct BuiltRecord {
    pub record: JsObject,
    pub machine_id: Option<String>,
    pub start_now: bool,
    pub want_proxy: bool,
    pub require_proxy: bool,
    pub picked_proxy: Option<String>,
    pub crag_selected: bool,
    pub preinstall_both: bool,
    pub bind_subscription: bool,
    pub activate: bool,
    pub display_name: Option<String>,
    pub host_codex: bool,
    pub explicit_geo: Option<JsValue>,
    pub fresh_slot_dir: bool,
}

pub trait RecordFactory: Send + Sync {
    fn build<'a>(
        &'a self,
        id: &'a str,
        index: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>>;

    fn build_with_cluster<'a>(
        &'a self,
        id: &'a str,
        index: u64,
        live: &'a [JsObject],
        cluster: Option<&'a dyn super::ClusterPort>,
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        let _ = cluster;
        self.build(id, index, live)
    }

    fn discard(&self, _id: &str, _built: &BuiltRecord) {}

    fn write_machine_id(&self, path: &str, machine_id: &str) -> std::io::Result<()> {
        crate::protocols::write_guest_machine_id(path, machine_id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct CreateSpec {
    pub requested_id: Option<String>,
    pub historic_ids: Vec<String>,
    pub start_now: bool,
    pub want_proxy: bool,
    pub owner_user_id: Option<String>,
    pub crag_selected: bool,
    pub bind_subscription: bool,
}

pub trait CreateEnv: Send + Sync {
    fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>>;
    fn local_crag_supported(&self) -> bool;
    fn preflight_kernels(&self, vm: &JsObject) -> Result<(), String>;
    fn computer_pack(
        &self,
        probe: &JsObject,
        live: &[JsObject],
    ) -> Result<JsObject, (String, String)>;
    fn ensure_slot(
        &self,
        id: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)>;
    fn ensure_slot_for_provider(
        &self,
        id: &str,
        _provider: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        self.ensure_slot(id, display_name, created_at)
    }
    fn sync_slot_display_name(&self, _id: &str, _provider: &str, _display_name: &str) {}
    fn release_slot(&self, _id: &str, _provider: &str) {}
    fn ensure_profile(&self, _vm: &mut JsObject) {}
    fn picked_proxy_state(&self, proxy_id: &str, owner: Option<&str>, role: &str) -> Option<bool>;
    fn random(&self) -> &dyn MachineRandom;
    fn computer_specs(&self) -> Option<ComputerSpecStore> {
        None
    }
    fn builtin_backup_enabled(&self) -> bool {
        true
    }
    fn builtin_supports_os(&self, _os: &str) -> bool {
        self.builtin_backup_enabled()
    }
    fn slot_dir_exists(&self, _id: &str) -> bool {
        false
    }
    fn discard_computer(&self, _id: &str, _slot_dir_existed: bool) {}
}

#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub role: String,
    pub user_id: Option<String>,
    pub bind_subscription: bool,
    pub integration_token_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CreateDefaults {
    pub runtime: Option<String>,
    pub kernel: Option<String>,
}

pub struct BodyFactory<'e> {
    pub body: JsObject,
    pub routing: JsValue,
    pub caller: Caller,
    pub env: &'e dyn CreateEnv,
    pub now_ms: i64,
    pub defaults: CreateDefaults,
}

fn bad(status: u16, code: &str, message: &str) -> StepError {
    StepError::new(status, code, message)
}

fn has(o: &JsObject, k: &str) -> bool {
    o.contains_key(k)
}

fn strict_int(v: Option<&JsValue>, min: f64, max: f64) -> bool {
    matches!(v, Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 && *n >= min && *n <= max)
}

fn owner_of(v: Option<&JsValue>) -> Option<String> {
    let s = match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => return None,
    };
    let t = js_trim(&s).to_string();
    (!t.is_empty()).then_some(t)
}

pub fn kernel_for_index(i: u64) -> &'static str {
    let pool: Vec<&str> = crate::naming::OS_ORDER
        .iter()
        .copied()
        .filter(|k| !os_spec(k).is_some_and(|s| s.crag_only))
        .collect();
    let n = (i as i64 - 1).rem_euclid(pool.len() as i64) as usize;
    pool[n]
}

const INVALID_COMPUTER_OS: &str = "computer_os 仅支持 linux、macos 或 windows";
const INVALID_COMPUTER_ARCH: &str = "computer_arch 仅支持 any、arm64 或 x64";
const INVALID_COMPUTER_SOURCE: &str = "computer_source 必须是 synthetic、builtin、user_db（共享真机数据库，别名 shared_db）、merged_prefer_user 或 custom_spec";

fn spec_error(e: SpecError) -> StepError {
    StepError::new(e.status, e.code, &e.message)
}

fn trimmed_id(v: Option<&JsValue>) -> Option<String> {
    v.and_then(JsValue::as_str)
        .map(|s| js_trim(s).to_string())
        .filter(|s| !s.is_empty())
}

pub fn parse_source_request(body: &JsObject) -> Result<SourceRequest, StepError> {
    parse_source_request_with_default(body, ComputerSource::Builtin)
}

pub fn parse_source_request_with_default(
    body: &JsObject,
    default_source: ComputerSource,
) -> Result<SourceRequest, StepError> {
    let source = match body.get("computer_source") {
        None | Some(JsValue::Null) => default_source,
        Some(JsValue::String(s)) if js_trim(s).is_empty() => default_source,
        Some(JsValue::String(s)) => ComputerSource::parse(s)
            .ok_or_else(|| bad(400, "invalid_computer_source", INVALID_COMPUTER_SOURCE))?,
        Some(_) => return Err(bad(400, "invalid_computer_source", INVALID_COMPUTER_SOURCE)),
    };
    let req = SourceRequest {
        source,
        db_id: trimmed_id(body.get("computer_db_id")),
        spec_id: trimmed_id(body.get("computer_spec_id")),
    };
    match source {
        ComputerSource::CustomSpec if req.spec_id.is_none() => Err(bad(
            400,
            "computer_spec_required",
            "所选规格来源需要 computer_spec_id（自定义规格）",
        )),
        _ => Ok(req),
    }
}

pub const SLOT_LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];

pub fn standard_seed_policy(default_enabled: bool) -> JsObject {
    let mut partial = JsObject::new();
    partial.set("telemetry_disabled", !default_enabled);
    super::remove::default_seed_policy(Some(&partial))
}

#[cfg(test)]
pub(crate) mod codex_lifecycle_tests {
    use super::*;
    use crate::env::SlotEnv;
    use crate::exit_control::{BootKind, ControlError, ExitAudit};
    use crate::lifecycle::{
        Boot, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink, PanelPort,
        Reloaded, ResetMode, SchedulerPort, SlotCmd, SlotRuntime, StartBy, VmPgMirror,
        WatchdogPort, remove::IdentitySource,
    };
    use crate::machine_spec::SystemRandom;
    use crate::trash::SlotTrash;
    use crate::util::SystemClock;
    use crate::vm_file::VmStore;
    use std::sync::{Arc, Mutex};

    use crate::lifecycle::StartOpts;
    use crate::vm_file::Patch;

    mod lifecycle;
    mod recovery;

    struct TestCreateEnv {
        providers: Mutex<Vec<String>>,
        probes: Mutex<Vec<JsObject>>,
        specs_root: Option<std::path::PathBuf>,
        backup_enabled: bool,
        backup_supports_windows: bool,
    }
    impl TestCreateEnv {
        fn new() -> Self {
            Self {
                providers: Mutex::new(Vec::new()),
                probes: Mutex::new(Vec::new()),
                specs_root: None,
                backup_enabled: true,
                backup_supports_windows: true,
            }
        }
    }
    impl CreateEnv for TestCreateEnv {
        fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn local_crag_supported(&self) -> bool {
            false
        }
        fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
            Ok(())
        }
        fn computer_pack(
            &self,
            probe: &JsObject,
            _live: &[JsObject],
        ) -> Result<JsObject, (String, String)> {
            self.probes.lock().unwrap().push(probe.clone());
            let mut o = JsObject::new();
            o.set("hostname", "codex-box");
            o.set("guest_machine_id", "0123456789abcdef0123456789abcdef");
            o.set("device_id", "dev-01");
            o.set("locale", "en_US.UTF-8");
            Ok(o)
        }
        fn ensure_slot(
            &self,
            id: &str,
            display_name: Option<&str>,
            created_at: &str,
        ) -> Option<(String, f64)> {
            self.ensure_slot_for_provider(id, "anthropic", display_name, created_at)
        }
        fn ensure_slot_for_provider(
            &self,
            _id: &str,
            provider: &str,
            _display_name: Option<&str>,
            _created_at: &str,
        ) -> Option<(String, f64)> {
            let mut list = self.providers.lock().unwrap();
            list.push(provider.to_string());
            let seq = list.iter().filter(|p| p.as_str() == provider).count() as f64;
            let prefix = if provider == "openai" { "c" } else { "a" };
            Some((format!("vm-{prefix}-{:02}", seq as u64), seq))
        }
        fn picked_proxy_state(
            &self,
            proxy_id: &str,
            _owner: Option<&str>,
            _role: &str,
        ) -> Option<bool> {
            Some(proxy_id == "px-ok" || crate::naming::is_local_egress_id(proxy_id))
        }
        fn random(&self) -> &dyn MachineRandom {
            &SystemRandom
        }
        fn computer_specs(&self) -> Option<ComputerSpecStore> {
            self.specs_root.as_ref().map(ComputerSpecStore::new)
        }
        fn builtin_backup_enabled(&self) -> bool {
            self.backup_enabled
        }
        fn builtin_supports_os(&self, os: &str) -> bool {
            if !self.backup_enabled {
                return false;
            }
            if os == "windows" {
                return self.backup_supports_windows;
            }
            true
        }
    }

    pub(crate) struct StubRuntime {
        pub(crate) ops: Mutex<Vec<String>>,
        pub(crate) fail_seed: std::sync::atomic::AtomicBool,
        pub(crate) fail_start: std::sync::atomic::AtomicBool,
        pub(crate) break_record_on_start: Mutex<Option<String>>,
    }
    impl StubRuntime {
        pub(crate) fn new() -> Self {
            Self {
                ops: Mutex::new(Vec::new()),
                fail_seed: std::sync::atomic::AtomicBool::new(false),
                fail_start: std::sync::atomic::AtomicBool::new(false),
                break_record_on_start: Mutex::new(None),
            }
        }
    }
    impl SlotRuntime for StubRuntime {
        fn start_ready<'a>(&'a self, vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("start:{id}"));
            let mut rt = JsObject::new();
            rt.set("type", "host");
            rt.set("stopped", false);
            let fail = self.fail_start.load(std::sync::atomic::Ordering::SeqCst);
            if fail {
                if let Some(path) = self.break_record_on_start.lock().unwrap().as_deref() {
                    let _ = std::fs::remove_file(path);
                    std::fs::create_dir_all(path).unwrap();
                }
            }
            Box::pin(async move {
                if fail {
                    return Boot {
                        ok: false,
                        code: Some("runtime_start_failed".into()),
                        error: Some("boom".into()),
                        ..Boot::default()
                    };
                }
                Boot {
                    ok: true,
                    runtime: Some(rt),
                    ..Boot::default()
                }
            })
        }
        fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("stop:{id}"));
            let mut rt = JsObject::new();
            rt.set("type", "host");
            rt.set("stopped", true);
            Box::pin(async move {
                Halt {
                    ok: true,
                    action: "stopped".into(),
                    runtime: Some(rt),
                    ..Halt::default()
                }
            })
        }
        fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("reload:{id}"));
            Box::pin(async move {
                Reloaded {
                    ok: true,
                    action: "reloaded".into(),
                    ..Reloaded::default()
                }
            })
        }
        fn destroy<'a>(&'a self, vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("destroy:{id}"));
            Box::pin(async move {
                Destroy {
                    ok: true,
                    action: "absent".into(),
                    ..Destroy::default()
                }
            })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            Box::pin(async {
                Diagnosis {
                    ok: true,
                    ..Diagnosis::default()
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("seed:{id}"));
            let fail = self.fail_seed.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(StepError::new(500, "seed_failed", "seed failed"))
                } else {
                    Ok(())
                }
            })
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

    pub(crate) struct StubExit {
        pub(crate) store: Arc<VmStore>,
    }
    impl ExitPort for StubExit {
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
            vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            self.create_bind(vm_id, "px-ok")
        }
        fn create_bind(
            &self,
            vm_id: &str,
            proxy_id: &str,
        ) -> Result<Option<ExitAudit>, ControlError> {
            let pid = proxy_id.to_string();
            if let Ok(Some(mut r)) = self.store.read(vm_id) {
                let mut p = JsObject::new();
                p.set("id", pid.as_str());
                if pid == crate::naming::LOCAL_EGRESS_ID {
                    p.set("kind", "local");
                    p.set("direct", true);
                } else {
                    p.set("url", "socks5://127.0.0.1:1080");
                }
                r.set("proxy", p);
                let _ = self.store.write_exit(vm_id, &r);
            }
            Ok(Some(ExitAudit {
                vm_id: vm_id.into(),
                kind: "create",
                from: None,
                to: Some(proxy_id.into()),
                exit_changed: true,
                actor: "test".into(),
                at_ms: 0,
                detail: String::new(),
            }))
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, _vm_id: &str) {}
        fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
            (proxy_id == "px-ok").then(|| {
                let mut r = JsObject::new();
                r.set("id", "px-ok");
                r.set("host", "127.0.0.1");
                r.set("geo_ip", "203.0.113.7");
                r.set("geo_timezone", "Asia/Tokyo");
                r
            })
        }
    }

    pub(crate) struct NoopMirror;
    impl VmPgMirror for NoopMirror {
        fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub(crate) struct NoopEvents;
    impl LifecycleSink for NoopEvents {
        fn record_event(&self, _event: JsObject) {}
        fn credential_state_change(&self, _event: JsObject) {}
        fn credential_ended(&self, _event: JsObject) {}
    }

    pub(crate) struct RecordingScheduler {
        pub(crate) sticky_deleted: Mutex<Vec<(String, String)>>,
        pub(crate) inactive: Mutex<Vec<(String, String)>>,
    }
    impl SchedulerPort for RecordingScheduler {
        fn unrest_node(&self, _node_key: &str) {}
        fn notify_capacity(&self, _key: &str) {}
        fn delete_sticky(&self, node_type: &str, node_id: &str) {
            self.sticky_deleted
                .lock()
                .unwrap()
                .push((node_type.into(), node_id.into()));
        }
        fn mark_slot_inactive(&self, vm_id: &str, provider: &str) {
            self.inactive
                .lock()
                .unwrap()
                .push((vm_id.into(), provider.into()));
        }
        fn reset_session_state(
            &self,
            _vm_id: &str,
            _account_id: Option<&str>,
            _epoch: Option<f64>,
        ) {
        }
    }

    pub(crate) struct NoopWatchdog;
    impl WatchdogPort for NoopWatchdog {
        fn hold(&self, _vm_id: &str, _tag: &str) {}
        fn release(&self, _vm_id: &str, _tag: &str) {}
        fn reset(&self, _vm_id: &str) -> bool {
            false
        }
        fn release_install_hold(&self, _vm_id: &str) {}
    }

    pub(crate) struct StubCreds;
    impl CredentialPort for StubCreds {
        fn has_schedulable_credential(&self, vm: &JsObject) -> bool {
            vm.get("codex")
                .and_then(|c| c.get("has_access"))
                .is_some_and(JsValue::truthy)
        }
        fn invalidate_live_cache(&self) {}
    }

    pub(crate) struct NoopPanel;
    impl PanelPort for NoopPanel {
        fn supplier_tag_remove(&self, _vm_id: &str) {}
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn active_cleared(&self) {}
    }

    static CODEX_IDENTITY_NET: Mutex<Vec<(Option<String>, Option<String>)>> =
        Mutex::new(Vec::new());

    struct StubIdentity;
    impl IdentitySource for StubIdentity {
        fn ensure_codex_identity(
            &self,
            _id: &str,
            _vm: &JsObject,
            _explicit_geo: Option<&JsValue>,
            proxy_geo: Option<&JsValue>,
            proxy_ip: Option<&str>,
        ) -> Result<Option<JsObject>, StepError> {
            let tz = proxy_geo
                .and_then(|g| g.get("timezone"))
                .and_then(JsValue::as_str)
                .map(str::to_owned);
            CODEX_IDENTITY_NET
                .lock()
                .unwrap()
                .push((tz, proxy_ip.map(str::to_owned)));
            Ok(None)
        }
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

    fn make_lifecycle(
        root: &std::path::Path,
    ) -> (
        Arc<SlotLifecycle>,
        Arc<StubRuntime>,
        Arc<RecordingScheduler>,
    ) {
        let clock = Arc::new(SystemClock);
        let root_str = root.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let runtime = Arc::new(StubRuntime::new());
        let sched = Arc::new(RecordingScheduler {
            sticky_deleted: Mutex::new(Vec::new()),
            inactive: Mutex::new(Vec::new()),
        });
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash,
            runtime: runtime.clone(),
            exit: Arc::new(StubExit { store }),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEvents),
            scheduler: sched.clone(),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(StubIdentity),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });
        (lc, runtime, sched)
    }

    async fn build_as(
        env: &TestCreateEnv,
        role: &str,
        user: Option<&str>,
        body: JsObject,
    ) -> Result<BuiltRecord, StepError> {
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: role.into(),
                user_id: user.map(str::to_string),
                ..Default::default()
            },
            env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        f.build("vm-a-07", 7, &[]).await
    }

    #[tokio::test]
    async fn create_records_each_computer_source_and_keeps_builtin_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "vm2-slot-create-src-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let mut env = TestCreateEnv::new();
        env.specs_root = Some(root.clone());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        let pc: &str =
            include_str!("../../tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json");
        let (spec, _) = store
            .create_spec(
                Some("u-a"),
                &serde_json::json!({ "name": "Dell", "os": "linux", "hardware": {
                    "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
                    "cpu_model": "i5-13500", "ram_gb": 16 } }),
                now,
            )
            .unwrap();
        let id = |v: &serde_json::Value| v["id"].as_str().unwrap().to_string();
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);

        let plain = build_as(&env, "user", Some("u-a"), JsObject::new())
            .await
            .unwrap();
        let explicit = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new().with("computer_source", "builtin"),
        )
        .await
        .unwrap();
        for b in [&plain, &explicit] {
            for k in [
                "computer_source",
                "computer_spec_id",
                "computer_db_id",
                "computer_spec_snapshot",
            ] {
                assert!(b.record.get(k).is_none(), "{k} on a builtin record");
            }
        }
        let keys = |o: &JsObject| o.keys().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(keys(&plain.record), keys(&explicit.record));
        assert!(!root.join("slots").exists());

        let e = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "user_db")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "computer_db_empty"));
        let built = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "merged_prefer_user")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(snap.get("entries").and_then(JsValue::as_f64), Some(0.0));
        assert!(snap.get("file").is_some_and(JsValue::is_null));

        store
            .import_database(Some("u-a"), &serde_json::json!({ "content": pc }), now)
            .unwrap();

        let built = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str()),
        )
        .await
        .unwrap();
        assert_eq!(
            s(&built.record, "computer_source").as_deref(),
            Some("custom_spec")
        );
        assert_eq!(s(&built.record, "computer_spec_id"), Some(id(&spec)));
        assert_eq!(
            s(&built.record, "target_computer_os").as_deref(),
            Some("linux")
        );
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("spec.json")
        );
        assert!(root.join("slots/vm-a-07/spec.json").exists());
        let probe = env.probes.lock().unwrap().last().cloned().unwrap();
        assert_eq!(s(&probe, "computer_source").as_deref(), Some("custom_spec"));
        let e = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str())
                .with("computer_os", "macos"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "computer_os_mismatch"));

        let built = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "shared_db")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        assert_eq!(
            s(&built.record, "computer_source").as_deref(),
            Some("user_db")
        );
        assert_eq!(
            s(&built.record, "computer_db_id").as_deref(),
            Some("shared")
        );
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("corpus_mode").and_then(JsValue::as_str),
            Some("replace")
        );
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("linux-corpus.json")
        );
        assert!(
            !root.join("slots/vm-a-07/spec.json").exists(),
            "the previous pin is replaced"
        );
        let built = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("computer_source", "merged_prefer_user")
                .with("computer_db_id", "shared")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("corpus_mode").and_then(JsValue::as_str),
            Some("merge_prefer_custom")
        );
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("linux-corpus.json")
        );
        assert_eq!(snap.get("entries").and_then(JsValue::as_f64), Some(3.0));

        for (body, status, code) in [
            (
                JsObject::new().with("computer_source", "nope"),
                400,
                "invalid_computer_source",
            ),
            (
                JsObject::new().with("computer_source", 1.0),
                400,
                "invalid_computer_source",
            ),
            (
                JsObject::new().with("computer_source", "custom_spec"),
                400,
                "computer_spec_required",
            ),
            (
                JsObject::new()
                    .with("computer_source", "user_db")
                    .with("computer_db_id", "../x"),
                404,
                "not_found",
            ),
            (
                JsObject::new()
                    .with("computer_source", "custom_spec")
                    .with("computer_spec_id", "../../x"),
                404,
                "not_found",
            ),
        ] {
            let e = build_as(&env, "user", Some("u-a"), body).await.unwrap_err();
            assert_eq!((e.status, e.code.as_str()), (status, code));
        }
        let e = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("computer_source", "user_db")
                .with("computer_os", "linux")
                .with("node_id", "node-2"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "remote_unsupported"));
        assert!(
            e.message.contains("改用算法生成的虚拟机环境") && !e.message.contains("改用内置真机池"),
            "unexpected remote_unsupported copy: {}",
            e.message
        );
        let e = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("platform", "openai")
                .with("runtime_type", "docker")
                .with("computer_source", "user_db"),
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, "computer_source_unsupported");
        let bare = TestCreateEnv::new();
        let e = build_as(
            &bare,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (503, "computer_source_unavailable")
        );
        store.clear_database(Some("u-a"), "all", now).unwrap();
        assert!(root.join("slots/vm-a-07/linux-corpus.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn open_source_backup_disabled_defaults_omitted_source_to_synthetic_and_gates_builtin() {
        let root = std::env::temp_dir().join(format!(
            "vm2-slot-create-oss-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let mut env = TestCreateEnv::new();
        env.specs_root = Some(root.clone());
        env.backup_enabled = false;
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);

        // Omitting computer_source on an open-source build (backup disabled) defaults cleanly to synthetic.
        for os in ["linux", "macos", "windows"] {
            let built = build_as(
                &env,
                "user",
                Some("u-a"),
                JsObject::new().with("computer_os", os),
            )
            .await
            .unwrap();
            assert_eq!(
                s(&built.record, "computer_source").as_deref(),
                Some("synthetic"),
                "{os} omitted source should default to synthetic when backup disabled"
            );
            let probe = env.probes.lock().unwrap().last().cloned().unwrap();
            assert_eq!(s(&probe, "computer_source").as_deref(), Some("synthetic"));
        }

        // Explicit builtin fails with builtin_backup_disabled.
        let e = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_os", "linux")
                .with("computer_source", "builtin"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (400, "builtin_backup_disabled")
        );

        // merged_prefer_user fails with builtin_backup_disabled when backup is disabled (empty or populated DB).
        let e = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_os", "linux")
                .with("computer_source", "merged_prefer_user"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (400, "builtin_backup_disabled")
        );

        let store = ComputerSpecStore::new(&root);
        let pc = include_str!("../../tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json");
        store
            .import_database(
                Some("u-a"),
                &serde_json::json!({ "content": pc }),
                "2026-12-31T00:00:00.000Z",
            )
            .unwrap();
        let e = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_os", "linux")
                .with("computer_source", "merged_prefer_user"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (400, "builtin_backup_disabled")
        );

        // Remote-node placement also rejects explicit builtin when controller backup is disabled.
        struct AllowCluster;
        impl crate::lifecycle::ClusterPort for AllowCluster {
            fn ensure_link_ready<'a>(
                &'a self,
                _node_id: &'a str,
            ) -> BoxFut<'a, Result<(), StepError>> {
                Box::pin(async { Ok(()) })
            }
            fn heal_slot_bridges<'a>(
                &'a self,
                _node_id: &'a str,
                _vm_id: &'a str,
            ) -> BoxFut<'a, Result<Vec<String>, StepError>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn confirm_node_unreachable<'a>(
                &'a self,
                _node_id: &'a str,
            ) -> BoxFut<'a, Result<String, StepError>> {
                Box::pin(async { Ok(String::new()) })
            }
            fn drop_slot_relays(&self, _vm_id: &str) {}
            fn preflight_create<'a>(
                &'a self,
                _node_id: &'a str,
                _codex: bool,
                _crag: bool,
                _runtime: &'a str,
                _kernel: Option<&'a str>,
            ) -> BoxFut<'a, Result<bool, StepError>> {
                Box::pin(async { Ok(true) })
            }
        }
        let remote_factory = BodyFactory {
            body: JsObject::new()
                .with("computer_os", "linux")
                .with("computer_source", "builtin")
                .with("node_id", "node-2"),
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                user_id: None,
                bind_subscription: false,
                integration_token_id: None,
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let e = remote_factory
            .build_with_cluster("vm-a-08", 8, &[], Some(&AllowCluster))
            .await
            .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (400, "builtin_backup_disabled")
        );

        // Even when backup_enabled=true, omitted computer_source for Windows defaults cleanly to synthetic when backup has 0 Windows templates,
        // while explicit builtin or empty-DB merged_prefer_user for Windows fails upfront with builtin_backup_unsupported_os.
        env.backup_enabled = true;
        env.backup_supports_windows = false;
        let win = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new().with("computer_os", "windows"),
        )
        .await
        .unwrap();
        assert_eq!(
            s(&win.record, "computer_source").as_deref(),
            Some("synthetic")
        );
        for src in ["builtin", "merged_prefer_user"] {
            let e = build_as(
                &env,
                "user",
                Some("u-a"),
                JsObject::new()
                    .with("computer_os", "windows")
                    .with("computer_source", src),
            )
            .await
            .unwrap_err();
            assert_eq!(
                (e.status, e.code.as_str()),
                (400, "builtin_backup_unsupported_os"),
                "windows explicit {src} should be rejected upfront"
            );
        }

        // Codex Docker create with omitted computer_source still succeeds when backup_enabled=false.
        env.backup_enabled = false;
        let codex = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("platform", "openai")
                .with("runtime_type", "docker"),
        )
        .await
        .unwrap();
        let probe = env.probes.lock().unwrap().last().cloned().unwrap();
        assert_eq!(s(&probe, "computer_source").as_deref(), Some("synthetic"));
        assert_eq!(
            s(&codex.record, "computer_source").as_deref(),
            Some("synthetic")
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
