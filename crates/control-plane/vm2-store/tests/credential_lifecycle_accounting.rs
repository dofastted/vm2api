use std::sync::Arc;
use vm2_store::{Store, config::CacheConfig, pool::Db, secure::SecretBox, time::SystemClock};

const REPAIR: &str = include_str!("../../../../migrations/068_codex_lifecycle_accounting.sql");

async fn setup() -> Option<(Store, gateway_store::PgPool, String, gateway_store::PgPool)> {
    let url = gateway_store::test_pg_url()?;
    let admin = gateway_store::build_pg_pool(&url, 2).unwrap();
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let schema = format!(
        "lc_accounting_{}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    admin
        .get()
        .await
        .unwrap()
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let pool =
        gateway_store::build_pg_pool(&format!("{url}{sep}options=-csearch_path%3D{schema}"), 8)
            .unwrap();
    let c = pool.get().await.unwrap();
    for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
        if name.starts_with("001_")
            || name.starts_with("019_")
            || name.starts_with("025_")
            || name.starts_with("035_")
        {
            c.batch_execute(sql).await.unwrap();
        }
    }
    drop(c);
    let store = Store::new(
        Db::from_pool(pool.clone()),
        Arc::new(SystemClock),
        CacheConfig::from_env(),
        SecretBox::new(None),
    );
    Some((store, pool, schema, admin))
}

