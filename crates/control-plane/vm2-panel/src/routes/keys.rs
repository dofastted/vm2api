use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/quota-reconciliation").done(),
    post("/api/panel/quota-reconciliation").same_origin().done(),
    get("/api/panel/api-keys").done(),
    post("/api/panel/api-keys").done(),
    post("/api/panel/api-keys/scope-preview").done(),
    patch("/api/panel/api-keys/:id").done(),
    delete("/api/panel/api-keys/:id").done(),
    post("/api/panel/api-keys/:id/reset-quota").done(),
    post("/api/panel/api-keys/:id/reveal").done(),
    post("/api/panel/api-keys/:id/rotate").done(),
    get("/api/panel/api-keys/:id/stats").done(),
    get("/api/panel/api-endpoints").done(),
    post("/api/panel/api-endpoints").done(),
    post("/api/panel/api-endpoints/fetch-models").done(),
    patch("/api/panel/api-endpoints/:id").done(),
    delete("/api/panel/api-endpoints/:id").done(),
    post("/api/panel/api-endpoints/:id/fetch-models").done(),
    post("/api/panel/api-endpoints/:id/keys").done(),
    delete("/api/panel/api-endpoints/:id/keys/:keyId").done(),
    patch("/api/panel/api-endpoints/:id/keys/:keyId").done(),
    post("/api/panel/api/messages").done(),
    post("/api/panel/anthropic/messages").done(),
    get("/api/panel/integration/config").done(),
    put("/api/panel/integration/config").done(),
    get("/api/panel/integration/tokens").done(),
    post("/api/panel/integration/tokens").done(),
    patch("/api/panel/integration/tokens/:id").done(),
    delete("/api/panel/integration/tokens/:id").done(),
];

