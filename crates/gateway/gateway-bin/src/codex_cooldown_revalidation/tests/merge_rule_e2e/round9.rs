use super::*;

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
