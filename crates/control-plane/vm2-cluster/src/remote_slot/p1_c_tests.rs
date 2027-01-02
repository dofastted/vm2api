use super::*;

#[cfg(target_os = "linux")]
#[test]
fn legacy_delete_fences_queued_unversioned_prepare_before_g2() {
    let root = std::env::temp_dir().join(format!("slot-legacy-{}", std::process::id()));
    let slot = root.join("vm");
    let dir = slot.to_str().unwrap();
    let lock = remote_slot_lock_path(dir, "vm");
    let run = |script: &str| {
        std::process::Command::new("sh")
            .args(["-c", script])
            .output()
            .unwrap()
    };
    let legacy = crate::js::to_js(&json!({"id":"vm", "node_id":"node"}));
    let generation = crate::node_boot::vm_slot_generation(&legacy);
    assert!(generation.is_none());
    let queued = crate::node_files::prepare_remote_dir_script(dir, None, generation.as_deref());
    let remove = remove_slot_dir_script(dir, "vm", generation.as_deref());
    assert!(run(&queued).status.success());
    assert!(run(&remove).status.success());
    for script in [queued, build_prepare_remote_dir_script(dir, &lock, "")] {
        let result = run(&script);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("MARKER_RETIRED"));
        assert!(!slot.exists());
    }
    assert!(
        run(&crate::node_files::prepare_remote_dir_script(
            dir,
            None,
            Some("G2")
        ))
        .status
        .success()
    );
    assert!(!run(&remove).status.success());
    assert_eq!(
        std::fs::read_to_string(slot.join(REMOTE_SLOT_GEN_FILE)).unwrap(),
        "G2\n"
    );
    assert!(
        run(&remove_slot_dir_script(dir, "vm", Some("G2")))
            .status
            .success()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn stale_prepare_cannot_resurrect_retired_generation_in_recreation_gap() {
    let root = std::env::temp_dir().join(format!("slot-retire-{}", std::process::id()));
    let slot = root.join("vm");
    let dir = slot.to_str().unwrap();
    let lock = remote_slot_lock_path(dir, "vm");
    let run = |script: &str| {
        std::process::Command::new("sh")
            .args(["-c", script])
            .output()
            .unwrap()
    };
    let prepare =
        |generation| crate::node_files::prepare_remote_dir_script(dir, None, Some(generation));
    let stale = prepare("G1");
    assert!(run(&stale).status.success());
    assert!(
        run(&remove_slot_dir_script(dir, "vm", Some("G1")))
            .status
            .success()
    );
    assert!(!run(&stale).status.success());
    assert!(!slot.exists());
    let second = prepare("G2");
    assert!(run(&second).status.success());
    assert_eq!(
        std::fs::read_to_string(slot.join(REMOTE_SLOT_GEN_FILE)).unwrap(),
        "G2\n"
    );
    let cleanup = build_atomic_b4_dir_cleanup_script(dir, &lock, None, Some("G2"), None);
    assert!(run(&cleanup).status.success());
    assert!(!run(&stale).status.success());
    assert!(!run(&second).status.success());
    assert!(!slot.exists());
    assert!(run(&prepare("G3")).status.success());
    std::fs::remove_dir_all(root).unwrap();
}

mod identity {
    use super::*;

    #[test]
    fn p1_c_verify_deferred_remote_identity_refuses_reused_or_unverifiable_containers() {
        let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();

        let ok_inspected = json!({
            "Id": "ctr-old-1",
            "Created": "2026-01-01T11:00:00Z",
        });
        assert!(
            verify_deferred_remote_identity(&ok_inspected, Some("ctr-old-1"), Some(arch_ms))
                .is_ok()
        );

        let reused_cid = json!({
            "Id": "ctr-new-reused",
            "Created": "2026-01-01T11:00:00Z",
        });
        let err = verify_deferred_remote_identity(&reused_cid, Some("ctr-old-1"), Some(arch_ms))
            .unwrap_err();
        assert_eq!(err.code, "remote_slot_reused_generation_mismatch");

        let newer = json!({
            "Id": "ctr-old-1",
            "Created": "2026-01-01T12:05:00Z",
        });
        let err = verify_deferred_remote_identity(&newer, None, Some(arch_ms)).unwrap_err();
        assert_eq!(err.code, "remote_slot_created_after_archive");

        let err = verify_deferred_remote_identity(&ok_inspected, None, None).unwrap_err();
        assert_eq!(err.code, "remote_slot_identity_unverifiable");

        let tmp = std::env::temp_dir().join(format!(
            "vm2-b4-script-r7-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let slot_dir = tmp.join("vm-b4-r7");
        let lock_path = remote_slot_lock_path(slot_dir.to_str().unwrap(), "vm-b4-r7");

        let docker_err = tmp.join("fake-docker-err");
        let docker_sock_enoent = tmp.join("fake-docker-sock-enoent");
        let docker_ctx_not_found = tmp.join("fake-docker-ctx-not-found");
        let docker_prefix_2 = tmp.join("fake-docker-prefix-2");
        let docker_prefix_egress = tmp.join("fake-docker-prefix-egress");
        let docker_absent = tmp.join("fake-docker-absent");
        std::fs::write(
            &docker_err,
            "#!/bin/sh\necho 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_sock_enoent,
            "#!/bin/sh\necho 'dial unix /var/run/docker.sock: connect: no such file or directory' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_ctx_not_found,
            "#!/bin/sh\necho 'context not found' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_prefix_2,
            "#!/bin/sh\necho 'Error: No such object: kin-vm-b4-r72' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_prefix_egress,
            "#!/bin/sh\necho 'Error response from daemon: No such container: kin-vm-b4-r7-egress' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::write(
            &docker_absent,
            "#!/bin/sh\necho 'Error: No such object: kin-vm-b4-r7' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [
                &docker_err,
                &docker_sock_enoent,
                &docker_ctx_not_found,
                &docker_prefix_2,
                &docker_prefix_egress,
                &docker_absent,
            ] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        for script in [
            build_prepare_remote_dir_script(slot_dir.to_str().unwrap(), &lock_path, "gen-1"),
            build_prepare_remote_dir_script(slot_dir.to_str().unwrap(), &lock_path, ""),
            build_verify_remote_dir_generation_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("gen-1"),
            ),
            build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("kin-vm-b4-r7"),
                Some("gen-1"),
                None,
            ),
            build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                None,
                Some("gen-1"),
                None,
            ),
        ] {
            let syn = std::process::Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(
                syn.status.success(),
                "remote_slot.rs generated invalid POSIX sh: {}",
                String::from_utf8_lossy(&syn.stderr)
            );
        }

        std::fs::create_dir_all(&slot_dir).unwrap();
        let script_no_marker = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            Some("kin-vm-b4-r7"),
            Some("gen-creator-1"),
            Some(docker_absent.to_str().unwrap()),
        );
        let out_nm = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_nm.stdout))
                .unwrap_err()
                .code,
            "remote_dir_marker_missing"
        );
        assert!(slot_dir.exists(), "dir without marker must NOT be deleted");

        let prep_script = build_prepare_remote_dir_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            "gen-creator-1",
        );
        let prep_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&prep_script)
            .output()
            .unwrap();
        assert!(
            prep_out.status.success(),
            "prepare script failed: {}",
            String::from_utf8_lossy(&prep_out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(slot_dir.join(REMOTE_SLOT_GEN_FILE))
                .unwrap()
                .trim(),
            "gen-creator-1"
        );

        let mut locker = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "exec 9>{}; flock -x 9; echo LOCKED_READY; exec sleep 10",
                shell_quote(&lock_path)
            ))
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(locker.stdout.take().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            assert!(line.contains("LOCKED_READY"), "locker ready line: {line}");
        }
        let out_locked = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        let _ = locker.kill();
        let _ = locker.wait();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_locked.stdout))
                .unwrap_err()
                .code,
            "remote_dir_cleanup_locked"
        );
        assert!(slot_dir.exists(), "locked dir must NOT be deleted");

        for fake_docker in [
            &docker_err,
            &docker_sock_enoent,
            &docker_ctx_not_found,
            &docker_prefix_2,
            &docker_prefix_egress,
        ] {
            let script_docker_err = build_atomic_b4_dir_cleanup_script(
                slot_dir.to_str().unwrap(),
                &lock_path,
                Some("kin-vm-b4-r7"),
                Some("gen-creator-1"),
                Some(fake_docker.to_str().unwrap()),
            );
            let out_derr = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script_docker_err)
                .output()
                .unwrap();
            assert_eq!(
                parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_derr.stdout))
                    .unwrap_err()
                    .code,
                "remote_docker_inspect_failed",
                "fake docker {} must defer fail-closed",
                fake_docker.display()
            );
            assert!(
                slot_dir.exists(),
                "dir must NOT be deleted when docker inspect fails ({})",
                fake_docker.display()
            );
        }

        let script_mismatch = build_atomic_b4_dir_cleanup_script(
            slot_dir.to_str().unwrap(),
            &lock_path,
            Some("kin-vm-b4-r7"),
            Some("gen-old-archived"),
            Some(docker_absent.to_str().unwrap()),
        );
        let out_mm = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_mismatch)
            .output()
            .unwrap();
        assert_eq!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_mm.stdout))
                .unwrap_err()
                .code,
            "remote_dir_marker_mismatch"
        );
        assert!(slot_dir.exists(), "mismatched generation dir must remain");

        let out_ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script_no_marker)
            .output()
            .unwrap();
        assert!(
            parse_atomic_b4_dir_cleanup_outcome(&String::from_utf8_lossy(&out_ok.stdout)).unwrap(),
            "verified matching creator generation must be removed atomically"
        );
        assert!(!slot_dir.exists(), "verified dir must be removed");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[tokio::test]
