use super::*;
use crate::cp_routes::codex_cred_runtime::{
    GatewaySlotCredRuntime,
    tests::{late_grant_fixture, replace_identity},
};
use crate::handover::hydrate_scheduler_state_from_store;
use round10::{acquire, reset_fixture, rotate, versioned};
use round13::{can_acquire, check_guard};
use vm2_schedcfg::codex::quota_grant;

async fn insert_013(pg: &vm2_store::Store) {
    pg.db().write().await.unwrap().execute(
        "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,usage_updated_at,updated_at)
         VALUES ('vm-test','fake-b',100,'2027-01-15T08:00:00Z','2027-01-15T08:00:00Z')", &[]
    ).await.unwrap();
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ColumnAt {
    BeforeTap,
    DuringLease,
    AfterClaim,
}

pub(super) async fn column_weekly(pg: &vm2_store::Store, at: ColumnAt, weekly: u64) {
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-column-weekly");
    let vm = versioned("fake-b", 2);
    write_vm(&root, &vm);
    let (engine, clock) = boot_standby(&vm, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (_lease, held) = if matches!(at, ColumnAt::DuringLease) {
        (Some(acquire(&engine).await), Some(stream_tap(&engine, &tx)))
    } else {
        (None, None)
    };
    if matches!(at, ColumnAt::AfterClaim) {
        round10::replace(pg, &vm).await;
    }
    insert_013(pg).await;
    let before = committed(Some(pg), &mut None).await;
    clock.set(t + 1);
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(before.clone()))],
        (t + 1) as i64,
    );
    control_plane_tick(&engine, &vm, Some(&before));
    assert_eq!(windows(&engine), (100.0, 0.0));
    assert!(!can_acquire(&engine).await);
    let mut tap = held.unwrap_or_else(|| stream_tap(&engine, &tx));
    clock.set(t + 2);
    stream_frame(
        &mut tap,
        json!({"secondary":{"window_minutes":10080,"used_percent":weekly}}),
    );
    flush_test_frames(&engine, Some(pg), &mut None, drain(&mut rx)).await;
    let row = committed(Some(pg), &mut None).await;
    control_plane_tick(&engine, &vm, Some(&row));
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, vm);
    let cold = boot_standby(&disk, Some(&row), t + 6).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-column")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, Some(&row));
    let allowed = can_acquire(&cold).await;
    eprintln!(
        "column={at:?} online={:?} PG={}/{} cold={:?} allowed={allowed}",
        windows(&engine),
        row["used_5h_pct"],
        row["used_7d_pct"],
        windows(&cold)
    );
    assert_eq!(windows(&engine), (100.0, weekly as f32));
    assert!(!can_acquire(&engine).await);
    assert_eq!(row["used_5h_pct"].as_f64(), Some(100.0));
    assert_eq!(row["used_7d_pct"].as_f64(), Some(weekly as f64));
    assert_eq!(row["extra"]["codex_5h_sampled_at"], t);
    assert_eq!(row["extra"]["codex_7d_sampled_at"], t + 2);
    assert_eq!(row["extra"]["codex_grant_version"], 2);
    assert_eq!(
        row["extra"]["codex_quota_account"],
        quota_grant(&disk).account_key.as_str()
    );
    assert_eq!(windows(&cold), (100.0, weekly as f32));
    assert!(!allowed);
    assert!(
        store
            .load_active_node_penalties(t + 6)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .load_credential_health_states(t + 6)
            .await
            .unwrap()
            .is_empty()
    );
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_column_weekly() {
    let _guard = PG_SLOT.lock().await;
    column_weekly(
        &fresh_database(CLOCK_T0 + 6).await.unwrap(),
        ColumnAt::BeforeTap,
        40,
    )
    .await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_rolling() {
    let _guard = PG_SLOT.lock().await;
    column_weekly(
        &fresh_database(CLOCK_T0 + 6).await.unwrap(),
        ColumnAt::DuringLease,
        40,
    )
    .await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_old_writer_after_claim() {
    let _guard = PG_SLOT.lock().await;
    column_weekly(
        &fresh_database(CLOCK_T0 + 6).await.unwrap(),
        ColumnAt::AfterClaim,
        40,
    )
    .await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_first_claim_migrates_columns() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 6).await.unwrap();
    let _ = round14::persistence(&pg).await;
    insert_013(&pg).await;
    let vm = versioned("fake-b", 2);
    let _ = pg
        .codex_slot_runtime()
        .clear_refresh_error("vm-test", "2027-01-15T08:00:00Z", &quota_grant(&vm))
        .await
        .unwrap()
        .into_parts();
    let row = committed(Some(&pg), &mut None).await;
    assert_eq!(row["extra"]["codex_5h_used_percent"].as_f64(), Some(100.0));
    assert_eq!(row["extra"]["codex_5h_sampled_at"], CLOCK_T0);
    reset_fixture(&pg).await;
}

#[test]
fn review4729_column_field_clocks() {
    use gateway_upstream::CodexRuntimePersistEvent;
    use vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord;
    let t = CLOCK_T0;
    let row = CodexSlotRuntimeRecord {
        vm_id: "vm-test".into(),
        used_5h_pct: Some(100.0),
        reset_7d_at: Some("2027-01-20T08:00:00Z".into()),
        usage_updated_at: Some("2027-01-15T08:00:00Z".into()),
        updated_at: "2027-01-15T08:00:10Z".into(),
        extra: json!({
            "codex_usage_updated_at": t - 5000,
            "codex_primary_window_minutes": 300,
            "codex_primary_reset_at": "2027-01-15T09:00:00Z",
            "codex_secondary_window_minutes": 10080,
            "codex_secondary_used_percent": 35
        }),
        ..Default::default()
    };
    for (at, expected) in [(t - 1, 100.0), (t + 1, 20.0)] {
        let event = CodexRuntimePersistEvent {
            vm_id: "vm-test".into(),
            observed_at_ms: at,
            used_5h_pct: Some(20.0),
            ..Default::default()
        };
        let (saved, _) = crate::wiring::apply_codex_runtime_event_to_record(
            Some(row.clone()),
            &event,
            t + 11000,
        );
        assert_eq!(saved.used_5h_pct, Some(expected));
        assert_eq!(saved.used_7d_pct, Some(35.0));
        assert_eq!(saved.extra["codex_5h_sampled_at"], t.max(at));
        assert_eq!(saved.extra["codex_5h_reset_sampled_at"], t - 5000);
        assert_eq!(saved.extra["codex_7d_sampled_at"], t - 5000);
        assert_eq!(saved.extra["codex_7d_reset_sampled_at"], t);
    }
}

pub(super) async fn recreate(
    pg: &vm2_store::Store,
    rt: &mut GatewaySlotCredRuntime,
    version: u64,
    known: bool,
) {
    let t = CLOCK_T0;
    let old = versioned("fake-a", version);
    let (store, _) = round14::restricted(pg, &old, false).await;
    let root = &rt.project_root;
    write_vm(root, &old);
    // Completed deletion removes the VM and runtime but retains the revision and P/H.
    std::fs::remove_file(root.join("vms/vm-test.json")).unwrap();
    let _ = pg
        .codex_slot_runtime()
        .delete("vm-test")
        .await
        .unwrap()
        .into_parts();
    let fresh = codex_vm_with_account("");
    write_vm(root, &fresh);
    let (engine, clock) = boot_standby(&fresh, None, t + 1);
    rt.engine = engine.clone();
    replace_identity(rt, "vm-test", known.then_some("fake-b"))
        .await
        .unwrap();
    let disk = read_vm(root, "vm-test");
    let owner = quota_grant(&disk);
    clock.set(t + 2);
    rotate(&engine, &disk, None, t + 2);
    control_plane_tick(&engine, &disk, None);
    let mut counts = None;
    if known {
        round11::revoke(acquire(&engine).await, Some("oauth_revoked"));
        let outcome = store
            .persist_drain_outcome(&round11::health_batch(&engine))
            .await
            .unwrap();
        counts = Some((outcome.written, outcome.rejected, outcome.no_op));
    }
    round14::settle(&engine, &store).await;
    let cold = boot_standby(&disk, None, t + 6).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-recreate")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, None);
    let p = store.load_active_node_penalties(t + 6).await.unwrap();
    let h = store.load_credential_health_states(t + 6).await.unwrap();
    let revision = pg.db().write().await.unwrap().query_one(
        "SELECT grant_version::bigint,grant_account FROM codex_slot_revision WHERE vm_id='vm-test'", &[]
    ).await.unwrap();
    let state = |e: &SchedulerEngine| {
        let n = live_node(e);
        (n.permanent_unschedulable, n.schedulable)
    };
    eprintln!(
        "old={version} known={known} online={:?} disk={:?} revision={} P/H={}/{} writes={counts:?} cold={:?}",
        state(&engine),
        owner.version,
        revision.get::<_, i64>(0),
        p.len(),
        h.len(),
        state(&cold)
    );
    assert_eq!(state(&engine), (known, true));
    assert_eq!(can_acquire(&engine).await, !known);
    check_guard(&cold, known, known).await;
    assert_eq!(
        owner,
        quota_grant(&versioned(if known { "fake-b" } else { "" }, version + 1))
    );
    assert_eq!(revision.get::<_, i64>(0), (version + 1) as i64);
    assert_eq!(
        revision.get::<_, Option<&str>>(1),
        known.then_some(owner.account_key.as_str())
    );
    assert_eq!(counts, known.then_some((2, 0, 0)));
    if known {
        assert!(
            pg.codex_slot_runtime()
                .bind_refresh_account("vm-test", &owner)
                .await
                .unwrap()
        );
    }
    assert_eq!((p.len(), h.len()), (1, 1));
    let expected = if known { owner } else { quota_grant(&old) };
    assert_eq!(p[0].codex_grant, expected);
    assert_eq!(h[0].codex_grant, expected);
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(read_vm(root, "vm-test"), disk);
    std::fs::remove_dir_all(root.join("vms/vm-test")).unwrap();
    reset_fixture(pg).await;
}

async fn recreate_case(version: u64, known: bool) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 6).await.unwrap();
    let (root, mut rt) = late_grant_fixture().await;
    recreate(&pg, Arc::get_mut(&mut rt).unwrap(), version, known).await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_recreate_a1_b1() {
    recreate_case(1, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_recreate_a2_b1() {
    recreate_case(2, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_recreate_a1_x1() {
    recreate_case(1, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_package_and_requested_id() {
    use vm2_slot::json_bridge::{obj_from_serde, to_serde};
    use vm2_slot::package_import::{next_codex_version, replace_codex_account_at};
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 6).await.unwrap();
    let _ = round14::persistence(&pg).await;
    let repo = pg.codex_slot_runtime();
    let id = vm2_slot::lifecycle::create::sanitize_requested_id("vm-test!");
    assert!(!repo.has_slot_history(&id).await.unwrap());
    round10::replace(&pg, &versioned("fake-a", 2)).await;
    assert!(repo.has_slot_history(&id).await.unwrap());
    let mut record = obj_from_serde(codex_vm_with_account("").as_object().unwrap());
    let first = obj_from_serde(
        json!({"chatgpt_account_id":"fake-b","access_token":"fake-token"})
            .as_object()
            .unwrap(),
    );
    let version = repo
        .replacement_version(&id, next_codex_version(&record))
        .await
        .unwrap();
    replace_codex_account_at(&mut record, &first, version);
    let disk = to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(record));
    assert_eq!(quota_grant(&disk), quota_grant(&versioned("fake-b", 3)));
    let result = crate::cp_wire::p6r::commit_package_grant(&pg, &id, &disk)
        .await
        .unwrap();
    assert!(*result.value());
    assert!(
        !*repo
            .replace_grant(&id, &quota_grant(&versioned("fake-a", 2)))
            .await
            .unwrap()
            .value()
    );
    reset_fixture(&pg).await;
}
