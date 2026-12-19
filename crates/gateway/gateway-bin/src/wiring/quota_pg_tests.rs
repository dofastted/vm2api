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
        // Without a database the fixture substitutes only the locked row write.
        *row = Some(apply_codex_runtime_event_to_record(row.take(), &frame, engine.now_ms()).0);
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
