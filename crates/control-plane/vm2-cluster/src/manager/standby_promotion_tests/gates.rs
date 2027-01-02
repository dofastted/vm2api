use super::*;

#[derive(Default)]
struct TouchedSession(std::sync::atomic::AtomicUsize);

impl TouchedSession {
    fn touch<T: Send + 'static>(
        &self,
    ) -> crate::ssh::session::BoxFut<'_, Result<T, crate::error::SshError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(crate::error::SshError::new("touched")) })
    }
}

impl SshSession for TouchedSession {
    fn conn_id(&self) -> u64 {
        7
    }
    fn exec(
        &self,
        _: &str,
    ) -> crate::ssh::session::BoxFut<
        '_,
        Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
    > {
        self.touch()
    }
    fn streamlocal(
        &self,
        _: &str,
    ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
        self.touch()
    }
    fn direct_tcpip(
        &self,
        _: &str,
        _: u16,
    ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
        self.touch()
    }
    fn sftp(
        &self,
    ) -> crate::ssh::session::BoxFut<
        '_,
        Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
    > {
        self.touch()
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
        Box::pin(std::future::pending())
    }
    fn close(&self) {}
}

#[tokio::test]
async fn a_gate_program_the_node_cannot_run_leaves_its_container_alone() {
    let mgr = ClusterManager::new(
        Arc::new(MemoryRepo::default()),
        ManagerConfig {
            socket_dir: short_test_socket_dir("gbin"),
            public_ip: "127.0.0.1".to_owned(),
        },
        Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        }),
    );
    mgr.set_leader(true);
    let session = Arc::new(TouchedSession::default());
    let conn = Conn::new(
        session.clone(),
        HostKey {
            alg: "ssh-ed25519".into(),
            sha256: String::new(),
        },
    );
    let docker = crate::docker_ssh::node_engine(&conn, "127.0.0.1");
    let host = crate::node_host::NodeHost {
        uid: 1000,
        gid: 1000,
        home: "/home/u".to_owned(),
        root: "/home/u/.vm2api".to_owned(),
        sudo: false,
        platform: "linux".to_owned(),
    };
    let link = GateLink {
        address: "127.0.0.1".to_owned(),
        port: 7790,
        token: "t".repeat(64),
        cert_sha256: None,
    };
    let mut aarch64 = vec![0; 64];
    aarch64[..6].copy_from_slice(b"\x7fELF\x02\x01");
    aarch64[18] = 183;
    for program in [aarch64, b"#!/bin/sh\n".to_vec()] {
        let env = crate::gate::GateEnv {
            authority: GateEpoch {
                manager: &mgr,
                epoch: mgr.activation_epoch.load(Ordering::SeqCst),
            },
            binary: Some(&program),
            gate_bin: "/opt/vm2api/bin/kin-proxy",
            overlap: false,
            rng: &crate::remote_fs::OsRng,
            cert_wait: Duration::ZERO,
        };
        let error = crate::gate::ensure_node_gate(&*conn.session, &host, &docker, &link, &env)
            .await
            .unwrap_err();
        assert_eq!(error.code, "gate_binary_invalid", "{}", error.message);
        assert!(error.message.contains("/opt/vm2api/bin/kin-proxy"));
    }
    assert_eq!(session.0.load(Ordering::SeqCst), 0, "the node was touched");
}

