use super::*;
use gateway_store::{DbBackend, StoreConfig};
use vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord;

pub(crate) async fn flush_test_frames(
    engine: &SchedulerEngine,
    store: Option<&vm2_store::Store>,
    row: &mut Option<CodexSlotRuntimeRecord>,
    frames: Vec<CodexRuntimePersistEvent>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(frames.len());
    let send = build_codex_runtime_persist_hook(tx);
    for frame in frames {
        send(frame);
    }
    drop(send);
    let mut pending = HashMap::new();
    while let Some(frame) = rx.recv().await {
        queue_codex_event(engine, &mut pending, frame);
    }
    if let Some(store) = store {
        flush_codex_runtime_batch(
            engine,
            store,
            &mut pending,
            None,
            &Arc::default(),
            &Arc::default(),
            &mut None,
        )
        .await;
        assert!(pending.is_empty());
    } else if let Some(frame) = pending.remove("vm-test") {
        // Without a database the fixture substitutes only the locked row write; the merge run
        // under the lock, ownership re-check included, is the production one.
        if let Some((saved, _)) =
            apply_queued_codex_event(engine, row.clone(), &frame, engine.now_ms())
        {
            *row = Some(saved);
        }
    }
}

pub(crate) async fn isolated_store() -> vm2_store::Store {
    let root = std::env::temp_dir().join(format!(
        "quota-pg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let gateway = GatewayStore::open(&StoreConfig {
        project_root: root.clone(),
        data_dir: root.clone(),
        routing_file: root.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(std::env::var("QUOTA_TEST_DATABASE_URL").unwrap()),
        pg_pool_max: 4,
        ..Default::default()
    })
    .await
    .unwrap();
    let store = vm2_store::Store::from_gateway(&gateway);
    store
        .db()
        .write()
        .await
        .unwrap()
        .batch_execute(include_str!(
            "../../../../../migrations/013_codex_slot_runtime.sql"
        ))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    store
}

// Observe the wait itself, so a slow scheduler cannot accidentally reverse the two writes.
async fn wait_for_blocked_writer(tx: &deadpool_postgres::Transaction<'_>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = tx.query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            ).await.unwrap().get(0);
            if blocked { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("writer did not wait for the transaction");
}

#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn refresh_result_preserves_concurrent_quota() {
    let store = isolated_store().await;
    let repo = store.codex_slot_runtime();
    let id = "fake-refresh-race";
    let mut readings = Vec::new();
    for error in [Some("fake-invalid-grant".to_owned()), None] {
        let old = CodexSlotRuntimeRecord {
            vm_id: id.to_owned(),
            used_5h_pct: Some(30.0),
            used_7d_pct: Some(44.0),
            refresh_error: error.is_none().then(|| "fake-old-error".to_owned()),
            updated_at: store.now_iso(),
            ..Default::default()
        };
        let _ = repo
            .merge_with(id, |_| Some(old))
            .await
            .unwrap()
            .into_parts();
        let mut client = store.db().write().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE codex_slot_runtime SET used_5h_pct=100, used_7d_pct=40 WHERE vm_id=$1",
            &[&id],
        )
        .await
        .unwrap();
        let task = tokio::spawn(persist_refresh_result(
            store.clone(),
            id.to_owned(),
            error.clone(),
            store.now_iso(),
            None,
        ));
        wait_for_blocked_writer(&tx).await;
        tx.commit().await.unwrap();
        task.await.unwrap();
        let row = repo.get(id).await.unwrap().unwrap();
        assert_eq!(row.refresh_error, error);
        readings.push((row.used_5h_pct, row.used_7d_pct));
    }
    assert_eq!(readings, [(Some(100.0), Some(40.0)); 2]);
}
#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn passive_comparison_clock_follows_lock_wait() {
    let store = isolated_store().await;
    let id = "fake-clock-race";
    let repo = store.codex_slot_runtime();
    let _ = repo.delete(id).await.unwrap().into_parts();
    let mut client = store.db().write().await.unwrap();
    let tx = client.transaction().await.unwrap();
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext('codex_slot_runtime'), hashtext($1))",
        &[&id],
    )
    .await
    .unwrap();
    let ev = CodexRuntimePersistEvent {
        vm_id: id.into(),
        observed_at_ms: store.now_ms() as u64 - 2000,
        used_5h_pct: Some(30.0),
        ..Default::default()
    };
    let writer = store.clone();
    let task = tokio::spawn(async move {
        let mut batch = HashMap::from([(id.to_owned(), ev)]);
        let engine = SchedulerEngine::new(Default::default());
        flush_codex_runtime_batch(
            &engine,
            &writer,
            &mut batch,
            None,
            &Arc::default(),
            &Arc::default(),
            &mut None,
        )
        .await;
    });
    wait_for_blocked_writer(&tx).await;
    tokio::time::sleep(std::time::Duration::from_millis(31)).await;
    let at = store.now_iso();
    let extra = serde_json::json!({"codex_primary_window_minutes":300,"codex_primary_used_percent":100,"codex_usage_updated_at":at}).to_string();
    tx.execute("INSERT INTO codex_slot_runtime (vm_id,used_5h_pct,extra_json,updated_at) VALUES ($1,100,$2,$3)", &[&id,&extra,&at]).await.unwrap();
    tx.commit().await.unwrap();
    task.await.unwrap();
    let row = repo.get(id).await.unwrap().unwrap();
    assert_eq!(row.used_5h_pct, Some(100.0));
}

