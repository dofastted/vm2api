use super::*;
use crate::cp_routes::codex_cred_runtime::tests::{late_grant_fixture, replace_identity};
use crate::handover::{drain_and_persist_scheduler_state, hydrate_scheduler_state_from_store};
use gateway_store::SchedulerPersistenceStore;
use round10::{acquire, replace, reset_fixture, rotate, versioned};
use round11::{health_batch, revoke};
use round13::can_acquire;
use round14::{persistence, settle};
use vm2_schedcfg::codex::quota_grant;

fn clear(engine: &SchedulerEngine, vm: &Value) {
    assert!(
        engine
            .unrest_for_grant(
                scheduler_proto::UnrestRequest {
                    node_key: NODE_KEY.into(),
                    model_scope: None,
                    permanent_only: false,
                    clear_ban: true,
                    credential_replaced: false,
                },
                &quota_grant(vm)
            )
            .ok
    );
}

async fn verify(
    pg: &vm2_store::Store,
    store: &SchedulerPersistenceStore,
    engine: &SchedulerEngine,
    disk: &Value,
    banned: bool,
) {
    let t = CLOCK_T0 + 6;
    let cold = boot_standby(disk, None, t).0;
    hydrate_scheduler_state_from_store(&cold, store, "fake-cold")
        .await
        .unwrap();
    control_plane_tick(&cold, disk, None);
    let p = store.load_active_node_penalties(t).await.unwrap();
    let h = store.load_credential_health_states(t).await.unwrap();
    let online = can_acquire(engine).await;
    let restarted = can_acquire(&cold).await;
    eprintln!(
        "acquire={online} P/H={}/{} cold_acquire={restarted}",
        p.len(),
        h.len()
    );
    let owner = quota_grant(disk);
    let row = pg.db().write().await.unwrap().query_one(
        "SELECT grant_version::bigint,grant_account FROM codex_slot_revision WHERE vm_id='vm-test'", &[]
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert_eq!(
        row.get::<_, Option<&str>>(1),
        scheduler_proto::codex_quota::quota_account(&owner.account_key)
    );
    assert!(
        pg.codex_slot_runtime()
            .get("vm-test")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!((online, restarted), (!banned, !banned));
    assert_eq!(
        (p.len(), h.len()),
        (usize::from(banned), usize::from(banned))
    );
    if banned {
        assert_eq!(p[0].codex_grant, owner);
        assert_eq!(h[0].codex_grant, owner);
    }
}

pub(super) async fn reverse_drain(pg: &vm2_store::Store, clear_last: bool, bind: bool) {
    let store = persistence(pg).await;
    let (root, _files) = temp_vm_store("fake-parallel");
    let x = versioned("", 1);
    write_vm(&root, &x);
    replace(pg, &x).await;
    let (engine, clock) = boot_standby(&x, None, CLOCK_T0);
    revoke(acquire(&engine).await, Some("oauth_revoked"));
    if !clear_last {
        settle(&engine, &store).await;
        clear(&engine, &x);
    }
    let saved = health_batch(&engine);
    let first = drain_and_persist_scheduler_state(&engine, Some(&store), "fake-first");
    tokio::pin!(first);
    tokio::select! {
        biased;
        _ = &mut first => panic!("first drain must suspend at PG"),
        _ = std::future::ready(()) => (),
    }
    let current = if bind {
        let a = versioned("fake-a", 1);
        assert!(
            pg.codex_slot_runtime()
                .bind_refresh_account("vm-test", &quota_grant(&a))
                .await
                .unwrap()
        );
        write_vm(&root, &a);
        a
    } else {
        x
    };
    clock.set(CLOCK_T0 + 1);
    rotate(&engine, &current, None, CLOCK_T0 + 1);
    control_plane_tick(&engine, &current, None);
    if clear_last {
        clear(&engine, &current);
    } else {
        let request = serde_json::from_value(json!({
            "request_id":"fake-again", "origin_pool_id":"__virtual_codex__",
            "api_key_scope":{"api_key_id":"fake-key","allowed_pool_ids":["__virtual_codex__"]},
            "model":"gpt-5", "session_id":"fake-again", "skip_session_gate":true
        }))
        .unwrap();
        let lease = engine.acquire(request).await.unwrap();
        revoke(
            gateway_upstream::lease_guard::LeaseGuard::with_node(
                engine.clone(),
                lease.lease_id,
                lease.selected_node.node_key,
            ),
            Some("oauth_revoked"),
        );
    }
    let second = drain_and_persist_scheduler_state(&engine, Some(&store), "fake-second").await;
    let first = first.await;
    let third = drain_and_persist_scheduler_state(&engine, Some(&store), "fake-third").await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, current);
    eprintln!("clear_last={clear_last} second={second} first={first} third={third}");
    verify(pg, &store, &engine, &disk, !clear_last).await;
    assert_eq!(third, 0);
    let replay = store.persist_drain_outcome(&saved).await.unwrap();
    assert_eq!((replay.written, replay.rejected, replay.no_op), (0, 2, 0));
    reset_fixture(pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_old_delete_after_new_401() {
    let _guard = PG_SLOT.lock().await;
    reverse_drain(&fresh_database(CLOCK_T0).await.unwrap(), false, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_old_401_after_clear() {
    let _guard = PG_SLOT.lock().await;
    reverse_drain(&fresh_database(CLOCK_T0).await.unwrap(), true, true).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4729_empty_alias() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await.unwrap();
    let store = persistence(&pg).await;
    let (root, _files) = temp_vm_store("fake-alias");
    let x = versioned("", 1);
    write_vm(&root, &x);
    replace(&pg, &x).await;
    let engine = boot_standby(&x, None, CLOCK_T0).0;
    revoke(acquire(&engine).await, Some("oauth_revoked"));
    let mut old = health_batch(&engine);
    old.penalty_upserts[0].codex_grant.account_key.clear();
    old.credential_health_upserts[0]
        .codex_grant
        .account_key
        .clear();
    assert_eq!(store.persist_drain_batch(&old).await.unwrap(), 2);
    let p = store.load_active_node_penalties(CLOCK_T0).await.unwrap();
    let h = store.load_credential_health_states(CLOCK_T0).await.unwrap();
    clear(&engine, &x);
    let deleted = store
        .persist_drain_outcome(&health_batch(&engine))
        .await
        .unwrap();
    settle(&engine, &store).await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(disk, x);
    eprintln!(
        "empty P/H={}/{} deleted={deleted:?}",
        p[0].codex_grant.account_key.is_empty(),
        h[0].codex_grant.account_key.is_empty()
    );
    verify(&pg, &store, &engine, &disk, false).await;
    assert_eq!(deleted.written, 2);
    assert_eq!(p[0].codex_grant, quota_grant(&x));
    assert_eq!(h[0].codex_grant, quota_grant(&x));
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn prior_leader_cannot_erase_new_ring_after_legacy_clear() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await.unwrap();
    let x = versioned("", 1);
    let (old, engine) = round14::restricted(&pg, &x, false).await;
    // A pre-upgrade writer already stored empty keys in PG.
    pg.db().write().await.unwrap().batch_execute(r#"
        UPDATE scheduler_node_penalties SET codex_grant='{"account_key":"","version":1}' WHERE node_id='vm-test';
        UPDATE scheduler_credential_health_states SET codex_grant='{"account_key":"","version":1}' WHERE node_id='vm-test';
    "#).await.unwrap();
    clear(&engine, &x);
    let delayed = health_batch(&engine);
    assert_eq!(old.persist_drain_batch(&delayed).await.unwrap(), 2);
    settle(&engine, &old).await;
    let new = SchedulerPersistenceStore::new(old.db().clone());
    let leader = boot_standby(&x, None, CLOCK_T0 + 2).0;
    hydrate_scheduler_state_from_store(&leader, &new, "fake-handover")
        .await
        .unwrap();
    control_plane_tick(&leader, &x, None);
    revoke(acquire(&leader).await, Some("oauth_revoked"));
    settle(&leader, &new).await;
    let replay = old.persist_drain_outcome(&delayed).await.unwrap();
    assert_eq!((replay.written, replay.rejected), (0, 2));
    verify(&pg, &new, &leader, &x, true).await;
    reset_fixture(&pg).await;
}

#[tokio::test]
#[ignore = "isolated PG18"]
async fn review4731_replace_waits_before_writing_credentials() {
    let _guard = PG_SLOT.lock().await;
    let pg = fresh_database(CLOCK_T0).await.unwrap();
    let store = persistence(&pg).await;
    let (root, mut rt) = late_grant_fixture().await;
    let x = versioned("", 1);
    let engine = boot_standby(&x, None, CLOCK_T0).0;
    Arc::get_mut(&mut rt).unwrap().engine = engine.clone();
    replace(&pg, &x).await;
    write_vm(&root, &x);
    let mut conn = pg.db().write().await.unwrap();
    let tx = conn.transaction().await.unwrap();
    assert!(
        gateway_store::codex_grant::replace_codex_grant(
            &tx,
            "vm-test",
            &quota_grant(&versioned("fake-a", 2))
        )
        .await
        .unwrap()
    );
    let pending = replace_identity(&rt, "vm-test", Some("fake-b"));
    tokio::pin!(pending);
    tokio::select! {
        _ = crate::wiring::quota_pg_tests::wait_for_blocked_writer(&tx) => (),
        result = &mut pending => panic!("unexpected early commit {result:?}"),
    }
    let untouched = read_vm(&root, "vm-test") == x;
    let wrote = root.join("vms/vm-test/codex-credentials.json").exists();
    tx.commit().await.unwrap();
    let result = pending.await;
    let disk = read_vm(&root, "vm-test");
    std::fs::remove_dir_all(root).unwrap();
    let row = conn.query_one(
        "SELECT grant_version::bigint,grant_account FROM codex_slot_revision WHERE vm_id='vm-test'", &[]
    ).await.unwrap();
    rotate(&engine, &disk, None, CLOCK_T0 + 1);
    control_plane_tick(&engine, &disk, None);
    let cold = boot_standby(&disk, None, CLOCK_T0 + 6).0;
    hydrate_scheduler_state_from_store(&cold, &store, "fake-replace")
        .await
        .unwrap();
    control_plane_tick(&cold, &disk, None);
    let online = can_acquire(&engine).await;
    let restarted = can_acquire(&cold).await;
    eprintln!(
        "untouched={untouched} credentials={wrote} result={result:?} disk={:?} revision={} acquire={online} cold={restarted}",
        quota_grant(&disk).version,
        row.get::<_, i64>(0)
    );
    assert!(untouched && !wrote);
    result.unwrap();
    let expected = quota_grant(&versioned("fake-b", 3));
    assert_eq!(quota_grant(&disk), expected);
    assert_eq!(row.get::<_, i64>(0), 3);
    assert_eq!(row.get::<_, String>(1), expected.account_key);
    assert!(online && restarted);
    reset_fixture(&pg).await;
}
