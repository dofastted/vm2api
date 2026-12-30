use super::*;
use crate::{GatewayCacheConfig, db::test_pg::IsolatedPgSchema};

#[path = "quota_faults.rs"]
mod faults;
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
    db.batch_execute(include_str!(
        "../../../../../../migrations/067_request_commit_order.sql"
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
async fn reservation_does_not_wait_for_foreign_key_readers() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut db = pg.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.query_one("SELECT id FROM api_keys WHERE id='k' FOR KEY SHARE", &[])
        .await
        .unwrap();
    let (hold, checkout) = tokio::time::timeout(
        Duration::from_secs(1),
        auth.prepare_request("k", "shared", true),
    )
    .await
    .expect("a foreign key reader must not stall a reservation")
    .unwrap()
    .unwrap();
    assert!(
        store(&pg)
            .prepare_request("k", "second", true)
            .await
            .unwrap()
            .is_none()
    );
    tx.commit().await.unwrap();
    drop((hold, checkout, db));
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
        assert!(crate::db::test_pg::is_loopback(&url) && url.contains("search_path%3Dt_reqhold_"));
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
    assert!(crate::db::test_pg::is_loopback(&pg.url));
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
        // Refunds run independently. An intermediate sample may contain
        // several rows from the same committed batch.
        while pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM request_quota_holds WHERE api_key_id='k')",
                &[],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        {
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

#[test]
fn snapshot_delta_excludes_removed_and_only_queries_added_ids() {
    let (applied, missing) = reconcile_op_ids(
        &["a".into(), "c".into(), "d".into()],
        &["b".into(), "c".into(), "d".into(), "e".into()],
        vec!["a".into(), "d".into()],
    );
    assert_eq!(applied, ["d"]);
    assert_eq!(missing, ["b", "e"]);
}

#[tokio::test]
async fn cached_key_reads_pick_up_policy_columns_after_migration() {
    let Some(pg) = fixture().await else { return };
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
         UPDATE api_keys SET key_hash='projection' WHERE id='k'",
    )
    .await
    .unwrap();
    let lookups = [("k", true), ("projection", false)];
    for (lookup, by_id) in lookups {
        let old = load_api_key_pg_with_client(&db, lookup, by_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.tier_policy.unwrap()["device_id_trust"], "trusted");
    }
    // An existing NULL is malformed, unlike a missing legacy column.
    db.batch_execute(
        "ALTER TABLE api_keys ADD COLUMN device_id_trust text DEFAULT 'untrusted',
         ADD COLUMN key_mode text, ADD COLUMN image_billing jsonb,
         ADD COLUMN access_mode text, ADD COLUMN platforms jsonb",
    )
    .await
    .unwrap();
    for (lookup, by_id) in lookups {
        assert!(matches!(
            load_api_key_pg_with_client(&db, lookup, by_id).await,
            Err(StoreError::Database(message)) if message == "Invalid API key capability policy"
        ));
    }
    db.batch_execute("UPDATE api_keys SET key_mode='standard' WHERE id='k'")
        .await
        .unwrap();
    for (lookup, by_id) in lookups {
        let current = load_api_key_pg_with_client(&db, lookup, by_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.tier_policy.unwrap()["device_id_trust"], "untrusted");
    }
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn auth_binding_profile_join_never_grants_fallback_candidates() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
        ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
        ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
        CREATE TABLE api_key_pool_bindings(api_key_id text,pool_id text,is_default integer);
        CREATE TABLE scheduler_pools(id text PRIMARY KEY,jev_profile text);
        INSERT INTO scheduler_pools VALUES ('a','enforce'),('b','downgrade_only'),('legacy','bypass_trusted');
        UPDATE api_keys SET vm_pool_id='legacy',key_hash='joined' WHERE id='k';
        INSERT INTO api_key_pool_bindings VALUES ('k','a',0),('k','b',1),('k','z',0)").await.unwrap();
    let rec = auth
        .load_key_by_hash_from_db("joined")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rec.allowed_pool_ids
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        ["b", "a", "z"]
    );
    let policy = rec.tier_policy.unwrap();
    assert_eq!(policy["jev_profile"], "downgrade_only");
    assert_eq!(
        policy["pool_jev_profiles"],
        serde_json::json!({"a":"enforce","b":"downgrade_only"})
    );
    db.execute(
        "DELETE FROM api_key_pool_bindings WHERE api_key_id='k'",
        &[],
    )
    .await
    .unwrap();
    let legacy = auth.load_key_by_id_from_db("k").await.unwrap().unwrap();
    assert_eq!(legacy.allowed_pool_ids.len(), 1);
    assert_eq!(legacy.allowed_pool_ids[0].as_str(), "legacy");
    assert_eq!(legacy.tier_policy.unwrap()["jev_profile"], "bypass_trusted");
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn scoped_key_read_preserves_bindings_under_concurrent_settlement() {
    let Some(pg) = fixture().await else { return };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: format!("s201-race-{}:", uuid::Uuid::new_v4().simple()),
            redis_url: redis_url.clone(),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth = GatewayAuthStore::new(pg.db(), cache.clone(), AuthStoreConfig::default());
    let scoped_raw = "sk-scoped-concurrent-settlement";
    let image_raw = "sk-image-concurrent-settlement";
    let scoped_hash = auth.hash_api_key(scoped_raw);
    let image_hash = auth.hash_api_key(image_raw);
    {
        let db = pg.pool.get().await.unwrap();
        db.batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
             ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
             ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text,
             ADD COLUMN device_id_trust text DEFAULT 'trusted',
             ADD COLUMN key_mode text DEFAULT 'standard',
             ADD COLUMN image_billing jsonb,
             ADD COLUMN access_mode text,
             ADD COLUMN platforms jsonb;
             CREATE TABLE api_key_pool_bindings(api_key_id text, pool_id text, is_default integer);
             CREATE TABLE scheduler_pools(id text PRIMARY KEY, jev_profile text);
             INSERT INTO scheduler_pools VALUES ('pool-custom', 'enforce');",
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO api_keys (id, key, key_hash, status, category, group_type, key_mode, access_mode, platforms, pool_binding_mode, default_pool_id, quota, quota_used, requests)
             VALUES ('k-scoped', 'hmac:' || $1, 'scope:' || $1, 'active', 'oauth', 'all', 'standard', 'scoped', '[]'::jsonb, 'strict_pool', 'pool-custom', 100.0, 0.0, 0),
                    ('k-image', 'hmac:' || $2, $2, 'active', 'oauth', 'all', 'image_only', NULL, NULL, 'strict_pool', 'pool-custom', 100.0, 0.0, 0)",
            &[&scoped_hash, &image_hash],
        )
        .await
        .unwrap();
        db.execute(
            "UPDATE api_keys SET allowed_models = '[\"gpt-image-2.6-flare\"]', image_billing = '{\"mode\":\"actual\"}'::jsonb WHERE id = 'k-image'",
            &[],
        )
        .await
        .unwrap();
        db.batch_execute(
            "INSERT INTO api_key_pool_bindings VALUES ('k-scoped', 'pool-custom', 1), ('k-image', 'pool-custom', 1);",
        )
        .await
        .unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = Vec::new();
    for key_id in ["k-scoped", "k-image"] {
        let pool = pg.pool.clone();
        let stop = Arc::clone(&stop);
        writers.push(tokio::spawn(async move {
            let db = pool.get().await.unwrap();
            let stmt = db
                .prepare_cached(
                    "UPDATE api_keys SET quota_used = quota_used + 0.001, requests = requests + 1 WHERE id = $1",
                )
                .await
                .unwrap();
            while !stop.load(Ordering::Relaxed) {
                db.execute(&stmt, &[&key_id]).await.unwrap();
            }
        }));
    }

    let cache_key = format!("{APIKEY_AUTH_PREFIX}{scoped_hash}");
    for iter in 0..250usize {
        cache.delete_l1(&cache_key);
        if redis_url.is_some() {
            let _ = cache
                .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                .await;
        }
        let rec = auth
            .authenticate_api_key(scoped_raw)
            .await
            .unwrap_or_else(|e| panic!("iter {iter}: scoped auth failed: {e}"))
            .expect("scoped key must exist");
        assert_eq!(
            rec.allowed_pool_ids
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["pool-custom"],
            "iter {iter}: authenticate_api_key lost allowed_pool_ids under concurrent settlement"
        );
        assert_eq!(
            rec.policy_str("default_pool_id"),
            Some("pool-custom"),
            "iter {iter}: authenticate_api_key lost default_pool_id"
        );
        let policy = rec.tier_policy.as_ref().unwrap();
        assert_eq!(
            policy["jev_profile"], "enforce",
            "iter {iter}: authenticate_api_key lost default jev_profile"
        );
        assert_eq!(
            policy["pool_jev_profiles"]["pool-custom"], "enforce",
            "iter {iter}: authenticate_api_key lost pool_jev_profiles"
        );

        let refreshed = crate::auth::pg::refresh_api_keys_pg(&pg.pool, &["k-scoped".into()]).await;
        assert!(
            refreshed.refresh_failed_ids.is_empty(),
            "iter {iter}: refresh failed: {:?}",
            refreshed.refresh_failed_ids
        );
        let r_rec = &refreshed.refreshed[0];
        assert_eq!(
            r_rec
                .allowed_pool_ids
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["pool-custom"],
            "iter {iter}: refresh_api_keys_pg lost allowed_pool_ids under concurrent settlement"
        );

        let img_rec = load_api_key_pg(&pg.pool, "k-image", true)
            .await
            .unwrap_or_else(|e| {
                panic!("iter {iter}: image_only read failed under concurrent settlement: {e}")
            })
            .expect("image key must exist");
        assert_eq!(
            img_rec
                .allowed_pool_ids
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["pool-custom"],
            "iter {iter}: image_only read lost allowed_pool_ids"
        );
    }

    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.await.unwrap();
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn legacy_key_scope_migration_read_never_widens_across_snapshots() {
    let Some(pg) = fixture().await else { return };
    let hash = "legacy-widen-hash";
    {
        let db = pg.pool.get().await.unwrap();
        db.batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
             ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
             ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text,
             ADD COLUMN device_id_trust text DEFAULT 'trusted',
             ADD COLUMN key_mode text DEFAULT 'standard',
             ADD COLUMN image_billing jsonb,
             ADD COLUMN access_mode text,
             ADD COLUMN platforms jsonb;
             CREATE TABLE api_key_pool_bindings(api_key_id text, pool_id text, is_default integer);
             CREATE TABLE scheduler_pools(id text PRIMARY KEY, jev_profile text);
             INSERT INTO scheduler_pools VALUES ('pool-a', 'enforce');",
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO api_keys (id, key, key_hash, status, category, group_type, key_mode, access_mode, platforms, pool_binding_mode, default_pool_id)
             VALUES ('k-widen', 'hmac:' || $1, $1, 'active', 'oauth', 'all', 'standard', NULL, NULL, 'legacy_scope', NULL)",
            &[&hash],
        )
        .await
        .unwrap();
        db.batch_execute("INSERT INTO api_key_pool_bindings VALUES ('k-widen', 'pool-a', 0);")
            .await
            .unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let writer_pool = pg.pool.clone();
    let writer_stop = Arc::clone(&stop);
    let writer = tokio::spawn(async move {
        let mut db = writer_pool.get().await.unwrap();
        let mut to_scoped = true;
        while !writer_stop.load(Ordering::Relaxed) {
            let tx = db.transaction().await.unwrap();
            if to_scoped {
                tx.execute(
                    "UPDATE api_keys SET access_mode='scoped', platforms='[\"anthropic\"]'::jsonb, pool_binding_mode='strict_pool', key_hash='scope:' || $1 WHERE id='k-widen'",
                    &[&hash],
                )
                .await
                .unwrap();
                tx.execute(
                    "DELETE FROM api_key_pool_bindings WHERE api_key_id='k-widen'",
                    &[],
                )
                .await
                .unwrap();
            } else {
                tx.execute(
                    "UPDATE api_keys SET access_mode=NULL, platforms=NULL, pool_binding_mode='legacy_scope', key_hash=$1 WHERE id='k-widen'",
                    &[&hash],
                )
                .await
                .unwrap();
                tx.execute(
                    "INSERT INTO api_key_pool_bindings VALUES ('k-widen', 'pool-a', 0)",
                    &[],
                )
                .await
                .unwrap();
            }
            tx.commit().await.unwrap();
            to_scoped = !to_scoped;
        }
    });

    let db = pg.pool.get().await.unwrap();
    for iter in 0..400usize {
        let rec = load_api_key_pg_with_client(&db, hash, false)
            .await
            .unwrap_or_else(|e| panic!("iter {iter}: atomic read failed: {e}"))
            .expect("key must exist");
        let mode = rec.policy_str("access_mode");
        let pools: Vec<&str> = rec.allowed_pool_ids.iter().map(|p| p.as_str()).collect();
        match mode {
            None => assert_eq!(
                pools,
                ["pool-a"],
                "iter {iter}: PRIVILEGE WIDENING! legacy key read saw empty allowed_pool_ids from post-migration snapshot"
            ),
            Some("scoped") => assert!(
                pools.is_empty(),
                "iter {iter}: torn snapshot! scoped key read saw pre-migration binding {pools:?}"
            ),
            other => panic!("iter {iter}: unexpected access_mode {other:?}"),
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer.await.unwrap();
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn upgrade_rejects_stale_v3_corrupted_scoped_cache_in_redis_and_l1() {
    let Some(pg) = fixture().await else { return };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: format!("s201-v3-{}:", uuid::Uuid::new_v4().simple()),
            redis_url: redis_url.clone(),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth = GatewayAuthStore::new(pg.db(), cache.clone(), AuthStoreConfig::default());
    let raw = "sk-scoped-v3-stale-upgrade";
    let hash = auth.hash_api_key(raw);
    {
        let db = pg.pool.get().await.unwrap();
        db.batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
             ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
             ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text,
             ADD COLUMN device_id_trust text DEFAULT 'trusted',
             ADD COLUMN key_mode text DEFAULT 'standard',
             ADD COLUMN image_billing jsonb,
             ADD COLUMN access_mode text,
             ADD COLUMN platforms jsonb;
             CREATE TABLE api_key_pool_bindings(api_key_id text, pool_id text, is_default integer);
             CREATE TABLE scheduler_pools(id text PRIMARY KEY, jev_profile text);
             INSERT INTO scheduler_pools VALUES ('pool-custom', 'enforce');",
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO api_keys (id, key, key_hash, status, category, group_type, key_mode, access_mode, platforms, pool_binding_mode, default_pool_id)
             VALUES ('k-v3-stale', 'hmac:' || $1, 'scope:' || $1, 'active', 'oauth', 'all', 'standard', 'scoped', '[]'::jsonb, 'strict_pool', 'pool-custom')",
            &[&hash],
        )
        .await
        .unwrap();
        db.batch_execute(
            "INSERT INTO api_key_pool_bindings VALUES ('k-v3-stale', 'pool-custom', 1);",
        )
        .await
        .unwrap();
    }

    // Seed a pre-upgrade v3 corrupted record (empty allowed_pool_ids, null default_pool_id)
    // into L1 + Redis L2 without manual flush.
    let mut corrupted = load_api_key_pg(&pg.pool, "k-v3-stale", true)
        .await
        .unwrap()
        .unwrap();
    corrupted.allowed_pool_ids.clear();
    if let Some(obj) = corrupted
        .tier_policy
        .as_mut()
        .and_then(|v| v.as_object_mut())
    {
        obj.insert("default_pool_id".into(), serde_json::Value::Null);
        obj.insert("jev_profile".into(), serde_json::Value::Null);
        obj.insert("pool_jev_profiles".into(), serde_json::json!({}));
    }
    let stale_v3 = serde_json::json!({"v": 3, "data": corrupted});
    let cache_key = format!("{APIKEY_AUTH_PREFIX}{hash}");
    cache
        .set(
            &cache_key,
            &stale_v3,
            Duration::from_secs(60),
            Duration::from_secs(300),
            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
        )
        .await;

    // 1. Stale v3 in L1 must be rejected and self-healed from PG into v4.
    let healed_from_l1 = auth.authenticate_api_key(raw).await.unwrap().unwrap();
    assert_eq!(
        healed_from_l1
            .allowed_pool_ids
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        ["pool-custom"]
    );
    assert_eq!(
        healed_from_l1.policy_str("default_pool_id"),
        Some("pool-custom")
    );
    let l1_after =
        serde_json::from_str::<serde_json::Value>(&cache.get_l1_raw(&cache_key).unwrap()).unwrap();
    assert_eq!(l1_after["v"], 4);

    // 2. Stale v3 in Redis L2 only (L1 empty) must also be rejected, invalidated, and rewritten as v4.
    if redis_url.is_some() {
        cache
            .set(
                &cache_key,
                &stale_v3,
                Duration::from_secs(60),
                Duration::from_secs(300),
                &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
            )
            .await;
        cache.delete_l1(&cache_key);
        let healed_from_l2 = auth.authenticate_api_key(raw).await.unwrap().unwrap();
        assert_eq!(
            healed_from_l2
                .allowed_pool_ids
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["pool-custom"]
        );
        assert_eq!(
            healed_from_l2.policy_str("default_pool_id"),
            Some("pool-custom")
        );
        assert_eq!(
            healed_from_l2.tier_policy.as_ref().unwrap()["jev_profile"],
            "enforce"
        );
        cache.delete_l1(&cache_key);
        let l2_hits_before = cache.l2_hit_count();
        let l2_hit = auth.authenticate_api_key(raw).await.unwrap().unwrap();
        assert_eq!(cache.l2_hit_count(), l2_hits_before + 1);
        assert_eq!(
            l2_hit
                .allowed_pool_ids
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            ["pool-custom"]
        );
    }

    pg.cleanup().await;
}

#[tokio::test]
async fn mvcc_pipeline_rechecks_rotated_key_and_applied_ids() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
         UPDATE api_keys SET key_hash='shared' WHERE id='k'",
    )
    .await
    .unwrap();
    ensure_billing_ops_table_pg(&db, &auth.billing_ops_table_ready)
        .await
        .unwrap();
    for id in ["k", "other"] {
        assert!(auth.stage_billing_overlay(&BillingDelta {
            api_key_id: id.into(),
            requests: 1,
            ..Default::default()
        }));
        let op = auth
            .pending_overlay
            .get(id)
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        db.execute(
            "INSERT INTO billing_applied_ops VALUES ($1,$2,'now')",
            &[&op, &id],
        )
        .await
        .unwrap();
    }
    auth.handed_off_keys
        .insert("k".into(), Some("shared".into()));
    for expected in ["k", "other"] {
        if expected == "other" {
            db.batch_execute(
                "UPDATE api_keys SET key_hash=NULL WHERE id='k';
                              UPDATE api_keys SET key_hash='shared' WHERE id='other'",
            )
            .await
            .unwrap();
        }
        let mut reader = pg.pool.get().await.unwrap();
        let tx = reader
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .unwrap();
        let (record, applied) = auth
            .load_key_by_hash_with_applied_ops(tx, "shared")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.id.as_str(), expected);
        assert_eq!(
            applied,
            auth.pending_overlay
                .get(expected)
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        );
    }
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn same_hash_after_select_queues_one_new_snapshot_even_on_leader_cancel() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let Checkout::Query(Some(first)) =
        join_checkout(&auth.pending_reads, "late", auth.auth_wait_budget())
            .await
            .unwrap()
    else {
        panic!("first reader must own checkout")
    };
    let (client, turn, _) = auth.checkout_auth(Some(&first), None).await.unwrap();
    let sender = first.seal();
    let mut batch = Vec::new();
    for _ in 0..12 {
        batch.push(Box::pin(auth.load_key_by_hash_from_db("late")));
    }
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for call in &mut batch {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(pg.pool.status().available, 0);
        assert_eq!(pg.pool.status().size, 1);
        assert_eq!(sender.receiver_count(), 0);
        for _ in 0..2 {
            drop(batch.remove(0));
            for call in &mut batch {
                assert!(call.as_mut().poll(&mut cx).is_pending());
            }
        }
        assert_eq!(auth.pending_reads.lock()["late"].owners, 2);
        assert_eq!(pg.pool.status().size, 1);
    }
    client
        .batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
         ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
         ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
         UPDATE api_keys SET key_hash='late' WHERE id='k'",
        )
        .await
        .unwrap();
    drop(client);
    drop(turn);
    drop(first);
    for call in batch {
        let key = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(key.id.as_str(), "k");
    }
    assert!(auth.pending_reads.lock().is_empty());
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
async fn receipt_wakes_exact_peer_while_cache_refresh_is_blocked() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'", &[])
        .await
        .unwrap();
    let leader = auth
        .reserve_request_quota("k", "same")
        .await
        .unwrap()
        .unwrap();
    let peer = auth
        .reserve_request_quota("k", "same")
        .await
        .unwrap()
        .unwrap();
    let delta = || BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        ..Default::default()
    };
    assert!(leader.stage_billing_overlay(&delta()));
    assert!(peer.stage_billing_overlay(&delta()));
    let cache = auth.post_commit_cache_lock.lock().await;
    let task =
        tokio::spawn(async move { leader.record_billing_delta_with_stage(delta(), true).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while auth.pending_local_dirty_count() != 0 {
            tokio::task::yield_now().await;
        }
        peer.record_billing_delta_with_stage(delta(), true)
            .await
            .unwrap();
    })
    .await
    .expect("exact PG receipt must not wait for a cache refresh");
    assert!(!task.is_finished());
    assert_eq!(
        db.query_one("SELECT requests FROM api_keys WHERE id='k'", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        2
    );
    drop(cache);
    task.await.unwrap().unwrap();
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn partial_group_commits_in_one_turn_without_increasing_quota() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=11 WHERE id='k'", &[])
        .await
        .unwrap();
    let ids: Vec<_> = (0..13).map(|i| format!("schedule-{i}")).collect();
    let mut calls: Vec<_> = ids
        .iter()
        .map(|id| Box::pin(auth.reserve_for_dispatch("k", "same", id, true)))
        .collect();
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for f in &mut calls {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
    }
    drop(busy.pop());
    let mut held = Vec::new();
    for (index, call) in calls.into_iter().enumerate() {
        let item = call.await.unwrap();
        assert_eq!(item.is_some(), index < 11);
        held.push(item);
    }
    let row=busy[0].query_one("SELECT count(*), count(DISTINCT xmin::text),count(DISTINCT scheduler_request_id) FROM request_quota_holds",&[]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (11, 1, 11)
    );
    drop((busy, held));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn dispatch_batch_recovers_exact_intents_without_replaying_writes() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.execute("UPDATE api_keys SET quota_requests=3 WHERE id='k'", &[])
        .await
        .unwrap();
    // The isolated fault proxy also runs this test, cutting the connection
    // after PG acknowledges the transaction containing UPDATE 3.
    let (a, b, c, d) = tokio::join!(biased;
        auth.reserve_for_dispatch("k","same","sa",true),
        auth.reserve_for_dispatch("k","same","sb",true),
        auth.reserve_for_dispatch("k","same","sc",true),
        auth.reserve_for_dispatch("k","same","sd",true));
    let held = [
        a.unwrap().unwrap(),
        b.unwrap().unwrap(),
        c.unwrap().unwrap(),
    ];
    assert!(d.unwrap().is_none());
    let row = db
        .query_one(
            "SELECT array_agg(scheduler_request_id ORDER BY scheduler_request_id),
        count(DISTINCT xmin::text),count(DISTINCT op_id),count(dispatch_intent_at)
        FROM request_quota_holds",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), ["sa", "sb", "sc"]);
    assert_eq!(
        (
            row.get::<_, i64>(1),
            row.get::<_, i64>(2),
            row.get::<_, i64>(3)
        ),
        (1, 3, 3)
    );
    drop((held, db));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn hot_writer_drains_one_more_batch_without_polling_or_overdraft() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=63 WHERE id='k'", &[])
        .await
        .unwrap();
    let ids: Vec<_> = (0..65).map(|i| format!("continued-{i}")).collect();
    let mut calls: Vec<_> = ids
        .iter()
        .map(|id| Box::pin(auth.reserve_for_dispatch("k", "same", id, true)))
        .collect();
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for f in &mut calls {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
    }
    // Cancel one registered follower. The remaining 64 still form two full
    // batches. Only the first leader will be polled until both have committed.
    drop(calls.remove(40));
    drop(busy.pop());
    let leader = calls.remove(0).await.unwrap().unwrap();
    let last = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = busy[0].query_one("SELECT count(*),count(DISTINCT xmin::text),count(DISTINCT scheduler_request_id),
              count(*) FILTER(WHERE scheduler_request_id='continued-40')
              FROM request_quota_holds WHERE scheduler_request_id IS NOT NULL", &[]).await.unwrap();
            if row.get::<_,i64>(0) >= 63 {break row;}
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert_eq!(
        (
            last.get::<_, i64>(0),
            last.get::<_, i64>(1),
            last.get::<_, i64>(2),
            last.get::<_, i64>(3)
        ),
        (63, 2, 63, 0)
    );
    let mut held = vec![leader];
    for call in calls {
        if let Some(hold) = call.await.unwrap() {
            held.push(hold);
        }
    }
    assert_eq!(held.len(), 63);
    drop((held, busy));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn drain_yields_a_contended_client_then_finishes_without_polling_callers() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    // Another key owns the resident seat, so this writer has to yield.
    let seat = auth.reservation_lanes.resident_seat();
    let _resident = seat.try_lock().unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=65 WHERE id='k'", &[])
        .await
        .unwrap();
    let ids: Vec<_> = (0..65).map(|i| format!("drained-{i}")).collect();
    let mut calls: Vec<_> = ids
        .iter()
        .map(|id| Box::pin(auth.reserve_for_dispatch("k", "same", id, true)))
        .collect();
    let mut other = Box::pin(pg.pool.get());
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for f in &mut calls {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        assert!(other.as_mut().poll(&mut cx).is_pending());
    }
    let armed = "SELECT count(*),count(DISTINCT xmin::text) FROM request_quota_holds
                 WHERE scheduler_request_id IS NOT NULL";
    drop(busy.pop());
    let leader = calls.remove(0).await.unwrap().unwrap();
    // Two full batches, then the unrelated waiter owns the only free client.
    let client = tokio::time::timeout(Duration::from_secs(3), other)
        .await
        .unwrap()
        .unwrap();
    let row = busy[0].query_one(armed, &[]).await.unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (64, 2));
    drop(client);
    // The final caller hasn't been polled since it queued. Its batch of one
    // must still reserve and arm in two separate transactions.
    let row = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = busy[0].query_one(armed, &[]).await.unwrap();
            if row.get::<_, i64>(0) == 65 {
                break row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row.get::<_, i64>(1), 3);
    let mut held = vec![leader];
    for call in calls {
        held.push(call.await.unwrap().unwrap());
    }
    assert_eq!(held.len(), 65);
    drop((held, busy));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn resident_writer_finishes_its_backlog_on_one_contended_client() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=64 WHERE id='k'", &[])
        .await
        .unwrap();
    let ids: Vec<_> = (0..65).map(|i| format!("resident-{i}")).collect();
    let mut calls: Vec<_> = ids
        .iter()
        .map(|id| Box::pin(auth.reserve_for_dispatch("k", "same", id, true)))
        .collect();
    let mut other = Box::pin(pg.pool.get());
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for f in &mut calls {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        assert!(other.as_mut().poll(&mut cx).is_pending());
    }
    drop(busy.pop());
    let leader = calls.remove(0).await.unwrap().unwrap();
    // The unrelated waiter still gets the client, after a bounded run.
    let client = tokio::time::timeout(Duration::from_secs(3), other)
        .await
        .unwrap()
        .unwrap();
    // The last caller is answered while no client is free. Its batch already
    // ran on the resident client, and the hard quota refused it.
    let last = tokio::time::timeout(Duration::from_secs(1), calls.pop().unwrap())
        .await
        .expect("the third batch queued for the pool again")
        .unwrap();
    assert!(last.is_none());
    let row = client
        .query_one(
            "SELECT count(*),count(DISTINCT xmin::text),count(DISTINCT scheduler_request_id)
             FROM request_quota_holds WHERE dispatch_intent_at IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (64, 2, 64)
    );
    // The seat is free again for whichever key needs it next.
    assert!(auth.reservation_lanes.resident_seat().try_lock().is_ok());
    let mut held = vec![leader];
    for call in calls {
        held.push(call.await.unwrap().unwrap());
    }
    assert_eq!(held.len(), 64);
    drop((held, client, busy));
    released(&pg).await;
    pg.cleanup().await;
}

// Columns the key loader requires on top of the initial schema.
const LOADER_COLUMNS: &str =
    "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
     ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
     ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
     UPDATE api_keys SET key_hash='settled' WHERE id='k'";

async fn wait_for_pool_waiters(pg: &IsolatedPgSchema, count: usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while pg.pool.status().waiting < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn settlement_refreshes_its_key_without_a_second_pool_queue() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(LOADER_COLUMNS)
        .await
        .unwrap();
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let delta = BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        tokens_in: 42,
        ..Default::default()
    };
    assert!(held.stage_billing_overlay(&delta));
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let settling =
        tokio::spawn(async move { held.record_billing_delta_with_stage(delta, true).await });
    wait_for_pool_waiters(&pg, 1).await;
    let mut other = Box::pin(pg.pool.get());
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(other.as_mut().poll(&mut cx).is_pending());
    }
    drop(busy.pop());
    let client = tokio::time::timeout(Duration::from_secs(3), other)
        .await
        .unwrap()
        .unwrap();
    // The unrelated waiter keeps the only free client. The refreshed row is
    // the only source of this hash, so the read cannot have queued again.
    tokio::time::timeout(Duration::from_secs(1), async {
        while auth
            .handed_off_keys
            .get("k")
            .is_none_or(|hash| hash.value().as_deref() != Some("settled"))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("post-commit refresh queued for the pool again");
    // Without Redis the invalidation itself still needs one client for NOTIFY.
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), settling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let client = pg.pool.get().await.unwrap();
    assert!(auth.pending_overlay.get("k").is_none_or(|m| m.is_empty()));
    let snapshot = auth.key_snapshots.get("k").map(|r| r.key_hash.to_string());
    assert_eq!(snapshot.as_deref(), Some("settled"));
    let row = client
        .query_one(
            "SELECT requests,quota_requests_used,tokens_in,
             (SELECT count(*) FROM billing_applied_ops),
             (SELECT count(*) FROM request_quota_holds) FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (0..5).map(|i| row.get::<_, i64>(i)).collect::<Vec<_>>(),
        [1, 1, 42, 1, 0]
    );
    drop((client, busy));
    pg.cleanup().await;
}

