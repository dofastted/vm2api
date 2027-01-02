use super::*;

#[tokio::test]
async fn claude_create_records_the_computer_system() {
    let env = TestCreateEnv::new();
    let build = |body: JsObject, routing: JsValue| {
        let env = &env;
        async move {
            let f = BodyFactory {
                body,
                routing,
                caller: Caller {
                    role: "admin".into(),
                    ..Default::default()
                },
                env,
                now_ms: 1_700_000_000_000,
                defaults: CreateDefaults::default(),
            };
            f.build("vm-a-07", 7, &[]).await
        }
    };
    let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
    let no_routing = JsValue::Object(JsObject::new());

    let zone = JsObject::new().with("zone", "eu");
    let built = build(zone.clone(), no_routing.clone()).await.unwrap();
    assert_eq!(s(&built.record, "region").as_deref(), Some("eu"));
    let built = build(zone.with("region", "us"), no_routing.clone())
        .await
        .unwrap();
    assert_eq!(s(&built.record, "region").as_deref(), Some("us"));

    let built = build(JsObject::new(), no_routing.clone()).await.unwrap();
    assert_eq!(s(&built.record, "computer_os").as_deref(), Some("linux"));
    assert_eq!(
        s(&built.record, "target_computer_os").as_deref(),
        Some("linux")
    );
    assert_eq!(
        s(&built.record, "machine_profile_mode").as_deref(),
        Some("3os")
    );
    let probe = env.probes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(s(&probe, "target_computer_os").as_deref(), Some("linux"));

    let routing = JsValue::Object(
        JsObject::new().with("vm", JsObject::new().with("default_computer_os", "win32")),
    );
    let built = build(JsObject::new(), routing.clone()).await.unwrap();
    assert_eq!(s(&built.record, "computer_os").as_deref(), Some("windows"));
    assert_eq!(
        s(&built.record, "target_computer_os").as_deref(),
        Some("windows")
    );
    let body = JsObject::new().with("computer_os", "Linux");
    let built = build(body, routing).await.unwrap();
    assert_eq!(s(&built.record, "computer_os").as_deref(), Some("linux"));
    assert_eq!(
        s(&built.record, "target_computer_os").as_deref(),
        Some("linux")
    );

    for bad in [JsValue::from("solaris"), JsValue::Number(1.0)] {
        let body = JsObject::new().with("computer_os", bad);
        let err = build(body, no_routing.clone()).await.unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (400, "invalid_computer_os")
        );
    }

    let body = JsObject::new()
        .with("platform", "openai")
        .with("runtime_type", "docker")
        .with("computer_os", "macos");
    let built = build(body, no_routing).await.unwrap();
    assert!(built.record.get("computer_os").is_none());
    assert!(built.record.get("target_computer_os").is_none());
    let probe = env.probes.lock().unwrap().last().cloned().unwrap();
    assert!(probe.get("target_computer_os").is_none());
}

