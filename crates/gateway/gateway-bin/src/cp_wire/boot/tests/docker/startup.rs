use super::*;

#[tokio::test]
async fn fresh_crag_debian13_docker_slot_pulls_missing_amd64_image() {
    let root = uniq_temp_dir("pull");
    let vm_id = "slot-pull";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let env = SlotEnv::empty().with("KIN_OS_REGISTRY", "cold-registry");
    let (slots, _) = build_local_slots(&root, env, &sock);
    let mut vm = crag_debian13_docker_vm(vm_id);
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["action"], "created", "{res}");
    assert_eq!(
        mock.pulls.lock().unwrap().as_slice(),
        &[
            "/images/create?fromImage=cold-registry%2Fkin-os-debian%3A13-baked&platform=linux%2Famd64"
        ]
    );
    assert_eq!(
        mock.created_bodies.lock().unwrap()[0]["Image"],
        "cold-registry/kin-os-debian:13-baked"
    );
    assert_eq!(mock.started_ids.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn fresh_local_crag_debian13_docker_slot_syncs_store_mounts_it_and_claude_shell_runs() {
    let root = uniq_temp_dir("fresh");
    let vm_id = "slot-fthomas";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);

    assert!(
        !root.join("store").exists(),
        "shared store must start absent to exercise auto-create"
    );
    let mut vm = crag_debian13_docker_vm(vm_id);
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["ok"], true, "boot failed: {res}");
    assert_eq!(res["action"], "created");

    let syncs = host.sync_calls.lock().unwrap().clone();
    assert_eq!(syncs.len(), 1);
    assert_eq!(syncs[0].store_dir, root.join("store"));
    assert!(syncs[0].src_override.is_none());
    assert!(syncs[0].create_if_missing);

    let bodies = mock.created_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let store_mount = find_mount(&bodies[0], "/opt/kin/store")
        .expect("crag-debian13 Docker slot must mount /opt/kin/store");
    assert_eq!(store_mount["Type"], "bind");
    assert_eq!(
        store_mount["Source"],
        root.join("store").to_string_lossy().as_ref()
    );
    assert_eq!(store_mount["ReadOnly"], true);

    let managed_mount = find_mount(&bodies[0], "/etc/claude-code/managed-settings.d")
        .expect("crag-debian13 Docker slot must mount managed-settings.d when present");
    assert_eq!(managed_mount["ReadOnly"], true);
    assert!(
        bodies[0]
            .pointer("/HostConfig/Tmpfs")
            .and_then(|t| t.get("/run/kin/bridge"))
            .is_some(),
        "crag-debian13 Docker slot must mount /run/kin/bridge tmpfs"
    );
    assert_eq!(mock.started_ids.lock().unwrap().len(), 1);

    let synced_claude = root.join("store").join("claude").join("current");
    let ok_launch = vm2_hostports::shell::panel_shell_launch(
        &synced_claude.to_string_lossy(),
        Some(
            &root
                .join("vms")
                .join(vm_id)
                .join("cli-home")
                .to_string_lossy(),
        ),
    )
    .unwrap();
    let ok_rc = root.join("ok.rc");
    std::fs::write(&ok_rc, &ok_launch.rc).unwrap();
    let ok_out = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "source '{}' >/dev/null 2>&1; claude --version",
            ok_rc.display()
        ))
        .env("HOME", root.join("vms").join(vm_id).join("cli-home"))
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "expected synced claude to succeed, stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok_out.stdout).contains("2.1.321 (Claude Code)"),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&ok_out.stdout)
    );

    let missing_claude = root.join("unmounted-store").join("claude").join("current");
    let bad_launch = vm2_hostports::shell::panel_shell_launch(
        &missing_claude.to_string_lossy(),
        Some(
            &root
                .join("vms")
                .join(vm_id)
                .join("cli-home")
                .to_string_lossy(),
        ),
    )
    .unwrap();
    let bad_rc = root.join("bad.rc");
    std::fs::write(&bad_rc, &bad_launch.rc).unwrap();
    let bad_out = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "source '{}' >/dev/null 2>&1; claude --version",
            bad_rc.display()
        ))
        .env("HOME", root.join("vms").join(vm_id).join("cli-home"))
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&bad_out.stderr).contains("原生 Claude Code 未安装，请同步客户端"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad_out.stderr)
    );

    let paths = vm2_slot::naming::slot_paths(
        &root.to_string_lossy(),
        vm_id,
        &from_serde(&vm),
        &SlotEnv::empty(),
    );
    std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
    std::fs::write(&paths.kernel_socket, b"").unwrap();
    let again = slots.start(&mut vm, false).await;
    assert_eq!(again["ok"], true, "idempotent start failed: {again}");
    assert_eq!(again["action"], "already-running");
    let rel = slots.reload(&mut vm).await;
    assert_eq!(rel["ok"], true, "reload failed: {rel}");
    assert_eq!(rel["action"], "reloaded");
    assert_eq!(
        mock.created_bodies.lock().unwrap().len(),
        1,
        "fresh crag-debian13 container must not be recreated on start/reload"
    );
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stopped_crag_debian13_docker_container_missing_store_mount_is_recreated_with_store_mount()
{
    let root = uniq_temp_dir("recreate");
    let vm_id = "slot-old";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let sock = root.join("d.sock");
    let cname = vm2_slot::naming::container_name(vm_id);
    let old_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut initial = HashMap::new();
    initial.insert(
        cname.clone(),
        json!({
            "Id": old_id,
            "Name": format!("/{cname}"),
            "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "Config": {
                "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                "Hostname": "21cf003wus-945ea0",
                "Labels": { "kin.vm.runtime": "docker" },
                "Env": []
            },
            "State": { "Running": false, "Restarting": false, "Pid": 0 },
            "HostConfig": {
                "NetworkMode": "kin-eg-px1",
                "RestartPolicy": { "Name": "unless-stopped" }
            },
            "Mounts": []
        }),
    );
    let mock = start_mock_boot_docker(&sock, initial);
    let denied = SlotEnv::empty().with("KIN_OS_REGISTRY", "denied-registry");
    let (slots, _) = build_local_slots(&root, denied, &sock);
    let mut vm = crag_debian13_docker_vm(vm_id);
    let failed = slots.start(&mut vm, true).await;
    assert_eq!(failed["code"], "slot_image_missing", "{failed}");
    let error = failed["error"].as_str().unwrap();
    assert!(
        error.contains("denied-registry/kin-os-debian:13-baked"),
        "{error}"
    );
    assert!(error.contains("registry access denied"), "{error}");
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let wrong = SlotEnv::empty().with("KIN_OS_REGISTRY", "wrong-arch");
    let (slots, _) = build_local_slots(&root, wrong, &sock);
    let mut vm = crag_debian13_docker_vm(vm_id);
    let refused = slots.start(&mut vm, true).await;
    assert_eq!(refused["code"], "slot_image_missing", "{refused}");
    assert_eq!(mock.pulls.lock().unwrap().len(), 2);
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

    let mut vm = crag_debian13_docker_vm(vm_id);
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["ok"], true, "boot failed: {res}");
    assert_eq!(res["action"], "created");
    assert_eq!(mock.pulls.lock().unwrap().len(), 2, "cached image");
    assert_eq!(
        mock.removed_ids.lock().unwrap().as_slice(),
        &[old_id.to_string()],
        "legacy container without /opt/kin/store must be removed"
    );
    let bodies = mock.created_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let store_mount = find_mount(&bodies[0], "/opt/kin/store")
        .expect("recreated container must mount /opt/kin/store");
    assert_eq!(store_mount["ReadOnly"], true);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn preserve_crag_syncs_store_from_installed_dir_without_overwriting_from_package_root() {
    let root = uniq_temp_dir("preserve");
    let vm_id = "slot-pres";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
    let installed_dir = kin_dir.join("crag-v2");
    std::fs::create_dir_all(&installed_dir).unwrap();
    let wrapper = kin_dir.join("kin-kernel");
    std::fs::write(
        &wrapper,
        vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        installed_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "cragVersion": "5.0.9",
            "capabilities": ["headless_claude_bridge_v1"]
        }))
        .unwrap(),
    )
    .unwrap();

    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);

    let mut vm = crag_debian13_docker_vm(vm_id);
    vm["kernel_installation"] = json!({ "kernel": "crag" });
    let res = slots.start_with(&mut vm, false, true).await;
    assert_eq!(res["ok"], true, "boot failed: {res}");
    assert_eq!(
        host.layout_calls.load(Ordering::SeqCst),
        0,
        "preserve_crag must skip layout()"
    );
    let syncs = host.sync_calls.lock().unwrap().clone();
    assert_eq!(
        syncs.len(),
        1,
        "preserve_crag must sync once from installed_dir and NOT overwrite from package_root"
    );
    assert_eq!(
        syncs[0].src_override.as_deref(),
        Some(installed_dir.as_path())
    );
    assert!(syncs[0].create_if_missing);
    assert!(syncs[0].allow_previous_claude);

    let bodies = mock.created_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(
        find_mount(&bodies[0], "/opt/kin/store").is_some(),
        "preserve_crag container must still mount /opt/kin/store:ro"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stopped_v3_crag_debian13_container_upgraded_to_v4_by_layout_is_recreated_with_store_mount()
{
    let root = uniq_temp_dir("v3-to-v4-recreate");
    let vm_id = "slot-v3-stopped";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let crag_dir = root
        .join("vms")
        .join(vm_id)
        .join("cli-home")
        .join(".kin")
        .join("crag-v2");
    std::fs::create_dir_all(&crag_dir).unwrap();
    std::fs::write(
        crag_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "capabilities": ["official_full"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let sock = root.join("d.sock");
    let cname = vm2_slot::naming::container_name(vm_id);
    let old_id = "abababababababababababababababababababababababababababababababab";
    let seccomp_json = vm2_slot::spec::SeccompProfile::CragV2.json();
    let seccomp_opt = format!(
        "seccomp={}",
        vm2_slot::jscompat_local::json::stringify(seccomp_json)
    );
    let mut initial = HashMap::new();
    initial.insert(
        cname.clone(),
        json!({
            "Id": old_id,
            "Name": format!("/{cname}"),
            "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "Config": {
                "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                "Hostname": "21cf003wus-945ea0",
                "Labels": { "kin.vm.runtime": "docker" },
                "Env": []
            },
            "State": { "Running": false, "Restarting": false, "Pid": 0 },
            "HostConfig": {
                "NetworkMode": "kin-eg-px1",
                "RestartPolicy": { "Name": "no" },
                "Init": true,
                "SecurityOpt": [seccomp_opt]
            },
            "Mounts": []
        }),
    );
    let mock = start_mock_boot_docker(&sock, initial);
    let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

    let mut vm = crag_debian13_docker_vm(vm_id);
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["ok"], true, "boot failed: {res}");
    assert_eq!(
        res["action"], "created",
        "stopped V3 container upgraded to V4 by layout() must be recreated, not started as-is"
    );
    assert_eq!(
        mock.removed_ids.lock().unwrap().as_slice(),
        &[old_id.to_string()],
        "legacy V3 stopped container must be removed after V4 upgrade"
    );
    let bodies = mock.created_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let store_mount = find_mount(&bodies[0], "/opt/kin/store")
        .expect("recreated V4 container must mount /opt/kin/store");
    assert_eq!(store_mount["ReadOnly"], true);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn active_crag_caps_prefers_kernel_installation_manifest_over_disk() {
    let root = uniq_temp_dir("caps-prec");
    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

    let vm_id_a = "slot-prec-legacy";
    seed_container_computer(&root, vm_id_a, "21cf003wus-945ea0");
    let home_a = root.join("vms").join(vm_id_a).join("cli-home");
    let kin_a = home_a.join(".kin");
    std::fs::create_dir_all(kin_a.join("crag-v2")).unwrap();
    let wrapper_a = kin_a.join("kin-kernel");
    std::fs::write(
        &wrapper_a,
        vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper_a, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        kin_a.join("crag-v2").join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "capabilities": ["headless_claude_bridge_v1", "native_multisession_v1"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut vm_a = crag_debian13_docker_vm(vm_id_a);
    vm_a["kernel_installation"] = json!({
        "kernel": "crag",
        "manifest": {
            "capabilities": ["official_full", "zero"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }
    });
    let rjs = from_serde(&slots.host.routing());
    let caps_a = slots.active_crag_caps(&from_serde(&vm_a), &rjs, &home_a);
    assert_eq!(
        caps_a.as_ref().map(to_serde),
        Some(json!(["official_full", "zero"])),
        "vm.kernel_installation.manifest.capabilities must override disk manifest"
    );
    let resolved_a = vm2_hostports::slothost::resolve_active_crag_claude(
        &root.to_string_lossy(),
        &vm_a,
        false,
        vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
        "x64",
        &SlotEnv::empty(),
    );
    assert!(!resolved_a.custom_os);
    let start_a = slots.start(&mut vm_a, false).await;
    assert_eq!(start_a["ok"], true, "boot failed: {start_a}");
    let body_a = mock.created_bodies.lock().unwrap()[0].clone();
    assert!(
        find_mount(&body_a, "/opt/kin/store").is_none(),
        "boot.rs must agree with slothost.rs and skip /opt/kin/store when kernel_installation.manifest omits headless_claude_bridge_v1"
    );
    let paths_a = vm2_slot::naming::slot_paths(
        &root.to_string_lossy(),
        vm_id_a,
        &from_serde(&vm_a),
        &SlotEnv::empty(),
    );
    std::fs::create_dir_all(Path::new(&paths_a.kernel_socket).parent().unwrap()).unwrap();
    std::fs::write(&paths_a.kernel_socket, b"").unwrap();
    let rel_a = slots.reload(&mut vm_a).await;
    assert_eq!(rel_a["ok"], true, "reload A failed: {rel_a}");
    assert_eq!(rel_a["action"], "reloaded");
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let vm_id_b = "slot-prec-v4";
    seed_container_computer(&root, vm_id_b, "21cf003wus-945ea1");
    let home_b = root.join("vms").join(vm_id_b).join("cli-home");
    let kin_b = home_b.join(".kin");
    std::fs::create_dir_all(kin_b.join("crag-v2")).unwrap();
    let wrapper_b = kin_b.join("kin-kernel");
    std::fs::write(
        &wrapper_b,
        vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper_b, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        kin_b.join("crag-v2").join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "capabilities": ["official_full"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut vm_b = crag_debian13_docker_vm(vm_id_b);
    vm_b["kernel_installation"] = json!({
        "kernel": "crag",
        "manifest": {
            "capabilities": ["headless_claude_bridge_v1", "native_multisession_v1"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }
    });
    let caps_b = slots.active_crag_caps(&from_serde(&vm_b), &rjs, &home_b);
    assert_eq!(
        caps_b.as_ref().map(to_serde),
        Some(json!([
            "headless_claude_bridge_v1",
            "native_multisession_v1"
        ])),
        "vm.kernel_installation.manifest.capabilities must override legacy disk manifest"
    );
    let resolved_b = vm2_hostports::slothost::resolve_active_crag_claude(
        &root.to_string_lossy(),
        &vm_b,
        false,
        vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
        "x64",
        &SlotEnv::empty(),
    );
    assert!(resolved_b.custom_os);
    let start_b = slots.start(&mut vm_b, false).await;
    assert_eq!(start_b["ok"], true, "boot failed: {start_b}");
    let body_b = mock.created_bodies.lock().unwrap()[1].clone();
    assert!(
        find_mount(&body_b, "/opt/kin/store").is_some(),
        "boot.rs must agree with slothost.rs and mount /opt/kin/store when kernel_installation.manifest has headless_claude_bridge_v1"
    );
    let paths_b = vm2_slot::naming::slot_paths(
        &root.to_string_lossy(),
        vm_id_b,
        &from_serde(&vm_b),
        &SlotEnv::empty(),
    );
    std::fs::create_dir_all(Path::new(&paths_b.kernel_socket).parent().unwrap()).unwrap();
    std::fs::write(&paths_b.kernel_socket, b"").unwrap();
    let rel_b = slots.reload(&mut vm_b).await;
    assert_eq!(rel_b["ok"], true, "reload B failed: {rel_b}");
    assert_eq!(rel_b["action"], "reloaded");
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let vm_id_c = "slot-prec-slot-disk";
    let home_c = root.join("vms").join(vm_id_c).join("cli-home");
    std::fs::create_dir_all(home_c.join(".kin").join("crag-v2")).unwrap();
    std::fs::write(
        home_c.join(".kin").join("crag-v2").join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "capabilities": ["official_full"]
        }))
        .unwrap(),
    )
    .unwrap();
    let pkg_v4 = root.join("share/crag/kernels/v2/amd64");
    std::fs::create_dir_all(&pkg_v4).unwrap();
    std::fs::write(
        pkg_v4.join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "capabilities": ["headless_claude_bridge_v1"],
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let vm_c = crag_debian13_docker_vm(vm_id_c);
    let caps_c = slots.active_crag_caps(&from_serde(&vm_c), &rjs, &home_c);
    assert_eq!(
        caps_c.as_ref().map(to_serde),
        Some(json!(["official_full"]))
    );
    let resolved_c = vm2_hostports::slothost::resolve_active_crag_claude(
        &root.to_string_lossy(),
        &vm_c,
        false,
        vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
        "x64",
        &SlotEnv::empty(),
    );
    assert!(!resolved_c.custom_os);
    assert!(!vm2_slot::spec::is_v4_custom_os_docker_slot(
        &from_serde(&vm_c),
        &rjs,
        caps_c.as_ref(),
        &SlotEnv::empty(),
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn preserve_crag_falls_back_from_corrupt_store_to_installed_dir_and_fails_closed_on_store_error()
 {
    let root = uniq_temp_dir("preserve-fallback");
    let vm_id = "slot-pres-fb";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
    let installed_dir = kin_dir.join("crag-v2");
    std::fs::create_dir_all(&installed_dir).unwrap();
    let wrapper = kin_dir.join("kin-kernel");
    std::fs::write(
        &wrapper,
        vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        installed_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "family": "crag",
            "version": "v2",
            "arch": "amd64",
            "cragVersion": "5.0.9",
            "capabilities": ["headless_claude_bridge_v1"]
        }))
        .unwrap(),
    )
    .unwrap();

    let bad_store_ver = root
        .join("store")
        .join("crag")
        .join("versions")
        .join("5.0.8");
    std::fs::create_dir_all(&bad_store_ver).unwrap();
    std::fs::write(bad_store_ver.join("manifest.json"), b"{}").unwrap();
    symlink(
        "versions/5.0.8",
        root.join("store").join("crag").join("current"),
    )
    .unwrap();
    let bad_store_canon = std::fs::canonicalize(&bad_store_ver).unwrap();

    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);
    host.fail_sync_for
        .lock()
        .unwrap()
        .push(bad_store_ver.clone());
    host.fail_sync_for.lock().unwrap().push(bad_store_canon);

    let mut vm = crag_debian13_docker_vm(vm_id);
    vm["kernel_installation"] = json!({ "kernel": "crag" });
    let res = slots.start_with(&mut vm, false, false).await;
    assert_eq!(
        res["ok"], true,
        "fallback to installed_dir must succeed: {res}"
    );
    let syncs = host.sync_calls.lock().unwrap().clone();
    assert_eq!(
        syncs.len(),
        2,
        "must try current_store_dir then fall back to installed_dir"
    );
    assert_eq!(
        syncs[1].src_override.as_deref(),
        Some(installed_dir.as_path())
    );

    let vm_id_fail = "slot-fail-closed";
    seed_container_computer(&root, vm_id_fail, "21cf003wus-945ea1");
    host.fail_all_sync.store(true, Ordering::SeqCst);
    let mut vm_fail = crag_debian13_docker_vm(vm_id_fail);
    let fail_res = slots.start(&mut vm_fail, false).await;
    assert_eq!(
        fail_res["ok"], false,
        "broken store sync must fail closed: {fail_res}"
    );
    assert_eq!(fail_res["code"], "crag_v2_store_claude_sync_failed");
    assert_eq!(
        mock.created_bodies.lock().unwrap().len(),
        1,
        "failed crag-debian13 Docker slot must not create a container without /opt/kin/store"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn crag_debian13_with_explicit_legacy_caps_does_not_recreate_loop() {
    let root = uniq_temp_dir("legacy-caps");
    let vm_id = "slot-legacy-caps";
    seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
    let sock = root.join("d.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);
    *host.layout_caps.lock().unwrap() = Some(json!(["official_full"]));

    let mut vm = crag_debian13_docker_vm(vm_id);
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["ok"], true, "boot failed: {res}");
    let bodies = mock.created_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(
        find_mount(&bodies[0], "/opt/kin/store").is_none(),
        "explicit non-V4 caps must not mount /opt/kin/store"
    );

    let paths = vm2_slot::naming::slot_paths(
        &root.to_string_lossy(),
        vm_id,
        &from_serde(&vm),
        &SlotEnv::empty(),
    );
    std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
    std::fs::write(&paths.kernel_socket, b"").unwrap();
    let rel = slots.reload(&mut vm).await;
    assert_eq!(rel["ok"], true, "reload failed: {rel}");
    assert_eq!(rel["action"], "reloaded");
    assert_eq!(
        mock.created_bodies.lock().unwrap().len(),
        1,
        "reload must not recreate loop on explicit non-V4 caps"
    );
    assert!(mock.removed_ids.lock().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn start_writes_kernel_json_after_prepare_start_rebuilds_legacy_slot() {
    struct RebuildTool;
    impl ComputerTool for RebuildTool {
        fn bin(&self) -> String {
            "/fake/oss-kin-computer".into()
        }
        fn exists(&self) -> bool {
            true
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            Some(
                [
                    "--runtime",
                    "--vm-id",
                    "--out",
                    "--os",
                    "--algorithm",
                    "--tz",
                    "--locale",
                    "--theme",
                    "--telemetry",
                    "--cpu-vendor",
                    "--os-family",
                    "--username",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
            )
        }
        fn capabilities(&self) -> Option<Value> {
            Some(json!({
                "schema_version": 1,
                "builtin_backup_enabled": false,
                "builtin_counts": { "linux": 0, "macos": 0, "windows": 0 }
            }))
        }
        fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            let out_i = argv.iter().position(|a| a == "--out").unwrap() + 1;
            let out = Path::new(&argv[out_i]);
            let etc = out.join("system/etc");
            let hw = out.join("system/hardware");
            let dmi = out.join("system/dmi/id");
            std::fs::create_dir_all(&etc).unwrap();
            std::fs::create_dir_all(&hw).unwrap();
            std::fs::create_dir_all(&dmi).unwrap();
            std::fs::write(etc.join("hostname"), "rebuilt-aligned-host\n").unwrap();
            std::fs::write(etc.join("machine-id"), "0123456789abcdef0123456789abcdef\n").unwrap();
            std::fs::write(hw.join("mac"), "02:42:ac:11:00:99\n").unwrap();
            std::fs::write(dmi.join("chassis_type"), "3\n").unwrap();
            let uuid = dmi.join("product_uuid");
            std::fs::write(&uuid, "11111111-2222-4333-8444-555555555555\n").unwrap();
            std::fs::set_permissions(&uuid, std::fs::Permissions::from_mode(0o400)).unwrap();
            std::fs::write(
                    out.join("identity.json"),
                    r#"{"hostname":"rebuilt-aligned-host","machine_id":"0123456789abcdef0123456789abcdef","username":"fthomas10","target_guest_os":"linux"}"#,
                )
                .unwrap();
            std::fs::write(
                    out.join("slot-machine-profile.json"),
                    r#"{"os_family":"linux","arch":"x64","hostname":"rebuilt-aligned-host","display_hostname":"rebuilt-aligned-host","username":"fthomas10","machine_home":"/home/fthomas10","hardware":{"product_name":"AlignedBox"}}"#,
                )
                .unwrap();
            Ok(())
        }
    }

    let root = uniq_temp_dir("start-rebuild-kernel-json");
    let sock = root.join("docker.sock");
    let mock = start_mock_boot_docker(&sock, HashMap::new());
    let (mut slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);
    slots.identity = Arc::new(SlotIdentity::new(
        root.to_string_lossy().to_string(),
        Arc::new(RebuildTool),
        Arc::new(SystemRandom),
        SlotEnv::empty(),
        Arc::new(FixedPepper("test-pepper".into())),
        Arc::new(FixedClock(1_700_000_000_000)),
    ));
    let vm_id = "slot-legacy-kjson";
    // Seed legacy computer dir (NO slot-machine-profile.json) + wrap kernel so boot proceeds.
    seed_container_computer(&root, vm_id, "legacy-stale-host");
    let kin_dir = root.join("vms").join(vm_id).join("cli-home/.kin");
    std::fs::create_dir_all(&kin_dir).unwrap();
    std::fs::write(kin_dir.join("kin-kernel"), "#!/bin/sh\n").unwrap();

    let mut vm = json!({
        "id": vm_id,
        "kernel": "ubuntu-24.04",
        "runtime_type": "docker",
        "dataplane": "wrap",
        "computer_os": "linux",
        "target_computer_os": "linux",
        "proxy_required": false,
        "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 },
        "machine_profile": {
            "schema": "kin-slot-machine-profile/1",
            "os_family": "linux",
            "platform": "linux",
            "platform_raw": "linux",
            "hostname": "legacy-stale-host",
            "username": "fthomas10",
            "machine_home": "/home/fthomas10"
        },
        "fingerprint": {
            "username": "fthomas10",
            "hostname": "legacy-stale-host",
            "guest_uid": 1000,
            "guest_gid": 1000
        }
    });
    let res = slots.start(&mut vm, false).await;
    assert_eq!(res["ok"], true, "start response: {res}");
    let kjson: Value = serde_json::from_slice(
        &std::fs::read(root.join("vms").join(vm_id).join("run/kernel.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        kjson
            .pointer("/machine_profile/hostname")
            .and_then(Value::as_str),
        Some("rebuilt-aligned-host"),
        "run/kernel.json must reflect post-prepare_start rebuilt hostname, not pre-rebuild stale hostname: {kjson}"
    );
    assert_eq!(
        kjson
            .pointer("/telemetry/identity/hostname")
            .and_then(Value::as_str),
        Some("rebuilt-aligned-host")
    );
    mock.task.abort();
    let _ = std::fs::set_permissions(
        root.join("vms")
            .join(vm_id)
            .join("kvm/fingerprint/system/dmi/id/product_uuid"),
        std::fs::Permissions::from_mode(0o600),
    );
    let _ = std::fs::remove_dir_all(&root);
}
