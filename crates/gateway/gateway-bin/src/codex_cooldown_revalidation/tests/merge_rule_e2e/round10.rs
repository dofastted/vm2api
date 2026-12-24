use super::*;
use gateway_upstream::lease_guard::LeaseGuard;

pub(super) async fn acquire(engine: &Arc<SchedulerEngine>) -> LeaseGuard {
    let request = serde_json::from_value(json!({
        "request_id":"fake-request", "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":"fake-session", "skip_session_gate":true
    }))
    .unwrap();
    let lease = engine.acquire(request).await.unwrap();
    LeaseGuard::with_node(engine.clone(), lease.lease_id, lease.selected_node.node_key)
}

pub(super) fn opening() -> http::HeaderMap {
    header_map(&[
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-used-percent", "30"),
    ])
}

async fn release_after_frame(switch: bool) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await;
    let vm = codex_vm_with_account("fake-a");
    let (engine, clock) = boot_standby(&vm, None, CLOCK_T0);
    let mut guard = acquire(&engine).await;
    guard.set_frame_quota(Some(Arc::default()));
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let qh = FailoverRunner::apply_codex_response_on(
        &engine,
        Some(&crate::wiring::build_codex_runtime_persist_hook(
            engine.clone(),
            tx,
        )),
        NODE_KEY.into(),
        ("vm-test", &grant),
        http::StatusCode::OK,
        &opening(),
        None,
    );
    let mut row = None;
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    assert_eq!(windows(&engine).0, 30.0);
    let vm = if switch {
        codex_vm_with_account("fake-b")
    } else {
        vm
    };
    clock.set(CLOCK_T0 + 1);
    let writer = if switch {
        boot_standby(&vm, None, CLOCK_T0).0
    } else {
        engine.clone()
    };
    let saved = write_five(&writer, pg.as_ref(), &mut row, 100).await;
    if switch {
        switch_slot(&engine, &vm, &saved);
    }
    assert!(gate_reached(&engine));
    guard.commit();
    assert!(guard.release_ok(None, None, qh).released);
    assert_eq!(windows(&engine).0, 100.0);
    assert!(gate_reached(&engine));
    assert_eq!(
        round5::panel_windows(&engine, &vm, Some(&saved), CLOCK_T0 + 1).0,
        Some(100.0)
    );
    assert!(gate_reached(
        &boot_standby(&vm, Some(&saved), CLOCK_T0 + 1).0
    ));
}

#[tokio::test]
async fn obs_release() {
    release_after_frame(false).await;
}

#[tokio::test]
async fn obs_release_switch() {
    release_after_frame(true).await;
}

#[tokio::test]
async fn obs_stream_image() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await;
    let b = codex_vm_with_account("fake-b");
    let (engine, clock) = boot_standby(&codex_vm_with_account("fake-a"), None, CLOCK_T0);
    let leader = boot_standby(&b, None, CLOCK_T0).0;
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    let saved = write_five(&leader, pg.as_ref(), &mut None, 100).await;
    switch_slot(&engine, &b, &saved);
    clock.set(CLOCK_T0 + 1);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let hook = crate::wiring::build_codex_runtime_persist_hook(engine.clone(), tx);
    for status in [http::StatusCode::BAD_REQUEST, http::StatusCode::OK] {
        assert!(
            crate::p2_routes::observe_image_response(
                &engine,
                Some(&hook),
                NODE_KEY.into(),
                ("vm-test", &grant),
                status,
                &opening(),
                status.is_client_error().then_some("{}")
            )
            .is_none()
        );
    }
    assert!(drain(&mut rx).is_empty());
    gateway_upstream::quota_headers::apply_upstream_response_telemetry(
        &engine,
        NODE_KEY.into(),
        http::StatusCode::BAD_REQUEST,
        &opening(),
        Some("{}"),
    );
    assert_eq!(windows(&engine).0, 100.0);
    assert!(gate_reached(
        &boot_standby(&b, Some(&saved), CLOCK_T0 + 1).0
    ));
}

