use super::*;
use crate::cp_routes::codex_cred_runtime::tests::late_grant;
use gateway_upstream::FailoverRunner;
use std::sync::atomic::{AtomicU64, Ordering};

mod model;
mod round10;
mod round11;
mod round12;
mod round13;
mod round14;
mod round15;
mod round16;
mod round17;
mod round18;
mod round19;
mod round20;
mod round21;

async fn write_five(
    engine: &Arc<SchedulerEngine>,
    pg: Option<&vm2_store::Store>,
    row: &mut Row,
    pct: u32,
) -> Value {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":pct}}),
    );
    flush_test_frames(engine, pg, row, drain(&mut rx)).await;
    committed(pg, row).await
}

#[tokio::test]
async fn extra4703_ack_control() {
    use scheduler_proto::codex_quota::QuotaOrigin;
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await;
    for account in ["fake-b", ""] {
        let vm = codex_vm_with_account(account);
        let (engine, _) = boot_standby(&vm, None, CLOCK_T0);
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let mut tap = stream_tap(&engine, &tx);
        let mut row = None;
        for pct in [30, 100] {
            stream_frame(
                &mut tap,
                json!({"primary":{"window_minutes":300,"used_percent":pct}}),
            );
        }
        let first = rx.try_recv().unwrap();
        let second = rx.try_recv().unwrap();
        flush_test_frames(&engine, pg.as_ref(), &mut row, vec![first.clone()]).await;
        let old = committed(pg.as_ref(), &mut row).await;
        seed_scheduler_from_codex_slots(&engine, [(vm, Some(old))], CLOCK_T0 as i64);
        assert_eq!(
            engine.codex_quota_origins(NODE_KEY).1[0],
            QuotaOrigin::Local(2)
        );
        flush_test_frames(&engine, pg.as_ref(), &mut row, vec![second]).await;
        let latest = committed(pg.as_ref(), &mut row).await;
        crate::wiring::ack_committed_codex_event(&engine, &first, [true; 5], 1);
        assert_eq!(
            engine.codex_quota_origins(NODE_KEY).1[0],
            QuotaOrigin::Row(vm2_schedcfg::codex_quota_record::runtime_revision(&latest))
        );
        assert!(gate_reached(&engine));
    }
}

#[tokio::test]
async fn extra4703_lost_ack() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1000).await;
    let vm = codex_vm_with_account("fake-b");
    let (engine, clock) = boot_standby(&vm, None, CLOCK_T0);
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
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    clock.set(CLOCK_T0 + 1000);
    stream_frame(
        &mut tap,
        json!({"secondary":{"window_minutes":10080,"used_percent":42}}),
    );
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    let first = committed(pg.as_ref(), &mut row).await;
    assert_eq!(first["used_5h_pct"], 30.0);
    let other = boot_standby(&vm, None, CLOCK_T0).0;
    let saved = write_five(&other, pg.as_ref(), &mut row, 100).await;
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(saved.clone()))],
        (CLOCK_T0 + 1000) as i64,
    );
    assert_eq!(windows(&engine), (100.0, 42.0));
    assert!(gate_reached(
        &boot_standby(&vm, Some(&saved), CLOCK_T0 + 1000).0
    ));
}

#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn extra4703_rev_delete() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await.unwrap();
    let vm = codex_vm_with_account("fake-b");
    let (engine, _) = boot_standby(&vm, None, CLOCK_T0);
    let mut row = None;
    write_five(&engine, Some(&pg), &mut row, 20).await;
    let old = write_five(&engine, Some(&pg), &mut row, 30).await;
    let _ = pg
        .codex_slot_runtime()
        .delete("vm-test")
        .await
        .unwrap()
        .into_parts();
    let other = boot_standby(&vm, None, CLOCK_T0).0;
    let latest = write_five(&other, Some(&pg), &mut row, 100).await;
    let cold = boot_standby(&vm, Some(&latest), CLOCK_T0).0;
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(latest.clone()))],
        CLOCK_T0 as i64,
    );
    seed_scheduler_from_codex_slots(&cold, [(vm, Some(old.clone()))], CLOCK_T0 as i64);
    assert!(
        gate_reached(&engine) && gate_reached(&cold),
        "old {} new {}",
        old["extra"]["codex_row_rev"],
        latest["extra"]["codex_row_rev"]
    );
}

