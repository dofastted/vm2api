//! Regression schedules from the post-merge review of #4680.
use super::round5::{
    PG_SLOT, Row, boot_standby, database, drain, merge_row, stream_frame, stream_tap,
};
use super::*;
use crate::cp_routes::vm_codex::persist_probe_answer_for_test;
use crate::wiring::quota_pg_tests::flush_test_frames;
use std::sync::Arc;
use std::time::Duration;

const U: u64 = 1_797_667_527_015;

#[path = "round9.rs"]
mod round9;

async fn fresh_database(now: u64) -> Option<vm2_store::Store> {
    let store = database().await?;
    let _ = store
        .codex_slot_runtime()
        .delete("vm-test")
        .await
        .unwrap()
        .into_parts();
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

fn reverse_queue(
    engine: &Arc<SchedulerEngine>,
    now: u64,
) -> Vec<gateway_upstream::CodexRuntimePersistEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let send = crate::wiring::build_codex_runtime_persist_hook(engine.clone(), tx.clone());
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
        engine.config_snapshot().codex_grant(NODE_KEY).unwrap(),
    )
    .0;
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
    reverse_schedule(
        fresh_database(CLOCK_T0).await.as_ref(),
        CLOCK_T0,
        "extra4680",
    )
    .await;
}

async fn reverse_schedule(pg: Option<&vm2_store::Store>, t: u64, context: &str) {
    let vm = codex_vm_with_account("fake-a");
    let (engine, _) = boot_standby(&vm, None, t);
    let frames = reverse_queue(&engine, t);
    assert_eq!(frames.len(), 2);
    assert!(gate_reached(&engine));
    let mut row = None;
    flush_test_frames(&engine, pg, &mut row, frames).await;
    let saved = committed(pg, &mut row).await;
    assert_eq!(
        row.unwrap().used_5h_pct,
        Some(100.0),
        "{context} reverse queue"
    );
    assert!(gate_reached(&boot_standby(&vm, Some(&saved), t).0));
}

