use super::*;
use crate::cp_routes::codex_cred_runtime::{
    GatewaySlotCredRuntime,
    tests::{late_grant_fixture, refresh_identity},
};
use crate::handover::drain_and_persist_scheduler_state;
use gateway_store::SchedulerPersistenceStore;
use round10::{acquire, replace, reset_fixture, rotate, versioned};
use round11::revoke;
use round13::{check_guard, restore};
use vm2_schedcfg::codex::quota_grant;

pub(super) async fn persistence(pg: &vm2_store::Store) -> SchedulerPersistenceStore {
    let store = round13::persistence(pg).await;
    let db = pg.db().write().await.unwrap();
    for (ddl, table) in [
        (
            include_str!("../../../../../../../migrations/001_init.sql"),
            "settings",
        ),
        (
            include_str!("../../../../../../../migrations/008_scheduler_center.sql"),
            "scheduler_sticky_bindings",
        ),
    ] {
        let start = ddl
            .find(&format!("CREATE TABLE IF NOT EXISTS {table} ("))
            .unwrap();
        db.batch_execute(ddl[start..].split_once(';').unwrap().0)
            .await
            .unwrap();
    }
    db.batch_execute(include_str!(
        "../../../../../../../migrations/018_vm_daily_session_creations.sql"
    ))
    .await
    .unwrap();
    store
}

pub(super) async fn settle(engine: &SchedulerEngine, store: &SchedulerPersistenceStore) {
    drain_and_persist_scheduler_state(engine, Some(store), "fake-review").await;
    assert_eq!(
        drain_and_persist_scheduler_state(engine, Some(store), "fake-replay").await,
        0
    );
    let markers = engine.drain_persistence(Default::default()).unwrap();
    assert!(markers.batch_id.is_none());
}

async fn bind(pg: &vm2_store::Store, vm: &Value) {
    assert!(
        pg.codex_slot_runtime()
            .bind_refresh_account("vm-test", &quota_grant(vm))
            .await
            .unwrap()
    );
}

fn sync(engine: &SchedulerEngine, vm: &Value, t: u64) {
    rotate(engine, vm, None, t);
    control_plane_tick(engine, vm, None);
}

pub(super) async fn late(pg: &vm2_store::Store, after_release: bool, replacement: bool) {
    let t = CLOCK_T0;
    let store = persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-late");
    let x = versioned("", 1);
    write_vm(&root, &x);
    replace(pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, t);
    let lease = acquire(&engine).await;
    clock.set(t + 1);
    let next = if replacement {
        versioned("fake-b", 2)
    } else {
        versioned("fake-a", 1)
    };
    if replacement {
        replace(pg, &next).await;
    } else {
        bind(pg, &next).await;
    }
    write_vm(&root, &next);
    if !after_release {
        sync(&engine, &next, t + 1);
    }
    clock.set(t + 2);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    FailoverRunner::apply_codex_response_on(
        &engine,
        Some(&crate::wiring::build_codex_runtime_persist_hook(
            engine.clone(),
            tx,
        )),
        NODE_KEY.into(),
        ("vm-test", &quota_grant(&x)),
        http::StatusCode::UNAUTHORIZED,
        &http::HeaderMap::new(),
        Some(r#"{"error":{"code":"oauth_revoked"}}"#),
    );
    revoke(lease, Some("oauth_revoked"));
    assert!(drain(&mut rx).is_empty());
    if after_release {
        sync(&engine, &next, t + 2);
    }
    settle(&engine, &store).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, next);
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    restore(&store, &disk, t + 3, !replacement, !replacement).await;
    check_guard(&engine, !replacement, !replacement).await;
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_late() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 3).await.unwrap();
    for (after, replace) in [(true, false), (false, true), (false, false)] {
        late(&pg, after, replace).await;
    }
}

async fn check_probe(engine: &SchedulerEngine, scopes: usize) {
    let node = live_node(engine);
    assert!(!node.permanent_unschedulable && node.schedulable);
    assert_eq!(node.active_model_cooldowns, scopes);
    assert!(round13::can_acquire(engine).await && live_node(engine).probe_in_flight);
    assert!(!round13::can_acquire(engine).await);
}

