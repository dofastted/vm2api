use super::*;

mod returning;
mod shared_match;

#[derive(Debug)]
struct PauseClock {
    time: crate::ManualClock,
    pause: std::sync::atomic::AtomicBool,
    after_removal:
        std::sync::OnceLock<(std::sync::Weak<SchedulerEngine>, scheduler_proto::LeaseId)>,
    barrier: std::sync::Barrier,
}

impl PauseClock {
    fn new() -> Self {
        Self {
            time: crate::ManualClock::new(1_800_000_000_000),
            pause: false.into(),
            after_removal: Default::default(),
            barrier: std::sync::Barrier::new(2),
        }
    }
}

impl crate::Clock for PauseClock {
    fn now_ms(&self) -> u64 {
        let now = self.time.current_ms();
        if self.pause.load(Ordering::SeqCst)
            && self
                .after_removal
                .get()
                .is_none_or(|(engine, id)| !engine.upgrade().unwrap().leases.contains_key(id))
            && self.pause.swap(false, Ordering::SeqCst)
        {
            self.barrier.wait();
            self.barrier.wait();
        }
        now
    }
}

#[tokio::test]
async fn expired_intermediate_after_lease_removal() {
    race_intermediate_handoff(1, true).await;
}

#[tokio::test]
async fn expired_intermediate_concurrent_acquire() {
    race_intermediate_handoff(1200, false).await;
}

