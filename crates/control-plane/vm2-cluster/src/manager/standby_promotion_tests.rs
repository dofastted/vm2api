use super::*;
use crate::repo::{MemoryRepo, NodeSpec};

mod gates;
mod relay_races;

struct ToggleHooks {
    leader: AtomicBool,
    overlap: AtomicBool,
    slots_by_node: BTreeMap<String, Vec<String>>,
}

impl ManagerHooks for ToggleHooks {
    fn vms_on_node(&self, node_id: &str) -> Vec<String> {
        self.slots_by_node.get(node_id).cloned().unwrap_or_default()
    }

    fn is_leader(&self) -> bool {
        self.leader.load(Ordering::Acquire)
    }

    fn handover_overlap(&self) -> bool {
        self.overlap.load(Ordering::Acquire)
    }
}

fn node_spec(id: &str, port: u16) -> NodeSpec {
    NodeSpec {
        id: id.to_owned(),
        label: id.to_owned(),
        host: "127.0.0.1".to_owned(),
        port,
        username: "root".to_owned(),
        auth_type: "password".to_owned(),
        password: Some("unused".to_owned()),
        host_key_alg: Some("ssh-ed25519".to_owned()),
        host_key_sha256: Some("SHA256:test".to_owned()),
        ..Default::default()
    }
}

fn short_test_socket_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/v2c-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn standby_prewarm_then_sigusr2_promote_attaches_nodes_bridges_and_slot_relays() {
    let tmp = short_test_socket_dir("prom");

    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("node-d7c3910a", 1)).await.unwrap();
    repo.insert(&node_spec("node-541e7ea3", 2)).await.unwrap();

    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert(
        "node-d7c3910a".to_owned(),
        vec!["cf-slot-1".to_owned(), "cf-slot-2".to_owned()],
    );
    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(false),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });
    let mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr.set_leader(false);

    mgr.prewarm_links().await.unwrap();
    assert_eq!(mgr.prewarmed.lock().len(), 2);
    assert!(mgr.links.lock().is_empty());
    assert!(mgr.bridges.lock().is_empty());
    assert!(mgr.slot_relays.lock().is_empty());

    repo.insert(&node_spec("node-ab46ee50", 3)).await.unwrap();

    hooks.leader.store(true, Ordering::Release);
    mgr.promote_to_leader().await.unwrap();

    assert!(mgr.prewarmed.lock().is_empty());
    for nid in ["node-d7c3910a", "node-541e7ea3", "node-ab46ee50"] {
        let link = mgr
            .link(nid)
            .unwrap_or_else(|| panic!("promoted ClusterManager missing link for {nid}"));
        assert_ne!(
            link.state(),
            LinkState::Idle,
            "promoted node {nid} must initiate connection and not stay Idle"
        );
        assert!(
            mgr.bridges.lock().contains_key(nid),
            "promoted node {nid} must bind Docker bridge relay"
        );
        assert!(
            mgr.bridge_socket_path(nid).exists(),
            "promoted node {nid} docker.sock bridge must exist on disk"
        );
    }
    for slot in ["cf-slot-1", "cf-slot-2"] {
        assert!(
            mgr.slot_relays.lock().contains_key(slot),
            "promoted slot relay {slot} on node-d7c3910a must bind without 节点不存在"
        );
        let (ksock, wsock) = mgr.slot_relay_paths("node-d7c3910a", slot);
        assert!(ksock.exists(), "slot {slot} kernel.sock must exist");
        assert!(wsock.exists(), "slot {slot} worker.sock must exist");
    }

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

struct FlakyListRepo {
    inner: Arc<MemoryRepo>,
    fail_remaining: std::sync::atomic::AtomicUsize,
    list_calls: std::sync::atomic::AtomicUsize,
}

