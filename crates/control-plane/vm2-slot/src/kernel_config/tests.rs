use super::*;

#[test]
fn docker_and_kvm_use_mounted_home_unless_host_supplies_bins() {
    let env = SlotEnv::default();
    let mut ctx = KernelCtx {
        project_root: "",
        env: &env,
        routing_file: None,
        model_policy_models: None,
        process_arch: "x64",
        dev_kvm: false,
        vhost_vsock_usable: false,
        crag_claude_version: "",
        host: HostShape::default(),
        privilege: Privilege {
            root: false,
            gid: 0,
        },
    };
    let resolve = |vm: &JsValue, ctx: &KernelCtx<'_>| {
        resolve_slot_claude(
            vm,
            &JsValue::Null,
            ctx,
            "",
            None,
            &ModeOpts::default(),
            None,
            None,
        )
        .bin
    };
    let default_vm = jsjson::parse(r#"{"runtime_type":"docker","dataplane":"wrap"}"#).unwrap();
    let custom_vm = jsjson::parse(
        r#"{"runtime_type":"docker","dataplane":"wrap","fingerprint":{"username":"demo_user"}}"#,
    )
    .unwrap();
    assert_eq!(resolve(&default_vm, &ctx), "/home/kincli/.kin/cli-node");
    assert_eq!(resolve(&custom_vm, &ctx), "/home/demo_user/.kin/cli-node");

    let cc_vm = jsjson::parse(
        r#"{"runtime_type":"docker","dataplane":"cc","fingerprint":{"username":"demo_user"}}"#,
    )
    .unwrap();
    assert_eq!(resolve(&cc_vm, &ctx), "/home/demo_user/.kin/cc-node");

    let kvm = |dataplane: &str, fingerprint: &str| {
        jsjson::parse(&format!(
            r#"{{"runtime_type":"kvm","kernel":"ubuntu-24.04","target_computer_os":"macos","dataplane":"{dataplane}","fingerprint":{fingerprint}}}"#
        ))
        .unwrap()
    };
    let persona = r#"{"username":"demo_user","kvm_custom_user":true}"#;
    let kvm_custom = kvm("wrap", persona);
    assert_eq!(resolve(&kvm_custom, &ctx), "/home/demo_user/.kin/cli-node");
    assert_eq!(
        resolve(&kvm("cc", persona), &ctx),
        "/home/demo_user/.kin/cc-node"
    );
    for fingerprint in ["{}", r#"{"username":"demo_user"}"#] {
        assert_eq!(
            resolve(&kvm("wrap", fingerprint), &ctx),
            "/home/kincli/.kin/cli-node"
        );
    }

    ctx.host.bins = Some((
        "/opt/kin-live/cli-node".into(),
        "/opt/kin-live/cc-node".into(),
    ));
    assert_eq!(resolve(&custom_vm, &ctx), "/opt/kin-live/cli-node");
    assert_eq!(resolve(&kvm_custom, &ctx), "/opt/kin-live/cli-node");
}

fn darwin_profile() -> JsObject {
    crate::machine_profile::derive_slot_machine_profile(&crate::machine_profile::ProfileInput {
        fallback_seed: "vm-07".into(),
        os_family: "darwin".into(),
        ..Default::default()
    })
}

fn plan_for(vm: &JsValue, baked_kernel: bool) -> JsObject {
    kernel_plan_for(vm, baked_kernel).config
}

fn kernel_plan_for(vm: &JsValue, baked_kernel: bool) -> KernelPlan {
    let env = SlotEnv::default();
    let ctx = KernelCtx {
        project_root: "/nonexistent-vm2-kernel-config",
        env: &env,
        routing_file: None,
        model_policy_models: None,
        process_arch: "x64",
        dev_kvm: false,
        vhost_vsock_usable: false,
        crag_claude_version: "",
        host: HostShape {
            baked_kernel,
            ..HostShape::default()
        },
        privilege: Privilege {
            root: false,
            gid: 0,
        },
    };
    let opts = KernelOpts {
        routing: Some(JsValue::Object(JsObject::new())),
        ..KernelOpts::default()
    };
    plan_kernel_config(&ctx, vm, vm, &JsObject::new(), "tok", &opts)
}

