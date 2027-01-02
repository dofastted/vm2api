use super::*;

#[test]
fn slot_computer_os_resolves_all_three_os_families() {
    let vm = |pairs: &[(&str, &str)]| {
        let mut o = JsObject::new().with(
            "machine_profile",
            JsObject::new().with("os_family", "darwin"),
        );
        for (k, v) in pairs {
            o.set(*k, *v);
        }
        JsValue::Object(o)
    };
    assert_eq!(slot_computer_os(&vm(&[]), None), "macos");
    assert_eq!(
        slot_computer_os(&vm(&[("computer_os", "auto")]), None),
        "macos"
    );
    assert_eq!(
        slot_computer_os(&vm(&[("computer_os", "darwin")]), None),
        "macos"
    );
    assert_eq!(
        slot_computer_os(
            &vm(&[("computer_os", "auto"), ("target_computer_os", "win32")]),
            None
        ),
        "windows"
    );
    assert_eq!(
        slot_computer_os(&vm(&[("target_computer_os", "linux")]), Some("macos")),
        "macos"
    );
    assert_eq!(
        slot_computer_os(
            &JsValue::Object(JsObject::new().with("target_computer_os", "bogus")),
            None
        ),
        "linux"
    );
}

#[test]
fn legacy_slot_still_builds_a_debian_linux_computer() {
    let root = scratch("legacy");
    let tool = FakeTool::new(&[], false);
    let c = create(&root, JsObject::new().with("id", "vm-07"), &tool);
    let runs = tool.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(arg(&runs[0], "--os"), None);
    assert_eq!(arg(&runs[0], "--os-family"), Some("debian"));
    assert_eq!(c.target_guest_os, "");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn macos_record_builds_a_macos_computer_without_debian_family() {
    let root = scratch("docker-macos");
    let tool = FakeTool::new(&[], false);
    let vm = JsObject::new()
        .with("id", "vm-07")
        .with("computer_os", "auto")
        .with("target_computer_os", "macos")
        .with("seed_policy", JsObject::new().with("theme", "light"));
    let _c = create(&root, vm, &tool);
    let runs = tool.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(arg(&runs[0], "--os"), Some("macos"));
    assert_eq!(arg(&runs[0], "--os-family"), None);
    assert_eq!(arg(&runs[0], "--theme"), Some("light"));
    let dir = fingerprint_dir(&root, "vm-07");
    assert_eq!(mode(&jspath::join(&[&dir, "system/etc/hostname"])), 0o644);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn kvm_macos_record_passes_macos_os_and_host_vendor() {
    let root = scratch("kvm-macos");
    let tool = FakeTool::new(&["--arch"], false);
    let c = create(&root, kvm_vm(&[("target_computer_os", "macos")]), &tool);
    let runs = tool.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(arg(&runs[0], "--os"), Some("macos"));
    assert_eq!(arg(&runs[0], "--cpu-vendor"), Some("amd"));
    assert!(c.kvm);
    let _ = fs::remove_dir_all(&root);
}

fn ensure_profile(vm: &mut JsObject) -> JsObject {
    super::super::profile::ensure_vm_slot_machine_profile(
        vm,
        &JsValue::Object(JsObject::new()),
        &JsValue::Object(JsObject::new()),
        "pepper",
        &SlotEnv::empty(),
    )
    .profile
    .unwrap()
}

#[test]
fn machine_profile_coerces_legacy_os_to_linux() {
    let root = scratch("profile");
    let tool = FakeTool::new(&[], false);
    let env = SlotEnv::empty();
    let ce = ComputerEnv {
        tool: &tool,
        random: &SystemRandom,
        env: &env,
        cpuinfo_path: "/nonexistent/cpuinfo",
    };
    let vm = JsObject::new()
        .with("id", "vm-07")
        .with("computer_os", "macos")
        .with("target_computer_os", "macos")
        .with("machine_profile_opt_in", true);
    let (pack, _, _) = assign_computer_fingerprint(
        &root,
        &JsValue::Object(vm.clone()),
        &TakenKeys::default(),
        "2026-12-18T00:00:00.000Z",
        None,
        false,
        &ce,
    )
    .unwrap();
    let mut vm = vm.with(
        "fingerprint",
        crate::lifecycle::remove::apply_generated_fingerprint(&JsObject::new(), &pack),
    );
    let p = ensure_profile(&mut vm);
    let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
    assert_eq!(s(&p, "os_family").as_deref(), Some("darwin"));
    assert_eq!(s(&vm, "computer_os").as_deref(), Some("macos"));
    assert_eq!(s(&vm, "target_computer_os").as_deref(), Some("macos"));
    let user = s(&p, "username").unwrap();
    assert_eq!(s(&p, "machine_home"), Some(format!("/Users/{user}")));

    // Post-login account update must NOT swap the machine's OS/hostname/username/home!
    let before_host = s(&p, "hostname");
    let after_login = super::super::profile::ensure_vm_slot_machine_profile(
        &mut vm,
        &JsValue::Object(JsObject::new().with("accountUuid", "acct-post-login-999")),
        &JsValue::Object(JsObject::new()),
        "pepper",
        &SlotEnv::empty(),
    )
    .profile
    .unwrap();
    assert_eq!(s(&after_login, "os_family").as_deref(), Some("darwin"));
    assert_eq!(s(&after_login, "hostname"), before_host);
    assert_eq!(s(&after_login, "username").as_deref(), Some(user.as_str()));
    assert_eq!(
        s(&after_login, "machine_home"),
        Some(format!("/Users/{user}"))
    );
    assert_eq!(after_login.get("ephemeral"), Some(&JsValue::Bool(false)));

    let rotated = super::super::rotated_machine_profile(
        &vm,
        "gen-1-abc",
        &JsValue::from("UTC"),
        None,
        "pepper",
        &SlotEnv::empty(),
    );
    assert_eq!(s(&rotated, "os_family").as_deref(), Some("darwin"));
    let _ = fs::remove_dir_all(&root);
}

fn first_kernel_json(vm: &JsObject) -> JsObject {
    let env = SlotEnv::default();
    let ctx = crate::kernel_config::KernelCtx {
        project_root: "/nonexistent-vm2-first-boot",
        env: &env,
        routing_file: None,
        model_policy_models: None,
        process_arch: "x64",
        dev_kvm: false,
        vhost_vsock_usable: false,
        crag_claude_version: "",
        host: crate::kernel_config::HostShape::default(),
        privilege: crate::runfiles::Privilege {
            root: false,
            gid: 0,
        },
    };
    let opts = crate::kernel_config::KernelOpts {
        routing: Some(JsValue::Object(JsObject::new())),
        ..Default::default()
    };
    let v = JsValue::Object(vm.clone());
    crate::kernel_config::plan_kernel_config(&ctx, &v, &v, &JsObject::new(), "tok", &opts).config
}

#[tokio::test]
async fn new_slot_first_kernel_json_carries_the_linux_profile() {
    use crate::lifecycle::create::{BodyFactory, Caller, CreateDefaults, RecordFactory};
    use crate::util::FixedClock;
    use std::sync::Arc;

    struct NoHost;
    impl crate::lifecycle::create::CreateEnv for NoHost {
        fn probe_kvm<'a>(&'a self) -> crate::lifecycle::BoxFut<'a, Result<(), String>> {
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
            unreachable!("the identity half builds the computer")
        }
        fn ensure_slot(&self, _: &str, _: Option<&str>, _: &str) -> Option<(String, f64)> {
            None
        }
        fn picked_proxy_state(&self, _: &str, _: Option<&str>, _: &str) -> Option<bool> {
            Some(true)
        }
        fn random(&self) -> &dyn MachineRandom {
            &SystemRandom
        }
    }

    let root = scratch("first-boot");
    let identity = Arc::new(super::super::source::SlotIdentity::new(
        root.clone(),
        Arc::new(FakeTool::new(&[], false)),
        Arc::new(SystemRandom),
        SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd"),
        Arc::new(super::super::source::FixedPepper("pepper".into())),
        Arc::new(FixedClock(1_700_000_000_000)),
    ));
    let env = super::super::source::IdentityCreateEnv {
        identity,
        host: Arc::new(NoHost),
    };
    let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
    let telemetry_platform = |c: &JsObject| {
        c.get("telemetry")
            .and_then(|t| t.get("identity"))
            .and_then(|i| i.get("platform_raw"))
            .and_then(JsValue::as_str)
            .map(str::to_owned)
    };
    let mut idx = 0;
    let mut try_build = |body: JsObject| {
        idx += 1;
        let id = format!("vm-a-{idx:02}");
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
        async move { f.build(&id, idx as u64, &[]).await }
    };

    for (body_os, want_os, want_family) in [
        (None, "linux", "linux"),
        (Some("linux"), "linux", "linux"),
        (Some("macos"), "macos", "darwin"),
        (Some("windows"), "windows", "win32"),
    ] {
        let mut body = JsObject::new().with("runtime_type", "docker");
        if let Some(os) = body_os {
            body.set("computer_os", os);
        }
        let rec = try_build(body).await.unwrap().record;
        let mp = rec
            .get("machine_profile")
            .and_then(JsValue::as_object)
            .unwrap_or_else(|| panic!("{body_os:?}: create left no machine_profile"));
        assert_eq!(
            s(mp, "os_family").as_deref(),
            Some(want_family),
            "{body_os:?}"
        );
        assert_eq!(s(&rec, "computer_os").as_deref(), Some(want_os));
        assert_eq!(s(&rec, "target_computer_os").as_deref(), Some(want_os));
        assert_eq!(s(&rec, "machine_profile_mode").as_deref(), Some("3os"));
        assert_eq!(
            rec.get("machine_profile_opt_in"),
            Some(&JsValue::Bool(true))
        );
        assert!(
            !super::super::profile::is_legacy_slot_without_machine_profile(&JsValue::Object(
                rec.clone()
            ))
        );
        let cfg = first_kernel_json(&rec);
        let kmp = cfg
            .get("machine_profile")
            .unwrap_or_else(|| panic!("{body_os:?}: first kernel.json has no profile"));
        assert_eq!(
            kmp.get("os_family").and_then(JsValue::as_str),
            Some(want_family)
        );
        assert_eq!(telemetry_platform(&cfg).as_deref(), Some(want_family));
    }

    for rejected_os in ["solaris", "beos"] {
        let err = try_build(
            JsObject::new()
                .with("runtime_type", "docker")
                .with("computer_os", rejected_os),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (400, "invalid_computer_os"),
            "{rejected_os}"
        );
    }

    let mut legacy = JsObject::new()
        .with("id", "vm-a-99")
        .with("machine_profile_mode", "linux")
        .with(
            "fingerprint",
            JsObject::new()
                .with("hostname", "pc-a1")
                .with("device_id", "d".repeat(64)),
        );
    assert!(
        super::super::profile::is_legacy_slot_without_machine_profile(&JsValue::Object(
            legacy.clone()
        ))
    );
    assert!(
        super::super::profile::ensure_new_slot_machine_profile(
            &mut legacy,
            "pepper",
            &SlotEnv::empty()
        )
        .is_none()
    );
    let ensured = super::super::profile::ensure_vm_slot_machine_profile(
        &mut legacy,
        &JsValue::Object(JsObject::new()),
        &JsValue::Object(JsObject::new()),
        "pepper",
        &SlotEnv::empty(),
    );
    assert!(ensured.legacy_preserved);
    assert!(legacy.get("machine_profile").is_none());
    assert!(first_kernel_json(&legacy).get("machine_profile").is_none());
    let _ = fs::remove_dir_all(&root);
}

