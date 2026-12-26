//! Regression tests for Codex/GPT slot lifecycle in pure-Rust `vm2-slot`:
//! create (`host` and legacy `docker`), spec/recreate/teardown, delete, and package export.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use vm2_slot::docker_api::MemoryDocker;
use vm2_slot::env::SlotEnv;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::create::{BodyFactory, Caller, CreateDefaults, CreateEnv, CreateSpec};
use vm2_slot::lifecycle::remove::IdentitySource;
use vm2_slot::lifecycle::{
    Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink,
    PanelPort, Reloaded, SchedulerPort, SlotCmd, SlotLifecycle, SlotRuntime, StartOpts, StepError,
    VmPgMirror, WatchdogPort,
};
use vm2_slot::machine_spec::{MachineRandom, SystemRandom};
use vm2_slot::naming::InspectInfo;
use vm2_slot::package::{PackageProxies, export_vm_package};
use vm2_slot::recreate::{
    CidClaim, Desired, InspectedContainer, RecreateCtx, RecreateOp, RecreateReason, evaluate,
};
use vm2_slot::spec::{HostFacts, RunArg, SlotFacts, SpecInput, build_spec, start_image};
use vm2_slot::teardown::{StopOutcome, stop_slot};
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::{Clock, FixedClock};
use vm2_slot::vm_file::VmStore;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "vm2-slot-codex-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("vms")).unwrap();
        Self(dir)
    }

    fn root(&self) -> String {
        self.0.to_string_lossy().to_string()
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct StubRuntime {
    seed_calls: AtomicUsize,
    destroy_calls: AtomicUsize,
}

impl SlotRuntime for StubRuntime {
    fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async {
            Boot {
                ok: true,
                ..Boot::default()
            }
        })
    }

    fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async {
            Halt {
                ok: true,
                action: "stopped".into(),
                ..Halt::default()
            }
        })
    }

    fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async {
            Reloaded {
                ok: true,
                action: "reloaded".into(),
                ..Reloaded::default()
            }
        })
    }

    fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim_seat: bool) -> BoxFut<'a, Destroy> {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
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
                checks: vec![],
                raw: JsValue::Null,
            }
        })
    }

    fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        self.seed_calls.fetch_add(1, Ordering::SeqCst);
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

struct StubExit;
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
        _vm_id: &str,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
    }
    fn slot_deleted(&self, _vm_id: &str) {}
    fn release_create(&self, _vm_id: &str) {}
}

struct StubMirror;
impl VmPgMirror for StubMirror {
    fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct StubSink;
impl LifecycleSink for StubSink {
    fn record_event(&self, _event: JsObject) {}
    fn credential_state_change(&self, _event: JsObject) {}
    fn credential_ended(&self, _event: JsObject) {}
}

#[derive(Default)]
struct StubScheduler {
    inactive_providers: Mutex<Vec<(String, String)>>,
}
impl SchedulerPort for StubScheduler {
    fn unrest_node(&self, _node_key: &str) {}
    fn notify_capacity(&self, _key: &str) {}
    fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
    fn mark_slot_inactive(&self, vm_id: &str, provider: &str) {
        self.inactive_providers
            .lock()
            .unwrap()
            .push((vm_id.to_string(), provider.to_string()));
    }
    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: Option<f64>) {}
}

struct StubWatchdog;
impl WatchdogPort for StubWatchdog {
    fn hold(&self, _vm_id: &str, _tag: &str) {}
    fn release(&self, _vm_id: &str, _tag: &str) {}
    fn reset(&self, _vm_id: &str) -> bool {
        false
    }
    fn release_install_hold(&self, _vm_id: &str) {}
}

struct StubCreds;
impl CredentialPort for StubCreds {
    fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
        false
    }
    fn invalidate_live_cache(&self) {}
}

struct StubPanel;
impl PanelPort for StubPanel {
    fn supplier_tag_remove(&self, _vm_id: &str) {}
    fn test_schedule_remove(&self, _vm_id: &str) {}
    fn active_cleared(&self) {}
}

