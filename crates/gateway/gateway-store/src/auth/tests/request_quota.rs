use super::*;
use crate::{GatewayCacheConfig, db::test_pg::IsolatedPgSchema};

#[path = "quota_topology.rs"]
mod topology;

async fn fixture() -> Option<IsolatedPgSchema> {
    let pg = IsolatedPgSchema::open("req_hold", 8).await?;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(include_str!("../../../../../../migrations/001_init.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!(
        "../../../../../../migrations/057_request_quota_holds.sql"
    ))
    .await
    .unwrap();
    db.batch_execute(include_str!(
        "../../../../../../migrations/063_request_recovery.sql"
    ))
    .await
    .unwrap();
    db.batch_execute(
        "INSERT INTO api_keys(id,key,quota_requests) VALUES ('k','stub',1),('other','stub2',1)",
    )
    .await
    .unwrap();
    Some(pg)
}

fn store(pg: &IsolatedPgSchema) -> Arc<GatewayAuthStore> {
    GatewayAuthStore::new(
        pg.db(),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    )
}

async fn live_op(pg: &IsolatedPgSchema) -> Option<String> {
    pg.pool
        .get()
        .await
        .unwrap()
        .query_opt(
            "SELECT op_id FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap()
        .map(|r| r.get(0))
}

#[tokio::test]
async fn expired_prepare_is_fenced_but_dispatch_and_legacy_are_not_refunded() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let b = store(&pg);
    let db = pg.pool.get().await.unwrap();
    let (stale, checkout) = a
        .prepare_request("k", "aborted", false)
        .await
        .unwrap()
        .unwrap();
    db.batch_execute(
        "UPDATE request_quota_holds SET prepare_until=now()-interval '1 second';
      INSERT INTO request_quota_holds(op_id,api_key_id,request_id,reserved_at)
      VALUES ('req:legacy','other','legacy',now()-interval '2 days')",
    )
    .await
    .unwrap();
    b.recover_requests().await.unwrap();
    assert!(live_op(&pg).await.is_none());
    let fresh = b
        .reserve_for_dispatch("k", "ingress", "scheduler", true)
        .await
        .unwrap()
        .unwrap();
    assert!(stale.arm_request_impl(checkout, "late").await.is_err());
    drop(stale);
    db.batch_execute("UPDATE request_quota_holds SET reserved_at=now()-interval '2 days'")
        .await
        .unwrap();
    a.recover_requests().await.unwrap();
    assert!(
        a.reserve_request_quota("k", "retry")
            .await
            .unwrap()
            .is_none()
    );
    let row = db
        .query_one(
            "SELECT count(*),max(scheduler_request_id) FROM request_quota_holds",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert_eq!(row.get::<_, &str>(1), "scheduler");
    drop(fresh);
    released(&pg).await;
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn lost_commit_confirmation_requires_exact_live_operation_and_stage() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let (held, db) = auth
        .prepare_request("k", "receipt", true)
        .await
        .unwrap()
        .unwrap();
    drop(db);
    assert!(
        held.confirm_request_commit(Some("scheduler"))
            .await
            .is_err()
    );
    let db = held.confirm_request_commit(None).await.unwrap();
    held.arm_request_impl(db, "scheduler").await.unwrap();
    assert!(held.confirm_request_commit(None).await.is_err());
    assert!(held.confirm_request_commit(Some("other")).await.is_err());
    let db = held
        .confirm_request_commit(Some("scheduler"))
        .await
        .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE request_quota_holds SET owner_id='peer' WHERE api_key_id='k'",
            &[]
        )
        .await
        .unwrap(),
        1
    );
    assert!(
        held.confirm_request_commit(Some("scheduler"))
            .await
            .is_err()
    );
    let op = live_op(&pg).await.unwrap();
    super::request_quota::release(&pg.pool, "k", &op, &held.instance_id)
        .await
        .unwrap();
    assert_eq!(live_op(&pg).await, Some(op));
    drop(db);
    drop(held);
    pg.cleanup().await;
}