#[tokio::test]
async fn lifecycle_policy_runs_inside_slot_queue() {
    use crate::lifecycle::{LifecyclePolicy, SlotCmd};
    struct Deny;
    impl LifecyclePolicy for Deny {
        fn check(&self, _: &JsObject, _: &SlotCmd) -> Result<(), StepError> {
            Err(StepError::new(409, "locked", "locked"))
        }
    }
    let root =
        std::env::temp_dir().join(format!("vm2-slot-hook-{}", super::super::power::uuid_v4()));
    std::fs::create_dir_all(root.join("vms")).unwrap();
    let (lc, _, _) = make_lifecycle(&root);
    lc.write(
        "vm-a-01",
        &JsObject::new()
            .with("id", "vm-a-01")
            .with("status", "stopped"),
    )
    .await
    .unwrap();
    assert!(lc.policy.get().is_none());
    assert!(lc.policy.set(Arc::new(Deny)).is_ok());
    let err = lc.execute("vm-a-01", SlotCmd::Reload).await.unwrap_err();
    assert_eq!(err.code, "locked");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn codex_host_slot_full_lifecycle_and_validation() {
    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-codex-lc-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();
    let (lc, rt, sched) = make_lifecycle(&tmp);
    let env = TestCreateEnv::new();

    let mut bad_dp = JsObject::new();
    bad_dp.set("platform", "openai");
    bad_dp.set("dataplane", "crag");
    let f = BodyFactory {
        body: bad_dp,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err = lc.create(CreateSpec::default(), &f).await.unwrap_err();
    assert_eq!(err.code, "invalid_create_dataplane");

    let mut bad_sched = JsObject::new();
    bad_sched.set("platform", "openai");
    bad_sched.set("max_concurrency", 0.0);
    let f = BodyFactory {
        body: bad_sched,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err = lc.create(CreateSpec::default(), &f).await.unwrap_err();
    assert_eq!(err.code, "invalid_create_schedule");

    let mut body = JsObject::new();
    body.set("platform", "openai");
    body.set("max_concurrency", 4.0);
    body.set("max_sessions", 8.0);
    body.set("proxy_id", "px-ok");
    let f = BodyFactory {
        body,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let done = lc
        .create(
            CreateSpec {
                requested_id: Some("vm-70".into()),
                ..Default::default()
            },
            &f,
        )
        .await
        .expect("create codex slot");
    let vm = done.vm.expect("vm record");
    let id = vm.get("id").unwrap().to_js_string();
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
    assert_eq!(
        vm.get("slot_code").and_then(JsValue::as_str),
        Some("vm-c-01")
    );
    assert_eq!(id, "vm-70");
    assert_eq!(vm.get("name").and_then(JsValue::as_str), Some("vm-c-70"));
    assert_eq!(vm.get("status").and_then(JsValue::as_str), Some("running"));
    assert!(vm.get("claude").is_none());
    assert!(vm.get("machine").is_none());
    assert_eq!(
        vm.get("policy").and_then(|p| p.get("maxConcurrency")),
        Some(&JsValue::Number(4.0))
    );
    assert_eq!(
        vm.get("policy").and_then(|p| p.get("maxSessions")),
        Some(&JsValue::Number(8.0))
    );
    let inst_id = vm
        .get("codex")
        .and_then(|c| c.get("installation_id"))
        .and_then(JsValue::as_str)
        .expect("installation_id");
    assert_eq!(vm.get("device_id").and_then(JsValue::as_str), Some(inst_id));
    let inst_file = tmp
        .join("vms")
        .join(&id)
        .join("run")
        .join("codex-installation-id");
    assert_eq!(std::fs::read_to_string(&inst_file).unwrap().trim(), inst_id);
    assert!(
        CODEX_IDENTITY_NET
            .lock()
            .unwrap()
            .contains(&(Some("Asia/Tokyo".into()), Some("203.0.113.7".into()))),
        "codex identity got {:?}",
        CODEX_IDENTITY_NET.lock().unwrap()
    );
    let ops = rt.ops.lock().unwrap().clone();
    assert!(ops.contains(&format!("start:{id}")));
    assert!(!ops.iter().any(|o| o.starts_with("seed:")));

    let stopped = lc
        .execute(
            &id,
            SlotCmd::Stop {
                actor: "admin".into(),
            },
        )
        .await
        .expect("stop codex");
    assert_eq!(
        stopped.vm.unwrap().get("status").and_then(JsValue::as_str),
        Some("stopped")
    );
    let started = lc
        .execute(
            &id,
            SlotCmd::Start {
                by: StartBy::Start,
                bind_subscription: false,
                actor: "admin".into(),
            },
        )
        .await
        .expect("start codex");
    assert_eq!(
        started.vm.unwrap().get("status").and_then(JsValue::as_str),
        Some("running")
    );
    lc.execute(&id, SlotCmd::Reload)
        .await
        .expect("reload codex");

    let cred_path = tmp.join("vms").join(&id).join("codex-credentials.json");
    std::fs::write(&cred_path, r#"{"accounts":[{"access_token":"at-keep"}]}"#).unwrap();
    let siwc_path = tmp.join("vms").join(&id).join(crate::siwc::CREDENTIAL_FILE);
    std::fs::write(&siwc_path, r#"{"refresh_token":"rt-keep"}"#).unwrap();
    lc.deps
        .store
        .patch(&id, |r| {
            let mut codex = r
                .get("codex")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            codex.set("siwc", JsObject::new().with("subject", "user-keep"));
            r.set("codex", codex);
            Patch::Mutated
        })
        .unwrap();
    let siwc_subject = || {
        let vm = lc.deps.store.read(&id).unwrap().unwrap();
        let subject = vm.get("codex")?.get("siwc")?.get("subject")?.as_str()?;
        Some(subject.to_owned())
    };
    let _ = lc
        .execute(
            &id,
            SlotCmd::Reset {
                mode: ResetMode::Keep,
                actor: "admin".into(),
            },
        )
        .await
        .expect("reset keep codex");
    assert!(
        cred_path.exists(),
        "keep reset must preserve codex-credentials.json"
    );
    assert_eq!(
        std::fs::read_to_string(&siwc_path).unwrap(),
        r#"{"refresh_token":"rt-keep"}"#
    );
    assert_eq!(siwc_subject().as_deref(), Some("user-keep"));
    let kept = lc.deps.store.read(&id).unwrap().unwrap();
    assert_eq!(
        kept.get("unschedulable")
            .and_then(|u| u.get("reason"))
            .and_then(JsValue::as_str),
        Some("no_credential")
    );

    let _ = lc
        .execute(
            &id,
            SlotCmd::Reset {
                mode: ResetMode::Traits,
                actor: "admin".into(),
            },
        )
        .await
        .expect("reset traits codex");
    assert!(
        !cred_path.exists(),
        "traits reset must wipe codex-credentials.json"
    );
    assert!(!siwc_path.exists());
    assert_eq!(siwc_subject(), None);
    assert!(
        sched
            .sticky_deleted
            .lock()
            .unwrap()
            .contains(&("codex_vm".into(), id.clone()))
    );

    let deleted = lc
        .execute(
            &id,
            SlotCmd::Delete {
                force: false,
                actor: "admin".into(),
            },
        )
        .await
        .expect("delete codex");
    assert_eq!(deleted.status, 200);
    assert!(!lc.deps.store.exists(&id));
    assert!(
        sched
            .inactive
            .lock()
            .unwrap()
            .contains(&(id.clone(), "openai".into()))
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn codex_docker_spec_and_recreate_stale_detection() {
    let mut vm = JsObject::new();
    vm.set("id", "vm-09");
    vm.set("platform", "openai");
    vm.set("family", "codex");
    vm.set("codex_kernel", true);
    vm.set("kernel", "ubuntu-24.04");
    vm.set("runtime", JsObject::new().with("type", "docker"));
    let vm_val = JsValue::Object(vm);
    let env = SlotEnv::empty();
    let routing = JsValue::Object(JsObject::new());

    assert_eq!(
        crate::spec::slot_container_command(&vm_val, &routing, false, &env),
        vec!["sleep".to_string(), "infinity".to_string()]
    );

    let stale_info = crate::naming::InspectInfo {
        name: "kin-vm-09".into(),
        running: true,
        restarting: false,
        pid: 100.0,
        ip: None,
        network_mode: Some("kin-eg-px-1".into()),
        started_at: None,
        image: None,
        image_id: None,
        hostname: None,
        runtime: Some("docker".into()),
        role: None,
        restart_policy: Some("no".into()),
        security_opts: JsValue::Array(Vec::new()),
        init: false,
    };
    assert!(crate::recreate::codex_container_stale(&stale_info, &vm_val));
    assert!(!crate::recreate::slot_kernel_alive(
        &stale_info,
        &vm_val,
        false
    ));

    let mut fresh_info = stale_info.clone();
    fresh_info.role = Some(crate::recreate::CODEX_SLOT_ROLE.into());
    assert!(!crate::recreate::codex_container_stale(
        &fresh_info,
        &vm_val
    ));
    assert!(crate::recreate::slot_kernel_alive(
        &fresh_info,
        &vm_val,
        false
    ));
}

struct StubClusterPort {
    calls: Mutex<Vec<(String, bool, bool, String)>>,
}

impl crate::lifecycle::ClusterPort for StubClusterPort {
    fn ensure_link_ready<'a>(&'a self, _node_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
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
        Box::pin(async { Ok("missing".into()) })
    }
    fn drop_slot_relays(&self, _vm_id: &str) {}
    fn preflight_create<'a>(
        &'a self,
        node_id: &'a str,
        codex_create: bool,
        crag_selected: bool,
        runtime: &'a str,
        _kernel: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, StepError>> {
        self.calls.lock().unwrap().push((
            node_id.to_owned(),
            codex_create,
            crag_selected,
            runtime.to_owned(),
        ));
        Box::pin(async move {
            if codex_create && runtime == "host" {
                return Err(StepError::new(
                    400,
                    "remote_unsupported",
                    "集群节点上的虚拟机暂不支持此操作",
                ));
            }
            Ok(false)
        })
    }
}

#[tokio::test]
async fn codex_remote_node_create_enforces_host_rejection_and_docker_preflight() {
    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-codex-remote-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();

    let clock = Arc::new(SystemClock);
    let root_str = tmp.to_string_lossy().to_string();
    let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
    let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
    let cluster = Arc::new(StubClusterPort {
        calls: Mutex::new(Vec::new()),
    });
    let make_lc = |env: SlotEnv, cluster_port: Option<Arc<dyn crate::lifecycle::ClusterPort>>| {
        let sched = Arc::new(RecordingScheduler {
            sticky_deleted: Mutex::new(Vec::new()),
            inactive: Mutex::new(Vec::new()),
        });
        SlotLifecycle::new(Deps {
            project_root: root_str.clone(),
            store: store.clone(),
            trash: trash.clone(),
            runtime: Arc::new(StubRuntime::new()),
            exit: Arc::new(StubExit {
                store: store.clone(),
            }),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEvents),
            scheduler: sched,
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(StubIdentity),
            clock: clock.clone(),
            env,
            recover_settle_ms: 0,
            cluster: cluster_port,
        })
    };

    let env = TestCreateEnv::new();

    let lc_host = make_lc(SlotEnv::empty(), Some(cluster.clone()));
    let mut body = JsObject::new();
    body.set("platform", "openai");
    body.set("node_id", "node-1");
    let f = BodyFactory {
        body: body.clone(),
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "user".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err = lc_host.create(CreateSpec::default(), &f).await.unwrap_err();
    assert_eq!(err.status, 403);
    assert_eq!(err.code, "placement_forbidden");

    let f = BodyFactory {
        body: body.clone(),
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err = lc_host.create(CreateSpec::default(), &f).await.unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.code, "remote_unsupported");

    let require_vm_env = SlotEnv::empty().with("KIN_CODEX_REQUIRE_VM", "1");
    let lc_no_cluster = make_lc(require_vm_env.clone(), None);
    let mut docker_body = JsObject::new();
    docker_body.set("platform", "openai");
    docker_body.set("runtime_type", "docker");
    docker_body.set("node_id", "node-1");
    docker_body.set("proxy_id", crate::naming::LOCAL_EGRESS_ID);
    let f = BodyFactory {
        body: docker_body.clone(),
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err = lc_no_cluster
        .create(CreateSpec::default(), &f)
        .await
        .unwrap_err();
    assert_eq!(err.status, 503);
    assert_eq!(err.code, "cluster_unavailable");

    let lc_docker = make_lc(require_vm_env, Some(cluster.clone()));
    let created = lc_docker
        .create(CreateSpec::default(), &f)
        .await
        .expect("remote docker codex create succeeds");
    assert_eq!(created.status, 200);
    let vm = created.vm.expect("vm record");
    assert_eq!(vm.get("node_id").and_then(JsValue::as_str), Some("node-1"));
    assert_eq!(
        vm.get("runtime")
            .and_then(|r| r.get("type"))
            .and_then(JsValue::as_str),
        Some("docker")
    );
    assert_eq!(
        cluster.calls.lock().unwrap().as_slice(),
        &[("node-1".to_owned(), true, false, "docker".to_owned())]
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn codex_host_reset_rebuilds_identity_and_keeps_installation_id() {
    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-codex-reset-id-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();
    struct RebuildingIdentity(std::path::PathBuf);
    impl IdentitySource for RebuildingIdentity {
        fn ensure_codex_identity(
            &self,
            id: &str,
            _vm: &JsObject,
            _explicit_geo: Option<&JsValue>,
            _proxy_geo: Option<&JsValue>,
            _proxy_ip: Option<&str>,
        ) -> Result<Option<JsObject>, StepError> {
            let comp = self.0.join("data").join("computers").join(id);
            std::fs::create_dir_all(&comp).unwrap();
            std::fs::write(comp.join("profile.json"), r#"{"rebuilt":true}"#).unwrap();
            let mut dev = JsObject::new();
            dev.set("installation_id", "inst-rebuilt-999");
            dev.set("machine_id", "dev-rebuilt-999");
            let mut prof = JsObject::new();
            prof.set("device", dev);
            Ok(Some(prof))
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
    let clock = Arc::new(SystemClock);
    let root_str = tmp.to_string_lossy().to_string();
    let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
    let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
    let sched = Arc::new(RecordingScheduler {
        sticky_deleted: Mutex::new(Vec::new()),
        inactive: Mutex::new(Vec::new()),
    });
    let lc = SlotLifecycle::new(Deps {
        project_root: root_str,
        store: store.clone(),
        trash,
        runtime: Arc::new(StubRuntime::new()),
        exit: Arc::new(StubExit { store }),
        mirror: Arc::new(NoopMirror),
        events: Arc::new(NoopEvents),
        scheduler: sched,
        watchdog: Arc::new(NoopWatchdog),
        credentials: Arc::new(StubCreds),
        panel: Arc::new(NoopPanel),
        identity: Arc::new(RebuildingIdentity(tmp.clone())),
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    });
    let env = TestCreateEnv::new();

    let mut body = JsObject::new();
    body.set("platform", "openai");
    body.set("proxy_id", "px-ok");
    let f = BodyFactory {
        body,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let created = lc
        .create(CreateSpec::default(), &f)
        .await
        .expect("create host codex");
    let id = created
        .vm
        .as_ref()
        .and_then(|v| v.get("id"))
        .and_then(JsValue::as_str)
        .expect("created vm id")
        .to_owned();

    let install_file = tmp
        .join("vms")
        .join(&id)
        .join("run")
        .join("codex-installation-id");
    std::fs::create_dir_all(install_file.parent().unwrap()).unwrap();
    std::fs::write(
        &install_file,
        "inst-keep-123
",
    )
    .unwrap();
    let comp_dir = tmp.join("data").join("computers").join(&id);
    std::fs::create_dir_all(&comp_dir).unwrap();
    std::fs::write(comp_dir.join("profile.json"), r#"{"old":true}"#).unwrap();

    lc.execute(
        &id,
        SlotCmd::Reset {
            mode: ResetMode::Keep,
            actor: "admin".into(),
        },
    )
    .await
    .expect("keep reset");
    assert_eq!(
        std::fs::read_to_string(&install_file).unwrap().trim(),
        "inst-keep-123"
    );

    let traits = lc
        .execute(
            &id,
            SlotCmd::Reset {
                mode: ResetMode::Traits,
                actor: "admin".into(),
            },
        )
        .await
        .expect("traits reset");
    let vm = traits.vm.expect("vm after traits reset");
    assert!(
        comp_dir.join("profile.json").exists(),
        "traits reset must rebuild data/computers/<id>/profile.json"
    );
    let new_inst = std::fs::read_to_string(&install_file)
        .expect("run/codex-installation-id must exist after traits reset");
    assert!(!new_inst.trim().is_empty());
    assert_ne!(new_inst.trim(), "inst-keep-123");
    assert_eq!(
        vm.get("codex")
            .and_then(|c| c.get("installation_id"))
            .and_then(JsValue::as_str),
        Some(new_inst.trim())
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
