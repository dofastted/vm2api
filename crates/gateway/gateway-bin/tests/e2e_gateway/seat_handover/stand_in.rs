use super::*;

const T: u64 = 1_800_000_000_000;

#[derive(Clone, Copy, Debug)]
pub(super) enum Route {
    Spill { affinity_first: bool },
    Downgrade,
    Direct,
}

impl Route {
    pub(super) fn topology(self, codex: bool) -> Value {
        if matches!(self, Self::Spill { .. }) {
            let mut topology = seat_topology(codex, 4, true, &[]);
            let config = &mut topology["config_snapshot"];
            config["nodes"][0]["capacity"]["max_concurrency"] = json!(1);
            config["pools"][0]["machine_sticky_enabled"] = json!(true);
            config["pools"][0]["intra_tier_strategy"] = json!("cache_first");
            return topology;
        }
        let mut topology = two_pool_topology(codex, false);
        topology["config_snapshot"]["pools"][1]["pool_role"] = json!("downgrade");
        topology
    }

    pub(super) fn request(self, codex: bool, id: &str) -> AcquireRequest {
        let mut req = seat_request(codex, id);
        req.session_affinity_first = true;
        match self {
            Self::Spill { affinity_first } => {
                req.session_affinity_first = affinity_first;
                match id {
                    "home" => {
                        req.session_id = "S".into();
                        req.machine_id = Some("M".into());
                        req.exclude_nodes = pinned(codex, id, "A", "B").exclude_nodes;
                    }
                    "parent" => req.machine_id = Some("M".into()),
                    _ => req.exclude_nodes = pinned(codex, id, "A", "A").exclude_nodes,
                }
            }
            Self::Downgrade => req.jev_downgrade_pool_id = Some("q".into()),
            Self::Direct => {}
        }
        req
    }
}

#[tokio::test]
async fn first_machine_spill_and_jev_parent_survive_pg_restart() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for route in [
            Route::Spill {
                affinity_first: true,
            },
            Route::Spill {
                affinity_first: false,
            },
            Route::Downgrade,
            Route::Direct,
        ] {
            let Some(pg) = TestPg::open("seat_spill").await else {
                return;
            };
            super::super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1")
                .await;
            let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
            let new_engine = || {
                let engine = SchedulerEngine::with_clock(
                    EngineOptions::default(),
                    Arc::new(ManualClock::new(T)),
                );
                assert!(
                    engine
                        .bootstrap(serde_json::from_value(route.topology(codex)).unwrap())
                        .bootstrapped
                );
                engine
            };
            let engine = new_engine();
            let spill = matches!(route, Route::Spill { .. });
            let home = if spill {
                let lease_id = engine
                    .acquire(route.request(codex, "home"))
                    .await
                    .unwrap()
                    .lease_id;
                assert!(
                    engine
                        .commit(CommitRequest {
                            lease_id: lease_id.clone()
                        })
                        .committed
                );
                Some(lease_id)
            } else {
                None
            };
            let lease = engine
                .acquire(route.request(codex, if spill { "parent" } else { "first" }))
                .await
                .unwrap();
            assert_eq!(lease.stood_in, !matches!(route, Route::Direct));
            finish_parent(&engine, lease.lease_id);
            if let Some(id) = home {
                assert!(
                    engine
                        .release(
                            serde_json::from_value(json!({"lease_id":id,"outcome":"ok"})).unwrap()
                        )
                        .released
                );
            }
            assert_eq!(flush(&engine, &store).await, if spill { 3 } else { 1 });
            assert_eq!(engine.health().dirty_deltas, 0);
            let rows = store.load_active_sticky_bindings(T).await.unwrap();
            let row = rows.iter().find(|r| r.identity_id == "P").unwrap();
            assert_eq!(row.node_id, if spill { "B" } else { "A" });
            assert_eq!(
                row.pool_id,
                if matches!(route, Route::Downgrade) {
                    "q"
                } else {
                    "p"
                }
            );
            assert!(row.is_primary && row.generation == 1 && row.stood_in == lease.stood_in);
            assert_eq!(
                row.stand_in_node.as_ref(),
                lease.stood_in.then_some(&row.node_key)
            );
            assert_eq!(
                (row.idle_since_ms, row.held_until_ms),
                (Some(T), Some(T + 30_000))
            );
            let cold = new_engine();
            gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
                .await
                .unwrap();
            let previous = new_engine();
            let mut old_rows = rows.clone();
            for old in &mut old_rows {
                old.stand_in_node = None;
            }
            previous.hydrate_persisted_state(&old_rows, &[], &[]);
            for (phase, scheduler) in [("hot", &engine), ("cold", &cold), ("previous", &previous)] {
                let counts = || {
                    let nodes = seat_counts(scheduler);
                    if spill {
                        assert_eq!(nodes[0], HELD);
                    }
                    nodes[usize::from(spill)]
                };
                let before = counts();
                let status = scheduler
                    .acquire(child_of_p(route.request(codex, phase)))
                    .await
                    .map_or_else(|e| e.http_status_code(), |_| 200);
                let result = (before, status, counts());
                if result != DENIED {
                    failures.push((codex, route, phase, result));
                    continue;
                }
                let next = scheduler
                    .acquire(route.request(codex, "next"))
                    .await
                    .unwrap();
                assert_eq!(next.stood_in, lease.stood_in);
                assert_eq!(next.selected_node.node_key, row.node_key);
                finish_parent(scheduler, next.lease_id);
                assert_eq!(counts(), HELD);
            }
            pg.cleanup().await;
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn first_machine_spill_survives_gateway_promotion() {
    let Some(pg) = TestPg::open("spill_promote").await else {
        return;
    };
    let tmp = TempDir::new("spill-promote");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let mut leader = Gateway::start(&tmp, &pg, "leader").await;
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    let route = Route::Spill {
        affinity_first: true,
    };
    let mut topology = route.topology(false);
    leader.call("bootstrap", topology.clone()).await;
    topology["role"] = json!("standby");
    standby.call("bootstrap", topology).await;
    let lease = leader
        .call("schedule/acquire", json!(route.request(false, "home")))
        .await;
    let id = &lease["lease_id"];
    assert_eq!(
        leader.call("schedule/commit", json!({"lease_id":id})).await["committed"],
        true
    );
    leader.publish_request(route.request(false, "parent")).await;
    assert_eq!(
        leader
            .call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
            .await["released"],
        true
    );
    leader.wait_flush().await;
    async fn probe(gateway: &Gateway, route: Route, id: &str) -> ([u64; 4], StatusCode, [u64; 4]) {
        let child = child_of_p(route.request(false, id));
        assert_eq!(gateway.counts().await, [0, 1, 0, 0]);
        let before = gateway.counts_at(1).await;
        let (status, _) = gateway.request("schedule/acquire", json!(child)).await;
        assert_eq!(gateway.counts().await, [0, 1, 0, 0]);
        (before, status, gateway.counts_at(1).await)
    }
    let hot = probe(&leader, route, "hot").await;
    leader.signal(libc::SIGUSR1, "handover-released").await;
    leader.child.kill().await.unwrap();
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let promoted = probe(&standby, route, "promoted").await;
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    assert_eq!(
        hot,
        ([0, 1, 0, 0], StatusCode::SERVICE_UNAVAILABLE, [0, 1, 0, 0])
    );
    assert_eq!(promoted, hot);
}