#[cfg(test)]
mod tests {
    use crate::auth::{AuthContext, AuthKind};
    use crate::config::{Env, PanelConfig};
    use crate::services::{NoSlots, PanelData};
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use axum::{
        Router,
        body::{Body, to_bytes},
    };
    use http::Request;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt;
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};

    async fn call(app: &Router, auth: AuthContext, body: Value) -> (u16, Value) {
        let mut headers = http::HeaderMap::new();
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        let meta = crate::handlers::RequestMeta {
            method: "POST".into(),
            raw_url: String::new(),
            path: String::new(),
            search: String::new(),
            headers: crate::node_headers::NodeHeaders::from_header_map(&headers),
            remote_addr: None,
            encrypted: false,
        };
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(if body.is_null() { "GET" } else { "POST" })
                    .uri("/api/panel/quota-reconciliation")
                    .extension(auth)
                    .extension(meta)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let data = to_bytes(response.into_body(), 65_536).await.unwrap();
        (status, serde_json::from_slice(&data).unwrap())
    }

    #[tokio::test]
    async fn quota_reconciliation_requires_admin_and_checks_owner() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let schema = format!(
            "reconcile_{}_{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        );
        let db = gateway_store::build_pg_pool(&url, 1).unwrap();
        let setup = db.get().await.unwrap();
        setup
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
        apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &MigrateOptions {
                source: MigrationSource::Embedded,
                lock_scope: LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let pool = gateway_store::build_pg_pool(&url, 5).unwrap();
        let c = pool.get().await.unwrap();
        c.batch_execute("INSERT INTO api_keys(id,name,key,status,quota_requests,quota_requests_used,quota_used,requests,created_at,updated_at)
            VALUES('key-a','Example','synthetic','active',10,3,1.25,3,'','');
            INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,dispatch_intent_at,terminal_delta,recover_after)
            VALUES ('req:old','key-a','old','legacy',now(),NULL,NULL),
                   ('req:terminal','key-a','terminal','legacy',now(),'{}',now()),
                   ('req:new','key-a','new','legacy',NULL,NULL,NULL)").await.unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        let app = crate::routes::router(
            PanelStateBuilder::new(
                PanelConfig::from_env(Env::from_pairs([])),
                Arc::new(MemorySettings::new()),
                Arc::new(MemoryUsers::new()),
                Arc::new(MemorySessions::new()),
            )
            .data(PanelData::new(store.clone(), Arc::new(NoSlots)))
            .build(),
        );
        let session = |role: &str| AuthContext {
            kind: AuthKind::Session,
            user: Some("operator".into()),
            role: Some(role.into()),
            ..AuthContext::master()
        };
        let admin = session("admin");
        let (status, list) = call(&app, admin.clone(), Value::Null).await;
        assert_eq!(status, 200, "{list}");
        assert_eq!(list["pending"], 0);
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["op_id"], "req:old");
        assert_eq!(list["items"][0]["state"], "uncertain");
        let release = json!({"op_id":"req:old","decision":"release"});
        for auth in [
            session("user"),
            session("super"),
            AuthContext::integration(),
            AuthContext::master(),
        ] {
            assert_eq!(call(&app, auth.clone(), Value::Null).await.0, 403);
            assert_eq!(call(&app, auth, release.clone()).await.0, 403);
        }
        assert_eq!(call(&app, admin.clone(), release).await.0, 409);
        assert_eq!(
            c.query_one("SELECT count(*) FROM request_quota_holds", &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            3
        );
        #[cfg(target_os = "linux")]
        {
            check_exit_and_replay(&app, &c, admin.clone(), pool).await;
            check_uncertain_owner(&app, &c, admin, &store).await;
        }
        setup
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    async fn check_uncertain_owner(
        app: &Router,
        c: &deadpool_postgres::Client,
        admin: AuthContext,
        store: &vm2_store::Store,
    ) {
        let live = gateway_store::request_owner_id();
        let foreign = format!(
            "q1.{}.{}",
            "0".repeat(32),
            live.splitn(3, '.').nth(2).unwrap()
        );
        assert_eq!(
            gateway_store::request_owner_state(Some(&foreign)),
            gateway_store::RequestOwnerState::Unknown
        );
        c.batch_execute("INSERT INTO api_keys(id,name,key,status,quota_requests,quota_requests_used,quota_used,requests,created_at,updated_at)
            VALUES('key-b','Other','synthetic-b','active',7,3,1.25,3,'','')").await.unwrap();
        c.execute("INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,dispatch_intent_at)
            VALUES ('req:foreign-a','key-b','a',$1,now()-interval '30 min'),
                   ('req:foreign-b','key-b','b',$1,now()-interval '31 min'),
                   ('req:recent','key-b','recent',$1,now()-interval '28 min'),
                   ('req:running','key-b','running',$2,now()-interval '2 days')", &[&foreign,&live]).await.unwrap();
        let list = call(app, admin.clone(), Value::Null).await.1;
        let summary = vm2_store::repos::quota_reconciliation::list(store, None, 0, true)
            .await
            .unwrap();
        assert_eq!(summary["pending"], 1);
        assert_eq!(summary["uncertain"], 4);
        assert_eq!(summary["uncertain_ready"], 2, "{summary}");
        let choose = |op: &str, decision: &str| json!({"op_id":op,"decision":decision,"allow_uncertain":true});
        let release = choose("req:foreign-a", "release");
        assert_eq!(
            call(app, AuthContext::integration(), release.clone())
                .await
                .0,
            403
        );
        let act = |body| call(app, admin.clone(), body);
        assert_eq!(
            act(json!({"op_id":"req:foreign-a","decision":"release"}))
                .await
                .0,
            409
        );
        assert_eq!(
            act(json!({"op_id":"req:foreign-a","decision":"release","allow_uncertain":false}))
                .await
                .0,
            409
        );
        let items = list["items"].as_array().unwrap();
        let item = |op: &str| items.iter().find(|i| i["op_id"] == op).unwrap();
        assert_eq!(list["uncertain"], 4);
        assert_eq!(item("req:foreign-a")["uncertain_resolvable"], true);
        assert_eq!(item("req:recent")["uncertain_resolvable"], false);
        assert!((1..=120).contains(&item("req:recent")["wait_seconds"].as_i64().unwrap()));
        assert!(items.iter().all(|i| i["op_id"] != "req:running"));
        for decision in ["release", "used"] {
            for op in ["req:recent", "req:running"] {
                assert_eq!(act(choose(op, decision)).await.0, 409);
            }
        }
        let counts = || async {
            let row = c.query_one("SELECT quota_requests_used,requests,quota_used=1.25,
                (SELECT count(*) FROM request_quota_holds WHERE api_key_id='key-b'),
                (SELECT count(*) FROM request_quota_reconciliation WHERE api_key_id='key-b' AND actor='operator'),
                (SELECT count(*) FROM billing_applied_ops WHERE api_key_id='key-b') FROM api_keys WHERE id='key-b'", &[]).await.unwrap();
            assert!(row.get::<_, bool>(2));
            let actual = (
                row.get::<_, i64>(0),
                row.get::<_, i64>(1),
                row.get::<_, i64>(3),
                row.get::<_, i64>(4),
                row.get::<_, i64>(5),
            );
            eprintln!("used, requests, held, receipts, billed = {actual:?}, quota_used=1.25");
            actual
        };
        assert_eq!(counts().await, (3, 3, 4, 0, 0));
        let first = act(release.clone()).await;
        assert_eq!(first.0, 200, "{first:?}");
        assert_eq!(act(release).await.1["replayed"], true);
        assert_eq!(act(choose("req:foreign-a", "used")).await.0, 409);
        assert_eq!(counts().await, (3, 3, 3, 1, 0));
        let used = choose("req:foreign-b", "used");
        let (a, b) = tokio::join!(act(used.clone()), act(used));
        assert_eq!((a.0, b.0), (200, 200));
        assert_ne!(a.1["replayed"], b.1["replayed"]);
        assert_eq!(counts().await, (4, 4, 2, 2, 1));
        let summary = vm2_store::repos::quota_reconciliation::list(store, Some("key-b"), 0, true)
            .await
            .unwrap();
        assert_eq!(summary["pending"], 0);
        assert_eq!(summary["uncertain"], 1);
        assert_eq!(summary["uncertain_ready"], 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn record_quota_owner() {
        println!("owner={}", gateway_store::request_owner_id());
    }

    #[cfg(target_os = "linux")]
    async fn check_exit_and_replay(
        app: &Router,
        c: &deadpool_postgres::Client,
        admin: AuthContext,
        pool: gateway_store::PgPool,
    ) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "routes::keys::tests::record_quota_owner",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(child.status.success());
        let output = String::from_utf8(child.stdout).unwrap();
        let dead = output
            .lines()
            .find_map(|s| s.strip_prefix("owner="))
            .unwrap();
        let live = gateway_store::request_owner_id();
        c.execute("INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,dispatch_intent_at)
                 VALUES ('req:live','key-a','draining',$1,now()-interval '2 days'),
                        ('req:one','key-a','one',$2,now()),('req:two','key-a','two',$2,now()),
                        ('req:late','key-a','late',$2,now())", &[&live,&dead]).await.unwrap();
        let list = call(app, admin.clone(), Value::Null).await.1;
        assert_eq!(list["pending"], 3, "{list}");
        assert_eq!(list["items"].as_array().unwrap().len(), 4);
        assert!(!list.to_string().contains("draining"));
        let act = |op: &str, decision: &str| {
            call(app, admin.clone(), json!({"op_id":op,"decision":decision}))
        };
        assert_eq!(act("req:live", "release").await.0, 409);
        c.batch_execute("UPDATE request_quota_holds SET terminal_delta='{}',recover_after=now() WHERE op_id='req:late';
            ALTER TABLE request_quota_reconciliation ADD CONSTRAINT fail_audit CHECK (false)").await.unwrap();
        assert_eq!(act("req:late", "used").await.0, 409);
        for decision in ["release", "used"] {
            assert_eq!(act("req:one", decision).await.0, 503);
        }
        assert_eq!(
            c.query_one("SELECT count(*) FROM request_quota_holds", &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            7
        );
        c.batch_execute("ALTER TABLE request_quota_reconciliation DROP CONSTRAINT fail_audit")
            .await
            .unwrap();
        for (op, decision, other) in [
            ("req:one", "release", "used"),
            ("req:two", "used", "release"),
        ] {
            let (a, b) = tokio::join!(act(op, decision), act(op, decision));
            assert_eq!((a.0, b.0), (200, 200), "{a:?} {b:?}");
            assert_ne!(a.1["replayed"], b.1["replayed"]);
            assert_eq!(act(op, other).await.0, 409);
        }
        assert!(c.query_one("SELECT quota_requests_used=4 AND requests=4 AND quota_used=1.25
            AND (SELECT count(*) FROM billing_applied_ops)=1
            AND (SELECT count(*) FROM request_quota_holds)=5
            AND (SELECT count(*) FROM request_quota_reconciliation WHERE actor='operator' AND resolved_at IS NOT NULL)=2
            FROM api_keys WHERE id='key-a'",&[]).await.unwrap().get::<_,bool>(0));
        use gateway_store::{
            AuthStore, AuthStoreConfig, BillingDelta, GatewayAuthStore, GatewayCache,
            GatewayCacheConfig, StoreDatabase,
        };
        let gateway = GatewayAuthStore::new(
            StoreDatabase::Postgres(pool),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig::default(),
        );
        for decision in ["release", "used"] {
            let handle = gateway
                .reserve_request_quota("key-a", "reused")
                .await
                .unwrap()
                .unwrap();
            let op: String = c.query_one("UPDATE request_quota_holds SET owner_id=$1 WHERE request_id='reused' RETURNING op_id", &[&dead]).await.unwrap().get(0);
            assert_eq!(act(&op, decision).await.0, 200);
            let result = handle
                .record_billing_delta(BillingDelta {
                    api_key_id: "key-a".into(),
                    requests: 1,
                    tokens_in: 50,
                    cost_usd: 0.75,
                    ..Default::default()
                })
                .await;
            assert_eq!(result.is_ok(), decision == "used", "{result:?}");
        }
        assert!(c.query_one("SELECT quota_requests_used=5 AND requests=5 AND quota_used=1.25 AND COALESCE(tokens_in,0)=0
            AND (SELECT count(*) FROM billing_applied_ops)=2
            AND (SELECT count(*) FROM request_quota_holds)=5
            FROM api_keys WHERE id='key-a'",&[]).await.unwrap().get::<_,bool>(0));

        c.batch_execute(
            "UPDATE api_keys SET quota_requests=11 WHERE id='key-a';
                         INSERT INTO api_keys(id,name,key,created_at,updated_at)
                         VALUES ('removed','Removed','synthetic-removed','','')",
        )
        .await
        .unwrap();
        c.execute("INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,dispatch_intent_at)
                   VALUES ('req:removed','removed','removed',$1,now()-interval '1 day'),
                          ('req:visible','key-a','visible',$1,now())", &[&dead]).await.unwrap();
        let before = call(app, admin.clone(), Value::Null).await.1;
        assert_eq!(before["pending"], 2);
        c.execute(
            "UPDATE api_keys SET deleted_at=now()::text WHERE id='removed'",
            &[],
        )
        .await
        .unwrap();
        let after = call(app, admin.clone(), Value::Null).await.1;
        assert_eq!(act("req:removed", "used").await.0, 409, "{after}");
        assert_eq!(act("req:removed", "release").await.0, 409);
        assert_eq!(after["pending"], 1);
        assert_eq!(after["items"].as_array().unwrap().len(), 2);
        assert_eq!(after["items"][0]["op_id"], "req:visible");
        assert!(
            c.query_one(
                "SELECT EXISTS (SELECT 1 FROM request_quota_holds WHERE op_id='req:removed')
            AND NOT EXISTS (SELECT 1 FROM billing_applied_ops WHERE op_id='req:removed')
            AND NOT EXISTS (SELECT 1 FROM request_quota_reconciliation WHERE op_id='req:removed')",
                &[]
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        );
    }
}
