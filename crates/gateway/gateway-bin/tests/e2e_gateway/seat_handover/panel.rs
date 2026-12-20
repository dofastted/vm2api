use super::super::fixtures::{http::resp_json_and_status, pg::seed_e2e_pg};
use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;
use vm2_panel::{
    config::{Env, PanelConfig},
    p7,
    state::PanelStateBuilder,
    store::{MemorySessions, MemorySettings, MemoryUsers},
};

const T: u64 = 1_800_000_000_000;

pub(super) fn hooks(
    engine: &Arc<SchedulerEngine>,
    store: &Arc<SchedulerPersistenceStore>,
) -> Arc<dyn p7::SchedulerHooks> {
    Arc::new(gateway_bin::cp_wire::panel::ResyncHooks {
        on_resync: Arc::new(|_| {}),
        engine: engine.clone(),
        store: store.clone(),
    })
}

#[async_trait::async_trait]
impl p7::SchedulerHooks for Gateway {
    fn config_changed(&self, _: &str) {}

    async fn delete_sticky(&self, query: StickyQuery) -> Result<usize, &'static str> {
        let response = self.call("sticky", json!(query)).await;
        self.wait_flush().await;
        Ok(response["deleted"].as_u64().unwrap() as usize)
    }
}

pub(super) fn web_path(codex: bool) -> String {
    let family = if codex { "openai" } else { "claude" };
    format!(
        "/api/panel/scheduler/sticky?pool_id=p&scope_kind=session&model_family={family}&identity_id=P"
    )
}

pub(super) async fn panel(
    pg: &TestPg,
    scheduler: Arc<dyn p7::SchedulerHooks>,
    path: &str,
) -> Value {
    let (status, result) = panel_response(pg, scheduler, path).await;
    assert_eq!(status, 200, "{path} {result}");
    result
}

async fn panel_response(
    pg: &TestPg,
    scheduler: Arc<dyn p7::SchedulerHooks>,
    path: &str,
) -> (StatusCode, Value) {
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pg.pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([
            ("KIN_API_KEY", "sk-fake-seat-admin"),
            ("VM2API_ADMIN_PASSWORD", "fake-seat-password"),
        ])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .p7(Arc::new(p7::P7Deps {
        store,
        slots: Arc::new(p7::NoSlotViews),
        gemini: Arc::new(p7::NoGemini),
        scheduler,
        routing: Arc::new(p7::DefaultRouting),
        proxies: None,
        cluster: None,
        cluster_cache: Default::default(),
    }))
    .build();
    let req = Request::builder()
        .method(if path.ends_with("reset-machine-sticky") {
            "POST"
        } else {
            "DELETE"
        })
        .uri(path)
        .header("authorization", "Bearer sk-fake-seat-admin")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = vm2_panel::app::panel_app(state).oneshot(req).await.unwrap();
    let (status, _, result) = resp_json_and_status(response).await;
    (status, result)
}

async fn check_retired(store: &SchedulerPersistenceStore) {
    assert!(
        store
            .load_active_sticky_bindings(0)
            .await
            .unwrap()
            .is_empty()
    );
    let floors = store.load_retired_sessions(0).await.unwrap();
    assert_eq!(floors.len(), 1);
    assert_eq!(floors[0].0.api_key_id, "A");
    assert_eq!(floors[0].0.session_id, "P");
    assert_eq!(floors[0].1, 1);
}

#[tokio::test]
async fn panel_node_pool_identity_and_all_filters_retire_only_matching_seats() {
    for codex in [false, true] {
        let kind = if codex { "codex_vm" } else { "claude_vm" };
        let family = if codex { "openai" } else { "claude" };
        for (filter, held) in [
            ("identity_id=P".into(), [0, 1]),
            ("pool_id=p&session_id=P".into(), [1, 1]),
            (
                format!("model_family={family}&pool_id=q&node_key={kind}:A"),
                [1, 2],
            ),
            ("model_family=gemini&node_id=A".into(), [2, 2]),
            ("machine_id=M&node_id=A".into(), [1, 2]),
            (format!("pool_id=p&node_type={kind}&node_id=A"), [1, 2]),
            ("pool_id=q".into(), [1, 1]),
            (format!("node_key={kind}:A"), [0, 2]),
            ("all=1".into(), [0, 0]),
            (format!("node_type={kind}"), [0, 0]),
        ] {
            let Some(pg) = TestPg::open("panel_filters").await else {
                return;
            };
            seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
            let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
                pg.pool.clone(),
            )));
            let build = || {
                let engine = Arc::new(SchedulerEngine::with_clock(
                    EngineOptions::default(),
                    Arc::new(ManualClock::new(T)),
                ));
                let mut config = two_pool_topology(codex, true);
                for pool in config["config_snapshot"]["pools"].as_array_mut().unwrap() {
                    pool["machine_sticky_enabled"] = json!(false);
                }
                assert!(
                    engine
                        .bootstrap(serde_json::from_value(config).unwrap())
                        .bootstrapped
                );
                engine
            };
            let engine = build();
            for (pool, caller, session, exclude, device) in [
                ("p", "A", "P", "B", true),
                ("q", "B", "P", "B", false),
                ("p", "C", "P", "A", false),
                ("q", "D", "R", "A", true),
            ] {
                let mut req = pinned(codex, caller, caller, exclude);
                req.origin_pool_id = pool.into();
                req.api_key_scope.allowed_pool_ids = vec![pool.into()];
                req.session_id = session.into();
                req.machine_id = device.then(|| "M".into());
                finish_parent(&engine, engine.acquire(req).await.unwrap().lease_id);
            }
            assert_eq!(seat_counts(&engine), [[0, 2, 0, 0]; 2]);
            assert_eq!(flush(&engine, &store).await, 4);
            let path = format!("/api/panel/scheduler/sticky?{filter}");
            let result = panel(&pg, hooks(&engine, &store), &path).await;
            let removed = 4 - held[0] - held[1];
            assert_eq!(result["deleted"], removed, "{path}");
            assert_eq!(
                store.load_retired_sessions(T).await.unwrap().len(),
                removed as usize
            );
            let cold = build();
            gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
                .await
                .unwrap();
            let bindings = |scheduler: &SchedulerEngine| {
                let mut rows = scheduler.query_sticky(&StickyQuery::default()).bindings;
                rows.sort_by(|a, b| a.api_key_id.cmp(&b.api_key_id));
                json!(rows)
            };
            assert_eq!(bindings(&engine), bindings(&cold), "{filter}");
            for scheduler in [&engine, &cold] {
                assert_eq!(
                    seat_counts(scheduler),
                    held.map(|n| [0, n, 0, 0]),
                    "{filter}"
                );
            }
            pg.cleanup().await;
        }
    }
}