#[tokio::test]
async fn settlement_never_holds_a_client_while_waiting_for_the_cache_lock() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(LOADER_COLUMNS)
        .await
        .unwrap();
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let delta = BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        tokens_in: 42,
        ..Default::default()
    };
    assert!(held.stage_billing_overlay(&delta));
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let cache_owner = auth.post_commit_cache_lock.lock().await;
    let settling =
        tokio::spawn(async move { held.record_billing_delta_with_stage(delta, true).await });
    wait_for_pool_waiters(&pg, 1).await;
    drop(busy.pop());
    // The bill commits, then the client comes back although the lock is held.
    let client = tokio::time::timeout(Duration::from_secs(3), pg.pool.get())
        .await
        .expect("settlement kept its client behind the cache lock")
        .unwrap();
    let billed: i64 = client
        .query_one("SELECT count(*) FROM billing_applied_ops", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(billed, 1);
    assert!(!settling.is_finished());
    drop((client, cache_owner));
    tokio::time::timeout(Duration::from_secs(3), settling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(auth.pending_overlay.get("k").is_none_or(|m| m.is_empty()));
    drop(busy);
    pg.cleanup().await;
}

#[tokio::test]
async fn committed_settlement_serves_a_snapshot_reader_only_without_a_writer() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let lane = auth.reservation_lanes.lane("k").unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let timeouts = pg.pool.timeouts();
    let mut earlier = Box::pin(pg.pool.get());
    let mut reader = Box::pin(lane.checkout_snapshot(&pg.pool, &timeouts));
    let mut writer = Box::pin(auth.prepare_request("k", "writer", true));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(earlier.as_mut().poll(&mut cx).is_pending());
    assert!(reader.as_mut().poll(&mut cx).is_pending());
    assert!(writer.as_mut().poll(&mut cx).is_pending());
    lane.offer_committed(busy.pop().unwrap());
    assert!(reader.as_mut().poll(&mut cx).is_pending());
    let (held, checkout) = tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // No writer is waiting now. The reader is next, ahead of the pool queue.
    lane.offer_committed(busy.pop().unwrap());
    let (client, donated) = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .unwrap()
        .unwrap();
    assert!(donated);
    assert!(earlier.as_mut().poll(&mut cx).is_pending());
    drop(client);
    let normal = tokio::time::timeout(Duration::from_secs(2), earlier)
        .await
        .unwrap()
        .unwrap();
    drop((normal, checkout, held, busy));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn committed_batch_arms_live_siblings_before_receipt_polling() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let mut probe = busy.pop().unwrap();
    probe
        .batch_execute(
            "UPDATE api_keys SET quota_requests=3 WHERE id='k';
        CREATE TABLE intent_audit(id text, prepare_xid text, intent_xid text);
        CREATE FUNCTION audit_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          INSERT INTO intent_audit VALUES (NEW.scheduler_request_id,OLD.xmin::text,NEW.xmin::text);
          RETURN NEW;
        END $$;
        CREATE TRIGGER log_dispatch AFTER UPDATE OF scheduler_request_id ON request_quota_holds
        FOR EACH ROW EXECUTE FUNCTION audit_dispatch()",
        )
        .await
        .unwrap();
    let tx = probe.transaction().await.unwrap();
    tx.query_one("SELECT id FROM api_keys WHERE id='k' FOR UPDATE", &[])
        .await
        .unwrap();
    let mut leader = Box::pin(auth.reserve_for_dispatch("k", "same", "leader", true));
    let mut cancelled = Box::pin(auth.reserve_for_dispatch("k", "same", "cancelled", true));
    let mut late = Box::pin(auth.reserve_for_dispatch("k", "same", "late", true));
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for f in [&mut leader, &mut cancelled, &mut late] {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
    }
    drop(busy.pop());
    let locked = async {
        while !tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l WHERE NOT granted
            AND pg_backend_pid()=ANY(pg_blocking_pids(l.pid)))",
                &[],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        _ = &mut leader => panic!("writer escaped the key lock"),
        result = tokio::time::timeout(Duration::from_secs(2),locked) => result.unwrap(),
    }
    drop(cancelled);
    tx.commit().await.unwrap();
    let first = leader.await.unwrap().unwrap();
    // The late sibling hasn't been polled since queuing. Verify both durable
    // transitions and retain any accidental intent even after a refund.
    let row = probe
        .query_one(
            "SELECT array_agg(id ORDER BY id), count(DISTINCT prepare_xid),
        count(DISTINCT intent_xid), bool_and(prepare_xid<>intent_xid) FROM intent_audit",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), ["late", "leader"]);
    assert_eq!(
        (
            row.get::<_, i64>(1),
            row.get::<_, i64>(2),
            row.get::<_, bool>(3)
        ),
        (1, 1, true)
    );
    let second = late.await.unwrap().unwrap();
    drop((busy, first, second, probe));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn snapshot_handoff_survives_cancel_and_does_not_relay_a_donation() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let lane = auth.reservation_lanes.lane("k").unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .batch_execute(
            "ALTER TABLE api_keys ADD COLUMN owner_id text, ADD COLUMN permission_tier text,
        ADD COLUMN default_pool_id text, ADD COLUMN pool_binding_mode text,
        ADD COLUMN allowed_endpoints text, ADD COLUMN allowed_gemini_envs text;
        UPDATE api_keys SET key_hash='rotated' WHERE id='other'",
        )
        .await
        .unwrap();
    auth.handed_off_keys
        .insert("k".into(), Some("rotated".into()));
    let mut earlier = Box::pin(pg.pool.get());
    let read =
        || Box::pin(auth.authenticate_with_mvcc_reconcile("rotated", "rotated", current_time_ms()));
    let mut cancelled = read();
    let mut live = read();
    let mut writer = Box::pin(auth.prepare_request("k", "waiting", true));
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(earlier.as_mut().poll(&mut cx).is_pending());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        assert!(live.as_mut().poll(&mut cx).is_pending());
        assert!(writer.as_mut().poll(&mut cx).is_pending());
    }
    lane.offer_intent(busy.pop().unwrap());
    let rec = tokio::time::timeout(Duration::from_secs(2), live)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(rec.id.as_str(), "other");
    let normal = tokio::time::timeout(Duration::from_secs(2), earlier)
        .await
        .unwrap()
        .unwrap();
    drop((writer, normal, busy));
    pg.cleanup().await;
}

