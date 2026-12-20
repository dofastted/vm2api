use super::*;
use crate::handover::drain_and_persist_scheduler_state;
use gateway_store::SchedulerPersistenceStore;
use round10::{acquire, replace, reset_fixture, rotate, versioned};
use round11::revoke;
use round13::{check_guard, restore};
use vm2_schedcfg::codex::quota_grant;

async fn persistence(pg: &vm2_store::Store) -> SchedulerPersistenceStore {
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

async fn settle(engine: &SchedulerEngine, store: &SchedulerPersistenceStore) {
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
