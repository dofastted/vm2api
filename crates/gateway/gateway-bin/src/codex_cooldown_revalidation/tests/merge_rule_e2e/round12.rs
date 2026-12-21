use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
use round11::{health_batch, persistence, revoke};
use scheduler_proto::{ErrorClass, FailureReport, ReleaseOutcome};
use vm2_schedcfg::codex::quota_grant;

// Reuse the model's pool. Opening another gateway per operation leaves its
// background services holding connections through the entire seed run.
async fn fixture(db: Option<&vm2_store::Store>, now: u64) -> Option<vm2_store::Store> {
    let Some(db) = db else {
        return fresh_database(now).await;
    };
    let _ = db
        .codex_slot_runtime()
        .delete("vm-test")
        .await
        .unwrap()
        .into_parts();
    Some(vm2_store::Store::new(
        db.db().clone(),
        vm2_store::time::ManualClock::new(now as i64),
        vm2_store::config::CacheConfig::from_env(),
        Default::default(),
    ))
}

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

pub(super) async fn disk_bind(db: Option<&vm2_store::Store>) {
    let t = CLOCK_T0;
    let pg = fixture(db, t + 2).await;
    let (root, store) = temp_vm_store("fake-disk-bind");
    let mut x = versioned("", 1);
    x["codex"]["usage"] = refreshed_usage(t, 100., 40.).0;
    write_vm(&root, &x);
    let engine = boot_standby(&x, None, t).0;
    let grant = quota_grant(&versioned("fake-a", 1));
    if let Some(pg) = &pg {
        reset_fixture(pg).await;
        replace(pg, &x).await;
        assert!(
            pg.codex_slot_runtime()
                .bind_refresh_account("vm-test", &grant)
                .await
                .unwrap()
        );
    }
    let a = crate::cp_routes::vm_codex::mirror_identity_for_test(&store, &x, "fake-a").await;
    assert_eq!(quota_grant(&a), grant);
    rotate(&engine, &a, None, t + 1);
    control_plane_tick(&engine, &a, None);
    if let Some(pg) = &pg {
        assert!(
            pg.codex_slot_runtime()
                .get("vm-test")
                .await
                .unwrap()
                .is_none()
        );
        reset_fixture(pg).await;
    }
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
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
    disk_bind(None).await;
}