#[tokio::test]
async fn live_intents_share_prepared_connection_and_fence_stale_peer() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=4 WHERE id='k'", &[])
        .await
        .unwrap();
    let release = async {
        tokio::task::yield_now().await;
        // One writer must serve all four even with just one free connection.
        drop(busy.pop());
    };
    let (a, b, c, d, _) = tokio::join!(biased;
        auth.prepare_request("k","a",true),
        auth.prepare_request("k","b",true),
        auth.prepare_request("k","c",true),
        auth.prepare_request("k","d",true),release);
    let (a, ac) = a.unwrap().unwrap();
    let (b, bc) = b.unwrap().unwrap();
    let (c, cc) = c.unwrap().unwrap();
    let (d, dc) = d.unwrap().unwrap();
    assert_eq!(pg.pool.status().available, 0);
    busy[0]
        .execute(
            "UPDATE request_quota_holds SET owner_id='foreign' WHERE request_id='d'",
            &[],
        )
        .await
        .unwrap();
    let (ra, rb, rc, rd) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            a.arm_request_impl(ac, "s1"),
            b.arm_request_impl(bc, "s2"),
            c.arm_request_impl(cc, "s3"),
            d.arm_request_impl(dc, "s4")
        )
    })
    .await
    .unwrap();
    ra.unwrap();
    rb.unwrap();
    rc.unwrap();
    assert!(rd.is_err());
    let row=busy[0].query_one("SELECT count(dispatch_intent_at),
        count(DISTINCT xmin::text) FILTER (WHERE dispatch_intent_at IS NOT NULL),
        count(*) FILTER (WHERE (request_id,scheduler_request_id) IN (('a','s1'),('b','s2'),('c','s3')))
        FROM request_quota_holds",&[]).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 3);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(row.get::<_, i64>(2), 3);
    drop((a, b, c, d, busy));
    pg.cleanup().await;
}

