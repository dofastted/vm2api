use super::super::fixtures::pg::seed_e2e_pg;
use super::*;
use scheduler_proto::{ScopedSessionKey, StickyResetWatermarkDto, StickyScopeKind};

const T: u64 = 1_800_000_000_000;

fn turn(codex: bool, id: &str, device: Option<&str>) -> AcquireRequest {
    let mut req = pinned(codex, id, "A", "B");
    req.machine_id = device.map(Into::into);
    req
}

fn session(rows: &[StickyBindingDto]) -> &StickyBindingDto {
    let mut sessions = rows
        .iter()
        .filter(|row| row.scope_kind == StickyScopeKind::Session);
    let parent = sessions.next().unwrap();
    assert!(sessions.next().is_none());
    assert_eq!((parent.identity_id.as_str(), parent.generation), ("P", 1));
    parent
}

#[tokio::test]
async fn device_change_survives_old_machine_reset_in_pg() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for scoped in [true, false] {
            for sticky in [false, true] {
                for reset in [true, false] {
                    for device in [None, Some("N")] {
                        let Some(pg) = TestPg::open("seat_device").await else {
                            return;
                        };
                        if !check_device_change(&pg, codex, scoped, sticky, reset, device).await {
                            failures.push((codex, scoped, sticky, reset, device));
                        }
                        pg.cleanup().await;
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

async fn check_device_change(
    pg: &TestPg,
    codex: bool,
    scoped: bool,
    sticky: bool,
    reset: bool,
    device: Option<&str>,
) -> bool {
    seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let clock = Arc::new(ManualClock::new(T));
    let new_engine = || {
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        let mut topology = seat_topology(codex, 4, false, &[]);
        topology["config_snapshot"]["pools"][0]["machine_sticky_enabled"] = json!(sticky);
        assert!(
            engine
                .bootstrap(serde_json::from_value(topology).unwrap())
                .bootstrapped
        );
        engine
    };
    let engine = new_engine();
    for (id, mid) in [("first", Some("M")), ("second", device)] {
        let lease = engine.acquire(turn(codex, id, mid)).await.unwrap();
        finish_parent(&engine, lease.lease_id);
        assert!(flush(&engine, &store).await > 0);
        if !scoped {
            clock.advance_ms(1000);
        }
    }
    let query = StickyQuery {
        scope_kind: scoped.then_some(StickyScopeKind::Session),
        machine_id: Some("M".into()),
        record_reset: if scoped || !reset { Some(reset) } else { None },
        ..Default::default()
    };
    let deleted = engine.delete_sticky(&query);
    assert_eq!(deleted.deleted, usize::from(sticky && !scoped));
    assert_eq!(
        flush(&engine, &store).await,
        deleted.deleted + usize::from(reset)
    );
    assert_eq!(engine.health().dirty_deltas, 0);
    let hot_rows = engine.query_sticky(&StickyQuery::default()).bindings;
    assert_eq!(session(&hot_rows).machine_id.as_deref(), device);
    let saved = store.load_active_sticky_bindings(T).await.unwrap();
    let parent = session(&saved);
    assert_eq!(parent.hits, 2);
    assert_eq!(saved.len(), hot_rows.len());
    let cold = new_engine();
    gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
        .await
        .unwrap();
    let hot = admission_on_a(&engine, seat_request(codex, "hot")).await;
    let restored = admission_on_a(&cold, seat_request(codex, "cold")).await;
    eprintln!(
        "codex={codex} scoped={scoped} sticky={sticky} reset={reset} device={device:?} PG={:?} hot={hot:?} cold={restored:?}",
        parent.machine_id
    );
    hot == DENIED && restored == DENIED && parent.machine_id.as_deref() == device
}

async fn promoted_after_reset(devices: &[Option<&str>], query: Value) -> bool {
    let Some(pg) = TestPg::open("seat_filter").await else {
        return true;
    };
    let tmp = TempDir::new("seat-filter");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let mut leader = Gateway::start(&tmp, &pg, "leader").await;
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    for (id, mid) in ["first", "second"].into_iter().zip(devices) {
        leader.publish_request(turn(false, id, *mid)).await;
        tokio::time::sleep(Duration::from_millis(1350)).await;
    }
    let saved = store.load_active_sticky_bindings(0).await.unwrap();
    assert_eq!(session(&saved).hits, devices.len() as u64);
    let result = leader.call("sticky", query.clone()).await;
    assert_eq!(result["deleted"], 0);
    tokio::time::sleep(Duration::from_millis(1350)).await;
    let persisted = store.load_reset_watermarks(0).await.unwrap();
    let emitted = serde_json::from_value::<scheduler_proto::StickyDeleteResponse>(result).unwrap();
    let hot = leader.admission_on_a("hot").await;
    leader.signal(libc::SIGUSR1, "handover-released").await;
    leader.child.kill().await.unwrap();
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let promoted = standby.admission_on_a("promoted").await;
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    eprintln!("{query}: hot={hot:?} promoted={promoted:?}");
    assert_eq!(
        hot,
        ([0, 1, 0, 0], StatusCode::SERVICE_UNAVAILABLE, [0, 1, 0, 0])
    );
    promoted == hot
        && session(&saved).machine_id.as_deref() == *devices.last().unwrap()
        && json!(persisted) == json!(emitted.reset_watermarks)
}

#[tokio::test]
async fn omitted_device_survives_old_machine_reset_through_gateway_promotion() {
    let mut failures = Vec::new();
    for reset in [true, false] {
        let query = json!({"scope_kind":"session","machine_id":"M","record_reset":reset});
        if !promoted_after_reset(&[Some("M"), None], query).await {
            failures.push(reset);
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn only_matching_seat_generation_revokes_a_committed_parent() {
    for codex in [false, true] {
        let engine =
            SchedulerEngine::with_clock(EngineOptions::default(), Arc::new(ManualClock::new(T)));
        bootstrap_seats(&engine, codex, 4, false, &[]);
        let lease = engine
            .acquire(turn(codex, "first", Some("M")))
            .await
            .unwrap();
        finish_parent(&engine, lease.lease_id);
        let rows = engine.query_sticky(&StickyQuery::default()).bindings;
        let row = session(&rows);
        let key = ScopedSessionKey::for_api_key("p", row.model_family, "A", "P");
        let mut other_family = key.clone();
        other_family.model_family = scheduler_proto::ModelFamily::Gemini;
        let mut scopes = vec![
            "all".into(),
            "pool:p".into(),
            format!("node:{}", row.node_key).into(),
            "machine:M".into(),
            "session:P".into(),
            key.switch_scope(),
            other_family.reset_scope(),
        ];
        for caller in ["", "a", "B"] {
            scopes.push(
                ScopedSessionKey::for_api_key("p", row.model_family, caller, "P").reset_scope(),
            );
        }
        for scope_key in scopes.into_iter().chain([key.reset_scope()]) {
            let exact = scope_key == key.reset_scope();
            let watermark = StickyResetWatermarkDto {
                scope_key,
                reset_generation: 1,
                updated_at_ms: T,
            };
            let cold = SchedulerEngine::with_clock(
                EngineOptions::default(),
                Arc::new(ManualClock::new(T)),
            );
            bootstrap_seats(&cold, codex, 4, false, &[]);
            cold.hydrate_persisted_state(&rows, &[], std::slice::from_ref(&watermark));
            let expected = if exact {
                ([0; 4], 200, [1, 0, 0, 0])
            } else {
                DENIED
            };
            assert_eq!(
                admission_on_a(&cold, seat_request(codex, "cold")).await,
                expected,
                "{watermark:?}"
            );
        }
    }
}

#[tokio::test]
async fn literal_filters_keep_their_scope_through_gateway_promotion() {
    let mut failures = Vec::new();
    for query in [
        json!({"node_key":"claude_vm:A "}),
        json!({"pool_id":"p "}),
        json!({"node_key":"claude_vm:A ","record_reset":false}),
    ] {
        if !promoted_after_reset(&[None], query.clone()).await {
            failures.push(query);
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn literal_filters_keep_their_scope_on_pg_read_and_merge() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        let node = if codex { "codex_vm:A" } else { "claude_vm:A" };
        for (field, value, prefix) in [
            ("node_key", node, Some("node")),
            ("pool_id", "p", Some("pool")),
            ("machine_id", "M", Some("machine")),
            ("session_id", "P", None),
        ] {
            let other_case = if field == "pool_id" {
                value.to_uppercase()
            } else {
                value.to_lowercase()
            };
            for raw in [
                format!("{value} "),
                format!("{value}\u{2003}"),
                other_case,
                String::new(),
                "\u{2003}".into(),
            ] {
                let query = json!({(field):raw});
                let scope = prefix
                    .filter(|_| !raw.trim().is_empty())
                    .map(|p| format!("{p}:{raw}"));
                if !check_literal_filter(codex, &query, scope.as_deref()).await {
                    failures.push((codex, query));
                }
            }
        }
        for query in [
            json!({"node_key":format!("{node} "), "record_reset":false}),
            json!({"model_family":"gemini"}),
        ] {
            if !check_literal_filter(codex, &query, None).await {
                failures.push((codex, query));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

async fn check_literal_filter(codex: bool, query: &Value, expected: Option<&str>) -> bool {
    let Some(pg) = TestPg::open("seat_literal").await else {
        return true;
    };
    seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let clock = Arc::new(ManualClock::new(T));
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    bootstrap_seats(&engine, codex, 4, true, &[]);
    let device = query.get("machine_id").map(|_| "M");
    let lease = engine.acquire(turn(codex, "first", device)).await.unwrap();
    finish_parent(&engine, lease.lease_id);
    assert!(flush(&engine, &store).await > 0);
    let result = engine.delete_sticky(&serde_json::from_value(query.clone()).unwrap());
    assert_eq!(result.deleted, 0);
    let written = flush(&engine, &store).await;
    assert_eq!(engine.health().dirty_deltas, 0);
    let read = store.load_reset_watermarks(T).await.unwrap();
    let cold = restore_seats(&store, clock, codex).await;
    let hot = admission_on_a(&engine, turn(codex, "hot", device)).await;
    let restored = admission_on_a(&cold, turn(codex, "cold", device)).await;
    eprintln!("codex={codex} {query} hot={hot:?} cold={restored:?} read={read:?}");
    // A second write parses and merges the prior JSON setting again.
    engine.delete_sticky(&StickyQuery {
        pool_id: Some("other".into()),
        ..Default::default()
    });
    assert_eq!(flush(&engine, &store).await, 1);
    let mut merged = store.load_reset_watermarks(T).await.unwrap();
    merged.retain(|wm| wm.scope_key != "pool:other");
    pg.cleanup().await;
    hot == DENIED
        && restored == DENIED
        && written == usize::from(expected.is_some())
        && result
            .reset_watermarks
            .iter()
            .map(|wm| wm.scope_key.as_str())
            .eq(expected)
        && json!(result.reset_watermarks) == json!(read)
        && json!(read) == json!(merged)
}