pub(super) fn exhaust(
    guard: gateway_upstream::lease_guard::LeaseGuard,
    class: ErrorClass,
    scoped: bool,
) {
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

pub(super) fn observe_revocation(engine: &SchedulerEngine, vm: &Value) {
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

pub(super) async fn mixed_batch(
    db: Option<&vm2_store::Store>,
    first: Option<ErrorClass>,
    repeats: usize,
) {
    let t = CLOCK_T0;
    let pg = fixture(db, t + 3).await.unwrap();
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
    // Both revocations share the credential key. A model 429 has independent
    // penalty and capacity keys, even while a permanent ban masks them.
    let scopes = 1 + usize::from(first.is_some());
    for _ in 0..repeats {
        pg.db().write().await.unwrap().batch_execute("DELETE FROM scheduler_node_penalties WHERE node_id='vm-test'; DELETE FROM scheduler_credential_health_states WHERE node_id='vm-test'; DELETE FROM codex_drain_order WHERE vm_id='vm-test'").await.unwrap();
        let written = store.persist_drain_batch(&batch).await.unwrap();
        assert!(written > 0);
        let penalties = store.load_active_node_penalties(t + 3).await.unwrap();
        let health = store.load_credential_health_states(t + 3).await.unwrap();
        let cold = boot_standby(&disk, None, t + 3).0;
        cold.hydrate_persisted_state(&[], &penalties, &[]);
        cold.hydrate_credential_health_states(&health);
        control_plane_tick(&cold, &disk, None);
        assert!(penalties.iter().all(|p| p.codex_grant == quota_grant(&a)));
        assert!(health.iter().all(|h| h.codex_grant == quota_grant(&a)));
        assert_eq!(
            penalties
                .iter()
                .filter(|p| p.permanent && p.model_scope == "*")
                .count(),
            1
        );
        assert_eq!(
            health
                .iter()
                .filter(|h| h.code == "credential_revoked")
                .count(),
            1
        );
        if first.is_some() {
            assert!(penalties.iter().any(|p| p.model_scope == "gpt-5"));
            assert!(health.iter().any(|h| h.axis == "capacity"));
        }
        if health.len() != scopes
            || penalties.len() != scopes
            || live_node(&cold).schedulable
            || !live_node(&cold).permanent_unschedulable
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
    mixed_batch(None, None, 32).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_429_4720() {
    let _guard = PG_SLOT.lock().await;
    mixed_batch(None, Some(ErrorClass::RateLimit429), 32).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_exhausted_4720() {
    let _guard = PG_SLOT.lock().await;
    mixed_batch(None, Some(ErrorClass::QuotaExhausted), 32).await;
}

pub(super) struct ClearRuntime {
    pub(super) engine: Arc<SchedulerEngine>,
    pub(super) pg: vm2_store::Store,
    pub(super) entered: tokio::sync::Notify,
    pub(super) resume: tokio::sync::Notify,
    pub(super) pause_schedule: bool,
    pub(super) advance_after_check: bool,
}

fn unrest_request(clear_ban: bool) -> scheduler_proto::UnrestRequest {
    scheduler_proto::UnrestRequest {
        node_key: NODE_KEY.into(),
        model_scope: None,
        permanent_only: false,
        clear_ban,
        credential_replaced: false,
    }
}

#[async_trait::async_trait]
impl vm2_panel::handlers::slots::sched::SlotSchedRuntime for ClearRuntime {
    fn owns_codex(&self, vm: &Value) -> bool {
        let matches = self.engine.config_snapshot().codex_grant(NODE_KEY) == Some(quota_grant(vm));
        if self.advance_after_check {
            assert!(matches);
            rotate(&self.engine, &versioned("fake-c", 3), None, CLOCK_T0 + 2);
        }
        matches
    }
    async fn lock_codex_schedule(&self, _: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        if self.pause_schedule {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        None
    }
    fn unrest_codex(&self, vm: &Value, clear_ban: bool) -> bool {
        self.engine
            .unrest_for_grant(unrest_request(clear_ban), &quota_grant(vm))
            .ok
    }
    async fn clear_account_cooldowns(
        &self,
        vm: &Value,
        _: &[String],
    ) -> Result<(u32, u32, u32), http::StatusCode> {
        self.entered.notify_one();
        self.resume.notified().await;
        let grant = quota_grant(vm);
        assert!(
            !self
                .pg
                .codex_slot_runtime()
                .clear_cooldown("vm-test", &grant)
                .await
                .unwrap()
                .into_parts()
                .0
        );
        assert!(
            !self
                .engine
                .unrest_for_grant(unrest_request(false), &grant)
                .ok
        );
        Ok((0, 0, 0))
    }
    async fn unrest_node_with_options(&self, _: &str, clear_ban: bool) {
        self.engine.unrest(unrest_request(clear_ban));
    }
    async fn unrest_node(&self, _: &str) {
        unreachable!()
    }
    fn notify_capacity(&self, _: &str) {
        unreachable!()
    }
    async fn wait_drained(&self, _: &[String]) -> (bool, f64) {
        unreachable!()
    }
    fn user_exists(&self, _: &str) -> bool {
        unreachable!()
    }
    fn allow_external_owner_ids(&self) -> bool {
        unreachable!()
    }
    fn supplier_tag(&self, _: &str) -> Option<Value> {
        unreachable!()
    }
    fn active_changed(&self, _: Option<&str>) {
        unreachable!()
    }
    fn lifecycle_event(&self, _: &str, _: Value) {
        unreachable!()
    }
}

pub(super) async fn stale_clear(db: Option<&vm2_store::Store>, clear_ban: bool, parked: bool) {
    let t = CLOCK_T0;
    let pg = fixture(db, t + 4).await.unwrap();
    let store = persistence(&pg).await;
    let (root, files) = temp_vm_store("fake-clear");
    let a = versioned("fake-a", 1);
    let mut b = versioned("fake-b", 2);
    if parked {
        b["codex"]["limited_until"] = json!("2027-01-15T09:00:00Z");
    }
    write_vm(&root, &a);
    replace(&pg, &a).await;
    let (engine, clock) = boot_standby(&a, None, t);
    let rt = ClearRuntime {
        pause_schedule: false,
        advance_after_check: false,
        engine: engine.clone(),
        pg: pg.clone(),
        entered: Default::default(),
        resume: Default::default(),
    };
    let pending = vm2_panel::handlers::slots::sched::clear_cooldown_for_vm(
        &files,
        "vm-test",
        files.read("vm-test").unwrap().unwrap(),
        Some(&rt),
        &[],
        clear_ban,
    );
    tokio::pin!(pending);
    tokio::select! {
        _ = rt.entered.notified() => (),
        _ = &mut pending => panic!("clear finished before its await"),
    }
    clock.set(t + 1);
    write_vm(&root, &b);
    replace(&pg, &b).await;
    rotate(&engine, &b, None, t + 1);
    control_plane_tick(&engine, &b, None);
    clock.set(t + 2);
    let lease = round10::acquire(&engine).await;
    if clear_ban {
        revoke(lease, Some("refresh_token_reused"));
    } else {
        exhaust(lease, ErrorClass::QuotaExhausted, false);
    }
    store
        .persist_drain_batch(&health_batch(&engine))
        .await
        .unwrap();
    control_plane_tick(&engine, &b, None);
    clock.set(t + 3);
    rt.resume.notify_one();
    let result = pending.await;
    let deletes = health_batch(&engine);
    store.persist_drain_batch(&deletes).await.unwrap();
    let penalties = store.load_active_node_penalties(t + 4).await.unwrap();
    let health = store.load_credential_health_states(t + 4).await.unwrap();
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let cold = boot_standby(&disk, None, t + 4).0;
    cold.hydrate_persisted_state(&[], &penalties, &[]);
    cold.hydrate_credential_health_states(&health);
    control_plane_tick(&cold, &disk, None);
    reset_fixture(&pg).await;
    assert_eq!((penalties.len(), health.len()), (1, 1));
    assert!(deletes.penalty_deletes.is_empty() && deletes.credential_health_deletes.is_empty());
    assert_eq!(disk, b);
    for instance in [engine, cold] {
        let node = live_node(&instance);
        if clear_ban {
            assert!(node.permanent_unschedulable && !node.schedulable);
        } else {
            assert_eq!(node.node_cooldown_until_ms, t + 3_600_002);
        }
    }
    assert_eq!(result.err().unwrap().status(), http::StatusCode::CONFLICT);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_clear4720_ban() {
    let _guard = PG_SLOT.lock().await;
    stale_clear(None, true, false).await;
    stale_clear(None, true, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_clear4720_default() {
    let _guard = PG_SLOT.lock().await;
    stale_clear(None, false, false).await;
}

pub(super) const OLD_BAN: &str = "INSERT INTO scheduler_node_penalties(node_type,node_id,model_scope,reason,cooldown_until_ms,ladder_step,updated_at)
    VALUES ('codex_vm','vm-test','*','permanent_ban',4611686018427387903,0,'2026-12-20T00:00:00Z')";

pub(super) async fn upgrade_health(db: Option<&vm2_store::Store>) {
    let t = CLOCK_T0;
    let pg = fixture(db, t + 3).await.unwrap();
    let _ = persistence(&pg).await;
    let a = versioned("fake-a", 1);
    replace(&pg, &a).await;
    let schema = format!("fake_upgrade_{}", uuid::Uuid::new_v4().simple());
    let url = std::env::var("QUOTA_TEST_DATABASE_URL").unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}options=-csearch_path%3D{schema}%2Cpublic");
    let pool = gateway_store::build_pg_pool(&url, 2).unwrap();
    let c = pool.get().await.unwrap();
    c.batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    c.batch_execute(include_str!(
        "../../../../../../../migrations/034_credential_health_states.sql"
    ))
    .await
    .unwrap();
    let parent = boot_standby(&a, None, t).0;
    revoke(round10::acquire(&parent).await, Some("oauth_revoked"));
    let health = health_batch(&parent).credential_health_upserts.remove(0);
    assert_eq!(health.code, "credential_revoked");
    let legacy = "INSERT INTO scheduler_credential_health_states(node_type,node_id,axis,scope_kind,scope_id,channel,code,source,observed_at_ms,updated_at)
        VALUES ('codex_vm','vm-test','credential','account','','codex_kernel','credential_revoked','inference',1800000000000,'2026-12-20T00:00:00Z')
        ON CONFLICT(node_type,node_id,axis,scope_kind,scope_id) DO UPDATE SET code=EXCLUDED.code";
    c.batch_execute(legacy).await.unwrap();
    assert_eq!(c.query_one("SELECT count(*) FROM pg_attribute WHERE attrelid='scheduler_credential_health_states'::regclass AND attname='codex_grant'",&[]).await.unwrap().get::<_,i64>(0),0);
    c.batch_execute(include_str!(
        "../../../../../../../migrations/048_codex_health_grant.sql"
    ))
    .await
    .unwrap();
    let store =
        gateway_store::SchedulerPersistenceStore::new(gateway_store::StoreDatabase::Postgres(pool));
    let mut results = Vec::new();
    for offset in [1, 2] {
        let cold = boot_standby(&a, None, t + offset).0;
        let penalties = store
            .load_penalties_for_topology(t + offset, |key| cold.config_snapshot().codex_grant(key))
            .await
            .unwrap();
        assert!(penalties.is_empty());
        let rows = store
            .load_credential_health_states(t + offset)
            .await
            .unwrap();
        let n = cold.hydrate_credential_health_states(&rows);
        control_plane_tick(&cold, &a, None);
        results.push((rows.len(), n, live_node(&cold).schedulable));
        c.batch_execute(legacy).await.unwrap();
    }
    c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    reset_fixture(&pg).await;
    assert_eq!(results, vec![(1, 1, false); 2]);
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_upgrade_4720() {
    let _guard = PG_SLOT.lock().await;
    upgrade_health(None).await;
}

pub(super) async fn first_operation(db: Option<&vm2_store::Store>, first: &str) {
    let t = CLOCK_T0;
    let pg = fixture(db, t + 3).await.unwrap();
    let store = persistence(&pg).await;
    let a = versioned("fake-a", 1);
    let vm = if first == "foreign" {
        let old = boot_standby(&codex_vm_with_account("fake-a"), None, t).0;
        write_five(&old, Some(&pg), &mut None, 100).await;
        versioned("fake-b", 2)
    } else {
        a
    };
    if first == "claimed" {
        replace(&pg, &vm).await;
    }
    pg.db()
        .write()
        .await
        .unwrap()
        .batch_execute(OLD_BAN)
        .await
        .unwrap();
    let engine = boot_standby(&vm, None, t).0;
    match first {
        "clear" => {
            let _ = pg
                .codex_slot_runtime()
                .clear_refresh_error("vm-test", "2026-12-20T00:00:00Z", &quota_grant(&vm))
                .await
                .unwrap()
                .into_parts();
        }
        "frame" => {
            write_five(&engine, Some(&pg), &mut None, 30).await;
        }
        "health" => {
            observe_revocation(&engine, &vm);
            store
                .persist_drain_batch(&health_batch(&engine))
                .await
                .unwrap();
        }
        "other" => {
            revoke(round10::acquire(&engine).await, None);
            let mut batch = health_batch(&engine);
            batch.credential_health_upserts.clear();
            batch.credential_health_revisions.clear();
            batch.penalty_upserts[0].model_scope = "other".into();
            store.persist_drain_batch(&batch).await.unwrap();
        }
        "restore" | "claimed" | "foreign" => (),
        _ => unreachable!(),
    }
    for offset in [3, 4] {
        let cold = boot_standby(&vm, None, t + offset).0;
        let rows = store
            .load_penalties_for_topology(t + offset, |k| cold.config_snapshot().codex_grant(k))
            .await
            .unwrap();
        let saved = pg
            .codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .map(|r| serde_json::to_value(r).unwrap());
        cold.hydrate_persisted_state(&[], &rows, &[]);
        cold.hydrate_credential_health_states(
            &store
                .load_credential_health_states(t + offset)
                .await
                .unwrap(),
        );
        control_plane_tick(&cold, &vm, saved.as_ref());
        assert_eq!(
            rows.iter()
                .any(|p| p.model_scope == "*" && p.codex_grant == quota_grant(&vm)),
            first != "foreign",
            "{first}"
        );
        assert_eq!(
            live_node(&cold).permanent_unschedulable,
            first != "foreign",
            "{first}"
        );
        if first == "foreign" {
            assert!(saved.is_none());
        }
        if first == "frame" {
            assert_eq!(saved.unwrap()["used_5h_pct"], 30.);
        }
    }
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_mix_4720() {
    let _guard = PG_SLOT.lock().await;
    for first in ["restore", "clear", "frame", "health", "other", "claimed"] {
        first_operation(None, first).await;
    }
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn audit_mix_foreign_4720() {
    let _guard = PG_SLOT.lock().await;
    first_operation(None, "foreign").await;
}
