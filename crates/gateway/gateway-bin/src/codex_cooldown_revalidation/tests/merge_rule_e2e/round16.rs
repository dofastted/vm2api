use super::*;
use crate::cp_routes::codex_cred_runtime::{
    GatewaySlotCredRuntime,
    tests::{late_grant_fixture, refresh_identity, replace_identity},
};
use crate::handover::hydrate_scheduler_state_from_store;
use round10::{reset_fixture, rotate, versioned};
use round13::check_guard;
use vm2_schedcfg::codex::quota_grant;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Replacement {
    Anonymous,
    Package,
    Known,
}

async fn check_replacement(
    pg: &vm2_store::Store,
    store: &gateway_store::SchedulerPersistenceStore,
    disk: &Value,
    account: Option<&str>,
    now: u64,
) -> Arc<SchedulerEngine> {
    let owner = quota_grant(disk);
    assert_eq!(owner, quota_grant(&versioned(account.unwrap_or(""), 1)));
    let revision = pg.db().write().await.unwrap().query_one(
        "SELECT grant_version::bigint,grant_account FROM codex_slot_revision WHERE vm_id='vm-test'", &[]
    ).await.unwrap();
    assert_eq!(revision.get::<_, i64>(0), 1);
    assert_eq!(
        revision.get::<_, Option<&str>>(1),
        account.map(|_| owner.account_key.as_str())
    );
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    let p = store.load_active_node_penalties(now).await.unwrap();
    let h = store.load_credential_health_states(now).await.unwrap();
    assert_eq!((p.len(), h.len()), (1, 1));
    let cold = boot_standby(disk, None, now).0;
    hydrate_scheduler_state_from_store(&cold, store, "fake-reuse")
        .await
        .unwrap();
    control_plane_tick(&cold, disk, None);
    eprintln!(
        "at={now} account={account:?} P/H versions={:?}/{:?}",
        p[0].codex_grant.version, h[0].codex_grant.version
    );
    check_guard(&cold, false, false).await;
    let legacy = quota_grant(&codex_vm_with_account(""));
    assert_eq!(p[0].codex_grant, legacy);
    assert_eq!(h[0].codex_grant, legacy);
    cold
}

pub(super) async fn legacy_replacement(
    pg: &vm2_store::Store,
    rt: &mut GatewaySlotCredRuntime,
    path: Replacement,
) {
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    round13::legacy(pg, true, true).await;
    let root = &rt.project_root;
    let fresh = codex_vm_with_account("");
    write_vm(root, &fresh);
    let (engine, clock) = boot_standby(&fresh, None, t + 1);
    rt.engine = engine.clone();
    let account = (path == Replacement::Known).then_some("fake-b");
    if path == Replacement::Package {
        let version = pg
            .codex_slot_runtime()
            .replacement_version("vm-test", 1.0)
            .await
            .unwrap();
        assert_eq!(version, 1.0);
        let package = versioned("", 1);
        write_vm(root, &package);
        let result = crate::cp_wire::p6r::commit_package_grant(pg, "vm-test", &package)
            .await
            .unwrap();
        assert!(*result.value());
    } else {
        replace_identity(rt, "vm-test", account).await.unwrap();
    }
    let disk = read_vm(root, "vm-test");
    clock.set(t + 2);
    rotate(&engine, &disk, None, t + 2);
    control_plane_tick(&engine, &disk, None);
    round14::settle(&engine, &store).await;
    check_guard(&engine, false, false).await;
    let cold = check_replacement(pg, &store, &disk, account, t + 6).await;
    if path == Replacement::Anonymous {
        rt.engine = cold.clone();
        let bound = refresh_identity(rt, "vm-test", &disk, "fake-b")
            .await
            .unwrap();
        assert_eq!(read_vm(root, "vm-test"), bound);
        rotate(&cold, &bound, None, t + 7);
        control_plane_tick(&cold, &bound, None);
        round14::settle(&cold, &store).await;
        check_guard(&cold, false, false).await;
        check_replacement(pg, &store, &bound, Some("fake-b"), t + 8).await;
    }
    if path != Replacement::Package {
        std::fs::remove_dir_all(root.join("vms/vm-test")).unwrap();
    }
    reset_fixture(pg).await;
}