fn slot(extra: &[(&str, JsValue)]) -> JsValue {
    let mut o = JsObject::new()
        .with("id", "vm-07")
        .with("dataplane", "wrap")
        .with("machine_profile", darwin_profile())
        .with(
            "seed_policy",
            JsObject::new().with("telemetry_disabled", false),
        );
    for (k, v) in extra {
        o.set(*k, v.clone());
    }
    JsValue::Object(o)
}

#[test]
fn wrap_slot_with_a_computer_system_emits_profile_before_capabilities() {
    let c = plan_for(&slot(&[("target_computer_os", "macos".into())]), false);
    let mp = c.get("machine_profile").expect("machine_profile");
    assert_eq!(mp.get("os_family"), Some(&JsValue::from("darwin")));
    let id = c
        .get("telemetry")
        .and_then(|t| t.get("identity"))
        .expect("telemetry.identity");
    assert_eq!(id.get("platform"), Some(&JsValue::from("macos")));
    assert_eq!(id.get("platform_raw"), Some(&JsValue::from("darwin")));

    let legacy = plan_for(&slot(&[]), false);
    assert!(legacy.get("machine_profile").is_none());
    assert!(
        legacy
            .get("telemetry")
            .and_then(|t| t.get("identity"))
            .is_none()
    );
}

#[test]
fn baked_kvm_crag_slot_keeps_the_profile_identity() {
    let crag = |extra: &[(&str, JsValue)]| {
        let mut all: Vec<(&str, JsValue)> = vec![
            ("dataplane", "crag".into()),
            ("crag_kernel_version", "v2".into()),
            ("runtime", JsObject::new().with("type", "kvm").into()),
        ];
        all.extend(extra.iter().cloned());
        slot(&all)
    };
    let c = plan_for(&crag(&[("computer_os", "macos".into())]), true);
    let id = c
        .get("telemetry")
        .and_then(|t| t.get("identity"))
        .expect("telemetry.identity");
    assert_eq!(id.get("platform_raw"), Some(&JsValue::from("darwin")));
    assert!(c.get("machine_profile").is_some());

    let switch = |on: bool| {
        let policy = JsObject::new().with("telemetry_disabled", !on);
        ("seed_policy", JsValue::from(policy))
    };
    let bare = |extra: &[(&str, JsValue)]| {
        let mut all = vec![("machine_profile", JsValue::Null)];
        all.extend(extra.iter().cloned());
        crag(&all)
    };
    let telemetry = |vm: &JsValue, baked: bool| {
        let c = plan_for(vm, baked);
        c.get("telemetry").cloned().expect("telemetry")
    };

    let on = telemetry(&bare(&[switch(true)]), true);
    assert_eq!(on.get("enabled"), Some(&JsValue::Bool(true)));
    assert!(on.get("identity").is_none());
    assert!(on.get("dmi_dir").is_none());
    let off = telemetry(&bare(&[switch(false)]), true);
    assert!(off.get("enabled").is_none());

    let erofs = bare(&[switch(true), ("kernel", "crag-debian13".into())]);
    assert!(telemetry(&erofs, true).get("enabled").is_none());

    let local = telemetry(&bare(&[switch(true)]), false);
    assert!(local.get("identity").is_some());

    let kind = |vm: &JsValue, baked: bool| kernel_plan_for(vm, baked).guest_identity;
    assert_eq!(kind(&bare(&[]), true), GuestIdentity::PushedKernel);
    assert_eq!(kind(&erofs, true), GuestIdentity::SharedStoreKernel);
    assert_eq!(
        kind(&crag(&[("computer_os", "macos".into())]), true),
        GuestIdentity::NotUsed
    );
    assert_eq!(kind(&bare(&[]), false), GuestIdentity::NotUsed);
}