#[tokio::test]
async fn dispatch_arms_with_one_checkout_and_returns_it_before_scheduling() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let (store, checkout) = a.prepare_request("k", "one", false).await.unwrap().unwrap();
    let mut busy = Vec::new();
    for _ in 1..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    assert_eq!(pg.pool.status().available, 0);
    tokio::time::timeout(
        Duration::from_secs(3),
        store.arm_request_impl(checkout, "scheduler"),
    )
    .await
    .expect("arming must not queue for a second connection")
    .unwrap();
    assert_eq!(pg.pool.status().available, 1);
    let row = busy[0]
        .query_one(
            "SELECT prepare_until IS NULL AND dispatch_intent_at IS NOT NULL, scheduler_request_id
         FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));
    assert_eq!(row.get::<_, &str>(1), "scheduler");
    drop(busy);
    drop(store);
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn pipelined_hold_observes_prior_writer_and_rejects_unlocked_keys() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut db = pg.pool.get().await.unwrap();
    db.batch_execute("ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS key_mode text")
        .await
        .unwrap();
    let tx = db.transaction().await.unwrap();
    tx.query_one("SELECT 1 FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    let pending = auth.prepare_request("k", "waiting", true);
    tokio::pin!(pending);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                _ = &mut pending => panic!("reservation bypassed the row lock"),
                // pg_stat_activity may retain the pre-checkout backend list
                // throughout this transaction. Inspect the live wait instead.
                blocked = tx.query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks
                      WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))", &[]
                ) => if blocked.unwrap().get::<_, bool>(0) { break; },
            }
        }
    })
    .await
    .expect("reservation never reached PG");
    tx.execute(
        "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                VALUES ('req:prior','k','first')",
        &[],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(pending.await.unwrap().is_none());
    db.batch_execute("UPDATE api_keys SET key_mode='other' WHERE id='other'")
        .await
        .unwrap();
    assert!(
        auth.prepare_request("other", "unlocked", true)
            .await
            .unwrap()
            .is_none()
    );
    db.batch_execute("UPDATE api_keys SET key_mode='standard',status='disabled' WHERE id='other'")
        .await
        .unwrap();
    assert!(
        auth.prepare_request("other", "disabled", true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        auth.prepare_request("missing", "absent", true)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        db.query_one("SELECT count(*) FROM request_quota_holds", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn changed_limit_counts_cached_unlimited_and_allows_legacy_billing() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.execute("UPDATE api_keys SET quota_requests=0 WHERE id='k'", &[])
        .await
        .unwrap();
    let cached = ApiKeyAuthRecord {
        id: "k".into(),
        ..Default::default()
    };
    assert!(!cached.needs_request_hold());
    assert!(a.requires_request_reservation(&cached));
    let first = a
        .reserve_request_quota("k", "first")
        .await
        .unwrap()
        .unwrap();
    let second = a
        .reserve_request_quota("k", "second")
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.execute("UPDATE api_keys SET quota_requests=1 WHERE id='k'", &[])
            .await
            .is_err()
    );
    db.execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'", &[])
        .await
        .unwrap();
    assert!(
        store(&pg)
            .reserve_request_quota("k", "third")
            .await
            .unwrap()
            .is_none()
    );
    db.execute(
        "UPDATE api_keys SET quota_requests_used=1 WHERE id='k'",
        &[],
    )
    .await
    .unwrap();
    drop((first, second));
    tokio::time::timeout(Duration::from_secs(3), async {
        while db
            .query_one("SELECT count(*) FROM request_quota_holds", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
            > 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn peer_recovers_committed_terminal_after_failed_apply_and_expired_claim() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let db = pg.pool.get().await.unwrap();
    let handle = a
        .reserve_request_quota("k", "first")
        .await
        .unwrap()
        .unwrap();
    let op = live_op(&pg).await.unwrap();
    db.batch_execute("ALTER TABLE api_keys ADD CONSTRAINT fail_charge CHECK(requests=0)")
        .await
        .unwrap();
    assert!(
        a.commit_billing_ops_to_db(&[operation(&op)], &now_iso(), true)
            .await
            .is_err()
    );
    drop((handle, a));
    db.batch_execute(
        "ALTER TABLE api_keys DROP CONSTRAINT fail_charge;
        UPDATE request_quota_holds SET recover_after=now()+interval '10 seconds'",
    )
    .await
    .unwrap();
    let b = store(&pg);
    let c = store(&pg);
    assert_eq!(b.recover_requests().await.unwrap(), 0);
    db.execute(
        "UPDATE request_quota_holds SET recover_after=now()-interval '1 second'",
        &[],
    )
    .await
    .unwrap();
    let (x, y) = tokio::join!(b.recover_requests(), c.recover_requests());
    assert_eq!(x.unwrap() + y.unwrap(), 1);
    assert!(live_op(&pg).await.is_none());
    assert!(
        b.commit_billing_ops_to_db(&[operation(&op)], &now_iso(), true)
            .await
            .unwrap()
            .is_empty()
    );
    let row=db.query_one("SELECT requests,quota_requests_used,tokens_in,(SELECT count(*) FROM billing_applied_ops) FROM api_keys WHERE id='k'",&[]).await.unwrap();
    for (i, expected) in [1i64, 1, 21, 1].into_iter().enumerate() {
        assert_eq!(row.get::<_, i64>(i), expected);
    }
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated loopback PG and its own subprocess"]
async fn process_exit_leaves_unknown_held_and_terminal_recoverable() {
    const CHILD: &str = "VM2_TEST_CHILD_QUOTA_SCHEMA";
    if let Ok(url) = std::env::var(CHILD) {
        assert!(
            url.starts_with("postgres://postgres@127.0.0.1:")
                && url.contains("search_path%3Dt_reqhold_")
        );
        let pool = crate::build_pg_pool(&url, 2).unwrap();
        let a = GatewayAuthStore::new(
            StoreDatabase::Postgres(pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig::default(),
        );
        let _unknown = a
            .reserve_request_quota("other", "unknown")
            .await
            .unwrap()
            .unwrap();
        let billed = a
            .reserve_request_quota("k", "completed")
            .await
            .unwrap()
            .unwrap();
        let db = pool.get().await.unwrap();
        db.batch_execute("ALTER TABLE api_keys ADD CONSTRAINT fail_charge CHECK(requests=0)")
            .await
            .unwrap();
        let result = billed
            .record_billing_delta(BillingDelta {
                api_key_id: "k".into(),
                requests: 1,
                tokens_in: 73,
                ..Default::default()
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            db.query_one(
                "SELECT count(*) FROM request_quota_holds WHERE terminal_delta IS NOT NULL",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
            1
        );
        // Model abrupt loss of the originating instance, including its local queue.
        std::process::exit(42);
    }
    let pg = fixture().await.expect("isolated PG required");
    assert!(pg.url.starts_with("postgres://postgres@127.0.0.1:"));
    // The child takes the production cold-snapshot path before flushing.
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text",
        )
        .await
        .unwrap();
    // An explicitly supplied older gateway-store test executable writes the same
    // fixture for the rolling-upgrade case. The recovering process is always new.
    let origin = std::env::var_os("VM2API_TEST_QUOTA_ORIGIN_BIN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap());
    let child = std::process::Command::new(origin)
        .env(CHILD, &pg.url)
        .args([
            "--ignored",
            "--exact",
            "auth::request_quota_tests::process_exit_leaves_unknown_held_and_terminal_recoverable",
        ])
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(42));
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "ALTER TABLE api_keys DROP CONSTRAINT fail_charge;
        UPDATE request_quota_holds SET recover_after=now() WHERE terminal_delta IS NOT NULL",
    )
    .await
    .unwrap();
    let peer = store(&pg);
    assert_eq!(peer.recover_requests().await.unwrap(), 1);
    assert_eq!(peer.recover_requests().await.unwrap(), 0);
    assert!(
        peer.reserve_request_quota("other", "unsafe-retry")
            .await
            .unwrap()
            .is_none()
    );
    let row=db.query_one("SELECT tokens_in,quota_requests_used,(SELECT count(*) FROM request_quota_holds) FROM api_keys WHERE id='k'",&[]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (73, 1, 1)
    );
    drop(db);
    pg.cleanup().await;
}

async fn released(pg: &IsolatedPgSchema) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while live_op(pg).await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hold released");
}

fn operation(op: &str) -> (String, AccumulatedBillingDelta) {
    (
        op.to_owned(),
        AccumulatedBillingDelta {
            key_id: "k".into(),
            requests: 1,
            quota_requests_used: 1,
            tokens_in: 21,
            tokens_out: 8,
            cost_usd: 0.25,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn queued_hash_reads_share_only_the_checkout_and_cancel_safely() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
         UPDATE api_keys SET key_hash='shared' WHERE id='k'",
        )
        .await
        .unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let mut first = Box::pin(auth.load_key_by_hash_from_db("missing"));
    let mut second = Box::pin(auth.load_key_by_hash_from_db("missing"));
    let mut other = Box::pin(auth.load_key_by_hash_from_db("different"));
    {
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 1);
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 2);
        drop(first);
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 2);
    }
    drop(busy);
    let (a, b) = tokio::join!(second, other);
    assert!(a.unwrap().is_none() && b.unwrap().is_none());
    let (a, b) = tokio::join!(
        auth.load_key_by_hash_from_db("shared"),
        auth.load_key_by_hash_from_db("shared")
    );
    for record in [a, b] {
        assert_eq!(record.unwrap().unwrap().id.as_str(), "k");
    }
    assert!(auth.pending_reads.lock().is_empty());
    // The MVCC snapshot includes the local overlay. Neither the ordinary
    // checkout group nor a later request may reuse that snapshot.
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let mut first = Box::pin(auth.authenticate_with_mvcc_reconcile("shared", "a", 1));
    let mut second = Box::pin(auth.authenticate_with_mvcc_reconcile("shared", "b", 2));
    let mut ordinary = Box::pin(auth.load_key_by_hash_from_db("shared"));
    {
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 1);
        assert!(ordinary.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 2);
    }
    drop(busy);
    let (a, b, c) = tokio::join!(first, second, ordinary);
    for record in [a, b, c] {
        assert_eq!(record.unwrap().unwrap().id.as_str(), "k");
    }
    assert!(auth.pending_snapshots.lock().is_empty());
    pg.pool
        .get()
        .await
        .unwrap()
        .execute("UPDATE api_keys SET key_hash=NULL WHERE id='k'", &[])
        .await
        .unwrap();
    assert!(
        auth.load_key_by_hash_from_db("shared")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        auth.authenticate_with_mvcc_reconcile("shared", "b", 3)
            .await
            .unwrap()
            .is_none()
    );
    pg.cleanup().await;
}

#[tokio::test]
async fn pool_wait_during_reconcile_does_not_block_overlay_retirement() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    {
        let lookup = auth.authenticate_with_mvcc_reconcile("missing", "test", 0);
        tokio::pin!(lookup);
        // Drive exactly one poll. No timing assumptions or background tasks.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(lookup.as_mut(), &mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 1);
        assert!(auth.quota_consistency_lock.try_write().is_ok());
    }
    drop(busy);
    pg.cleanup().await;
}

#[tokio::test]
async fn legacy_null_status_allows_reservation_with_remaining_quota() {
    let Some(pg) = fixture().await else { return };
    let db = pg.pool.get().await.unwrap();
    db.execute("UPDATE api_keys SET status=NULL WHERE id='k'", &[])
        .await
        .unwrap();
    let hold = store(&pg)
        .reserve_request_quota("k", "legacy")
        .await
        .unwrap()
        .expect("legacy key has one request left");
    assert!(live_op(&pg).await.is_some());
    drop(hold);
    released(&pg).await;
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn parallel_last_unit_refund_late_replay_and_exactly_one_charge() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let b = store(&pg);
    // Same caller-supplied ID is deliberately reused. Only the server op owns the hold.
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..32 {
        let store = if i % 2 == 0 { a.clone() } else { b.clone() };
        tasks.spawn(async move {
            // Half the contenders observed an empty hint before anyone committed.
            // The later PG lock must still serialize both paths.
            if i % 2 == 0 {
                store
                    .reserve_after_admission("k", "same-id", true)
                    .await
                    .unwrap()
            } else {
                store.reserve_request_quota("k", "same-id").await.unwrap()
            }
        });
    }
    let mut winners = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Some(handle) = result.unwrap() {
            winners.push(handle);
        }
    }
    assert_eq!(winners.len(), 1);
    let old = live_op(&pg).await.unwrap();
    drop(winners);
    released(&pg).await;

    let current = b
        .reserve_request_quota("k", "same-id")
        .await
        .unwrap()
        .unwrap();
    let op = live_op(&pg).await.unwrap();
    assert_ne!(op, old);
    let now = now_iso();
    let replay = [operation(&old)];
    assert!(
        a.commit_billing_ops_to_db(&replay, &now, false)
            .await
            .unwrap()
            .is_empty()
    );
    let mut wrong = operation(&op);
    wrong.1.key_id = "other".into();
    assert!(
        a.commit_billing_ops_to_db(&[wrong], &now, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(live_op(&pg).await, Some(op.clone()));

    let db = pg.pool.get().await.unwrap();
    db.batch_execute("ALTER TABLE api_keys ADD CONSTRAINT fail_charge CHECK (requests=0)")
        .await
        .unwrap();
    let batch = [operation(&op), operation(&op)];
    assert!(
        a.commit_billing_ops_to_db(&batch, &now, true)
            .await
            .is_err()
    );
    assert_eq!(live_op(&pg).await, Some(op));
    db.batch_execute("ALTER TABLE api_keys DROP CONSTRAINT fail_charge")
        .await
        .unwrap();
    let (x, y) = tokio::join!(
        a.commit_billing_ops_to_db(&batch, &now, false),
        b.commit_billing_ops_to_db(&batch, &now, true)
    );
    assert_eq!(x.unwrap().len() + y.unwrap().len(), 1);
    assert!(live_op(&pg).await.is_none());
    drop(current);
    assert!(
        a.reserve_request_quota("k", "third")
            .await
            .unwrap()
            .is_none()
    );
    let row = db
        .query_one(
            "SELECT requests,quota_requests_used,tokens_in,tokens_out,quota_used,status,
        (SELECT count(*) FROM billing_applied_ops) FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2),
            row.get::<_, i64>(3)
        ),
        (1, 1, 21, 8)
    );
    assert_eq!(row.get::<_, f64>(4), 0.25);
    assert_eq!(row.get::<_, &str>(5), "quota_exhausted");
    assert_eq!(row.get::<_, i64>(6), 1);
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn unlimited_key_admits_100_during_slow_commits() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    // A deferred trigger stalls COMMIT while the transaction still holds its
    // locks. Serial admission needs at least 6s, seven pool slots need ~0.9s.
    db.batch_execute(
        "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
         UPDATE api_keys SET quota_requests=0 WHERE id='k';
         CREATE FUNCTION slow_hold_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_sleep(0.06); RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER slow_hold AFTER INSERT ON request_quota_holds
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_hold_commit()",
    )
    .await
    .unwrap();

    let mut tasks = tokio::task::JoinSet::new();
    let start = Arc::new(tokio::sync::Barrier::new(100));
    for i in 0..100 {
        let auth = auth.clone();
        let start = start.clone();
        tasks.spawn(async move {
            let id = i.to_string();
            start.wait().await;
            auth.reserve_for_dispatch("k", &id, &id, true)
                .await
                .unwrap()
                .unwrap()
        });
    }
    let started = Instant::now();
    let holds = tokio::time::timeout(Duration::from_secs(4), tasks.join_all())
        .await
        .expect("unlimited reservations serialized across slow commits");
    let admission_time = started.elapsed();
    let row = db
        .query_one(
            "SELECT count(DISTINCT request_id) FROM request_quota_holds WHERE api_key_id='k'
             AND prepare_until IS NULL AND dispatch_intent_at IS NOT NULL
             AND scheduler_request_id=request_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 100);

    let mut charges = tokio::task::JoinSet::new();
    for hold in holds {
        charges.spawn(async move {
            hold.record_billing_delta(BillingDelta {
                api_key_id: "k".into(),
                requests: 1,
                tokens_in: 7,
                ..Default::default()
            })
            .await
            .unwrap();
        });
    }
    charges.join_all().await;
    let row = db
        .query_one(
            "SELECT quota_requests_used, tokens_in, (SELECT count(*) FROM request_quota_holds),
                (SELECT count(*) FROM billing_applied_ops),
                (SELECT count(DISTINCT xmin::text) FROM billing_applied_ops)
             FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 100);
    assert_eq!(row.get::<_, i64>(1), 700);
    assert_eq!(row.get::<_, i64>(2), 0);
    assert_eq!(row.get::<_, i64>(3), 100);
    let batches = row.get::<_, i64>(4);
    eprintln!("100 admissions in {admission_time:?}, {batches} billing batches");
    assert!(batches < 100);
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn hot_key_waiters_leave_pool_room_and_cancel_without_charging() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let mut db = pg.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.query_one("SELECT id FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    let mut hot = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let a = a.clone();
        hot.spawn(async move { a.reserve_request_quota("k", "hot").await });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while pg.pool.status().size < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let other = tokio::time::timeout(
        Duration::from_secs(1),
        a.reserve_request_quota("other", "cold"),
    )
    .await
    .expect("unrelated key must not wait behind the hot row")
    .unwrap()
    .unwrap();
    assert!(pg.pool.status().size <= 4);
    hot.shutdown().await;
    drop(other);
    tx.commit().await.unwrap();
    db.query_one("SELECT id FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    released(&pg).await;
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn cancel_during_pg_admission_does_not_orphan_the_hold() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let mut db = pg.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.query_one("SELECT id FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    let task = tokio::spawn(async move { a.reserve_request_quota("k", "cancel").await });
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks l WHERE NOT granted
                   AND pg_backend_pid()=ANY(pg_blocking_pids(l.pid)))";
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tx.query_one(waiting, &[]).await.unwrap().get::<_, bool>(0) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.is_err());
    tx.commit().await.unwrap();
    // A second key lock queues behind the detached transaction before checking cleanup.
    db.query_one("SELECT id FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    released(&pg).await;
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn state_redis_only_rejects_and_pg_still_guards_after_expiry() {
    let Ok(redis_url) = std::env::var("VM2API_TEST_REDIS_URL") else {
        return;
    };
    let Some(pg) = fixture().await else { return };
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url),
            redis_state_url: std::env::var("VM2API_TEST_REDIS_STATE_URL").ok(),
            key_prefix: format!("hold:{}:", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        })
        .await,
    );
    let a = GatewayAuthStore::new(pg.db(), cache.clone(), AuthStoreConfig::default());
    let b = store(&pg);
    let first = a.reserve_request_quota("k", "a").await.unwrap().unwrap();
    assert!(a.reserve_request_quota("k", "b").await.unwrap().is_none());
    let marker = cache.redis_key("quota:requests:full:k");
    let mut conn = cache.state_redis_connection().unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&marker)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!((1..=250).contains(&ttl));
    assert!(
        a.reserve_after_admission("k", "stale-clear", true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        b.reserve_request_quota("k", "redisless")
            .await
            .unwrap()
            .is_none()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        a.reserve_request_quota("k", "expired")
            .await
            .unwrap()
            .is_none()
    );
    drop(first);
    released(&pg).await;
    let next = b
        .reserve_request_quota("k", "after-release")
        .await
        .unwrap()
        .unwrap();
    drop(next);
    released(&pg).await;
    pg.cleanup().await;
}