pub(super) async fn mixed(pg: &vm2_store::Store, delete: bool) {
    use scheduler_proto::{ErrorClass, FailureReport, ReleaseOutcome, UnrestRequest};
    let t = CLOCK_T0;
    let store = persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-mixed-scopes");
    let x = versioned("", 1);
    let a = versioned("fake-a", 1);
    write_vm(&root, &x);
    replace(pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, t);
    let first = acquire(&engine).await;
    if delete {
        revoke(first, Some("oauth_revoked"));
        settle(&engine, &store).await;
        assert_eq!(store.load_active_node_penalties(t).await.unwrap().len(), 1);
        assert_eq!(
            store.load_credential_health_states(t).await.unwrap().len(),
            1
        );
        clock.set(t + 1);
        assert!(
            engine
                .unrest_for_grant(
                    UnrestRequest {
                        node_key: NODE_KEY.into(),
                        model_scope: None,
                        permanent_only: false,
                        clear_ban: true,
                        credential_replaced: false,
                    },
                    &quota_grant(&x)
                )
                .ok
        );
    } else {
        round12::exhaust(first, ErrorClass::QuotaExhausted, true);
    }
    clock.set(t + 1);
    bind(pg, &a).await;
    write_vm(&root, &a);
    let sync_at = t + 1 + u64::from(delete);
    clock.set(sync_at);
    sync(&engine, &a, sync_at);
    clock.set(sync_at + 1);
    let model = if delete { "gpt-5" } else { "gpt-4o" };
    let id = if delete { "fake-later" } else { "fake-second" };
    let req = serde_json::from_value(json!({
        "request_id":id, "origin_pool_id":"__virtual_codex__",
        "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
        "model":model, "session_id":id, "skip_session_gate":true
    }))
    .unwrap();
    let lease = engine.acquire(req).await.unwrap();
    gateway_upstream::lease_guard::LeaseGuard::with_node(
        engine.clone(),
        lease.lease_id,
        lease.selected_node.node_key,
    )
    .release_failure(
        ReleaseOutcome::Error,
        FailureReport {
            http_status: 429,
            error_class: ErrorClass::QuotaExhausted,
            retry_after_sec: Some(3600),
            cooldown_scope: Some(model.into()),
            quota_exhausted_confirmed: Some(true),
            ..Default::default()
        },
        None,
    );
    settle(&engine, &store).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, a);
    let scopes = if delete { 1 } else { 2 };
    check_probe(&engine, scopes).await;
    let now = sync_at + 2;
    let p = store.load_active_node_penalties(now).await.unwrap();
    let h = store.load_credential_health_states(now).await.unwrap();
    assert_eq!((p.len(), h.len()), (scopes, scopes));
    assert!(
        p.iter()
            .all(|row| row.codex_grant == quota_grant(&a) && row.model_scope != "*")
    );
    assert!(h.iter().all(|row| row.codex_grant == quota_grant(&a)));
    let cold = boot_standby(&disk, None, now).0;
    cold.hydrate_persisted_state(&[], &p, &[]);
    cold.hydrate_credential_health_states(&h);
    control_plane_tick(&cold, &disk, None);
    check_probe(&cold, scopes).await;
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_mixed_write() {
    let _guard = PG_SLOT.lock().await;
    mixed(&fresh_database(CLOCK_T0 + 3).await.unwrap(), false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_mixed_delete() {
    let _guard = PG_SLOT.lock().await;
    mixed(&fresh_database(CLOCK_T0 + 4).await.unwrap(), true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_same_scope_order() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 3).await.unwrap();
    for delete_last in [false, true] {
        let store = persistence(&pg).await;
        let x = versioned("", 1);
        let a = versioned("fake-a", 1);
        replace(&pg, &x).await;
        let (engine, clock) = boot_standby(&x, None, t);
        revoke(acquire(&engine).await, Some("oauth_revoked"));
        if !delete_last {
            settle(&engine, &store).await;
        }
        let clear = |vm| {
            assert!(
                engine
                    .unrest_for_grant(
                        scheduler_proto::UnrestRequest {
                            node_key: NODE_KEY.into(),
                            model_scope: None,
                            permanent_only: false,
                            clear_ban: true,
                            credential_replaced: false,
                        },
                        &quota_grant(vm)
                    )
                    .ok
            );
        };
        if !delete_last {
            clear(&x);
        }
        bind(&pg, &a).await;
        clock.set(t + 1);
        sync(&engine, &a, t + 1);
        if delete_last {
            clear(&a);
        } else {
            let request = serde_json::from_value(json!({
                "request_id":"fake-revoke-again", "origin_pool_id":"__virtual_codex__",
                "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
                "model":"gpt-5", "session_id":"fake-revoke-again", "skip_session_gate":true
            }))
            .unwrap();
            let lease = engine.acquire(request).await.unwrap();
            revoke(
                gateway_upstream::lease_guard::LeaseGuard::with_node(
                    engine.clone(),
                    lease.lease_id,
                    lease.selected_node.node_key,
                ),
                Some("oauth_revoked"),
            );
        }
        settle(&engine, &store).await;
        restore(&store, &a, t + 3, !delete_last, !delete_last).await;
        reset_fixture(&pg).await;
    }
}

pub(super) async fn restricted(
    pg: &vm2_store::Store,
    vm: &Value,
    quota: bool,
) -> (SchedulerPersistenceStore, Arc<SchedulerEngine>) {
    let store = persistence(pg).await;
    replace(pg, vm).await;
    let (engine, clock) = boot_standby(vm, None, CLOCK_T0);
    let lease = acquire(&engine).await;
    if quota {
        round12::exhaust(lease, scheduler_proto::ErrorClass::QuotaExhausted, false);
        assert_eq!(
            live_node(&engine).node_cooldown_until_ms,
            CLOCK_T0 + 3_600_000
        );
    } else {
        revoke(lease, Some("oauth_revoked"));
        assert!(live_node(&engine).permanent_unschedulable);
        assert!(!round13::can_acquire(&engine).await);
    }
    settle(&engine, &store).await;
    assert_eq!(
        store
            .load_active_node_penalties(CLOCK_T0)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .load_credential_health_states(CLOCK_T0)
            .await
            .unwrap()
            .len(),
        1
    );
    clock.set(CLOCK_T0 + 1);
    (store, engine)
}

pub(super) async fn manual(pg: &vm2_store::Store, rt: &mut GatewaySlotCredRuntime, quota: bool) {
    let x = versioned("", 1);
    let (store, engine) = restricted(pg, &x, quota).await;
    rt.engine = engine.clone();
    let dir = &rt.project_root;
    let a = refresh_identity(rt, "vm-test", &x, "fake-a").await.unwrap();
    assert_eq!(quota_grant(&a), quota_grant(&versioned("fake-a", 1)));
    assert_eq!(a, read_vm(dir, "vm-test"));
    std::fs::remove_file(dir.join("vms/vm-test/codex-credentials.json")).unwrap();
    sync(&engine, &a, CLOCK_T0 + 2);
    settle(&engine, &store).await;
    let now = CLOCK_T0 + 3;
    let cold = boot_standby(&a, None, now).0;
    let penalties = store.load_active_node_penalties(now).await.unwrap();
    let health = store.load_credential_health_states(now).await.unwrap();
    cold.hydrate_persisted_state(&[], &penalties, &[]);
    cold.hydrate_credential_health_states(&health);
    control_plane_tick(&cold, &a, None);
    for current in [&engine, &cold] {
        if quota {
            assert_eq!(
                live_node(current).node_cooldown_until_ms,
                CLOCK_T0 + 3_600_000
            );
            check_probe(current, 0).await;
        } else {
            check_guard(current, true, true).await;
        }
    }
    assert_eq!((penalties.len(), health.len()), (1, 1));
    assert_eq!(penalties[0].codex_grant, quota_grant(&a));
    assert_eq!(health[0].codex_grant, quota_grant(&a));
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_manual() {
    let _guard = PG_SLOT.lock().await;
    let (dir, mut rt) = late_grant_fixture().await;
    manual(
        &fresh_database(CLOCK_T0 + 3).await.unwrap(),
        Arc::get_mut(&mut rt).unwrap(),
        false,
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_manual_429() {
    let _guard = PG_SLOT.lock().await;
    let (dir, mut rt) = late_grant_fixture().await;
    manual(
        &fresh_database(CLOCK_T0 + 3).await.unwrap(),
        Arc::get_mut(&mut rt).unwrap(),
        true,
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) async fn interrupted(
    pg: &vm2_store::Store,
    rt: &mut GatewaySlotCredRuntime,
    io_failure: bool,
) {
    let t = CLOCK_T0;
    let x = versioned("", 1);
    let a = versioned("fake-a", 1);
    let (store, engine) = restricted(pg, &x, false).await;
    rt.engine = engine.clone();
    let dir = &rt.project_root;
    write_vm(dir, &x);
    if io_failure {
        let conflict = dir.join("vms/vm-test/codex-credentials.json");
        std::fs::create_dir_all(&conflict).unwrap();
        let error = refresh_identity(rt, "vm-test", &x, "fake-a")
            .await
            .unwrap_err();
        std::fs::remove_dir(conflict).unwrap();
        assert_eq!(error, 500);
    } else {
        bind(pg, &a).await;
    }
    let disk = read_vm(dir, "vm-test");
    assert_eq!(quota_grant(&disk), quota_grant(&x));
    let revision = pg.db().write().await.unwrap().query_one(
        "SELECT grant_account FROM codex_slot_revision WHERE vm_id='vm-test' AND grant_version=1", &[]
    ).await.unwrap();
    assert_eq!(
        revision.get::<_, String>(0),
        quota_grant(&a).account_key.as_str()
    );
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    let penalties = store.load_active_node_penalties(t + 2).await.unwrap();
    let health = store.load_credential_health_states(t + 2).await.unwrap();
    assert_eq!((penalties.len(), health.len()), (1, 1));
    assert_eq!(penalties[0].codex_grant, quota_grant(&a));
    assert_eq!(health[0].codex_grant, quota_grant(&a));
    control_plane_tick(&engine, &disk, None);
    assert!(live_node(&engine).permanent_unschedulable && !round13::can_acquire(&engine).await);
    settle(&engine, &store).await;
    let cold = boot_standby(&disk, None, t + 3).0;
    crate::handover::hydrate_scheduler_state_from_store(&cold, &store, "fake-mid-commit")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, None);
    check_guard(&cold, true, true).await;
    sync(&cold, &disk, t + 4);
    check_guard(&cold, true, true).await;
    write_vm(dir, &a);
    sync(&cold, &read_vm(dir, "vm-test"), t + 5);
    check_guard(&cold, true, true).await;
    restore(&store, &a, t + 6, true, true).await;
    let b = versioned("fake-b", 2);
    sync(&cold, &b, t + 7);
    check_guard(&cold, false, false).await;
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_mid_io() {
    let _guard = PG_SLOT.lock().await;
    let (dir, mut rt) = late_grant_fixture().await;
    interrupted(
        &fresh_database(CLOCK_T0 + 3).await.unwrap(),
        Arc::get_mut(&mut rt).unwrap(),
        true,
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_mid_commit() {
    let _guard = PG_SLOT.lock().await;
    let (dir, mut rt) = late_grant_fixture().await;
    interrupted(
        &fresh_database(CLOCK_T0 + 3).await.unwrap(),
        Arc::get_mut(&mut rt).unwrap(),
        false,
    )
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) async fn evidence(pg: &vm2_store::Store, column: &str, marker: Option<&str>) {
    let t = CLOCK_T0;
    let _store = persistence(pg).await;
    let b = versioned("fake-b", 2);
    let (root, _files) = temp_vm_store("fake-evidence");
    write_vm(&root, &b);
    if let Some(account) = marker {
        let legacy = boot_standby(&codex_vm_with_account(account), None, t).0;
        write_five(&legacy, Some(pg), &mut None, 100).await;
        assert_eq!(
            pg.db()
                .write()
                .await
                .unwrap()
                .execute(
                    "UPDATE codex_slot_runtime SET chatgpt_account_id=$1 WHERE vm_id='vm-test'",
                    &[&column]
                )
                .await
                .unwrap(),
            1
        );
    } else {
        pg.db().write().await.unwrap().execute(
            "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,usage_updated_at,updated_at)
             VALUES ('vm-test',$1,100,'2027-01-15T08:00:00Z','2027-01-15T08:00:00Z')", &[&column]
        ).await.unwrap();
    }
    let disk = read_vm(&root, "vm-test");
    assert_eq!(disk, b);
    std::fs::remove_dir_all(root).unwrap();
    let before = committed(Some(pg), &mut None).await;
    let (online, clock) = boot_standby(&disk, Some(&before), t + 1);
    control_plane_tick(&online, &disk, Some(&before));
    let owned = marker.filter(|key| !key.is_empty()).unwrap_or(column) == "fake-b";
    let expected = if owned { (100.0, 0.0) } else { (0.0, 0.0) };
    assert_eq!(windows(&online), expected, "before claim");
    assert_eq!(round13::can_acquire(&online).await, !owned);
    let _ = pg
        .codex_slot_runtime()
        .clear_refresh_error("vm-test", "2026-12-20T00:00:00Z", &quota_grant(&disk))
        .await
        .unwrap()
        .into_parts();
    let after = pg
        .codex_slot_runtime()
        .get("vm-test")
        .await
        .unwrap()
        .map(|row| serde_json::to_value(row).unwrap());
    clock.set(t + 2);
    control_plane_tick(&online, &disk, after.as_ref());
    assert_eq!(windows(&online), expected);
    let cold = boot_standby(&disk, after.as_ref(), t + 4).0;
    control_plane_tick(&cold, &disk, after.as_ref());
    assert_eq!(
        (windows(&cold), round13::can_acquire(&cold).await),
        (expected, !owned),
        "cold {column}/{marker:?}"
    );
    assert_eq!(after.is_some(), owned);
    if let Some(row) = after {
        assert_eq!(row["extra"]["codex_grant_version"], 2);
        assert_eq!(
            row["extra"]["codex_quota_account"],
            quota_grant(&b).account_key.as_str()
        );
    }
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_evidence() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    for (column, marker) in [
        ("fake-b", "fake-b"),
        ("fake-b", "fake-a"),
        ("fake-a", "fake-b"),
    ] {
        evidence(&pg, column, Some(marker)).await;
    }
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4725_column_only() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    evidence(&pg, "fake-b", None).await;
    evidence(&pg, "fake-b", Some("")).await;
}