#[derive(Debug)]
struct PausedClock {
    t: u64,
    armed: std::sync::atomic::AtomicBool,
    sampled: std::sync::mpsc::Sender<()>,
    resume: std::sync::Barrier,
}
impl scheduler_core::Clock for PausedClock {
    fn now_ms(&self) -> u64 {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.sampled.send(()).unwrap();
            self.resume.wait();
            self.t
        } else {
            self.t + 1
        }
    }
}

pub(super) async fn raced_frames(pg: Option<&vm2_store::Store>, t: u64) {
    let vm = codex_vm_with_account("fake-a");
    let (sampled, ready) = std::sync::mpsc::channel();
    let clock = Arc::new(PausedClock {
        t,
        armed: false.into(),
        sampled,
        resume: std::sync::Barrier::new(2),
    });
    let engine = Arc::new(SchedulerEngine::with_clock(
        Default::default(),
        clock.clone(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: "fake-race".into(),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: boot_standby(&vm, None, t).0.config_snapshot().raw.clone(),
        ..Default::default()
    });
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut first = stream_tap(&engine, &tx);
    let mut second = stream_tap(&engine, &tx);
    let frame = |pct| json!({"primary":{"window_minutes":300,"used_percent":pct}});
    clock.armed.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        s.spawn(move || stream_frame(&mut first, frame(30)));
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let (sent, done) = std::sync::mpsc::channel();
        s.spawn(move || {
            stream_frame(&mut second, frame(100));
            sent.send(()).unwrap();
        });
        // A serialized second reader cannot return until the first clock is released.
        let completed = done.recv_timeout(Duration::from_millis(100)).is_ok();
        clock.resume.wait();
        if !completed {
            done.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    });
    let mut row = None;
    for event in drain(&mut rx) {
        flush_test_frames(&engine, pg, &mut row, vec![event]).await;
    }
    let saved = committed(pg, &mut row).await;
    assert_eq!(windows(&engine).0, 100.0);
    assert!(gate_reached(&boot_standby(&vm, Some(&saved), t + 1).0));
}

#[tokio::test]
async fn obs_race() {
    let _guard = PG_SLOT.lock().await;
    raced_frames(fresh_database(CLOCK_T0 + 1).await.as_ref(), CLOCK_T0).await;
}

#[tokio::test]
async fn obs_role() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await;
    let vm = codex_vm_with_account("fake-b");
    let (engine, clock) = boot_standby(&vm, None, CLOCK_T0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut row = None;
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    clock.set(CLOCK_T0 + 1);
    stream_frame(&mut tap, json!({"secondary":{"used_percent":30}}));
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    let saved = committed(pg.as_ref(), &mut row).await;
    assert_eq!(windows(&engine), (100.0, 30.0));
    assert_eq!(
        windows(&boot_standby(&vm, Some(&saved), CLOCK_T0 + 1).0),
        (100.0, 30.0)
    );
    assert!(gate_reached(&engine));
}

pub(super) fn versioned(account: &str, version: u64) -> Value {
    let mut vm = codex_vm_with_account(account);
    vm["codex"]["_token_version"] = json!(version);
    vm
}

pub(super) async fn reset_fixture(pg: &vm2_store::Store) {
    pg.db()
        .write()
        .await
        .unwrap()
        .execute("DELETE FROM codex_slot_revision WHERE vm_id='vm-test'", &[])
        .await
        .unwrap();
}

pub(super) async fn replace(pg: &vm2_store::Store, vm: &Value) {
    let _ = pg
        .codex_slot_runtime()
        .replace_grant("vm-test", &vm2_schedcfg::codex::quota_grant(vm))
        .await
        .unwrap()
        .into_parts();
}

