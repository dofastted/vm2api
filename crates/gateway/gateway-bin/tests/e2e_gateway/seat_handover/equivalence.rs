use super::stand_in::Route;
use super::*;
use scheduler_proto::{LeaseId, ReleaseOutcome, ReleaseRequest};

const P: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const C: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const G: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const S: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const CHILD: &str = "b1927721-6a8d-4f8c-aab6-dde718785598";
const GRANDCHILD: &str = "beeb8f8e-dfc8-4517-924d-5bb195b8a6dc";

fn turn(mut req: AcquireRequest, id: &str, parent: Option<&str>, derived: bool) -> AcquireRequest {
    req.session_id = id.into();
    req.parent_session_id = parent.map(Into::into);
    if derived {
        req.raw_session_id = Some(id.into());
        req.session_id_source = Some("subagent".into());
        req.session_id = match id {
            C => CHILD,
            G => GRANDCHILD,
            _ => unreachable!(),
        }
        .into();
    }
    req
}

fn policy(topology: &mut Value, sticky: bool, children: u32) {
    topology["config_snapshot"]["pools"][0]["session_sticky_enabled"] = json!(sticky);
    topology["config_snapshot"]["nodes"][0]["capacity"]["max_subagents_per_session"] =
        json!(children);
}

fn version(topology: &mut Value, v: u64) {
    topology["config_version"] = json!(v);
    topology["config_snapshot"]["config_version"] = json!(v);
}

fn release(engine: &SchedulerEngine, lease_id: LeaseId, outcome: ReleaseOutcome) {
    assert!(
        engine
            .release(ReleaseRequest {
                lease_id,
                outcome,
                ..Default::default()
            })
            .released
    );
}

async fn commit(engine: &SchedulerEngine, req: AcquireRequest) -> LeaseId {
    let id = engine.acquire(req).await.unwrap().lease_id;
    assert!(
        engine
            .commit(CommitRequest {
                lease_id: id.clone()
            })
            .committed
    );
    id
}

fn engine(topology: &Value, clock: &Arc<ManualClock>) -> Arc<SchedulerEngine> {
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        clock.clone(),
    ));
    assert!(
        engine
            .bootstrap(serde_json::from_value(topology.clone()).unwrap())
            .bootstrapped
    );
    engine
}

struct Model {
    pg: TestPg,
    store: Arc<SchedulerPersistenceStore>,
    clock: Arc<ManualClock>,
    hot: Arc<SchedulerEngine>,
    topology: Value,
    codex: bool,
    route: Route,
}

