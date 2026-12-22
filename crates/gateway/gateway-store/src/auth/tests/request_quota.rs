use super::*;
use crate::{GatewayCacheConfig, db::test_pg::IsolatedPgSchema};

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
