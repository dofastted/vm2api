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
        include_str!("../../../../../../../migrations/055_codex_drain_order.sql"),
        "DELETE FROM codex_drain_order WHERE vm_id='vm-test'",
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
        penalty_revisions: d.penalty_revisions,
        credential_health_revisions: d.credential_health_revisions,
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

const AT: &str = "2026-12-20T00:00:00Z";

#[tokio::test]
#[ignore = "isolated PG18"]
async fn legacy_seven_column_ban() {
    let _guard = PG_SLOT.lock().await;
    for vm in [versioned("fake-a", 1), codex_vm_with_account("fake-a")] {
        let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
        let store = persistence(&pg).await;
        pg.db().write().await.unwrap().execute(
            "INSERT INTO scheduler_node_penalties(node_type,node_id,model_scope,reason,cooldown_until_ms,ladder_step,updated_at)
             VALUES ('codex_vm','vm-test','*','permanent_ban',4611686018427387903,0,$1)",
            &[&AT],
        ).await.unwrap();
        let engine = boot_standby(&vm, None, CLOCK_T0 + 1).0;
        let rows = store
            .load_penalties_for_topology(CLOCK_T0 + 1, |key| {
                engine.config_snapshot().codex_grant(key)
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        engine.hydrate_persisted_state(&[], &rows, &[]);
        control_plane_tick(&engine, &vm, None);
        assert!(live_node(&engine).permanent_unschedulable);
        replace(&pg, &versioned("fake-b", 2)).await;
        let cold = boot_standby(&versioned("fake-b", 2), None, CLOCK_T0 + 2).0;
        let rows = store
            .load_penalties_for_topology(CLOCK_T0 + 2, |key| {
                cold.config_snapshot().codex_grant(key)
            })
            .await
            .unwrap();
        cold.hydrate_persisted_state(&[], &rows, &[]);
        reset_fixture(&pg).await;
        assert!(!live_node(&cold).permanent_unschedulable);
    }
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn old_update_cannot_inherit_grant() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    let store = persistence(&pg).await;
    let b = versioned("fake-b", 2);
    let engine = boot_standby(&b, None, CLOCK_T0).0;
    revoke(acquire(&engine).await, None);
    let batch = health_batch(&engine);
    store.persist_drain_batch(&batch).await.unwrap();
    let c = pg.db().write().await.unwrap();
    let updated=c.execute(
        "UPDATE scheduler_node_penalties SET reason='quota_exhausted', cooldown_until_ms=1800003600000
         WHERE node_type='codex_vm' AND node_id='vm-test'", &[],
    ).await.unwrap();
    assert_eq!(updated, 1);
    let rows = store
        .load_active_node_penalties(CLOCK_T0 + 1)
        .await
        .unwrap();
    let cold = boot_standby(&b, None, CLOCK_T0 + 1).0;
    cold.hydrate_persisted_state(&[], &rows, &[]);
    reset_fixture(&pg).await;
    assert_eq!(rows[0].reason, "permanent_ban");
    assert!(live_node(&cold).permanent_unschedulable);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn stale_health_delete_keeps_current_ban() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    let store = persistence(&pg).await;
    let mut deletes = Vec::new();
    for vm in [versioned("fake-a", 1), versioned("fake-b", 2)] {
        let engine = boot_standby(&vm, None, CLOCK_T0).0;
        revoke(acquire(&engine).await, Some("oauth_revoked"));
        store
            .persist_drain_batch(&health_batch(&engine))
            .await
            .unwrap();
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: NODE_KEY.into(),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: true,
        });
        let batch = health_batch(&engine);
        assert_eq!(batch.credential_health_deletes.len(), 1);
        deletes.push(batch);
    }
    store.persist_drain_batch(&deletes[0]).await.unwrap();
    let saved = store
        .load_credential_health_states(CLOCK_T0 + 1)
        .await
        .unwrap();
    assert_eq!(saved.len(), 1);
    let b = versioned("fake-b", 2);
    assert_eq!(saved[0].codex_grant, quota_grant(&b));
    let cold = boot_standby(&b, None, CLOCK_T0 + 1).0;
    cold.hydrate_credential_health_states(&saved);
    assert!(!live_node(&cold).schedulable);
    store.persist_drain_batch(&deletes[1]).await.unwrap();
    assert!(
        store
            .load_credential_health_states(CLOCK_T0 + 1)
            .await
            .unwrap()
            .is_empty()
    );
    reset_fixture(&pg).await;
}