impl Model {
    async fn new(codex: bool, route: Route, topology: Value) -> Option<Self> {
        let pg = TestPg::open("seat_equiv").await?;
        super::super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pg.pool.clone(),
        )));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let hot = engine(&topology, &clock);
        Some(Self {
            pg,
            store,
            clock,
            hot,
            topology,
            codex,
            route,
        })
    }

    fn sync(&mut self) {
        let next = self.topology["config_version"].as_u64().unwrap() + 1;
        version(&mut self.topology, next);
        assert!(
            self.hot
                .sync_config(serde_json::from_value(self.topology.clone()).unwrap())
                .applied
        );
    }

    async fn restore(&self) -> Arc<SchedulerEngine> {
        flush(&self.hot, &self.store).await;
        assert_eq!(self.hot.health().dirty_deltas, 0);
        let cold = engine(&self.topology, &self.clock);
        gateway_bin::hydrate_scheduler_state_from_store(&cold, &self.store, "seat-equivalence")
            .await
            .unwrap();
        cold
    }

    // Probe leases have unique request IDs and are aborted before commit. Include
    // any resulting capacity eviction in the next step's hot history.
    async fn compare(&self, seed: u64, step: usize, op: u64) {
        let cold = self.restore().await;
        for (id, parent) in [(C, Some(P)), (G, Some(C)), (S, Some(P)), ("new", None)] {
            let request = self
                .route
                .request(self.codex, &format!("probe-{step}-{id}"));
            let req = turn(request, id, parent, !self.codex && matches!(id, C | G));
            let hot = observe(&self.hot, req.clone()).await;
            let restored = observe(&cold, req).await;
            assert_eq!(
                hot, restored,
                "codex={} seed={seed} step={step} op={op} probe={id}",
                self.codex
            );
        }
    }

    async fn step(&mut self, step: usize, n: u64) {
        let op = n % 16;
        let request = self.route.request(self.codex, &format!("turn-{step}"));
        match op {
            0..=7 => {
                let req = match op {
                    1 => turn(request, C, None, false),
                    2 | 3 => turn(request, C, Some(P), op == 3),
                    4 => turn(request, G, Some(C), !self.codex),
                    _ => turn(request, P, None, false),
                };
                if let Ok(lease) = self.hot.acquire(req).await {
                    let lease_id = lease.lease_id;
                    if op == 6 {
                        assert!(self.hot.release(uncommitted_529(lease_id)).released);
                    } else {
                        assert!(
                            self.hot
                                .commit(CommitRequest {
                                    lease_id: lease_id.clone()
                                })
                                .committed
                        );
                        release(
                            &self.hot,
                            lease_id,
                            if op == 5 {
                                ReleaseOutcome::Error
                            } else {
                                ReleaseOutcome::Ok
                            },
                        );
                    }
                }
            }
            8..=11 => {
                let config = &mut self.topology["config_snapshot"];
                for pool in config["pools"].as_array_mut().unwrap() {
                    if op == 8 {
                        pool["session_sticky_enabled"] =
                            json!(!pool["session_sticky_enabled"].as_bool().unwrap());
                    } else if op == 9 {
                        pool["session_ttl_seconds"] = json!([0, 10, 60][n as usize / 16 % 3]);
                    }
                }
                for node in config["nodes"].as_array_mut().unwrap() {
                    let limit = n / 16 % 3;
                    if op == 10 {
                        node["capacity"]["max_primary_sessions"] = json!(limit + 1);
                    } else if op == 11 {
                        node["capacity"]["max_subagents_per_session"] = json!(limit);
                    }
                }
                self.sync();
            }
            12 => {
                self.clock
                    .advance_ms([1000, 10_000, 31_000, 60_001][n as usize / 16 % 4]);
                self.hot.reap_expired();
            }
            13 => {
                let path = panel::web_path(self.codex)
                    .replace("identity_id=P", &format!("identity_id={P}"));
                panel::panel(&self.pg, panel::hooks(&self.hot, &self.store), &path).await;
            }
            _ => {
                let mut query = StickyQuery::default();
                if op == 14 {
                    query.pool_id = Some("p".into());
                } else {
                    query.node_key = Some(
                        if self.codex {
                            "codex_vm:A"
                        } else {
                            "claude_vm:A"
                        }
                        .into(),
                    );
                }
                self.hot.delete_sticky(&query);
            }
        }
    }
}

async fn observe(
    engine: &SchedulerEngine,
    req: AcquireRequest,
) -> (Vec<[u32; 4]>, u16, Vec<[u32; 4]>) {
    let before = seat_counts(engine);
    match engine.acquire(req).await {
        Ok(lease) => {
            let after = seat_counts(engine);
            release(engine, lease.lease_id, ReleaseOutcome::Aborted);
            (before, 200, after)
        }
        Err(e) => (before, e.http_status_code(), seat_counts(engine)),
    }
}

#[tokio::test]
async fn generated_hot_cold() {
    let seeds = std::env::var("SEAT_MODEL_SEEDS").map_or(8, |s| s.parse::<u64>().unwrap());
    assert!(seeds >= 8);
    for codex in [false, true] {
        for seed in 0..seeds {
            let route = match seed % 4 {
                0 => Route::Spill {
                    affinity_first: seed % 8 == 0,
                },
                1 => Route::Downgrade,
                _ => Route::Direct,
            };
            let Some(mut model) = Model::new(codex, route, route.topology(codex)).await else {
                return;
            };
            if matches!(route, Route::Spill { .. }) {
                let home = commit(&model.hot, route.request(codex, "home")).await;
                let req = turn(route.request(codex, "parent"), P, None, false);
                let lease = model.hot.acquire(req).await.unwrap();
                assert!(lease.stood_in);
                finish_parent(&model.hot, lease.lease_id);
                release(&model.hot, home, ReleaseOutcome::Ok);
            } else {
                let req = turn(route.request(codex, "parent"), P, None, false);
                let lease = model.hot.acquire(req).await.unwrap();
                assert_eq!(lease.stood_in, matches!(route, Route::Downgrade));
                finish_parent(&model.hot, lease.lease_id);
            }
            model.compare(seed, 0, 0).await;
            let mut n = seed + 1;
            for step in 1..=32 {
                n ^= n << 13;
                n ^= n >> 7;
                n ^= n << 17;
                model.clock.advance_ms(1);
                model.step(step, n).await;
                model.compare(seed, step, n % 16).await;
            }
            model.pg.cleanup().await;
        }
    }
    eprintln!("hot/cold: {seeds} seeds x 2 platforms x 33 checkpoints x 4 probes");
}