async fn p1_4_b4_partial_retry_persists_network_before_container_remove_and_retries_network_when_absent()
 {
    use parking_lot::Mutex as SyncMutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeB4Backend {
        container_present: AtomicBool,
        fail_network_release: AtomicBool,
        return_blocked_in_use: AtomicBool,
        generation_mismatch: AtomicBool,
        dir_absent: AtomicBool,
        live_network_id: SyncMutex<String>,
        persisted_network: SyncMutex<Option<PendingRemoteNetwork>>,
        events: SyncMutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl DeferredRemoteBackend for FakeB4Backend {
        async fn inspect_container(&self, _name: &str) -> ClusterResult<Option<Value>> {
            if self.container_present.load(Ordering::Acquire) {
                Ok(Some(json!({
                    "Id": "ctr-b4-orig",
                    "Created": "2026-01-01T11:00:00Z",
                    "HostConfig": { "NetworkMode": "kin-vm-b4-net" }
                })))
            } else {
                Ok(None)
            }
        }
        async fn inspect_network(&self, id_or_name: &str) -> ClusterResult<Option<Value>> {
            let cur_id = self.live_network_id.lock().clone();
            if id_or_name == "kin-vm-b4-net" || id_or_name == cur_id {
                Ok(Some(json!({
                    "Id": cur_id,
                    "Name": "kin-vm-b4-net",
                    "Labels": { "kin.egress.vm": "vm-b4-net-retry" }
                })))
            } else {
                Ok(None)
            }
        }
        async fn verify_remote_slot_dir_generation(
            &self,
            vm_id: &str,
            _expected_generation: Option<&str>,
        ) -> ClusterResult<RemoteDirGenerationCheck> {
            self.events.lock().push(format!("verify_gen:{vm_id}"));
            if self.generation_mismatch.load(Ordering::Acquire) {
                return Err(ClusterError::new(
                    409,
                    "remote_dir_marker_mismatch",
                    "simulated mismatched generation",
                ));
            }
            if self.dir_absent.load(Ordering::Acquire) {
                return Ok(RemoteDirGenerationCheck::Absent);
            }
            Ok(RemoteDirGenerationCheck::Matched)
        }
        async fn remove_container_by_id(&self, live_cid: &str) -> ClusterResult<()> {
            self.events
                .lock()
                .push(format!("remove_container:{live_cid}"));
            self.container_present.store(false, Ordering::Release);
            Ok(())
        }
        async fn release_remote_egress_verified(
            &self,
            _vm_id: &str,
            network: &PendingRemoteNetwork,
        ) -> ClusterResult<Value> {
            self.events
                .lock()
                .push(format!("release_network:{}", network.id));
            let cur_id = self.live_network_id.lock().clone();
            if cur_id != network.id {
                return Ok(json!({
                    "released": false,
                    "absent": true,
                    "network_id": network.id
                }));
            }
            if self.return_blocked_in_use.load(Ordering::Acquire) {
                return Ok(json!({
                    "released": false,
                    "reason": "in_use",
                    "shared": false,
                    "network_id": network.id
                }));
            }
            if self.fail_network_release.load(Ordering::Acquire) {
                return Err(ClusterError::new(
                    502,
                    "docker_network_remove_failed",
                    "simulated transient network removal error",
                ));
            }
            self.events
                .lock()
                .push(format!("removed_network_by_id:{}", network.id));
            Ok(json!({ "released": true, "network": network.name, "network_id": network.id }))
        }
        async fn remove_remote_slot_dir_if_verified(
            &self,
            vm_id: &str,
            _expected_generation: Option<&str>,
        ) -> ClusterResult<bool> {
            self.events.lock().push(format!("remove_dir:{vm_id}"));
            Ok(true)
        }
        async fn persist_pending_network(
            &self,
            network: &PendingRemoteNetwork,
        ) -> ClusterResult<()> {
            self.events
                .lock()
                .push(format!("persist_network:{}:{}", network.id, network.name));
            *self.persisted_network.lock() = Some(network.clone());
            Ok(())
        }
        fn drop_slot_relays(&self, vm_id: &str) {
            self.events.lock().push(format!("drop_relays:{vm_id}"));
        }
    }

    let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();
    let backend = FakeB4Backend {
        container_present: AtomicBool::new(true),
        fail_network_release: AtomicBool::new(true),
        return_blocked_in_use: AtomicBool::new(false),
        generation_mismatch: AtomicBool::new(true),
        dir_absent: AtomicBool::new(false),
        live_network_id: SyncMutex::new("net-id-orig-111".into()),
        persisted_network: SyncMutex::new(None),
        events: SyncMutex::new(Vec::new()),
    };

    let r0 = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        Some("ctr-b4-orig"),
        Some("gen-b4-1"),
        Some(arch_ms),
        None,
    )
    .await;
    assert_eq!(r0["ok"], json!(false));
    assert_eq!(r0["code"], json!("remote_dir_marker_mismatch"));
    assert!(
        backend.container_present.load(Ordering::Acquire),
        "P1-3: container must NOT be removed when generation verification fails"
    );
    assert_eq!(
        *backend.events.lock(),
        vec!["verify_gen:vm-b4-net-retry"],
        "P1-3: zero destructive actions allowed before generation verification"
    );

    backend.generation_mismatch.store(false, Ordering::Release);
    backend.dir_absent.store(true, Ordering::Release);
    backend.events.lock().clear();
    let r0b = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        None,
        Some("gen-b4-1"),
        Some(arch_ms),
        None,
    )
    .await;
    assert_eq!(r0b["ok"], json!(false));
    assert_eq!(
        r0b["code"],
        json!("remote_slot_live_container_dir_absent_unverifiable")
    );
    assert!(
        backend.container_present.load(Ordering::Acquire),
        "P1-2: live container with ABSENT dir and no archived container ID must NOT be removed"
    );
    backend.dir_absent.store(false, Ordering::Release);

    backend.events.lock().clear();
    let r1 = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        Some("ctr-b4-orig"),
        Some("gen-b4-1"),
        Some(arch_ms),
        None,
    )
    .await;
    assert_eq!(
        r1["ok"],
        json!(false),
        "attempt 1 must fail on network error"
    );
    assert!(
        !backend.container_present.load(Ordering::Acquire),
        "container was already removed on attempt 1"
    );
    let persisted = backend.persisted_network.lock().clone().unwrap();
    assert_eq!(persisted.id, "net-id-orig-111");
    assert_eq!(persisted.name, "kin-vm-b4-net");
    assert_eq!(persisted.owner_vm_id.as_deref(), Some("vm-b4-net-retry"));
    assert!(!persisted.shared);
    let ev1 = backend.events.lock().clone();
    let pos_gen = ev1
        .iter()
        .position(|e| e == "verify_gen:vm-b4-net-retry")
        .unwrap();
    let pos_persist = ev1
        .iter()
        .position(|e| e == "persist_network:net-id-orig-111:kin-vm-b4-net")
        .unwrap();
    let pos_rm_ctr = ev1
        .iter()
        .position(|e| e == "remove_container:ctr-b4-orig")
        .unwrap();
    assert!(
        pos_gen < pos_persist && pos_persist < pos_rm_ctr,
        "verify_gen < persist_network < remove_container required: {ev1:?}"
    );

    backend.events.lock().clear();
    backend.return_blocked_in_use.store(true, Ordering::Release);
    let r2a = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        Some("ctr-b4-orig"),
        Some("gen-b4-1"),
        Some(arch_ms),
        Some(&persisted),
    )
    .await;
    assert_eq!(
        r2a["ok"],
        json!(false),
        "P1-4: blocked in_use release must NOT report ok or clear B4: {r2a:?}"
    );
    assert_eq!(r2a["code"], json!("remote_network_release_blocked"));
    backend
        .return_blocked_in_use
        .store(false, Ordering::Release);

    backend.events.lock().clear();
    backend.fail_network_release.store(false, Ordering::Release);
    *backend.live_network_id.lock() = "net-id-replacement-999".into();
    let r2b = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        Some("ctr-b4-orig"),
        Some("gen-b4-1"),
        Some(arch_ms),
        Some(&persisted),
    )
    .await;
    assert_eq!(r2b["ok"], json!(true));
    let ev2b = backend.events.lock().clone();
    assert!(
        !ev2b.iter().any(|e| e.starts_with("removed_network_by_id:")),
        "P1-4: same-name replacement network with different ID must NOT be deleted: {ev2b:?}"
    );

    backend.events.lock().clear();
    *backend.live_network_id.lock() = "net-id-orig-111".into();
    let r3 = destroy_deferred_remote_slot_with_backend(
        &backend,
        "vm-b4-net-retry",
        Some("ctr-b4-orig"),
        Some("gen-b4-1"),
        Some(arch_ms),
        Some(&persisted),
    )
    .await;
    assert_eq!(
        r3["ok"],
        json!(true),
        "attempt 3 should confirm teardown: {r3:?}"
    );
    assert_eq!(r3["teardownConfirmed"], json!(true));
    let ev3 = backend.events.lock().clone();
    assert_eq!(
        ev3,
        vec![
            "verify_gen:vm-b4-net-retry",
            "release_network:net-id-orig-111",
            "removed_network_by_id:net-id-orig-111",
            "remove_dir:vm-b4-net-retry",
            "drop_relays:vm-b4-net-retry",
        ]
    );

    assert_eq!(
        PendingRemoteNetwork::from_json(&json!("kin-vm-b4-net"))
            .unwrap_err()
            .code,
        "remote_network_identity_unverifiable"
    );
}