/// #4663 review P2-1: the refresh error is stored with its account, next to the row's other
/// extra keys; a malformed legacy `extra_json` does not fail the write.
#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn refresh_error_records_its_account() {
    let store = isolated_store().await;
    let repo = store.codex_slot_runtime();
    let id = "fake-refresh-owner";
    let _ = repo.delete(id).await.unwrap().into_parts();
    let row = CodexSlotRuntimeRecord {
        vm_id: id.to_owned(),
        extra: serde_json::json!({"codex_quota_account": "openai:fake-b"}),
        used_5h_pct: Some(30.0),
        updated_at: "2027-01-15T08:00:00.000Z".into(),
        ..Default::default()
    };
    let _ = repo
        .merge_with(id, |_| Some(row))
        .await
        .unwrap()
        .into_parts();
    for (account, at) in [
        (Some("openai:fake-a"), "2027-01-15T08:00:01.000Z"),
        (None, "2027-01-15T08:00:02.000Z"),
    ] {
        persist_refresh_result(
            store.clone(),
            id.into(),
            Some("oauth_revoked".into()),
            at.into(),
            account.map(str::to_owned),
        )
        .await;
        let saved = repo.get(id).await.unwrap().unwrap();
        assert_eq!(saved.extra["codex_quota_account"], "openai:fake-b");
        assert_eq!(
            saved
                .extra
                .get("codex_refresh_error_account")
                .and_then(serde_json::Value::as_str),
            account
        );
        assert_eq!(
            (saved.refresh_error.as_deref(), saved.used_5h_pct),
            (Some("oauth_revoked"), Some(30.0))
        );
    }
    store
        .db()
        .write()
        .await
        .unwrap()
        .execute(
            "UPDATE codex_slot_runtime SET extra_json = 'not json' WHERE vm_id = $1",
            &[&id],
        )
        .await
        .unwrap();
    persist_refresh_result(
        store.clone(),
        id.into(),
        Some("oauth_revoked".into()),
        "2027-01-15T08:00:03.000Z".into(),
        Some("openai:fake-a".into()),
    )
    .await;
    let saved = repo.get(id).await.unwrap().unwrap();
    assert_eq!(
        saved.extra,
        serde_json::json!({"codex_refresh_error_account": "openai:fake-a"})
    );
    let _ = repo.delete(id).await.unwrap().into_parts();
}