#[tokio::test]
async fn extra4703_panel_cache() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await;
    let vm = codex_vm_with_account("fake-a");
    let engine = boot_standby(&vm, None, CLOCK_T0).0;
    let other = boot_standby(&vm, None, CLOCK_T0).0;
    let mut row = None;
    write_five(&engine, pg.as_ref(), &mut row, 30).await;
    let saved = write_five(&other, pg.as_ref(), &mut row, 100).await;
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(saved.clone()))],
        CLOCK_T0 as i64,
    );
    assert!(gate_reached(&engine));
    assert_eq!(
        round5::panel_windows(&engine, &vm, Some(&saved), CLOCK_T0).0,
        Some(100.0)
    );
}

#[tokio::test]
async fn extra4703_panel_reset() {
    let _guard = PG_SLOT.lock().await;
    let now = CLOCK_T0 + 2000;
    let pg = fresh_database(now).await;
    let vm = codex_vm_with_account("fake-a");
    let (engine, clock) = boot_standby(&vm, None, CLOCK_T0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut row = None;
    for (i, primary) in [
        json!({"window_minutes":300,"used_percent":30,"reset_at":1800003600}),
        json!({"window_minutes":300,"reset_at":1800004200}),
        json!({"window_minutes":300,"used_percent":100}),
    ]
    .into_iter()
    .enumerate()
    {
        clock.set(CLOCK_T0 + i as u64 * 1000);
        stream_frame(&mut tap, json!({"primary":primary}));
        flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    }
    let saved = committed(pg.as_ref(), &mut row).await;
    let mut view = vm2_schedcfg::codex::merge_codex_runtime_into_vm(&vm, Some(&saved), now as f64);
    let grant = vm2_schedcfg::codex::quota_grant(&view);
    crate::cp_wire::panel::apply_codex_samples(
        &mut view,
        engine.codex_panel_samples(NODE_KEY, &grant),
        now as f64,
    );
    let win = view["codex"]["usage"]["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "5h")
        .unwrap();
    assert_eq!(
        scheduler_proto::codex_quota::parse_sample_time(&win["reset_at"]),
        Some(CLOCK_T0 + 4200000)
    );
}

#[tokio::test]
async fn extra4703_grant() {
    let _guard = PG_SLOT.lock().await;
    let _pg = fresh_database(CLOCK_T0).await;
    late_grant("fake-aba", Some("fake-b"), false).await;
    late_grant("fake-no-id", None, false).await;
}

#[tokio::test]
async fn extra4703_grant_nodes() {
    let _guard = PG_SLOT.lock().await;
    let _pg = fresh_database(CLOCK_T0).await;
    for owner in [None, Some("fake-b")] {
        let vm = late_grant("fake-nodes", owner, false).await;
        let (engine, _) = boot_standby(&vm, None, CLOCK_T0);
        control_plane_tick(&engine, &vm, None);
        assert!(live_node(&engine).schedulable);
    }
}

#[tokio::test]
async fn extra4703_grant_late_success() {
    let _guard = PG_SLOT.lock().await;
    let _pg = fresh_database(CLOCK_T0).await;
    late_grant("fake-late-success", Some("fake-b"), true).await;
}

#[test]
fn same_account_new_grant_drops_late_stream() {
    let mut vm = codex_vm_with_account("fake-b");
    vm["codex"]["_token_version"] = json!(1);
    let (engine, _) = boot_standby(&vm, None, CLOCK_T0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    assert_eq!(
        engine
            .config_snapshot()
            .codex_grant(NODE_KEY)
            .unwrap()
            .version,
        Some(1)
    );
    vm["codex"]["_token_version"] = json!(3);
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: 2,
                config_snapshot: boot_standby(&vm, None, CLOCK_T0)
                    .0
                    .config_snapshot()
                    .raw
                    .clone(),
            })
            .applied
    );
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    assert!(drain(&mut rx).is_empty());
    assert!(!gate_reached(&engine));
}

