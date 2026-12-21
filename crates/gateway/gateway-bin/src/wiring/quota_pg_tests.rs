use super::*;
use gateway_store::{DbBackend, StoreConfig};
use vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord;

pub(crate) fn enqueue(
    engine: &SchedulerEngine,
    pending: &mut HashMap<String, CodexRuntimePersistEvent>,
    frame: CodexRuntimePersistEvent,
) {
    queue_codex_event(engine, pending, frame);
}

pub(crate) async fn flush_test_frames(
    engine: &SchedulerEngine,
    store: Option<&vm2_store::Store>,
    row: &mut Option<CodexSlotRuntimeRecord>,
    frames: Vec<CodexRuntimePersistEvent>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(frames.len());
    for frame in frames {
        tx.try_send(frame).unwrap();
    }
    drop(tx);
    let mut pending = HashMap::new();
    while let Some(frame) = rx.recv().await {
        queue_codex_event(engine, &mut pending, frame);
    }
    flush_pending(engine, store, row, pending).await;
}

pub(crate) async fn flush_pending(
    engine: &SchedulerEngine,
    store: Option<&vm2_store::Store>,
    row: &mut Option<CodexSlotRuntimeRecord>,
    mut pending: HashMap<String, CodexRuntimePersistEvent>,
) {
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
    } else if let Some(frame) = pending.into_values().next() {
        // Without a database the fixture substitutes only the locked row write; the merge run
        // under the lock, ownership re-check included, is the production one.
        if let Some((mut saved, _, applied)) =
            apply_queued_codex_event(engine, row.clone(), &frame, &frame.grant, engine.now_ms())
        {
            // The revision `merge_with` stamps under the lock.
            let rev = vm2_store::repos::codex_slot_runtime::row_revision(row.as_ref()) + 1;
            vm2_store::repos::codex_slot_runtime::set_row_revision(&mut saved, rev);
            ack_committed_codex_event(engine, &frame, applied, rev);
            if let Some(version) = frame.grant.version {
                saved.extra["codex_grant_version"] = serde_json::json!(version);
            }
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
        .batch_execute(concat!(
            include_str!("../../../../../migrations/013_codex_slot_runtime.sql"),
            include_str!("../../../../../migrations/043_codex_slot_revision.sql"),
            include_str!("../../../../../migrations/046_codex_grant.sql")
        ))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    store
}

// Observe the wait itself, so a slow scheduler cannot accidentally reverse the two writes.
pub(crate) async fn wait_for_blocked_writer(tx: &deadpool_postgres::Transaction<'_>) {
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
            .merge_with(id, &scheduler_proto::CodexGrant::default(), |_| Some(old))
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
        .merge_with(id, &scheduler_proto::CodexGrant::default(), |_| Some(row))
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

/// The restart / promotion seed reads the runtime row through the topology decoder, not the
/// repo record: the refresh-error owner and every field's future high-water mark survive it.
#[tokio::test]
#[ignore = "requires isolated QUOTA_TEST_DATABASE_URL"]
async fn seed_decoder_keeps_owner_and_future_marks() {
    let store = isolated_store().await;
    let repo = store.codex_slot_runtime();
    let id = "fake-seed-decode";
    let _ = repo.delete(id).await.unwrap().into_parts();
    let mut extra = serde_json::Map::new();
    for f in scheduler_proto::codex_quota::QuotaField::ALL {
        extra.insert(
            vm2_schedcfg::codex_quota_record::future_key(f),
            serde_json::json!({"raw": 1_800_086_400_000_u64, "clamped": 1_800_000_000_000_u64}),
        );
    }
    let row = CodexSlotRuntimeRecord {
        vm_id: id.to_owned(),
        extra: Value::Object(extra.clone()),
        updated_at: "2027-01-15T08:00:00.000Z".into(),
        ..Default::default()
    };
    let _ = repo
        .merge_with(id, &scheduler_proto::CodexGrant::default(), |_| Some(row))
        .await
        .unwrap()
        .into_parts();
    persist_refresh_result(
        store.clone(),
        id.into(),
        Some("oauth_revoked".into()),
        "2027-01-15T08:00:01.000Z".into(),
        Some("openai:fake-a".into()),
    )
    .await;
    let scheduler =
        gateway_store::SchedulerPersistenceStore::new(gateway_store::StoreDatabase::Postgres(
            gateway_store::build_pg_pool(&std::env::var("QUOTA_TEST_DATABASE_URL").unwrap(), 1)
                .unwrap(),
        ));
    let decoded = scheduler.load_topology_codex_runtime().await.unwrap();
    extra.insert(
        "codex_refresh_error_account".into(),
        serde_json::json!("openai:fake-a"),
    );
    assert_eq!(decoded[id]["extra"], Value::Object(extra.clone()));
    let fields =
        vm2_schedcfg::codex_quota_record::codex_reading_fields(Some(&decoded[id]["extra"]), None);
    assert!(fields.future.iter().all(Option::is_some));
    let _ = repo.delete(id).await.unwrap().into_parts();
}