async fn race_intermediate_handoff(rounds: usize, controlled: bool) {
    let runtime = tokio::runtime::Handle::current();
    let mut failures = Vec::new();
    for codex in [false, true] {
        for sticky in [false, true] {
            for limit in [0, 2] {
                for round in 1..=rounds {
                    let clock = Arc::new(PauseClock::new());
                    let opts = EngineOptions {
                        lease_ttl_ms: 24_000,
                        ..Default::default()
                    };
                    let engine = Arc::new(SchedulerEngine::with_clock(opts, clock.clone()));
                    let mut cfg = if codex { codex_boot(3) } else { boot(3) };
                    cfg.config_snapshot.pools[0].session_sticky_enabled = sticky;
                    cfg.config_snapshot.nodes[0]
                        .capacity
                        .max_subagents_per_session = Some(2);
                    let mut snapshot = cfg.config_snapshot.clone();
                    engine.bootstrap(cfg);
                    let (p, c, g) = if codex {
                        ("P", "C", "G")
                    } else {
                        (
                            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                            "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                        )
                    };
                    let mut child = platform_request(codex, c, Some(p));
                    let mut grandchild = platform_request(codex, g, Some(c));
                    if !codex {
                        for (req, derived) in [
                            (&mut child, "b1927721-6a8d-4f8c-aab6-dde718785598"),
                            (&mut grandchild, "beeb8f8e-dfc8-4517-924d-5bb195b8a6dc"),
                        ] {
                            req.raw_session_id = Some(req.session_id.clone());
                            req.session_id = derived.into();
                            req.session_id_source = Some("subagent".into());
                        }
                    }
                    let parent_id = committed(&engine, platform_request(codex, p, None)).await;
                    let child_id = committed(&engine, child).await;
                    for _ in 0..4 {
                        clock.time.advance_ms(15_250);
                        let heartbeat = engine.heartbeat(scheduler_proto::HeartbeatRequest {
                            controller_epoch: "ep-1".into(),
                            lease_ids: vec![parent_id.clone(), child_id.clone()],
                        });
                        assert_eq!(heartbeat.renewed, 2);
                        engine.reap_expired();
                    }
                    if limit == 0 {
                        snapshot.config_version = 2;
                        snapshot.nodes[0].capacity.max_subagents_per_session = Some(0);
                        assert!(
                            engine
                                .sync_config(scheduler_proto::ConfigSyncRequest {
                                    config_version: 2,
                                    config_snapshot: snapshot,
                                })
                                .applied
                        );
                    }
                    assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
                    let result = std::thread::scope(|scope| {
                        let acquire = scope.spawn(|| {
                            clock.barrier.wait();
                            let result = runtime.block_on(engine.acquire(grandchild));
                            if controlled {
                                clock.barrier.wait();
                            }
                            result
                        });
                        if controlled {
                            // Stop at the first clock read after C disappears, even if
                            // publication itself samples time before removing the lease.
                            clock
                                .after_removal
                                .get_or_init(|| (Arc::downgrade(&engine), child_id.clone()));
                            clock.pause.store(true, Ordering::SeqCst);
                        } else {
                            clock.barrier.wait();
                            for _ in 0..(round * 37) % 12000 {
                                std::hint::spin_loop();
                            }
                        }
                        assert!(
                            engine
                                .release(ReleaseRequest {
                                    lease_id: child_id,
                                    outcome: ReleaseOutcome::Ok,
                                    ..Default::default()
                                })
                                .released
                        );
                        acquire.join().unwrap()
                    });
                    let counts = seat_counts(&engine);
                    if (result.is_ok(), counts) != (limit > 0, (1, 0, u32::from(limit > 0), 0)) {
                        failures.push((codex, sticky, limit, round, result.is_ok(), counts));
                        break;
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn parent_handoff_before_sticky_lock() {
    race_parent_handoff(1, true).await;
}

#[tokio::test]
async fn parent_handoff_concurrent_acquire() {
    race_parent_handoff(1024, false).await;
}

async fn race_parent_handoff(rounds: usize, controlled: bool) {
    let runtime = tokio::runtime::Handle::current();
    for codex in [false, true] {
        for limit in [0, 1] {
            let clock = Arc::new(PauseClock::new());
            let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
            let mut cfg = if codex { codex_boot(3) } else { boot(3) };
            cfg.config_snapshot.nodes[0]
                .capacity
                .max_subagents_per_session = Some(limit);
            engine.bootstrap(cfg);
            for round in 1..=rounds {
                let mut parent = platform_request(codex, "P", None);
                parent.request_id = format!("parent-{round}").into();
                parent.session_id_source = Some("explicit".into());
                let lease_id = committed(&engine, parent).await;
                let mut child = platform_request(codex, "C", Some("P"));
                child.request_id = format!("child-{round}").into();
                if !codex {
                    child.session_id_source = Some("subagent".into());
                }
                let result = std::thread::scope(|scope| {
                    let acquire = scope.spawn(|| {
                        clock.barrier.wait();
                        let result = runtime.block_on(engine.acquire(child));
                        if controlled {
                            clock.barrier.wait();
                        }
                        result
                    });
                    if controlled {
                        // The release timestamp was sampled after removing the lease,
                        // before taking the sticky shard. Finish C in that interval.
                        clock.pause.store(true, Ordering::SeqCst);
                    } else {
                        clock.barrier.wait();
                        for _ in 0..(round * 37) % 12000 {
                            std::hint::spin_loop();
                        }
                    }
                    assert!(
                        engine
                            .release(ReleaseRequest {
                                lease_id,
                                outcome: ReleaseOutcome::Ok,
                                ..Default::default()
                            })
                            .released
                    );
                    acquire.join().unwrap()
                });
                let expected = if limit == 0 {
                    (0, u32::from(codex), 0, 0)
                } else {
                    (1, 0, 1, 0)
                };
                assert_eq!(
                    (result.is_ok(), seat_counts(&engine)),
                    (limit == 1, expected),
                    "codex={codex}, limit={limit}, round={round}"
                );
                if let Ok(child) = result {
                    engine.release(ReleaseRequest {
                        lease_id: child.lease_id,
                        outcome: ReleaseOutcome::Aborted,
                        ..Default::default()
                    });
                }
            }
        }
    }
}

#[tokio::test]
async fn legacy_live_round_trip_preserves_total_without_inventing_split() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    engine.acquire(request("A", "P", None)).await.unwrap();
    let mut row = serde_json::to_value(&engine.live_snapshot().nodes[0]).unwrap();
    for field in ["online_sessions", "held_sessions"] {
        row.as_object_mut().unwrap().remove(field);
    }
    let decoded: scheduler_proto::LiveNodeSnapshot = serde_json::from_value(row).unwrap();
    let output = serde_json::to_value(decoded).unwrap();
    assert_eq!(output["active_sessions"], 1);
    assert!(output.get("online_sessions").is_none());
    assert!(output.get("held_sessions").is_none());
}

fn boot(limit: u32) -> BootstrapRequest {
    let key = "claude_vm:A";
    BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p", key, "A", 30, 60)],
            nodes: vec![seat_test_node(key, "A", 8, limit, Some(limit), Some(3))],
            ..Default::default()
        },
        ..Default::default()
    }
}

fn request(caller: &str, session: &str, parent: Option<&str>) -> AcquireRequest {
    let mut req = minimal_acquire_req("p", "claude-sonnet-4-6");
    req.api_key_scope.api_key_id = caller.into();
    req.request_id = format!("{caller}-{session}").into();
    req.session_id = session.into();
    req.parent_session_id = parent.map(Into::into);
    req
}

#[tokio::test]
async fn removed_member_cannot_verify_parent_or_republish_on_late_commit() {
    for codex in [false, true] {
        for external in [false, true] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            let mut cfg = two_vms(codex, true);
            let mut a = cfg.config_snapshot.nodes.remove(0);
            a.capacity.max_concurrency = 8;
            cfg.config_snapshot.pools[0].members.remove(0);
            cfg.config_snapshot.nodes[0]
                .capacity
                .max_subagents_per_session = Some(0);
            let next = cfg.config_snapshot.clone();
            if external {
                engine.bootstrap(cfg);
                assert!(engine.sync_external_nodes("test", vec![a.clone()], &["p"]));
            } else {
                engine.bootstrap(if codex { codex_boot(3) } else { boot(3) });
            }
            let mut parent = platform_request(codex, "P", None);
            parent.exclude_nodes.push(next.nodes[0].node_key.clone());
            let lease = engine.acquire(parent).await.unwrap();
            assert_eq!(lease.selected_node.node_key, a.node_key);
            if external {
                assert!(engine.sync_external_nodes("test", vec![], &["p"]));
            } else {
                assert!(
                    engine
                        .sync_config(scheduler_proto::ConfigSyncRequest {
                            config_version: 2,
                            config_snapshot: next,
                        })
                        .applied
                );
            }
            let child = engine
                .acquire(platform_request(codex, "C", Some("P")))
                .await;
            assert!(
                engine
                    .commit(scheduler_proto::CommitRequest {
                        lease_id: lease.lease_id.clone()
                    })
                    .committed
            );
            assert!(
                engine
                    .release(ReleaseRequest {
                        lease_id: lease.lease_id,
                        outcome: ReleaseOutcome::Ok,
                        ..Default::default()
                    })
                    .released
            );
            assert_eq!(
                (
                    child.is_ok(),
                    engine.query_sticky(&StickyQuery::default()).total,
                    seat_counts(&engine)
                ),
                (true, 0, (1, 0, 0, 0))
            );
        }
    }
}

#[tokio::test]
async fn external_capacity_changes_match_config_sync() {
    for codex in [false, true] {
        for external in [false, true] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            let mut cfg = if codex { codex_boot(3) } else { boot(3) };
            let mut snapshot = cfg.config_snapshot.clone();
            if external {
                cfg.config_snapshot.nodes.clear();
                cfg.config_snapshot.pools[0].members.clear();
            }
            engine.bootstrap(cfg);
            let apply = |snapshot: &ConfigSnapshot, version| {
                if external {
                    assert!(engine.sync_external_nodes("test", snapshot.nodes.clone(), &["p"]));
                } else {
                    assert!(
                        engine
                            .sync_config(scheduler_proto::ConfigSyncRequest {
                                config_version: version,
                                config_snapshot: snapshot.clone(),
                            })
                            .applied
                    );
                }
            };
            apply(&snapshot, 2);
            turn(
                &engine,
                platform_request(codex, "P", None),
                ReleaseOutcome::Ok,
            )
            .await;
            assert_eq!(seat_counts(&engine), (0, u32::from(codex), 0, 0));
            snapshot.nodes[0].capacity.max_subagents_per_session = Some(0);
            apply(&snapshot, 3);
            assert!(
                engine
                    .acquire(platform_request(codex, "C", Some("P")))
                    .await
                    .is_err()
            );
            assert_eq!(seat_counts(&engine), (0, u32::from(codex), 0, 0));
            snapshot.nodes[0].capacity.max_primary_sessions = Some(0);
            apply(&snapshot, 4);
            // An idle Codex window does not count against the primary limit.
            assert_eq!(seat_counts(&engine), (0, u32::from(codex), 0, 0));
        }
    }
}

#[tokio::test]
async fn repeated_db_hydration_shrinks_idle_window_like_sync() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for window in [0, 1] {
            for db in [false, true] {
                let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
                let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
                let mut snap = if codex { codex_boot(3) } else { boot(3) }.config_snapshot;
                snap.nodes[0].capacity.max_subagents_per_session = Some(0);
                let input = |session, parent| {
                    let mut req = if codex {
                        codex_request(session, parent)
                    } else {
                        request("A", session, parent)
                    };
                    req.session_id_source = Some("explicit".into());
                    req
                };
                assert!(engine.hydrate_topology_from_db(snap.clone()));
                turn(&engine, input("P", None), ReleaseOutcome::Ok).await;
                assert_eq!(seat_counts(&engine), (0, u32::from(codex), 0, 0));
                snap.pools[0].unbound_idle_first_window_seconds = window;
                if db {
                    assert!(engine.hydrate_topology_from_db(snap));
                } else {
                    assert!(
                        engine
                            .sync_config(scheduler_proto::ConfigSyncRequest {
                                config_version: 1,
                                config_snapshot: snap,
                            })
                            .applied
                    );
                }
                clock.advance_ms(1350);
                engine.reap_expired();
                let before = seat_counts(&engine);
                let admitted = engine.acquire(input("C", Some("P"))).await.is_ok();
                let after = seat_counts(&engine);
                if (before, admitted, after) != ((0, 0, 0, 0), true, (1, 0, 0, 0)) {
                    failures.push((codex, window, db, before, admitted, after));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn nonexistent_or_foreign_parent_cannot_share_a_seat() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    engine
        .acquire(request("A", "R1", Some("Shared")))
        .await
        .unwrap();
    assert!(
        engine
            .acquire(request("A", "R2", Some("Shared")))
            .await
            .is_err()
    );
    assert!(engine.acquire(request("B", "C", Some("R1"))).await.is_err());
    let node = &engine.live_snapshot().nodes[0];
    assert_eq!((node.online_sessions.unwrap(), node.in_flight), (1, 1));
    assert!(node.sessions[0].is_primary);
    assert_eq!(node.sessions[0].subagents_running, 0);
}

#[tokio::test]
async fn grandchildren_follow_raw_or_finished_child() {
    let p = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let c = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let g = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    for (derived, finish) in [(true, false), (false, true), (true, true)] {
        for limit in [3, 1] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            engine.bootstrap(boot(limit));
            let root = engine.acquire(request("A", p, None)).await.unwrap();
            engine.commit(scheduler_proto::CommitRequest {
                lease_id: root.lease_id,
            });
            let sid = if derived {
                "b1927721-6a8d-4f8c-aab6-dde718785598"
            } else {
                c
            };
            let mut input = serde_json::to_value(request("A", sid, Some(p))).unwrap();
            if derived {
                input["raw_session_id"] = c.into();
            }
            let child = engine
                .acquire(serde_json::from_value(input).unwrap())
                .await
                .unwrap();
            engine.commit(scheduler_proto::CommitRequest {
                lease_id: child.lease_id.clone(),
            });
            if finish {
                engine.release(ReleaseRequest {
                    lease_id: child.lease_id,
                    outcome: ReleaseOutcome::Ok,
                    ..Default::default()
                });
            }
            engine.acquire(request("A", g, Some(c))).await.unwrap();
            let live = &engine.live_snapshot().nodes[0];
            assert_eq!(live.online_sessions, Some(1));
            assert_eq!(
                live.sessions
                    .iter()
                    .map(|s| s.subagents_running)
                    .sum::<u32>(),
                if finish { 1 } else { 2 }
            );
        }
    }
}

#[tokio::test]
async fn renewed_child_alias_and_long_stream_keep_caller_roots() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    engine.bootstrap(boot(3));
    let child = |caller| {
        let mut req = request(caller, "b1927721-6a8d-4f8c-aab6-dde718785598", Some("P"));
        req.raw_session_id = Some("C".into());
        req
    };
    let mut leases = Vec::new();
    for req in [request("A", "P", None), request("B", "P", None), child("B")] {
        let lease = engine.acquire(req).await.unwrap();
        assert!(
            engine
                .commit(scheduler_proto::CommitRequest {
                    lease_id: lease.lease_id.clone()
                })
                .committed
        );
        leases.push(lease.lease_id);
    }
    turn(&engine, child("A"), ReleaseOutcome::Ok).await;
    for tick in 1..=4 {
        clock.advance_ms(15_250);
        assert_eq!(
            engine
                .heartbeat(scheduler_proto::HeartbeatRequest {
                    controller_epoch: "ep-1".into(),
                    lease_ids: leases.clone()
                })
                .renewed,
            3
        );
        engine.reap_expired();
        if tick == 2 {
            let mut next = child("A");
            next.request_id = "renew".into();
            turn(&engine, next, ReleaseOutcome::Ok).await;
        }
    }
    engine.release(ReleaseRequest {
        lease_id: leases.pop().unwrap(),
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    let mut results = Vec::new();
    for caller in ["A", "B"] {
        let g = engine
            .acquire(request(caller, "G", Some("C")))
            .await
            .unwrap();
        results.push(seat_counts(&engine));
        engine.release(ReleaseRequest {
            lease_id: g.lease_id,
            outcome: ReleaseOutcome::Aborted,
            ..Default::default()
        });
    }
    assert_eq!(results, [(2, 0, 1, 0); 2]);
}

#[tokio::test]
async fn running_grandchild_keeps_intermediate_parent_resolvable() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut cfg = boot(3);
    cfg.config_snapshot.pools[0].session_ttl_seconds = 2;
    engine.bootstrap(cfg);
    engine.acquire(request("A", "P", None)).await.unwrap();
    turn(&engine, request("A", "C", Some("P")), ReleaseOutcome::Ok).await;
    engine.acquire(request("A", "G", Some("C"))).await.unwrap();
    clock.advance_ms(2_100);
    engine.reap_expired();
    engine.acquire(request("A", "H", Some("C"))).await.unwrap();
    assert_eq!(seat_counts(&engine), (1, 0, 2, 0));
}

#[tokio::test]
async fn running_fourth_generation_preserves_ancestors_until_last_descendant_exits() {
    let mut results = Vec::new();
    for codex in [false, true] {
        for sticky in [false, true] {
            for (ttl, limit) in [(60, 1), (2, 3)] {
                let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
                let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
                let mut cfg = if codex { codex_boot(3) } else { boot(3) };
                let pool = &mut cfg.config_snapshot.pools[0];
                pool.session_ttl_seconds = ttl;
                pool.session_sticky_enabled = sticky;
                cfg.config_snapshot.nodes[0]
                    .capacity
                    .max_subagents_per_session = Some(limit);
                engine.bootstrap(cfg);
                let input = |id, parent| platform_request(codex, id, parent);
                let p = committed(&engine, input("P", None)).await;
                turn(&engine, input("C", Some("P")), ReleaseOutcome::Ok).await;
                turn(&engine, input("G", Some("C")), ReleaseOutcome::Ok).await;
                let h = committed(&engine, input("H", Some("G"))).await;
                assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
                if ttl == 60 {
                    for _ in 0..4 {
                        clock.advance_ms(15_250);
                        let heartbeat = engine.heartbeat(scheduler_proto::HeartbeatRequest {
                            controller_epoch: "ep-1".into(),
                            lease_ids: vec![p.clone(), h.clone()],
                        });
                        assert_eq!(heartbeat.renewed, 2);
                        engine.reap_expired();
                    }
                    assert!(engine.acquire(input("J", Some("G"))).await.is_err());
                } else {
                    clock.advance_ms(2250);
                    engine.reap_expired();
                }
                let i = engine.acquire(input("I", Some("C"))).await;
                results.push((i.is_ok(), seat_counts(&engine)));
                for lease_id in i.into_iter().map(|r| r.lease_id).chain([h, p]) {
                    assert!(
                        engine
                            .release(ReleaseRequest {
                                lease_id,
                                outcome: ReleaseOutcome::Ok,
                                ..Default::default()
                            })
                            .released
                    );
                }
                clock.advance_ms(ttl * 1000 + 1);
                engine.reap_expired();
                assert!(engine.session_links.is_empty());
                assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
            }
        }
    }
    assert_eq!(
        results,
        [(false, (1, 0, 1, 0)), (true, (1, 0, 2, 0))].repeat(4)
    );
}

#[tokio::test]
async fn nonsticky_grandchildren_share_the_root_and_its_child_limit() {
    let mut results = Vec::new();
    for codex in [false, true] {
        for limit in [1, 3] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            let mut cfg = if codex {
                codex_boot(limit)
            } else {
                boot(limit)
            };
            cfg.config_snapshot.pools[0].session_sticky_enabled = false;
            cfg.config_snapshot.nodes[0]
                .capacity
                .max_subagents_per_session = Some(1);
            engine.bootstrap(cfg);
            let input = |id, parent| {
                if codex {
                    codex_request(id, parent)
                } else {
                    request("A", id, parent)
                }
            };
            let p = engine.acquire(input("P", None)).await.unwrap();
            engine.commit(scheduler_proto::CommitRequest {
                lease_id: p.lease_id,
            });
            turn(&engine, input("C", Some("P")), ReleaseOutcome::Ok).await;
            if limit == 3 {
                engine.acquire(input("D", Some("P"))).await.unwrap();
            }
            let g = engine.acquire(input("G", Some("C"))).await;
            results.push((g.is_ok(), seat_counts(&engine)));
            assert!(
                engine
                    .drain_persistence(DrainRequest::default())
                    .unwrap()
                    .sticky_upserts
                    .is_empty()
            );
        }
    }
    assert_eq!(
        results,
        [(true, (1, 0, 1, 0)), (false, (1, 0, 1, 0))].repeat(2)
    );
}

#[tokio::test]
async fn finished_codex_child_cannot_bypass_root_limit() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let mut cfg = codex_boot(3);
    cfg.config_snapshot.nodes[0]
        .capacity
        .max_subagents_per_session = Some(1);
    engine.bootstrap(cfg);
    engine.acquire(codex_request("P", None)).await.unwrap();
    turn(&engine, codex_request("C", Some("P")), ReleaseOutcome::Ok).await;
    engine.acquire(codex_request("D", Some("P"))).await.unwrap();
    assert!(engine.acquire(codex_request("G", Some("C"))).await.is_err());
}

#[tokio::test]
async fn grandchildren_charge_the_original_root() {
    for limit in [3, 1] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(boot(limit));
        let parent = engine.acquire(request("A", "P", None)).await.unwrap();
        if limit == 1 {
            engine.commit(scheduler_proto::CommitRequest {
                lease_id: parent.lease_id,
            });
        }
        engine.acquire(request("A", "C", Some("P"))).await.unwrap();
        engine.acquire(request("A", "G", Some("C"))).await.unwrap();
        let node = &engine.live_snapshot().nodes[0];
        assert_eq!((node.online_sessions.unwrap(), node.in_flight), (1, 3));
        let root = node.sessions.iter().find(|s| s.is_primary).unwrap();
        assert_eq!((root.session_id.as_str(), root.subagents_running), ("P", 2));
    }
}