fn pinned_vm(root: &str, source: &str, os: &str) -> JsObject {
    use super::super::custom_spec::{ComputerSource, ComputerSpecStore, computer_specs_root};
    let store = ComputerSpecStore::new(computer_specs_root(root, &SlotEnv::empty()));
    let src = ComputerSource::parse(source).unwrap();
    let doc = if src == ComputerSource::CustomSpec {
        if os == "macos" {
            serde_json::json!({ "id": "cs_0123456789abcdef", "name": "Air", "os": "macos",
                "hardware": { "model_identifier": "Mac14,2", "arch": "arm64" }, "preset": {} })
        } else {
            serde_json::json!({ "id": "cs_0123456789abcdef", "name": "OptiPlex", "os": os,
                "hardware": { "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
                    "cpu_model": "Intel Core i5-13500", "ram_gb": 16 }, "preset": {} })
        }
    } else {
        serde_json::json!({ "id": "shared", "name": "共享真机数据库",
            "macos": { "entries": [{ "id": "ce_0123456789abcdef", "profile": { "model_identifier": "Mac14,2" } }] },
            "pc": { "entries": [{ "id": "ce_1123456789abcdef", "profile": { "system": { "Manufacturer": "Dell Inc." } } }] } })
    };
    let snap = store
        .pin_for_slot("vm-07", src, &doc, os, "2026-01-01T00:00:00.000Z")
        .unwrap();
    JsObject::new()
        .with("id", "vm-07")
        .with("computer_os", os)
        .with("target_computer_os", os)
        .with("computer_source", source)
        .with(
            "computer_spec_snapshot",
            crate::json_bridge::from_serde(&snap),
        )
}

