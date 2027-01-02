use super::*;

#[tokio::test]
async fn a_failed_create_leaves_no_computer_and_a_retry_builds_its_own() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    let root = scratch("create-rollback");
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    let spec = |name: &str, cpu: &str, model: &str| {
        serde_json::json!({ "name": name, "os": "linux", "hardware": {
            "manufacturer": "Dell Inc.", "product_name": model,
            "cpu_model": cpu, "ram_gb": 16 } })
    };
    let (a, _) = store
        .create_spec(
            Some("u"),
            &spec("A", "Intel Core i5-13500", "OptiPlex 7010"),
            now,
        )
        .unwrap();
    let (b, _) = store
        .create_spec(
            Some("u"),
            &spec("B", "Intel Core i7-13700", "Precision 3660"),
            now,
        )
        .unwrap();
    let body = |id: &serde_json::Value| {
        JsObject::new()
            .with("runtime_type", "docker")
            .with("computer_source", "custom_spec")
            .with("computer_spec_id", id.as_str().unwrap())
    };
    let fp = fingerprint_dir(&root, "vm-a-07");
    let slot = jspath::join(&[&root, "vms", "vm-a-07"]);

    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let env = create_env(&root, tool.clone(), false);
    let e = build_slot(&env, body(&a["id"])).await.unwrap_err();
    assert_eq!((e.status, e.code.as_str()), (409, "kernel_package_missing"));
    assert!(
        tool.runs().is_empty(),
        "kin-computer ran before the kernel check"
    );
    assert!(!Path::new(&slot).exists(), "{slot} left behind");

    let env = create_env(&root, tool.clone(), true);
    let live = JsObject::new()
        .with("id", "vm-x")
        .with("fingerprint", JsObject::new().with("hostname", "pc-a1"));
    let f = crate::lifecycle::create::BodyFactory {
        body: body(&a["id"]),
        routing: JsValue::Object(JsObject::new()),
        caller: crate::lifecycle::create::Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &env,
        now_ms: 1_700_000_000_000,
        defaults: crate::lifecycle::create::CreateDefaults::default(),
    };
    let e = crate::lifecycle::create::RecordFactory::build(&f, "vm-a-07", 7, &[live])
        .await
        .unwrap_err();
    assert_eq!(e.status, 400, "{e:?}");
    assert_eq!(tool.runs().len(), 1);
    assert!(
        !Path::new(&slot).exists(),
        "orphan {slot} left by a failed create"
    );

    let builtin = FakeTool::new(&[], false);
    create(&root, JsObject::new().with("id", "vm-a-07"), &builtin);
    assert!(container_computer(&fp).is_some());
    let old = Arc::new(FakeTool::new(&[], false));
    let e = build_slot(&create_env(&root, old.clone(), true), body(&b["id"]))
        .await
        .unwrap_err();
    assert_eq!(e.code, "kin_computer_custom_corpus_unsupported");
    assert!(old.runs().is_empty());
    let new = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let built = build_slot(&create_env(&root, new.clone(), true), body(&b["id"]))
        .await
        .unwrap();
    let runs = new.runs();
    assert_eq!(runs.len(), 1, "the orphan was reused instead of rebuilt");
    let spec_file = arg(&runs[0], "--spec-file").unwrap();
    let pinned: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(spec_file).unwrap()).unwrap();
    assert_eq!(
        pinned["system"]["Product Name"], "Precision 3660",
        "built from spec B"
    );
    assert_eq!(
        built
            .record
            .get("computer_spec_id")
            .and_then(JsValue::as_str),
        b["id"].as_str()
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_failed_machine_id_write_rolls_the_create_back() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    use crate::lifecycle::create::{
        BodyFactory, BuiltRecord, Caller, CreateDefaults, CreateSpec, RecordFactory,
    };
    struct FailingMid<'a>(BodyFactory<'a>);
    impl RecordFactory for FailingMid<'_> {
        fn build<'a>(
            &'a self,
            id: &'a str,
            index: u64,
            live: &'a [JsObject],
        ) -> crate::lifecycle::BoxFut<'a, Result<BuiltRecord, crate::lifecycle::StepError>>
        {
            self.0.build(id, index, live)
        }
        fn discard(&self, id: &str, built: &BuiltRecord) {
            self.0.discard(id, built)
        }
        fn write_machine_id(&self, _path: &str, _mid: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("disk full"))
        }
    }
    let root = scratch("mid-rollback");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let (a, _) = store
        .create_spec(
            Some("u"),
            &mac_spec_doc("A", "Mac14,2", "Apple M2"),
            "2026-01-01T00:00:00.000Z",
        )
        .unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let (lc, _) = real_lifecycle(&root, tool.clone());
    let env = create_env(&root, tool.clone(), true);
    let id = "vm-m1";
    let factory = |env| BodyFactory {
        body: spec_body(&a["id"]).with("id", id).with("start", false),
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env,
        now_ms: 1_700_000_000_000,
        defaults: CreateDefaults::default(),
    };
    let spec = || CreateSpec {
        requested_id: Some(id.to_string()),
        ..Default::default()
    };
    let e = lc
        .create(spec(), &FailingMid(factory(&env)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "machine_id_write_failed");
    assert!(lc.deps.store.read(id).unwrap().is_none(), "record left");
    assert!(
        !Path::new(&format!("{root}/vms/{id}")).exists(),
        "slot dir left"
    );
    assert!(!Path::new(&pinned(&root, id)).exists(), "pinned copy left");
    lc.create(spec(), &factory(&env)).await.unwrap();
    assert!(Path::new(&pinned(&root, id)).exists());
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn every_bin_entry_carries_its_pinned_copy() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    use crate::lifecycle::{ResetMode, SlotCmd};
    use sha2::Digest as _;
    let root = scratch("bin-self");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let (a, _) = store
        .create_spec(
            Some("u"),
            &mac_spec_doc("A", "Mac14,2", "Apple M2"),
            "2026-01-01T00:00:00.000Z",
        )
        .unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let (lc, _) = real_lifecycle(&root, tool.clone());
    let env = create_env(&root, tool.clone(), true);
    let id = "vm-b1";
    let cmd = |lc: Arc<crate::lifecycle::SlotLifecycle>, c: SlotCmd| async move {
        lc.execute(id, c).await.unwrap()
    };
    let delete = || SlotCmd::Delete {
        force: false,
        actor: "admin".into(),
    };
    let entry_of = |d: &crate::lifecycle::Done| {
        d.extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string()
    };
    let digest = |p: &str| hex::encode(sha2::Sha256::digest(fs::read(p).unwrap()));

    let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap();
    let sha = vm
        .get("computer_spec_snapshot")
        .and_then(|s| s.get("sha256"))
        .and_then(JsValue::as_str)
        .unwrap()
        .to_string();
    let entry = entry_of(&cmd(lc.clone(), delete()).await);
    fs::remove_dir_all(format!("{root}/vms/.slot-trash/{entry}/computer-spec")).unwrap();
    assert!(lc.deps.trash.restore(&entry).is_err());
    assert!(
        lc.deps.store.read(id).unwrap().is_none(),
        "restored without its copy"
    );
    assert!(
        Path::new(&format!("{root}/vms/.slot-trash/{entry}")).exists(),
        "the entry was dropped"
    );
    lc.deps.trash.purge(&entry).unwrap();

    create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap();
    let sha2 = lc
        .deps
        .store
        .read(id)
        .unwrap()
        .unwrap()
        .get("computer_spec_snapshot")
        .and_then(|s| s.get("sha256"))
        .and_then(JsValue::as_str)
        .unwrap()
        .to_string();
    assert_eq!(sha2, sha);
    cmd(
        lc.clone(),
        SlotCmd::Reset {
            mode: ResetMode::Traits,
            actor: "admin".into(),
        },
    )
    .await;
    let reset_entry = lc
        .deps
        .trash
        .list()
        .unwrap()
        .into_iter()
        .find(|(_, m)| m.as_ref().is_some_and(|m| m.reason == "reset"))
        .map(|(n, _)| n)
        .expect("a reset entry");
    assert!(
        Path::new(&format!(
            "{root}/vms/.slot-trash/{reset_entry}/computer-spec/spec.json"
        ))
        .exists(),
        "the reset entry has no copy of its pin"
    );
    assert!(
        Path::new(&pinned(&root, id)).exists(),
        "reset moved the live pin"
    );
    let live_entry = entry_of(&cmd(lc.clone(), delete()).await);
    lc.deps.trash.purge(&live_entry).unwrap();
    assert!(!Path::new(&pinned(&root, id)).exists());
    lc.deps.trash.restore(&reset_entry).unwrap();
    assert_eq!(digest(&pinned(&root, id)), sha);
    let restored = lc.deps.store.read(id).unwrap().unwrap();
    assert!(
        super::super::custom_spec::slot_computer_input(
            &root,
            &SlotEnv::empty(),
            &JsValue::Object(restored)
        )
        .unwrap()
        .is_some()
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn r3_a_create_refused_by_the_slot_queue_leaves_nothing_behind() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    let root = scratch("r3-create-busy");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    let (a, _) = store
        .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
        .unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let mirror = Arc::new(RecordingMirror::default());
    let (lc, _) = real_lifecycle_mirrored(&root, tool.clone(), mirror.clone());
    let host = Arc::new(ToggleHost::new(true));
    let env = create_env_on(&root, tool.clone(), host.clone());
    let id = "vm-busy";

    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let exec = lc.exec.clone();
    let holder = tokio::spawn(async move {
        exec.run_exclusive(id, move || async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
        })
        .await
    });
    started_rx.await.unwrap();

    let e = create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap_err();
    assert_eq!(e.code, "slot_job_failed", "{e:?}");
    assert!(
        !Path::new(&format!("{root}/vms/{id}.json")).exists(),
        "record left behind"
    );
    assert!(
        !mirror.0.lock().unwrap().contains(id),
        "PG mirror row left behind"
    );
    assert!(
        !Path::new(&format!("{root}/vms/{id}")).exists(),
        "slot directory left behind"
    );
    assert!(
        !Path::new(&format!("{root}/data/computer-specs/slots/{id}")).exists(),
        "pinned copy left behind"
    );
    assert!(
        host.ensured.lock().unwrap().is_empty(),
        "slot registry row written by a refused create"
    );
    assert!(tool.runs().is_empty(), "computer built by a refused create");

    release_tx.send(()).unwrap();
    holder.await.unwrap().unwrap();
    let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap();
    assert_eq!(vm.get("id").and_then(JsValue::as_str), Some(id));
    assert!(Path::new(&pinned(&root, id)).exists());
    assert!(mirror.0.lock().unwrap().contains(id));
    assert_eq!(*host.ensured.lock().unwrap(), vec![id.to_string()]);
    assert!(host.released.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&root);
}