async fn cleanup(pool: gateway_store::PgPool, schema: &str, admin: gateway_store::PgPool) {
    pool.close();
    admin
        .get()
        .await
        .unwrap()
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn reconciliation_is_durable_idempotent_and_preserves_ledger_total() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let c = pool.get().await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles
      (lifecycle_id,credential_key,provider,slot_id,load_source,loaded_at,created_at,updated_at,last_used_at,requests,success_requests,total_cost)
      VALUES ('old','openai:slot:a','openai','a','traffic_auto_open','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z',10,10,100),
      ('current','openai:account-a','openai','a','json','2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z',2,2,5);
      INSERT INTO usage_logs(id,request_id,vm_id,usage_account_id,created_at,status,total_cost,input_tokens)
      VALUES('r1','r1','a','openai:account-a','2026-12-24T00:20:00.000Z',200,30,100),
      ('r2','r2','a','openai:account-a','2026-12-24T00:21:00.000Z',200,5,20),
      ('r3','r3','a','openai:other','2026-12-24T00:22:00.000Z',200,900,100),
      ('r4','r4','a','openai:account-a','2026-12-24T00:01:00.000Z',200,800,100);
      INSERT INTO usage_logs(id,vm_id,usage_account_id,vm_owner_user_id,created_at,status,total_cost)
      VALUES('foreign','a','openai:account-a','another-owner','2026-12-24T00:20:00.000Z',200,700);").await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    drop(c);
    let row = store
        .credential_lifecycles()
        .get_active_by_slot("a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.lifecycle_id, "current");
    assert_eq!(row.total_cost, 35.0);
    assert_eq!(row.input_tokens, 120);
    assert_eq!(
        row.first_used_at.as_deref(),
        Some("2026-12-24T00:20:00.000Z")
    );
    assert_eq!(
        row.last_used_at.as_deref(),
        Some("2026-12-24T01:00:00.000Z")
    );
    assert_eq!(row.usage_source.as_deref(), Some("retained_logs"));
    let c = pool.get().await.unwrap();
    let totals=c.query_one("SELECT SUM(total_cost)::float8,COUNT(*) FILTER(WHERE status='active') FROM credential_lifecycles",&[]).await.unwrap();
    assert_eq!(
        totals.get::<_, f64>(0),
        105.0,
        "recovery must transfer, not duplicate spend"
    );
    assert_eq!(totals.get::<_, i64>(1), 1);
    assert_eq!(
        c.query_one(
            "SELECT COUNT(*) FROM credential_lifecycle_repair_audit",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        2
    );
    c.batch_execute("DELETE FROM usage_logs").await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    drop(c);
    assert_eq!(
        store
            .credential_lifecycles()
            .get_active_by_slot("a")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        35.0
    );
    let lc = store
        .credential_lifecycles()
        .get("old")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lc.total_cost, 70.0);
    assert_ne!(lc.status, "active");
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn concurrent_first_use_reimport_and_late_usage_keep_identity_and_owner() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    pool.get()
        .await
        .unwrap()
        .batch_execute(REPAIR)
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            pool.get().await.unwrap().query_one("SELECT vm2_resolve_codex_lifecycle('slot','openai:a',NULL,'2026-12-24T00:00:00.000Z')",&[]).await.unwrap().get::<_,String>(0)
        }));
    }
    let mut ids = std::collections::BTreeSet::new();
    for t in tasks {
        ids.insert(t.await.unwrap());
    }
    assert_eq!(ids.len(), 1);
    let c = pool.get().await.unwrap();
    c.batch_execute("UPDATE credential_lifecycles SET total_cost=10,requests=1,success_requests=1;
      INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,load_source,loaded_at,created_at,updated_at)
      VALUES('import-a','openai:a','openai','slot','json','2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z','2026-12-24T00:10:00.000Z');").await.unwrap();
    drop(c);
    let a = store
        .credential_lifecycles()
        .get_active_by_slot("slot")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.lifecycle_id, "import-a");
    assert_eq!(a.total_cost, 10.0);
    assert_eq!(a.loaded_at, "2026-12-24T00:00:00.000Z");
    let c = pool.get().await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('import-b','openai:b','openai','slot','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z');").await.unwrap();
    let late: String = c
        .query_one(
            "SELECT vm2_resolve_codex_lifecycle('slot','openai:a',NULL,'2026-12-24T00:50:00.000Z')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(late, "import-a");
    c.execute(
        "UPDATE credential_lifecycles SET total_cost=total_cost+3 WHERE lifecycle_id=$1",
        &[&late],
    )
    .await
    .unwrap();
    c.batch_execute(
        "UPDATE credential_lifecycles SET status='active' WHERE lifecycle_id='import-a'",
    )
    .await
    .unwrap();
    let foreign:String=c.query_one("SELECT vm2_resolve_codex_lifecycle('slot','openai:b','tenant-b','2026-12-24T01:10:00.000Z')",&[]).await.unwrap().get(0);
    assert_ne!(foreign, "import-b");
    drop(c);
    let b = store
        .credential_lifecycles()
        .get_active_by_slot("slot")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.lifecycle_id, "import-b");
    assert_eq!(b.total_cost, 0.0);
    assert_eq!(
        store
            .credential_lifecycles()
            .get("import-a")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        13.0
    );
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn same_identity_consolidates_without_logs_and_preserves_generation_boundaries() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let c = pool.get().await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at,total_cost,requests,success_requests)
      VALUES('a-old','openai:a','openai','slot','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:30:00.000Z',100,10,10),
      ('a-current','openai:a','openai','slot','2026-12-24T00:30:00.000Z','2026-12-24T00:30:00.000Z','2026-12-24T00:30:00.000Z',5,1,1);").await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    drop(c);
    let row = store
        .credential_lifecycles()
        .get_active_by_slot("slot")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.total_cost, 105.0);
    assert_eq!(row.requests, 11);
    assert_eq!(row.loaded_at, "2026-12-24T00:00:00.000Z");
    assert_eq!(
        store
            .credential_lifecycles()
            .get("a-old")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        0.0
    );
    let c = pool.get().await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('b','openai:b','openai','slot','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z'),
      ('a-return','openai:a','openai','slot','2026-12-24T02:00:00.000Z','2026-12-24T02:00:00.000Z','2026-12-24T02:00:00.000Z');").await.unwrap();
    for (at, expected) in [
        ("2026-12-24T00:59:59.999Z", "a-current"),
        ("2026-12-24T02:00:00.000Z", "a-return"),
    ] {
        let id: String = c
            .query_one(
                "SELECT vm2_resolve_codex_lifecycle('slot','openai:a',NULL,$1)",
                &[&at],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(id, expected);
    }
    // A request beginning during B's generation is unassignable, never charged to returning A.
    let unknown: String = c
        .query_one(
            "SELECT vm2_resolve_codex_lifecycle('slot','openai:a',NULL,'2026-12-24T01:30:00.000Z')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_ne!(unknown, "a-return");
    assert_ne!(unknown, "a-current");
    drop(c);
    // ID-addressed legacy writes also follow the explicit consolidation alias.
    store
        .credential_lifecycles()
        .apply_deltas(&[serde_json::json!({"lifecycle_id":"a-old","total_cost":3})
            .as_object()
            .unwrap()
            .clone()])
        .await
        .unwrap();
    assert_eq!(
        store
            .credential_lifecycles()
            .get("a-current")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        108.0
    );
    assert_eq!(
        store
            .credential_lifecycles()
            .get("a-return")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        0.0
    );
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn committed_logs_account_without_sideband_atomically_and_survive_log_cleanup() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let mut c = pool.get().await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('a','openai:a','openai','slot','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z'),
      ('b','openai:b','openai','slot','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z'),
      ('a2','openai:a','openai','slot','2026-12-24T02:00:00.000Z','2026-12-24T02:00:00.000Z','2026-12-24T02:00:00.000Z');").await.unwrap();
    let insert="INSERT INTO usage_logs(id,request_id,vm_id,usage_account_id,created_at,duration_ms,status,total_cost,input_tokens,first_token_ms)
      VALUES('r','req','slot','openai:a','2026-12-24T02:10:00.000Z',4800000,200,12,100,0) ON CONFLICT(request_id) DO NOTHING";
    c.batch_execute(insert).await.unwrap();
    c.batch_execute(insert).await.unwrap();
    let tx = c.transaction().await.unwrap();
    tx.batch_execute("INSERT INTO usage_logs(id,request_id,vm_id,usage_account_id,created_at,status,total_cost) VALUES('rollback','rollback','slot','openai:a','2026-12-24T02:15:00.000Z',200,999)").await.unwrap();
    tx.rollback().await.unwrap();
    c.batch_execute("DELETE FROM usage_logs").await.unwrap();
    c.batch_execute(insert).await.unwrap(); // Tombstone must outlive request retention.
    assert_eq!(c.query_one("SELECT COUNT(*) FROM codex_lifecycle_accounted_events WHERE event_id='request:rollback'",&[]).await.unwrap().get::<_,i64>(0),0);
    drop(c);
    let a = store
        .credential_lifecycles()
        .get("a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.total_cost, 12.0);
    assert_eq!(a.requests, 1);
    assert_eq!(a.input_tokens, 100);
    assert_eq!(a.ttft_count, 1);
    assert_eq!(
        store
            .credential_lifecycles()
            .get("a2")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        0.0
    );
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn identified_first_traffic_replaces_only_auto_open_placeholder() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let c = pool.get().await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    c.query_one("SELECT vm2_resolve_codex_lifecycle('slot','openai:slot:slot',NULL,'2026-12-24T00:00:00.000Z')",&[]).await.unwrap();
    let a: String = c
        .query_one(
            "SELECT vm2_resolve_codex_lifecycle('slot','openai:a',NULL,'2026-12-24T00:01:00.000Z')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    drop(c);
    assert_eq!(
        store
            .credential_lifecycles()
            .get_active_by_slot("slot")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_id,
        a
    );
    let c = pool.get().await.unwrap();
    let other: String = c
        .query_one(
            "SELECT vm2_resolve_codex_lifecycle('slot','openai:b',NULL,'2026-12-24T00:02:00.000Z')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_ne!(other, a);
    drop(c);
    assert_eq!(
        store
            .credential_lifecycles()
            .get_active_by_slot("slot")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_id,
        a
    );
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn traffic_finishing_before_import_flush_is_adopted_without_losing_spend() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let c = pool.get().await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('old','openai:old','openai','slot','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z','2026-12-24T00:00:00.000Z');
      INSERT INTO usage_logs(id,request_id,vm_id,usage_account_id,created_at,status,total_cost)
      VALUES('r','r','slot','openai:new','2026-12-24T00:10:00.000Z',200,7);
      INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('new','openai:new','openai','slot','2026-12-24T00:11:00.000Z','2026-12-24T00:11:00.000Z','2026-12-24T00:11:00.000Z');").await.unwrap();
    drop(c);
    let current = store
        .credential_lifecycles()
        .get_active_by_slot("slot")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.lifecycle_id, "new");
    assert_eq!(current.total_cost, 7.0);
    let c = pool.get().await.unwrap();
    assert_eq!(
        c.query_one(
            "SELECT SUM(total_cost)::float8 FROM credential_lifecycles",
            &[]
        )
        .await
        .unwrap()
        .get::<_, f64>(0),
        7.0
    );
    drop(c);
    cleanup(pool, &schema, admin).await;
}

#[tokio::test]
async fn scheduler_queue_before_first_import_does_not_hide_completed_spend() {
    let Some((store, pool, schema, admin)) = setup().await else {
        return;
    };
    let c = pool.get().await.unwrap();
    c.batch_execute(REPAIR).await.unwrap();
    c.batch_execute("INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,loaded_at,created_at,updated_at)
      VALUES('a','openai:a','openai','slot','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z','2026-12-24T01:00:00.000Z');
      INSERT INTO usage_logs(id,request_id,vm_id,usage_account_id,created_at,duration_ms,status,total_cost)
      VALUES('r','r','slot','openai:a','2026-12-24T01:30:00.000Z',3600000,200,9);").await.unwrap();
    drop(c);
    assert_eq!(
        store
            .credential_lifecycles()
            .get_active_by_slot("slot")
            .await
            .unwrap()
            .unwrap()
            .total_cost,
        9.0
    );
    cleanup(pool, &schema, admin).await;
}
