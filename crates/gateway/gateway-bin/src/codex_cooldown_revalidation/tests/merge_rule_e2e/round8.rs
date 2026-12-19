//! Regression schedules from the post-merge review of #4680.
use super::round5::{PG_SLOT, Row, boot_standby, database, drain, merge_row, stream_frame, stream_tap};
use super::*;
use crate::cp_routes::vm_codex::persist_probe_answer_for_test;
use crate::wiring::quota_pg_tests::flush_test_frames;
use std::sync::Arc;
use std::time::Duration;

const U: u64 = 1_797_667_527_015;

async fn fresh_database(now: u64) -> Option<vm2_store::Store> {
    let store = database().await?;
    let _ = store.codex_slot_runtime().delete("vm-test").await.unwrap().into_parts();
    Some(vm2_store::Store::new(
        store.db().clone(),
        vm2_store::time::ManualClock::new(now as i64),
        vm2_store::config::CacheConfig::from_env(),
        Default::default(),
    ))
}

async fn committed(pg: Option<&vm2_store::Store>, row: &mut Row) -> Value {
    if let Some(store) = pg {
        *row = store.codex_slot_runtime().get("vm-test").await.unwrap();
    }
    serde_json::to_value(row.as_ref().unwrap()).unwrap()
}

fn reverse_queue(engine: &Arc<SchedulerEngine>, now: u64) -> Vec<gateway_upstream::CodexRuntimePersistEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let send = crate::wiring::build_codex_runtime_persist_hook(tx.clone());
    let (entered, paused) = std::sync::mpsc::channel();
    let release = Arc::new(std::sync::Barrier::new(2));
    let wait = release.clone();
    let mut first = gateway_upstream::FailoverRunner::codex_rate_limit_tap_on(
        engine.clone(),
        Some(Arc::new(move |ev| {
            entered.send(()).unwrap();
            wait.wait();
            send(ev);
        })),
        NodeKey::from(NODE_KEY),
        "vm-test",
    ).0;
    let mut second = stream_tap(engine, &tx);
    let primary = |pct| json!({"primary":{"window_minutes":300,"used_percent":pct,"reset_at":now / 1000 + 3600}});
    std::thread::scope(|scope| {
        scope.spawn(move || stream_frame(&mut first, primary(30)));
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        scope.spawn(move || {
            ready.send(()).unwrap();
            stream_frame(&mut second, primary(100));
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        // Before serialization, let the second sender finish while the first is paused.
        // With serialization the second sender waits for release too.
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        while rx.is_empty() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        release.wait();
    });
    drain(&mut rx)
}

#[tokio::test]
async fn extra4680_reverse_queue() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await;
    let vm = codex_vm_with_account("fake-a");
    let (engine, _) = boot_standby(&vm, None, CLOCK_T0);
    let frames = reverse_queue(&engine, CLOCK_T0);
    assert_eq!(frames.len(), 2);
    assert!(gate_reached(&engine));
    let mut row = None;
    flush_test_frames(&engine, pg.as_ref(), &mut row, frames).await;
    let saved = committed(pg.as_ref(), &mut row).await;
    assert_eq!(row.unwrap().used_5h_pct, Some(100.0));
    assert!(gate_reached(&boot_standby(&vm, Some(&saved), CLOCK_T0).0));
}

async fn credit_schedule(pg: Option<&vm2_store::Store>, initial: bool) -> (Value, Value, Value, Arc<SchedulerEngine>) {
    let (root, store) = temp_vm_store("round8-credits");
    write_vm(&root, &codex_vm_with_account("fake-b"));
    let mut row = None;
    merge_row(pg, &mut row, |held| {
        let payload = wham_payload(U, Some(100.0), Some(40.0), initial.then_some((true, false)));
        Some(persist_probe_answer_for_test(&store, "vm-test", &payload, U as i64, U as i64, held.as_ref()).1)
    }).await;
    let vm = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let old = committed(pg, &mut row).await;
    let (standby, _) = boot_standby(&vm, Some(&old), U);
    let (leader, _) = boot_standby(&vm, Some(&old), U);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    for (engine, has) in [(&standby, true), (&leader, false)] {
        if initial && has {
            continue;
        }
        stream_frame(&mut stream_tap(engine, &tx), json!({"credits":{"has_credits":has,"unlimited":false}}));
        flush_test_frames(engine, pg, &mut row, drain(&mut rx)).await;
        assert_eq!(committed(pg, &mut row).await["credits"]["has_credits"], has);
    }
    let latest = committed(pg, &mut row).await;
    control_plane_tick(&standby, &vm, Some(&latest));
    assert_eq!(live_spendable(&standby), Some(true));
    assert!(gate_reached(&boot_standby(&vm, Some(&latest), U).0));
    (vm, old, latest, standby)
}

#[tokio::test]
async fn extra4680_flushed() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(U).await;
    let (vm, _, latest, standby) = credit_schedule(pg.as_ref(), false).await;
    seed_scheduler_from_codex_slots(&standby, [(vm, Some(latest))], U as i64);
    assert_eq!(live_spendable(&standby), Some(false));
    assert!(gate_reached(&standby));
}

async fn promote(engine: &SchedulerEngine, vm: &Value, row: Option<&Value>) {
    let store = if let Some(latest) = row {
        let Ok(url) = std::env::var("QUOTA_TEST_DATABASE_URL") else {
            seed_scheduler_from_codex_slots(engine, [(vm.clone(), Some(latest.clone()))], U as i64);
            return;
        };
        let pool = gateway_store::build_pg_pool(&url, 2).unwrap();
        Arc::new(gateway_store::SchedulerPersistenceStore::new(
            gateway_store::StoreDatabase::Postgres(pool),
        ))
    } else {
        unreachable_scheduler_store()
    };
    let dir = vms_dir_with("round8-promotion", vm);
    crate::control_plane::reseed_scheduler_quota_on_promotion(
        engine,
        crate::config::DataplanePlatforms {
            codex: true,
            ..crate::config::DataplanePlatforms::off()
        },
        &crate::cp_wire::p6r::AccountQuotaBook::new(None),
        &store,
        dir.to_str().unwrap(),
    ).await;
    std::fs::remove_dir_all(dir).unwrap();
}

async fn promotion_schedule(pg: Option<&vm2_store::Store>, context: &str) {
    let (vm, old, latest, standby) = credit_schedule(pg, true).await;
    promote(&standby, &vm, Some(&latest)).await;
    assert!(gate_reached(&standby), "{context} healthy promotion");
    let (cold, _) = boot_standby(&vm, Some(&latest), U);
    promote(&cold, &vm, None).await;
    let fallback = gate_reached(&cold);
    control_plane_tick(&cold, &vm, Some(&latest));
    seed_scheduler_from_codex_slots(&standby, [(vm.clone(), Some(old))], U as i64);
    let delayed = gate_reached(&standby);
    seed_scheduler_from_codex_slots(&standby, [(vm, None)], U as i64);
    assert_eq!([fallback, gate_reached(&cold), delayed, gate_reached(&standby)], [true; 4],
        "{context} failed read, recovered tick, delayed row, absent row");
}

#[tokio::test]
async fn extra4680_promotion() {
    let _guard = PG_SLOT.lock().await;
    promotion_schedule(fresh_database(U).await.as_ref(), "promotion").await;
}