fn switch_slot(engine: &SchedulerEngine, vm: &Value, saved: &Value) {
    let previous = engine.config_snapshot();
    let next = boot_standby(vm, Some(saved), CLOCK_T0).0;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: previous.config_version() + 1,
                config_snapshot: next.config_snapshot().raw.clone(),
            })
            .applied
    );
    crate::wiring::seed_newly_configured_codex_slots(
        engine,
        &previous,
        &engine.config_snapshot(),
        &HashMap::from([("vm-test".into(), vm.clone())]),
        &HashMap::from([("vm-test".into(), saved.clone())]),
        RuntimeRows::Loaded,
        CLOCK_T0 as i64,
    );
    assert!(gate_reached(engine));
}

async fn switched_response(ordinary: bool) {
    let pg = fresh_database(CLOCK_T0 + 1000).await;
    let vm = codex_vm_with_account("fake-b");
    let (leader, _) = boot_standby(&vm, None, CLOCK_T0);
    let (engine, clock) = boot_standby(&codex_vm_with_account("fake-a"), None, CLOCK_T0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(3);
    let mut row = None;
    let frame = |pct| json!({"primary":{"window_minutes":300,"used_percent":pct}});
    stream_frame(&mut stream_tap(&leader, &tx), frame(100));
    flush_test_frames(&leader, pg.as_ref(), &mut row, drain(&mut rx)).await;
    let saved = committed(pg.as_ref(), &mut row).await;
    let selected = engine.config_snapshot().get_node(NODE_KEY).unwrap().clone();
    let grant = engine.config_snapshot().codex_grant(NODE_KEY).unwrap();
    let send = crate::wiring::build_codex_runtime_persist_hook(engine.clone(), tx.clone());
    if ordinary {
        switch_slot(&engine, &vm, &saved);
        clock.set(CLOCK_T0 + 1000);
        FailoverRunner::apply_codex_response_on(
            &engine,
            Some(&send),
            selected.node_key,
            ("vm-test", &grant),
            http::StatusCode::OK,
            &header_map(&[
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-used-percent", "30"),
            ]),
            None,
        );
    } else {
        let (entered, paused) = std::sync::mpsc::channel();
        let release = Arc::new(std::sync::Barrier::new(2));
        let wait = release.clone();
        let mut first = FailoverRunner::codex_rate_limit_tap_on(
            engine.clone(),
            Some(Arc::new(move |ev| {
                entered.send(()).unwrap();
                wait.wait();
                send(ev);
            })),
            selected.node_key,
            "vm-test",
            grant,
        )
        .0;
        let mut second = stream_tap(&engine, &tx);
        std::thread::scope(|scope| {
            scope.spawn(move || stream_frame(&mut first, frame(50)));
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            let (ready, started) = std::sync::mpsc::channel();
            scope.spawn(move || {
                ready.send(()).unwrap();
                stream_frame(&mut second, frame(30));
            });
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            switch_slot(&engine, &vm, &saved);
            release.wait();
        });
    }
    let events = drain(&mut rx);
    assert_eq!(events.len(), usize::from(!ordinary));
    if !events.is_empty() {
        flush_test_frames(&engine, pg.as_ref(), &mut row, events).await;
    }
    let saved = committed(pg.as_ref(), &mut row).await;
    assert_eq!(
        (
            windows(&engine).0,
            windows(&boot_standby(&vm, Some(&saved), CLOCK_T0 + 1000).0).0
        ),
        (100.0, 100.0)
    );
}

#[tokio::test]
async fn extra4703_ordinary() {
    let _guard = PG_SLOT.lock().await;
    switched_response(true).await;
}

#[tokio::test]
async fn extra4703_owner_lock() {
    let _guard = PG_SLOT.lock().await;
    switched_response(false).await;
}

#[tokio::test]
async fn extra4703_failed_old() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(U).await;
    failed_then_healthy(pg, U).await;
}