async fn turn(engine: &SchedulerEngine, req: AcquireRequest, outcome: ReleaseOutcome) -> NodeKey {
    let lease = engine.acquire(req).await.unwrap();
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: lease.lease_id.clone()
            })
            .committed
    );
    assert!(
        engine
            .release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome,
                ..Default::default()
            })
            .released
    );
    lease.selected_node.node_key
}

#[tokio::test]
async fn overloaded_turn_unbinds_only_its_caller() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(3));
    for (caller, sid) in [("A", "Q"), ("A", "P"), ("B", "P")] {
        turn(&engine, request(caller, sid, None), ReleaseOutcome::Ok).await;
    }
    let sticks = || engine.query_sticky(&StickyQuery::default()).total;
    assert_eq!(sticks(), 3);
    let mut req = request("B", "P", None);
    req.request_id = "overload".into();
    let lease = engine.acquire(req).await.unwrap();
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Error,
        http_status: Some(529),
        error_class: Some(scheduler_proto::ErrorClass::Overloaded529),
        ..Default::default()
    });
    assert_eq!(sticks(), 2);
}

#[tokio::test]
async fn last_abort_clears_idle_start_before_commit_and_after_overlap() {
    for overlap in [false, true] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(boot(1));
        let first = engine.acquire(request("A", "P", None)).await.unwrap();
        engine.commit(scheduler_proto::CommitRequest {
            lease_id: first.lease_id.clone(),
        });
        let finish = || {
            engine.release(ReleaseRequest {
                lease_id: first.lease_id.clone(),
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            })
        };
        if !overlap {
            finish();
        }
        let mut req = request("A", "P", None);
        req.request_id = "abort".into();
        req.skip_session_gate = overlap;
        let second = engine.acquire(req).await.unwrap();
        if overlap {
            engine.commit(scheduler_proto::CommitRequest {
                lease_id: second.lease_id.clone(),
            });
            finish();
        }
        engine.release(ReleaseRequest {
            lease_id: second.lease_id,
            outcome: ReleaseOutcome::Aborted,
            ..Default::default()
        });
        assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 0);
    }
}