async fn seed_pool(pg: &TestPg) {
    prepare_gateway_schema(pg).await;
    pg.pool.get().await.unwrap().batch_execute("INSERT INTO scheduler_pools (id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p','p','first','',1,'mixed','now','now');
        INSERT INTO vm_pools (id,name,created_at,updated_at) VALUES ('p','first','now','now')").await.unwrap();
}

async fn pool_count(pg: &TestPg) -> i64 {
    pg.pool.get().await.unwrap().query_one(
        "SELECT (SELECT count(*) FROM scheduler_pools WHERE id='p') + (SELECT count(*) FROM vm_pools WHERE id='p')", &[]
    ).await.unwrap().get(0)
}

#[tokio::test]
async fn standby_and_failed_flush_preserve_pools_on_both_deletes_and_web_unbind() {
    let mut failures = Vec::new();
    let web = web_path(false);
    for path in ["/api/panel/pools/p", "/api/panel/vm-pools/p", &web] {
        let Some(pg) = TestPg::open("pool_standby").await else {
            return;
        };
        seed_pool(&pg).await;
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pg.pool.clone(),
        )));
        let new_engine = || {
            let engine = Arc::new(SchedulerEngine::with_clock(
                EngineOptions::default(),
                Arc::new(ManualClock::new(T)),
            ));
            bootstrap_seats(&engine, false, 4, false, &[]);
            engine
        };
        let engine = new_engine();
        successful_parent(&engine, false, "first").await;
        assert_eq!(flush(&engine, &store).await, 1);
        engine.set_role(scheduler_proto::Role::Standby);
        let (status, result) = panel_response(&pg, hooks(&engine, &store), path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(result["error"]["code"], "scheduler_unavailable");
        assert_eq!(engine.health().dirty_deltas, 0);
        assert_eq!(seat_counts(&engine), [HELD]);
        let pools = pool_count(&pg).await;
        let rows = store.load_active_sticky_bindings(T).await.unwrap();
        let cold = new_engine();
        gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
            .await
            .unwrap();
        let restored = admission_on_a(&cold, seat_request(false, "cold")).await;
        if pools != 2 || rows.len() != 1 || restored != DENIED {
            failures.push((path, pools, rows.len(), restored));
            pg.cleanup().await;
            continue;
        }
        engine.set_role(scheduler_proto::Role::Leader);
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE scheduler_seat_revisions RENAME TO offline_revisions")
            .await
            .unwrap();
        drop(client);
        let (status, result) = panel_response(&pg, hooks(&engine, &store), path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(result["error"]["code"], "sticky_persistence_failed");
        assert_eq!(pool_count(&pg).await, 2);
        assert_eq!(seat_counts(&engine), [[0; 4]]);
        assert!(engine.health().dirty_deltas > 0);
        assert_eq!(store.load_active_sticky_bindings(T).await.unwrap().len(), 1);
        pg.pool
            .get()
            .await
            .unwrap()
            .batch_execute("ALTER TABLE offline_revisions RENAME TO scheduler_seat_revisions")
            .await
            .unwrap();
        assert!(flush(&engine, &store).await > 0);
        assert_eq!(engine.health().dirty_deltas, 0);
        check_retired(&store).await;
        pg.cleanup().await;
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn panel_machine_reset_and_both_pool_deletes_revoke_live_bindings() {
    for path in ["/api/panel/pools/p", "/api/panel/vm-pools/p"] {
        let Some(pg) = TestPg::open("panel_pool").await else {
            return;
        };
        seed_pool(&pg).await;
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pg.pool.clone(),
        )));
        let engine = Arc::new(SchedulerEngine::with_clock(
            EngineOptions::default(),
            Arc::new(ManualClock::new(T)),
        ));
        let mut topology = seat_topology(false, 4, false, &[]);
        topology["config_snapshot"]["pools"][0]["machine_sticky_enabled"] = json!(true);
        assert!(
            engine
                .bootstrap(serde_json::from_value(topology).unwrap())
                .bootstrapped
        );
        let mut req = seat_request(false, "first");
        req.machine_id = Some("M".into());
        finish_parent(&engine, engine.acquire(req).await.unwrap().lease_id);
        assert_eq!(flush(&engine, &store).await, 2);
        let reset = panel(
            &pg,
            hooks(&engine, &store),
            "/api/panel/pools/p/reset-machine-sticky",
        )
        .await;
        assert_eq!(reset["cleared"], 1);
        assert_eq!(engine.query_sticky(&StickyQuery::default()).total, 1);
        assert_eq!(store.load_active_sticky_bindings(T).await.unwrap().len(), 1);
        assert_eq!(seat_counts(&engine), [HELD]);
        let result = panel(&pg, hooks(&engine, &store), path).await;
        assert_eq!(result["ok"], true);
        assert_eq!(seat_counts(&engine), [[0; 4]]);
        check_retired(&store).await;
        pg.cleanup().await;
    }
}