pub(super) fn rotate(engine: &SchedulerEngine, vm: &Value, row: Option<Value>, now: u64) {
    let next = boot_standby(vm, row.as_ref(), now).0;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: engine.config_snapshot().config_version() + 1,
                config_snapshot: next.config_snapshot().raw.clone()
            })
            .applied
    );
    seed_scheduler_from_codex_slots(engine, [(vm.clone(), row)], now as i64);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn obs_grant_confirmed() {
    let _guard = PG_SLOT.lock().await;
    for account in ["fake-b", ""] {
        let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
        reset_fixture(&pg).await;
        let (engine, clock) = boot_standby(&versioned(account, 2), None, CLOCK_T0);
        write_five(&engine, Some(&pg), &mut None, 100).await;
        assert!(gate_reached(&engine));
        let vm = versioned(account, 3);
        replace(&pg, &vm).await;
        reset_fixture(&pg).await;
        clock.set(CLOCK_T0 + 1);
        rotate(&engine, &vm, None, CLOCK_T0 + 1);
        assert!(!gate_reached(&engine));
        assert_eq!(
            round5::panel_windows(&engine, &vm, None, CLOCK_T0 + 1).0,
            None
        );
    }
}

async fn lagged(pg: &vm2_store::Store, t: u64, old: &str, new: &str, second_writer: bool) {
    reset_fixture(pg).await;
    let first = versioned(old, 1);
    let next = versioned(new, 2);
    let (root, _store) = temp_vm_store("fake-grant");
    write_vm(&root, &first);
    let (engine, clock) = boot_standby(&first, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let pct = if second_writer { 30 } else { 100 };
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":pct}}),
    );
    write_vm(&root, &next);
    replace(pg, &next).await;
    let mut row = None;
    if second_writer {
        let other = boot_standby(&next, None, t + 1).0;
        write_five(&other, Some(pg), &mut row, 100).await;
    }
    flush_test_frames(&engine, Some(pg), &mut row, drain(&mut rx)).await;
    let saved = pg
        .codex_slot_runtime()
        .get("vm-test")
        .await
        .unwrap()
        .map(|r| serde_json::to_value(r).unwrap());
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    reset_fixture(pg).await;
    assert_eq!(disk, next);
    assert_eq!(
        saved.as_ref().map(|r| r["used_5h_pct"].as_f64().unwrap()),
        second_writer.then_some(100.0)
    );
    let cold = boot_standby(&disk, saved.as_ref(), t + 1).0;
    assert_eq!(gate_reached(&cold), second_writer);
    clock.set(t + 1);
    rotate(&engine, &disk, saved, t + 1);
    assert_eq!(gate_reached(&engine), second_writer);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn obs_grant() {
    let _guard = PG_SLOT.lock().await;
    for account in ["fake-b", ""] {
        let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
        lagged(&pg, CLOCK_T0, account, account, false).await;
    }
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn obs_lagged_engine() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    lagged(&pg, CLOCK_T0, "fake-a", "fake-b", true).await;
}

pub(super) async fn foreign_promotion(pg: Option<&vm2_store::Store>, t: u64) {
    let b = codex_vm_with_account("fake-b");
    let leader = boot_standby(&b, None, t).0;
    let saved = write_five(&leader, pg, &mut None, 100).await;
    let (root, store) = temp_vm_store("fake-promotion");
    write_vm(&root, &codex_vm_with_account("fake-a"));
    probe(
        None,
        &mut None,
        &store,
        &wham_payload(t + 1, Some(30.0), Some(40.0), None),
        t + 1,
        t + 1,
    )
    .await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let engine = boot_standby(&b, None, t + 1).0;
    promote(&engine, &disk, None).await;
    let after = windows(&engine);
    control_plane_tick(&engine, &b, Some(&saved));
    let snapshot = engine.config_snapshot();
    crate::wiring::seed_newly_configured_codex_slots(
        &engine,
        &snapshot,
        &snapshot,
        &HashMap::from([("vm-test".into(), b.clone())]),
        &HashMap::from([("vm-test".into(), saved.clone())]),
        RuntimeRows::Loaded,
        (t + 1) as i64,
    );
    assert_eq!((after, windows(&engine)), ((0.0, 0.0), (100.0, 0.0)));
    assert!(gate_reached(&boot_standby(&b, Some(&saved), t + 1).0));
}

#[tokio::test]
async fn obs_seed() {
    let _guard = PG_SLOT.lock().await;
    foreign_promotion(fresh_database(U + 1).await.as_ref(), U).await;
}

fn deliver_dead(
    engine: &SchedulerEngine,
    guard: LeaseGuard,
    grant: &scheduler_proto::CodexGrant,
    at: u64,
) {
    FailoverRunner::report_codex_revocation(
        engine,
        NODE_KEY.into(),
        grant,
        at,
        "oauth_revoked".into(),
    );
    guard.release_failure(
        scheduler_proto::ReleaseOutcome::Error,
        scheduler_proto::FailureReport {
            http_status: 401,
            error_class: scheduler_proto::ErrorClass::PermanentBan,
            ..Default::default()
        },
        None,
    );
}

pub(super) async fn delayed_dead(pg: Option<&vm2_store::Store>, t: u64) {
    let a = versioned("fake-a", 1);
    let b = versioned("fake-b", 2);
    let (engine, clock) = boot_standby(&a, None, t);
    let guard = acquire(&engine).await;
    let grant = vm2_schedcfg::codex::quota_grant(&a);
    clock.set(t + 1);
    if let Some(pg) = pg {
        reset_fixture(pg).await;
        replace(pg, &b).await;
    }
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: NODE_KEY.into(),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: true,
    });
    engine.credential_replaced(scheduler_proto::HealthCredentialReplacedRequest {
        node_key: NODE_KEY.into(),
        channel: None,
        source: Some("fake-edit".into()),
        observed_at_ms: Some(t + 1),
    });
    rotate(&engine, &b, None, t + 1);
    control_plane_tick(&engine, &b, None);
    assert!(live_node(&engine).schedulable);
    deliver_dead(&engine, guard, &grant, t);
    control_plane_tick(&engine, &b, None);
    if let Some(pg) = pg {
        let pool =
            gateway_store::build_pg_pool(&std::env::var("QUOTA_TEST_DATABASE_URL").unwrap(), 2)
                .unwrap();
        let ddl = include_str!("../../../../../../../migrations/008_scheduler_center.sql");
        let table = ddl
            .split_once("CREATE TABLE IF NOT EXISTS scheduler_node_penalties")
            .unwrap()
            .1
            .split_once(';')
            .unwrap()
            .0;
        pool.get().await.unwrap().batch_execute(&format!("CREATE TABLE IF NOT EXISTS scheduler_node_penalties {table}; DELETE FROM scheduler_node_penalties WHERE node_id='vm-test';")).await.unwrap();
        pool.get()
            .await
            .unwrap()
            .batch_execute(include_str!(
                "../../../../../../../migrations/047_codex_penalty_grant.sql"
            ))
            .await
            .unwrap();
        pool.get()
            .await
            .unwrap()
            .batch_execute(concat!(
                include_str!("../../../../../../../migrations/034_credential_health_states.sql"),
                include_str!("../../../../../../../migrations/048_codex_health_grant.sql"),
                include_str!("../../../../../../../migrations/055_codex_drain_order.sql"),
                "DELETE FROM codex_drain_order WHERE vm_id='vm-test'"
            ))
            .await
            .unwrap();
        let store = gateway_store::SchedulerPersistenceStore::new(
            gateway_store::StoreDatabase::Postgres(pool),
        );
        let pending = engine.drain_persistence(Default::default()).unwrap();
        store
            .persist_drain_batch(&scheduler_proto::DrainResponse {
                penalty_upserts: pending.penalty_upserts,
                penalty_deletes: pending.penalty_deletes,
                ..Default::default()
            })
            .await
            .unwrap();
        // A second engine may already have drained the old ban before rotation.
        let stale = boot_standby(&a, None, t).0;
        deliver_dead(&stale, acquire(&stale).await, &grant, t);
        let stale_batch = stale.drain_persistence(Default::default()).unwrap();
        assert_eq!(stale_batch.penalty_upserts.len(), 1);
        let mut batch = scheduler_proto::DrainResponse {
            penalty_upserts: stale_batch.penalty_upserts,
            ..Default::default()
        };
        store.persist_drain_batch(&batch).await.unwrap();
        let active_penalties = store.load_active_node_penalties(t + 1).await.unwrap();
        assert!(active_penalties.iter().all(|p| p.node_key != NODE_KEY));
        batch.penalty_upserts[0].codex_grant = vm2_schedcfg::codex::quota_grant(&b);
        store.persist_drain_batch(&batch).await.unwrap();
        let committed = store.load_active_node_penalties(t + 1).await.unwrap();
        assert!(committed.iter().any(
            |p| p.node_key == NODE_KEY && p.codex_grant == batch.penalty_upserts[0].codex_grant
        ));
        let cold = boot_standby(&b, None, t + 1).0;
        cold.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: "fake-cold".into(),
            role: scheduler_proto::Role::Leader,
            config_version: Some(2),
            config_snapshot: engine.config_snapshot().raw.clone(),
            active_penalties,
            ..Default::default()
        });
        control_plane_tick(&cold, &b, None);
        reset_fixture(pg).await;
        assert!(!live_node(&cold).permanent_unschedulable);
    }
    assert!(!live_node(&engine).permanent_unschedulable);
    assert!(live_node(&engine).schedulable);
}