impl NodeRepo for FlakyListRepo {
    fn list(&self) -> crate::ssh::session::BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
        Box::pin(async move {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let prev = self.fail_remaining.load(Ordering::SeqCst);
            if prev > 0 {
                self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                return Err(ClusterError::new(
                    503,
                    "pg_transient",
                    "simulated transient PG error",
                ));
            }
            self.inner.list().await
        })
    }
    fn get<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        self.inner.get(id)
    }
    fn secrets<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<crate::repo::NodeSecrets>>> {
        self.inner.secrets(id)
    }
    fn find_by_endpoint<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        user: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
        self.inner.find_by_endpoint(host, port, user)
    }
    fn dependents_of<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>> {
        self.inner.dependents_of(id)
    }
    fn insert<'a>(
        &'a self,
        spec: &'a NodeSpec,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<NodeRecord>> {
        self.inner.insert(spec)
    }
    fn remove<'a>(&'a self, id: &'a str) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
        self.inner.remove(id)
    }
    fn platform<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
        self.inner.platform(id)
    }
    fn set_platform<'a>(
        &'a self,
        id: &'a str,
        platform: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
        self.inner.set_platform(id, platform)
    }
    fn direct_link<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<GateLink>>> {
        self.inner.direct_link(id)
    }
    fn set_direct_link<'a>(
        &'a self,
        id: &'a str,
        address: &'a str,
        port: u16,
        token: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
        self.inner.set_direct_link(id, address, port, token)
    }
    fn set_direct_link_cert<'a>(
        &'a self,
        id: &'a str,
        cert: Option<&'a str>,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
        self.inner.set_direct_link_cert(id, cert)
    }
    fn clear_direct_link<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
        self.inner.clear_direct_link(id)
    }
    fn update<'a>(
        &'a self,
        id: &'a str,
        spec: &'a NodeSpec,
        expected_updated_at: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        self.inner.update(id, spec, expected_updated_at)
    }
    fn update_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
        expected_updated_at: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        self.inner.update_label(id, label, expected_updated_at)
    }
}

