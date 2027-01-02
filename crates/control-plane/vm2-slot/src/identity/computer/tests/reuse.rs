use super::*;

#[tokio::test]
async fn reset_checks_the_pinned_copy_before_teardown_and_restores_on_failure() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    use crate::lifecycle::{ResetMode, SlotCmd};
    let root = scratch("reset-pre");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    let (a, _) = store
        .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
        .unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let (lc, rt) = real_lifecycle(&root, tool.clone());
    let env = create_env(&root, tool.clone(), true);
    let id = "vm-r1";
    let vm = create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap();
    let hostname = vm
        .get("fingerprint")
        .and_then(|f| f.get("hostname"))
        .cloned();
    let fp = fingerprint_dir(&root, id);
    let marker = format!("{root}/vms/{id}/cli-home/marker");
    write(&marker, "old tree", 0o600);
    let reset = |lc: Arc<crate::lifecycle::SlotLifecycle>| async move {
        lc.execute(
            id,
            SlotCmd::Reset {
                mode: ResetMode::Traits,
                actor: "admin".into(),
            },
        )
        .await
    };
    let destroys = |rt: &crate::lifecycle::create::codex_lifecycle_tests::StubRuntime| {
        rt.ops
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.starts_with("destroy:"))
            .count()
    };

    let good = fs::read(pinned(&root, id)).unwrap();
    fs::write(pinned(&root, id), b"{}").unwrap();
    let e = reset(lc.clone()).await.unwrap_err();
    assert_eq!(
        (e.status, e.code.as_str()),
        (409, "computer_spec_snapshot_missing")
    );
    assert_eq!(destroys(&rt), 0, "destroyed before the check");
    assert!(fs::read_to_string(&marker).is_ok() && container_computer(&fp).is_some());
    assert!(lc.deps.trash.list().unwrap().is_empty());
    fs::write(pinned(&root, id), &good).unwrap();

    let (lc_old, rt_old) = real_lifecycle(&root, Arc::new(FakeTool::new(&[], false)));
    let e = reset(lc_old).await.unwrap_err();
    assert_eq!(
        (e.status, e.code.as_str()),
        (409, "kin_computer_custom_corpus_unsupported")
    );
    assert_eq!(destroys(&rt_old), 0);
    assert!(fs::read_to_string(&marker).is_ok() && container_computer(&fp).is_some());

    struct FailingTool(FakeTool);
    impl ComputerTool for FailingTool {
        fn bin(&self) -> String {
            self.0.bin()
        }
        fn exists(&self) -> bool {
            self.0.exists()
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            self.0.create_flags()
        }
        fn run(&self, _argv: &[String], _t: u64) -> Result<(), String> {
            Err("boom".into())
        }
    }
    let lc_f = {
        let deps = &lc.deps;
        let identity = Arc::new(super::super::source::SlotIdentity::new(
            root.clone(),
            Arc::new(FailingTool(FakeTool::new(CUSTOM_FLAGS, false))),
            Arc::new(SystemRandom),
            deps.env.clone(),
            Arc::new(super::super::source::FixedPepper("pepper".into())),
            Arc::new(crate::util::FixedClock(1_700_000_000_000)),
        ));
        crate::lifecycle::SlotLifecycle::new(crate::lifecycle::Deps {
            project_root: deps.project_root.clone(),
            store: deps.store.clone(),
            trash: deps.trash.clone(),
            runtime: deps.runtime.clone(),
            exit: deps.exit.clone(),
            mirror: deps.mirror.clone(),
            events: deps.events.clone(),
            scheduler: deps.scheduler.clone(),
            watchdog: deps.watchdog.clone(),
            credentials: deps.credentials.clone(),
            panel: deps.panel.clone(),
            identity,
            clock: deps.clock.clone(),
            env: deps.env.clone(),
            recover_settle_ms: 0,
            cluster: None,
        })
    };
    let e = reset(lc_f.clone()).await.unwrap_err();
    assert_eq!(e.code, "computer_create_failed", "{e:?}");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
    assert!(
        container_computer(&fp).is_some(),
        "old computer not put back"
    );
    let rec = lc_f.deps.store.read(id).unwrap().unwrap();
    assert_eq!(
        rec.get("fingerprint")
            .and_then(|f| f.get("hostname"))
            .cloned(),
        hostname
    );
    assert!(
        lc_f.deps.trash.list().unwrap().is_empty(),
        "the reset entry was not dropped"
    );
    {
        let rec = lc.deps.store.read(id).unwrap().unwrap();
        let bad = b"{\"not\":\"a spec\"}".to_vec();
        fs::write(pinned(&root, id), &bad).unwrap();
        let mut forged = rec.clone();
        if let Some(JsValue::Object(snap)) = forged.get_mut("computer_spec_snapshot") {
            use sha2::Digest as _;
            snap.set("sha256", hex::encode(sha2::Sha256::digest(&bad)));
        }
        lc.deps.store.write(id, &forged).unwrap();
        let before = destroys(&rt);
        let e = reset(lc.clone()).await.unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (409, "computer_spec_snapshot_missing")
        );
        assert_eq!(destroys(&rt), before, "torn down for an invalid copy");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
        fs::write(pinned(&root, id), &good).unwrap();
        lc.deps.store.write(id, &rec).unwrap();
    }
    rt.fail_seed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e = reset(lc.clone()).await.unwrap_err();
    assert_eq!(e.code, "seed_failed");
    rt.fail_seed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
    assert!(
        container_computer(&fp).is_some(),
        "old computer not put back"
    );
    let rec = lc.deps.store.read(id).unwrap().unwrap();
    assert_eq!(
        rec.get("fingerprint")
            .and_then(|f| f.get("hostname"))
            .cloned(),
        hostname,
        "the rewritten record was not put back"
    );
    assert!(lc.deps.trash.list().unwrap().is_empty());
    rt.fail_start
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e = reset(lc.clone()).await.unwrap_err();
    rt.fail_start
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(e.code, "runtime_start_failed");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "old tree");
    assert!(
        container_computer(&fp).is_some(),
        "old computer not put back"
    );
    let rec = lc.deps.store.read(id).unwrap().unwrap();
    assert_eq!(
        rec.get("fingerprint")
            .and_then(|f| f.get("hostname"))
            .cloned(),
        hostname,
        "the old record was not put back after a failed boot"
    );
    assert!(lc.deps.trash.list().unwrap().is_empty());
    reset(lc.clone()).await.unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pinned_copies_follow_the_slot_through_trash_restore_and_purge() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    use crate::lifecycle::SlotCmd;
    let root = scratch("trash-pin");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    let (a, _) = store
        .create_spec(Some("u"), &mac_spec_doc("A", "Mac14,2", "Apple M2"), now)
        .unwrap();
    let (b, _) = store
        .create_spec(Some("u"), &mac_spec_doc("B", "Mac15,3", "Apple M3"), now)
        .unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let (lc, _) = real_lifecycle(&root, tool.clone());
    let env = create_env(&root, tool.clone(), true);
    let id = "vm-t1";
    let delete = |lc: Arc<crate::lifecycle::SlotLifecycle>| async move {
        lc.execute(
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
        .to_string()
    };
    let sha = |v: &JsObject| {
        v.get("computer_spec_snapshot")
            .and_then(|s| s.get("sha256"))
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string()
    };
    let digest = |path: &str| hex::encode(sha2::Sha256::digest(fs::read(path).unwrap()));
    use sha2::Digest as _;

    let va = create_slot(&lc, &env, id, spec_body(&a["id"]))
        .await
        .unwrap();
    let entry_a = delete(lc.clone()).await;
    assert!(!Path::new(&pinned(&root, id)).exists(), "pin left behind");
    let in_bin = format!("{root}/vms/.slot-trash/{entry_a}/computer-spec/spec.json");
    assert_eq!(digest(&in_bin), sha(&va));

    let vb = create_slot(&lc, &env, id, spec_body(&b["id"]))
        .await
        .unwrap();
    assert_ne!(sha(&va), sha(&vb));
    assert_eq!(digest(&pinned(&root, id)), sha(&vb));
    let entry_b = delete(lc.clone()).await;

    lc.deps.trash.restore(&entry_a).unwrap();
    assert_eq!(digest(&pinned(&root, id)), sha(&va));
    let in_bin_b = format!("{root}/vms/.slot-trash/{entry_b}/computer-spec/spec.json");
    assert_eq!(digest(&in_bin_b), sha(&vb));
    let restored = lc.deps.store.read(id).unwrap().unwrap();
    assert!(
        super::super::custom_spec::slot_computer_input(
            &root,
            &SlotEnv::empty(),
            &JsValue::Object(restored)
        )
        .is_ok()
    );

    let entry_a2 = delete(lc.clone()).await;
    fs::write(
        format!("{root}/vms/.slot-trash/{entry_a2}/computer-spec/spec.json"),
        b"{}",
    )
    .unwrap();
    assert!(lc.deps.trash.restore(&entry_a2).is_err());
    assert!(lc.deps.store.read(id).unwrap().is_none());
    assert!(!Path::new(&pinned(&root, id)).exists());

    lc.deps.trash.purge(&entry_a2).unwrap();
    lc.deps.trash.purge(&entry_b).unwrap();
    assert!(lc.deps.trash.list().unwrap().is_empty());
    let slots = format!("{root}/data/computer-specs/slots");
    assert!(
        fs::read_dir(&slots).map_or(true, |mut d| d.next().is_none()),
        "orphan pinned copies in {slots}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn spec_preset_beats_defaults_and_survives_reset() {
    use super::super::custom_spec::{ComputerSpecStore, computer_specs_root};
    use crate::lifecycle::{ResetMode, SlotCmd};
    let root = scratch("preset");
    fs::create_dir_all(format!("{root}/vms")).unwrap();
    let store = ComputerSpecStore::new(computer_specs_root(&root, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    let mut doc = mac_spec_doc("P", "Mac14,2", "Apple M2");
    doc["preset"] = serde_json::json!({
        "locale": "zh_CN.UTF-8", "timezone": "Asia/Tokyo", "theme": "light" });
    let (spec, _) = store.create_spec(Some("u"), &doc, now).unwrap();
    let tool = Arc::new(FakeTool::new(CUSTOM_FLAGS, false));
    let (lc, _) = real_lifecycle(&root, tool.clone());
    let env = create_env(&root, tool.clone(), true);
    let last = || tool.runs.lock().unwrap().last().unwrap().clone();
    let vm = create_slot(&lc, &env, "vm-p1", spec_body(&spec["id"]))
        .await
        .unwrap();
    let argv = last();
    assert_eq!(arg(&argv, "--locale"), Some("zh_CN.UTF-8"));
    assert_eq!(arg(&argv, "--tz"), Some("Asia/Tokyo"));
    assert_eq!(arg(&argv, "--theme"), Some("light"));
    assert_eq!(
        vm.get("locale").and_then(JsValue::as_str),
        Some("zh_CN.UTF-8")
    );
    assert_eq!(
        vm.get("timezone").and_then(JsValue::as_str),
        Some("Asia/Tokyo")
    );
    assert_eq!(
        vm.get("seed_policy")
            .and_then(|p| p.get("theme"))
            .and_then(JsValue::as_str),
        Some("light")
    );
    lc.execute(
        "vm-p1",
        SlotCmd::Reset {
            mode: ResetMode::Traits,
            actor: "admin".into(),
        },
    )
    .await
    .unwrap();
    let argv = last();
    assert_eq!(arg(&argv, "--locale"), Some("zh_CN.UTF-8"));
    assert_eq!(arg(&argv, "--tz"), Some("Asia/Tokyo"));
    assert_eq!(arg(&argv, "--theme"), Some("light"));
    let delete = |id: &'static str| {
        let lc = lc.clone();
        async move {
            lc.execute(
                id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap();
        }
    };
    delete("vm-p1").await;
    let body = spec_body(&spec["id"])
        .with("locale", "ja_JP.UTF-8")
        .with("timezone", "Europe/Berlin");
    let vm = create_slot(&lc, &env, "vm-p2", body).await.unwrap();
    let argv = last();
    assert_eq!(arg(&argv, "--locale"), Some("ja_JP.UTF-8"));
    assert_eq!(arg(&argv, "--tz"), Some("Europe/Berlin"));
    assert_eq!(
        vm.get("locale").and_then(JsValue::as_str),
        Some("ja_JP.UTF-8")
    );
    delete("vm-p2").await;
    let (plain, _) = store
        .create_spec(Some("u"), &mac_spec_doc("Q", "Mac14,2", "Apple M2"), now)
        .unwrap();
    let routing = JsObject::new().with("vm", JsObject::new().with("default_locale", "ja_JP.UTF-8"));
    let vm = create_slot_with(&lc, &env, "vm-p4", spec_body(&plain["id"]), routing)
        .await
        .unwrap();
    assert_eq!(
        vm.get("locale").and_then(JsValue::as_str),
        Some("ja_JP.UTF-8")
    );
    assert_eq!(arg(&last(), "--locale"), Some("ja_JP.UTF-8"));
    delete("vm-p4").await;
    let vm = create_slot(
        &lc,
        &env,
        "vm-p3",
        JsObject::new().with("runtime_type", "docker"),
    )
    .await
    .unwrap();
    assert_eq!(
        vm.get("locale").and_then(JsValue::as_str),
        Some("en_US.UTF-8")
    );
    assert!(vm.get("timezone").is_some_and(JsValue::is_null));
    assert_eq!(
        vm.get("seed_policy")
            .and_then(|p| p.get("theme"))
            .and_then(JsValue::as_str),
        Some("dark")
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gemini_unified_identity_preserves_windows_and_macos_os_without_debian_family() {
    struct OsAwareTool {
        runs: Mutex<Vec<Vec<String>>>,
    }
    impl ComputerTool for OsAwareTool {
        fn bin(&self) -> String {
            "/opt/kin/bin/kin-computer".into()
        }
        fn exists(&self) -> bool {
            true
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            Some(OLD_FLAGS.iter().map(|s| (*s).to_string()).collect())
        }
        fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            self.runs.lock().unwrap().push(argv.to_vec());
            let out = arg(argv, "--out").unwrap().to_string();
            let os = arg(argv, "--os").unwrap_or("linux");
            let p = |rel: &[&str]| {
                let mut parts = vec![out.as_str()];
                parts.extend_from_slice(rel);
                jspath::join(&parts)
            };
            write(&p(&["system", "etc", "hostname"]), "pc-gem1\n", 0o644);
            write(
                &p(&["system", "etc", "machine-id"]),
                "0123456789abcdef0123456789abcdef\n",
                0o644,
            );
            write(
                &p(&["system", "hardware", "mac"]),
                "aa:bb:cc:dd:ee:11\n",
                0o644,
            );
            fs::create_dir_all(p(&["system", "dmi", "id"])).unwrap();
            let ident = match os {
                "windows" => {
                    r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"windows","os_release":{"name":"Microsoft Windows 11 Pro","version_id":"23H2","version_codename":"22631"}}"#
                }
                "macos" => {
                    r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"macos","os_release":{"name":"macOS","version_id":"15.4","version_codename":"Sequoia"}}"#
                }
                _ => {
                    r#"{"hostname":"pc-gem1","machine_id":"0123456789abcdef0123456789abcdef","uuid":"12345678-1234-4234-8234-123456789abc","target_guest_os":"linux","os_release":{"name":"Debian GNU/Linux","version_id":"12","version_codename":"bookworm"}}"#
                }
            };
            write(&p(&["identity.json"]), ident, 0o644);
            Ok(())
        }
    }

    let root = scratch("gemini-os-passthrough");
    let tool = OsAwareTool {
        runs: Mutex::new(Vec::new()),
    };
    let env = SlotEnv::empty();
    let ce = ComputerEnv {
        tool: &tool,
        random: &SystemRandom,
        env: &env,
        cpuinfo_path: "/nonexistent/cpuinfo",
    };

    let win_dir = jspath::join(&[&root, "computers", "gemini-win"]);
    let win_res = super::super::native::create_unified_computer_identity(
        &super::super::native::CreateIdentityArgs {
            env_id: "gemini-win".into(),
            out_dir: win_dir.clone(),
            ..Default::default()
        },
        &ce,
        "2026-12-26T00:00:00.000Z",
    )
    .unwrap();
    let runs = tool.runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(arg(&runs[0], "--os"), Some("windows"));
    assert_eq!(arg(&runs[0], "--os-family"), None);
    assert_eq!(
        fs::read_to_string(jspath::join(&[&win_dir, "system/etc/kin-computer"])).unwrap(),
        "source=windows-pc\n"
    );
    let profile = win_res.get("profile").unwrap();
    assert_eq!(
        profile.get("platform").and_then(JsValue::as_str),
        Some("windows")
    );
    let device = profile.get("device").unwrap();
    assert_eq!(
        device.get("os_name").and_then(JsValue::as_str),
        Some("Microsoft Windows 11 Pro")
    );
    assert_eq!(
        device.get("os_version").and_then(JsValue::as_str),
        Some("23H2")
    );
    assert_eq!(
        device.get("os_build").and_then(JsValue::as_str),
        Some("22631")
    );

    let mac_dir = jspath::join(&[&root, "computers", "gemini-mac"]);
    let _ = super::super::native::create_unified_computer_identity(
        &super::super::native::CreateIdentityArgs {
            env_id: "gemini-mac".into(),
            out_dir: mac_dir.clone(),
            platform: Some(JsValue::from("macos")),
            ..Default::default()
        },
        &ce,
        "2026-12-26T00:00:00.000Z",
    )
    .unwrap();
    let runs = tool.runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 2);
    assert_eq!(arg(&runs[1], "--os"), Some("macos"));
    assert_eq!(arg(&runs[1], "--os-family"), None);
    assert_eq!(
        fs::read_to_string(jspath::join(&[&mac_dir, "system/etc/kin-computer"])).unwrap(),
        "source=macos-pc\n"
    );

    let slot_vm = JsValue::Object(
        JsObject::new()
            .with("id", "vm-99")
            .with("computer_os", "windows")
            .with("target_computer_os", "macos"),
    );
    let (slot_c, slot_argv) = ensure_slot_computer(
        &root,
        &slot_vm,
        &SlotComputerOpts {
            os: Some("macos".into()),
            ..Default::default()
        },
        &ce,
    )
    .unwrap();
    assert_eq!(arg(&slot_argv, "--os"), Some("macos"));
    assert_eq!(arg(&slot_argv, "--os-family"), None);
    assert_eq!(slot_c.target_guest_os, "macos");
    assert_eq!(
        fs::read_to_string(jspath::join(&[&slot_c.dir, "system/etc/kin-computer"])).unwrap(),
        "source=macos-pc\n"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn identity_alignment_detects_os_mismatch_and_text_chassis_type() {
    let root = scratch("align-check");
    let dmi = Path::new(&root).join("dmi/id");
    fs::create_dir_all(&dmi).unwrap();
    fs::write(dmi.join("chassis_type"), "3\n").unwrap();
    let vm = JsObject::new()
        .with("id", "vm-align")
        .with("target_computer_os", "linux")
        .with(
            "machine_profile",
            JsObject::new()
                .with("os_family", "linux")
                .with("username", "alice")
                .with("hostname", "pc-01"),
        );
    let mut comp = Computer {
        dir: root.clone(),
        target_guest_os: "linux".into(),
        username: "alice".into(),
        hostname: "pc-01".into(),
        slot_machine_profile: Some(
            JsObject::new()
                .with("os_family", "linux")
                .with("username", "alice"),
        ),
        ..Computer::default()
    };
    assert!(is_computer_identity_aligned(&vm, &comp));

    // Text chassis_type (pre-fix bug) flags slot for auto-rebuild.
    fs::write(dmi.join("chassis_type"), "Desktop\n").unwrap();
    assert!(!is_computer_identity_aligned(&vm, &comp));
    fs::write(dmi.join("chassis_type"), "3\n").unwrap();
    assert!(is_computer_identity_aligned(&vm, &comp));

    // Split-brain username flags slot for auto-rebuild.
    comp.username = "bob".into();
    assert!(!is_computer_identity_aligned(&vm, &comp));
    comp.username = "alice".into();

    // Split-brain hostname flags slot for auto-rebuild.
    comp.hostname = "other-host".into();
    assert!(!is_computer_identity_aligned(&vm, &comp));
    comp.hostname = "pc-01".into();

    // Missing slot-machine-profile.json (pre-SSOT legacy slot) flags slot for auto-rebuild.
    let saved_smp = comp.slot_machine_profile.take();
    assert!(!is_computer_identity_aligned(&vm, &comp));
    comp.slot_machine_profile = saved_smp;
    assert!(is_computer_identity_aligned(&vm, &comp));

    // Loose 0644 product_uuid permissions flag slot for auto-rebuild.
    let uuid_path = dmi.join("product_uuid");
    fs::write(&uuid_path, "11111111-2222-4333-8444-555555555555\n").unwrap();
    fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!is_computer_identity_aligned(&vm, &comp));
    fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(is_computer_identity_aligned(&vm, &comp));

    // OS mismatch flags slot for auto-rebuild.
    comp.target_guest_os = "macos".into();
    assert!(!is_computer_identity_aligned(&vm, &comp));

    // Real macOS kin-computer outputs lowercase short hostname in system/etc/hostname while
    // slot-machine-profile.json carries Mixed-Case `.local` hostname + `display_hostname`.
    let mac_fp = Path::new(&root).join("vms/vm-mac-align/kvm/fingerprint");
    fs::create_dir_all(mac_fp.join("system/dmi/id")).unwrap();
    fs::write(mac_fp.join("macos_persona.json"), "{}\n").unwrap();
    let mac_smp = JsObject::new()
        .with("os_family", "darwin")
        .with("arch", "arm64")
        .with("username", "sophiaking")
        .with("hostname", "Sophia-Kings-MacBook-Pro.local")
        .with("display_hostname", "sophia-kings-macbook-pro")
        .with("machine_home", "/Users/sophiaking");
    let mac_vm = JsObject::new()
        .with("id", "vm-mac-align")
        .with("computer_os", "macos")
        .with("target_computer_os", "macos")
        .with("computer_arch", "arm64")
        .with("machine_profile", mac_smp.clone());
    let mut mac_comp = Computer {
        dir: mac_fp.to_string_lossy().into_owned(),
        target_guest_os: "macos".into(),
        username: "sophiaking".into(),
        hostname: "sophia-kings-macbook-pro".into(),
        slot_machine_profile: Some(mac_smp),
        ..Computer::default()
    };
    assert!(
        is_computer_identity_aligned(&mac_vm, &mac_comp),
        "aligned macOS slot with .local profile hostname must NOT trigger rebuild loop"
    );
    mac_comp.hostname = "unrelated-mac".into();
    assert!(!is_computer_identity_aligned(&mac_vm, &mac_comp));

    // normalize_untrusted_fingerprint_modes must strip exec bits while preserving 0400 DMI secrets.
    let untrusted = Path::new(&root).join("untrusted-fp");
    fs::create_dir_all(untrusted.join("system/dmi/id")).unwrap();
    fs::create_dir_all(untrusted.join("persona/usr/local/bin")).unwrap();
    let secret_uuid = untrusted.join("system/dmi/id/product_uuid");
    let rogue_bin = untrusted.join("persona/usr/local/bin/evil");
    fs::write(&secret_uuid, "11111111-2222-4333-8444-555555555555\n").unwrap();
    fs::write(&rogue_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&rogue_bin, fs::Permissions::from_mode(0o755)).unwrap();
    normalize_untrusted_fingerprint_modes(&untrusted.to_string_lossy());
    assert_eq!(
        fs::symlink_metadata(&secret_uuid)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
    assert_eq!(
        fs::symlink_metadata(&rogue_bin)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    let _ = fs::set_permissions(&secret_uuid, fs::Permissions::from_mode(0o600));

    let _ = fs::set_permissions(&uuid_path, fs::Permissions::from_mode(0o600));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn scrub_retired_persona_files_removes_only_macos_persona_artifacts() {
    let root = scratch("scrub-persona");
    let fp = Path::new(&root).join("vms/vm-44/kvm/fingerprint");
    fs::create_dir_all(fp.join("persona/usr/local/bin")).unwrap();
    fs::create_dir_all(fp.join("system/etc")).unwrap();
    fs::write(fp.join("macos_persona.json"), r#"{"model":"Mac15,3"}"#).unwrap();
    fs::write(fp.join("SystemVersion.plist"), "<plist/>").unwrap();
    fs::write(fp.join("persona/usr/local/bin/sw_vers"), "#!/bin/sh\n").unwrap();
    fs::write(
        fp.join("identity.json"),
        r#"{"hostname":"pc-44","machine_id":"0123456789abcdef0123456789abcdef"}"#,
    )
    .unwrap();
    fs::write(fp.join("qemu-smbios.args"), "-uuid\n1234\n").unwrap();
    fs::write(fp.join("system/etc/hostname"), "pc-44\n").unwrap();

    assert!(scrub_retired_persona_files(&fp));
    assert!(!fp.join("macos_persona.json").exists());
    assert!(!fp.join("SystemVersion.plist").exists());
    assert!(!fp.join("persona").exists());
    assert!(fp.join("identity.json").is_file());
    assert!(fp.join("qemu-smbios.args").is_file());
    assert!(fp.join("system/etc/hostname").is_file());
    assert!(!scrub_retired_persona_files(&fp));

    let _ = fs::remove_dir_all(&root);
}