async fn credit_schedule(
    pg: Option<&vm2_store::Store>,
    initial: bool,
    t: u64,
) -> (Value, Value, Value, Arc<SchedulerEngine>) {
    let (root, store) = temp_vm_store("round8-credits");
    write_vm(&root, &codex_vm_with_account("fake-b"));
    let mut row = None;
    merge_row(pg, &mut row, |held| {
        let payload = wham_payload(t, Some(100.0), Some(40.0), initial.then_some((true, false)));
        Some(
            persist_probe_answer_for_test(
                &store,
                "vm-test",
                &payload,
                t as i64,
                t as i64,
                held.as_ref(),
            )
            .1,
        )
    })
    .await;
    let vm = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let old = committed(pg, &mut row).await;
    let (standby, _) = boot_standby(&vm, Some(&old), t);
    let (leader, _) = boot_standby(&vm, Some(&old), t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    for (engine, has) in [(&standby, true), (&leader, false)] {
        if initial && has {
            continue;
        }
        stream_frame(
            &mut stream_tap(engine, &tx),
            json!({"credits":{"has_credits":has,"unlimited":false}}),
        );
        flush_test_frames(engine, pg, &mut row, drain(&mut rx)).await;
        assert_eq!(committed(pg, &mut row).await["credits"]["has_credits"], has);
    }
    let latest = committed(pg, &mut row).await;
    control_plane_tick(&standby, &vm, Some(&latest));
    assert_eq!(live_spendable(&standby), Some(true));
    assert!(gate_reached(&boot_standby(&vm, Some(&latest), t).0));
    (vm, old, latest, standby)
}

#[tokio::test]
async fn extra4680_flushed() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(U).await;
    let (vm, _, latest, standby) = credit_schedule(pg.as_ref(), false, U).await;
    promote(&standby, &vm, Some(&latest)).await;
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
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

async fn promotion_schedule(pg: Option<&vm2_store::Store>, context: &str) {
    let (vm, old, latest, standby) = credit_schedule(pg, true, U).await;
    promote(&standby, &vm, Some(&latest)).await;
    assert!(gate_reached(&standby), "{context} healthy promotion");
    let (cold, _) = boot_standby(&vm, Some(&latest), U);
    promote(&cold, &vm, None).await;
    let fallback = gate_reached(&cold);
    control_plane_tick(&cold, &vm, Some(&latest));
    seed_scheduler_from_codex_slots(&standby, [(vm.clone(), Some(old))], U as i64);
    let delayed = gate_reached(&standby);
    seed_scheduler_from_codex_slots(&standby, [(vm, None)], U as i64);
    assert_eq!(
        [
            fallback,
            gate_reached(&cold),
            delayed,
            gate_reached(&standby)
        ],
        [true; 4],
        "{context} failed read, recovered tick, delayed row, absent row"
    );
}

#[tokio::test]
async fn extra4680_promotion() {
    let _guard = PG_SLOT.lock().await;
    promotion_schedule(fresh_database(U).await.as_ref(), "promotion").await;
}

async fn probe(
    pg: Option<&vm2_store::Store>,
    row: &mut Row,
    store: &vm2_slot::vm_file::VmStore,
    payload: &Value,
    sample: u64,
    now: u64,
) -> Value {
    let mut answer = None;
    merge_row(pg, row, |held| {
        let (_, saved, usage) = persist_probe_answer_for_test(
            store,
            "vm-test",
            payload,
            sample as i64,
            now as i64,
            held.as_ref(),
        );
        answer = Some(usage);
        Some(saved)
    })
    .await;
    answer.unwrap()
}

#[tokio::test]
async fn extra4680_owner() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t).await;
    let pg = pg.as_ref();
    let (root, store) = temp_vm_store("round8-owner");
    write_vm(&root, &codex_vm_with_account("fake-b"));
    let mut row = None;
    probe(
        pg,
        &mut row,
        &store,
        &wham_payload(t, Some(30.0), Some(40.0), None),
        t,
        t,
    )
    .await;
    let mut vm = codex_vm_with_account("fake-a");
    let account = vm2_schedcfg::codex::codex_chatgpt_account_session_key(&vm);
    let err = "oauth_revoked";
    let at = iso(t + 1000);
    if let Some(db) = pg {
        crate::wiring::persist_refresh_result(
            db.clone(),
            "vm-test".into(),
            Some(err.into()),
            at.clone(),
            account.clone(),
        )
        .await;
    } else {
        let saved = row.as_mut().unwrap();
        saved.extra["codex_refresh_error_account"] = json!(account);
        saved.refresh_error = Some(err.into());
        saved.refresh_error_at = Some(at.clone());
        saved.updated_at = at.clone();
    }
    let before = committed(pg, &mut row).await;
    let view = vm2_schedcfg::codex::merge_codex_runtime_into_vm(
        &blank_vm(),
        Some(&before),
        (t + 2000) as f64,
    );
    assert_eq!(view["codex"]["chatgpt_account_id"], "fake-b");
    vm["refresh_error"] = json!(err);
    vm["codex"]["refresh_error"] = json!(err);
    vm["codex"]["refresh_error_at"] = json!(at);
    write_vm(&root, &vm);
    probe(
        pg,
        &mut row,
        &store,
        &wham_payload(t + 500, Some(31.0), Some(41.0), None),
        t + 500,
        t + 2000,
    )
    .await;
    let saved = committed(pg, &mut row).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(
        windows(&boot_standby(&disk, Some(&saved), t + 2000).0),
        (31.0, 41.0)
    );
    assert_eq!(
        [
            view["refresh_error"].as_str(),
            saved["refresh_error"].as_str(),
            disk["refresh_error"].as_str()
        ],
        [None, Some(err), Some(err)]
    );
    assert_eq!(
        saved["extra"]["codex_refresh_error_account"],
        json!(account)
    );
    assert_eq!(saved["refresh_error_at"], at);
}