#[tokio::test]
async fn settled_peer_does_not_claim_a_later_batch_or_skip_failed_commit() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "UPDATE api_keys SET quota_requests=3 WHERE id='k';
        ALTER TABLE api_keys ADD CONSTRAINT fail_batch CHECK(requests=0)",
    )
    .await
    .unwrap();
    let delta = || BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        tokens_in: 42,
        ..Default::default()
    };
    let mut held = Vec::new();
    for id in ["first", "peer", "later"] {
        held.push(auth.reserve_request_quota("k", id).await.unwrap().unwrap());
    }
    let counts = || async {
        let r = db
            .query_one(
                "SELECT requests,quota_requests_used,tokens_in,
            (SELECT count(*) FROM request_quota_holds), (SELECT count(*) FROM billing_applied_ops)
            FROM api_keys WHERE id='k'",
                &[],
            )
            .await
            .unwrap();
        (0..5).map(|i| r.get::<_, i64>(i)).collect::<Vec<_>>()
    };
    assert!(held[0].stage_billing_overlay(&delta()));
    assert!(held[1].stage_billing_overlay(&delta()));
    assert!(
        held[0]
            .record_billing_delta_with_stage(delta(), true)
            .await
            .is_err()
    );
    db.batch_execute("ALTER TABLE api_keys DROP CONSTRAINT fail_batch")
        .await
        .unwrap();
    held[1]
        .record_billing_delta_with_stage(delta(), true)
        .await
        .unwrap();
    assert_eq!(counts().await, [2, 2, 84, 1, 2]);

    // The original caller was delayed after staging. Its exact op was
    // committed by its peer. It must not flush the next caller's work.
    assert!(held[2].stage_billing_overlay(&delta()));
    held[0]
        .record_billing_delta_with_stage(delta(), true)
        .await
        .unwrap();
    assert_eq!(counts().await, [2, 2, 84, 1, 2]);
    held[2]
        .record_billing_delta_with_stage(delta(), true)
        .await
        .unwrap();
    assert_eq!(counts().await, [3, 3, 126, 0, 3]);
    drop(held);
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn saturated_key_shares_commit_without_overspending_or_arming_cancelled_requests() {
    let Some(pg) = fixture().await else { return };
    let a = store(&pg);
    let mut pool = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        pool.push(pg.pool.get().await.unwrap());
    }
    pool[0]
        .batch_execute("UPDATE api_keys SET quota_requests=4 WHERE id='k'")
        .await
        .unwrap();
    // Poll each call up to the pool or lane wait. All use the same external
    // correlation label, which must never be used as the ownership token.
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let mut future = Box::pin(a.prepare_request("k", "repeated", true));
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        tasks.push(future);
    }
    drop(tasks.pop());
    let probe = pool.pop().unwrap();
    drop(pool);
    let mut held = Vec::new();
    // Poll concurrently. A writer may take another caller's ticket.
    // The tasks borrow the store, so drive them with a single polling scope.
    let mut active: Vec<_> = tasks.into_iter().map(Some).collect();
    tokio::time::timeout(
        Duration::from_secs(5),
        std::future::poll_fn(|cx| {
            for task in &mut active {
                if let Some(future) = task
                    && let std::task::Poll::Ready(result) = future.as_mut().poll(cx)
                {
                    if let Some((store, checkout)) = result.unwrap() {
                        drop(checkout);
                        held.push(store);
                    }
                    *task = None;
                }
            }
            if active.iter().any(Option::is_some) {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(held.len(), 4);
    let result = probe
        .query_one(
            "SELECT count(DISTINCT op_id),count(DISTINCT xmin::text),count(dispatch_intent_at)
           FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(result.get::<_, i64>(0), 4);
    assert!(result.get::<_, i64>(1) < 4);
    assert_eq!(result.get::<_, i64>(2), 0);
    drop(held);
    tokio::time::timeout(Duration::from_secs(3), async {
        while probe
            .query_one("SELECT count(*) FROM request_quota_holds", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
            > 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(probe);
    drop(active);
    pg.cleanup().await;
}

#[tokio::test]
async fn backlog_shares_one_sync_commit_and_only_grants_remaining_units() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=19 WHERE id='k'", &[])
        .await
        .unwrap();
    let mut calls: Vec<_> = (0..33)
        .map(|_| Box::pin(auth.prepare_request("k", "external", true)))
        .collect();
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for call in &mut calls {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
    }
    drop(calls.remove(8));
    assert_eq!(pg.pool.status().waiting, 1);
    drop(busy.pop());
    let mut admitted = Vec::new();
    for (i, call) in calls.into_iter().enumerate() {
        let receipt = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.is_some(), i < 19);
        if let Some((store, checkout)) = receipt {
            drop(checkout);
            admitted.push(store);
        }
    }
    let row = busy[0]
        .query_one(
            "SELECT count(DISTINCT op_id),count(DISTINCT xmin::text),count(dispatch_intent_at)
         FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (19, 1, 0)
    );
    drop((busy, admitted));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn intent_hands_connection_to_live_settlement_once_even_after_cancellation() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let lane = auth.reservation_lanes.lane("k").unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'", &[])
        .await
        .unwrap();
    let (a, b, _) = tokio::join!(biased;
        auth.prepare_request("k","a",true),
        auth.prepare_request("k","b",true),
        async { drop(busy.pop()); });
    let (a, ac) = a.unwrap().unwrap();
    let (b, bc) = b.unwrap().unwrap();
    let guard = lane.settlement.lock().await;
    let mut cancelled = Box::pin(lane.checkout_settlement(&pg.pool));
    let mut other = Box::pin(pg.pool.get());
    let mut waiting = Box::pin(lane.checkout_settlement(&pg.pool));
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
    }
    let (a_result, b_result) =
        tokio::join!(a.arm_request_impl(ac, "sa"), b.arm_request_impl(bc, "sb"));
    a_result.unwrap();
    b_result.unwrap();
    let (client, donated) = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(donated);
    let row = client
        .query_one(
            "SELECT count(dispatch_intent_at) FROM request_quota_holds",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    drop((client, guard));
    let returned = tokio::time::timeout(Duration::from_secs(2), other)
        .await
        .unwrap()
        .unwrap();
    drop((returned, busy, a, b));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn overflow_rejoins_shared_reservation_after_candidate_cancellation() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=8 WHERE id='k'", &[])
        .await
        .unwrap();
    let mut pending = Vec::new();
    for _ in 0..72 {
        pending.push(Box::pin(auth.prepare_request("k", "same", true)));
    }
    // Only the original writer and the seven overflow callers survive.
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for call in &mut pending {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
        pending.drain(1..65);
        for call in pending.iter_mut().skip(1) {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
    }
    assert_eq!(pg.pool.status().waiting, 1);
    drop(busy.pop());
    let mut held = Vec::new();
    for call in pending {
        let (store, db) = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(db);
        held.push(store);
    }
    let row = busy[0].query_one("SELECT count(*),count(DISTINCT xmin::text),count(dispatch_intent_at) FROM request_quota_holds", &[]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (8, 1, 0)
    );
    drop((held, busy));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn late_intent_reuses_the_inflight_siblings_connection() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'", &[])
        .await
        .unwrap();
    let (first, late, _) = tokio::join!(biased;
        auth.prepare_request("k","first",true),
        auth.prepare_request("k","late",true),
        async { drop(busy.pop()); });
    let (a, ac) = first.unwrap().unwrap();
    let (b, bc) = late.unwrap().unwrap();
    let mut blocker = busy.pop().unwrap();
    let tx = blocker.transaction().await.unwrap();
    tx.query_one(
        "SELECT op_id FROM request_quota_holds WHERE request_id='first' FOR UPDATE",
        &[],
    )
    .await
    .unwrap();
    let task = tokio::spawn(async move {
        a.arm_request_impl(ac, "one").await.unwrap();
        a
    });
    tokio::time::timeout(Duration::from_secs(2),async {
        loop {
            let blocked:bool=tx.query_one("SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",&[]).await.unwrap().get(0);
            if blocked {break;}
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    let mut late = Box::pin(b.arm_request_impl(bc, "two"));
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(late.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pg.pool.status().waiting, 0);
    }
    tx.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), late)
        .await
        .unwrap()
        .unwrap();
    let a = task.await.unwrap();
    let count:i64=blocker.query_one("SELECT count(*) FROM request_quota_holds WHERE (request_id,scheduler_request_id) IN (('first','one'),('late','two'))",&[]).await.unwrap().get(0);
    assert_eq!(count, 2);
    drop((busy, blocker, a, b));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn committed_writer_handoff_skips_a_second_pool_queue_and_cancels_cleanly() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let lane = auth.reservation_lanes.lane("k").unwrap();
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    let mut cancelled = Box::pin(auth.prepare_request("k", "cancel", true));
    let mut pending = Box::pin(auth.prepare_request("k", "live", true));
    let mut other = Box::pin(pg.pool.get());
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(pending.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(pg.pool.status().waiting, 2);
    lane.offer_committed(busy.pop().unwrap());
    let (held, client) = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let id: String = busy[0]
        .query_one("SELECT request_id FROM request_quota_holds", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(id, "live");
    drop(client);
    let returned = tokio::time::timeout(Duration::from_secs(2), other)
        .await
        .unwrap()
        .unwrap();
    drop((returned, busy, held));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn reserved_completions_during_checkout_share_one_accounting_transaction() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    pg.pool
        .get()
        .await
        .unwrap()
        .execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'", &[])
        .await
        .unwrap();
    let first = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let peer = auth.reserve_request_quota("k", "b").await.unwrap().unwrap();
    let delta = || BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        tokens_in: 42,
        ..Default::default()
    };
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    assert!(first.stage_billing_overlay(&delta()));
    let started =
        tokio::spawn(async move { first.record_billing_delta_with_stage(delta(), true).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while pg.pool.status().waiting == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(peer.stage_billing_overlay(&delta()));
    drop(busy.pop());
    started.await.unwrap().unwrap();
    peer.record_billing_delta_with_stage(delta(), true)
        .await
        .unwrap();
    let row = busy[0]
        .query_one(
            "SELECT requests,quota_requests_used,tokens_in,
        (SELECT count(DISTINCT xmin::text) FROM billing_applied_ops),
        (SELECT count(*) FROM request_quota_holds) FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (0..5).map(|i| row.get::<_, i64>(i)).collect::<Vec<_>>(),
        [2, 2, 84, 1, 0]
    );
    drop((busy, peer));
    pg.cleanup().await;
}

#[tokio::test]
async fn busy_key_does_not_fan_out_after_two_seconds_of_pool_pressure() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut busy = Vec::new();
    for _ in 0..pg.pool.status().max_size {
        busy.push(pg.pool.get().await.unwrap());
    }
    busy[0]
        .execute("UPDATE api_keys SET quota_requests=8 WHERE id='k'", &[])
        .await
        .unwrap();
    let mut calls = Vec::new();
    // Exercise both the bounded peer list and callers beyond its capacity.
    for _ in 0..72 {
        calls.push(Box::pin(auth.prepare_request("k", "same", true)));
    }
    for pass in 0..2 {
        if pass == 1 {
            tokio::time::sleep(Duration::from_millis(2050)).await;
        }
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for call in &mut calls {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(pg.pool.status().waiting, 1, "one same-key PG checkout");
    }
    // Cancel overflow and the original writer. The next live caller must
    // collect only the remaining peers, including identical correlation IDs.
    calls.truncate(9);
    drop(calls.remove(0));
    let probe = busy.pop().unwrap();
    drop(busy.pop());
    let mut holds = Vec::new();
    for call in calls {
        let (store, db) = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(db);
        holds.push(store);
    }
    let row = probe
        .query_one(
            "SELECT count(*), count(DISTINCT xmin::text), count(dispatch_intent_at)
         FROM request_quota_holds",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (8, 1, 0)
    );
    drop((busy, holds));
    released(&pg).await;
    let usage = probe
        .query_one(
            "SELECT COALESCE(quota_requests_used,0) FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(usage.get::<_, i64>(0), 0);
    drop(probe);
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
        while !tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l WHERE NOT granted
                 AND pg_backend_pid()=ANY(pg_blocking_pids(l.pid)))",
                &[],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        {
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
    // Blocker, one hot writer and the unrelated key.
    assert!(pg.pool.status().size <= 3);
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

#[tokio::test]
async fn reconciled_bill_never_exposes_the_stale_redis_window() {
    let Ok(redis_url) = std::env::var("VM2API_TEST_REDIS_URL") else {
        return;
    };
    let Some(pg) = fixture().await else { return };
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some(redis_url),
            key_prefix: format!("window:{}:", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        })
        .await,
    );
    assert!(cache.has_redis());
    let auth = GatewayAuthStore::new(pg.db(), cache.clone(), AuthStoreConfig::default());
    let hash = auth.hash_api_key("sk-window");
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(LOADER_COLUMNS).await.unwrap();
    db.execute("UPDATE api_keys SET key_hash=$1 WHERE id='k'", &[&hash])
        .await
        .unwrap();
    let windows = || async {
        let read = auth.authenticate_api_key("sk-window");
        let key = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("authentication never ended")
            .unwrap()
            .unwrap();
        [key.window_5h.used, key.window_1d.used, key.window_7d.used]
    };
    assert_eq!(windows().await, [0.0; 3]);
    // The record from before the charge has to be in Redis, not only in L1.
    let cache_key = format!("{APIKEY_AUTH_PREFIX}{hash}");
    let prefixes = [APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX];
    cache.delete_l1(&cache_key);
    let stored: Option<serde_json::Value> = cache
        .get(&cache_key, &prefixes, Duration::from_secs(15))
        .await;
    assert!(stored.is_some());

    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let refresh = auth.post_commit_cache_lock.lock().await;
    let settling = charge_before_refresh(&held).await;
    // The first read retires the bill, which its refresh has yet to do.
    assert_eq!(auth.pending_overlay.len(), 1);
    assert_eq!(windows().await, [0.25; 3]);
    assert!(auth.pending_overlay.is_empty());
    assert_eq!(windows().await, [0.25; 3], "stale record read from Redis");
    drop(refresh);
    tokio::time::timeout(Duration::from_secs(10), settling)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(windows().await, [0.25; 3]);
    drop(db);
    pg.cleanup().await;
}

async fn blocked_on_row(pg: &IsolatedPgSchema, table: &str) {
    let db = pg.pool.get().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND query LIKE '%'||$1||'%' AND pid<>pg_backend_pid())",
                &[&table],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("statement never waited");
}

#[tokio::test]
async fn reservation_and_settlement_do_not_wait_for_each_other() {
    let Some(pg) = fixture().await else { return };
    let mut db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'")
        .await
        .unwrap();
    // A settlement holds the row across its COMMIT. It has not freed anything
    // yet, so the reservation must succeed without waiting and without excess.
    let tx = db.transaction().await.unwrap();
    tx.batch_execute("UPDATE api_keys SET quota_requests_used=quota_requests_used+1 WHERE id='k'")
        .await
        .unwrap();
    let held = tokio::time::timeout(
        Duration::from_secs(1),
        store(&pg).prepare_request("k", "beside-settlement", true),
    )
    .await
    .expect("settlement must not stall a reservation")
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        store(&pg)
            .prepare_request("k", "third", true)
            .await
            .unwrap()
            .is_none()
    );
    drop((held, db));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn reservation_locks_the_key_before_the_hold_foreign_key_check() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let mut gate = pg.pool.get().await.unwrap();
    let mut peer = pg.pool.get().await.unwrap();
    // A completed INSERT would already hold KEY SHARE through the foreign key,
    // masking a missing lock in the gateway's preceding SELECT.
    gate.batch_execute(
        "ALTER TABLE api_keys ADD COLUMN key_mode text DEFAULT 'standard';
         UPDATE api_keys SET quota_requests=2 WHERE id='k';
         CREATE FUNCTION pause_hold() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM 1 FROM api_keys WHERE id='other' FOR UPDATE;
           RETURN NEW;
         END $$;
         CREATE TRIGGER pause_hold BEFORE INSERT ON request_quota_holds
           FOR EACH ROW EXECUTE FUNCTION pause_hold()",
    )
    .await
    .unwrap();
    let tx = gate.transaction().await.unwrap();
    tx.query_one("SELECT 1 FROM api_keys WHERE id='other' FOR UPDATE", &[])
        .await
        .unwrap();
    let pending = auth.prepare_request("k", "before-fk", true);
    tokio::pin!(pending);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                _ = &mut pending => panic!("reservation bypassed the insert gate"),
                blocked = tx.query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                     AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))", &[]
                ) => if blocked.unwrap().get::<_, bool>(0) { break; },
            }
        }
    })
    .await
    .expect("reservation never reached the insert gate");
    let edits = [
        "UPDATE api_keys SET quota_requests=1 WHERE id='k'",
        "DELETE FROM api_keys WHERE id='k'",
    ];
    for sql in edits {
        let edit = peer.transaction().await.unwrap();
        edit.batch_execute("SET LOCAL lock_timeout='100ms'")
            .await
            .unwrap();
        let err = edit.execute(sql, &[]).await.unwrap_err();
        assert_eq!(err.code().unwrap().code(), "55P03");
        edit.rollback().await.unwrap();
    }
    tx.commit().await.unwrap();
    let held = pending.await.unwrap().unwrap();
    drop(held);
    released(&pg).await;
    for sql in edits {
        assert_eq!(peer.execute(sql, &[]).await.unwrap(), 1);
    }
    drop((gate, peer));
    pg.cleanup().await;
}

#[tokio::test]
async fn limit_cut_waits_for_an_open_reservation() {
    let Some(pg) = fixture().await else { return };
    let mut a = pg.pool.get().await.unwrap();
    let b = pg.pool.get().await.unwrap();
    a.batch_execute("UPDATE api_keys SET quota_requests=3 WHERE id='k'")
        .await
        .unwrap();
    let tx = a.transaction().await.unwrap();
    tx.batch_execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:k',0));
         SELECT 1 FROM api_keys WHERE id='k' FOR KEY SHARE;
         INSERT INTO request_quota_holds(op_id,api_key_id,request_id,hold_xid)
         VALUES ('req:a','k','a',pg_current_xact_id()),('req:b','k','b',pg_current_xact_id())",
    )
    .await
    .unwrap();
    let cut = tokio::spawn(async move {
        b.execute("UPDATE api_keys SET quota_requests=1 WHERE id='k'", &[])
            .await
    });
    blocked_on_row(&pg, "SET quota_requests=1").await;
    tx.commit().await.unwrap();
    let err = cut.await.unwrap().unwrap_err();
    assert_eq!(err.code().unwrap().code(), "23514");
    drop(a);
    pg.cleanup().await;
}

#[tokio::test]
async fn row_locking_gateway_cannot_overdraw_beside_a_new_one() {
    let Some(pg) = fixture().await else { return };
    let mut new = pg.pool.get().await.unwrap();
    let mut old = pg.pool.get().await.unwrap();
    let tx = new.transaction().await.unwrap();
    tx.batch_execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:k',0));
         SELECT 1 FROM api_keys WHERE id='k' FOR KEY SHARE;
         INSERT INTO request_quota_holds(op_id,api_key_id,request_id,hold_xid)
         VALUES ('req:new','k','new',pg_current_xact_id())",
    )
    .await
    .unwrap();
    // The previous protocol, verbatim: row lock, then a counting INSERT whose
    // snapshot cannot contain the open transaction above.
    let peer = tokio::spawn(async move {
        let tx = old.transaction().await.unwrap();
        tx.execute("SELECT 1 FROM api_keys WHERE id='k' FOR NO KEY UPDATE", &[])
            .await
            .unwrap();
        let n = tx
            .execute(
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until)
                 SELECT 'req:old'||r,k.id,'old','peer',clock_timestamp()+interval '30 seconds'
                 FROM api_keys k CROSS JOIN generate_series(1,2) r
                 WHERE k.id='k' AND r+(SELECT count(*) FROM request_quota_holds WHERE api_key_id='k')
                       <= k.quota_requests-COALESCE(k.quota_requests_used,0)",
                &[],
            )
            .await
            .unwrap();
        tx.commit().await.unwrap();
        n
    });
    blocked_on_row(&pg, "req:old").await;
    tx.commit().await.unwrap();
    assert_eq!(peer.await.unwrap(), 0, "both gateways took the last unit");
    assert_eq!(live_op(&pg).await.as_deref(), Some("req:new"));
    // Alone it still gets its unit, with the same causal evidence.
    for sql in [
        "DELETE FROM request_quota_holds",
        "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until)
         VALUES ('req:solo','k','solo','peer',clock_timestamp()+interval '30 seconds')",
        "UPDATE request_quota_holds SET prepare_until=NULL,dispatch_intent_at=clock_timestamp(),
                scheduler_request_id='s' WHERE op_id='req:solo'",
    ] {
        assert_eq!(new.execute(sql, &[]).await.unwrap(), 1);
    }
    let proven: bool = new
        .query_one(
            "SELECT pg_visible_in_snapshot(hold_xid,intent_snapshot) FROM request_quota_holds",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(proven);
    drop(new);
    pg.cleanup().await;
}

