use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
use round11::{health_batch, revoke};
use vm2_schedcfg::codex::quota_grant;

#[path = "round13_panel.rs"]
mod panel;

pub(super) async fn persistence(pg: &vm2_store::Store) -> gateway_store::SchedulerPersistenceStore {
    // The auxiliary slot can follow a prior model segment with a known owner.
    // These upgrade inputs start with no runtime evidence or revision.
    let _ = pg
        .codex_slot_runtime()
        .delete("vm-test")
        .await
        .unwrap()
        .into_parts();
    round11::persistence(pg).await
}

pub(super) async fn can_acquire(engine: &SchedulerEngine) -> bool {
    let id = format!("fake-check-{}", uuid::Uuid::new_v4());
    let request = serde_json::from_value(json!({
        "request_id":id, "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":id, "skip_session_gate":true, "no_queue":true
    }))
    .unwrap();
    engine.acquire(request).await.is_ok()
}

pub(super) fn threshold(engine: &SchedulerEngine) {
    let snapshot = engine.config_snapshot();
    let mut config_snapshot = snapshot.raw.clone();
    config_snapshot.codex_quota.limit_5h = 0.95;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: snapshot.config_version() + 1,
                config_snapshot,
            })
            .applied
    );
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BindAt {
    BeforeSecondStream,
    BeforeSecondEnqueue,
    AfterBoth,
}