pub(super) async fn package_write(
    pg: Option<&vm2_store::Store>,
    vm: &Value,
    account: &str,
) -> Value {
    use vm2_slot::json_bridge::{obj_from_serde, to_serde};
    let mut record = obj_from_serde(vm.as_object().unwrap());
    let first = obj_from_serde(
        json!({"chatgpt_account_id":account,"access_token":"fake-token"})
            .as_object()
            .unwrap(),
    );
    vm2_slot::package_import::replace_codex_account(&mut record, &first);
    let next = to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(record));
    if let Some(pg) = pg {
        let committed =
            crate::cp_wire::p6r::commit_package_grant(pg, vm["id"].as_str().unwrap(), &next)
                .await
                .unwrap();
        assert!(*committed.value());
    }
    next
}

async fn package_case(a: Value, version: u64) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    reset_fixture(&pg).await;
    let (root, _store) = temp_vm_store("fake-package");
    write_vm(&root, &a);
    replace(&pg, &a).await;
    let old = boot_standby(&a, None, CLOCK_T0).0;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(&old, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":30}}),
    );
    let b = package_write(Some(&pg), &a, "fake-b").await;
    write_vm(&root, &b);
    let engine = boot_standby(&b, None, CLOCK_T0 + 1).0;
    let (tx, mut new_rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    flush_test_frames(&engine, Some(&pg), &mut None, drain(&mut new_rx)).await;
    let repo = pg.codex_slot_runtime();
    let _ = repo
        .set_refresh_error("vm-test", "oauth_revoked", AT, &quota_grant(&b))
        .await
        .unwrap()
        .into_parts();
    let before = repo
        .get("vm-test")
        .await
        .unwrap()
        .and_then(|r| r.used_5h_pct);
    flush_test_frames(&old, Some(&pg), &mut None, drain(&mut rx)).await;
    let saved = committed(Some(&pg), &mut None).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    reset_fixture(&pg).await;
    assert_eq!(disk, b);
    let cold = boot_standby(&disk, Some(&saved), CLOCK_T0 + 2).0;
    assert_eq!(
        (
            gate_reached(&engine),
            before,
            saved["used_5h_pct"].as_f64(),
            gate_reached(&cold)
        ),
        (true, Some(100.0), Some(100.0), true)
    );
    assert_eq!(
        quota_grant(&disk),
        quota_grant(&versioned("fake-b", version))
    );
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn package_versioned() {
    package_case(versioned("fake-a", 1), 2).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn package_unversioned() {
    package_case(codex_vm_with_account("fake-a"), 1).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn wipe_then_reuse() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    reset_fixture(&pg).await;
    let a = versioned("fake-a", 1);
    replace(&pg, &a).await;
    let wiped = versioned("", 2);
    replace(&pg, &wiped).await;
    let b = package_write(Some(&pg), &wiped, "fake-b").await;
    assert_eq!(quota_grant(&b).version, Some(3));
    let engine = boot_standby(&b, None, CLOCK_T0).0;
    write_five(&engine, Some(&pg), &mut None, 100).await;
    replace(&pg, &a).await;
    let saved = committed(Some(&pg), &mut None).await;
    reset_fixture(&pg).await;
    assert!(gate_reached(
        &boot_standby(&b, Some(&saved), CLOCK_T0 + 1).0
    ));
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn bind_unknown_account_once() {
    use crate::cp_routes::codex_cred_runtime::tests::{late_grant_fixture, refresh_identity};
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 1).await.unwrap();
    reset_fixture(&pg).await;
    let (dir, rt) = late_grant_fixture().await;
    let vm = versioned("", 1);
    replace(&pg, &vm).await;
    let a = refresh_identity(&rt, "vm-test", &vm, "fake-a")
        .await
        .unwrap();
    assert_eq!(quota_grant(&a), quota_grant(&versioned("fake-a", 1)));
    let engine = boot_standby(&a, None, CLOCK_T0 + 1).0;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(&engine, &tx),
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    flush_test_frames(&engine, Some(&pg), &mut None, drain(&mut rx)).await;
    let repo = pg.codex_slot_runtime();
    let _ = repo
        .set_refresh_error(
            "vm-test",
            "oauth_revoked",
            "2027-01-15T08:00:01Z",
            &quota_grant(&a),
        )
        .await
        .unwrap()
        .into_parts();
    let saved = repo
        .get("vm-test")
        .await
        .unwrap()
        .map(|r| serde_json::to_value(r).unwrap());
    let cold = boot_standby(&a, saved.as_ref(), CLOCK_T0 + 2).0;
    assert_eq!(
        (gate_reached(&engine), saved.is_some(), gate_reached(&cold)),
        (true, true, true)
    );
    assert_eq!(saved.unwrap()["refresh_error"], "oauth_revoked");
    assert_eq!(
        refresh_identity(&rt, "vm-test", &a, "fake-b").await,
        Err(409)
    );
    assert_eq!(quota_grant(&read_vm(&dir, "vm-test")), quota_grant(&a));
    reset_fixture(&pg).await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn legacy_runtime_first_claim() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let vm = versioned("fake-a", 1);
    let (root, _store) = temp_vm_store("fake-upgrade");
    write_vm(&root, &vm);
    for first in ["clear", "drain", "reading"] {
        let pg = fresh_database(t + 1).await.unwrap();
        let store = persistence(&pg).await;
        let old = boot_standby(&codex_vm_with_account("fake-a"), None, t).0;
        let legacy = write_five(&old, Some(&pg), &mut None, 100).await;
        assert!(legacy["extra"].get("codex_grant_version").is_none());
        let engine = boot_standby(&vm, Some(&legacy), t + 1).0;
        control_plane_tick(&engine, &vm, Some(&legacy));
        let panel = round5::panel_windows(&engine, &vm, Some(&legacy), t + 1).0;
        let repo = pg.codex_slot_runtime();
        match first {
            "clear" => {
                let _ = repo
                    .clear_refresh_error("vm-test", AT, &quota_grant(&vm))
                    .await
                    .unwrap()
                    .into_parts();
            }
            "drain" => {
                let writer = boot_standby(&vm, None, t + 1).0;
                revoke(acquire(&writer).await, None);
                store
                    .persist_drain_batch(&health_batch(&writer))
                    .await
                    .unwrap();
            }
            _ => {
                let (tx, mut rx) = tokio::sync::mpsc::channel(1);
                stream_frame(
                    &mut stream_tap(&engine, &tx),
                    json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
                );
                flush_test_frames(&engine, Some(&pg), &mut None, drain(&mut rx)).await;
            }
        }
        let saved = repo
            .get("vm-test")
            .await
            .unwrap()
            .map(|r| serde_json::to_value(r).unwrap());
        let disk = read_vm(&root, "vm-test");
        assert_eq!(disk, vm);
        let cold = boot_standby(&disk, saved.as_ref(), t + 2).0;
        reset_fixture(&pg).await;
        assert_eq!(
            (
                gate_reached(&engine),
                panel,
                saved.is_some(),
                gate_reached(&cold)
            ),
            (true, Some(100.0), true, true),
            "{first}"
        );
        assert_eq!(saved.unwrap()["extra"]["codex_grant_version"], 1);
        assert_eq!(windows(&cold).0, 100.0);
    }
    std::fs::remove_dir_all(root).unwrap();
}