#[tokio::test]
async fn successful_release_observes_zero_window_before_publication() {
    race_idle_window(1, true).await;
}

#[tokio::test]
async fn zero_window_revokes_a_turn_finished_after_sync_sampled_time() {
    let clock = Arc::new(PauseClock::new());
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    engine.bootstrap(boot(3));
    let lease_id = committed(&engine, request("A", "P", None)).await;
    let mut config_snapshot = boot(3).config_snapshot;
    config_snapshot.config_version = 2;
    config_snapshot.pools[0].unbound_idle_first_window_seconds = 0;
    std::thread::scope(|scope| {
        clock.pause.store(true, Ordering::SeqCst);
        let sync = scope.spawn(|| {
            engine.sync_config(scheduler_proto::ConfigSyncRequest {
                config_snapshot,
                config_version: 2,
            })
        });
        clock.barrier.wait();
        clock.time.advance_ms(1);
        let release = engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        clock.barrier.wait();
        assert!(release.released && sync.join().unwrap().applied);
    });
    assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
}

#[tokio::test]
async fn release_window_sync_race_stress() {
    race_idle_window(1024, false).await;
}

async fn race_idle_window(rounds: u64, controlled: bool) {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(3));
    let sync = |version, window| {
        let mut config_snapshot = boot(3).config_snapshot;
        config_snapshot.config_version = version;
        config_snapshot.pools[0].unbound_idle_first_window_seconds = window;
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_snapshot,
                config_version: version,
            })
            .applied
    };
    for round in 1..=rounds {
        assert!(sync(round * 2, 30));
        let mut req = request("A", "P", None);
        req.request_id = format!("window-{round}").into();
        let lease_id = committed(&engine, req).await;
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let change = scope.spawn(|| {
                barrier.wait();
                let applied = sync(round * 2 + 1, 0);
                if controlled {
                    barrier.wait();
                }
                applied
            });
            if controlled {
                // Pause with the sticky shard held, just before locking the node.
                assert!(engine.release_with_publish_hook(
                    &lease_id,
                    ReleaseOutcome::Ok,
                    None,
                    None,
                    None,
                    || {
                        barrier.wait();
                        barrier.wait();
                    }
                ));
            } else {
                barrier.wait();
                for _ in 0..round % 240 {
                    std::hint::spin_loop();
                }
                assert!(
                    engine
                        .release(ReleaseRequest {
                            lease_id,
                            outcome: ReleaseOutcome::Ok,
                            ..Default::default()
                        })
                        .released
                );
            }
            assert!(change.join().unwrap());
        });
        assert_eq!(seat_counts(&engine), (0, 0, 0, 0), "round {round}");
    }
}

#[tokio::test]
async fn disabled_then_restored_window_does_not_revive_a_seat() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    turn(&engine, request("A", "P", None), ReleaseOutcome::Ok).await;
    for (version, window) in [(2, 0), (3, 30)] {
        let mut config = boot(1).config_snapshot;
        config.config_version = version;
        config.pools[0].unbound_idle_first_window_seconds = window;
        assert!(
            engine
                .sync_config(scheduler_proto::ConfigSyncRequest {
                    config_version: version,
                    config_snapshot: config
                })
                .applied
        );
        assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 0);
    }
}

fn pair() -> BootstrapRequest {
    let mut cfg = boot(3);
    cfg.config_snapshot.nodes[0].capacity.max_concurrency = 1;
    cfg.config_snapshot
        .nodes
        .push(seat_test_node("claude_vm:B", "B", 1, 3, Some(3), Some(3)));
    let pool = &mut cfg.config_snapshot.pools[0];
    pool.members.push(
        seat_test_pool("p", "claude_vm:B", "B", 30, 60)
            .members
            .remove(0),
    );
    cfg
}

fn holds(engine: &SchedulerEngine) -> [u32; 2] {
    let live = engine.live_snapshot();
    ["A", "B"].map(|id| {
        live.nodes
            .iter()
            .find(|node| node.node_id == id)
            .unwrap()
            .held_sessions
            .unwrap()
    })
}

#[tokio::test]
async fn home_return_clears_stand_in() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(two_vms(true, true));
    let mut first = codex_request("P", None);
    first.exclude_nodes.push("codex_vm:B".into());
    assert_eq!(turn(&engine, first, ReleaseOutcome::Ok).await, "codex_vm:A");
    let mut other = codex_request("other", None);
    other.exclude_nodes.push("codex_vm:B".into());
    let busy = engine.acquire(other).await.unwrap();
    let mut second = codex_request("P", None);
    second.request_id = "borrow".into();
    assert_eq!(
        turn(&engine, second, ReleaseOutcome::Ok).await,
        "codex_vm:B"
    );
    engine.release(ReleaseRequest {
        lease_id: busy.lease_id,
        outcome: ReleaseOutcome::Aborted,
        ..Default::default()
    });
    assert_eq!(holds(&engine), [0, 1]);
    let mut third = codex_request("P", None);
    third.request_id = "return".into();
    assert_eq!(turn(&engine, third, ReleaseOutcome::Ok).await, "codex_vm:A");
    assert_eq!(holds(&engine), [1, 0]);
}

#[tokio::test]
async fn codex_sticky_hour_rolls_on_turns_not_heartbeats() {
    let start = 1_800_000_000_000;
    let clock = Arc::new(crate::ManualClock::new(start));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut cfg = codex_boot(1);
    cfg.config_snapshot.pools[0].session_ttl_seconds = 3600;
    engine.bootstrap(cfg);
    let expires = || engine.session_sticks.iter().next().unwrap().expires_at_ms;
    let lease_id = committed(&engine, codex_request("P", None)).await;
    assert_eq!(expires(), start + 3_600_000);
    clock.advance_ms(5000);
    let heartbeat = engine.heartbeat(scheduler_proto::HeartbeatRequest {
        controller_epoch: "ep-1".into(),
        lease_ids: vec![lease_id.clone()],
    });
    assert_eq!(heartbeat.renewed, 1);
    assert_eq!(expires(), start + 3_600_000);
    engine.release(ReleaseRequest {
        lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    clock.advance_ms(10_000);
    let mut next = codex_request("P", None);
    next.request_id = "return".into();
    turn(&engine, next, ReleaseOutcome::Ok).await;
    assert_eq!(expires(), start + 3_615_000);
}

#[tokio::test]
async fn heartbeat_keeps_long_stream_and_idle_ttl_starts_at_success() {
    for (ttl, elapsed) in [(60, 61_000), (2, 1_450)] {
        let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        let mut cfg = codex_boot(1);
        cfg.config_snapshot.pools[0].session_ttl_seconds = ttl;
        engine.bootstrap(cfg.clone());
        let lease = engine.acquire(codex_request("P", None)).await.unwrap();
        engine.commit(scheduler_proto::CommitRequest {
            lease_id: lease.lease_id.clone(),
        });
        if ttl == 60 {
            for _ in 0..4 {
                clock.advance_ms(elapsed / 4);
                assert_eq!(
                    engine
                        .heartbeat(scheduler_proto::HeartbeatRequest {
                            controller_epoch: "ep-1".into(),
                            lease_ids: vec![lease.lease_id.clone()]
                        })
                        .renewed,
                    1
                );
                engine.reap_expired();
            }
        } else {
            clock.advance_ms(elapsed);
        }
        engine.release(ReleaseRequest {
            lease_id: lease.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 1);
        clock.advance_ms(ttl.min(30) * 1000);
        engine.reap_expired();
        assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 0);
    }
}

#[tokio::test]
async fn heartbeat_between_scan_and_reap_keeps_the_lease() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let opts = EngineOptions::default();
    let ttl = opts.lease_ttl_ms;
    let engine = SchedulerEngine::with_clock(opts, clock.clone());
    engine.bootstrap(boot(1));
    let lease = engine.acquire(request("A", "P", None)).await.unwrap();
    clock.advance_ms(ttl);
    let removed = engine.reap_with_hook(|| {
        let reply = engine.heartbeat(scheduler_proto::HeartbeatRequest {
            controller_epoch: "ep-1".into(),
            lease_ids: vec![lease.lease_id],
        });
        assert_eq!(reply.renewed, 1);
    });
    assert_eq!(removed, 0);
    assert_eq!(engine.live_snapshot().nodes[0].online_sessions, Some(1));
    clock.advance_ms(ttl);
    assert_eq!(engine.reap_expired(), 1);
}

#[tokio::test]
async fn release_waits_for_commit_to_publish_sticky() {
    use std::sync::mpsc;
    use std::time::Duration;
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(codex_boot(1));
    let lease = engine.acquire(codex_request("P", None)).await.unwrap();
    let (paused, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let (done, released) = mpsc::channel();
    std::thread::scope(|scope| {
        let engine = &engine;
        let id = lease.lease_id.clone();
        scope.spawn(move || {
            engine.commit_with_hook(scheduler_proto::CommitRequest { lease_id: id }, || {
                paused.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            })
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        scope.spawn(move || {
            done.send(engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            }))
            .unwrap()
        });
        let premature = released.recv_timeout(Duration::from_millis(100));
        resume.send(()).unwrap();
        assert!(premature.is_err());
        assert!(
            released
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .released
        );
    });
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 1);
}

#[tokio::test]
async fn repeated_bootstrap_during_a_peer_5xx_keeps_the_successful_parent() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let mut cfg = boot(3);
    cfg.config_snapshot.nodes[0]
        .capacity
        .max_subagents_per_session = Some(0);
    cfg.config_snapshot.pools[0].unbound_idle_first_window_seconds = 60;
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    engine.bootstrap(cfg.clone());
    turn(&engine, request("A", "P", None), ReleaseOutcome::Ok).await;
    let other = engine.acquire(request("A", "other", None)).await.unwrap();
    assert!(
        engine
            .release(ReleaseRequest {
                lease_id: other.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(502),
                error_class: Some(scheduler_proto::ErrorClass::Server5xx),
                retry_after_sec: Some(0),
                ..Default::default()
            })
            .released
    );
    assert!(engine.transient_ban_snapshot("claude_vm:A").0 > 0);
    assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
    cfg.active_sticky_bindings = engine
        .drain_persistence(DrainRequest::default())
        .unwrap()
        .sticky_upserts;
    engine.bootstrap(cfg);
    assert!(engine.transient_ban_snapshot("claude_vm:A").0 > 0);
    clock.advance_ms(31_000);
    let scheduler = &engine;
    let before = seat_counts(scheduler);
    let mut child = request("A", "C", Some("P"));
    child.no_queue = true;
    let status = scheduler
        .acquire(child)
        .await
        .map_or_else(|e| e.http_status_code(), |_| 200);
    assert_eq!(
        (before, status, seat_counts(scheduler)),
        ((0, 0, 0, 0), 503, (0, 0, 0, 0))
    );
}