async fn replacement_case(path: Replacement) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 8).await.unwrap();
    let (root, mut rt) = late_grant_fixture().await;
    legacy_replacement(&pg, Arc::get_mut(&mut rt).unwrap(), path).await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_anonymous_then_refresh() {
    replacement_case(Replacement::Anonymous).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_package() {
    replacement_case(Replacement::Package).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_known() {
    replacement_case(Replacement::Known).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_first_read_then_bind() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 4).await.unwrap();
    round13::only_guard(&pg, round13::GuardAt::Restored, true, true).await;
}

pub(super) async fn relative(pg: &vm2_store::Store, seconds: u64, sampled: Option<u64>) {
    use round13::can_acquire;
    let t = CLOCK_T0;
    let store = round14::persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-relative");
    let vm = versioned("fake-b", 2);
    write_vm(&root, &vm);
    let (engine, clock) = boot_standby(&vm, None, t);
    let lease = round10::acquire(&engine).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut tap = stream_tap(&engine, &tx);
    let mut extra = json!({
        "codex_primary_window_minutes":300,
        "codex_primary_used_percent":100,
        "codex_primary_reset_after_seconds":seconds
    });
    if let Some(at) = sampled {
        extra["codex_usage_updated_at"] = json!(at);
    }
    pg.db().write().await.unwrap().execute(
        "INSERT INTO codex_slot_runtime(vm_id,chatgpt_account_id,used_5h_pct,reset_5h_at,usage_updated_at,updated_at,extra_json)
         VALUES ('vm-test','fake-b',100,'2027-01-15T08:01:00Z','2027-01-15T08:00:00Z','2027-01-15T08:00:00Z',$1)",
        &[&extra.to_string()]
    ).await.unwrap();
    let before = committed(Some(pg), &mut None).await;
    clock.set(t + 1);
    seed_scheduler_from_codex_slots(
        &engine,
        [(vm.clone(), Some(before.clone()))],
        (t + 1) as i64,
    );
    control_plane_tick(&engine, &vm, Some(&before));
    let initial = (windows(&engine), can_acquire(&engine).await);
    clock.set(t + 2);
    stream_frame(
        &mut tap,
        json!({"secondary":{"window_minutes":10080,"used_percent":40}}),
    );
    flush_test_frames(&engine, Some(pg), &mut None, drain(&mut rx)).await;
    lease.commit();
    assert!(lease.release_ok(None, None, None).released);
    let row = committed(Some(pg), &mut None).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, vm);
    clock.set(t + 3);
    control_plane_tick(&engine, &disk, Some(&row));
    let after = windows(&engine);
    clock.set(t + 61000);
    let cold = boot_standby(&disk, Some(&row), t + 61000).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-relative")
        .await
        .unwrap();
    control_plane_tick(&engine, &disk, Some(&row));
    control_plane_tick(&cold, &disk, Some(&row));
    let online = (windows(&engine), can_acquire(&engine).await);
    let restored = (windows(&cold), can_acquire(&cold).await);
    eprintln!(
        "seconds={seconds} initial={initial:?} after={after:?} PG={} online={online:?} cold={restored:?}",
        row["reset_5h_at"]
    );
    assert_eq!(initial, ((100.0, 0.0), false));
    assert_eq!(after, (100.0, 40.0));
    assert_eq!(row["used_5h_pct"].as_f64(), Some(100.0));
    assert_eq!(row["used_7d_pct"].as_f64(), Some(40.0));
    assert!(row["reset_7d_at"].is_null());
    let (boundary, reset_clock, expired) = match sampled {
        Some(at) if seconds == 3600 => (t + 3_595_000, at, false),
        _ => (t + 60_000, t, true),
    };
    assert_eq!(
        vm2_schedcfg::codex::codex_sample_time_ms(row.get("reset_5h_at")),
        Some(boundary as i64)
    );
    assert_eq!(row["extra"]["codex_5h_reset_sampled_at"], reset_clock);
    assert_eq!(row["extra"]["codex_5h_sampled_at"], sampled.unwrap_or(t));
    assert_eq!(online, ((if expired { 0.0 } else { 100.0 }, 40.0), expired));
    assert_eq!(restored, online);
    reset_fixture(pg).await;
}

async fn relative_case(seconds: u64, sampled: Option<u64>) {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0 + 61000).await.unwrap();
    relative(&pg, seconds, sampled).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_relative_noclock() {
    relative_case(60, None).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_relative_zero() {
    relative_case(0, Some(CLOCK_T0 - 5000)).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_relative_good() {
    relative_case(3600, Some(CLOCK_T0 - 5000)).await;
}

#[test]
fn review4731_relative_field_clock() {
    use vm2_schedcfg::codex::materialize_runtime_windows;
    let reset = "2027-01-15T08:01:00Z";
    for (seconds, clock, keep) in [
        (json!(60), Value::Null, false),
        (json!(-1), json!(CLOCK_T0), false),
        (json!(0), json!(CLOCK_T0), false),
        (json!("invalid"), json!(CLOCK_T0), false),
        (json!("3600"), json!(CLOCK_T0 - 5000), true),
    ] {
        let extra = materialize_runtime_windows(
            json!({
                "codex_secondary_window_minutes":10080,
                "codex_secondary_reset_after_seconds":seconds,
                "codex_7d_reset_sampled_at":clock
            }),
            [None, None],
            [None, Some(reset)],
            Some("2027-01-15T08:00:00Z"),
            "2027-01-15T08:00:10Z",
        );
        if keep {
            assert!(extra["codex_secondary_reset_at"].is_null());
            assert_eq!(extra["codex_7d_reset_sampled_at"], clock);
        } else {
            assert_eq!(extra["codex_secondary_reset_at"], reset);
            assert_eq!(extra["codex_7d_reset_sampled_at"], CLOCK_T0);
        }
    }
}