#[tokio::test]
async fn web_unbind_recreates_parent_above_pg_floor_after_restart() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        let Some(pg) = TestPg::open("panel_seat").await else {
            return;
        };
        seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
        let store = Arc::new(SchedulerPersistenceStore::new(StoreDatabase::Postgres(
            pg.pool.clone(),
        )));
        let clock = Arc::new(ManualClock::new(T));
        let new_engine = || {
            let engine = Arc::new(SchedulerEngine::with_clock(
                EngineOptions::default(),
                clock.clone(),
            ));
            bootstrap_seats(&engine, codex, 4, false, &[]);
            engine
        };
        let engine = new_engine();
        successful_parent(&engine, codex, "first").await;
        assert_eq!(flush(&engine, &store).await, 1);
        assert_eq!(seat_counts(&engine), [HELD]);
        let result = panel(&pg, hooks(&engine, &store), &web_path(codex)).await;
        assert_eq!(result["deleted"], 1);
        let unbound = seat_counts(&engine);
        check_retired(&store).await;
        clock.advance_ms(1000);
        let second = engine.acquire(seat_request(codex, "second")).await.unwrap();
        assert_eq!(seat_counts(&engine), [[1, 0, 0, 0]]);
        finish_parent(&engine, second.lease_id);
        let written = flush(&engine, &store).await;
        let dirty = engine.health().dirty_deltas;
        let saved = store.load_active_sticky_bindings(T).await.unwrap();
        let hot = admission_on_a(&engine, seat_request(codex, "hot")).await;
        let cold = new_engine();
        gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
            .await
            .unwrap();
        let restored = admission_on_a(&cold, seat_request(codex, "cold")).await;
        let generation = second.sticky_generation;
        eprintln!(
            "{codex} unbound={unbound:?} generation={generation} written={written} dirty={dirty} hot={hot:?} cold={restored:?}"
        );
        if unbound != [[0; 4]]
            || generation <= 1
            || written != 1
            || dirty != 0
            || saved.len() != 1
            || saved[0].generation != generation
            || hot != DENIED
            || restored != DENIED
        {
            failures.push(codex);
        }
        pg.cleanup().await;
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn web_unbind_recreates_parent_through_gateway_promotion() {
    let Some(pg) = TestPg::open("panel_promote").await else {
        return;
    };
    let tmp = TempDir::new("panel-promote");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let leader = Arc::new(Gateway::start(&tmp, &pg, "leader").await);
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    leader.publish("first").await;
    leader.wait_flush().await;
    assert_eq!(leader.counts().await, [0, 1, 0, 0]);
    let result = panel(&pg, leader.clone(), &web_path(false)).await;
    let mut leader = Arc::into_inner(leader).unwrap();
    assert_eq!(result["deleted"], 1);
    let unbound = leader.counts().await;
    check_retired(&store).await;
    leader.publish("second").await;
    leader.wait_flush().await;
    let before = store.load_active_sticky_bindings(0).await.unwrap();
    assert_eq!(before.len(), 1);
    assert!(before[0].generation > 1);
    let hot = leader.admission_on_a("hot").await;
    leader.signal(libc::SIGUSR1, "handover-released").await;
    leader.child.kill().await.unwrap();
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let promoted = standby.admission_on_a("promoted").await;
    let saved = store.load_active_sticky_bindings(0).await.unwrap();
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    eprintln!("unbound={unbound:?} hot={hot:?} promoted={promoted:?} saved={saved:?}");
    assert_eq!(unbound, [0; 4]);
    assert_eq!(
        hot,
        ([0, 1, 0, 0], StatusCode::SERVICE_UNAVAILABLE, [0, 1, 0, 0])
    );
    assert_eq!(promoted, hot);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].generation > 1);
}