pub(super) async fn pending(
    pg: Option<&vm2_store::Store>,
    creds: (
        &std::path::Path,
        &crate::cp_routes::codex_cred_runtime::GatewaySlotCredRuntime,
    ),
    at: BindAt,
    pct: u32,
    explicit: bool,
) {
    use crate::cp_routes::codex_cred_runtime::tests::refresh_identity;
    use crate::wiring::quota_pg_tests::{enqueue, flush_pending};
    let t = CLOCK_T0;
    let (dir, rt) = creds;
    let x = versioned("", 1);
    if let Some(pg) = pg {
        reset_fixture(pg).await;
        replace(pg, &x).await;
    }
    let (engine, clock) = boot_standby(&x, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut pending = std::collections::HashMap::new();
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":pct}}),
    );
    enqueue(&engine, &mut pending, rx.try_recv().unwrap());
    assert_eq!(pending["vm-test"].grant, quota_grant(&x));
    let weekly = || {
        stream_frame(
            &mut stream_tap(&engine, &tx),
            json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
        )
    };
    if !matches!(at, BindAt::BeforeSecondStream) {
        weekly();
    }
    if matches!(at, BindAt::AfterBoth) {
        enqueue(&engine, &mut pending, rx.try_recv().unwrap());
        assert_eq!(pending["vm-test"].grant, quota_grant(&x));
    }
    let a = if pg.is_some() {
        refresh_identity(rt, "vm-test", &x, "fake-a").await.unwrap()
    } else {
        write_vm(dir, &x);
        let files = vm2_slot::vm_file::VmStore::new(
            dir.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::FixedClock(t as i64)),
        );
        crate::cp_routes::vm_codex::mirror_identity_for_test(&files, &x, "fake-a").await
    };
    clock.set(t + 1);
    rotate(&engine, &a, None, t + 1);
    if explicit {
        threshold(&engine);
    }
    if matches!(at, BindAt::BeforeSecondStream) {
        weekly();
    }
    if !matches!(at, BindAt::AfterBoth) {
        let second = rx.try_recv().unwrap();
        assert_eq!(second.used_5h_pct, None);
        enqueue(&engine, &mut pending, second);
    }
    let held = pending["vm-test"].used_5h_pct;
    let mut record = None;
    flush_pending(&engine, pg, &mut record, pending).await;
    let row = committed(pg, &mut record).await;
    control_plane_tick(&engine, &a, Some(&row));
    let disk = read_vm(dir, "vm-test");
    assert_eq!(disk, a);
    let cold = boot_standby(&disk, Some(&row), t + 3).0;
    if explicit {
        threshold(&cold);
    }
    if let Some(pg) = pg {
        reset_fixture(pg).await;
    }
    let expected = (pct as f32, 40.);
    assert_eq!(
        (held, windows(&engine), windows(&cold)),
        (Some(f64::from(pct)), expected, expected),
        "{at:?}"
    );
    assert_eq!(
        row["extra"]["codex_quota_account"],
        quota_grant(&a).account_key.as_str()
    );
    assert!(!can_acquire(&engine).await && !can_acquire(&cold).await);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_pending() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 3).await.unwrap();
    let (dir, rt) = crate::cp_routes::codex_cred_runtime::tests::late_grant_fixture().await;
    for pct in [99, 100] {
        for at in [
            BindAt::BeforeSecondStream,
            BindAt::BeforeSecondEnqueue,
            BindAt::AfterBoth,
        ] {
            pending(Some(&pg), (&dir, &rt), at, pct, true).await;
        }
    }
    pending(
        Some(&pg),
        (&dir, &rt),
        BindAt::BeforeSecondStream,
        100,
        false,
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

const OLD_HEALTH: &str = "INSERT INTO scheduler_credential_health_states(node_type,node_id,axis,scope_kind,scope_id,channel,code,source,observed_at_ms,updated_at)
    VALUES ('codex_vm','vm-test','credential','account','','codex_kernel','credential_revoked','inference',1800000000000,'2026-12-20T00:00:00Z')";

pub(super) async fn legacy(pg: &vm2_store::Store, p: bool, h: bool) {
    let c = pg.db().write().await.unwrap();
    if p {
        c.batch_execute(round12::OLD_BAN).await.unwrap();
    }
    if h {
        c.batch_execute(OLD_HEALTH).await.unwrap();
    }
}

pub(super) async fn restore(
    store: &gateway_store::SchedulerPersistenceStore,
    vm: &Value,
    now: u64,
    p: bool,
    h: bool,
) -> Arc<SchedulerEngine> {
    let engine = boot_standby(vm, None, now).0;
    let penalties = store
        .load_penalties_for_topology(now, |key| engine.config_snapshot().codex_grant(key))
        .await
        .unwrap();
    let health = store.load_credential_health_states(now).await.unwrap();
    engine.hydrate_persisted_state(&[], &penalties, &[]);
    let loaded = engine.hydrate_credential_health_states(&health);
    control_plane_tick(&engine, vm, None);
    check_guard(&engine, p, h).await;
    let owner = quota_grant(vm);
    assert_eq!(
        penalties
            .iter()
            .filter(|row| row.codex_grant == owner)
            .count(),
        usize::from(p)
    );
    assert_eq!(
        health.iter().filter(|row| row.codex_grant == owner).count(),
        usize::from(h)
    );
    assert_eq!(loaded, usize::from(h));
    engine
}

pub(super) async fn check_guard(engine: &SchedulerEngine, p: bool, h: bool) {
    let node = live_node(engine);
    assert_eq!(
        (
            node.permanent_unschedulable,
            node.schedulable,
            can_acquire(engine).await
        ),
        (p, !h, !p && !h)
    );
}

#[derive(Clone, Copy)]
pub(super) enum GuardAt {
    Committed,
    Delayed,
    Restored,
    BindFirst,
}

pub(super) async fn only_guard(pg: &vm2_store::Store, at: GuardAt, p: bool, h: bool) {
    let store = persistence(pg).await;
    let t = CLOCK_T0;
    let x = versioned("", 1);
    let a = versioned("fake-a", 1);
    let (root, _files) = temp_vm_store("fake-only-guard");
    write_vm(&root, &x);
    let mut delayed = None;
    let online = match at {
        GuardAt::Committed | GuardAt::Delayed => {
            replace(pg, &x).await;
            let engine = boot_standby(&x, None, t).0;
            revoke(round10::acquire(&engine).await, Some("oauth_revoked"));
            let batch = health_batch(&engine);
            if matches!(at, GuardAt::Committed) {
                store.persist_drain_batch(&batch).await.unwrap();
            } else {
                delayed = Some(batch);
            }
            Some(engine)
        }
        GuardAt::Restored | GuardAt::BindFirst => {
            legacy(pg, p, h).await;
            if matches!(at, GuardAt::Restored) {
                Some(restore(&store, &x, t, p, h).await)
            } else {
                None
            }
        }
    };
    assert!(
        pg.codex_slot_runtime()
            .bind_refresh_account("vm-test", &quota_grant(&a))
            .await
            .unwrap()
    );
    write_vm(&root, &a);
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, a);
    if let Some(engine) = &online {
        rotate(engine, &a, None, t + 1);
        control_plane_tick(engine, &a, None);
    }
    if let Some(batch) = delayed {
        store.persist_drain_batch(&batch).await.unwrap();
    }
    // A later topology repair must not mask a missing transactional migration.
    let owner = quota_grant(&disk);
    assert_eq!(
        store
            .load_active_node_penalties(t + 2)
            .await
            .unwrap()
            .iter()
            .filter(|r| r.codex_grant == owner)
            .count(),
        usize::from(p)
    );
    assert_eq!(
        store
            .load_credential_health_states(t + 2)
            .await
            .unwrap()
            .iter()
            .filter(|r| r.codex_grant == owner)
            .count(),
        usize::from(h)
    );
    for offset in [3, 4] {
        restore(&store, &disk, t + offset, p, h).await;
    }
    if let Some(engine) = online {
        check_guard(&engine, p, h).await;
    }
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_only_guard() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 3).await.unwrap();
    for at in [
        GuardAt::Committed,
        GuardAt::Delayed,
        GuardAt::Restored,
        GuardAt::BindFirst,
    ] {
        only_guard(&pg, at, true, true).await;
    }
    for at in [GuardAt::Restored, GuardAt::BindFirst] {
        only_guard(&pg, at, false, true).await;
        only_guard(&pg, at, true, false).await;
    }
}

