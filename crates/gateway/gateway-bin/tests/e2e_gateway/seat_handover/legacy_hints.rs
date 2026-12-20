use super::super::fixtures::pg::seed_e2e_pg;
use super::*;

#[tokio::test]
async fn internal_delete_removes_legacy_routing_hints_on_restart() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for machine in [false, true] {
            for reset in [false, true] {
                let Some(pg) = TestPg::open("seat_hint").await else {
                    return;
                };
                seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
                if !check_hint(&pg, codex, machine, reset).await {
                    failures.push((codex, machine, reset));
                }
                pg.cleanup().await;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

async fn check_hint(pg: &TestPg, codex: bool, machine: bool, reset: bool) -> bool {
    const T: i64 = 1_800_000_000_000;
    let (family, kind) = if codex {
        ("openai", "codex_vm")
    } else {
        ("claude", "claude_vm")
    };
    let (scope, identity) = if machine {
        ("machine", "M")
    } else {
        ("session", "P")
    };
    pg.pool.get().await.unwrap().execute(
        "INSERT INTO scheduler_sticky_bindings
         (scope_kind,pool_id,model_family,identity_id,node_type,node_id,bound_at_ms,last_seen_ms,expires_at_ms)
         VALUES ($1,'p',$2,$3,$4,'B',$5,$5,$5::bigint+60000)",
        &[&scope,&family,&identity,&kind,&T],
    ).await.unwrap();
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let restore = async || {
        let engine = SchedulerEngine::with_clock(
            EngineOptions::default(),
            Arc::new(ManualClock::new(T as u64)),
        );
        let mut topology = seat_topology(codex, 4, true, &[]);
        topology["config_snapshot"]["pools"][0]["machine_sticky_enabled"] = json!(true);
        assert!(
            engine
                .bootstrap(serde_json::from_value(topology).unwrap())
                .bootstrapped
        );
        gateway_bin::hydrate_scheduler_state_from_store(&engine, &store, "seat-test")
            .await
            .unwrap();
        engine
    };
    let hot = restore().await;
    let filter = json!({"scope_kind":scope, "record_reset":reset,
        (if machine { "machine_id" } else { "session_id" }): identity});
    assert_eq!(
        hot.delete_sticky(&serde_json::from_value(filter).unwrap())
            .deleted,
        1
    );
    flush(&hot, &store).await;
    assert_eq!(hot.health().dirty_deltas, 0);
    let cold = restore().await;
    let mut matched = true;
    for (path, engine) in [("hot", hot), ("cold", cold)] {
        assert_eq!(seat_counts(&engine), [[0; 4]; 2]);
        let total = engine.query_sticky(&StickyQuery::default()).total;
        let mut req = seat_request(codex, path);
        req.machine_id = machine.then(|| "M".into());
        let lease = engine.acquire(req).await.unwrap();
        let after = seat_counts(&engine);
        eprintln!(
            "{family} {scope} reset={reset} {path}: rows={total} prior={:?} {after:?}",
            lease.prior_node_key
        );
        matched &= total == 0 && lease.prior_node_key.is_none() && after == [[1, 0, 0, 0], [0; 4]];
    }
    matched
}