#[tokio::test]
async fn p1_2_promote_retries_transient_pg_error_single_query_and_rolls_back_on_persistent_error() {
    let tmp = short_test_socket_dir("p12");

    let mem = Arc::new(MemoryRepo::default());
    mem.insert(&node_spec("node-a", 1)).await.unwrap();
    let flaky = Arc::new(FlakyListRepo {
        inner: mem.clone(),
        fail_remaining: std::sync::atomic::AtomicUsize::new(2),
        list_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("node-a".to_owned(), vec!["slot-a1".to_owned()]);
    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });
    let mgr = ClusterManager::new(
        flaky.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr.set_leader(false);

    mgr.promote_to_leader().await.unwrap();
    assert_eq!(flaky.list_calls.load(Ordering::SeqCst), 3);
    assert!(mgr.link("node-a").is_some());
    assert!(mgr.slot_relays.lock().contains_key("slot-a1"));
    mgr.stop(true).await;

    let persistent = Arc::new(FlakyListRepo {
        inner: mem.clone(),
        fail_remaining: std::sync::atomic::AtomicUsize::new(10),
        list_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mgr2 = ClusterManager::new(
        persistent.clone(),
        ManagerConfig {
            socket_dir: tmp.join("p2"),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr2.set_leader(false);
    let err = mgr2.promote_to_leader().await.unwrap_err();
    assert_eq!(err.code, "pg_transient");
    assert!(
        !mgr2.is_leader(),
        "failed promotion must roll back leader flag"
    );
    assert!(mgr2.links.lock().is_empty());

    persistent.fail_remaining.store(0, Ordering::SeqCst);
    mgr2.set_leader(true);
    mgr2.health_tick().await;
    assert!(mgr2.link("node-a").is_some());
    assert!(mgr2.slot_relays.lock().contains_key("slot-a1"));

    mgr2.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p1_3_promote_discards_stale_or_fatal_warm_links_and_adopts_unchanged() {
    let tmp = short_test_socket_dir("p13");

    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("node-same", 1)).await.unwrap();
    let edited_rec = repo.insert(&node_spec("node-edited", 2)).await.unwrap();
    repo.insert(&node_spec("node-fatal", 3)).await.unwrap();

    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(false),
        overlap: AtomicBool::new(false),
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
    mgr.set_leader(false);

    mgr.prewarm_links().await.unwrap();
    let warm_same = mgr.prewarmed.lock().get("node-same").unwrap().link.clone();
    let warm_edited = mgr
        .prewarmed
        .lock()
        .get("node-edited")
        .unwrap()
        .link
        .clone();

    let fatal_fp = mgr
        .prewarmed
        .lock()
        .get("node-fatal")
        .unwrap()
        .fingerprint
        .clone();
    let fatal_link = SshLink::new(
        "node-fatal",
        Arc::new(|| -> ConnectFut {
            Box::pin(async {
                Err(ClusterError::new(
                    401,
                    "auth_failed",
                    "simulated fatal auth error",
                ))
            })
        }),
        mgr.clock.clone(),
    );
    fatal_link.start();
    for _ in 0..40 {
        if fatal_link.state() == LinkState::Error {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fatal_link.state(), LinkState::Error);
    if let Some(old) = mgr.prewarmed.lock().insert(
        "node-fatal".to_owned(),
        PrewarmedLink {
            link: fatal_link.clone(),
            fingerprint: fatal_fp,
        },
    ) {
        old.link.stop();
    }

    let mut updated_spec = node_spec("node-edited", 2);
    updated_spec.password = Some("rotated-secret".to_owned());
    repo.update("node-edited", &updated_spec, &edited_rec.updated_at())
        .await
        .unwrap()
        .expect("node-edited update must succeed");

    hooks.leader.store(true, Ordering::Release);
    mgr.promote_to_leader().await.unwrap();

    let live_same = mgr.link("node-same").unwrap();
    let live_edited = mgr.link("node-edited").unwrap();
    let live_fatal = mgr.link("node-fatal").unwrap();

    assert!(
        Arc::ptr_eq(&warm_same, &live_same),
        "unchanged warm link must be adopted without redialing"
    );
    assert!(
        !Arc::ptr_eq(&warm_edited, &live_edited),
        "edited node credentials must invalidate warm link and redial fresh"
    );
    assert!(
        !Arc::ptr_eq(&fatal_link, &live_fatal),
        "warm link in fatal LinkState::Error must be discarded and redialed fresh on promotion"
    );

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p1_1_failed_relay_bind_aborts_promotion_unwinds_partial_and_health_tick_heals_dead_relays()
{
    let long_base = short_test_socket_dir("bfail").join("a".repeat(95));
    std::fs::create_dir_all(&long_base).unwrap();

    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("n1", 1)).await.unwrap();
    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n1".to_owned(), vec!["s1".to_owned()]);
    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });
    let bad_mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: long_base.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    bad_mgr.set_leader(false);
    let err = bad_mgr.promote_to_leader().await.unwrap_err();
    assert!(
        !err.message.is_empty(),
        "deliberate bind failure must fail promote_to_leader"
    );
    assert!(
        !bad_mgr.is_leader(),
        "failed bind must unwind leadership flag"
    );
    assert!(
        bad_mgr.bridges.lock().is_empty(),
        "failed bridge must NEVER be cached in self.bridges"
    );
    assert!(
        bad_mgr.slot_relays.lock().is_empty(),
        "failed promotion must unwind all partial slot relays"
    );
    bad_mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(long_base.parent().unwrap());

    let tmp = short_test_socket_dir("p11h");
    let blocking_slots_file = tmp.join("n1").join("slots");
    std::fs::create_dir_all(blocking_slots_file.parent().unwrap()).unwrap();
    std::fs::write(&blocking_slots_file, b"block-mkdir").unwrap();

    let mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks.clone(),
    );
    mgr.set_leader(false);
    assert!(
        mgr.promote_to_leader().await.is_err(),
        "slot relay bind failure must fail promote_to_leader"
    );
    assert!(
        mgr.bridges.lock().is_empty(),
        "partial Docker bridge must be unwound when slot relay bind fails"
    );
    assert!(
        !mgr.bridge_socket_path("n1").exists(),
        "unwound Docker bridge socket file must be removed"
    );

    std::fs::remove_file(&blocking_slots_file).unwrap();
    mgr.promote_to_leader().await.unwrap();
    assert!(mgr.bridges.lock().get("n1").is_some_and(|b| b.alive()));
    assert!(
        mgr.slot_relays
            .lock()
            .get("s1")
            .is_some_and(|r| r.kernel.alive() && r.worker.alive())
    );

    mgr.bridges.lock().get("n1").unwrap().stop(true);
    mgr.slot_relays.lock().get("s1").unwrap().kernel.stop(true);
    assert!(!mgr.bridges.lock().get("n1").unwrap().alive());
    assert!(!mgr.slot_relays.lock().get("s1").unwrap().kernel.alive());

    mgr.health_tick().await;
    assert!(
        mgr.bridges.lock().get("n1").is_some_and(|b| b.alive()),
        "health_tick must repair dead Docker bridge on already-attached node"
    );
    assert!(
        mgr.slot_relays
            .lock()
            .get("s1")
            .is_some_and(|r| r.kernel.alive() && r.worker.alive()),
        "health_tick must repair dead slot relays on already-attached node"
    );

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

mod concurrent_promotion {
    use super::*;

    #[tokio::test]
    async fn p1_2_overlapping_promote_and_health_tick_with_delayed_secrets_share_winning_link() {
        struct DelayedSecretsRepo {
            inner: Arc<MemoryRepo>,
            secrets_calls: std::sync::atomic::AtomicUsize,
            delay_ms: u64,
        }
        impl NodeRepo for DelayedSecretsRepo {
            fn list(&self) -> crate::ssh::session::BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
                self.inner.list()
            }
            fn get<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.get(id)
            }
            fn secrets<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<crate::repo::NodeSecrets>>>
            {
                Box::pin(async move {
                    self.secrets_calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                    self.inner.secrets(id).await
                })
            }
            fn find_by_endpoint<'a>(
                &'a self,
                host: &'a str,
                port: u16,
                user: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
                self.inner.find_by_endpoint(host, port, user)
            }
            fn dependents_of<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>> {
                self.inner.dependents_of(id)
            }
            fn insert<'a>(
                &'a self,
                spec: &'a NodeSpec,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<NodeRecord>> {
                self.inner.insert(spec)
            }
            fn remove<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.remove(id)
            }
            fn platform<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
                self.inner.platform(id)
            }
            fn set_platform<'a>(
                &'a self,
                id: &'a str,
                platform: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_platform(id, platform)
            }
            fn direct_link<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<GateLink>>> {
                self.inner.direct_link(id)
            }
            fn set_direct_link<'a>(
                &'a self,
                id: &'a str,
                address: &'a str,
                port: u16,
                token: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_direct_link(id, address, port, token)
            }
            fn set_direct_link_cert<'a>(
                &'a self,
                id: &'a str,
                cert: Option<&'a str>,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_direct_link_cert(id, cert)
            }
            fn clear_direct_link<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.clear_direct_link(id)
            }
            fn update<'a>(
                &'a self,
                id: &'a str,
                spec: &'a NodeSpec,
                expected_updated_at: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.update(id, spec, expected_updated_at)
            }
            fn update_label<'a>(
                &'a self,
                id: &'a str,
                label: &'a str,
                expected_updated_at: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.update_label(id, label, expected_updated_at)
            }
        }

        let tmp = short_test_socket_dir("p12r");
        let mem = Arc::new(MemoryRepo::default());
        mem.insert(&node_spec("node-race", 1)).await.unwrap();
        let delayed = Arc::new(DelayedSecretsRepo {
            inner: mem,
            secrets_calls: std::sync::atomic::AtomicUsize::new(0),
            delay_ms: 60,
        });
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("node-race".to_owned(), vec!["slot-r1".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            delayed.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);

        let (prom_res, _) = tokio::join!(mgr.promote_to_leader(), mgr.health_tick());
        prom_res.unwrap();

        assert_eq!(
            mgr.link_watchers
                .lock()
                .get("node-race")
                .map_or(0, Vec::len),
            1,
            "overlapping promote_to_leader + health_tick must attach node-race exactly once"
        );
        assert!(
            delayed.secrets_calls.load(Ordering::SeqCst) <= 2,
            "expected at most 1 fingerprint + 1 winning SSH dial secret read, got {}",
            delayed.secrets_calls.load(Ordering::SeqCst)
        );
        assert_eq!(mgr.links.lock().len(), 1);
        assert!(mgr.link("node-race").is_some());
        assert!(
            mgr.bridges
                .lock()
                .get("node-race")
                .is_some_and(|b| b.alive())
        );
        assert!(
            mgr.slot_relays
                .lock()
                .get("slot-r1")
                .is_some_and(|r| r.kernel.alive() && r.worker.alive())
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round20_p1_1_multithread_prewarm_ready_and_attachment_never_deadlock() {
        let tmp = short_test_socket_dir("r20p11");
        let repo = Arc::new(MemoryRepo::default());
        for i in 0..8u16 {
            repo.insert(&node_spec(&format!("node-mt-{i}"), i + 1))
                .await
                .unwrap();
        }
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(false);
        mgr.prewarm_links().await.unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..3 {
            let m = Arc::clone(&mgr);
            let s = Arc::clone(&stop);
            readers.push(tokio::spawn(async move {
                while !s.load(Ordering::Acquire) {
                    let _ = m
                        .prewarm_ready(Duration::from_millis(1), Duration::from_millis(1))
                        .await;
                    tokio::task::yield_now().await;
                }
            }));
        }

        let attach_mgr = Arc::clone(&mgr);
        tokio::time::timeout(Duration::from_secs(10), async move {
            for round in 0..10 {
                if round % 2 == 0 {
                    attach_mgr.start().await.unwrap();
                } else {
                    for id in attach_mgr.node_ids() {
                        if let Some(l) = attach_mgr.links.lock().remove(&id) {
                            l.stop();
                        }
                    }
                    attach_mgr.prewarm_links().await.unwrap();
                }
            }
        })
        .await
        .expect("prewarm_ready + attach_with_fingerprint must never deadlock");

        stop.store(true, Ordering::Release);
        for r in readers {
            r.await.unwrap();
        }

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn round20_p1_2_multithread_concurrent_promote_and_health_tick_barrier_preserves_live_slot_relays()
     {
        let tmp = short_test_socket_dir("r20p12");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-slot", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-slot".to_owned(), vec!["vm-race".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);

        *mgr.pre_slot_bind_barrier.lock() = Some(Arc::new(tokio::sync::Barrier::new(2)));

        let m1 = Arc::clone(&mgr);
        let m2 = Arc::clone(&mgr);
        let t1 = tokio::spawn(async move { m1.promote_to_leader().await });
        let t2 = tokio::spawn(async move {
            m2.health_tick().await;
        });

        let (r1, r2) = tokio::time::timeout(Duration::from_secs(10), async {
            (t1.await.unwrap(), t2.await)
        })
        .await
        .expect("concurrent promote_to_leader + health_tick must complete without deadlock");
        r1.expect("promote_to_leader must succeed");
        r2.unwrap();
        *mgr.pre_slot_bind_barrier.lock() = None;

        assert!(
            mgr.slot_relays
                .lock()
                .get("vm-race")
                .is_some_and(|r| r.node_id == "n-slot" && r.kernel.alive() && r.worker.alive()),
            "slot relay pair must remain alive in slot_relays"
        );
        let (kp, wp) = mgr.slot_relay_paths("n-slot", "vm-race");
        assert!(
            kp.exists() && wp.exists(),
            "both relay sockets must exist on disk"
        );
        let _kconn = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("kernel.sock must accept connections (not unlinked by racing thread)");
        let _wconn = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("worker.sock must accept connections (not unlinked by racing thread)");

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[tokio::test]
async fn round20_p1_3_failed_promotion_rolls_back_and_retry_after_pg_edit_dials_new_identity() {
    let tmp = short_test_socket_dir("r20p13");
    let repo = Arc::new(MemoryRepo::default());
    let initial_rec = repo.insert(&node_spec("n-edit", 1)).await.unwrap();
    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n-edit".to_owned(), vec!["vm-e1".to_owned()]);
    let hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });
    let mgr = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        hooks,
    );
    mgr.set_leader(false);

    mgr.prewarm_links().await.unwrap();
    let old_warm_link = mgr.prewarmed.lock().get("n-edit").unwrap().link.clone();
    let blocking_slots_file = tmp.join("n-edit").join("slots");
    std::fs::create_dir_all(blocking_slots_file.parent().unwrap()).unwrap();
    std::fs::write(&blocking_slots_file, b"block-mkdir").unwrap();

    assert!(
        mgr.promote_to_leader().await.is_err(),
        "1st promotion must fail on blocked slot relay dir"
    );
    assert!(
        mgr.link("n-edit").is_none(),
        "failed promotion must roll back newly attached link so retry cannot reuse stale identity"
    );
    assert!(mgr.bridges.lock().is_empty());
    assert!(mgr.slot_relays.lock().is_empty());

    let mut edited = node_spec("n-edit", 2222);
    edited.host = "127.0.0.2".to_owned();
    edited.password = Some("new-rotated-pass".to_owned());
    let rec2 = repo
        .update("n-edit", &edited, &initial_rec.updated_at())
        .await
        .unwrap()
        .expect("node edit must succeed");
    std::fs::remove_file(&blocking_slots_file).unwrap();

    mgr.promote_to_leader().await.unwrap();
    let retried_link = mgr.link("n-edit").expect("retry must attach n-edit");
    assert!(
        !Arc::ptr_eq(&old_warm_link, &retried_link),
        "retry after failed promotion + PG edit must NOT reuse pre-edit link"
    );
    let expected_fp = mgr
        .warm_node_fingerprint(&rec2, std::slice::from_ref(&rec2))
        .await
        .unwrap();
    assert_eq!(
        mgr.link_fingerprints.lock().get("n-edit").cloned(),
        Some(expected_fp)
    );

    let mut edited2 = edited.clone();
    edited2.port = 2223;
    edited2.password = Some("third-pass".to_owned());
    let rec3 = repo
        .update("n-edit", &edited2, &rec2.updated_at())
        .await
        .unwrap()
        .expect("second node edit must succeed");
    mgr.demote_relays(true);
    mgr.promote_to_leader().await.unwrap();
    let replaced_link = mgr
        .link("n-edit")
        .expect("second promotion must attach n-edit");
    assert!(
        !Arc::ptr_eq(&retried_link, &replaced_link),
        "revalidation on promotion must replace retained link whose PG fingerprint changed"
    );
    let expected_fp3 = mgr
        .warm_node_fingerprint(&rec3, std::slice::from_ref(&rec3))
        .await
        .unwrap();
    assert_eq!(
        mgr.link_fingerprints.lock().get("n-edit").cloned(),
        Some(expected_fp3)
    );

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

struct WedgedSession {
    id: u64,
    closed: std::sync::atomic::AtomicBool,
}

impl SshSession for WedgedSession {
    fn conn_id(&self) -> u64 {
        self.id
    }
    fn exec(
        &self,
        _command: &str,
    ) -> crate::ssh::session::BoxFut<
        '_,
        Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
    > {
        Box::pin(async { Err(crate::error::SshError::new("exec timed out")) })
    }
    fn streamlocal(
        &self,
        _socket_path: &str,
    ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
        Box::pin(async { Err(crate::error::SshError::new("streamlocal timed out")) })
    }
    fn direct_tcpip(
        &self,
        _host: &str,
        _port: u16,
    ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
        Box::pin(async { Err(crate::error::SshError::new("direct_tcpip timed out")) })
    }
    fn sftp(
        &self,
    ) -> crate::ssh::session::BoxFut<
        '_,
        Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
    > {
        Box::pin(async { Err(crate::error::SshError::new("sftp timed out")) })
    }
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
        Box::pin(std::future::pending())
    }
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn wedged_ssh_session_reconnects_after_two_consecutive_failed_health_checks() {
    let tmp = short_test_socket_dir("wedged-wd");
    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("n-wedged", 1)).await.unwrap();
    let mgr = ClusterManager::new(
        repo,
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: String::new(),
        },
        Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        }),
    );
    let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wedged = Arc::new(WedgedSession {
        id: 777,
        closed: std::sync::atomic::AtomicBool::new(false),
    });
    mgr.install_test_link("n-wedged", wedged.clone(), reconnects.clone());

    mgr.check_health("n-wedged").await;
    assert_eq!(reconnects.load(Ordering::SeqCst), 0);
    assert!(!wedged.is_closed());

    mgr.check_health("n-wedged").await;
    tokio::task::yield_now().await;
    assert_eq!(reconnects.load(Ordering::SeqCst), 1);
    assert!(wedged.is_closed());

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}