struct StubIdentity;
impl IdentitySource for StubIdentity {
    fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
        let mut o = JsObject::new();
        o.set("hostname", "ws-docker-codex");
        o.set("guest_machine_id", "0123456789abcdef0123456789abcdef");
        o.set("locale", "en_US.UTF-8");
        Ok(o)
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

struct StubCreateEnv {
    providers: Mutex<Vec<String>>,
    computer_pack_calls: AtomicUsize,
}

impl StubCreateEnv {
    fn new() -> Self {
        Self {
            providers: Mutex::new(Vec::new()),
            computer_pack_calls: AtomicUsize::new(0),
        }
    }
}

impl CreateEnv for StubCreateEnv {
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
        _probe: &JsObject,
        _live: &[JsObject],
    ) -> Result<JsObject, (String, String)> {
        self.computer_pack_calls.fetch_add(1, Ordering::SeqCst);
        let mut o = JsObject::new();
        o.set("hostname", "ws-docker-codex");
        o.set("guest_machine_id", "0123456789abcdef0123456789abcdef");
        o.set("locale", "en_US.UTF-8");
        Ok(o)
    }
    fn ensure_slot(
        &self,
        _id: &str,
        _display_name: Option<&str>,
        _created_at: &str,
    ) -> Option<(String, f64)> {
        Some(("C-001".into(), 1.0))
    }
    fn ensure_slot_for_provider(
        &self,
        _id: &str,
        provider: &str,
        _display_name: Option<&str>,
        _created_at: &str,
    ) -> Option<(String, f64)> {
        self.providers.lock().unwrap().push(provider.to_string());
        let code = if provider == "openai" {
            "O-001"
        } else {
            "C-001"
        };
        Some((code.into(), 1.0))
    }
    fn picked_proxy_state(
        &self,
        _proxy_id: &str,
        _owner: Option<&str>,
        _role: &str,
    ) -> Option<bool> {
        Some(true)
    }
    fn random(&self) -> &dyn MachineRandom {
        &SystemRandom
    }
}

struct EmptyProxies;
impl PackageProxies for EmptyProxies {
    fn with_auth(&self, _proxy_id: &str) -> Option<JsObject> {
        None
    }
    fn label_of(&self, _proxy_id: &str) -> Option<String> {
        None
    }
}

fn make_lifecycle(
    root: &str,
    runtime: Arc<StubRuntime>,
    scheduler: Arc<StubScheduler>,
) -> Arc<SlotLifecycle> {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(1_770_000_000_000));
    let store = Arc::new(VmStore::new(root, clock.clone()));
    let trash = Arc::new(SlotTrash::new(root, clock.clone()));
    SlotLifecycle::new(Deps {
        project_root: root.to_string(),
        store,
        trash,
        runtime,
        exit: Arc::new(StubExit),
        mirror: Arc::new(StubMirror),
        events: Arc::new(StubSink),
        scheduler,
        watchdog: Arc::new(StubWatchdog),
        credentials: Arc::new(StubCreds),
        panel: Arc::new(StubPanel),
        identity: Arc::new(StubIdentity),
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    })
}