#[tokio::test]
async fn both_intent_paths_record_that_the_hold_was_already_committed() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET quota_requests=2 WHERE id='k'")
        .await
        .unwrap();
    let batched = auth
        .reserve_for_dispatch("k", "batched", "s-batched", true)
        .await
        .unwrap()
        .unwrap();
    let (single, checkout) = auth
        .prepare_request("k", "single", true)
        .await
        .unwrap()
        .unwrap();
    single.arm_request_impl(checkout, "s-single").await.unwrap();
    let rows = db
        .query(
            "SELECT hold_xid<>intent_xid AND pg_visible_in_snapshot(hold_xid,intent_snapshot)
                    AND NOT pg_visible_in_snapshot(intent_xid,intent_snapshot)
                    AND pg_xact_status(hold_xid)='committed' AND pg_xact_status(intent_xid)='committed'
             FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.get::<_, bool>(0)));
    drop((batched, single, db));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn forged_or_premature_intents_are_rejected_by_the_database() {
    let Some(pg) = fixture().await else { return };
    let mut db = pg.pool.get().await.unwrap();
    let hold = "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until,hold_xid)
                VALUES ('req:x','k','x','me',clock_timestamp()+interval '30 seconds',pg_current_xact_id());";
    let arm =
        "UPDATE request_quota_holds SET prepare_until=NULL,dispatch_intent_at=clock_timestamp(),
               scheduler_request_id='s' WHERE op_id='req:x';";
    let violates = |err: tokio_postgres::Error| {
        assert_eq!(err.code().unwrap().code(), "23514", "{err:?}");
    };
    // Intent inside the reservation's own transaction.
    violates(
        db.batch_execute(&format!("BEGIN;{hold}{arm}COMMIT"))
            .await
            .unwrap_err(),
    );
    db.batch_execute("ROLLBACK").await.unwrap();
    // An uncommitted hold is invisible to a peer: nothing to arm.
    let peer = pg.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.batch_execute(hold).await.unwrap();
    assert_eq!(peer.execute(arm, &[]).await.unwrap(), 0);
    tx.commit().await.unwrap();
    // Evidence cannot be omitted, borrowed from the wrong snapshot, or rewritten
    // to a hold which that snapshot had not seen.
    assert_eq!(peer.execute(arm, &[]).await.unwrap(), 1);
    for forged in [
        "intent_xid=NULL,intent_snapshot=NULL",
        "intent_xid=hold_xid",
        "hold_xid=pg_current_xact_id()",
        "intent_snapshot=pg_snapshot(hold_xid::text||':'||hold_xid::text||':')",
    ] {
        violates(
            peer.execute(
                &format!("UPDATE request_quota_holds SET {forged} WHERE op_id='req:x'"),
                &[],
            )
            .await
            .unwrap_err(),
        );
    }
    drop((db, peer));
    pg.cleanup().await;
}

#[tokio::test]
async fn administrator_lock_is_not_starved_by_continuous_reservations() {
    let Some(pg) = fixture().await else { return };
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET quota_requests=0 WHERE id='k'")
        .await
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut load = tokio::task::JoinSet::new();
    for gateway in 0..2 {
        let (auth, stop) = (store(&pg), stop.clone());
        load.spawn(async move {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                let held = auth
                    .prepare_request("k", &format!("load-{gateway}"), true)
                    .await
                    .unwrap();
                assert!(held.is_some());
                n += 1;
            }
            n
        });
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..20 {
        tokio::time::timeout(
            Duration::from_secs(1),
            db.query_one("SELECT 1 FROM api_keys WHERE id='k' FOR UPDATE", &[]),
        )
        .await
        .expect("administrator starved")
        .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    while let Some(n) = load.join_next().await {
        assert!(n.unwrap() > 0);
    }
    drop(db);
    released(&pg).await;
    pg.cleanup().await;
}

/// Keys with their own token and dollar amounts. The first letter names the group.
async fn add_keys(pg: &IsolatedPgSchema, group: &str, count: i32) {
    let db = pg.pool.get().await.unwrap();
    db.execute(
        "INSERT INTO api_keys(id,key,quota_requests)
         SELECT $1::text||lpad(i::text,3,'0'),'stub-'||$1::text||i::text,0 FROM generate_series(0,$2::int-1) i",
        &[&group, &count],
    )
    .await
    .unwrap();
    // The ledger table is otherwise created by the first settlement.
    ensure_billing_ops_table_pg(&db, &AtomicBool::new(false))
        .await
        .unwrap();
}

fn usage_of(key: &str) -> BillingDelta {
    let i: u64 = key[1..].parse().unwrap();
    BillingDelta {
        api_key_id: key.into(),
        requests: 1,
        tokens_in: 100 + i,
        tokens_out: 7 * i,
        cache_read: 3 * i,
        cache_write: i,
        cost_usd: 0.01 * (i + 1) as f64,
        ..Default::default()
    }
}

async fn hold_keys(
    auth: &Arc<GatewayAuthStore>,
    keys: impl IntoIterator<Item = String>,
) -> Vec<(String, Arc<dyn AuthStore>)> {
    let mut held = Vec::new();
    for key in keys {
        let hold = auth
            .reserve_request_quota(&key, "batch")
            .await
            .unwrap()
            .unwrap();
        held.push((key, hold));
    }
    held
}

/// Queue every operation while another batch runs, then let one owner take them.
async fn settle_together(
    auth: &Arc<GatewayAuthStore>,
    held: &[(String, Arc<dyn AuthStore>)],
) -> BTreeMap<String, Result<(), StoreError>> {
    let turn = auth.settlements.turn.lock().await;
    let mut calls = tokio::task::JoinSet::new();
    for (key, hold) in held {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
        let (key, hold) = (key.clone(), hold.clone());
        calls.spawn(async move {
            let result = hold
                .record_billing_delta_with_stage(usage_of(&key), true)
                .await;
            (key, result)
        });
    }
    drop(turn);
    let mut results = BTreeMap::new();
    while let Some(done) = calls.join_next().await {
        let (key, result) = done.unwrap();
        results.insert(key, result);
    }
    results
}

/// Requests, used units, ledger entries and open holds of one key.
async fn charged(pg: &IsolatedPgSchema, key: &str) -> [i64; 4] {
    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests::bigint,quota_requests_used::bigint,
             (SELECT count(*) FROM billing_applied_ops WHERE api_key_id=$1),
             (SELECT count(*) FROM request_quota_holds WHERE api_key_id=$1)
             FROM api_keys WHERE id=$1",
            &[&key],
        )
        .await
        .unwrap();
    std::array::from_fn(|i| row.get(i))
}

fn outcome(hold: &Arc<dyn AuthStore>) -> SettlementOutcome {
    *hold.settlement_receipt().unwrap().borrow()
}

#[tokio::test]
async fn hundred_keys_share_commits_and_match_single_settlement_exactly() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 100).await;
    add_keys(&pg, "s", 100).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "CREATE TABLE journal_commits(key_id text, xid xid8);
         CREATE FUNCTION note_journal() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO journal_commits VALUES (NEW.api_key_id,pg_current_xact_id());
           RETURN NEW;
         END $$;
         CREATE TRIGGER note_journal AFTER UPDATE OF terminal_delta ON request_quota_holds
           FOR EACH ROW EXECUTE FUNCTION note_journal();",
    )
    .await
    .unwrap();
    let commits = || async {
        let row = db
            .query_one(
                "SELECT (SELECT count(DISTINCT xid::text) FROM journal_commits WHERE key_id LIKE 'b%'),
                 (SELECT count(DISTINCT xmin::text) FROM billing_applied_ops WHERE api_key_id LIKE 'b%')",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, i64>(0), row.get::<_, i64>(1))
    };
    let keys = |group: &'static str| (0..100).map(move |i| format!("{group}{i:03}"));

    // Everything queued behind one batch is one journal and one accounting commit.
    let held = hold_keys(&auth, keys("b")).await;
    let results = settle_together(&auth, &held).await;
    assert!(results.values().all(Result::is_ok), "{results:?}");
    assert_eq!(results.len(), 100);
    assert_eq!(commits().await, (1, 1));

    // Without help the pace alone bounds the number of batches.
    let held = hold_keys(&auth, keys("b")).await;
    let started = std::time::Instant::now();
    let mut calls = tokio::task::JoinSet::new();
    for (key, hold) in held {
        calls.spawn(async move { hold.record_billing_delta(usage_of(&key)).await });
    }
    while let Some(done) = calls.join_next().await {
        done.unwrap().unwrap();
    }
    let allowed = (started.elapsed().as_millis() / billing::BATCH_GAP.as_millis()) as i64 + 1;
    let (journals, charges) = commits().await;
    assert!(
        journals > 1 && journals - 1 <= allowed && charges - 1 <= allowed,
        "{journals} {charges} of {allowed}"
    );

    // The reference: every operation in its own two commits.
    let single = store(&pg);
    for _ in 0..2 {
        let held = hold_keys(&single, keys("s")).await;
        for (key, _hold) in &held {
            let op: String = db
                .query_one(
                    "SELECT op_id FROM request_quota_holds WHERE api_key_id=$1",
                    &[key],
                )
                .await
                .unwrap()
                .get(0);
            let delta = AccumulatedBillingDelta::from_billing_delta(&usage_of(key));
            let applied = single
                .commit_billing_ops_to_db(&[(op, delta)], &now_iso(), true)
                .await
                .unwrap();
            assert_eq!(applied, std::slice::from_ref(key));
        }
    }
    let differing: i64 = db
        .query_one(
            "SELECT count(*) FROM api_keys b JOIN api_keys s ON s.id='s'||substr(b.id,2)
             WHERE b.id LIKE 'b%' AND NOT (
               b.requests=2 AND b.tokens_in>0 AND b.quota_used>0 AND
               (b.requests,b.quota_requests_used,b.tokens_in,b.tokens_out,b.cache_read_tokens,
                b.cache_creation_tokens,b.quota_used,b.usage_5h,b.usage_1d,b.usage_7d,b.status)
               IS NOT DISTINCT FROM
               (s.requests,s.quota_requests_used,s.tokens_in,s.tokens_out,s.cache_read_tokens,
                s.cache_creation_tokens,s.quota_used,s.usage_5h,s.usage_1d,s.usage_7d,s.status))",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(differing, 0);
    assert_eq!(charged(&pg, "b042").await, [2, 2, 2, 0]);
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(auth.pending_overlay.is_empty());
    assert_eq!(auth.settlements.backlog.load(Ordering::Acquire), 0);
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn bad_operations_fail_alone_and_are_charged_once_after_repair() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 8).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "ALTER TABLE api_keys ADD CONSTRAINT refuse_one CHECK(id<>'b002' OR requests=0)",
    )
    .await
    .unwrap();
    let held = hold_keys(&auth, (0..8).map(|i| format!("b{i:03}"))).await;
    // Evidence which nobody can read, and an operation which no hold can cover.
    db.execute(
        "UPDATE request_quota_holds SET terminal_delta='{}',recover_after=now()+interval '1 hour'
         WHERE api_key_id='b005'",
        &[],
    )
    .await
    .unwrap();
    let mut malformed = operation("req:malformed").1;
    malformed.key_id = "b006".into();
    malformed.requests = 2;
    auth.accumulate_local_dirty_with_op("req:malformed", &malformed);

    let results = settle_together(&auth, &held).await;
    for (key, hold) in &held {
        let (state, row) = match key.as_str() {
            "b002" => (SettlementOutcome::Journaled, [0, 0, 0, 1]),
            "b005" => (SettlementOutcome::Unresolved, [0, 0, 0, 1]),
            _ => (SettlementOutcome::Applied, [1, 1, 1, 0]),
        };
        assert_eq!(outcome(hold), state, "{key}");
        assert_eq!(results[key].is_ok(), row[0] == 1, "{key}");
        assert_eq!(charged(&pg, key).await, row, "{key}");
    }
    assert_eq!(auth.pending_local_dirty_count(), 1);

    // The refused key stays apart and cannot spoil the next shared batch.
    let next = hold_keys(&auth, ["b000".to_owned(), "b001".to_owned()]).await;
    let results = settle_together(&auth, &next).await;
    assert!(results.values().all(Result::is_ok), "{results:?}");
    assert_eq!(charged(&pg, "b002").await, [0, 0, 0, 1]);

    db.batch_execute("ALTER TABLE api_keys DROP CONSTRAINT refuse_one")
        .await
        .unwrap();
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(charged(&pg, "b002").await, [1, 1, 1, 0]);
    assert_eq!(outcome(&held[2].1), SettlementOutcome::Applied);
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn repeated_database_error_on_one_key_does_not_stop_the_others() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 8).await;
    let held = hold_keys(&auth, (0..8).map(|i| format!("b{i:03}"))).await;
    let db = pg.pool.get().await.unwrap();
    // RAISE without a code reports P0001.
    db.batch_execute(
        "CREATE FUNCTION raise_one() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused by a trigger'; END $$;
         CREATE TRIGGER raise_one BEFORE UPDATE ON api_keys FOR EACH ROW
           WHEN (NEW.id='b002' AND NEW.requests>0) EXECUTE FUNCTION raise_one();",
    )
    .await
    .unwrap();
    let results = settle_together(&auth, &held).await;
    for (key, hold) in &held {
        let (state, row) = if key == "b002" {
            (SettlementOutcome::Journaled, [0, 0, 0, 1])
        } else {
            (SettlementOutcome::Applied, [1, 1, 1, 0])
        };
        assert_eq!(outcome(hold), state, "{key}");
        assert_eq!(results[key].is_ok(), row[0] == 1, "{key}");
        assert_eq!(charged(&pg, key).await, row, "{key}");
    }
    let isolated: Vec<_> = auth.settlements.isolated.lock().keys().cloned().collect();
    assert_eq!(isolated, ["b002"]);

    db.batch_execute("DROP TRIGGER raise_one ON api_keys")
        .await
        .unwrap();
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(charged(&pg, "b002").await, [1, 1, 1, 0]);
    assert_eq!(outcome(&held[2].1), SettlementOutcome::Applied);
    assert!(auth.settlements.isolated.lock().is_empty());
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn journal_rechecks_partial_replays_without_granting_unmatched_holds() {
    let Some(pg) = fixture().await else { return };
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,hold_xid) VALUES
         ('req:first','k','first',pg_current_xact_id()),
         ('req:next','k','next',pg_current_xact_id()),
         ('req:foreign','other','foreign',pg_current_xact_id())",
    )
    .await
    .unwrap();
    let mut checkout = crate::auth::pg::BillingCheckout::get(&pg.pool, None)
        .await
        .unwrap();
    let mut first = operation("req:first");
    let initial = crate::auth::pg::journal_billing_ops_pg(&[first.clone()], &mut checkout)
        .await
        .unwrap();
    assert_eq!(initial.len(), 1);
    assert!(initial.contains("req:first"));
    first.1.tokens_in = 99;
    let mixed = [
        first,
        operation("req:next"),
        operation("req:next"),
        operation("req:foreign"),
        operation("req:missing"),
    ];
    for _ in 0..2 {
        let recorded = crate::auth::pg::journal_billing_ops_pg(&mixed, &mut checkout)
            .await
            .unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(recorded.contains("req:first") && recorded.contains("req:next"));
    }
    let rows = db
        .query(
            "SELECT terminal_delta FROM request_quota_holds WHERE terminal_delta IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        let delta: AccumulatedBillingDelta = serde_json::from_str(row.get(0)).unwrap();
        assert_eq!(delta.tokens_in, 21);
        assert_eq!(delta.key_id, "k");
    }
    drop((checkout, db));
    pg.cleanup().await;
}