pub(super) async fn recover(pg: &vm2_store::Store, replace_file: bool) {
    let store = persistence(pg).await;
    let t = CLOCK_T0;
    let (root, _) = temp_vm_store("fake-recover");
    let a = versioned("fake-a", 1);
    let b = versioned("fake-b", 2);
    write_vm(&root, &a);
    replace(pg, &a).await;
    let (engine, clock) = boot_standby(&a, None, t);
    let pause = Arc::new(panel::Pause::default());
    let state = panel::state(&root, engine.clone(), pause.clone(), None);
    let request = vm2_panel::handlers::slots::lifecycle::recover(
        axum::extract::State(state),
        panel::meta("recover"),
        panel::auth(),
    );
    tokio::pin!(request);
    tokio::select! {
        _ = pause.entered.notified() => (),
        response = &mut request => panic!("early recovery response {:?}", response.status()),
    }
    clock.set(t + 1);
    if replace_file {
        write_vm(&root, &b);
    }
    replace(pg, &b).await;
    rotate(&engine, &b, None, t + 1);
    control_plane_tick(&engine, &b, None);
    clock.set(t + 2);
    round12::exhaust(
        round10::acquire(&engine).await,
        scheduler_proto::ErrorClass::QuotaExhausted,
        false,
    );
    store
        .persist_drain_batch(&health_batch(&engine))
        .await
        .unwrap();
    control_plane_tick(&engine, &b, None);
    clock.set(t + 3);
    pause.resume.notify_one();
    let response = request.await;
    let delta = health_batch(&engine);
    store.persist_drain_batch(&delta).await.unwrap();
    let penalties = store.load_active_node_penalties(t + 4).await.unwrap();
    let health = store.load_credential_health_states(t + 4).await.unwrap();
    if !replace_file {
        write_vm(&root, &b);
    }
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let cold = boot_standby(&disk, None, t + 4).0;
    cold.hydrate_persisted_state(&[], &penalties, &[]);
    cold.hydrate_credential_health_states(&health);
    control_plane_tick(&cold, &disk, None);
    reset_fixture(pg).await;
    assert_eq!(
        (
            live_node(&engine).node_cooldown_until_ms,
            penalties.len(),
            health.len(),
            live_node(&cold).node_cooldown_until_ms,
        ),
        (t + 3_600_002, 1, 1, t + 3_600_002)
    );
    // The all-cooled pool permits a single probe, never ordinary traffic.
    assert!(can_acquire(&cold).await && live_node(&cold).probe_in_flight);
    assert!(!can_acquire(&cold).await);
    assert_eq!(disk, b);
    assert!(delta.penalty_deletes.is_empty() && delta.credential_health_deletes.is_empty());
    assert_eq!(response.status(), http::StatusCode::CONFLICT);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_recover() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    recover(&pg, true).await;
    recover(&pg, false).await;
}

