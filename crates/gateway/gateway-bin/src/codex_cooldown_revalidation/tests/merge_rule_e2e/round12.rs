use super::*;
use round10::{replace, reset_fixture, rotate, versioned};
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
