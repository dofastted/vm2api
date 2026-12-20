use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
use round11::{health_batch, persistence, revoke};
use scheduler_proto::{ErrorClass, FailureReport, ReleaseOutcome};
use vm2_schedcfg::codex::quota_grant;

pub(super) async fn pending_bind(sync_first: bool, mixed: bool) {
    use crate::cp_routes::codex_cred_runtime::tests::{late_grant_fixture, refresh_identity};
    let t = CLOCK_T0;
    let pg = fresh_database(t + 3).await.unwrap();
    reset_fixture(&pg).await;
    let (dir, rt) = late_grant_fixture().await;
    let x = versioned("", 1);
    replace(&pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tap = stream_tap(&engine, &tx);
    stream_frame(
        &mut tap,
        json!({"primary":{"window_minutes":300,"used_percent":100}}),
    );
    assert_eq!(rx.len(), 1);
    assert!(gate_reached(&engine));
    let a = refresh_identity(&rt, "vm-test", &x, "fake-a")
        .await
        .unwrap();
    clock.set(t + 1);
    if sync_first {
        rotate(&engine, &a, None, t + 1);
    }
    if mixed {
        stream_frame(
            &mut stream_tap(&engine, &tx),
            json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
        );
    }
    flush_test_frames(&engine, Some(&pg), &mut None, drain(&mut rx)).await;
    if !sync_first {
        rotate(&engine, &a, None, t + 2);
    }
    let row = pg
        .codex_slot_runtime()
        .get("vm-test")
        .await
        .unwrap()
        .map(|r| serde_json::to_value(r).unwrap());
    control_plane_tick(&engine, &a, row.as_ref());
    let disk = read_vm(&dir, "vm-test");
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(disk, a);
    let cold = boot_standby(&disk, row.as_ref(), t + 3).0;
    reset_fixture(&pg).await;
    assert_eq!(
        (windows(&engine), windows(&cold)),
        (
            (100., if mixed { 40. } else { 0. }),
            (100., if mixed { 40. } else { 0. })
        )
    );
    assert!(gate_reached(&cold));
    assert_eq!(
        row.unwrap()["extra"]["codex_quota_account"],
        quota_grant(&a).account_key.as_str()
    );
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit4720_sync_then_flush() {
    let _guard = PG_SLOT.lock().await;
    pending_bind(true, false).await;
    pending_bind(true, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit4720_flush_then_sync() {
    let _guard = PG_SLOT.lock().await;
    pending_bind(false, false).await;
}

pub(super) async fn disk_bind() {
    let t = CLOCK_T0;
    let pg = fresh_database(t + 2).await.unwrap();
    reset_fixture(&pg).await;
    let (root, store) = temp_vm_store("fake-disk-bind");
    let mut x = versioned("", 1);
    x["codex"]["usage"] = refreshed_usage(t, 100., 40.).0;
    write_vm(&root, &x);
    replace(&pg, &x).await;
    let engine = boot_standby(&x, None, t).0;
    let grant = quota_grant(&versioned("fake-a", 1));
    assert!(
        pg.codex_slot_runtime()
            .bind_refresh_account("vm-test", &grant)
            .await
            .unwrap()
    );
    let a = crate::cp_routes::vm_codex::mirror_identity_for_test(&store, &x, "fake-a").await;
    assert_eq!(quota_grant(&a), grant);
    rotate(&engine, &a, None, t + 1);
    control_plane_tick(&engine, &a, None);
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    reset_fixture(&pg).await;
    let cold = boot_standby(&disk, None, t + 2).0;
    assert_eq!(
        (windows(&engine), windows(&cold)),
        ((100., 40.), (100., 40.))
    );
    assert_eq!(disk["codex"]["usage"], x["codex"]["usage"]);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_disk_4720() {
    let _guard = PG_SLOT.lock().await;
    disk_bind().await;
}

fn exhaust(guard: gateway_upstream::lease_guard::LeaseGuard, class: ErrorClass, scoped: bool) {
    guard.release_failure(
        ReleaseOutcome::Error,
        FailureReport {
            http_status: 429,
            error_class: class,
            retry_after_sec: Some(3600),
            cooldown_scope: scoped.then(|| "gpt-5".into()),
            quota_exhausted_confirmed: scoped.then_some(true),
            ..Default::default()
        },
        None,
    );
}

fn observe_revocation(engine: &SchedulerEngine, vm: &Value) {
    assert_eq!(
        engine
            .observe_health(scheduler_proto::HealthObserveRequest {
                node_key: NODE_KEY.into(),
                source: "refresh".into(),
                http_status: Some(401),
                error_code: Some("oauth_revoked".into()),
                grant_dead: true,
                codex_grant: quota_grant(vm),
                ..Default::default()
            })
            .accepted,
        1
    );
}

pub(super) async fn mixed_batch(first: Option<ErrorClass>, repeats: usize) {
    let t = CLOCK_T0;
    let pg = fresh_database(t + 3).await.unwrap();
    let store = persistence(&pg).await;
    let x = versioned("", 1);
    let a = versioned("fake-a", 1);
    let (root, _files) = temp_vm_store("fake-mixed");
    write_vm(&root, &x);
    replace(&pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, t);
    let guard = round10::acquire(&engine).await;
    if let Some(class) = first {
        exhaust(guard, class, class == ErrorClass::QuotaExhausted);
    } else {
        revoke(guard, Some("oauth_revoked"));
    }
    clock.set(t + 1);
    assert!(
        pg.codex_slot_runtime()
            .bind_refresh_account("vm-test", &quota_grant(&a))
            .await
            .unwrap()
    );
    write_vm(&root, &a);
    rotate(&engine, &a, None, t + 1);
    control_plane_tick(&engine, &a, None);
    clock.set(t + 2);
    if first.is_some() {
        let req = serde_json::from_value(json!({
            "request_id":"fake-second", "origin_pool_id":"__virtual_codex__",
            "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
            "model":"gpt-4o", "session_id":"fake-second", "skip_session_gate":true
        }))
        .unwrap();
        let lease = engine.acquire(req).await.unwrap();
        revoke(
            gateway_upstream::lease_guard::LeaseGuard::with_node(
                engine.clone(),
                lease.lease_id,
                lease.selected_node.node_key,
            ),
            Some("oauth_revoked"),
        );
    } else {
        observe_revocation(&engine, &a);
    }
    let batch = health_batch(&engine);
    assert_eq!(batch.credential_health_upserts.len(), 2);
    assert_eq!(
        batch.penalty_upserts.len(),
        1 + usize::from(first.is_some())
    );
    let disk = read_vm(&root, "vm-test");
    assert_eq!(disk, a);
    std::fs::remove_dir_all(root).unwrap();
    let mut lost = 0;
    for _ in 0..repeats {
        pg.db().write().await.unwrap().batch_execute("DELETE FROM scheduler_node_penalties WHERE node_id='vm-test'; DELETE FROM scheduler_credential_health_states WHERE node_id='vm-test'").await.unwrap();
        store.persist_drain_batch(&batch).await.unwrap();
        let penalties = store.load_active_node_penalties(t + 3).await.unwrap();
        let health = store.load_credential_health_states(t + 3).await.unwrap();
        let cold = boot_standby(&disk, None, t + 3).0;
        cold.hydrate_persisted_state(&[], &penalties, &[]);
        cold.hydrate_credential_health_states(&health);
        control_plane_tick(&cold, &disk, None);
        assert!(penalties.iter().all(|p| p.codex_grant == quota_grant(&a)));
        assert!(health.iter().all(|h| h.codex_grant == quota_grant(&a)));
        if health.len() != 1
            || penalties.len() != usize::from(first.is_some())
            || live_node(&cold).schedulable
            || live_node(&cold).permanent_unschedulable != first.is_some()
        {
            lost += 1;
        }
    }
    reset_fixture(&pg).await;
    assert_eq!(lost, 0, "{first:?} lost out of {repeats}");
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_real_batch4720() {
    let _guard = PG_SLOT.lock().await;
    mixed_batch(None, 32).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_429_4720() {
    let _guard = PG_SLOT.lock().await;
    mixed_batch(Some(ErrorClass::RateLimit429), 32).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_exhausted_4720() {
    let _guard = PG_SLOT.lock().await;
    mixed_batch(Some(ErrorClass::QuotaExhausted), 32).await;
}