#[tokio::test]
async fn demotion_drains_gate_writer_and_fences_late_ssh_and_cert_results() {
    let tmp = short_test_socket_dir("gate-epoch");
    let repo = Arc::new(MemoryRepo::default());
    repo.set_direct_link("n", "localhost", 1234, "test")
        .await
        .unwrap();
    let cfg = repo.direct_link("n").await.unwrap().unwrap();
    let mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".into(),
        },
        Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        }),
    );
    let old = GateEpoch {
        manager: &mgr,
        epoch: mgr.activation_epoch.load(Ordering::Acquire),
    };
    let in_flight = old.enter().await.unwrap();
    let allowed = || old.current();
    let pin = repo.pin_gate_cert("n", &cfg, "stale", &allowed);
    let mut demote = std::pin::pin!(mgr.demote(false));
    tokio::select! {
        biased;
        _ = &mut demote => panic!("handover overtook a submitted gate operation"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(old.check().unwrap_err().code, "not_leader");
    assert!(!pin.await.unwrap());
    drop(in_flight);
    tokio::time::timeout(Duration::from_secs(1), demote)
        .await
        .unwrap();
    mgr.set_leader(true);
    assert!(old.enter().await.is_err());
    assert!(
        !repo
            .pin_gate_cert("n", &cfg, "stale", &allowed)
            .await
            .unwrap()
    );
    assert_eq!(repo.direct_link("n").await.unwrap(), Some(cfg));
    std::fs::remove_dir_all(tmp).unwrap();
}

#[tokio::test]
async fn p1_1_demoted_standby_skips_ensure_gate_and_run_deferred_gates() {
    struct CountingSession {
        execs: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SshSession for CountingSession {
        fn conn_id(&self) -> u64 {
            42
        }
        fn exec(
            &self,
            _cmd: &str,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
        > {
            self.execs.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::error::SshError::new("unexpected_exec")) })
        }
        fn streamlocal(
            &self,
            _socket_path: &str,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("unexpected_streamlocal")) })
        }
        fn direct_tcpip(
            &self,
            _host: &str,
            _port: u16,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("unexpected_tcpip")) })
        }
        fn sftp(
            &self,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
        > {
            Box::pin(async { Err(crate::error::SshError::new("unexpected_sftp")) })
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn close(&self) {}
    }

    let tmp = short_test_socket_dir("p11");

    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("node-gate", 1)).await.unwrap();
    repo.set_direct_link("node-gate", "127.0.0.1", 19443, "tok-gate")
        .await
        .unwrap();

    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(false),
        overlap: AtomicBool::new(true),
        slots_by_node: BTreeMap::new(),
    });
    let mgr = ClusterManager::new(
        repo,
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr.set_leader(false);
    let execs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    mgr.install_test_link(
        "node-gate",
        Arc::new(CountingSession {
            execs: execs.clone(),
        }),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    mgr.deferred_gates.lock().ids.insert("node-gate".to_owned());

    assert!(mgr.ensure_gate("node-gate", false).await.is_ok());
    mgr.run_deferred_gates().await;
    assert_eq!(
        execs.load(Ordering::SeqCst),
        0,
        "demoted Standby must perform zero remote gate SSH operations"
    );
    assert!(
        mgr.deferred_gate_ids().contains(&"node-gate".to_owned()),
        "demoted run_deferred_gates must not discard deferred queue"
    );

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p2_1_delayed_deferred_gate_racing_exclusivity_retries_immediately_without_orphaning() {
    struct NoopSession;
    impl SshSession for NoopSession {
        fn conn_id(&self) -> u64 {
            99
        }
        fn exec(
            &self,
            _cmd: &str,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
        > {
            Box::pin(async { Err(crate::error::SshError::new("unused")) })
        }
        fn streamlocal(
            &self,
            _socket_path: &str,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("unused")) })
        }
        fn direct_tcpip(
            &self,
            _host: &str,
            _port: u16,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("unused")) })
        }
        fn sftp(
            &self,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
        > {
            Box::pin(async { Err(crate::error::SshError::new("unused")) })
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn close(&self) {}
    }

    let tmp = short_test_socket_dir("p21g");
    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("node-g1", 1)).await.unwrap();
    repo.set_direct_link("node-g1", "127.0.0.1", 19443, "tok-g1")
        .await
        .unwrap();

    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(true),
        slots_by_node: BTreeMap::new(),
    });
    let mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr.set_leader(true);
    mgr.install_test_link(
        "node-g1",
        Arc::new(NoopSession),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );

    let started_pass1 = Arc::new(tokio::sync::Notify::new());
    let release_pass1 = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(Mutex::new(Vec::<bool>::new()));

    let mgr_task = Arc::clone(&mgr);
    let s1 = Arc::clone(&started_pass1);
    let r1 = Arc::clone(&release_pass1);
    let calls_ref = Arc::clone(&calls);
    let gate_fut = tokio::spawn(async move {
        mgr_task
            .ensure_gate_with(
                "node-g1",
                true,
                mgr_task.activation_epoch.load(Ordering::Acquire),
                |_conn, _cfg, overlap| {
                    let s1 = Arc::clone(&s1);
                    let r1 = Arc::clone(&r1);
                    let calls_ref = Arc::clone(&calls_ref);
                    async move {
                        calls_ref.lock().push(overlap);
                        if overlap {
                            s1.notify_one();
                            r1.notified().await;
                            Ok(Some(crate::gate::GateDeploy {
                                changed: false,
                                deferred: true,
                                image: "vm2api-slot:latest".into(),
                                cert_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                            }))
                        } else {
                            Ok(Some(crate::gate::GateDeploy {
                                changed: true,
                                deferred: false,
                                image: "vm2api-slot:latest".into(),
                                cert_sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                            }))
                        }
                    }
                },
            )
            .await
    });

    started_pass1.notified().await;
    hooks.overlap.store(false, Ordering::Release);
    mgr.run_deferred_gates().await;
    release_pass1.notify_one();

    gate_fut.await.unwrap().unwrap();

    assert_eq!(
        *calls.lock(),
        vec![true, false],
        "late deferred gate result after exclusivity arrival must immediately retry with overlap=false"
    );
    assert!(
        mgr.deferred_gate_ids().is_empty(),
        "deferred_gates must not contain an orphaned node id"
    );
    let dl = repo.direct_link("node-g1").await.unwrap().unwrap();
    assert_eq!(
        dl.cert_sha256.as_deref(),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    );

    mgr.ensure_gate_with(
        "node-g1",
        true,
        mgr.activation_epoch.load(Ordering::Acquire),
        |_, _, _| async {
            mgr.demote_relays(false);
            mgr.set_leader(true);
            Ok(Some(crate::gate::GateDeploy {
                changed: true,
                deferred: false,
                image: "vm2api-slot:latest".into(),
                cert_sha256: "stale".into(),
            }))
        },
    )
    .await
    .unwrap();
    assert_eq!(repo.direct_link("node-g1").await.unwrap().unwrap(), dl);

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}