#[tokio::test]
async fn queued_child_survives_parent_row_expiry() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut cfg = boot(3);
    cfg.config_snapshot.pools[0].unbound_idle_first_window_seconds = 1;
    cfg.config_snapshot.pools[0].queue_wait_ms = 5000;
    cfg.config_snapshot.pools[0].queue_max = 8;
    cfg.config_snapshot.nodes[0].capacity.max_concurrency = 1;
    engine.bootstrap(cfg);
    turn(&engine, request("A", "P", None), ReleaseOutcome::Ok).await;
    engine.acquire(request("A", "Other", None)).await.unwrap();
    let mut child = request("A", "C", Some("P"));
    child.no_queue = false;
    let queued = || {
        engine.live_snapshot().nodes[0]
            .sessions
            .iter()
            .map(|s| s.subagents_queued)
            .sum::<u32>()
    };
    {
        let mut pending = std::pin::pin!(engine.acquire(child));
        tokio::select! { biased; result = &mut pending => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {} }
        assert_eq!(queued(), 1);
        clock.advance_ms(1350);
        assert_eq!(queued(), 1);
        let live = &engine.live_snapshot().nodes[0];
        assert_eq!(
            (live.online_sessions, live.held_sessions),
            (Some(1), Some(0))
        );
    }
    assert_eq!(queued(), 0);
}

#[tokio::test]
async fn queued_child_follows_gate_holder_in_both_node_orders() {
    let mut results = Vec::new();
    for codex in [false, true] {
        for sticky in [false, true] {
            for reverse in [false, true] {
                let mut cfg = two_vms(codex, sticky);
                let mut parent = platform_request(codex, "P", None);
                parent
                    .exclude_nodes
                    .push(cfg.config_snapshot.nodes[1].node_key.clone());
                if reverse {
                    cfg.config_snapshot.nodes.reverse();
                }
                let engine = SchedulerEngine::new(EngineOptions::default());
                engine.bootstrap(cfg);
                committed(&engine, parent).await;
                let mut child = platform_request(codex, "C", Some("P"));
                let running = committed(&engine, child.clone()).await;
                child.request_id = "waiting".into();
                child.no_queue = false;
                let mut pending = std::pin::pin!(engine.acquire(child));
                tokio::select! { biased; result = &mut pending => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {} }
                let live = engine.live_snapshot();
                results.push(["A", "B"].map(|id| {
                    let node = live.nodes.iter().find(|n| n.node_id == id).unwrap();
                    (node_counts(node), node.session_queue_depth)
                }));
                assert!(
                    engine
                        .release(ReleaseRequest {
                            lease_id: running,
                            outcome: ReleaseOutcome::Aborted,
                            ..Default::default()
                        })
                        .released
                );
                assert_eq!(pending.await.unwrap().selected_node.node_id, "B");
                let live = engine.live_snapshot();
                assert_eq!(node_counts(&live.nodes[1]), (1, 0, 1, 0));
                assert_eq!(live.nodes[1].session_queue_depth, 0);
            }
        }
    }
    assert_eq!(results, [[((1, 0, 0, 0), 0), ((1, 0, 1, 1), 1)]; 8]);
}

#[tokio::test]
async fn cross_vm_gate_ticket_is_counted_once() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(pair());
    let mut root = request("A", "P", None);
    root.exclude_nodes.push("claude_vm:B".into());
    let parent = engine.acquire(root).await.unwrap();
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: parent.lease_id,
    });
    let mut child = request("A", "C", Some("P"));
    child.no_queue = false;
    let running = engine.acquire(child.clone()).await.unwrap();
    assert_eq!(running.selected_node.node_id, "B");
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: running.lease_id,
    });
    let queued = || {
        engine
            .live_snapshot()
            .nodes
            .iter()
            .flat_map(|n| &n.sessions)
            .map(|row| row.subagents_queued)
            .sum::<u32>()
    };
    assert_eq!(queued(), 0);
    {
        child.request_id = "waiting".into();
        let mut future = std::pin::pin!(engine.acquire(child));
        tokio::select! { biased; result = &mut future => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {} }
        assert_eq!(queued(), 1);
    }
    assert_eq!(queued(), 0);
}

#[tokio::test]
async fn a_vm_queues_only_the_requests_no_other_vm_can_take() {
    for codex in [false, true] {
        let key = |id: &str| -> NodeKey {
            let kind = if codex { "codex_vm" } else { "claude_vm" };
            format!("{kind}:{id}").into()
        };
        let mut results = Vec::new();
        for case in ["waits for home", "key of A", "returning", "new"] {
            let mut cfg = two_vms(codex, true);
            let pool = &mut cfg.config_snapshot.pools[0];
            pool.queue_max = 8;
            pool.queue_wait_ms = 5_000;
            if case == "waits for home" {
                pool.session_overflow_policy =
                    scheduler_proto::SessionOverflowPolicy::WaitThenSpill;
                pool.session_busy_wait_ms = 5_000;
            }
            let engine = SchedulerEngine::new(EngineOptions::default());
            engine.bootstrap(cfg);
            let only_on = |vm: &str, session: &str| {
                let mut req = platform_request(codex, session, None);
                req.api_key_scope.allowed_node_keys = vec![key(vm)];
                req
            };
            turn(&engine, only_on("A", "home"), ReleaseOutcome::Ok).await;
            for (vm, session) in [("A", "fills-a"), ("B", "fills-b")] {
                engine.acquire(only_on(vm, session)).await.unwrap();
            }
            let mut waiting = match case {
                "key of A" => only_on("A", "bound"),
                "new" => platform_request(codex, "new", None),
                _ => platform_request(codex, "home", None),
            };
            waiting.request_id = "waiting".into();
            waiting.no_queue = false;
            let queues = || {
                let live = engine.live_snapshot();
                let of = |id| {
                    let node = live.nodes.iter().find(|n| n.node_id == id).unwrap();
                    node.session_queue_depth
                };
                ([of("A"), of("B")], live.global_queue_depth)
            };
            {
                let mut pending = std::pin::pin!(engine.acquire(waiting));
                tokio::select! { biased; result = &mut pending => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {} }
                results.push((case, queues()));
            }
            assert_eq!(queues(), ([0, 0], 0), "{case}");
        }
        assert_eq!(
            results,
            [
                ("waits for home", ([1, 0], 0)),
                ("key of A", ([1, 0], 1)),
                // Both may still go to either VM.
                ("returning", ([0, 0], 1)),
                ("new", ([0, 0], 1)),
            ],
            "codex: {codex}"
        );
    }
}