mod rollback {
    use super::*;

    struct ParkingMirror {
        rows: Mutex<BTreeSet<String>>,
        park: std::sync::atomic::AtomicBool,
        parked: tokio::sync::Notify,
    }
    impl crate::lifecycle::VmPgMirror for ParkingMirror {
        fn upsert<'a>(
            &'a self,
            vm: &'a JsObject,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.rows.lock().unwrap().insert(id);
            let park = self.park.swap(false, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if park {
                    self.parked.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(())
            })
        }
        fn delete<'a>(
            &'a self,
            vm_id: &'a str,
        ) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
            self.rows.lock().unwrap().remove(vm_id);
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn r4_a_create_cancelled_inside_its_write_leaves_nothing_behind() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        let root = scratch("r4-create-cancel");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let mirror = Arc::new(ParkingMirror {
            rows: Mutex::new(BTreeSet::new()),
            park: std::sync::atomic::AtomicBool::new(true),
            parked: tokio::sync::Notify::new(),
        });
        let (lc, _) = real_lifecycle_mirrored(&root, tool.clone(), mirror.clone());
        let host = Arc::new(ToggleHost::new(true));
        let env = create_env_on(&root, tool.clone(), host.clone());
        let id = "vm-cancel";

        {
            let fut = create_slot(&lc, &env, id, spec_body(&a["id"]));
            tokio::pin!(fut);
            tokio::select! {
                r = &mut fut => panic!("the create finished: {r:?}"),
                () = mirror.parked.notified() => {}
            }
            assert!(Path::new(&format!("{root}/vms/{id}.json")).exists());
            assert!(Path::new(&pinned(&root, id)).exists());
            assert!(Path::new(&format!("{root}/vms/{id}")).exists());
            assert_eq!(*host.ensured.lock().unwrap(), vec![id.to_string()]);
        } // ← the create future is dropped (the caller went away)
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            !Path::new(&format!("{root}/vms/{id}.json")).exists(),
            "record left behind"
        );
        assert!(
            !Path::new(&format!("{root}/data/computer-specs/slots/{id}")).exists(),
            "pinned copy left behind"
        );
        assert!(
            !Path::new(&format!("{root}/vms/{id}")).exists(),
            "slot directory left behind"
        );
        assert!(
            !mirror.rows.lock().unwrap().contains(id),
            "PG mirror row left behind"
        );
        assert_eq!(
            *host.released.lock().unwrap(),
            vec![(id.to_string(), "anthropic".to_string())],
            "the registry row was not given back"
        );

        let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        assert_eq!(vm.get("id").and_then(JsValue::as_str), Some(id));
        assert!(Path::new(&pinned(&root, id)).exists());
        assert!(mirror.rows.lock().unwrap().contains(id));
        assert_eq!(host.released.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r4_symlinks_in_a_bin_entry_are_never_restored() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::SlotCmd;
        use crate::trash::{SlotTrash, TrashError};
        let root = scratch("r4-bin-link");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r4link";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry = lc
            .execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap()
            .extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let dir = format!("{root}/vms/.slot-trash/{entry}");
        let plain = SlotTrash::new(root.clone(), Arc::new(crate::util::SystemClock));
        let record = format!("{dir}/record.json");
        let real_record = format!("{root}/record.saved");
        fs::rename(&record, &real_record).unwrap();
        let is_link = |p: &str| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let check = |what: &str| {
            for trash in [lc.deps.trash.as_ref(), &plain] {
                let e = trash.restore(&entry).unwrap_err();
                assert!(
                    matches!(e, TrashError::Damaged(ref n) if *n == entry),
                    "{what}: {e:?}"
                );
                assert!(
                    !Path::new(&format!("{root}/vms/{id}.json")).exists(),
                    "{what}"
                );
                assert!(
                    fs::symlink_metadata(format!("{root}/vms/{id}")).is_err(),
                    "{what}"
                );
                assert!(!Path::new(&pinned(&root, id)).exists(), "{what}");
                assert!(Path::new(&dir).is_dir(), "{what}: entry removed");
            }
        };
        std::os::unix::fs::symlink(format!("{root}/nowhere.json"), &record).unwrap();
        check("dangling record.json");
        assert!(is_link(&record));
        assert!(Path::new(&format!("{dir}/slot")).is_dir());
        assert!(Path::new(&format!("{dir}/computer-spec/spec.json")).exists());
        fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink(&real_record, &record).unwrap();
        check("record.json symlink");
        assert!(is_link(&record));
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        check("record.json directory");
        fs::remove_dir(&record).unwrap();
        fs::rename(&real_record, &record).unwrap();
        for sub in ["slot", "computer-spec"] {
            let p = format!("{dir}/{sub}");
            let saved = format!("{root}/{sub}.saved");
            fs::rename(&p, &saved).unwrap();
            std::os::unix::fs::symlink(&saved, &p).unwrap();
            check(sub);
            assert!(is_link(&p), "{sub}");
            fs::remove_file(&p).unwrap();
            fs::rename(&saved, &p).unwrap();
        }
        lc.deps.trash.restore(&entry).unwrap();
        assert!(Path::new(&format!("{root}/vms/{id}.json")).exists());
        assert!(Path::new(&pinned(&root, id)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_broken_record_in_the_bin_is_never_restored() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::SlotCmd;
        use crate::trash::{SlotTrash, TrashError};
        let root = scratch("r3-bin-record");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, _) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r3bin";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let entry = lc
            .execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap()
            .extra
            .get("trash_entry")
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let dir = format!("{root}/vms/.slot-trash/{entry}");
        let plain = SlotTrash::new(root.clone(), Arc::new(crate::util::SystemClock));
        for broken in ["{not json", "[1, 2]"] {
            fs::write(format!("{dir}/record.json"), broken).unwrap();
            for trash in [lc.deps.trash.as_ref(), &plain] {
                let e = trash.restore(&entry).unwrap_err();
                assert!(
                    matches!(e, TrashError::Damaged(ref n) if *n == entry),
                    "{e:?}"
                );
                assert!(!Path::new(&format!("{root}/vms/{id}.json")).exists());
                assert!(!Path::new(&format!("{root}/vms/{id}")).exists());
                assert_eq!(
                    fs::read_to_string(format!("{dir}/record.json")).unwrap(),
                    broken
                );
                assert!(Path::new(&format!("{dir}/slot")).is_dir());
                assert!(Path::new(&format!("{dir}/computer-spec/spec.json")).exists());
                assert!(!Path::new(&pinned(&root, id)).exists());
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_rolled_back_reset_keeps_the_chat_file() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        use std::sync::atomic::Ordering;
        let root = scratch("r3-reset");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let now = "2026-01-01T00:00:00.000Z";
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, rt) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>, id: &'static str| async move {
            lc.execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
        };
        let digest = |path: &str| {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()))
        };

        let id = "vm-r3a";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let marker = format!("{root}/vms/{id}/cli-home/marker");
        write(&marker, "old tree", 0o600);
        let chat = format!("{root}/vms/{id}-chat.json");
        write(&chat, "[\"hello\"]", 0o600);
        let record = fs::read(format!("{root}/vms/{id}.json")).unwrap();
        let pin_sha = digest(&pinned(&root, id));
        rt.fail_start.store(true, Ordering::SeqCst);
        let e = reset(lc.clone(), id).await.unwrap_err();
        rt.fail_start.store(false, Ordering::SeqCst);
        assert_eq!(e.code, "runtime_start_failed", "{e:?}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        assert_eq!(
            fs::read_to_string(&chat).ok().as_deref(),
            Some("[\"hello\"]"),
            "the chat file was lost by a reset that was rolled back"
        );
        let back = lc.deps.store.read(id).unwrap().unwrap();
        let old: JsObject = match crate::jscompat_local::json::parse(
            std::str::from_utf8(&record).unwrap(),
        )
        .unwrap()
        {
            JsValue::Object(o) => o,
            _ => unreachable!(),
        };
        assert_eq!(
            back.get("fingerprint"),
            old.get("fingerprint"),
            "old record not back"
        );
        assert_eq!(digest(&pinned(&root, id)), pin_sha);
        assert!(lc.deps.trash.list().unwrap().is_empty(), "bin entry kept");
        reset(lc.clone(), id).await.unwrap();
        assert!(!Path::new(&chat).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn r3_a_reset_whose_record_cannot_be_written_back_keeps_its_backup() {
        use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
        use crate::lifecycle::{ResetMode, SlotCmd};
        use std::sync::atomic::Ordering;
        let now = "2026-01-01T00:00:00.000Z";
        let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>, id: &'static str| async move {
            lc.execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
        };
        let digest = |path: &str| {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()))
        };
        let root = scratch("r3-reset-b");
        fs::create_dir_all(format!("{root}/vms")).unwrap();
        let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
        let (a, _) = store
            .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
            .unwrap();
        let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
        let (lc, rt) = real_lifecycle(&root, tool.clone());
        let env = create_env(&root, tool, true);
        let id = "vm-r3b";
        create_slot(&lc, &env, id, spec_body(&a["id"]))
            .await
            .unwrap();
        let record = fs::read(format!("{root}/vms/{id}.json")).unwrap();
        let pin_sha = digest(&pinned(&root, id));
        *rt.break_record_on_start.lock().unwrap() = Some(format!("{root}/vms/{id}.json"));
        rt.fail_start.store(true, Ordering::SeqCst);
        let e = reset(lc.clone(), id).await.unwrap_err();
        rt.fail_start.store(false, Ordering::SeqCst);
        *rt.break_record_on_start.lock().unwrap() = None;
        assert_eq!(e.code, "reset_rollback_failed", "{e:?}");
        let entries = lc.deps.trash.list().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        let entry = format!("{root}/vms/.slot-trash/{}", entries[0].0);
        assert_eq!(
            fs::read(format!("{entry}/record.json")).ok(),
            Some(record),
            "the old record backup is gone"
        );
        assert_eq!(
            digest(&format!("{entry}/computer-spec/spec.json")),
            pin_sha,
            "the pinned copy backup is gone"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