#[tokio::test]
async fn link_only_and_alias_collision() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for case in ["off", "toggle", "on", "explicit", "missing-parent"] {
            let alias = matches!(case, "explicit" | "missing-parent");
            for limit in [0, 1] {
                let mut topology = seat_topology(codex, 4, false, &[]);
                policy(
                    &mut topology,
                    case != "off",
                    if alias || limit == 1 { 1 } else { 2 },
                );
                let Some(mut m) = Model::new(codex, Route::Direct, topology).await else {
                    return;
                };
                let req = |name| seat_request(codex, name);
                if alias {
                    let first = turn(
                        req("first"),
                        C,
                        (case == "missing-parent").then_some(P),
                        false,
                    );
                    finish_parent(&m.hot, m.hot.acquire(first).await.unwrap().lease_id);
                    m.compare(0, 0, 1).await;
                    m.clock.advance_ms(31_000);
                    m.hot.reap_expired();
                    m.compare(0, 1, 12).await;
                }
                let parent = commit(&m.hot, turn(req("p1"), P, None, false)).await;
                if alias {
                    release(&m.hot, parent.clone(), ReleaseOutcome::Ok);
                    m.compare(0, 2, 0).await;
                } else if case == "toggle" {
                    policy(&mut m.topology, false, 1);
                    m.sync();
                }
                m.clock.advance_ms(1000);
                let child = turn(req("child"), C, Some(P), !codex || alias);
                let id = commit(&m.hot, child.clone()).await;
                assert_eq!(seat_counts(&m.hot), [[1, 0, 1, 0]]);
                release(&m.hot, id, ReleaseOutcome::Ok);
                m.clock.advance_ms(1000);
                if !alias && limit == 1 {
                    release(&m.hot, parent.clone(), ReleaseOutcome::Ok);
                    m.clock.advance_ms(3000);
                }
                policy(&mut m.topology, true, limit);
                m.sync();
                if !alias && limit == 0 {
                    release(&m.hot, parent, ReleaseOutcome::Ok);
                }
                if case == "off" || (case == "toggle" && limit == 1) {
                    let p2 = turn(req("p2"), P, None, false);
                    finish_parent(&m.hot, m.hot.acquire(p2).await.unwrap().lease_id);
                }
                if limit == 1 {
                    m.clock.advance_ms(5000);
                }
                let cold = m.restore().await;
                let mut direct = child;
                direct.request_id = "direct".into();
                for engine in [&m.hot, &cold] {
                    assert_eq!(seat_counts(engine), [HELD]);
                    if limit == 1 {
                        engine
                            .acquire(turn(req("sibling"), S, Some(P), false))
                            .await
                            .unwrap();
                    }
                    assert_eq!(observe(engine, direct.clone()).await.1, 503);
                }
                let grandchild = turn(req("grandchild"), G, Some(C), !codex || alias);
                let hot = observe(&m.hot, grandchild.clone()).await;
                let restored = observe(&cold, grandchild).await;
                assert_eq!(hot.1, 503);
                if hot != restored {
                    failures.push((codex, case, limit, hot, restored));
                }
                if alias && limit == 0 {
                    // A previous binary only wrote sticky rows. Its PG scan can
                    // return the explicit ID either before or after the alias.
                    let mut rows = m
                        .store
                        .load_active_sticky_bindings(m.clock.current_ms())
                        .await
                        .unwrap();
                    for _ in 0..2 {
                        let previous = engine(&m.topology, &m.clock);
                        previous.hydrate_persisted_state(&rows, &[], &[]);
                        let probe = turn(req("previous"), G, Some(C), true);
                        assert_eq!(observe(&previous, probe).await.1, 503);
                        rows.reverse();
                    }
                    assert_eq!(
                        m.hot
                            .delete_sticky(&StickyQuery {
                                session_id: Some(C.into()),
                                ..Default::default()
                            })
                            .deleted,
                        1
                    );
                    let cold = m.restore().await;
                    for side in [&m.hot, &cold] {
                        let probe = turn(req("after-delete"), G, Some(C), true);
                        assert_eq!(observe(side, probe).await.1, 503);
                    }
                }
                m.pg.cleanup().await;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn link_only_expiry_and_reset_during_turn() {
    for codex in [false, true] {
        for reset in [false, true] {
            let mut topology = seat_topology(codex, 4, false, &[]);
            policy(&mut topology, false, 2);
            topology["config_snapshot"]["pools"][0]["session_ttl_seconds"] = json!(10);
            let Some(mut m) = Model::new(codex, Route::Direct, topology).await else {
                return;
            };
            // Exercise expiry well behind the database host's wall clock.
            m.clock.set(1_700_000_000_000);
            let request = |id: &str| seat_request(codex, id);
            let parent = commit(&m.hot, turn(request("p1"), P, None, false)).await;
            let req = turn(request("child"), C, Some(P), !codex);
            let child = commit(&m.hot, req.clone()).await;
            flush(&m.hot, &m.store).await;
            assert!(
                m.store
                    .load_active_sticky_bindings(m.clock.current_ms())
                    .await
                    .unwrap()
                    .is_empty()
            );
            if reset {
                m.hot.delete_sticky(&StickyQuery {
                    session_id: Some(req.session_id),
                    ..Default::default()
                });
            }
            release(&m.hot, child, ReleaseOutcome::Ok);
            release(&m.hot, parent, ReleaseOutcome::Ok);
            policy(&mut m.topology, true, 0);
            m.topology["config_snapshot"]["pools"][0]["session_ttl_seconds"] = json!(60);
            m.sync();
            let root = commit(&m.hot, turn(request("p2"), P, None, false)).await;
            release(&m.hot, root, ReleaseOutcome::Ok);
            for delay in [9_999, 1] {
                m.clock.advance_ms(delay);
                m.hot.reap_expired();
                let cold = m.restore().await;
                for side in [&m.hot, &cold] {
                    let req = turn(request(&format!("probe-{delay}")), G, Some(C), !codex);
                    let expected = if reset || delay == 1 { 200 } else { 503 };
                    assert_eq!(
                        observe(side, req).await.1,
                        expected,
                        "codex={codex} reset={reset} delay={delay}"
                    );
                }
            }
            m.pg.cleanup().await;
        }
    }
}

#[tokio::test]
async fn claude_grandchild_after_promotion() {
    for collision in [false, true] {
        let Some(pg) = TestPg::open("seat_link_promote").await else {
            return;
        };
        let tmp = TempDir::new("seat-link-promote");
        fs::create_dir(tmp.path.join("data")).unwrap();
        let mut leader = Gateway::start(&tmp, &pg, "leader").await;
        let mut standby = Gateway::start(&tmp, &pg, "standby").await;
        let mut topology = seat_topology(false, 4, false, &[]);
        policy(&mut topology, collision, if collision { 1 } else { 2 });
        leader.call("bootstrap", topology.clone()).await;
        let req = |name| seat_request(false, name);
        let parent = if collision {
            leader
                .publish_request(turn(req("explicit"), C, None, false))
                .await;
            leader.wait_flush().await;
            tokio::time::sleep(Duration::from_secs(31)).await;
            assert_eq!(leader.counts().await, [0; 4]);
            leader
                .publish_request(turn(req("p1"), P, None, false))
                .await;
            None
        } else {
            let lease = leader
                .call("schedule/acquire", json!(turn(req("p1"), P, None, false)))
                .await;
            let id = &lease["lease_id"];
            assert_eq!(
                leader.call("schedule/commit", json!({"lease_id":id})).await["committed"],
                true
            );
            Some(id.clone())
        };
        leader
            .publish_request(turn(req("child"), C, Some(P), true))
            .await;
        policy(&mut topology, true, 0);
        version(&mut topology, 6);
        assert_eq!(
            leader.call("config/sync", topology.clone()).await["applied"],
            true
        );
        topology["role"] = json!("standby");
        standby.call("bootstrap", topology).await;
        if let Some(id) = parent {
            assert_eq!(
                leader
                    .call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
                    .await["released"],
                true
            );
            leader
                .publish_request(turn(req("p2"), P, None, false))
                .await;
        }
        leader.wait_flush().await;
        async fn probe(gateway: &Gateway) {
            for (id, parent) in [(C, P), (G, C)] {
                assert_eq!(gateway.counts().await, [0, 1, 0, 0]);
                let req = turn(seat_request(false, id), id, Some(parent), true);
                let (status, _) = gateway.request("schedule/acquire", json!(req)).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{id}");
                assert_eq!(gateway.counts().await, [0, 1, 0, 0]);
            }
        }
        probe(&leader).await;
        leader.signal(libc::SIGUSR1, "handover-released").await;
        leader.child.kill().await.unwrap();
        standby.signal(libc::SIGUSR2, "standby-activated").await;
        probe(&standby).await;
        standby.child.kill().await.unwrap();
        pg.cleanup().await;
    }
}