fn try_create(
    root: &str,
    vm: JsObject,
    tool: &FakeTool,
) -> Result<(Computer, Vec<String>), ComputerError> {
    let env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
    let ce = ComputerEnv {
        tool,
        random: &SystemRandom,
        env: &env,
        cpuinfo_path: "/nonexistent/cpuinfo",
    };
    ensure_slot_computer(
        root,
        &JsValue::Object(vm),
        &SlotComputerOpts::default(),
        &ce,
    )
}

#[test]
fn user_sources_pass_their_pinned_file_and_corpus_mode() {
    let cases = [
        ("custom_spec", "linux", "--spec-file", "spec.json", None),
        (
            "user_db",
            "linux",
            "--pc-corpus",
            "linux-corpus.json",
            Some("replace"),
        ),
        (
            "merged_prefer_user",
            "linux",
            "--pc-corpus",
            "linux-corpus.json",
            Some("merge_prefer_custom"),
        ),
        ("custom_spec", "macos", "--spec-file", "spec.json", None),
        (
            "user_db",
            "macos",
            "--macos-corpus",
            "macos-corpus.json",
            Some("replace"),
        ),
    ];
    for (source, os, flag, file, mode) in cases {
        let root = scratch("custom-argv");
        let tool = FakeTool::new(CUSTOM_FLAGS, false);
        let (_, argv) = try_create(&root, pinned_vm(&root, source, os), &tool).unwrap();
        let path =
            arg(&argv, flag).unwrap_or_else(|| panic!("{source}/{os}: {flag} missing in {argv:?}"));
        assert!(
            path.ends_with(&format!("computer-specs/slots/vm-07/{file}")),
            "{path}"
        );
        assert_eq!(arg(&argv, "--corpus-mode"), mode, "{source}");
        assert_eq!(arg(&argv, "--os"), (os != "linux").then_some(os));
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn an_old_kin_computer_refuses_user_sources_instead_of_dropping_them() {
    for (source, os, missing) in [
        ("custom_spec", "linux", "--spec-file"),
        ("user_db", "linux", "--linux-corpus --corpus-mode"),
        (
            "merged_prefer_user",
            "linux",
            "--linux-corpus --corpus-mode",
        ),
    ] {
        let root = scratch("custom-old");
        let tool = FakeTool::new(&[], false);
        let e = try_create(&root, pinned_vm(&root, source, os), &tool).unwrap_err();
        assert_eq!(
            e.code.as_deref(),
            Some("kin_computer_custom_corpus_unsupported"),
            "{source}"
        );
        assert!(e.message.contains(missing), "{}", e.message);
        assert!(tool.runs().is_empty(), "the binary must not run");
        let partial = FakeTool::new(&["--pc-corpus"], false);
        if source != "custom_spec" {
            let e = try_create(&root, pinned_vm(&root, source, os), &partial).unwrap_err();
            assert_eq!(
                e.code.as_deref(),
                Some("kin_computer_custom_corpus_unsupported")
            );
        }
        let unknown = FakeTool {
            flags: None,
            runs: Mutex::new(Vec::new()),
        };
        let e = try_create(&root, pinned_vm(&root, source, os), &unknown).unwrap_err();
        assert_eq!(
            e.code.as_deref(),
            Some("kin_computer_custom_corpus_unsupported")
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn builtin_slots_build_exactly_as_before_on_an_upgraded_binary() {
    let root = scratch("custom-builtin");
    let tool = FakeTool::new(CUSTOM_FLAGS, false);
    let old = FakeTool::new(&[], false);
    let vm = JsObject::new()
        .with("id", "vm-07")
        .with("target_computer_os", "linux");
    let (_, argv) = try_create(&root, vm.clone(), &tool).unwrap();
    let _ = fs::remove_dir_all(&root);
    let (_, argv_old) = try_create(&root, vm, &old).unwrap();
    for f in CUSTOM_FLAGS {
        assert!(!argv.contains(&f.to_string()), "{f} on a builtin slot");
    }
    assert_eq!(argv, argv_old);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_missing_pinned_copy_never_falls_back_to_builtin() {
    let root = scratch("custom-missing");
    let tool = FakeTool::new(CUSTOM_FLAGS, false);
    let vm = pinned_vm(&root, "user_db", "linux");
    fs::write(
        format!("{root}/data/computer-specs/slots/vm-07/linux-corpus.json"),
        "{}",
    )
    .unwrap();
    let e = try_create(&root, vm.clone(), &tool).unwrap_err();
    assert_eq!(e.code.as_deref(), Some("computer_spec_snapshot_missing"));
    assert!(tool.runs().is_empty());
    let built = FakeTool::new(&[], false);
    try_create(&root, JsObject::new().with("id", "vm-07"), &built).unwrap();
    let (c, argv) = try_create(&root, vm, &tool).unwrap();
    assert!(argv.is_empty() && !c.created);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_kvm_linux_user_spec_passes_spec_file_without_non_linux_os() {
    let root = scratch("custom-kvm-linux");
    let tool = FakeTool::new(CUSTOM_FLAGS, false);
    let mut vm = pinned_vm(&root, "custom_spec", "linux");
    vm.set("runtime", JsObject::new().with("type", "kvm"));
    let (c, argv) = try_create(&root, vm, &tool).unwrap();
    assert!(c.kvm);
    assert_eq!(arg(&argv, "--os"), None);
    assert!(arg(&argv, "--spec-file").is_some());
    let _ = fs::remove_dir_all(&root);
}