async fn future_schedule(pg: Option<&vm2_store::Store>, t: u64, context: &str) {
    let (root, store) = temp_vm_store("round8-future");
    let mut vm = codex_vm_with_account("fake-a");
    write_vm(&root, &vm);
    let mut row = None;
    let (mut engine, mut clock) = boot_standby(&vm, None, t);
    for (step, (now, raw, pct, expected)) in [
        (0, 10000, 30, 30),
        (1000, 12000, 100, 100),
        (2000, 10000, 30, 100),
        (10001, 10000, 30, 100),
        (11000, 11000, 100, 100),
        (-5000, -5000, 30, 30),
        (-4000, -4000, 100, 100),
    ]
    .into_iter()
    .enumerate()
    {
        let now = t.checked_add_signed(now).unwrap();
        let raw = t.checked_add_signed(raw).unwrap();
        clock.set(now);
        let payload = wham_payload(raw, Some(f64::from(pct)), Some(40.0), Some((false, false)));
        let answer = probe(pg, &mut row, &store, &payload, raw, now).await;
        push_persisted_quota_reading(&engine, "vm-test", &answer, None, raw as i64);
        let saved = committed(pg, &mut row).await;
        vm = read_vm(&root, "vm-test");
        let disk = boot_standby(&vm, None, now).0;
        let live = windows(&engine).0 as i32;
        (engine, clock) = boot_standby(&vm, Some(&saved), now);
        assert_eq!(
            [
                live,
                windows(&disk).0 as i32,
                saved["used_5h_pct"].as_f64().unwrap() as i32,
                windows(&engine).0 as i32
            ],
            [expected; 4],
            "{context} future step={step}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn extra4680_future() {
    let _guard = PG_SLOT.lock().await;
    future_schedule(
        fresh_database(CLOCK_T0).await.as_ref(),
        CLOCK_T0,
        "extra4680",
    )
    .await;
}

#[tokio::test]
async fn extra4680_panel() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 2000).await;
    let pg = pg.as_ref();
    let (root, store) = temp_vm_store("round8-panel");
    write_vm(&root, &codex_vm_with_account("fake-b"));
    let mut row = None;
    probe(
        pg,
        &mut row,
        &store,
        &wham_payload(t, Some(30.0), Some(40.0), None),
        t,
        t,
    )
    .await;
    let saved = committed(pg, &mut row).await;
    let (engine, clock) = boot_standby(&read_vm(&root, "vm-test"), Some(&saved), t + 1000);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    let now = t + 2000;
    clock.set(now);
    let usage = probe(
        pg,
        &mut row,
        &store,
        &wham_payload(now, None, Some(42.0), None),
        now,
        now,
    )
    .await;
    push_persisted_quota_reading(&engine, "vm-test", &usage, None, now as i64);
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(windows(&engine), (100.0, 42.0));
    for pending in [true, false] {
        if !pending {
            flush_test_frames(&engine, pg, &mut row, drain(&mut rx)).await;
        }
        let saved = committed(pg, &mut row).await;
        assert_eq!(
            gate_reached(&boot_standby(&disk, Some(&saved), now).0),
            !pending
        );
        assert_eq!(
            round5::panel_windows(&engine, &disk, Some(&saved), now),
            (Some(100.0), Some(42.0)),
            "pending={pending}"
        );
    }
}

