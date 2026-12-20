use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
use round11::{health_batch, persistence, revoke};
use vm2_schedcfg::codex::quota_grant;

async fn can_acquire(engine: &SchedulerEngine) -> bool {
    let request = serde_json::from_value(json!({
        "request_id":"fake-check", "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":"gpt-5", "session_id":"fake-check", "skip_session_gate":true
    }))
    .unwrap();
    engine.acquire(request).await.is_ok()
}

fn threshold(engine: &SchedulerEngine) {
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

pub(super) async fn pending(pg: &vm2_store::Store, at: BindAt, pct: u32, explicit: bool) {
    use crate::cp_routes::codex_cred_runtime::tests::{late_grant_fixture, refresh_identity};
    use crate::wiring::quota_pg_tests::{enqueue, flush_pending};
    let t = CLOCK_T0;
    reset_fixture(pg).await;
    let (dir, rt) = late_grant_fixture().await;
    let x = versioned("", 1);
    replace(pg, &x).await;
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
    let a = refresh_identity(&rt, "vm-test", &x, "fake-a")
        .await
        .unwrap();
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
    flush_pending(&engine, Some(pg), &mut None, pending).await;
    let row = committed(Some(pg), &mut None).await;
    control_plane_tick(&engine, &a, Some(&row));
    let disk = read_vm(&dir, "vm-test");
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(disk, a);
    let cold = boot_standby(&disk, Some(&row), t + 3).0;
    if explicit {
        threshold(&cold);
    }
    reset_fixture(pg).await;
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
    for pct in [99, 100] {
        for at in [
            BindAt::BeforeSecondStream,
            BindAt::BeforeSecondEnqueue,
            BindAt::AfterBoth,
        ] {
            pending(&pg, at, pct, true).await;
        }
    }
    pending(&pg, BindAt::BeforeSecondStream, 100, false).await;
}

const OLD_HEALTH: &str = "INSERT INTO scheduler_credential_health_states(node_type,node_id,axis,scope_kind,scope_id,channel,code,source,observed_at_ms,updated_at)
    VALUES ('codex_vm','vm-test','credential','account','','codex_kernel','credential_revoked','inference',1800000000000,'2026-12-20T00:00:00Z')";

async fn legacy(pg: &vm2_store::Store, p: bool, h: bool) {
    let c = pg.db().write().await.unwrap();
    if p {
        c.batch_execute(round12::OLD_BAN).await.unwrap();
    }
    if h {
        c.batch_execute(OLD_HEALTH).await.unwrap();
    }
}

async fn restore(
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

async fn check_guard(engine: &SchedulerEngine, p: bool, h: bool) {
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
