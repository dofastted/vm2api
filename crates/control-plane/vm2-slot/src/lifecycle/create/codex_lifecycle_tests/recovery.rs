use super::*;

#[tokio::test]
async fn p1_5_create_activate_lock_failure_still_boots_and_records_accurate_status() {
    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-p15-create-activate-{}",
        super::super::power::uuid_v4()
    ));
    let vms = tmp.join("vms");
    std::fs::create_dir_all(&vms).unwrap();
    std::fs::create_dir_all(vms.join(".active.json.lock")).unwrap();

    let (lc, rt, _sched) = make_lifecycle(&tmp);
    let env = TestCreateEnv::new();

    let mut body1 = JsObject::new();
    body1.set("name", "p15-boot-ok");
    body1.set("activate", true);
    body1.set("start", true);
    let f1 = BodyFactory {
        body: body1,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let done1 = lc
        .create(
            CreateSpec {
                requested_id: Some("vm-p15-ok".into()),
                ..CreateSpec::default()
            },
            &f1,
        )
        .await
        .expect("create must succeed even when active pointer lock fails");
    let ops1 = rt.ops.lock().unwrap().clone();
    assert_eq!(
        ops1.iter().filter(|op| *op == "start:vm-p15-ok").count(),
        1,
        "P1-5: start_ready must still execute once despite activate failure; ops={ops1:?}"
    );
    assert_eq!(
        done1
            .vm
            .as_ref()
            .and_then(|v| v.get("status"))
            .and_then(JsValue::as_str),
        Some("running"),
        "P1-5: returned vm record must reflect actual running status"
    );
    let disk1: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(vms.join("vm-p15-ok.json")).unwrap())
            .unwrap();
    assert_eq!(
        disk1["status"],
        serde_json::json!("running"),
        "P1-5: persisted vm record must reflect actual running status"
    );
    assert!(
        done1.extra.get("start_error").is_none(),
        "P1-5: start_error must be absent when boot succeeded"
    );
    let ptr_err1 = done1
        .extra
        .get("active_pointer_error")
        .and_then(JsValue::as_str)
        .expect("P1-5: active_pointer_error must be reported");
    assert!(
        ptr_err1.starts_with("active_pointer_lock_open_failed"),
        "unexpected active_pointer_error: {ptr_err1}"
    );

    rt.fail_start
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut body2 = JsObject::new();
    body2.set("name", "p15-boot-fail");
    body2.set("activate", true);
    body2.set("start", true);
    let f2 = BodyFactory {
        body: body2,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let done2 = lc
        .create(
            CreateSpec {
                requested_id: Some("vm-p15-fail".into()),
                ..CreateSpec::default()
            },
            &f2,
        )
        .await
        .expect("create returns 200 with start_error when boot fails");
    let ops2 = rt.ops.lock().unwrap().clone();
    assert_eq!(
        ops2.iter().filter(|op| *op == "start:vm-p15-fail").count(),
        1,
        "P1-5: start_ready must execute for failing boot too; ops={ops2:?}"
    );
    let disk2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(vms.join("vm-p15-fail.json")).unwrap())
            .unwrap();
    assert_eq!(disk2["status"], serde_json::json!("error"));
    assert_eq!(
        done2.extra.get("start_error").and_then(JsValue::as_str),
        Some("boom")
    );
    let ptr_err2 = done2
        .extra
        .get("active_pointer_error")
        .and_then(JsValue::as_str)
        .expect("P1-5: active_pointer_error must also be reported");
    assert!(ptr_err2.starts_with("active_pointer_lock_open_failed"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn restart_clears_stopped_schedule_off_preserves_manual_off_and_enforces_credentials() {
    use crate::schedule_state::{apply_schedule_off, apply_unschedulable};

    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-restart-sched-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();
    let (lc, _rt, _sched) = make_lifecycle(&tmp);
    let now = 1_700_000_000_000_i64;

    let seed_slot = |id: &str, status: &str, has_cred: bool| {
        let mut rec = JsObject::new();
        rec.set("id", id);
        rec.set("platform", "openai");
        rec.set("runtime_type", "host");
        rec.set("status", status);
        rec.set("schedulable", true);
        rec.set("schedule_manual", false);
        rec.set("schedule_disabled_reason", JsValue::Null);
        let mut codex = JsObject::new();
        codex.set("has_access", has_cred);
        rec.set("codex", codex);
        let mut runtime = JsObject::new();
        runtime.set("stopped", status == "stopped");
        rec.set("runtime", runtime);
        rec
    };

    let id_a = "vm-restart-a";
    lc.deps
        .store
        .write(id_a, &seed_slot(id_a, "running", true))
        .unwrap();
    let res_a = lc
        .execute(
            id_a,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case A");
    let vm_a = res_a.vm.expect("vm_a");
    assert_eq!(
        vm_a.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_a.get("schedulable"), Some(&JsValue::Bool(true)));
    assert_ne!(vm_a.get("schedule_off"), Some(&JsValue::Bool(true)));
    assert!(vm_a.get("schedule_off_reason").is_none());
    assert_eq!(vm_a.get("schedule_manual"), Some(&JsValue::Bool(false)));
    assert_eq!(vm_a.get("schedule_disabled_reason"), Some(&JsValue::Null));

    let id_b1 = "vm-restart-b-manual";
    let mut rec_b1 = seed_slot(id_b1, "running", true);
    apply_schedule_off(&mut rec_b1, true, Some("manual"), now, true);
    lc.deps.store.write(id_b1, &rec_b1).unwrap();
    let res_b1 = lc
        .execute(
            id_b1,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case B1");
    let vm_b1 = res_b1.vm.expect("vm_b1");
    assert_eq!(
        vm_b1.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_b1.get("schedulable"), Some(&JsValue::Bool(false)));
    assert_eq!(vm_b1.get("schedule_off"), Some(&JsValue::Bool(true)));
    assert_eq!(
        vm_b1.get("schedule_off_reason").and_then(JsValue::as_str),
        Some("manual")
    );
    assert_eq!(
        vm_b1
            .get("schedule_disabled_reason")
            .and_then(JsValue::as_str),
        Some("manual")
    );

    let id_b2 = "vm-restart-b-disabled";
    let mut rec_b2 = seed_slot(id_b2, "running", true);
    apply_schedule_off(&mut rec_b2, true, None, now, true);
    lc.deps.store.write(id_b2, &rec_b2).unwrap();
    let res_b2 = lc
        .execute(
            id_b2,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case B2");
    let vm_b2 = res_b2.vm.expect("vm_b2");
    assert_eq!(
        vm_b2.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_b2.get("schedulable"), Some(&JsValue::Bool(false)));
    assert_eq!(vm_b2.get("schedule_off"), Some(&JsValue::Bool(true)));
    assert!(vm_b2.get("schedule_off_reason").is_none());
    assert_eq!(
        vm_b2
            .get("schedule_disabled_reason")
            .and_then(JsValue::as_str),
        Some("disabled")
    );

    let id_c1_start = "vm-restart-c1-start";
    let mut rec_c1_start = seed_slot(id_c1_start, "stopped", true);
    apply_schedule_off(&mut rec_c1_start, true, Some("stopped"), now, true);
    lc.deps.store.write(id_c1_start, &rec_c1_start).unwrap();
    let vm_c1_start = lc
        .execute(
            id_c1_start,
            SlotCmd::Start {
                by: StartBy::Start,
                bind_subscription: false,
                actor: "admin".into(),
            },
        )
        .await
        .expect("start Case C1")
        .vm
        .expect("vm_c1_start");
    assert_eq!(
        vm_c1_start.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_c1_start.get("schedulable"), Some(&JsValue::Bool(true)));
    assert!(vm_c1_start.get("schedule_off").is_none());
    assert_eq!(
        vm_c1_start.get("schedule_disabled_reason"),
        Some(&JsValue::Null)
    );

    let id_c1_restart = "vm-restart-c1-restart";
    let mut rec_c1_restart = seed_slot(id_c1_restart, "stopped", true);
    apply_schedule_off(&mut rec_c1_restart, true, Some("stopped"), now, true);
    lc.deps.store.write(id_c1_restart, &rec_c1_restart).unwrap();
    let vm_c1_restart = lc
        .execute(
            id_c1_restart,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case C1")
        .vm
        .expect("vm_c1_restart");
    assert_eq!(
        vm_c1_restart.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_c1_restart.get("schedulable"), Some(&JsValue::Bool(true)));
    assert!(vm_c1_restart.get("schedule_off").is_none());
    assert_eq!(
        vm_c1_restart.get("schedule_disabled_reason"),
        Some(&JsValue::Null)
    );

    let id_c2 = "vm-restart-c2-nocred";
    let mut rec_c2 = seed_slot(id_c2, "stopped", false);
    apply_schedule_off(&mut rec_c2, true, Some("stopped"), now, true);
    lc.deps.store.write(id_c2, &rec_c2).unwrap();
    let vm_c2 = lc
        .execute(
            id_c2,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case C2")
        .vm
        .expect("vm_c2");
    assert_eq!(
        vm_c2.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_c2.get("schedulable"), Some(&JsValue::Bool(false)));
    assert!(vm_c2.get("schedule_off").is_none());
    assert_eq!(
        vm_c2
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .and_then(JsValue::as_str),
        Some("no_credential")
    );
    assert_eq!(
        vm_c2
            .get("schedule_disabled_reason")
            .and_then(JsValue::as_str),
        Some("no_credential")
    );

    let id_c3 = "vm-restart-c3-start-failed";
    let mut rec_c3 = seed_slot(id_c3, "stopped", true);
    apply_unschedulable(&mut rec_c3, "runtime_start_failed", None, now).unwrap();
    lc.deps.store.write(id_c3, &rec_c3).unwrap();
    let vm_c3 = lc
        .execute(
            id_c3,
            SlotCmd::Restart {
                bind_subscription: false,
            },
        )
        .await
        .expect("restart Case C3")
        .vm
        .expect("vm_c3");
    assert_eq!(
        vm_c3.get("status").and_then(JsValue::as_str),
        Some("running")
    );
    assert_eq!(vm_c3.get("schedulable"), Some(&JsValue::Bool(true)));
    assert!(vm_c3.get("unschedulable").is_none());
    assert_eq!(vm_c3.get("schedule_disabled_reason"), Some(&JsValue::Null));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn create_skips_historic_deleted_slot_id_gap() {
    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-historic-gap-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();
    let (lc, _, _) = make_lifecycle(&tmp);
    let env = TestCreateEnv::new();
    lc.deps
        .store
        .write(
            "vm-02",
            &JsObject::new()
                .with("id", "vm-02")
                .with("status", "stopped"),
        )
        .unwrap();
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
    let done = lc
        .create(
            CreateSpec {
                historic_ids: vec!["vm-01".into()],
                ..CreateSpec::default()
            },
            &f,
        )
        .await
        .expect("create slot skipping historic gap");
    let vm = done.vm.expect("vm record");
    assert_eq!(vm.get("id").and_then(JsValue::as_str), Some("vm-03"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn create_require_proxy_rolls_back_when_exit_missing_or_full_or_failed() {
    #[derive(Clone, Copy)]
    enum ExitMode {
        NoneAvailable,
        BindLimit,
        FailStatus,
        RunDirBlocked,
        Deleted,
        Disabled,
    }
    struct ModeExit {
        store: Arc<VmStore>,
        mode: std::sync::Mutex<ExitMode>,
        released: std::sync::Mutex<Vec<String>>,
    }
    impl ExitPort for ModeExit {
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
        fn create_bind(
            &self,
            vm_id: &str,
            proxy_id: &str,
        ) -> Result<Option<ExitAudit>, ControlError> {
            match *self.mode.lock().unwrap() {
                ExitMode::NoneAvailable => Ok(None),
                ExitMode::BindLimit => Err(ControlError::Pool("proxy_bind_limit".into())),
                mode => {
                    if matches!(mode, ExitMode::RunDirBlocked) {
                        let dir = std::path::Path::new(&self.store.vms_dir()).join(vm_id);
                        std::fs::create_dir_all(&dir).unwrap();
                        std::fs::write(dir.join("run"), b"blocked").unwrap();
                    }
                    if let Ok(Some(mut r)) = self.store.read(vm_id) {
                        let mut p = JsObject::new();
                        p.set("id", proxy_id);
                        p.set("url", "socks5://198.51.100.1:1080");
                        p.set(
                            "status",
                            if matches!(mode, ExitMode::FailStatus) {
                                "fail"
                            } else {
                                "ok"
                            },
                        );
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
            }
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, vm_id: &str) {
            self.released.lock().unwrap().push(vm_id.to_owned());
        }
        fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
            let mode = *self.mode.lock().unwrap();
            if matches!(mode, ExitMode::Deleted) {
                return None;
            }
            let mut r = JsObject::new();
            r.set("id", proxy_id);
            r.set("host", "198.51.100.1");
            r.set("enabled", !matches!(mode, ExitMode::Disabled));
            r.set(
                "status",
                match *self.mode.lock().unwrap() {
                    ExitMode::FailStatus => "fail",
                    _ => "ok",
                },
            );
            Some(r)
        }
    }

    let tmp = std::env::temp_dir().join(format!(
        "vm2-slot-require-proxy-{}",
        super::super::power::uuid_v4()
    ));
    std::fs::create_dir_all(tmp.join("vms")).unwrap();
    let clock = Arc::new(SystemClock);
    let root_str = tmp.to_string_lossy().to_string();
    let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
    let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
    let exit = Arc::new(ModeExit {
        store: store.clone(),
        mode: std::sync::Mutex::new(ExitMode::NoneAvailable),
        released: std::sync::Mutex::new(Vec::new()),
    });
    let lc = SlotLifecycle::new(Deps {
        project_root: root_str,
        store: store.clone(),
        trash,
        runtime: Arc::new(StubRuntime::new()),
        exit: exit.clone(),
        mirror: Arc::new(NoopMirror),
        events: Arc::new(NoopEvents),
        scheduler: Arc::new(RecordingScheduler {
            sticky_deleted: Mutex::new(Vec::new()),
            inactive: Mutex::new(Vec::new()),
        }),
        watchdog: Arc::new(NoopWatchdog),
        credentials: Arc::new(StubCreds),
        panel: Arc::new(NoopPanel),
        identity: Arc::new(StubIdentity),
        cluster: None,
        clock,
        env: SlotEnv::default(),
        recover_settle_ms: 0,
    });
    let env = TestCreateEnv::new();

    let mut body_none = JsObject::new();
    body_none.set("platform", "openai");
    body_none.set("family", "codex");
    body_none.set("runtime_type", "host");
    body_none.set("start", false);
    body_none.set("auto_allocate_proxy", true);
    body_none.set("require_proxy", true);
    let f_none = BodyFactory {
        body: body_none,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err_none = lc
        .create(CreateSpec::default(), &f_none)
        .await
        .expect_err("require_proxy must fail when no proxy is available");
    assert_eq!(err_none.status, 409);
    assert_eq!(err_none.code, "proxy_required");
    assert!(
        !lc.deps.store.exists("vm-01"),
        "orphan slot must be rolled back"
    );

    *exit.mode.lock().unwrap() = ExitMode::BindLimit;
    let mut body_full = JsObject::new();
    body_full.set("platform", "openai");
    body_full.set("family", "codex");
    body_full.set("runtime_type", "host");
    body_full.set("start", false);
    body_full.set("auto_allocate_proxy", false);
    body_full.set("proxy_id", "px-ok");
    body_full.set("require_proxy", true);
    let f_full = BodyFactory {
        body: body_full,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err_full = lc
        .create(CreateSpec::default(), &f_full)
        .await
        .expect_err("require_proxy must fail on bind_limit race");
    assert_eq!(err_full.status, 409);
    assert_eq!(err_full.code, "proxy_bind_limit");
    assert!(
        !lc.deps.store.exists("vm-01"),
        "orphan slot must be rolled back on bind_limit"
    );

    *exit.mode.lock().unwrap() = ExitMode::FailStatus;
    let mut body_fail = JsObject::new();
    body_fail.set("platform", "openai");
    body_fail.set("family", "codex");
    body_fail.set("runtime_type", "host");
    body_fail.set("start", false);
    body_fail.set("auto_allocate_proxy", false);
    body_fail.set("proxy_id", "px-ok");
    body_fail.set("require_proxy", true);
    let f_fail = BodyFactory {
        body: body_fail,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let err_fail = lc
        .create(CreateSpec::default(), &f_fail)
        .await
        .expect_err("require_proxy must refuse status=fail proxy for codex");
    assert_eq!(err_fail.status, 409);
    assert_eq!(err_fail.code, "proxy_unavailable");
    assert!(
        !lc.deps.store.exists("vm-01"),
        "orphan slot must be rolled back on fail proxy"
    );
    assert!(exit.released.lock().unwrap().iter().any(|id| id == "vm-01"));

    let mut outcomes = Vec::new();
    for mode in [
        ExitMode::RunDirBlocked,
        ExitMode::Disabled,
        ExitMode::Deleted,
    ] {
        exit.released.lock().unwrap().clear();
        *exit.mode.lock().unwrap() = mode;
        let result = lc.create(CreateSpec::default(), &f_full).await;
        outcomes.push((
            result.err().map(|err| err.code),
            exit.released.lock().unwrap().clone(),
            lc.live_records().len(),
        ));
    }

    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(
        outcomes,
        [
            "codex_dir_init_failed",
            "proxy_unavailable",
            "proxy_not_found"
        ]
        .map(|code| (Some(code.into()), vec!["vm-01".into()], 0))
    );
}
