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