#[tokio::test]
async fn journaled_but_uncharged_batch_replays_to_exactly_one_charge() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 3).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("ALTER TABLE api_keys ADD CONSTRAINT refuse_all CHECK(requests=0)")
        .await
        .unwrap();
    let held = hold_keys(&auth, (0..3).map(|i| format!("b{i:03}"))).await;
    let results = settle_together(&auth, &held).await;
    assert!(results.values().all(Result::is_err), "{results:?}");
    for (key, hold) in &held {
        assert_eq!(outcome(hold), SettlementOutcome::Journaled);
        assert_eq!(charged(&pg, key).await, [0, 0, 0, 1]);
    }
    db.batch_execute(
        "ALTER TABLE api_keys DROP CONSTRAINT refuse_all;
         UPDATE request_quota_holds SET recover_after=now()-interval '1 second'",
    )
    .await
    .unwrap();
    // A peer finishes the journal while the origin replays its queue.
    let peer = store(&pg);
    let (recovered, drained) = tokio::join!(
        peer.recover_requests(),
        auth.drain_billing_with_timeout(Duration::from_secs(5))
    );
    recovered.unwrap();
    drained.unwrap();
    for _ in 0..3 {
        for (key, hold) in &held {
            hold.record_billing_delta(usage_of(key)).await.unwrap();
            assert_eq!(outcome(hold), SettlementOutcome::Applied);
            assert_eq!(charged(&pg, key).await, [1, 1, 1, 0]);
        }
    }
    drop(db);
    pg.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_gateways_settle_the_same_keys_without_deadlock_or_double_charge() {
    let Some(pg) = fixture().await else { return };
    add_keys(&pg, "b", 40).await;
    let (a, b) = (store(&pg), store(&pg));
    for round in 1..=3 {
        let left = hold_keys(&a, (0..40).map(|i| format!("b{i:03}"))).await;
        let right = hold_keys(&b, (0..40).rev().map(|i| format!("b{i:03}"))).await;
        // Both also replay every operation, in opposite orders.
        let mut replay: Vec<_> = pg
            .pool
            .get()
            .await
            .unwrap()
            .query("SELECT op_id,api_key_id FROM request_quota_holds", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                let delta = AccumulatedBillingDelta::from_billing_delta(&usage_of(row.get(1)));
                (row.get::<_, String>(0), delta)
            })
            .collect();
        assert_eq!(replay.len(), 80);
        let forward = replay.clone();
        replay.reverse();
        let now = now_iso();
        let (x, y, p, q) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                settle_together(&a, &left),
                settle_together(&b, &right),
                a.commit_billing_ops_to_db(&forward, &now, true),
                b.commit_billing_ops_to_db(&replay, &now, true)
            )
        })
        .await
        .expect("settlements blocked each other");
        // A deadlock or lock timeout would surface as an error here.
        p.unwrap();
        q.unwrap();
        for (key, result) in x.iter().chain(&y) {
            assert!(result.is_ok(), "{key} {result:?}");
        }
        for i in 0..40 {
            let key = format!("b{i:03}");
            let n = 2 * round;
            assert_eq!(charged(&pg, &key).await, [n, n, n, 0], "{key}");
        }
    }
    pg.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_and_settlement_of_one_hold_have_a_single_winner() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 1).await;
    let mut settled = 0;
    for round in 0..40 {
        let (key, hold) = hold_keys(&auth, ["b000".to_owned()]).await.remove(0);
        let op: String = pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one("SELECT op_id FROM request_quota_holds", &[])
            .await
            .unwrap()
            .get(0);
        let release = async {
            // Cover both fixed orders as well as the race between them.
            if round == 1 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            super::request_quota::release(&pg.pool, &key, &op, &auth.instance_id).await
        };
        let settle = async {
            if round == 0 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            hold.record_billing_delta(usage_of(&key)).await
        };
        let (released, result) = tokio::join!(release, settle);
        released.unwrap();
        settled += i64::from(result.is_ok());
        let expected = if result.is_ok() {
            SettlementOutcome::Applied
        } else {
            SettlementOutcome::Unresolved
        };
        assert_eq!(outcome(&hold), expected);
        if round < 2 {
            assert_eq!(result.is_ok(), round == 1);
        }
        assert_eq!(charged(&pg, &key).await, [settled, settled, settled, 0]);
        // A late repeat cannot change the answer.
        let again = hold.record_billing_delta(usage_of(&key)).await;
        assert_eq!(again.is_ok(), expected == SettlementOutcome::Applied);
        assert_eq!(charged(&pg, &key).await, [settled, settled, settled, 0]);
    }
    assert_eq!(auth.settlements.backlog.load(Ordering::Acquire), 0);
    pg.cleanup().await;
}

/// Finish as many requests of one key as it may have uncharged.
async fn fill_key_backlog(
    auth: &Arc<GatewayAuthStore>,
    key: &'static str,
) -> Vec<Arc<dyn AuthStore>> {
    let count = billing::MAX_KEY_BACKLOG;
    let mut held = Vec::with_capacity(count);
    while held.len() < count {
        let mut calls = tokio::task::JoinSet::new();
        for i in held.len()..count.min(held.len() + 32) {
            let auth = auth.clone();
            calls.spawn(async move {
                let request = format!("batch{i}");
                auth.reserve_request_quota(key, &request).await
            });
        }
        while let Some(hold) = calls.join_next().await {
            held.push(hold.unwrap().unwrap().unwrap());
        }
    }
    for hold in &held {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
    }
    held
}

async fn wait_for_backlog(auth: &Arc<GatewayAuthStore>, count: usize) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while auth.settlements.backlog.load(Ordering::Acquire) != count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the backlog never got there");
}

#[tokio::test]
async fn charged_bills_of_one_key_do_not_refuse_its_next_request() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 2).await;
    let count = billing::MAX_KEY_BACKLOG;
    let _held = fill_key_backlog(&auth, "b001").await;
    // Without a hold it is no request in the backlog, but it is in memory.
    assert!(auth.stage_billing_overlay(&usage_of("b000")));
    let counts = || {
        [
            auth.pending_billing_count(),
            auth.uncharged_request_count(),
            auth.staged_bill_count(),
        ]
    };
    assert_eq!(counts(), [2, count, count + 1]);
    assert!(auth.reserve_request_quota("b001", "late").await.is_err());

    let refresh = auth.post_commit_cache_lock.lock().await;
    let draining = {
        let auth = auth.clone();
        tokio::spawn(async move {
            auth.drain_billing_with_timeout(Duration::from_secs(60))
                .await
        })
    };
    wait_for_backlog(&auth, 0).await;
    // Every bill of the key still waits for its cache refresh.
    assert_eq!(auth.pending_overlay.get("b001").unwrap().len(), count);
    assert_eq!(counts(), [2, 0, count + 1]);
    let next = auth.reserve_request_quota("b001", "next").await.unwrap();
    assert!(next.is_some());
    drop(refresh);
    draining.await.unwrap().unwrap();
    assert_eq!(counts(), [0; 3]);
    let count = count as i64;
    assert_eq!(charged(&pg, "b001").await, [count, count, count, 1]);
    assert_eq!(charged(&pg, "b000").await, [1, 1, 1, 0]);
    drop(next);
    pg.cleanup().await;
}

#[tokio::test]
async fn foreign_charge_leaves_the_backlog_exactly_once() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let peer = store(&pg);
    add_keys(&pg, "b", 2).await;
    let held = hold_keys(&auth, ["b000".to_owned(), "b001".to_owned()]).await;
    let mut ops = Vec::new();
    for (key, hold) in &held {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
        let staged = auth.pending_overlay.get(key).unwrap();
        let (op, entry) = staged.first_key_value().unwrap();
        ops.push((op.clone(), entry.delta.clone()));
    }
    let broadcast = |(op, delta): &(String, AccumulatedBillingDelta)| {
        let message = serde_json::json!({
            "origin": "peer",
            "committed_billing_ops": [[delta.key_id, op]],
        });
        auth.cache.apply_remote_invalidation(&message.to_string());
    };
    let backlog = &auth.settlements.backlog;
    assert_eq!(backlog.load(Ordering::Acquire), 2);
    peer.commit_billing_ops_to_db(&ops[..1], &now_iso(), true)
        .await
        .unwrap();
    for _ in 0..2 {
        broadcast(&ops[0]);
        assert_eq!(backlog.load(Ordering::Acquire), 1);
    }
    assert_eq!(auth.staged_bill_count(), 1);

    // The drain replays the first bill. The second one is charged here, and
    // its broadcast overtakes the cache refresh.
    let refresh = auth.post_commit_cache_lock.lock().await;
    let draining = {
        let auth = auth.clone();
        tokio::spawn(async move {
            auth.drain_billing_with_timeout(Duration::from_secs(20))
                .await
        })
    };
    wait_for_backlog(&auth, 0).await;
    assert_eq!(auth.staged_bill_count(), 1);
    broadcast(&ops[1]);
    assert_eq!(auth.staged_bill_count(), 0);
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    drop(refresh);
    draining.await.unwrap().unwrap();
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    for (key, _) in &held {
        assert_eq!(charged(&pg, key).await, [1, 1, 1, 0], "{key}");
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn backlog_of_one_refused_key_stops_only_that_key() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 2).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "ALTER TABLE api_keys ADD CONSTRAINT refuse_one CHECK(id<>'b001' OR requests=0)",
    )
    .await
    .unwrap();
    let count = billing::MAX_KEY_BACKLOG;
    let held = fill_key_backlog(&auth, "b001").await;
    // PG refuses every attempt, and nothing of the finished work is dropped.
    let refused = held[0].record_billing_delta(usage_of("b001")).await;
    assert!(refused.is_err());
    assert!(auth.reserve_request_quota("b001", "late").await.is_err());
    let backlog = &auth.settlements.backlog;
    assert_eq!(backlog.load(Ordering::Acquire), count);

    let other = hold_keys(&auth, ["b000".to_owned()]).await;
    let results = settle_together(&auth, &other).await;
    assert!(results["b000"].is_ok(), "{results:?}");
    assert_eq!(charged(&pg, "b000").await, [1, 1, 1, 0]);
    let count = count as i64;
    assert_eq!(charged(&pg, "b001").await, [0, 0, 0, count]);

    db.batch_execute("ALTER TABLE api_keys DROP CONSTRAINT refuse_one")
        .await
        .unwrap();
    auth.drain_billing_with_timeout(Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    assert_eq!(charged(&pg, "b001").await, [count, count, count, 0]);
    let next = auth.reserve_request_quota("b001", "next").await.unwrap();
    assert!(next.is_some());
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn settled_requests_leave_the_backlog_before_their_cache_refresh() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 3).await;
    let held = hold_keys(&auth, (0..3).map(|i| format!("b{i:03}"))).await;
    // Nobody can read this evidence. The bill is set aside for review.
    let db = pg.pool.get().await.unwrap();
    db.execute(
        "UPDATE request_quota_holds SET terminal_delta='{}',recover_after=now()+interval '1 hour'
         WHERE api_key_id='b002'",
        &[],
    )
    .await
    .unwrap();
    drop(db);
    let backlog = &auth.settlements.backlog;
    let cache = auth.post_commit_cache_lock.lock().await;
    let mut calls = tokio::task::JoinSet::new();
    for (key, hold) in &held {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
        let (key, hold) = (key.clone(), hold.clone());
        calls.spawn(async move {
            let result = hold
                .record_billing_delta_with_stage(usage_of(&key), true)
                .await;
            (key, result)
        });
    }
    assert_eq!(backlog.load(Ordering::Acquire), 3);
    for (key, hold) in &held {
        let mut receipt = hold.settlement_receipt().unwrap();
        let settled = receipt.wait_for(|o| o.is_final());
        let settled = *tokio::time::timeout(Duration::from_secs(3), settled)
            .await
            .unwrap()
            .unwrap();
        let charged = settled == SettlementOutcome::Applied;
        assert_eq!(charged, key != "b002", "{key} {settled:?}");
    }
    // Still held in memory, but nothing is left to charge.
    assert_eq!(auth.pending_overlay.len(), 3);
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    drop(cache);
    while let Some(done) = calls.join_next().await {
        let (key, result) = done.unwrap();
        assert_eq!(result.is_ok(), key != "b002", "{key}");
    }
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    // The refresh does not count them a second time.
    assert!(auth.pending_overlay.is_empty());
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    pg.cleanup().await;
}

/// A client which still waits for its last query must not serve the next caller.
async fn idle_clients_answer(pg: &IsolatedPgSchema) {
    pool_answers(&pg.pool).await;
}

async fn pool_answers(pool: &crate::PgPool) {
    let mut idle = Vec::new();
    for _ in 0..pool.status().available {
        let client = pool.get().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), client.simple_query("SELECT 1"))
            .await
            .expect("a stuck client went back to the pool")
            .unwrap();
        idle.push(client);
    }
}

/// Charge one unit of `hold`, whose cache refresh has to end as well.
async fn charge_and_refresh(auth: &Arc<GatewayAuthStore>, key: &str, hold: &Arc<dyn AuthStore>) {
    let delta = BillingDelta {
        api_key_id: key.into(),
        requests: 1,
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(5), hold.record_billing_delta(delta))
        .await
        .expect("the cache lock is still taken")
        .unwrap();
    assert!(auth.pending_overlay.is_empty());
    assert!(auth.key_snapshots.contains_key(key));
}

/// Charge `k`, whose cache refresh then waits for the lock the caller holds.
async fn charge_before_refresh(
    hold: &Arc<dyn AuthStore>,
) -> tokio::task::JoinHandle<Result<(), StoreError>> {
    let mut receipt = hold.settlement_receipt().unwrap();
    let hold = hold.clone();
    let settling = tokio::spawn(async move {
        let delta = BillingDelta {
            api_key_id: "k".into(),
            requests: 1,
            cost_usd: 0.25,
            ..Default::default()
        };
        hold.record_billing_delta(delta).await
    });
    let charged = receipt.wait_for(|o| *o == SettlementOutcome::Applied);
    tokio::time::timeout(Duration::from_secs(5), charged)
        .await
        .unwrap()
        .unwrap();
    settling
}

/// A closed client frees its place in the pool. If PG kept the query, every
/// retry would add one more backend.
async fn nobody_waits_for_a_lock_on(pg: &IsolatedPgSchema, table: &str) {
    let db = pg.pool.get().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = db
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE relation=to_regclass($1::text) AND NOT granted",
                    &[&table],
                )
                .await
                .unwrap();
            if row.get::<_, i64>(0) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("PG still runs the query nobody waits for");
}

