use super::*;
use crate::handover::hydrate_scheduler_state_from_store;
use round10::{acquire, replace, reset_fixture, versioned};
use round13::can_acquire;
use round14::{persistence, restricted, settle};
use vm2_schedcfg::codex::quota_grant;

async fn bind(pg: &vm2_store::Store) {
    assert!(
        pg.codex_slot_runtime()
            .bind_refresh_account("vm-test", &quota_grant(&versioned("fake-a", 1)))
            .await
            .unwrap()
    );
}

pub(super) async fn mirror_gap(pg: &vm2_store::Store, weekly: u64, bind_first: bool) {
    let t = CLOCK_T0;
    let store = persistence(pg).await;
    let (root, _) = temp_vm_store("fake-mirror-gap");
    let mut x = versioned("", 1);
    x["codex"]["extra"] = json!({"codex_primary_window_minutes":300,
        "codex_primary_used_percent":100,"codex_usage_updated_at":iso(t-2000)});
    write_vm(&root, &x);
    replace(pg, &x).await;
    let (online, clock) = boot_standby(&x, None, t);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    stream_frame(
        &mut stream_tap(&online, &tx),
        json!({"secondary":{"window_minutes":10080,"used_percent":weekly}}),
    );
    if bind_first {
        bind(pg).await;
    }
    flush_test_frames(&online, Some(pg), &mut None, drain(&mut rx)).await;
    clock.set(t + 1);
    if !bind_first {
        let before = committed(Some(pg), &mut None).await;
        assert_eq!(
            windows(&boot_standby(&x, Some(&before), t).0),
            (100.0, weekly as f32)
        );
        bind(pg).await;
    }
    let row = committed(Some(pg), &mut None).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, x);
    assert!(row["used_5h_pct"].is_null());
    assert_eq!(row["used_7d_pct"].as_f64(), Some(weekly as f64));
    assert_eq!(
        row["extra"]["codex_quota_account"],
        quota_grant(&versioned("fake-a", 1)).account_key.as_str()
    );
    let cold = boot_standby(&disk, Some(&row), t + 3).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-gap")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, Some(&row));
    let allowed = can_acquire(&cold).await;
    eprintln!(
        "online={:?} PG=null/{weekly} cold={:?} allowed={allowed}",
        windows(&online),
        windows(&cold)
    );
    assert_eq!(windows(&online), (100.0, weekly as f32));
    assert!(!can_acquire(&online).await);
    assert_eq!(windows(&cold), windows(&online));
    assert!(!allowed);
    assert_eq!(
        cold.resolved_codex_grant(NODE_KEY),
        Some(quota_grant(&versioned("fake-a", 1)))
    );
    assert_eq!(
        round5::panel_windows(&cold, &disk, Some(&row), t + 4),
        (Some(100.0), Some(weekly as f64))
    );
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_window() {
    let _guard = PG_SLOT.lock().await;
    mirror_gap(&fresh_database(CLOCK_T0).await.unwrap(), 40, false).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_panel() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t).await.unwrap();
    let store = persistence(&pg).await;
    let x = versioned("", 1);
    replace(&pg, &x).await;
    bind(&pg).await;
    for hydrate in [false, true] {
        let engine = boot_standby(&x, None, t + 3).0;
        if hydrate {
            hydrate_scheduler_state_from_store(&engine, &store, "fake-panel")
                .await
                .unwrap();
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        stream_frame(
            &mut stream_tap(&engine, &tx),
            json!({"primary":{"window_minutes":300,"used_percent":100}}),
        );
        assert_eq!(windows(&engine), (100.0, 0.0));
        assert!(!can_acquire(&engine).await);
        assert!(
            pg.codex_slot_runtime()
                .get("vm-test")
                .await
                .unwrap()
                .is_none()
        );
        let view = round5::panel_windows(&engine, &x, None, t + 4);
        eprintln!("hydrate={hydrate} pending={view:?}");
        assert_eq!(view, (Some(100.0), None));
        if hydrate {
            flush_test_frames(&engine, Some(&pg), &mut None, drain(&mut rx)).await;
            let row = committed(Some(&pg), &mut None).await;
            assert_eq!(round5::panel_windows(&engine, &x, Some(&row), t + 5), view);
        }
    }
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_slotclear() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t).await.unwrap();
    let x = versioned("", 1);
    let (store, _) = restricted(&pg, &x, true).await;
    bind(&pg).await;
    let engine = boot_standby(&x, None, t + 3).0;
    hydrate_scheduler_state_from_store(&engine, &store, "fake-clear")
        .await
        .unwrap();
    control_plane_tick(&engine, &x, None);
    let until = t + 3_600_000;
    assert_eq!(live_node(&engine).node_cooldown_until_ms, until);
    assert_eq!(
        engine.config_snapshot().codex_grant(NODE_KEY),
        Some(quota_grant(&x))
    );
    let grant = engine.resolved_codex_grant(NODE_KEY).unwrap();
    assert_eq!(grant, quota_grant(&versioned("fake-a", 1)));
    assert!(!engine.clear_codex_quota_penalty(NODE_KEY, &quota_grant(&x), until));
    assert!(
        !pg.scheduler_pools()
            .clear_codex_quota_penalty("vm-test", &quota_grant(&x), until as i64)
            .await
            .unwrap()
    );
    let cleared = engine.clear_codex_quota_penalty(NODE_KEY, &grant, until);
    let deleted = pg
        .scheduler_pools()
        .clear_codex_quota_penalty("vm-test", &grant, until as i64)
        .await
        .unwrap();
    settle(&engine, &store).await;
    let cold = boot_standby(&x, None, t + 6).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-restart")
        .await
        .unwrap();
    control_plane_tick(&cold, &x, None);
    eprintln!(
        "cleared={cleared} deleted={deleted} cold_until={}",
        live_node(&cold).node_cooldown_until_ms
    );
    assert!(cleared && deleted);
    assert_eq!(live_node(&cold).node_cooldown_until_ms, 0);
    assert!(can_acquire(&cold).await);
    assert!(can_acquire(&cold).await);
    assert!(
        store
            .load_active_node_penalties(t + 6)
            .await
            .unwrap()
            .is_empty()
    );
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_prebroken() {
    let _guard = PG_SLOT.lock().await;
    let t = CLOCK_T0;
    let pg = fresh_database(t).await.unwrap();
    let (store, _) = restricted(&pg, &versioned("fake-a", 2), false).await;
    let (root, files) = temp_vm_store("fake-prebroken");
    write_vm(&root, &versioned("fake-b", 1));
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let repaired = crate::wiring::repair_recreated_codex_slots(&files, &store, |_| lock.clone())
        .await
        .unwrap();
    let disk = read_vm(&root, "vm-test");
    assert_eq!(repaired, 1);
    assert_eq!(
        store
            .load_codex_bindings(&["vm-test".into()])
            .await
            .unwrap()[0]
            .1,
        quota_grant(&disk)
    );
    let (engine, clock) = boot_standby(&disk, None, t + 1);
    hydrate_scheduler_state_from_store(&engine, &store, "fake-startup")
        .await
        .unwrap();
    clock.set(t + 2);
    control_plane_tick(&engine, &disk, None);
    round11::revoke(acquire(&engine).await, Some("oauth_revoked"));
    let result = store
        .persist_drain_outcome(&round11::health_batch(&engine))
        .await
        .unwrap();
    settle(&engine, &store).await;
    let repaired = crate::wiring::repair_recreated_codex_slots(&files, &store, |_| lock.clone())
        .await
        .unwrap();
    assert_eq!(repaired, 0);
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let cold = boot_standby(&disk, None, t + 6).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-restart")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, None);
    let owner = quota_grant(&disk);
    let allowed = can_acquire(&cold).await;
    eprintln!(
        "file={:?} drain={result:?} cold_allowed={allowed}",
        owner.version
    );
    assert!(!can_acquire(&engine).await);
    assert_eq!((result.written, result.rejected), (2, 0));
    assert!(!allowed);
    assert_eq!(owner, quota_grant(&versioned("fake-b", 3)));
    let ordered: i64 = pg.db().write().await.unwrap().query_one(
        "SELECT count(*) FROM codex_drain_order WHERE vm_id='vm-test' AND grant_version=3 AND operation_rev>0",
        &[],
    ).await.unwrap().get(0);
    assert_eq!(ordered, 2);
    assert_eq!(
        store.load_active_node_penalties(t + 6).await.unwrap()[0].codex_grant,
        owner
    );
    assert_eq!(
        store.load_credential_health_states(t + 6).await.unwrap()[0].codex_grant,
        owner
    );
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn startup_preserves_live_revision_and_unconfirmed_files() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await.unwrap();
    let a = versioned("fake-a", 2);
    let (store, engine) = restricted(&pg, &a, false).await;
    let (root, files) = temp_vm_store("fake-preserve-owner");
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    for disk in [
        versioned("", 1),
        versioned("fake-a", 1),
        versioned("fake-b", 2),
        versioned("fake-b", 1),
    ] {
        if disk == versioned("fake-b", 1) {
            write_five(&engine, Some(&pg), &mut None, 100).await;
        }
        write_vm(&root, &disk);
        assert_eq!(
            crate::wiring::repair_recreated_codex_slots(&files, &store, |_| lock.clone())
                .await
                .unwrap(),
            0
        );
        assert_eq!(read_vm(&root, "vm-test"), disk);
    }
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(
        store
            .load_codex_bindings(&["vm-test".into()])
            .await
            .unwrap()[0]
            .1,
        quota_grant(&a)
    );
    assert_eq!(
        committed(Some(&pg), &mut None).await["used_5h_pct"].as_f64(),
        Some(100.0)
    );
    reset_fixture(&pg).await;
}
