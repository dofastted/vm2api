use super::*;
use gateway_store::SchedulerPersistenceStore;
use round10::{acquire, replace, reset_fixture, rotate, versioned};
use scheduler_proto::{DrainResponse, ErrorClass, FailureReport, ReleaseOutcome};
use vm2_schedcfg::codex::quota_grant;

pub(super) async fn persistence(pg: &vm2_store::Store) -> SchedulerPersistenceStore {
    reset_fixture(pg).await;
    let ddl = include_str!("../../../../../../../migrations/008_scheduler_center.sql");
    let table = ddl
        .split_once("CREATE TABLE IF NOT EXISTS scheduler_node_penalties")
        .unwrap()
        .1
        .split_once(';')
        .unwrap()
        .0;
    let c = pg.db().write().await.unwrap();
    c.batch_execute(&format!(
        "CREATE TABLE IF NOT EXISTS scheduler_node_penalties {table};"
    ))
    .await
    .unwrap();
    for sql in [
        include_str!("../../../../../../../migrations/034_credential_health_states.sql"),
        include_str!("../../../../../../../migrations/047_codex_penalty_grant.sql"),
        include_str!("../../../../../../../migrations/048_codex_health_grant.sql"),
        "DELETE FROM scheduler_node_penalties WHERE node_id='vm-test'; DELETE FROM scheduler_credential_health_states WHERE node_id='vm-test';",
    ] {
        c.batch_execute(sql).await.unwrap();
    }
    let pool = gateway_store::build_pg_pool(&std::env::var("QUOTA_TEST_DATABASE_URL").unwrap(), 2)
        .unwrap();
    SchedulerPersistenceStore::new(gateway_store::StoreDatabase::Postgres(pool))
}

pub(super) fn health_batch(engine: &SchedulerEngine) -> DrainResponse {
    let d = engine.drain_persistence(Default::default()).unwrap();
    DrainResponse {
        penalty_upserts: d.penalty_upserts,
        penalty_deletes: d.penalty_deletes,
        credential_health_upserts: d.credential_health_upserts,
        credential_health_deletes: d.credential_health_deletes,
        ..Default::default()
    }
}

pub(super) fn revoke(guard: gateway_upstream::lease_guard::LeaseGuard, signature: Option<&str>) {
    guard.release_failure(
        ReleaseOutcome::Error,
        FailureReport {
            http_status: 401,
            error_class: ErrorClass::PermanentBan,
            error_signature: signature.map(Into::into),
            ..Default::default()
        },
        None,
    );
}

async fn late_401(signature: Option<&str>) {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t + 3).await.unwrap();
    let store = persistence(&pg).await;
    let a = versioned("fake-a", 1);
    let b = versioned("fake-b", 2);
    let (root, _store) = temp_vm_store("fake-health");
    write_vm(&root, &a);
    let (engine, clock) = boot_standby(&a, None, t);
    let guard = acquire(&engine).await;
    clock.set(t + 1);
    write_vm(&root, &b);
    replace(&pg, &b).await;
    engine.unrest(scheduler_proto::UnrestRequest {
        node_key: NODE_KEY.into(),
        model_scope: None,
        permanent_only: false,
        clear_ban: true,
        credential_replaced: true,
    });
    engine.credential_replaced(scheduler_proto::HealthCredentialReplacedRequest {
        node_key: NODE_KEY.into(),
        source: Some("fake-edit".into()),
        observed_at_ms: Some(t + 1),
        ..Default::default()
    });
    let current = if signature.is_none() {
        boot_standby(&b, None, t + 1).0
    } else {
        engine.clone()
    };
    clock.set(t + 2);
    assert!(FailoverRunner::report_codex_revocation(
        &engine,
        NODE_KEY.into(),
        &quota_grant(&a),
        t,
        "oauth_revoked".into()
    ));
    revoke(guard, signature);
    let batch = health_batch(&engine);
    assert_eq!(batch.credential_health_upserts.len(), 1);
    store.persist_drain_batch(&batch).await.unwrap();
    rotate(&current, &b, None, t + 2);
    control_plane_tick(&current, &b, None);
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, b);
    let cold = boot_standby(&disk, None, t + 3).0;
    let penalties = store.load_active_node_penalties(t + 3).await.unwrap();
    let health = store.load_credential_health_states(t + 3).await.unwrap();
    cold.hydrate_persisted_state(&[], &penalties, &[]);
    cold.hydrate_credential_health_states(&health);
    control_plane_tick(&cold, &disk, None);
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    reset_fixture(&pg).await;
    assert_eq!(
        (
            live_node(&current).schedulable,
            penalties.len(),
            health.len(),
            live_node(&cold).schedulable
        ),
        (true, 0, 0, true)
    );
    // Even an already loaded old snapshot cannot re-lock the new grant.
    assert_eq!(
        cold.hydrate_credential_health_states(&batch.credential_health_upserts),
        0
    );
    assert!(live_node(&cold).schedulable);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn revoked_before_topology() {
    late_401(Some("oauth_revoked")).await;
    late_401(Some("invalid_grant")).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn reused_before_topology() {
    late_401(Some("refresh_token_reused")).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn revoked_other_engine() {
    late_401(None).await;
}