#[tokio::test]
async fn obs_grant_dead() {
    delayed_dead(None, CLOCK_T0).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn obs_dead_pg() {
    let _guard = PG_SLOT.lock().await;
    delayed_dead(Some(&fresh_database(CLOCK_T0 + 1).await.unwrap()), CLOCK_T0).await;
}

pub(super) async fn terminal_drop(pg: Option<&vm2_store::Store>, t: u64) {
    let vm = codex_vm_with_account("fake-b");
    let (engine, _) = boot_standby(&vm, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut row = None;
    stream_frame(
        &mut tap,
        json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
    );
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":30}}),
    );
    tap.finish();
    flush_test_frames(&engine, pg, &mut row, drain(&mut rx)).await;
    let other = boot_standby(&vm, None, t).0;
    let saved = write_five(&other, pg, &mut row, 100).await;
    seed_scheduler_from_codex_slots(&engine, [(vm.clone(), Some(saved.clone()))], t as i64);
    assert_eq!(windows(&engine), (100.0, 40.0));
    assert!(gate_reached(&boot_standby(&vm, Some(&saved), t).0));
}

#[tokio::test]
async fn obs_terminal_drop() {
    let _guard = PG_SLOT.lock().await;
    terminal_drop(fresh_database(CLOCK_T0).await.as_ref(), CLOCK_T0).await;
}

#[tokio::test]
async fn obs_probe_switch() {
    let old = vm2_schedcfg::codex::quota_grant(&versioned("fake-a", 1));
    let b = versioned("fake-b", 2);
    let engine = boot_standby(&b, None, CLOCK_T0 + 1).0;
    let until = CLOCK_T0 + 3600000;
    {
        let snapshot = engine.config_snapshot();
        let mut st = snapshot.get_node_rt(NODE_KEY).unwrap().inner.lock();
        st.node_cooldown_reason = Some("quota_exhausted".into());
        st.node_cooldown_until_ms = until;
    }
    let usage = json!({"snapshot":{"primary_window_minutes":300,"primary_used_percent":30,"secondary_window_minutes":10080,"secondary_used_percent":40}});
    assert!(!push_grant_quota_reading(
        &engine,
        "vm-test",
        &usage,
        None,
        CLOCK_T0 as i64,
        &old,
        &Default::default()
    ));
    assert!(!engine.clear_codex_quota_penalty(NODE_KEY, &old, until));
    assert_eq!(live_node(&engine).node_cooldown_until_ms, until);
    assert!(engine.clear_codex_quota_penalty(
        NODE_KEY,
        &vm2_schedcfg::codex::quota_grant(&b),
        until
    ));
}