async fn missing_row_schedule(pg: &vm2_store::Store, t: u64, context: &str) {
    let vm = codex_vm_with_account("fake-a");
    let owner = vm2_schedcfg::codex::resolve_codex_account_session_key(&vm);
    let mut frame = passive_event(&codex_rate_limit_headers("30", "40"), t);
    frame.grant.account_key = owner.clone().into();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = std::sync::mpsc::channel();
    let db = pg.clone();
    let quota = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async {
            let _ = db
                .codex_slot_runtime()
                .merge_with("vm-test", &scheduler_proto::CodexGrant::default(), |held| {
                    assert!(held.is_none());
                    entered.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(10)).unwrap();
                    Some(
                        crate::wiring::apply_codex_runtime_event_to_record(held, &frame, t + 2000)
                            .0,
                    )
                })
                .await
                .unwrap()
                .into_parts();
        });
    });
    waiting.await.unwrap();
    let error = tokio::spawn(crate::wiring::persist_refresh_result(
        pg.clone(),
        "vm-test".into(),
        Some("oauth_revoked".into()),
        iso(t + 1000),
        Some(owner.clone()),
    ));
    let observer = pg.db().write().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !error.is_finished() {
            let blocked: bool = observer.query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND classid=hashtext('codex_slot_runtime')::oid AND objid=hashtext('vm-test')::oid)", &[]
            ).await.unwrap().get(0);
            if blocked { break; }
        }
    }).await.unwrap();
    release.send(()).unwrap();
    quota.await.unwrap();
    error.await.unwrap();
    let saved = pg
        .codex_slot_runtime()
        .get("vm-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.refresh_error.as_deref(),
        Some("oauth_revoked"),
        "{context} missing row"
    );
    assert_eq!(saved.extra["codex_refresh_error_account"], owner);
    assert_eq!(saved.updated_at, iso(t + 1000));
    let row = serde_json::to_value(saved).unwrap();
    assert_eq!(
        windows(&boot_standby(&vm, Some(&row), t + 2000).0),
        (30.0, 40.0)
    );
}

#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn extra4680_missing_row() {
    let _guard = PG_SLOT.lock().await;
    missing_row_schedule(
        &fresh_database(CLOCK_T0).await.unwrap(),
        CLOCK_T0,
        "extra4680",
    )
    .await;
}