fn codex_boot(limit: u32) -> BootstrapRequest {
    let mut cfg = boot(limit);
    let pool = &mut cfg.config_snapshot.pools[0];
    pool.provider_scope = ProviderScope::Openai;
    pool.main_pool = Some(MainPoolKind::Openai);
    pool.members[0].node_type = NodeType::CodexVm;
    pool.members[0].node_key = "codex_vm:A".into();
    let node = &mut cfg.config_snapshot.nodes[0];
    node.node_type = NodeType::CodexVm;
    node.provider = Provider::Openai;
    node.protocol = Some("openai".into());
    node.node_key = "codex_vm:A".into();
    cfg
}

fn codex_request(session: &str, parent: Option<&str>) -> AcquireRequest {
    let mut req = request("A", session, parent);
    req.model = "gpt-5.4".into();
    req.model_family = ModelFamily::Openai;
    req.protocol = "openai".into();
    req.session_id_source = Some("explicit".into());
    req
}

fn seat_counts(engine: &SchedulerEngine) -> (u32, u32, u32, u32) {
    node_counts(&engine.live_snapshot().nodes[0])
}

fn node_counts(node: &scheduler_proto::LiveNodeSnapshot) -> (u32, u32, u32, u32) {
    (
        node.online_sessions.unwrap(),
        node.held_sessions.unwrap(),
        node.sessions.iter().map(|row| row.subagents_running).sum(),
        node.sessions.iter().map(|row| row.subagents_queued).sum(),
    )
}

fn platform_request(codex: bool, session: &str, parent: Option<&str>) -> AcquireRequest {
    if codex {
        return codex_request(session, parent);
    }
    let mut req = request("A", session, parent);
    if matches!(session, "C" | "G") {
        req.raw_session_id = Some(session.into());
        req.session_id = format!("derived-{session}").into();
    }
    req
}

#[tokio::test]
async fn long_child_renews_only_its_own_link_after_sticky_enable_or_reset() {
    for codex in [false, true] {
        for reset in [false, true] {
            let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
            let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
            let mut cfg = if codex { codex_boot(2) } else { boot(2) };
            cfg.config_snapshot.pools[0].session_sticky_enabled = false;
            engine.bootstrap(cfg.clone());
            let p = committed(&engine, platform_request(codex, "P", None)).await;
            let child = platform_request(codex, "C", Some("P"));
            let c = committed(&engine, child.clone()).await;
            for _ in 0..4 {
                clock.advance_ms(15_250);
                engine.heartbeat(scheduler_proto::HeartbeatRequest {
                    controller_epoch: "ep-1".into(),
                    lease_ids: vec![p.clone(), c.clone()],
                });
                engine.reap_expired();
            }
            cfg.config_snapshot.pools[0].session_sticky_enabled = true;
            engine.bootstrap(cfg);
            if reset {
                engine.delete_sticky(&StickyQuery {
                    session_id: Some(child.session_id),
                    ..Default::default()
                });
            }
            engine.release(ReleaseRequest {
                lease_id: c,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            });
            committed(&engine, platform_request(codex, "G", Some("C"))).await;
            let expected = if reset { (2, 0, 0, 0) } else { (1, 0, 1, 0) };
            assert_eq!(seat_counts(&engine), expected);
        }
    }
}

#[tokio::test]
async fn reset_before_first_commit_allows_the_new_turn_to_publish() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    let lease = engine.acquire(request("A", "P", None)).await.unwrap();
    engine.delete_sticky(&StickyQuery {
        node_key: Some(lease.selected_node.node_key),
        ..Default::default()
    });
    engine.commit(scheduler_proto::CommitRequest {
        lease_id: lease.lease_id.clone(),
    });
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id,
        outcome: ReleaseOutcome::Ok,
        ..Default::default()
    });
    assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
    let rows = engine.query_sticky(&StickyQuery::default());
    assert_eq!(rows.bindings[0].generation, 2);
}