#[tokio::test]
async fn codex_host_slot_create_export_stop_and_delete_lifecycle() {
    let tmp = TempDirGuard::new("host-lc");
    let root = tmp.root();
    let runtime = Arc::new(StubRuntime::default());
    let scheduler = Arc::new(StubScheduler::default());
    let lc = make_lifecycle(&root, runtime.clone(), scheduler.clone());
    let env = StubCreateEnv::new();

    let mut body = JsObject::new();
    body.set("platform", "openai");
    body.set("family", "codex");
    body.set("name", "codex-host-slot");
    body.set("start", false);
    body.set("max_concurrency", 4.0);
    body.set("max_rpm", 120.0);
    body.set("max_sessions", 8.0);

    let factory = BodyFactory {
        body,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Caller::default()
        },
        env: &env,
        now_ms: 1_770_000_000_000,
        defaults: CreateDefaults::default(),
    };

    let done = lc
        .create(CreateSpec::default(), &factory)
        .await
        .expect("host Codex slot create must succeed");
    let vm = done.vm.expect("created vm record");
    let id = vm.get("id").and_then(JsValue::as_str).unwrap().to_string();

    assert_eq!(vm.get("platform").and_then(JsValue::as_str), Some("openai"));
    assert_eq!(vm.get("family").and_then(JsValue::as_str), Some("codex"));
    assert_eq!(vm.get("codex_kernel"), Some(&JsValue::Bool(true)));
    assert_eq!(
        vm.get("runtime")
            .and_then(|r| r.get("type"))
            .and_then(JsValue::as_str),
        Some("host")
    );
    assert_eq!(vm.get("kernel"), Some(&JsValue::Null));
    assert!(vm.get("dataplane").is_none());
    assert!(vm.get("machine").is_none());
    assert_eq!(vm.get("slot_code").and_then(JsValue::as_str), Some("O-001"));
    assert_eq!(env.providers.lock().unwrap().as_slice(), &["openai"]);
    assert_eq!(env.computer_pack_calls.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.seed_calls.load(Ordering::SeqCst), 0);

    let policy = vm.get("policy").unwrap();
    assert_eq!(policy.get("maxConcurrency"), Some(&JsValue::Number(4.0)));
    assert_eq!(policy.get("maxRpm"), Some(&JsValue::Number(120.0)));
    assert_eq!(policy.get("maxSessions"), Some(&JsValue::Number(8.0)));

    // Unified computer identity initialized under data/computers/<id>/
    let comp_dir = tmp.0.join("data").join("computers").join(&id);
    assert!(comp_dir.join("computer-profile.json").is_file());
    assert!(comp_dir.join("identity.json").is_file());
    let device_id = vm
        .get("device_id")
        .and_then(JsValue::as_str)
        .expect("device_id set from computer profile");
    assert_eq!(
        vm.get("codex")
            .and_then(|c| c.get("installation_id"))
            .and_then(JsValue::as_str),
        Some(device_id)
    );
    assert!(done.extra.get("computer_profile").is_some());

    // Host Codex stop_slot must skip Docker and return Absent.
    let docker = MemoryDocker::new();
    let stop_out = stop_slot(&docker, &JsValue::Object(vm.clone()))
        .await
        .expect("host Codex stop_slot must succeed without Docker");
    assert_eq!(stop_out, StopOutcome::Absent);

    // Export package with Codex credentials.
    let slot_dir = tmp.0.join("vms").join(&id);
    fs::create_dir_all(&slot_dir).unwrap();
    fs::write(
        slot_dir.join("codex-credentials.json"),
        r#"{"accounts":[{"id":"acc1","access_token":"tok-a","refresh_token":"tok-r","email":"codex@example.com","chatgpt_account_id":"acct_123","chatgpt_plan_type":"plus"}]}"#,
    )
    .unwrap();
    let pkg = export_vm_package(
        &root,
        &vm2_slot::env::SlotEnv::empty(),
        &vm,
        &EmptyProxies,
        1_770_000_000_000,
    )
    .expect("export_vm_package must succeed for host Codex slot");
    assert_eq!(
        pkg.get("vm")
            .and_then(|v| v.get("platform"))
            .and_then(JsValue::as_str),
        Some("openai")
    );
    assert_eq!(
        pkg.get("vm")
            .and_then(|v| v.get("family"))
            .and_then(JsValue::as_str),
        Some("codex")
    );
    assert_eq!(
        pkg.get("vm")
            .and_then(|v| v.get("runtime_type"))
            .and_then(JsValue::as_str),
        Some("host")
    );
    assert_eq!(
        pkg.get("vm").and_then(|v| v.get("kernel")),
        Some(&JsValue::Null)
    );
    assert_eq!(
        pkg.get("vm")
            .and_then(|v| v.get("policy"))
            .and_then(|p| p.get("maxSessions")),
        Some(&JsValue::Number(8.0))
    );
    assert_eq!(
        pkg.get("environment")
            .and_then(|e| e.get("runtime_type"))
            .and_then(JsValue::as_str),
        Some("host")
    );
    assert!(
        pkg.get("environment")
            .and_then(|e| e.get("computer_profile"))
            .is_some()
    );
    assert_eq!(
        pkg.get("credential")
            .and_then(|c| c.get("platform"))
            .and_then(JsValue::as_str),
        Some("openai")
    );
    assert_eq!(
        pkg.get("account")
            .and_then(|a| a.get("email"))
            .and_then(JsValue::as_str),
        Some("codex@example.com")
    );

    // Delete host Codex slot: succeeds, moves record to trash, cleans up data/computers/<id>.
    let del = lc
        .execute(
            &id,
            SlotCmd::Delete {
                force: false,
                actor: "admin".into(),
            },
        )
        .await
        .expect("host Codex slot delete must succeed");
    assert_eq!(del.status, 200);
    assert!(
        !comp_dir.exists(),
        "data/computers/<id> should be cleaned up"
    );
    assert!(lc.read_record(&id).is_none());
    assert_eq!(
        scheduler.inactive_providers.lock().unwrap().as_slice(),
        &[(id, "openai".to_string())]
    );
}