pub(super) async fn missing_id(pg: &vm2_store::Store, first: &str, p: bool, h: bool) {
    let store = persistence(pg).await;
    let x = versioned("", 1);
    legacy(pg, p, h).await;
    let mut grant = quota_grant(&x);
    if first != "slot" {
        grant.account_key.clear();
    }
    match first {
        "clear" | "slot" => {
            let _ = pg
                .codex_slot_runtime()
                .clear_refresh_error("vm-test", "2026-12-20T00:00:00Z", &grant)
                .await
                .unwrap()
                .into_parts();
        }
        "replace" => {
            let _ = pg
                .codex_slot_runtime()
                .replace_grant("vm-test", &grant)
                .await
                .unwrap()
                .into_parts();
        }
        "restore" => (),
        _ => unreachable!(),
    }
    for offset in [3, 4] {
        restore(&store, &x, CLOCK_T0 + offset, p, h).await;
    }
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_null() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    for first in ["clear", "replace", "restore", "slot"] {
        missing_id(&pg, first, true, true).await;
        missing_id(&pg, first, false, true).await;
    }
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_upgrade() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    for case in ["013", "unversioned", "package", "marker"] {
        for (p, h) in [(true, true), (true, false), (false, true)] {
            let store = persistence(&pg).await;
            let (root, _) = temp_vm_store("fake-evidence");
            let a = codex_vm_with_account("fake-a");
            write_vm(&root, &a);
            legacy(&pg, p, h).await;
            let b = match case {
                "013" => {
                    pg.db().write().await.unwrap().batch_execute("INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,updated_at) VALUES ('vm-test','fake-a',100,'2026-12-20T00:00:00Z')").await.unwrap();
                    versioned("fake-b", 2)
                }
                "package" => round11::package_write(Some(&pg), &a, "fake-b").await,
                "unversioned" | "marker" => {
                    let old = boot_standby(&a, None, CLOCK_T0).0;
                    write_five(&old, Some(&pg), &mut None, 100).await;
                    if case == "marker" {
                        versioned("fake-b", 2)
                    } else {
                        codex_vm_with_account("fake-b")
                    }
                }
                _ => unreachable!(),
            };
            write_vm(&root, &b);
            let disk = read_vm(&root, "vm-test");
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(disk, b);
            for offset in [3, 4] {
                restore(&store, &disk, CLOCK_T0 + offset, false, false).await;
                assert_eq!(
                    store
                        .load_active_node_penalties(CLOCK_T0 + offset)
                        .await
                        .unwrap()
                        .len(),
                    usize::from(p)
                );
                assert_eq!(
                    store
                        .load_credential_health_states(CLOCK_T0 + offset)
                        .await
                        .unwrap()
                        .len(),
                    usize::from(h)
                );
                assert_eq!(
                    pg.codex_slot_runtime()
                        .get("vm-test")
                        .await
                        .unwrap()
                        .is_some(),
                    case == "unversioned"
                );
            }
        }
    }
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_ack() {
    use crate::handover::drain_and_persist_scheduler_state;
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    for same_generation in [true, false] {
        let store = persistence(&pg).await;
        let x = versioned("", 1);
        replace(&pg, &x).await;
        let engine = boot_standby(&x, None, CLOCK_T0).0;
        round12::observe_revocation(&engine, &x);
        let owner = if same_generation {
            versioned("fake-a", 1)
        } else {
            versioned("fake-b", 2)
        };
        if same_generation {
            assert!(
                pg.codex_slot_runtime()
                    .bind_refresh_account("vm-test", &quota_grant(&owner))
                    .await
                    .unwrap()
            );
        } else {
            replace(&pg, &owner).await;
        }
        rotate(&engine, &owner, None, CLOCK_T0 + 1);
        let n = drain_and_persist_scheduler_state(&engine, Some(&store), "fake-ack").await;
        assert_eq!(n, usize::from(same_generation));
        assert!(health_batch(&engine).credential_health_upserts.is_empty());
        assert_eq!(
            drain_and_persist_scheduler_state(&engine, Some(&store), "fake-empty").await,
            0
        );
        restore(&store, &owner, CLOCK_T0 + 3, false, same_generation).await;
        let batch = scheduler_proto::DrainResponse {
            penalty_deletes: vec![scheduler_proto::PenaltyDeleteKeyDto {
                node_key: NODE_KEY.into(),
                model_scope: "*".into(),
                codex_grant: quota_grant(&owner),
            }],
            ..Default::default()
        };
        assert_eq!(store.persist_drain_batch(&batch).await.unwrap(), 0);
    }
    reset_fixture(&pg).await;
}

pub(super) async fn schedule(pg: &vm2_store::Store, swap: bool) {
    schedule_at(pg, swap, false).await;
}

async fn schedule_at(pg: &vm2_store::Store, swap: bool, advance_after_check: bool) {
    let store = persistence(pg).await;
    let a = versioned("fake-a", 1);
    let mut b = versioned("fake-b", 2);
    b["schedule_off"] = json!(true);
    b["schedulable"] = json!(false);
    b["proxy"] = json!({"id":"fake-exit","host":"127.0.0.1","port":1080});
    let (root, _) = temp_vm_store("fake-schedule");
    let original = if swap { &a } else { &b };
    write_vm(&root, original);
    replace(pg, original).await;
    let engine = boot_standby(if advance_after_check { &b } else { &a }, None, CLOCK_T0).0;
    let rt = Arc::new(round12::ClearRuntime {
        engine: engine.clone(),
        pg: pg.clone(),
        entered: Default::default(),
        resume: Default::default(),
        pause_schedule: true,
        advance_after_check,
    });
    let state = panel::state(&root, engine.clone(), Default::default(), Some(rt.clone()));
    let request = vm2_panel::handlers::slots::sched::schedulable(
        axum::extract::State(state),
        panel::meta("schedulable"),
        panel::auth(),
        axum::body::Body::from(r#"{"schedulable":true}"#),
    );
    tokio::pin!(request);
    tokio::select! {
        _ = rt.entered.notified() => (),
        response = &mut request => panic!("early schedule response {:?}",response.status()),
    }
    if swap {
        write_vm(&root, &b);
        replace(pg, &b).await;
        rotate(&engine, &b, None, CLOCK_T0 + 1);
    }
    rt.resume.notify_one();
    let response = request.await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(response.status(), http::StatusCode::CONFLICT);
    assert_eq!(disk, b);
    assert!(
        store
            .load_active_node_penalties(CLOCK_T0 + 3)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .load_credential_health_states(CLOCK_T0 + 3)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    let cold = boot_standby(&disk, None, CLOCK_T0 + 3).0;
    control_plane_tick(&cold, &disk, None);
    assert!(!can_acquire(&cold).await);
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_schedule() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    schedule(&pg, false).await;
    schedule(&pg, true).await;
    schedule_at(&pg, false, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4722_races() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    let runtime = pg.codex_slot_runtime();
    let x = versioned("", 1);
    let a = quota_grant(&versioned("fake-a", 1));
    let b = quota_grant(&versioned("fake-b", 1));
    let next = quota_grant(&versioned("fake-b", 2));
    let id = "vm-test";
    for _ in 0..32 {
        let store = persistence(&pg).await;
        replace(&pg, &x).await;
        legacy(&pg, true, true).await;
        let (left, right) = tokio::join!(
            runtime.bind_refresh_account(id, &a),
            runtime.bind_refresh_account(id, &b)
        );
        let winner = match (left.unwrap(), right.unwrap()) {
            (true, false) => &a,
            (false, true) => &b,
            _ => panic!("binding must have exactly one winner"),
        };
        assert!(runtime.bind_refresh_account(id, winner).await.unwrap());
        assert_eq!(
            &store.load_active_node_penalties(CLOCK_T0).await.unwrap()[0].codex_grant,
            winner
        );
        assert_eq!(
            &store.load_credential_health_states(CLOCK_T0).await.unwrap()[0].codex_grant,
            winner
        );
        reset_fixture(&pg).await;
        replace(&pg, &x).await;
        let (bind, replace) = tokio::join!(
            runtime.bind_refresh_account(id, &a),
            runtime.replace_grant(id, &next)
        );
        bind.unwrap();
        assert!(*replace.unwrap().value());
        assert!(runtime.bind_refresh_account(id, &next).await.unwrap());
        assert!(!runtime.bind_refresh_account(id, &a).await.unwrap());
    }
    reset_fixture(&pg).await;
}