// Independent model in wire-field order: utilization 5h/7d, credits, reset 5h/7d.
// Only the input mask advances a clock. Each successful flush creates one row revision.
async fn partial_schedule(pg: Option<&vm2_store::Store>, t: u64, seed: u64, context: &str) {
    use scheduler_proto::codex_quota::QuotaOrigin::{Copy, Local, Row as Committed};
    let vm = codex_vm_with_account("fake-b");
    let (engine, clock) = boot_standby(&vm, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut taps = [stream_tap(&engine, &tx), stream_tap(&engine, &tx)];
    let mut row = None;
    let mut times = [None; 5];
    let mut origins = [Copy; 5];
    // The frame counter is local. PG continues the exact +1 schedule from
    // the last deleted row, including deletions in earlier model segments.
    let base = if let Some(store) = pg {
        store
            .db()
            .write()
            .await
            .unwrap()
            .query_opt(
                "SELECT last_deleted FROM codex_slot_revision WHERE vm_id = 'vm-test'",
                &[],
            )
            .await
            .unwrap()
            .map_or(0, |r| r.get::<_, i64>(0) as u64)
    } else {
        0
    };
    let reset = t / 1000 + 3600;
    let weekly = t / 1000 + 86400;
    let mut frames = [
        (
            0,
            0,
            json!({"primary":{"window_minutes":300,"used_percent":30,"reset_at":reset}}),
            [true, false, false, true, false],
        ),
        (
            1,
            0,
            json!({"primary":{"window_minutes":300,"used_percent":100,"reset_at":reset}}),
            [true, false, false, true, false],
        ),
        (
            0,
            1000,
            json!({"secondary":{"window_minutes":10080,"used_percent":42,"reset_at":weekly}}),
            [false, true, false, false, true],
        ),
        (
            0,
            2000,
            json!({"primary":{"window_minutes":300,"reset_at":reset+600}}),
            [false, false, false, true, false],
        ),
        (
            1,
            3000,
            json!({"primary":{"used_percent":100}}),
            [true, false, false, false, false],
        ),
        (
            0,
            4000,
            json!({"credits":{"has_credits":false,"unlimited":false}}),
            [false, false, true, false, false],
        ),
    ];
    if seed % 2 == 0 {
        frames.swap(3, 4);
        frames[3].1 = 2000;
        frames[4].1 = 3000;
    }
    for (index, (stream, offset, input, fresh)) in frames.into_iter().enumerate() {
        let now = t + offset;
        let generation = index as u64 + 1;
        let revision = base + generation;
        let label = format!("{context} frame={index}");
        clock.set(now);
        stream_frame(&mut taps[stream], input);
        let event = rx.try_recv().unwrap();
        assert_eq!(event.carried, fresh.map(|v| !v), "{label} carried");
        for (i, present) in fresh.into_iter().enumerate() {
            if present {
                times[i] = Some(now);
                origins[i] = Local(generation);
            }
        }
        assert_eq!(
            engine.codex_quota_origins(NODE_KEY).1,
            origins,
            "{label} local"
        );
        flush_test_frames(&engine, pg, &mut row, vec![event]).await;
        let saved = committed(pg, &mut row).await;
        for (i, present) in fresh.into_iter().enumerate() {
            if present {
                origins[i] = Committed(revision);
            }
        }
        let extra = &saved["extra"];
        let stored = [
            extra["codex_5h_sampled_at"].as_u64(),
            extra["codex_7d_sampled_at"].as_u64(),
            saved["credits"]["fetched_at"].as_u64(),
            extra["codex_5h_reset_sampled_at"].as_u64(),
            extra["codex_7d_reset_sampled_at"].as_u64(),
        ];
        assert_eq!(stored, times, "{label} PG clocks");
        assert_eq!(extra["codex_row_rev"], revision, "{label} PG revision");
        let cold = boot_standby(&vm, Some(&saved), now).0;
        for (node, expected) in [
            (&engine, origins),
            (
                &cold,
                times.map(|at| {
                    if at.is_some() {
                        Committed(revision)
                    } else {
                        Copy
                    }
                }),
            ),
        ] {
            let snapshot = node.config_snapshot();
            let state = snapshot.get_node_rt(NODE_KEY).unwrap().inner.lock();
            assert_eq!(state.quota_reading_sampled_ms, times, "{label} node times");
            assert_eq!(state.quota_reading_origin, expected, "{label} node origins");
            drop(state);
            assert_eq!(gate_reached(node), index > 0, "{label} gate");
        }
    }
}

#[tokio::test]
async fn deterministic_round8_interleavings() {
    use crate::cp_routes::codex_cred_runtime::tests::{grant_fixture, grant_switch_schedule};
    let _guard = PG_SLOT.lock().await;
    let seeds = std::env::var("CODEX_QUOTA_SEEDS")
        .map(|s| s.parse::<u64>().unwrap())
        .unwrap_or(16);
    // Share the pools for the entire run. Only the slot row and writer clock are per schedule.
    let writer = vm2_store::time::ManualClock::new(CLOCK_T0 as i64);
    let pg = database().await.map(|store| {
        vm2_store::Store::new(
            store.db().clone(),
            writer.clone(),
            vm2_store::config::CacheConfig::from_env(),
            Default::default(),
        )
    });
    let pg = pg.as_ref();
    let (dir, grants) = grant_fixture().await;
    for seed in 1..=seeds {
        let t = CLOCK_T0 + (seed - 1) * 1000;
        for step in 0..6 {
            let context = format!("seed={seed} step={step}");
            let schedule = (step + seed - 1) % 6;
            writer.set(if schedule == 2 { U } else { t + 5000 } as i64);
            if let Some(db) = pg {
                let _ = db
                    .codex_slot_runtime()
                    .delete("vm-test")
                    .await
                    .unwrap()
                    .into_parts();
            }
            match schedule {
                0 => partial_schedule(pg, t, seed, &context).await,
                1 => reverse_schedule(pg, t, &context).await,
                2 => promotion_schedule(pg, &context).await,
                3 => grant_switch_schedule(&grants, seed, &context).await,
                4 => future_schedule(pg, t, &context).await,
                _ => {
                    if let Some(db) = pg {
                        missing_row_schedule(db, t, &context).await;
                    }
                }
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