/// A gateway with one connection, whose backend PG lists under this name.
fn single_client_gateway(pg: &IsolatedPgSchema, name: &str) -> Arc<GatewayAuthStore> {
    let options = crate::PgPoolOptions {
        max_size: 2,
        application_name: name.to_owned(),
        ..Default::default()
    };
    GatewayAuthStore::new(
        StoreDatabase::Postgres(crate::build_pg_pool_with_options(&pg.url, &options).unwrap()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    )
}

#[tokio::test]
async fn authentication_which_pg_ends_keeps_a_clean_connection() {
    let Some(pg) = fixture().await else { return };
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    let auth = single_client_gateway(&pg, "vm2api-test-clean");
    locker
        .batch_execute("BEGIN; LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let read = auth.authenticate_with_mvcc_reconcile("settled", "settled", 1);
    let read = tokio::time::timeout(Duration::from_secs(6), read)
        .await
        .expect("the authentication never ended");
    assert!(matches!(read, Err(StoreError::Database(_))), "{read:?}");
    // PG has answered, so there is no reason to close the connection.
    assert_eq!(auth.db.pool().status().size, 1);
    pool_answers(auth.db.pool()).await;
    locker.batch_execute("ROLLBACK").await.unwrap();
    let client = auth.db.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!((row.get(0), row.get(1)), ("0", "0"));
    // PG accepts it only inside a transaction, which must be over.
    assert!(client.batch_execute("SAVEPOINT open").await.is_err());
    drop(client);
    let key = auth
        .authenticate_with_mvcc_reconcile("settled", "settled", 1)
        .await
        .unwrap();
    assert_eq!(key.unwrap().id.as_str(), "k");
    assert_eq!(auth.db.pool().status().size, 1);
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn lookup_keeps_a_stale_mark_which_came_in_while_it_read() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    let hash = auth.hash_api_key("sk-mark");
    locker
        .execute("UPDATE api_keys SET key_hash=$1 WHERE id='k'", &[&hash])
        .await
        .unwrap();
    let old = Instant::now() + Duration::from_secs(60);
    let new = old + Duration::from_secs(1);
    for newer in [true, false] {
        auth.l2_stale_until.insert(hash.clone(), old);
        locker
            .batch_execute("BEGIN; LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let reader = auth.clone();
        let reading = tokio::spawn(async move { reader.authenticate_api_key("sk-mark").await });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let row = locker
                    .query_one(
                        "SELECT count(*) FROM pg_locks
                         WHERE relation='api_keys'::regclass AND NOT granted",
                        &[],
                    )
                    .await
                    .unwrap();
                if row.get::<_, i64>(0) > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the lookup never started to read");
        if newer {
            auth.l2_stale_until.insert(hash.clone(), new);
        }
        locker.batch_execute("ROLLBACK").await.unwrap();
        let key = reading.await.unwrap().unwrap();
        assert_eq!(key.unwrap().id.as_str(), "k");
        let left = auth.l2_stale_until.get(&hash).map(|until| *until);
        assert_eq!(left, newer.then_some(new));
    }
    drop(locker);
    pg.cleanup().await;
}

/// PG takes one global lock per COMMIT with a NOTIFY and keeps it until the WAL
/// is flushed. Slow flushes of many sessions make a queue of about 5 seconds.
#[tokio::test]
#[ignore = "needs 50 connections at the same time and a superuser"]
async fn notify_behind_a_long_commit_queue_ends_in_pg_as_well() {
    let pg = fixture().await.expect("isolated PG required");
    let auth = single_client_gateway(&pg, "vm2api-test-notify");
    let crowd = crate::build_pg_pool(&pg.url, 50).unwrap();
    let mut clients = Vec::new();
    for _ in 0..50 {
        let client = crowd.get().await.unwrap();
        client
            .batch_execute("SET commit_delay=100000; SET commit_siblings=0")
            .await
            .unwrap();
        clients.push(client);
    }
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("CREATE TABLE noise(i int)").await.unwrap();
    let mut commits = tokio::task::JoinSet::new();
    for client in clients {
        commits.spawn(async move {
            client
                .batch_execute("BEGIN; INSERT INTO noise VALUES (1); NOTIFY vm2api_test; COMMIT")
                .await
                .unwrap();
        });
    }
    let queued = async || {
        db.query_one(
            "SELECT count(*) FROM pg_locks WHERE locktype='object' AND database=0
             AND classid='pg_database'::regclass AND objid=0 AND NOT granted",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while queued().await < 40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the commits never queued");
    let keys = ["apikey:auth:x".to_owned()];
    auth.cache
        .publish_invalidation_payload(&keys, &[], &[], false, &[], Some(&auth.db))
        .await;
    assert!(
        queued().await > 0,
        "the queue was too short to prove anything"
    );
    let running: i64 = db
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name='vm2api-test-notify' AND state<>'idle'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(running, 0, "PG still runs the query nobody waits for");
    assert_eq!(auth.db.pool().status().size, 1);
    pool_answers(auth.db.pool()).await;
    while let Some(done) = commits.join_next().await {
        done.unwrap();
    }
    drop(db);
    crowd.close();
    pg.cleanup().await;
}

#[tokio::test]
async fn stuck_key_read_ends_and_frees_the_cache_refresh() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let other = auth
        .reserve_request_quota("other", "b")
        .await
        .unwrap()
        .unwrap();
    let refresh = auth.post_commit_cache_lock.lock().await;
    let settling = charge_before_refresh(&held).await;
    locker
        .batch_execute("BEGIN; LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    drop(refresh);
    tokio::time::timeout(Duration::from_secs(15), settling)
        .await
        .expect("the cache refresh never ended")
        .unwrap()
        .unwrap();
    assert!(auth.pending_overlay.is_empty());
    assert!(auth.post_commit_cache_lock.try_lock().is_ok());
    idle_clients_answer(&pg).await;
    nobody_waits_for_a_lock_on(&pg, "api_keys").await;

    // The same on the client of a settlement. The limit covers all its keys.
    let keys: Vec<String> = (0..16).map(|i| format!("b{i:03}")).collect();
    let own = crate::auth::pg::BillingCheckout::get(&pg.pool, None)
        .await
        .unwrap();
    let read = tokio::time::timeout(Duration::from_secs(10), own.refresh(&pg.pool, &keys))
        .await
        .expect("the limit applies to every key on its own");
    assert_eq!(read.refresh_failed_ids, keys);
    idle_clients_answer(&pg).await;

    locker.batch_execute("ROLLBACK").await.unwrap();
    charge_and_refresh(&auth, "other", &other).await;
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn stuck_authentication_read_ends_and_frees_the_cache_refresh() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    let hash = auth.hash_api_key("sk-stuck");
    locker
        .execute("UPDATE api_keys SET key_hash=$1 WHERE id='k'", &[&hash])
        .await
        .unwrap();
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    let other = auth
        .reserve_request_quota("other", "b")
        .await
        .unwrap()
        .unwrap();
    let refresh = auth.post_commit_cache_lock.lock().await;
    let settling = charge_before_refresh(&held).await;
    // Only the reconciliation reads this table, the cache refresh does not.
    locker
        .batch_execute("BEGIN; LOCK TABLE billing_applied_ops IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let reader = auth.clone();
    let reading = tokio::spawn(async move { reader.authenticate_api_key("sk-stuck").await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while auth.quota_consistency_lock.try_write().is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the authentication never started to read");
    drop(refresh);
    tokio::time::timeout(Duration::from_secs(15), settling)
        .await
        .expect("the cache refresh never ended")
        .unwrap()
        .unwrap();
    assert!(auth.pending_overlay.is_empty());
    let read = tokio::time::timeout(Duration::from_secs(5), reading)
        .await
        .expect("the authentication never ended")
        .unwrap();
    assert!(matches!(read, Err(StoreError::Database(_))), "{read:?}");
    assert!(auth.quota_consistency_lock.try_write().is_ok());
    idle_clients_answer(&pg).await;
    nobody_waits_for_a_lock_on(&pg, "billing_applied_ops").await;

    locker.batch_execute("ROLLBACK").await.unwrap();
    charge_and_refresh(&auth, "other", &other).await;
    let key = auth.authenticate_api_key("sk-stuck").await.unwrap();
    assert_eq!(key.unwrap().quota_used, 0.25);
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn slow_key_read_keeps_the_keys_it_already_has() {
    let Some(pg) = fixture().await else { return };
    add_keys(&pg, "b", 4).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(LOADER_COLUMNS).await.unwrap();
    // Only the read of b002 is slow. The cost makes PG check the id first.
    db.batch_execute(
        "CREATE FUNCTION slow_key(id text) RETURNS boolean LANGUAGE plpgsql COST 1000 AS $$
         BEGIN IF id='b002' THEN PERFORM pg_sleep(5); END IF; RETURN true; END $$;
         ALTER TABLE api_keys RENAME TO all_keys;
         CREATE VIEW api_keys AS SELECT xmin, * FROM all_keys WHERE slow_key(id)",
    )
    .await
    .unwrap();
    drop(db);
    let keys: Vec<String> = (0..4).map(|i| format!("b{i:03}")).collect();
    let quick = crate::auth::pg::refresh_api_keys_pg(&pg.pool, &keys[..2]).await;
    assert_eq!(quick.refreshed.len(), 2, "the view cannot be read at all");
    let own = crate::auth::pg::BillingCheckout::get(&pg.pool, None)
        .await
        .unwrap();
    let read = own.refresh(&pg.pool, &keys).await;
    let refreshed: Vec<&str> = read.refreshed.iter().map(|key| key.id.as_str()).collect();
    // PG gives up on b002 shortly before the limit, so b003 still gets its turn.
    assert_eq!(refreshed, ["b000", "b001", "b003"]);
    assert_eq!(read.refresh_failed_ids, ["b002"]);
    idle_clients_answer(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn blocked_quota_statements_end_in_time_in_pg_as_well() {
    let Some(pg) = fixture().await else { return };
    let pool = crate::build_pg_pool(&pg.url, 4).unwrap();
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pool.clone()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    );
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    let hash = auth.hash_api_key("sk-blocked");
    locker
        .execute("UPDATE api_keys SET key_hash=$1 WHERE id='k'", &[&hash])
        .await
        .unwrap();
    let (held, client) = auth.prepare_request("k", "a", true).await.unwrap().unwrap();
    drop(client);
    locker
        .batch_execute("BEGIN; LOCK TABLE api_keys, request_quota_holds IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let limit = Duration::from_secs(6);
    let (by_hash, by_id, refund, confirm) = tokio::join!(
        tokio::time::timeout(limit, auth.authenticate_api_key("sk-blocked")),
        tokio::time::timeout(limit, auth.load_key_by_id_from_db("k")),
        tokio::time::timeout(
            limit,
            super::request_quota::release(&pool, "k", "req:none", &auth.instance_id)
        ),
        tokio::time::timeout(limit, held.confirm_request_commit(None)),
    );
    let failed_in_time = [
        matches!(by_hash, Ok(Err(StoreError::Database(_)))),
        matches!(by_id, Ok(Err(StoreError::Database(_)))),
        matches!(refund, Ok(Err(StoreError::Database(_)))),
        matches!(confirm, Ok(Err(StoreError::Database(_)))),
    ];
    // PG learns of it a moment later.
    let mut waiting = 0_i64;
    for _ in 0..40 {
        waiting = locker
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation IN
                 (to_regclass('api_keys'), to_regclass('request_quota_holds'))",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if waiting == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (mut busy, mut idle) = (0, Vec::new());
    for _ in 0..pool.status().available {
        let client = pool.get().await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(1), client.simple_query("SELECT 1"));
        busy += usize::from(answer.await.is_err());
        idle.push(client);
    }
    assert_eq!(
        (failed_in_time, waiting, busy),
        ([true; 4], 0, 0),
        "by hash, by id, refund, confirmation; statements left in PG; busy clients in the pool"
    );
    drop(idle);
    locker.batch_execute("ROLLBACK").await.unwrap();
    let key = auth.authenticate_api_key("sk-blocked").await.unwrap();
    assert_eq!(key.unwrap().id.as_str(), "k");
    drop((held, locker));
    released(&pg).await;
    pg.cleanup().await;
}

async fn lock_waiters(db: &deadpool_postgres::Client, table: &str) -> i64 {
    db.query_one(
        "SELECT count(*) FROM pg_locks WHERE relation=to_regclass($1::text) AND NOT granted",
        &[&table],
    )
    .await
    .unwrap()
    .get(0)
}

/// Statements which PG still runs, and busy clients which the pool would hand out.
async fn left_behind(
    db: &deadpool_postgres::Client,
    table: &str,
    pool: &crate::PgPool,
) -> (i64, usize) {
    // PG learns of it a moment later.
    for _ in 0..40 {
        if lock_waiters(db, table).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (mut busy, mut idle) = (0, Vec::new());
    for _ in 0..pool.status().available {
        let client = pool.get().await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(1), client.simple_query("SELECT 1"));
        busy += usize::from(answer.await.is_err());
        idle.push(client);
    }
    (lock_waiters(db, table).await, busy)
}

#[tokio::test]
async fn confirmation_whose_caller_leaves_ends_in_pg_and_closes_its_connection() {
    let Some(pg) = fixture().await else { return };
    let pool = crate::build_pg_pool(&pg.url, 4).unwrap();
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pool.clone()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    );
    let (held, client) = auth.prepare_request("k", "a", true).await.unwrap().unwrap();
    drop(client);
    let locker = pg.pool.get().await.unwrap();
    locker
        .batch_execute("BEGIN; LOCK TABLE request_quota_holds IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let mut confirm = Box::pin(held.confirm_request_commit(None));
    let reached = async {
        while lock_waiters(&locker, "request_quota_holds").await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = &mut confirm => panic!("the confirmation did not wait for the lock"),
        () = reached => {}
    }
    drop(confirm);
    let left = left_behind(&locker, "request_quota_holds", &pool).await;
    assert_eq!(
        left,
        (0, 0),
        "statements left in PG; busy clients in the pool"
    );
    locker.batch_execute("ROLLBACK").await.unwrap();
    drop(held.confirm_request_commit(None).await.unwrap());
    drop((held, locker));
    released(&pg).await;
    pg.cleanup().await;
}

/// Holds back every COMMIT with this `event` on a hold until `locker` rolls back. PG no
/// longer applies statement_timeout once COMMIT has begun.
async fn block_commits(locker: &deadpool_postgres::Client, event: &str) {
    locker
        .batch_execute(&format!(
            "CREATE TABLE gate(i int);
             CREATE FUNCTION hold_commit() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN LOCK TABLE gate IN ACCESS SHARE MODE; RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER hold_commit AFTER {event} ON request_quota_holds
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_commit()"
        ))
        .await
        .unwrap();
    // On its own: a BEGIN in the same batch would take the statements above with it.
    locker
        .batch_execute("BEGIN; LOCK TABLE gate IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
}

// Simulate a slow accounting COMMIT. Only the test's deferred trigger may
// wait longer than the normal lock timeout, after the hold has been consumed.
async fn block_accounting(locker: &deadpool_postgres::Client) {
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    locker
        .batch_execute(
            "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN SET LOCAL lock_timeout=0; RETURN OLD; END $$;
             CREATE TRIGGER slow_commit AFTER DELETE ON request_quota_holds
             FOR EACH ROW EXECUTE FUNCTION slow_commit()",
        )
        .await
        .unwrap();
    block_commits(locker, "DELETE").await;
}

#[tokio::test]
async fn settlement_owner_isolated_flush_wakes_the_exact_waiter() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 1).await;
    let held = hold_keys(&auth, ["b000".into()]).await;
    let (key, hold) = &held[0];
    assert!(hold.stage_billing_overlay(&usage_of(key)));
    auth.settlements
        .isolated
        .lock()
        .insert(key.clone(), (0, std::time::Instant::now()));
    let locker = pg.pool.get().await.unwrap();
    block_accounting(&locker).await;
    let worker = auth.clone();
    let flush = tokio::spawn(async move { worker.flush_pending_billing(32).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while lock_waiters(&locker, "gate").await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // A second DELETE of this hold would hit lock_timeout before the COMMIT.
    let mut waiter = hold.record_billing_delta_with_stage(usage_of(key), true);
    let early = tokio::time::timeout(Duration::from_millis(1500), &mut waiter).await;
    locker.batch_execute("ROLLBACK").await.unwrap();
    flush.await.unwrap().unwrap();
    assert!(early.is_err(), "waiter returned before commit: {early:?}");
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome(hold), SettlementOutcome::Applied);
    assert_eq!(charged(&pg, key).await, [1, 1, 1, 0]);
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn settlement_owner_keeps_split_batch_out_of_recovery() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 3).await;
    let held = hold_keys(&auth, ["b000".into(), "b001".into(), "b002".into()]).await;
    for (key, hold) in &held[..2] {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
    }
    let locker = pg.pool.get().await.unwrap();
    locker.batch_execute(LOADER_COLUMNS).await.unwrap();
    locker
        .batch_execute("BEGIN; SELECT 1 FROM api_keys WHERE id='b000' FOR UPDATE")
        .await
        .unwrap();
    let worker = auth.clone();
    let flush = tokio::spawn(async move { worker.flush_pending_billing(32).await });
    // The shared batch timed out and is retrying b000 alone. The other half
    // has a durable journal but owns no PG lock while it awaits its turn.
    tokio::time::timeout(Duration::from_secs(4), async {
        while !auth.settlements.isolated.lock().contains_key("b001") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let db = pg.pool.get().await.unwrap();
    let due = db
        .execute(
            "UPDATE request_quota_holds SET recover_after=now()
             WHERE api_key_id='b001' AND terminal_delta IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(due, 1);
    let recovered = auth.recover_requests().await.unwrap();
    held[2]
        .1
        .record_billing_delta(usage_of("b002"))
        .await
        .unwrap();
    assert!(!flush.is_finished());
    locker.batch_execute("ROLLBACK").await.unwrap();
    flush.await.unwrap().unwrap();
    assert_eq!(recovered, 0, "recovery took the pending half of a split");
    for (key, hold) in &held {
        assert_eq!(outcome(hold), SettlementOutcome::Applied);
        assert_eq!(charged(&pg, key).await, [1, 1, 1, 0]);
    }
    drop((db, locker));
    pg.cleanup().await;
}

#[tokio::test]
async fn settlement_owner_timeout_cancels_the_blocked_backend() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 1).await;
    let held = hold_keys(&auth, ["b000".into()]).await;
    let (key, hold) = &held[0];
    let locker = pg.pool.get().await.unwrap();
    block_accounting(&locker).await;
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        hold.record_billing_delta(usage_of(key)),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(StoreError::Timeout(_))), "{result:?}");
    let left = left_behind(&locker, "gate", &pg.pool).await;
    locker.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(left, (0, 0), "settlement left a blocked backend");
    assert_eq!(outcome(hold), SettlementOutcome::Journaled);
    hold.record_billing_delta_with_stage(usage_of(key), true)
        .await
        .unwrap();
    assert_eq!(charged(&pg, key).await, [1, 1, 1, 0]);
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn dispatch_intent_whose_caller_leaves_ends_in_pg_and_closes_its_connection() {
    let Some(pg) = fixture().await else { return };
    let pool = crate::build_pg_pool(&pg.url, 4).unwrap();
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pool.clone()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    );
    let (held, checkout) = auth.prepare_request("k", "a", true).await.unwrap().unwrap();
    let locker = pg.pool.get().await.unwrap();
    block_commits(&locker, "UPDATE").await;
    let mut arm = Box::pin(held.arm_request_impl(checkout, "scheduler"));
    let reached = async {
        while lock_waiters(&locker, "gate").await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = &mut arm => panic!("the intent did not wait for the lock: {result:?}"),
        () = reached => {}
    }
    drop(arm);
    let left = left_behind(&locker, "gate", &pool).await;
    assert_eq!(
        left,
        (0, 0),
        "statements left in PG; busy clients in the pool"
    );
    locker.batch_execute("ROLLBACK").await.unwrap();
    drop((held, locker));
    released(&pg).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn refund_stuck_in_its_commit_ends_in_pg_as_well() {
    let Some(pg) = fixture().await else { return };
    let pool = crate::build_pg_pool(&pg.url, 2).unwrap();
    let locker = pg.pool.get().await.unwrap();
    locker
        .batch_execute(
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id)
             VALUES ('req:stuck','k','a','me')",
        )
        .await
        .unwrap();
    block_commits(&locker, "DELETE").await;
    let refund = super::request_quota::release(&pool, "k", "req:stuck", "me");
    let refund = tokio::time::timeout(Duration::from_secs(6), refund)
        .await
        .expect("the refund has no limit of its own");
    assert!(matches!(refund, Err(StoreError::Database(_))), "{refund:?}");
    let left = left_behind(&locker, "gate", &pool).await;
    assert_eq!(
        left,
        (0, 0),
        "statements left in PG; busy clients in the pool"
    );
    locker.batch_execute("ROLLBACK").await.unwrap();
    // Given up means given up: the first refund does not commit later.
    assert!(live_op(&pg).await.is_some());
    super::request_quota::release(&pool, "k", "req:stuck", "me")
        .await
        .unwrap();
    assert!(live_op(&pg).await.is_none());
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn panic_in_a_key_refresh_leaves_no_open_transaction_in_the_pool() {
    let Some(pg) = fixture().await else { return };
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(LOADER_COLUMNS).await.unwrap();
    // The loader expects text here and panics on the row, after BEGIN.
    db.batch_execute(
        "ALTER TABLE api_keys ALTER COLUMN window_5h_start TYPE integer USING NULL::integer",
    )
    .await
    .unwrap();
    let pool = crate::build_pg_pool(&pg.url, 2).unwrap();
    let own = crate::auth::pg::BillingCheckout::get(&pool, None)
        .await
        .unwrap();
    let refreshing = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let read = own.refresh(&pool, &["k".to_owned()]).await;
            read.refresh_failed_ids
        })
    };
    assert!(refreshing.await.unwrap_err().is_panic());
    let next = pool.get().await.unwrap();
    next.execute("INSERT INTO api_keys(id,key) VALUES ('next','stub3')", &[])
        .await
        .unwrap();
    drop(next);
    let written: i64 = db
        .query_one("SELECT count(*) FROM api_keys WHERE id='next'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        written, 1,
        "the next borrower wrote into a foreign transaction"
    );
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn exit_refunds_the_other_holds_when_one_stays_blocked() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let locker = pg.pool.get().await.unwrap();
    locker
        .execute(
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id)
             VALUES ('req:first','k','a',$1),('req:second','other','b',$1)",
            &[&auth.instance_id],
        )
        .await
        .unwrap();
    let first = ("k".to_owned(), "req:first".to_owned());
    let second = ("other".to_owned(), "req:second".to_owned());
    auth.settlements
        .refunds
        .lock()
        .extend([first.clone(), second]);
    locker
        .batch_execute(
            "BEGIN; SELECT 1 FROM request_quota_holds WHERE op_id='req:first' FOR UPDATE",
        )
        .await
        .unwrap();
    let drain = auth.drain_billing_with_timeout(Duration::from_secs(5));
    tokio::time::timeout(Duration::from_secs(6), drain)
        .await
        .expect("the drain passed its limit")
        .unwrap();
    let held: Vec<String> = locker
        .query("SELECT op_id FROM request_quota_holds ORDER BY op_id", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(held, ["req:first"]);
    let left: Vec<_> = auth.settlements.refunds.lock().iter().cloned().collect();
    assert_eq!(left, [first]);
    locker.batch_execute("ROLLBACK").await.unwrap();
    drop(locker);
    pg.cleanup().await;
}

#[tokio::test]
async fn drain_charges_a_bill_which_arrives_while_it_waits_for_a_refresh() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 2).await;
    let held = hold_keys(&auth, ["b000".to_owned(), "b001".to_owned()]).await;
    assert!(held[0].1.stage_billing_overlay(&usage_of("b000")));
    let refresh = auth.post_commit_cache_lock.lock().await;
    let draining = {
        let auth = auth.clone();
        tokio::spawn(async move {
            auth.drain_billing_with_timeout(Duration::from_secs(40))
                .await
        })
    };
    wait_for_backlog(&auth, 0).await;
    // By now the drain only waits for the refresh. A bill, new or put back by a
    // failed settlement, wakes nobody.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(held[1].1.stage_billing_overlay(&usage_of("b001")));
    assert_eq!(auth.settlements.backlog.load(Ordering::Acquire), 1);
    wait_for_backlog(&auth, 0).await;
    assert!(!draining.is_finished());
    drop(refresh);
    draining.await.unwrap().unwrap();
    for (key, _) in &held {
        assert_eq!(charged(&pg, key).await, [1, 1, 1, 0], "{key}");
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn drain_charges_every_batch_before_any_cache_refresh() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    // More than one batch of 512.
    let count = 600;
    add_keys(&pg, "b", count).await;
    let held = hold_keys(&auth, (0..count).map(|i| format!("b{i:03}"))).await;
    for (key, hold) in &held {
        assert!(hold.stage_billing_overlay(&usage_of(key)));
    }
    let refresh = auth.post_commit_cache_lock.lock().await;
    let drained = auth
        .drain_billing_with_timeout(Duration::from_secs(5))
        .await;
    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT (SELECT count(*) FROM api_keys WHERE id LIKE 'b%'
                       AND requests=1 AND quota_requests_used=1),
             (SELECT count(*) FROM billing_applied_ops),
             (SELECT count(*) FROM request_quota_holds)",
            &[],
        )
        .await
        .unwrap();
    let charged: [i64; 3] = std::array::from_fn(|i| row.get(i));
    assert_eq!(charged, [i64::from(count), i64::from(count), 0]);
    // The refresh is still blocked, so the drain is not complete.
    let left = drained.unwrap_err().to_string();
    assert!(left.contains("no bill is left to charge"), "{left}");
    drop(refresh);
    auth.drain_billing_with_timeout(Duration::from_secs(30))
        .await
        .unwrap();
    // With time left it waits for the refresh.
    assert!(auth.pending_overlay.is_empty());
    assert_eq!(auth.settlements.backlog.load(Ordering::Acquire), 0);
    pg.cleanup().await;
}

#[tokio::test]
async fn full_batches_reach_every_queued_key_while_others_stay_busy() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    let queue = |key: &str, round: usize| {
        let (_, mut delta) = operation("op");
        delta.key_id = key.to_owned();
        auth.accumulate_local_dirty_with_op(&format!("{key}:{round}"), &delta);
    };
    for i in 0..20 {
        queue(&format!("b{i:03}"), 0);
    }
    let take = |limit| auth.take_local_ops(None, None, true, limit, &mut auth.settlements.keys());
    let mut seen = std::collections::BTreeSet::new();
    for round in 1..=6 {
        let ops = take(4);
        assert_eq!(ops.len(), 4);
        for (_, delta) in ops {
            queue(&delta.key_id, round);
            seen.insert(delta.key_id);
        }
    }
    assert_eq!(seen.len(), 20);
    // A batch with room takes everything, also what came in meanwhile, although
    // it starts in the middle of a pass.
    assert_eq!(take(100).len(), 20);
    assert!(auth.local_dirty_queue.is_empty());
    // A key which fills a batch alone keeps the rest for the next one.
    for round in 0..6 {
        queue("b000", round);
    }
    assert_eq!(take(4).len(), 4);
    assert_eq!(take(4).len(), 2);
    assert!(auth.local_dirty_queue.is_empty());
    pg.cleanup().await;
}

#[test]
fn refresh_passes_over_no_key_while_others_stay_busy() {
    let mut refresh = billing::Refresh::default();
    let queue = |refresh: &mut billing::Refresh, count: usize| {
        for i in 0..count {
            let (op, mut delta) = operation("op");
            delta.key_id = format!("b{i:03}");
            let queued = refresh.pending.entry(delta.key_id.clone()).or_default();
            queued.push((op, delta));
        }
    };
    queue(&mut refresh, 40);
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..3 {
        let (keys, _) = refresh.next_keys().unwrap();
        seen.extend(keys);
        queue(&mut refresh, 20);
    }
    assert_eq!(seen.len(), 40);
    // What came in meanwhile is not lost.
    assert_eq!(refresh.next_keys().unwrap().1.len(), 16 * 3);
    assert_eq!(refresh.next_keys().unwrap().1.len(), 4 * 3);
    assert!(refresh.next_keys().is_none());
}

#[tokio::test]
async fn full_settlement_backlog_refuses_new_requests_but_keeps_finished_ones() {
    let Some(pg) = fixture().await else { return };
    let auth = store(&pg);
    add_keys(&pg, "b", 1).await;
    let held = hold_keys(&auth, ["b000".to_owned()]).await;
    let backlog = &auth.settlements.backlog;
    backlog.fetch_add(billing::MAX_BACKLOG, Ordering::AcqRel);
    assert!(auth.reserve_request_quota("b000", "late").await.is_err());
    held[0]
        .1
        .record_billing_delta(usage_of("b000"))
        .await
        .unwrap();
    assert_eq!(charged(&pg, "b000").await, [1, 1, 1, 0]);
    backlog.fetch_sub(billing::MAX_BACKLOG, Ordering::AcqRel);
    assert_eq!(backlog.load(Ordering::Acquire), 0);
    assert!(
        auth.reserve_request_quota("b000", "next")
            .await
            .unwrap()
            .is_some()
    );
    pg.cleanup().await;
}

#[tokio::test]
async fn blocked_stop_refund_ends_in_time_and_closes_its_connection() {
    let Some(pg) = fixture().await else { return };
    // Its own pool, so that the counts below are only about the refund.
    let pool = crate::build_pg_pool(&pg.url, 2).unwrap();
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pool.clone()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    );
    let locker = pg.pool.get().await.unwrap();
    locker
        .execute(
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id)
             VALUES ('req:unbilled','k','a',$1)",
            &[&auth.instance_id],
        )
        .await
        .unwrap();
    // One open connection, which the refund has to take.
    drop(pool.get().await.unwrap());
    assert_eq!((pool.status().size, pool.status().available), (1, 1));
    locker
        .batch_execute("BEGIN; LOCK TABLE request_quota_holds IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let refund = auth.refund_unbilled_holds(Duration::from_secs(1));
    let refunded = tokio::time::timeout(Duration::from_secs(3), refund)
        .await
        .expect("the refund has no limit of its own");
    assert!(
        matches!(refunded, Err(StoreError::Database(_))),
        "{refunded:?}"
    );
    assert_eq!(pool.status().size, 0, "a busy connection went back");

    locker.batch_execute("ROLLBACK").await.unwrap();
    // Given up means given up: the first statement does not refund later.
    assert!(live_op(&pg).await.is_some());
    let refund = auth.refund_unbilled_holds(Duration::from_secs(3));
    assert_eq!(refund.await.unwrap(), 1);
    assert!(live_op(&pg).await.is_none());
    assert_eq!((pool.status().size, pool.status().available), (1, 1));
    drop(locker);
    pg.cleanup().await;
}