#[tokio::test]
async fn replay_is_routing_only_and_unverified_children_leave_no_hold() {
    for codex in [false, true] {
        let before = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = if codex { codex_boot(3) } else { boot(3) };
        before.bootstrap(cfg.clone());
        for id in ["P", "X", "Y"] {
            turn(
                &before,
                platform_request(codex, id, None),
                ReleaseOutcome::Ok,
            )
            .await;
        }
        cfg.active_sticky_bindings = before
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .sticky_upserts;
        assert_eq!(cfg.active_sticky_bindings.len(), 3);
        cfg.config_snapshot.nodes[0].capacity.max_primary_sessions = Some(1);
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(cfg.clone());
        assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
        let child = committed(&engine, platform_request(codex, "C", Some("P"))).await;
        assert_eq!(seat_counts(&engine), (1, 0, 0, 0));
        engine.release(ReleaseRequest {
            lease_id: child,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        assert_eq!(seat_counts(&engine), (0, 0, 0, 0));
        committed(&engine, platform_request(codex, "P", None)).await;
        let mut next = platform_request(codex, "C", Some("P"));
        next.request_id = "verified".into();
        committed(&engine, next).await;
        assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
        engine.bootstrap(cfg);
        assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
    }
}

#[tokio::test]
async fn verified_child_consumes_its_old_root_only_on_successful_reservation() {
    for codex in [false, true] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let mut cfg = if codex { codex_boot(2) } else { boot(2) };
        cfg.config_snapshot.nodes[0]
            .capacity
            .max_subagents_per_session = Some(0);
        engine.bootstrap(cfg.clone());
        turn(
            &engine,
            platform_request(codex, "C", None),
            ReleaseOutcome::Ok,
        )
        .await;
        committed(&engine, platform_request(codex, "P", None)).await;
        let mut next = platform_request(codex, "C", Some("P"));
        next.request_id = "denied".into();
        assert!(engine.acquire(next.clone()).await.is_err());
        assert_eq!(seat_counts(&engine), (1, u32::from(codex), 0, 0));
        cfg.config_snapshot.nodes[0]
            .capacity
            .max_subagents_per_session = Some(1);
        engine.bootstrap(cfg);
        // Observe the exact interval between queue reservation and final dispatch.
        let snap = engine.config_snapshot();
        let pool = &snap.raw.pools[0];
        let node = &snap.raw.nodes[0];
        let key = ScopedSessionKey::for_api_key(&pool.id, next.model_family, "A", &next.session_id);
        let runtime = engine.get_or_ensure_node_state(&node.node_key);
        let held_until = || {
            let st = runtime.inner.lock();
            st.held_seats.get(&key).map(|seat| seat.held_until_ms)
        };
        let deadline = held_until();
        assert_eq!(deadline.is_some(), codex);
        let slot = engine
            .try_reserve_slot(
                &snap,
                pool,
                &pool.members[0],
                node,
                &runtime,
                &next,
                &key,
                false,
                false,
                true,
                true,
                true,
                false,
                false,
                &mut false,
                false,
                None,
                engine.now_ms(),
            )
            .unwrap();
        assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
        engine.rollback_reserved_slot(&slot);
        assert_eq!(seat_counts(&engine), (1, u32::from(codex), 0, 0));
        assert_eq!(held_until(), deadline);
        next.request_id = "joined".into();
        engine.acquire(next).await.unwrap();
        assert_eq!(seat_counts(&engine), (1, 0, 1, 0));
    }
}

fn two_vms(codex: bool, sticky: bool) -> BootstrapRequest {
    let mut cfg = if codex { codex_boot(3) } else { boot(3) };
    let snap = &mut cfg.config_snapshot;
    snap.nodes[0].capacity.max_concurrency = 1;
    let mut b = snap.nodes[0].clone();
    b.node_id = "B".into();
    b.node_key = if codex { "codex_vm:B" } else { "claude_vm:B" }.into();
    let pool = &mut snap.pools[0];
    pool.session_sticky_enabled = sticky;
    let mut member = pool.members[0].clone();
    member.node_id = b.node_id.clone();
    member.node_key = b.node_key.clone();
    pool.members.push(member);
    snap.nodes.push(b);
    cfg
}

#[tokio::test]
async fn spill_after_config_sync_uses_free_peer_without_a_second_home_wait() {
    check_spill_after_config_sync(false).await;
}

#[tokio::test]
async fn spill_after_config_sync_queues_until_peer_is_released() {
    check_spill_after_config_sync(true).await;
}

async fn check_spill_after_config_sync(peer_busy: bool) {
    use scheduler_proto::{AffinityWhy, ConfigSyncRequest, QueueKind, SessionOverflowPolicy};
    use std::time::Duration;

    let engine = SchedulerEngine::new(EngineOptions::default());
    let mut cfg = two_vms(false, true);
    let pool = &mut cfg.config_snapshot.pools[0];
    pool.session_overflow_policy = SessionOverflowPolicy::WaitThenSpill;
    pool.session_busy_wait_ms = 40;
    pool.queue_wait_ms = 2_000;
    pool.queue_max = 2;
    let mut snapshot = cfg.config_snapshot.clone();
    engine.bootstrap(cfg);
    let mut sync = |version| {
        snapshot.config_version = version;
        assert!(
            engine
                .sync_config(ConfigSyncRequest {
                    config_version: version,
                    config_snapshot: snapshot.clone(),
                })
                .applied
        );
    };

    let mut home = request("A", "sticky", None);
    home.exclude_nodes.push("claude_vm:B".into());
    assert_eq!(
        turn(&engine, home.clone(), ReleaseOutcome::Ok).await,
        "claude_vm:A"
    );
    home.session_id = "holder".into();
    home.request_id = "holder".into();
    committed(&engine, home).await;
    let peer = if peer_busy {
        Some(committed(&engine, request("A", "peer", None)).await)
    } else {
        None
    };
    let mut req = request("A", "sticky", None);
    req.request_id = "returning".into();
    req.no_queue = false;
    let mut pending = std::pin::pin!(engine.acquire(req));
    tokio::select! {
        biased;
        result = &mut pending => panic!("expected a home wait, got {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    sync(2);
    tokio::time::sleep(Duration::from_millis(60)).await;
    // Poll past the first timeout before the next sync. A repeated home
    // wait would now invalidate the second selection as well.
    let result = tokio::select! {
        biased;
        result = &mut pending => Some(result),
        _ = tokio::task::yield_now() => None,
    };
    let depth = engine.live_snapshot().pools[0].queue_depth;
    sync(3);
    if let Some(lease_id) = peer {
        engine.release(ReleaseRequest {
            lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    let lease = match result {
        Some(result) => result,
        None => pending.await,
    }
    .unwrap();
    assert_eq!(lease.selected_node.node_key, "claude_vm:B");
    if peer_busy {
        assert_eq!(depth, 1);
        assert_eq!(lease.explain.queue_kind, Some(QueueKind::Capacity));
        assert_eq!(
            lease.explain.affinity.why,
            Some(AffinityWhy::PoolFullQueueWake)
        );
    } else {
        assert_eq!(lease.explain.config_version, 2);
        assert_eq!(
            lease.explain.affinity.why,
            Some(AffinityWhy::SessionSpillBusy)
        );
    }
    assert_eq!(engine.live_snapshot().pools[0].queue_depth, 0);
}

#[tokio::test]
async fn local_config_change_during_selection_replans_on_current_members() {
    #[derive(Debug, Default)]
    struct SyncClock {
        engine: std::sync::OnceLock<std::sync::Weak<SchedulerEngine>>,
        synced: std::sync::atomic::AtomicBool,
    }
    impl crate::Clock for SyncClock {
        fn now_ms(&self) -> u64 {
            // The first clock read under the session gate is inside plan_round,
            // after it has chosen its snapshot but before the first reservation.
            if let Some(engine) = self.engine.get().and_then(std::sync::Weak::upgrade)
                && !self.synced.load(Ordering::SeqCst)
                && engine
                    .session_gates
                    .peek(&ScopedSessionKey::for_api_key(
                        "p",
                        ModelFamily::Claude,
                        "A",
                        "new",
                    ))
                    .0
                && !self.synced.swap(true, Ordering::SeqCst)
            {
                let mut next = two_vms(false, true).config_snapshot;
                next.config_version = 2;
                next.pools[0].members.remove(0);
                assert!(
                    engine
                        .sync_config(scheduler_proto::ConfigSyncRequest {
                            config_version: 2,
                            config_snapshot: next,
                        })
                        .applied
                );
            }
            1_800_000_000_000
        }
    }
    let clock = Arc::new(SyncClock::default());
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    engine.bootstrap(two_vms(false, true));
    clock.engine.set(Arc::downgrade(&engine)).unwrap();
    let lease = engine.acquire(request("A", "new", None)).await.unwrap();
    assert_eq!(lease.explain.config_version, 2);
    assert_eq!(lease.selected_node.node_key, "claude_vm:B");
    assert_eq!(engine.leases.len(), 1);
}

async fn committed(engine: &SchedulerEngine, req: AcquireRequest) -> scheduler_proto::LeaseId {
    let lease_id = engine.acquire(req).await.unwrap().lease_id;
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: lease_id.clone()
            })
            .committed
    );
    lease_id
}

#[tokio::test]
async fn joint_pool_wait_displays_one_child_on_the_first_verified_pool() {
    for codex in [false, true] {
        for sticky in [false, true] {
            for direct in [false, true] {
                let mut cfg = two_vms(codex, sticky);
                let snap = &mut cfg.config_snapshot;
                snap.pools[0].queue_max = 8;
                snap.pools[0].queue_wait_ms = 3000;
                let mut q = snap.pools[0].clone();
                q.id = "q".into();
                q.main_pool = None;
                q.members.remove(0);
                snap.pools[0].members.pop();
                snap.pools[0].fallback_pool_id = Some(q.id.clone());
                snap.pools.push(q);
                let engine = SchedulerEngine::new(EngineOptions::default());
                engine.bootstrap(cfg);
                let mut parent = platform_request(codex, "P", None);
                parent.api_key_scope.allowed_pool_ids.push("q".into());
                committed(&engine, parent.clone()).await;
                parent.request_id = "second-parent".into();
                if direct {
                    parent.origin_pool_id = "q".into();
                } else {
                    parent.skip_session_gate = true;
                }
                let second = committed(&engine, parent).await;
                let mut child = platform_request(codex, "C", Some("P"));
                child.api_key_scope.allowed_pool_ids.push("q".into());
                child.no_queue = false;
                let mut pending = std::pin::pin!(engine.acquire(child));
                tokio::select! {
                    biased;
                    result = &mut pending => panic!("unexpected {result:?}"),
                    _ = tokio::task::yield_now() => {}
                }
                let live = engine.live_snapshot();
                assert!(live.pools.iter().all(|p| p.queue_depth == 1));
                assert!(live.nodes.iter().all(|n| n.session_queue_depth == 0));
                assert_eq!(node_counts(&live.nodes[0]), (1, 0, 0, 1));
                assert_eq!(node_counts(&live.nodes[1]), (1, 0, 0, 0));
                engine.release(ReleaseRequest {
                    lease_id: second,
                    outcome: ReleaseOutcome::Ok,
                    ..Default::default()
                });
                assert_eq!(pending.await.unwrap().selected_node.node_id, "B");
                let live = engine.live_snapshot();
                assert_eq!(node_counts(&live.nodes[0]), (1, 0, 0, 0));
                assert_eq!(node_counts(&live.nodes[1]), (1, 0, u32::from(sticky), 0));
            }
        }
    }
}

#[tokio::test]
async fn fallback_pool_charges_children_to_its_own_verified_root() {
    let mut results = Vec::new();
    for codex in [false, true] {
        for sticky in [false, true] {
            for limit in [0, 1] {
                let mut cfg = two_vms(codex, sticky);
                let snap = &mut cfg.config_snapshot;
                snap.nodes[1].capacity.max_concurrency = 8;
                snap.nodes[1].capacity.max_subagents_per_session = Some(limit);
                let mut q = snap.pools[0].clone();
                q.id = "q".into();
                q.main_pool = None;
                q.members.remove(0);
                snap.pools[0].members.pop();
                snap.pools[0].fallback_pool_id = Some(q.id.clone());
                snap.pools.push(q);
                let engine = SchedulerEngine::new(EngineOptions::default());
                engine.bootstrap(cfg);
                let input = |id, parent| {
                    let mut req = platform_request(codex, id, parent);
                    req.api_key_scope.allowed_pool_ids.push("q".into());
                    req
                };
                committed(&engine, input("Other", None)).await;
                committed(&engine, input("P", None)).await;
                let child = engine.acquire(input("C", Some("P"))).await;
                let live = engine.live_snapshot();
                assert_eq!(node_counts(&live.nodes[0]), (1, 0, 0, 0));
                results.push((child.is_ok(), node_counts(&live.nodes[1])));
            }
        }
    }
    assert_eq!(
        results,
        [(false, (1, 0, 0, 0)), (true, (1, 0, 1, 0))].repeat(4)
    );
}

async fn race_release_and_delete(engine: &SchedulerEngine, round: usize, controlled: bool) {
    use scheduler_proto::{ScopedSessionKey, StickyQuery, StickyScopeKind};
    let mut req = request("A", "P", None);
    req.request_id = format!("round-{round}").into();
    let lease_id = engine.acquire(req).await.unwrap().lease_id;
    assert!(
        engine
            .commit(scheduler_proto::CommitRequest {
                lease_id: lease_id.clone()
            })
            .committed
    );
    let query = StickyQuery {
        pool_id: Some("p".into()),
        scope_kind: Some(StickyScopeKind::Session),
        session_id: Some("P".into()),
        ..Default::default()
    };
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let delete = scope.spawn(|| {
            barrier.wait();
            // If publication owns the shard, let it finish first. Otherwise
            // force deletion to complete inside the old publication gap.
            let key = ScopedSessionKey::for_api_key("p", ModelFamily::Claude, "A", "P");
            let locked = controlled && engine.session_sticks.try_get(&key).is_locked();
            if locked {
                barrier.wait();
            }
            let deleted = engine.delete_sticky(&query).deleted;
            if controlled && !locked {
                barrier.wait();
            }
            deleted
        });
        if controlled {
            assert!(engine.release_with_publish_hook(
                &lease_id,
                ReleaseOutcome::Ok,
                None,
                None,
                None,
                || {
                    barrier.wait();
                    barrier.wait();
                }
            ));
        } else {
            barrier.wait();
            for _ in 0..round % 160 {
                std::hint::spin_loop();
            }
            assert!(
                engine
                    .release(ReleaseRequest {
                        lease_id,
                        outcome: ReleaseOutcome::Ok,
                        ..Default::default()
                    })
                    .released
            );
        }
        assert_eq!(delete.join().unwrap(), 1);
    });
    assert_eq!(engine.query_sticky(&query).total, 0);
    let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
    assert_eq!(
        (
            seat_counts(engine),
            batch.sticky_upserts.len(),
            batch.sticky_deletes.len()
        ),
        ((0, 0, 0, 0), 0, 1),
        "round {round}"
    );
    engine
        .drain_persistence(DrainRequest {
            ack_batch_id: batch.batch_id,
            ack_only: true,
            ..Default::default()
        })
        .unwrap();
}

#[tokio::test]
async fn delete_during_success_publication_wins() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    race_release_and_delete(&engine, 0, true).await;
}