async fn failed_then_healthy(pg: Option<vm2_store::Store>, t: u64) {
    let (vm, _, latest, standby) = credit_schedule(pg.as_ref(), true, t).await;
    for engine in [standby, boot_standby(&vm, None, t).0] {
        promote(&engine, &vm, None).await;
        control_plane_tick(&engine, &vm, Some(&latest));
        let snap = engine.config_snapshot();
        crate::wiring::seed_newly_configured_codex_slots(
            &engine,
            &snap,
            &snap,
            &HashMap::from([("vm-test".into(), vm.clone())]),
            &HashMap::from([("vm-test".into(), latest.clone())]),
            RuntimeRows::Loaded,
            t as i64,
        );
        assert!(
            gate_reached(&engine),
            "recovered credits {:?}",
            live_spendable(&engine)
        );
    }
}

#[derive(Debug)]
struct StepClock(AtomicU64, u64);

impl scheduler_core::Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.0.swap(self.1 + 1, Ordering::SeqCst)
    }
}

#[tokio::test]
async fn extra4703_clock() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 1).await;
    cross_millisecond(pg, t).await;
}

async fn cross_millisecond(pg: Option<vm2_store::Store>, t: u64) {
    let vm = codex_vm_with_account("fake-a");
    let clock = Arc::new(StepClock(AtomicU64::new(t), t));
    let engine = Arc::new(SchedulerEngine::with_clock(
        Default::default(),
        clock.clone(),
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);
    engine.bootstrap(scheduler_proto::BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-quota-reval-built"),
        role: scheduler_proto::Role::Leader,
        config_version: Some(1),
        config_snapshot: boot_standby(&vm, None, t).0.config_snapshot().raw.clone(),
        ..Default::default()
    });
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut row = None;
    clock.0.store(t, Ordering::SeqCst);
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":30}}),
    );
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    let (root, store) = temp_vm_store("round9-clock");
    write_vm(&root, &vm);
    let usage = probe(
        pg.as_ref(),
        &mut row,
        &store,
        &wham_payload(t + 1, Some(100.0), Some(40.0), None),
        t + 1,
        t + 1,
    )
    .await;
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, (t + 1) as i64);
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let saved = committed(pg.as_ref(), &mut row).await;
    assert!(gate_reached(&boot_standby(&disk, Some(&saved), t + 1).0));
    assert_eq!(windows(&engine), (100.0, 40.0));
}

#[tokio::test]
async fn extra4703_reset() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 1000).await;
    let vm = codex_vm_with_account("fake-b");
    let (engine, clock) = boot_standby(&vm, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut row = None;
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":100,"reset_at":1800000060}}),
    );
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    clock.set(t + 1000);
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"reset_after_seconds":3600}}),
    );
    flush_test_frames(&engine, pg.as_ref(), &mut row, drain(&mut rx)).await;
    let saved = committed(pg.as_ref(), &mut row).await;
    clock.set(t + 61000);
    assert!(gate_reached(&engine));
    assert!(
        gate_reached(&boot_standby(&vm, Some(&saved), t + 61000).0),
        "cold reset {:?}",
        row.unwrap().reset_5h_at
    );
    seed_scheduler_from_codex_slots(&engine, [(vm, Some(saved))], (t + 61000) as i64);
    assert!(gate_reached(&engine));
}