#[tokio::test]
async fn codex_create_validation_and_legacy_docker_spec_recreate() {
    let tmp = TempDirGuard::new("docker-codex");
    let root = tmp.root();
    let runtime = Arc::new(StubRuntime::default());
    let scheduler = Arc::new(StubScheduler::default());
    let lc = make_lifecycle(&root, runtime.clone(), scheduler);
    let env = StubCreateEnv::new();

    // 1. Reject dataplane=crag on Codex
    let mut bad_dp = JsObject::new();
    bad_dp.set("platform", "openai");
    bad_dp.set("dataplane", "crag");
    let err = lc
        .create(
            CreateSpec::default(),
            &BodyFactory {
                body: bad_dp,
                routing: JsValue::Object(JsObject::new()),
                caller: Caller {
                    role: "admin".into(),
                    ..Caller::default()
                },
                env: &env,
                now_ms: 1_770_000_000_000,
                defaults: CreateDefaults::default(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_create_dataplane");

    // 2. Reject invalid runtime_type on Codex with host/docker/kvm message
    let mut bad_rt = JsObject::new();
    bad_rt.set("platform", "openai");
    bad_rt.set("runtime_type", "bogus");
    let err = lc
        .create(
            CreateSpec::default(),
            &BodyFactory {
                body: bad_rt,
                routing: JsValue::Object(JsObject::new()),
                caller: Caller {
                    role: "admin".into(),
                    ..Caller::default()
                },
                env: &env,
                now_ms: 1_770_000_000_000,
                defaults: CreateDefaults::default(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_runtime_type");
    assert!(err.message.contains("host"));

    // 3. Create legacy docker Codex slot and verify spec::build_spec + recreate::evaluate
    let mut docker_body = JsObject::new();
    docker_body.set("platform", "openai");
    docker_body.set("runtime_type", "docker");
    docker_body.set("start", false);
    let done = lc
        .create(
            CreateSpec::default(),
            &BodyFactory {
                body: docker_body,
                routing: JsValue::Object(JsObject::new()),
                caller: Caller {
                    role: "admin".into(),
                    ..Caller::default()
                },
                env: &env,
                now_ms: 1_770_000_000_000,
                defaults: CreateDefaults::default(),
            },
        )
        .await
        .expect("legacy docker Codex slot create must succeed");
    let mut vm = done.vm.unwrap();
    vm.set(
        "proxy",
        JsObject::new().with("id", "px-local").with("kind", "local"),
    );
    let vm_val = JsValue::Object(vm.clone());
    assert_eq!(
        vm.get("runtime")
            .and_then(|r| r.get("type"))
            .and_then(JsValue::as_str),
        Some("docker")
    );
    assert_eq!(env.computer_pack_calls.load(Ordering::SeqCst), 1);

    let slot_env = SlotEnv::empty();
    let host_facts = HostFacts {
        project_root: root.clone(),
        cwd: root.clone(),
        host_map: Vec::new(),
        running_as_root: true,
        gid: 0,
        seccomp_dir: root.clone(),
        linux: true,
        apparmor_enabled: false,
        userns_restricted: false,
        vhost_vsock_usable: false,
        vsock_device: false,
        lxcfs_files: false,
        sys_dmi_id: false,
        worker_bin: false,
        kernel_bin: false,
        oauth_helper: false,
    };
    let slot_facts = SlotFacts {
        computer_mac: "02:aa:bb:cc:dd:ee".into(),
        computer_hostname: "ws-docker-codex".into(),
        ..SlotFacts::default()
    };
    let routing = JsValue::Object(JsObject::new());
    let image = start_image(&vm_val, &slot_env);
    let spec = build_spec(&SpecInput {
        vm: &vm_val,
        routing: &routing,
        env: &slot_env,
        host: &host_facts,
        slot: &slot_facts,
        zone: "",
        image,
    })
    .expect("build_spec must succeed for docker Codex slot");
    assert_eq!(spec.cmd, vec!["sleep".to_string(), "infinity".to_string()]);
    assert!(
        spec.args.iter().any(|a| matches!(
            a,
            RunArg::Label { key, value } if key == "kin.vm.role" && value == "codex"
        )),
        "docker Codex spec must label kin.vm.role=codex"
    );

    // Existing container without kin.vm.role=codex triggers CodexContainerStale.
    let mut stale = InspectedContainer {
        info: InspectInfo {
            name: "vm2-slot".into(),
            running: true,
            restarting: false,
            pid: 123.0,
            ip: None,
            network_mode: None,
            started_at: None,
            image: None,
            image_id: None,
            hostname: None,
            runtime: Some("docker".into()),
            role: None,
            restart_policy: None,
            security_opts: JsValue::Null,
            init: true,
        },
        env: Some(Vec::new()),
        mounts: None,
    };
    let desired = Desired::for_vm(&vm_val, &slot_env);
    let ctx = RecreateCtx {
        op: RecreateOp::Start { explicit: false },
        vm: &vm_val,
        routing: &routing,
        env: &slot_env,
        host: &host_facts,
        kernel_socket_exists: false,
        license_scope_host: false,
        target_image_id: None,
        accel: None,
        cid_claim: CidClaim::default(),
        active_crag_caps: None,
    };
    let report = evaluate(Some(&stale), &desired, &ctx).expect("evaluate must succeed");
    assert!(
        report
            .reasons
            .contains(&RecreateReason::CodexContainerStale)
    );

    stale.info.role = Some("codex".to_string());
    let report2 = evaluate(Some(&stale), &desired, &ctx).expect("evaluate must succeed");
    assert!(
        !report2
            .reasons
            .contains(&RecreateReason::CodexContainerStale)
    );
}