#[tokio::test]
async fn p1_3_and_p1_5_real_engine_strict_delete_403_409_cross_owner_and_immutable_helper_id() {
    use parking_lot::Mutex as SyncMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use vm2_slot::docker_engine::{Engine, UnixConnector};

    let conflict_err = build_verified_pending_network(
        "slot-A",
        "kin-slot-b-net",
        &json!({
            "Id": "net-b-1",
            "Name": "kin-slot-b-net",
            "Labels": { "kin.egress.vm": "slot-B" }
        }),
    )
    .unwrap_err();
    assert_eq!(conflict_err.code, "remote_network_owner_mismatch");

    for bad_labels in [json!({}), json!({ "kin.egress.vm": "   " })] {
        struct MissingLabelBackend {
            labels: Value,
            destructive_calls: SyncMutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl DeferredRemoteBackend for MissingLabelBackend {
            async fn inspect_container(&self, _name: &str) -> ClusterResult<Option<Value>> {
                Ok(Some(json!({
                    "Id": "ctr-slot-a-1",
                    "Created": "2026-01-01T11:00:00Z",
                    "HostConfig": { "NetworkMode": "kin-slot-A-net" }
                })))
            }
            async fn inspect_network(&self, _id_or_name: &str) -> ClusterResult<Option<Value>> {
                Ok(Some(json!({
                    "Id": "net-slot-a-missing-lbl",
                    "Name": "kin-slot-A-net",
                    "Labels": self.labels.clone(),
                })))
            }
            async fn verify_remote_slot_dir_generation(
                &self,
                _vm_id: &str,
                _expected_generation: Option<&str>,
            ) -> ClusterResult<RemoteDirGenerationCheck> {
                Ok(RemoteDirGenerationCheck::Matched)
            }
            async fn remove_container_by_id(&self, cid: &str) -> ClusterResult<()> {
                self.destructive_calls
                    .lock()
                    .push(format!("remove_container:{cid}"));
                Ok(())
            }
            async fn release_remote_egress_verified(
                &self,
                _vm_id: &str,
                net: &PendingRemoteNetwork,
            ) -> ClusterResult<Value> {
                self.destructive_calls
                    .lock()
                    .push(format!("release_network:{}", net.id));
                Ok(json!({"released": true}))
            }
            async fn remove_remote_slot_dir_if_verified(
                &self,
                vm_id: &str,
                _expected_generation: Option<&str>,
            ) -> ClusterResult<bool> {
                self.destructive_calls
                    .lock()
                    .push(format!("remove_dir:{vm_id}"));
                Ok(true)
            }
            async fn persist_pending_network(
                &self,
                _network: &PendingRemoteNetwork,
            ) -> ClusterResult<()> {
                Ok(())
            }
            fn drop_slot_relays(&self, vm_id: &str) {
                self.destructive_calls
                    .lock()
                    .push(format!("drop_relays:{vm_id}"));
            }
        }
        let ml_backend = MissingLabelBackend {
            labels: bad_labels,
            destructive_calls: SyncMutex::new(Vec::new()),
        };
        let arch_ms = vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z").unwrap();
        let res = destroy_deferred_remote_slot_with_backend(
            &ml_backend,
            "slot-A",
            Some("ctr-slot-a-1"),
            Some("gen-a-1"),
            Some(arch_ms),
            None,
        )
        .await;
        assert_eq!(res["ok"], json!(false));
        assert_eq!(res["code"], json!("remote_network_owner_missing"));
        assert!(
            ml_backend.destructive_calls.lock().is_empty(),
            "Round 10 P1-3: missing/blank label on kin-<slot>-net must defer with ZERO destructive calls: {:?}",
            *ml_backend.destructive_calls.lock()
        );
    }

    let sock = std::env::temp_dir().join(format!(
        "vm2-b4-real-eng-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();

    #[derive(Clone)]
    struct MockState {
        net_delete_status: u16,
        helper_owner: String,
        helper_id: String,
        delete_paths: Vec<String>,
    }
    let state = Arc::new(SyncMutex::new(MockState {
        net_delete_status: 409,
        helper_owner: "slot-A".into(),
        helper_id: "helper-immut-id-777".into(),
        delete_paths: Vec::new(),
    }));
    let state_srv = Arc::clone(&state);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let st = Arc::clone(&state_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let parts: Vec<&str> = first.split_whitespace().collect();
                let method = parts.first().copied().unwrap_or("");
                let path = parts.get(1).copied().unwrap_or("");
                let (status, body) = if method == "GET" && path == "/networks/net-a-1" {
                    (
                        200u16,
                        json!({
                            "Id": "net-a-1",
                            "Name": "kin-slot-a-net",
                            "Driver": "bridge",
                            "Labels": { "kin.egress.vm": "slot-A" },
                            "Containers": {}
                        })
                        .to_string(),
                    )
                } else if method == "GET" && path == "/networks/net-b-1" {
                    (
                        200u16,
                        json!({
                            "Id": "net-b-1",
                            "Name": "kin-slot-b-net",
                            "Driver": "bridge",
                            "Labels": { "kin.egress.vm": "slot-B" },
                            "Containers": {}
                        })
                        .to_string(),
                    )
                } else if method == "GET" && path.contains("/containers/kin-slot-A-egress/json") {
                    let g = st.lock();
                    (
                        200u16,
                        json!({
                            "Id": g.helper_id,
                            "Config": {
                                "Labels": {
                                    "kin.egress": "1",
                                    "kin.egress.vm": g.helper_owner,
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if method == "DELETE" && path.starts_with("/containers/") {
                    st.lock().delete_paths.push(path.to_owned());
                    (204u16, String::new())
                } else if method == "DELETE" && path.starts_with("/networks/") {
                    let mut g = st.lock();
                    g.delete_paths.push(path.to_owned());
                    let code = g.net_delete_status;
                    let body = if code == 204 {
                        String::new()
                    } else {
                        json!({ "message": format!("status-{code}") }).to_string()
                    };
                    (code, body)
                } else {
                    (404u16, r#"{"message":"not found"}"#.to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let eng = Engine::new(UnixConnector::new(&sock), "");

    let cross_net = PendingRemoteNetwork {
        id: "net-b-1".into(),
        name: "kin-slot-b-net".into(),
        owner_vm_id: Some("slot-B".into()),
        shared: false,
    };
    let err_cross = release_remote_egress_by_id_with_engine(&eng, "slot-A", &cross_net)
        .await
        .unwrap_err();
    assert_eq!(err_cross.code, "remote_network_owner_mismatch");
    assert!(
        state.lock().delete_paths.is_empty(),
        "P1-5: cross-owner retry must not delete B's helper or network"
    );

    state.lock().helper_owner = "slot-other".into();
    let net_a = PendingRemoteNetwork {
        id: "net-a-1".into(),
        name: "kin-slot-a-net".into(),
        owner_vm_id: Some("slot-A".into()),
        shared: false,
    };
    let err_helper = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
        .await
        .unwrap_err();
    assert_eq!(err_helper.code, "remote_helper_owner_mismatch");
    assert!(
        state.lock().delete_paths.is_empty(),
        "P1-5: mismatched helper must NOT be deleted"
    );

    state.lock().helper_owner = "slot-A".into();
    for status in [409u16, 403u16] {
        state.lock().net_delete_status = status;
        state.lock().delete_paths.clear();
        let res = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
            .await
            .unwrap();
        assert_eq!(res["released"], json!(false));
        assert_eq!(res["http_status"], json!(status));
        let settled_err = ensure_remote_network_release_settled(&res).unwrap_err();
        assert_eq!(
            settled_err.code, "remote_network_release_blocked",
            "P1-3: HTTP {status} DELETE must keep B4 pending"
        );
        let dels = state.lock().delete_paths.clone();
        assert!(
            dels.iter()
                .any(|p| p.starts_with("/containers/helper-immut-id-777")),
            "P1-5: helper MUST be deleted by verified immutable ID, got {dels:?}"
        );
        assert!(
            !dels.iter().any(|p| p.contains("kin-slot-A-egress")),
            "P1-5: helper MUST NOT be deleted by reusable name, got {dels:?}"
        );
        assert!(
            dels.iter().any(|p| p == "/networks/net-a-1"),
            "P1-3: network MUST be deleted by immutable ID, got {dels:?}"
        );
    }

    state.lock().net_delete_status = 404;
    state.lock().delete_paths.clear();
    let res_404 = release_remote_egress_by_id_with_engine(&eng, "slot-A", &net_a)
        .await
        .unwrap();
    assert_eq!(res_404["absent"], json!(true));
    ensure_remote_network_release_settled(&res_404).unwrap();

    srv.abort();
    let _ = std::fs::remove_file(&sock);
}
