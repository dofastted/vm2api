use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round21_p1_1_multithread_public_drop_slot_relays_serializes_with_concurrent_rebind() {
    let tmp = short_test_socket_dir("r21p11");
    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("n-drop", 1)).await.unwrap();
    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n-drop".to_owned(), vec!["vm-drop".to_owned()]);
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
    mgr.promote_to_leader().await.unwrap();
    assert!(mgr.has_slot_relays("vm-drop"));

    let entered = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let fired = Arc::new(AtomicBool::new(false));
    {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let fired = Arc::clone(&fired);
        *mgr.after_slot_drop_remove_hook.lock() = Some(Arc::new(move |vm_id: &str| {
            if vm_id == "vm-drop" && !fired.swap(true, Ordering::AcqRel) {
                {
                    let mut flag = entered.0.lock().unwrap();
                    *flag = true;
                    entered.1.notify_all();
                }
                let mut go = release.0.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !*go {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                    go = g;
                }
            }
        }));
    }

    let m_drop = Arc::clone(&mgr);
    let drop_task = tokio::task::spawn_blocking(move || {
        m_drop.drop_slot_relays("vm-drop");
    });

    let entered_wait = Arc::clone(&entered);
    tokio::task::spawn_blocking(move || {
        let mut flag = entered_wait.0.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*flag {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for drop_slot_relays hook"
            );
            let (g, _) = entered_wait.1.wait_timeout(flag, rem).unwrap();
            flag = g;
        }
    })
    .await
    .unwrap();
    assert!(
        !mgr.has_slot_relays("vm-drop"),
        "map entry must be removed while teardown is paused before slot-dir cleanup"
    );

    let m_rebind = Arc::clone(&mgr);
    let rebind_task =
        tokio::spawn(async move { m_rebind.ensure_slot_relays("n-drop", "vm-drop").await });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !mgr.has_slot_relays("vm-drop"),
        "rebind must remain serialized behind public drop_slot_relays until teardown completes"
    );

    {
        let mut go = release.0.lock().unwrap();
        *go = true;
        release.1.notify_all();
    }

    let (drop_res, rebind_res) = tokio::time::timeout(Duration::from_secs(10), async {
        (drop_task.await, rebind_task.await.unwrap())
    })
    .await
    .expect("concurrent drop_slot_relays + ensure_slot_relays must not deadlock");
    drop_res.unwrap();
    let (kp, wp) = rebind_res.expect("replacement rebind must succeed");
    *mgr.after_slot_drop_remove_hook.lock() = None;

    let winning_link = mgr.link("n-drop").unwrap();
    assert!(
        mgr.slot_relays.lock().get("vm-drop").is_some_and(|r| {
            r.node_id == "n-drop"
                && Arc::ptr_eq(&r.link, &winning_link)
                && r.kernel.alive()
                && r.worker.alive()
        }),
        "replacement slot relay entry must survive public teardown"
    );
    assert!(
        kp.exists() && wp.exists(),
        "replacement kernel.sock and worker.sock must survive teardown slot-dir cleanup"
    );
    let _kconn = tokio::net::UnixStream::connect(&kp)
        .await
        .expect("replacement kernel.sock must remain connectable");
    let _wconn = tokio::net::UnixStream::connect(&wp)
        .await
        .expect("replacement worker.sock must remain connectable");

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round21_p1_2_multithread_inflight_health_repair_vs_same_id_edit_and_promotion_retry() {
    let tmp = short_test_socket_dir("r21p12");
    let repo = Arc::new(MemoryRepo::default());
    let initial_rec = repo.insert(&node_spec("n-retry", 1)).await.unwrap();
    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n-retry".to_owned(), vec!["vm-retry".to_owned()]);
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
    mgr.set_leader(true);

    mgr.promote_to_leader().await.unwrap();
    let old_link = mgr.link("n-retry").unwrap();
    mgr.drop_slot_relays("vm-retry");
    assert!(!mgr.has_slot_relays("vm-retry"));

    let captured = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let fired = Arc::new(AtomicBool::new(false));
    {
        let captured = Arc::clone(&captured);
        let release = Arc::clone(&release);
        let fired = Arc::clone(&fired);
        let old_link_ref = Arc::clone(&old_link);
        *mgr.before_slot_publish_hook.lock() = Some(Arc::new(
            move |nid: &str, vid: &str, link: &Arc<SshLink>| {
                if nid == "n-retry"
                    && vid == "vm-retry"
                    && Arc::ptr_eq(link, &old_link_ref)
                    && !fired.swap(true, Ordering::AcqRel)
                {
                    {
                        let mut flag = captured.0.lock().unwrap();
                        *flag = true;
                        captured.1.notify_all();
                    }
                    let mut go = release.0.lock().unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !*go {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                        go = g;
                    }
                }
            },
        ));
    }

    let m_repair = Arc::clone(&mgr);
    let repair_task = tokio::spawn(async move {
        m_repair.health_tick().await;
    });

    let captured_wait = Arc::clone(&captured);
    tokio::task::spawn_blocking(move || {
        let mut flag = captured_wait.0.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*flag {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for health repair to capture old link"
            );
            let (g, _) = captured_wait.1.wait_timeout(flag, rem).unwrap();
            flag = g;
        }
    })
    .await
    .unwrap();

    let mut edited = node_spec("n-retry", 2222);
    edited.host = "127.0.0.2".to_owned();
    edited.password = Some("rotated-retry-pass".to_owned());
    repo.update("n-retry", &edited, &initial_rec.updated_at())
        .await
        .unwrap()
        .expect("same-ID node edit must succeed");

    let m_promote = Arc::clone(&mgr);
    let promote_task = tokio::spawn(async move { m_promote.promote_to_leader().await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let winning_link = loop {
        if let Some(cur) = mgr.link("n-retry")
            && !Arc::ptr_eq(&cur, &old_link)
        {
            break cur;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for promotion retry to replace old_link"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(
        !mgr.has_slot_relays("vm-retry"),
        "paused stale repair must not have published before barrier release"
    );

    {
        let mut go = release.0.lock().unwrap();
        *go = true;
        release.1.notify_all();
    }

    let (repair_res, promote_res) = tokio::time::timeout(Duration::from_secs(10), async {
        (repair_task.await, promote_task.await.unwrap())
    })
    .await
    .expect("paused repair + promotion retry must complete without deadlock");
    repair_res.unwrap();
    promote_res.expect("promotion retry must succeed");
    *mgr.before_slot_publish_hook.lock() = None;

    assert!(
        mgr.link("n-retry")
            .is_some_and(|cur| Arc::ptr_eq(&cur, &winning_link)),
        "winning_link must remain active in self.links"
    );
    assert!(
        mgr.slot_relays.lock().get("vm-retry").is_some_and(|r| {
            r.node_id == "n-retry"
                && Arc::ptr_eq(&r.link, &winning_link)
                && !Arc::ptr_eq(&r.link, &old_link)
                && r.kernel.alive()
                && r.worker.alive()
        }),
        "published slot relay pair must be bound to winning_link, never stopped old_link"
    );
    let (kp, wp) = mgr.slot_relay_paths("n-retry", "vm-retry");
    assert!(kp.exists() && wp.exists());
    let _kconn = tokio::net::UnixStream::connect(&kp)
        .await
        .expect("winning kernel.sock must accept connections");
    let _wconn = tokio::net::UnixStream::connect(&wp)
        .await
        .expect("winning worker.sock must accept connections");

    mgr.slot_relays.lock().get_mut("vm-retry").unwrap().link = old_link.clone();
    assert!(
        !mgr.slot_bridge_alive("n-retry", "vm-retry").1,
        "slot_bridge_alive must treat relay bound to outdated SshLink as unhealthy"
    );
    let (kp2, wp2) = mgr.ensure_slot_relays("n-retry", "vm-retry").await.unwrap();
    assert!(
        mgr.slot_relays
            .lock()
            .get("vm-retry")
            .is_some_and(|r| Arc::ptr_eq(&r.link, &winning_link)
                && r.kernel.alive()
                && r.worker.alive()),
        "ensure_slot_relays must NOT reuse a relay bound to an outdated SshLink"
    );
    let _kconn2 = tokio::net::UnixStream::connect(&kp2)
        .await
        .expect("rebound kernel.sock must accept connections");
    let _wconn2 = tokio::net::UnixStream::connect(&wp2)
        .await
        .expect("rebound worker.sock must accept connections");

    mgr.stop(true).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round22_p1_two_manager_demoted_repair_drains_and_never_deletes_successor_sockets() {
    let tmp = short_test_socket_dir("r22bg");
    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("n-bg", 1)).await.unwrap();

    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n-bg".to_owned(), vec!["vm-bg".to_owned()]);
    let blue_hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(false),
        slots_by_node: slots_by_node.clone(),
    });
    let green_hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(false),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });

    let blue = ClusterManager::new(
        repo.clone(),
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        blue_hooks.clone(),
    );
    let green = ClusterManager::new(
        repo,
        ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        },
        green_hooks.clone(),
    );
    blue.set_leader(true);
    green.set_leader(false);

    blue.promote_to_leader().await.unwrap();
    blue.drop_slot_relays("vm-bg");
    assert!(!blue.has_slot_relays("vm-bg"));

    let bound_blue = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release_blue = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let fired = Arc::new(AtomicBool::new(false));
    {
        let bound_blue = Arc::clone(&bound_blue);
        let release_blue = Arc::clone(&release_blue);
        let fired = Arc::clone(&fired);
        *blue.before_slot_publish_hook.lock() = Some(Arc::new(
            move |nid: &str, vid: &str, _link: &Arc<SshLink>| {
                if nid == "n-bg" && vid == "vm-bg" && !fired.swap(true, Ordering::AcqRel) {
                    {
                        let mut flag = bound_blue.0.lock().unwrap();
                        *flag = true;
                        bound_blue.1.notify_all();
                    }
                    let mut go = release_blue.0.lock().unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !*go {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = release_blue.1.wait_timeout(go, rem).unwrap();
                        go = g;
                    }
                }
            },
        ));
    }

    let blue_for_repair = Arc::clone(&blue);
    let repair_task = tokio::spawn(async move {
        blue_for_repair.health_tick().await;
    });
    let bound_wait = Arc::clone(&bound_blue);
    tokio::task::spawn_blocking(move || {
        let mut flag = bound_wait.0.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*flag {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for Blue health repair to bind sockets"
            );
            let (g, _) = bound_wait.1.wait_timeout(flag, rem).unwrap();
            flag = g;
        }
    })
    .await
    .unwrap();

    blue_hooks.leader.store(false, Ordering::Release);
    let blue_for_demote = Arc::clone(&blue);
    let demote_task = tokio::task::spawn_blocking(move || {
        blue_for_demote.demote_relays(false);
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !blue.is_leader(),
        "blue.demote_relays must clear leadership immediately"
    );
    assert!(
        !demote_task.is_finished(),
        "blue.demote_relays(false) must drain in-flight slot relay bind before returning"
    );

    green_hooks.leader.store(true, Ordering::Release);
    green.promote_to_leader().await.unwrap();
    let (kp, wp) = green.slot_relay_paths("n-bg", "vm-bg");
    assert!(kp.exists() && wp.exists());
    assert!(
        green.slot_bridge_alive("n-bg", "vm-bg").1,
        "Green slot bridge must be alive right after promotion"
    );
    let _gk1 = tokio::net::UnixStream::connect(&kp)
        .await
        .expect("Green kernel.sock must accept connections before Blue resumes");
    let _gw1 = tokio::net::UnixStream::connect(&wp)
        .await
        .expect("Green worker.sock must accept connections before Blue resumes");

    {
        let mut go = release_blue.0.lock().unwrap();
        *go = true;
        release_blue.1.notify_all();
    }
    let (repair_res, demote_res) = tokio::time::timeout(Duration::from_secs(10), async {
        (repair_task.await, demote_task.await)
    })
    .await
    .expect("Blue repair and demote_relays must drain cleanly without deadlock");
    repair_res.unwrap();
    demote_res.unwrap();
    *blue.before_slot_publish_hook.lock() = None;

    assert!(
        !blue.has_slot_relays("vm-bg"),
        "demoted Blue must not publish stale repair"
    );
    assert!(
        kp.exists() && wp.exists(),
        "Green kernel.sock and worker.sock must survive demoted Blue cleanup"
    );
    assert!(
        green.slot_bridge_alive("n-bg", "vm-bg").1,
        "Green slot_bridge_alive must stay true after Blue repair exits"
    );
    let _gk2 = tokio::net::UnixStream::connect(&kp)
        .await
        .expect("Green kernel.sock must accept fresh connections after Blue repair exits");
    let _gw2 = tokio::net::UnixStream::connect(&wp)
        .await
        .expect("Green worker.sock must accept fresh connections after Blue repair exits");

    blue_hooks.leader.store(true, Ordering::Release);
    blue.set_leader(true);
    let _ = blue.ensure_slot_relays("n-bg", "vm-bg2").await.unwrap();
    let (kp2, wp2) = green.ensure_slot_relays("n-bg", "vm-bg2").await.unwrap();
    blue.drop_slot_relays("vm-bg2");
    assert!(
        kp2.exists() && wp2.exists(),
        "cross-color blue.drop_slot_relays must not remove Green's rebound sockets"
    );
    assert!(
        green.slot_bridge_alive("n-bg", "vm-bg2").1,
        "Green vm-bg2 relay must remain alive after Blue's public drop_slot_relays"
    );
    let _gk3 = tokio::net::UnixStream::connect(&kp2)
        .await
        .expect("Green vm-bg2 kernel.sock must accept fresh connections");
    let _gw3 = tokio::net::UnixStream::connect(&wp2)
        .await
        .expect("Green vm-bg2 worker.sock must accept fresh connections");

    green.stop(true).await;
    blue.stop(false).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[derive(Clone, Copy, Debug)]
enum R23Repair {
    HealthTick,
    HealSlotBridges,
}

async fn round23_two_manager_bridge_case(repair: R23Repair, stage: &'static str) {
    let tmp = short_test_socket_dir("r23br");
    let repo = Arc::new(MemoryRepo::default());
    repo.insert(&node_spec("n-br", 1)).await.unwrap();

    let mut slots_by_node = BTreeMap::new();
    slots_by_node.insert("n-br".to_owned(), vec!["vm-br".to_owned()]);
    let blue_hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(true),
        overlap: AtomicBool::new(false),
        slots_by_node: slots_by_node.clone(),
    });
    let green_hooks = Arc::new(ToggleHooks {
        leader: AtomicBool::new(false),
        overlap: AtomicBool::new(false),
        slots_by_node,
    });
    let cfg = || ManagerConfig {
        socket_dir: tmp.clone(),
        public_ip: "127.0.0.1".to_owned(),
    };
    let blue = ClusterManager::new(repo.clone(), cfg(), blue_hooks.clone());
    let green = ClusterManager::new(repo, cfg(), green_hooks.clone());
    blue.set_leader(true);
    green.set_leader(false);

    blue.promote_to_leader().await.unwrap();
    let sock = blue.bridge_socket_path("n-br");
    assert_eq!(sock, green.bridge_socket_path("n-br"));
    assert!(sock.exists());
    blue.bridges.lock().get("n-br").unwrap().stop(true);
    assert!(!sock.exists());

    let paused = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let fired = Arc::new(AtomicBool::new(false));
    {
        let paused = Arc::clone(&paused);
        let release = Arc::clone(&release);
        let fired = Arc::clone(&fired);
        *blue.bridge_op_hook.lock() = Some(Arc::new(move |nid: &str, at: &'static str| {
            if nid == "n-br" && at == stage && !fired.swap(true, Ordering::AcqRel) {
                {
                    let mut flag = paused.0.lock().unwrap();
                    *flag = true;
                    paused.1.notify_all();
                }
                let mut go = release.0.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !*go {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                    go = g;
                }
            }
        }));
    }

    let blue_repair = Arc::clone(&blue);
    let repair_task = tokio::spawn(async move {
        match repair {
            R23Repair::HealthTick => {
                blue_repair.health_tick().await;
                Ok(Vec::new())
            }
            R23Repair::HealSlotBridges => {
                blue_repair.heal_slot_bridges("n-br", "vm-br", false).await
            }
        }
    });
    let paused_wait = Arc::clone(&paused);
    tokio::task::spawn_blocking(move || {
        let mut flag = paused_wait.0.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*flag {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for Blue bridge repair at {stage}"
            );
            let (g, _) = paused_wait.1.wait_timeout(flag, rem).unwrap();
            flag = g;
        }
    })
    .await
    .unwrap();

    blue_hooks.leader.store(false, Ordering::Release);
    let blue_demote = Arc::clone(&blue);
    let demote_task = tokio::task::spawn_blocking(move || blue_demote.demote_relays(false));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !blue.is_leader(),
        "demote_relays must clear leadership immediately"
    );
    let pending_demote = if stage == "pre_bind" {
        assert!(
            !demote_task.is_finished(),
            "demote_relays(false) must drain Blue's in-flight Docker bridge bind ({repair:?})"
        );
        Some(demote_task)
    } else {
        tokio::time::timeout(Duration::from_secs(5), demote_task)
            .await
            .expect("demote_relays must not block on a repair that has not taken the guard")
            .unwrap();
        None
    };

    green_hooks.leader.store(true, Ordering::Release);
    green.set_leader(true);
    green.promote_to_leader().await.unwrap();
    assert!(sock.exists());
    assert!(green.bridges.lock().get("n-br").is_some_and(|b| b.alive()));
    let _g1 = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("Green docker.sock must accept connections before Blue resumes");

    {
        let mut go = release.0.lock().unwrap();
        *go = true;
        release.1.notify_all();
    }
    let repair_res = tokio::time::timeout(Duration::from_secs(10), repair_task)
        .await
        .expect("Blue repair must finish without deadlock")
        .unwrap();
    if let Some(t) = pending_demote {
        tokio::time::timeout(Duration::from_secs(10), t)
            .await
            .expect("demote_relays must complete once Blue's bridge guard is released")
            .unwrap();
    }
    *blue.bridge_op_hook.lock() = None;
    if let R23Repair::HealSlotBridges = repair {
        let err = repair_res.expect_err("demoted heal_slot_bridges must be rejected");
        assert_eq!(err.code, "not_leader");
    }

    assert!(
        blue.bridges.lock().is_empty(),
        "demoted Blue must not publish a bridge"
    );
    assert!(
        sock.exists(),
        "Green docker.sock must survive Blue's stale repair ({repair:?} @ {stage})"
    );
    assert!(
        green.bridges.lock().get("n-br").is_some_and(|b| b.alive()),
        "Green Docker bridge must stay alive after Blue's repair exits ({repair:?} @ {stage})"
    );
    let _g2 = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("Green docker.sock must accept fresh connections after Blue's repair exits");
    assert!(
        green.slot_bridge_alive("n-br", "vm-br").1,
        "Green slot_bridge_alive must stay true after Blue's repair exits ({repair:?} @ {stage})"
    );

    green.stop(true).await;
    blue.stop(false).await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round23_p1_two_manager_demoted_bridge_repair_never_unlinks_successor_docker_sock() {
    round23_two_manager_bridge_case(R23Repair::HealthTick, "pre_guard").await;
    round23_two_manager_bridge_case(R23Repair::HealthTick, "pre_bind").await;
    round23_two_manager_bridge_case(R23Repair::HealSlotBridges, "pre_guard").await;
    round23_two_manager_bridge_case(R23Repair::HealSlotBridges, "pre_bind").await;
}
