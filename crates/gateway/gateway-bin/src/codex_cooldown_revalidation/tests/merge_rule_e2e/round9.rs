use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
struct StepClock(AtomicU64);

impl scheduler_core::Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.0.swap(CLOCK_T0 + 1, Ordering::SeqCst)
    }
}

#[tokio::test]
async fn extra4703_clock() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 1).await;
    let vm = codex_vm_with_account("fake-a");
    let clock = Arc::new(StepClock(AtomicU64::new(t)));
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