#[tokio::test]
async fn release_delete_race_stress() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    for round in 0..1024 {
        race_release_and_delete(&engine, round, false).await;
    }
}

#[tokio::test]
async fn session_gate_waiters_observe_shrunk_vm_limits() {
    let mut results = Vec::new();
    for codex in [false, true] {
        let config = if codex { codex_boot } else { boot };
        let input = |id, parent| {
            if codex {
                codex_request(id, parent)
            } else {
                request("A", id, parent)
            }
        };
        for parent in [None, Some("P")] {
            let engine = SchedulerEngine::new(EngineOptions::default());
            engine.bootstrap(config(3));
            let mut q = input("Q", parent);
            let mut leases = Vec::new();
            for req in [input("P", None), q.clone()] {
                let lease = engine.acquire(req).await.unwrap();
                assert!(
                    engine
                        .commit(scheduler_proto::CommitRequest {
                            lease_id: lease.lease_id.clone()
                        })
                        .committed
                );
                leases.push(lease.lease_id);
            }
            q.request_id = "waiting-Q".into();
            let mut waiting = std::pin::pin!(engine.acquire(q));
            tokio::select! { biased; result = &mut waiting => panic!("unexpected {result:?}"), _ = tokio::task::yield_now() => {} }
            assert_eq!(engine.live_snapshot().nodes[0].session_queue_depth, 1);
            if parent.is_some() {
                assert_eq!(seat_counts(&engine), (1, 0, 1, 1));
            }
            let mut config_snapshot = config(1).config_snapshot;
            config_snapshot.nodes[0].capacity.max_subagents_per_session = Some(0);
            assert!(
                engine
                    .sync_config(scheduler_proto::ConfigSyncRequest {
                        config_version: 2,
                        config_snapshot
                    })
                    .applied
            );
            engine.release(ReleaseRequest {
                lease_id: leases.pop().unwrap(),
                outcome: ReleaseOutcome::Aborted,
                ..Default::default()
            });
            results.push((waiting.await.is_err(), seat_counts(&engine)));
        }
    }
    assert_eq!(results, [(true, (1, 0, 0, 0)); 4]);
}

#[tokio::test]
async fn codex_parent_needs_an_online_or_held_root() {
    for (outcome, elapsed, children) in [
        (ReleaseOutcome::Ok, 500, 1),
        (ReleaseOutcome::Ok, 1350, 0),
        (ReleaseOutcome::Aborted, 0, 0),
    ] {
        let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        let mut cfg = codex_boot(1);
        cfg.config_snapshot.pools[0].unbound_idle_first_window_seconds = 1;
        engine.bootstrap(cfg);
        turn(&engine, codex_request("P", None), outcome).await;
        clock.advance_ms(elapsed);
        engine.acquire(codex_request("C", Some("P"))).await.unwrap();
        let live = &engine.live_snapshot().nodes[0];
        assert_eq!(
            live.sessions
                .iter()
                .map(|s| s.subagents_running)
                .sum::<u32>(),
            children
        );
    }
}

#[tokio::test]
async fn online_shrink_trims_each_successful_release() {
    for codex in [false, true] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        let config = if codex { codex_boot } else { boot };
        engine.bootstrap(config(3));
        let mut leases = Vec::new();
        for id in ["P", "Q", "R"] {
            let req = if codex {
                codex_request(id, None)
            } else {
                request("A", id, None)
            };
            let lease = engine.acquire(req).await.unwrap();
            assert!(
                engine
                    .commit(scheduler_proto::CommitRequest {
                        lease_id: lease.lease_id.clone()
                    })
                    .committed
            );
            leases.push(lease.lease_id);
        }
        let mut config_snapshot = config(1).config_snapshot;
        config_snapshot.config_version = 2;
        assert!(
            engine
                .sync_config(scheduler_proto::ConfigSyncRequest {
                    config_version: 2,
                    config_snapshot
                })
                .applied
        );
        for (lease_id, expected) in leases
            .into_iter()
            .zip([(2, 0), (1, 0), (0, u32::from(codex))])
        {
            engine.release(ReleaseRequest {
                lease_id,
                outcome: ReleaseOutcome::Ok,
                ..Default::default()
            });
            let node = &engine.live_snapshot().nodes[0];
            assert_eq!(
                (node.online_sessions.unwrap(), node.held_sessions.unwrap()),
                expected
            );
        }
    }
}

#[tokio::test]
async fn codex_recent_history_never_reserves_a_seat() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    let mut cfg = codex_boot(1);
    cfg.config_snapshot.pools[0].session_sticky_enabled = false;
    engine.bootstrap(cfg);
    for id in ["P", "Q"] {
        turn(&engine, codex_request(id, None), ReleaseOutcome::Ok).await;
    }
    let recent = &engine.live_snapshot().nodes[0];
    assert_eq!((recent.active_sessions, recent.sessions.len()), (0, 2));
    assert_eq!(
        recent
            .sessions
            .iter()
            .filter(|s| s.held_until_ms.is_some())
            .count(),
        0
    );
    assert_eq!(
        (recent.online_sessions, recent.held_sessions),
        (Some(0), Some(0))
    );
    engine.acquire(codex_request("R", None)).await.unwrap();
    let active = &engine.live_snapshot().nodes[0];
    assert_eq!((active.active_sessions, active.sessions.len()), (1, 3));
    assert_eq!(
        (active.online_sessions, active.held_sessions),
        (Some(1), Some(0))
    );
}

#[tokio::test]
async fn codex_unlimited_window_counts_and_expires_300_sessions() {
    let clock = Arc::new(crate::ManualClock::new(1_800_000_000_000));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    let mut cfg = codex_boot(0);
    cfg.config_snapshot.pools[0].unbound_idle_first_window_seconds = 300;
    cfg.config_snapshot.pools[0].session_ttl_seconds = 600;
    cfg.config_snapshot.nodes[0].capacity.max_primary_sessions = None;
    engine.bootstrap(cfg);
    let started = std::time::Instant::now();
    for id in 0..300 {
        let req = codex_request(&format!("session-{id}"), None);
        turn(&engine, req, ReleaseOutcome::Ok).await;
        clock.advance_ms(1);
    }
    eprintln!("300 Codex turns: {:?}", started.elapsed());
    let node = &engine.live_snapshot().nodes[0];
    assert_eq!(
        (node.online_sessions.unwrap(), node.held_sessions.unwrap()),
        (0, 300)
    );
    clock.advance_ms(299_750);
    engine.reap_expired();
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 249);
    clock.advance_ms(250);
    engine.reap_expired();
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions.unwrap(), 0);
}
