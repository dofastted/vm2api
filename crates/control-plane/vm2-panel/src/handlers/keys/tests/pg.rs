use super::*;

/// Every request has read the key before any of them writes it.
#[tokio::test]
async fn concurrent_edits_keep_each_change_and_reject_the_same_setting() {
    use crate::config::{Env, PanelConfig};
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use axum::body::Body;
    use tower::ServiceExt as _;

    let Some(url) = gateway_store::test_pg_url() else {
        eprintln!("skip: VM2API_TEST_PG_URL not set");
        return;
    };
    let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let schema = format!("p0_keys_race_{}_{nanos}", std::process::id());
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
    let pool = gateway_store::build_pg_pool(&url, 8).unwrap();
    let db = pool.get().await.unwrap();
    db.batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    vm2_store::migrations::apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(url),
            ..Default::default()
        },
        &vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let app = crate::app::panel_app(
        PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-p0-keys-master")])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .data(PanelData::new(store.clone(), Arc::new(NoSlots)))
        .build(),
    );
    let patch = |body: Value| ("PATCH", "", body);
    let disable = || patch(json!({"status":"disabled"}));
    let rename = |name: &str| patch(json!({"name":name}));
    let race = async |seed: &str, meanwhile: &str, requests: Vec<(&str, &str, Value)>| {
        db.batch_execute(&format!(
            "DELETE FROM api_key_pool_bindings; DELETE FROM api_keys;
                 INSERT INTO api_keys(id,name,key,key_hash,status,quota,quota_used,updated_at)
                 VALUES ('k','before','hmac:fixture','fixture','active',10,4,'2020-01-01');
                 {seed}"
        ))
        .await
        .unwrap();
        let holder = pool.get().await.unwrap();
        holder
            .batch_execute("BEGIN; SELECT 1 FROM api_keys WHERE id='k' FOR UPDATE")
            .await
            .unwrap();
        let pid = holder.query_one("SELECT pg_backend_pid()", &[]).await;
        let pid: i32 = pid.unwrap().get(0);
        let mut replies = Vec::new();
        for (method, action, body) in requests {
            let request = http::Request::builder()
                .method(method)
                .uri(format!("/api/panel/api-keys/k{action}"))
                .header("authorization", "Bearer sk-p0-keys-master")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            replies.push(tokio::spawn(app.clone().oneshot(request)));
            // Queue it behind the ones before, so that they are served in this order.
            let queued = async || {
                let sql = "WITH RECURSIVE queue(pid) AS (SELECT $1::int UNION
                                 SELECT a.pid FROM pg_stat_activity a
                                 JOIN queue q ON q.pid = ANY(pg_blocking_pids(a.pid)))
                               SELECT count(*) - 1 FROM queue";
                let row = db.query_one(sql, &[&pid]).await.unwrap();
                row.get::<_, i64>(0) as usize
            };
            while !replies.last().unwrap().is_finished() && queued().await < replies.len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        holder
            .batch_execute(&format!("{meanwhile}; COMMIT"))
            .await
            .unwrap();
        let mut results = Vec::new();
        for reply in replies {
            let (status, _, _, body) = read_res(reply.await.unwrap().unwrap()).await;
            results.push((status.as_u16(), body["error"]["code"].clone()));
        }
        let key = store.api_keys().get_by_id("k").await.unwrap().unwrap();
        (results, key)
    };
    let ok = || (200, Value::Null);
    let conflict = || (409, json!("key_config_conflict"));

    // The key stays disabled, whichever of the two is written last.
    for requests in [
        vec![disable(), rename("new")],
        vec![rename("new"), disable()],
    ] {
        let (results, key) = race("", "", requests).await;
        assert_eq!(results, [ok(), ok()]);
        assert_eq!(key.name.as_deref(), Some("new"));
        assert_eq!(key.status.as_deref(), Some("disabled"));
    }
    // Both change the name: the second is told, instead of undoing the first.
    let (results, key) = race("", "", vec![rename("a"), rename("b")]).await;
    assert_eq!(results, [ok(), conflict()]);
    assert_eq!(key.name.as_deref(), Some("a"));
    // Who may use the key for what is checked as a whole, and edited as a whole.
    let requests = vec![
        patch(json!({"group_type":"gemini"})),
        patch(json!({"permission_tier":"tenant","owner_id":"u-b"})),
        rename("new"),
    ];
    let (results, key) = race("", "", requests).await;
    assert_eq!(results, [ok(), conflict(), ok()]);
    assert_eq!(key.group_type.as_deref(), Some("gemini"));
    assert_eq!(key.owner_id, None);
    assert_eq!(key.name.as_deref(), Some("new"));
    // So are its pools, although they are stored elsewhere.
    db.batch_execute(
        "INSERT INTO scheduler_pools(id,slug,name,created_at,updated_at)
             SELECT p,p,p,'2020-01-01','2020-01-01' FROM unnest(ARRAY['a','b','c']) p",
    )
    .await
    .unwrap();
    let pools = |ids: [&str; 2]| patch(json!({"allowed_pool_ids":ids}));
    let bound = "UPDATE api_keys SET default_pool_id='a', pool_binding_mode='strict_pool';
                     INSERT INTO api_key_pool_bindings(api_key_id,pool_id,is_default,created_at)
                     VALUES ('k','a',1,'2020-01-01')";
    let requests = vec![pools(["a", "b"]), pools(["a", "c"]), rename("new")];
    let (results, key) = race(bound, "", requests).await;
    assert_eq!(results, [ok(), conflict(), ok()]);
    assert_eq!(key.name.as_deref(), Some("new"));
    let kept = store.scheduler_pools().list_bindings_by_key("k").await;
    let kept: Vec<_> = kept.unwrap().into_iter().map(|b| b.pool_id).collect();
    assert_eq!(kept, ["a", "b"]);
    // Raising the limit frees an exhausted key, but not one disabled at the same time.
    let raise = || patch(json!({"quota_usd":100}));
    let exhausted = "UPDATE api_keys SET status='quota_exhausted', quota_used=12";
    let (results, key) = race(exhausted, "", vec![disable(), raise()]).await;
    assert_eq!(results, [ok(), ok()]);
    assert_eq!(key.status.as_deref(), Some("disabled"));
    assert_eq!(key.quota, Some(100.0));
    // A settlement in between exhausts the key. It must not refuse the edit nor lose usage.
    let settle = "UPDATE api_keys SET status='quota_exhausted', quota_used=12, requests=1,
                      updated_at='2999-01-01'";
    let reset = || ("POST", "/reset-quota", json!({}));
    for (request, status, used) in [
        (disable(), "disabled", 12.0),
        (rename("new"), "quota_exhausted", 12.0),
        (raise(), "active", 12.0),
        (reset(), "active", 0.0),
    ] {
        let (results, key) = race("", settle, vec![request]).await;
        assert_eq!(results, [ok()], "{status}");
        assert_eq!(key.status.as_deref(), Some(status));
        assert_eq!(key.quota_used, Some(used), "{status}");
        assert_eq!(key.requests, Some(1));
        assert_eq!(key.updated_at.as_deref(), Some("2999-01-01"));
    }
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn p0_admin_patch_scope_clears_pool_binding_and_invalidates_key_list_cache() {
    use crate::config::{Env, PanelConfig};
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use axum::body::Body;
    use http::Request;
    use tower::ServiceExt as _;

    let Some(base_url) = gateway_store::test_pg_url() else {
        eprintln!("skip: VM2API_TEST_PG_URL not set");
        return;
    };

    let schema = format!(
        "p0_keys_patch_inv_{}_{}",
        std::process::id(),
        crate::jscompat_local::now_ms() % 1_000_000
    );
    let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
    admin
        .get()
        .await
        .expect("admin conn")
        .batch_execute(&format!(r#"CREATE SCHEMA "{schema}""#))
        .await
        .expect("create schema");
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    vm2_store::migrations::apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(schema_url.clone()),
            ..Default::default()
        },
        &vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .expect("migrate");

    let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("pool");
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );

    let now_iso = crate::jscompat_local::iso_from_ms(store.now_ms());
    {
        let c = pool.get().await.expect("seed conn");
        c.execute(
            "INSERT INTO scheduler_pools (
                    id, slug, name, description, enabled, provider_scope, created_at, updated_at
                 ) VALUES (
                    'pool-strict-1', 'pool-strict-1', 'Strict Pool 1', '', 1, 'mixed', $1, $1
                 )",
            &[&now_iso],
        )
        .await
        .expect("seed pool");
        c.execute(
            "INSERT INTO api_keys (
                    id, name, key, status, max_concurrency, created_at, updated_at,
                    key_hash, key_prefix, key_suffix, user_id, group_type,
                    default_pool_id, vm_pool_id, pool_binding_mode
                 ) VALUES (
                    'k-strict-1', 'Strict Key', 'sk-vm-strict-0001', 'active', 10, $1, $1,
                    'hash-strict-1', 'sk-vm-', '0001', NULL, 'all',
                    'pool-strict-1', NULL, 'strict_pool'
                 )",
            &[&now_iso],
        )
        .await
        .expect("seed api_key");
        c.execute(
            "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at)
                 VALUES ('k-strict-1', 'pool-strict-1', 1, $1)",
            &[&now_iso],
        )
        .await
        .expect("seed api_key_pool_bindings");
    }

    struct OneOpenAiSlot;
    #[async_trait::async_trait]
    impl crate::services::SlotDirectory for OneOpenAiSlot {
        async fn list_views(&self) -> Vec<Value> {
            vec![json!({
                "id": "vm-openai-1",
                "platform": "openai",
                "kind": "codex",
                "status": "running",
            })]
        }
        async fn reclaim_assigned(&self, _owner_user_id: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    let config = PanelConfig::from_env(Env::from_pairs([
        ("KIN_API_KEY", "sk-p0-keys-master"),
        ("VM2API_ADMIN_USER", "admin"),
        ("VM2API_ADMIN_PASSWORD", "test-pass-123"),
    ]));
    let mut panel = PanelData::new(store.clone(), Arc::new(OneOpenAiSlot));
    panel.default_key_concurrency = 17.;
    panel.key_snapshot = Some(Arc::new(|| {
        let account = json!({"node_key":"codex_vm:vm-openai-1","node_id":"vm-openai-1","node_type":"codex_vm","provider":"openai"});
        let channel = json!({"node_key":"api_endpoint:paid","node_id":"paid","node_type":"api_endpoint","provider":"openai"});
        serde_json::from_value(json!({"nodes":[account,channel],"pools":[
            {"id":"__virtual_codex__","members":[account]},
            {"id":"pool-strict-1","members":[account,channel]}
        ]}))
        .unwrap()
    }));
    let state = PanelStateBuilder::new(
        config,
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .data(panel)
    .build();
    let app = crate::app::panel_app(state.clone());

    let get_req = || {
        Request::builder()
            .method("GET")
            .uri("/api/panel/api-keys")
            .header("authorization", "Bearer sk-p0-keys-master")
            .body(Body::empty())
            .unwrap()
    };
    let (st1, cs1, _, b1) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(cs1, "miss");
    assert_eq!(b1["keys"][0]["id"], "k-strict-1");
    assert_eq!(b1["keys"][0]["pool_binding_mode"], "strict_pool");
    assert_eq!(b1["keys"][0]["default_pool_id"], "pool-strict-1");
    assert_eq!(b1["keys"][0]["allowed_pool_ids"], json!(["pool-strict-1"]));

    let (st2, cs2, _, b2) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(cs2, "hit");
    assert_eq!(b2["keys"][0]["pool_binding_mode"], "strict_pool");

    let patch_req = Request::builder()
        .method("PATCH")
        .uri("/api/panel/api-keys/k-strict-1")
        .header("authorization", "Bearer sk-p0-keys-master")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "group_type": "openai",
                "allowed_vms": ["vm-openai-1"],
            }))
            .unwrap(),
        ))
        .unwrap();
    let (st_p, _, _, bp) = read_res(app.clone().oneshot(patch_req).await.unwrap()).await;
    assert_eq!(st_p, StatusCode::OK, "patch response: {bp}");
    assert_eq!(bp["item"]["group_type"], "openai");
    assert_eq!(bp["item"]["allowed_vms"], json!(["vm-openai-1"]));
    assert_eq!(bp["item"]["pool_binding_mode"], "legacy_scope");
    assert!(bp["item"]["default_pool_id"].is_null());
    assert_eq!(bp["item"]["allowed_pool_ids"], json!([]));

    let (st3, cs3, _, b3) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(
        cs3, "miss",
        "PATCH /api/panel/api-keys/:id must invalidate key_list_cache via panel namespace"
    );
    assert_eq!(b3["keys"][0]["id"], "k-strict-1");
    assert_eq!(b3["keys"][0]["group_type"], "openai");
    assert_eq!(b3["keys"][0]["allowed_vms"], json!(["vm-openai-1"]));
    assert_eq!(b3["keys"][0]["pool_binding_mode"], "legacy_scope");
    assert!(b3["keys"][0]["default_pool_id"].is_null());
    assert_eq!(b3["keys"][0]["allowed_pool_ids"], json!([]));
    assert_eq!(b3["keys"][0]["scope_summary"]["kind"], "legacy");
    assert_eq!(
        b3["keys"][0]["scope_summary"]["conversion"]["accounts_added"],
        0
    );

    let send = |method: &str, path: &str, input: Value| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer sk-p0-keys-master")
            .header("content-type", "application/json")
            .body(Body::from(input.to_string()))
            .unwrap();
        let app = app.clone();
        async move { read_res(app.oneshot(request).await.unwrap()).await }
    };
    let path = "/api/panel/api-keys";
    let (status, _, _, _) =
        send("POST", path, json!({"access_mode":"scoped","platforms":[]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let payload = json!({
        "access_mode":"scoped", "platforms":["google","openai"],
        "allowed_pool_ids":["pool-strict-1"],
        "rate_limit_5h":2, "rate_limit_1d":3, "rate_limit_7d":4
    });
    let (status, _, _, created) = send("POST", path, payload).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let key = &created["item"];
    assert_eq!(key["access_mode"], "scoped");
    assert_eq!(key["scope_summary"]["account_count"], 1);
    assert_eq!(key["scope_summary"]["channel_count"], 1);
    assert_eq!(key["max_concurrency"], 17);
    assert_eq!(key["platforms"], json!(["google", "openai"]));
    assert_eq!(key["allowed_pool_ids"], json!(["pool-strict-1"]));
    assert!(key["default_pool_id"].is_null());
    let id = key["id"].as_str().unwrap();
    let token = key["key"].as_str().unwrap();
    let digest = hash_key("sk-p0-keys-master", token);
    let db = pool.get().await.unwrap();
    assert!(
        db.query_opt(
            "SELECT id FROM api_keys k WHERE k.key_hash = $1 AND k.deleted_at IS NULL LIMIT 1",
            &[&digest]
        )
        .await
        .unwrap()
        .is_none()
    );
    use gateway_store::{
        AuthStore, AuthStoreConfig, GatewayAuthStore, GatewayCache, StoreDatabase,
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let cache = Arc::new(
        GatewayCache::connect(gateway_store::GatewayCacheConfig {
            key_prefix: format!("{schema}:"),
            redis_url: redis_url.clone(),
            ..Default::default()
        })
        .await,
    );
    store
        .cache()
        .bridge_gateway(cache.clone(), StoreDatabase::Postgres(pool.clone()));
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pool.clone()),
        cache.clone(),
        AuthStoreConfig {
            hash_secret: Some("sk-p0-keys-master".into()),
            ..Default::default()
        },
    );
    let loaded = auth.authenticate_api_key(token).await.unwrap().unwrap();
    assert_eq!(loaded.policy_str("access_mode"), Some("scoped"));
    assert_eq!(loaded.allowed_pool_ids, ["pool-strict-1"]);
    let cache_key = format!("apikey:auth:v2:{digest}");
    let cached = cache.get_l1_raw(&cache_key).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&cached).unwrap()["v"], 4);
    assert_eq!(
        auth.authenticate_api_key(token)
            .await
            .unwrap()
            .unwrap()
            .allowed_pool_ids,
        loaded.allowed_pool_ids
    );
    assert!(Arc::ptr_eq(&cached, &cache.get_l1_raw(&cache_key).unwrap()));
    if redis_url.is_some() {
        assert!(cache.delete_l1(&cache_key));
        let before = cache.l2_hit_count();
        let hit = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert_eq!(hit.allowed_pool_ids, loaded.allowed_pool_ids);
        assert_eq!(cache.l2_hit_count(), before + 1);
    }
    let (_, _, _, default_created) = send("POST", path, json!({"access_mode":"all"})).await;
    let default_id = default_created["item"]["id"].as_str().unwrap();
    let default_token = default_created["item"]["key"].as_str().unwrap();
    let default_url = format!("{path}/{default_id}");
    let legacy_lookup = async |plain: &str| {
        let digest = hash_key("sk-p0-keys-master", plain);
        let row = db.query_opt("SELECT pool_binding_mode,category,group_type,default_pool_id FROM api_keys WHERE key_hash=$1 AND deleted_at IS NULL LIMIT 1", &[&digest]).await.unwrap()?;
        assert_eq!(row.get::<_, String>(0), "legacy_scope");
        assert_eq!(row.get::<_, String>(1), "oauth");
        assert_eq!(row.get::<_, String>(2), "all");
        assert!(row.get::<_, Option<String>>(3).is_none());
        Some(())
    };
    assert!(legacy_lookup(default_token).await.is_some());
    db.batch_execute(r#"INSERT INTO settings(key,value) VALUES ('risk_audit_policy','{"downgrade_pool":"pool-strict-1"}')
              ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value"#).await.unwrap();
    assert!(legacy_lookup(default_token).await.is_some());
    db.batch_execute(
        "INSERT INTO scheduler_pool_members(pool_id,node_type,node_id,created_at,updated_at)
            VALUES ('pool-strict-1','api_endpoint','paid','now','now')",
    )
    .await
    .unwrap();
    assert!(legacy_lookup(default_token).await.is_none());
    assert_eq!(
        auth.authenticate_api_key(default_token)
            .await
            .unwrap()
            .unwrap()
            .policy_str("access_mode"),
        Some("all")
    );
    db.batch_execute("DELETE FROM settings WHERE key='risk_audit_policy'")
        .await
        .unwrap();
    assert!(legacy_lookup(default_token).await.is_some());
    let user_patch = |id: &str, patch: Value| {
        update_key(
            State(state.clone()),
            Extension(session_auth("alice", "user", "u-a")),
            Extension(meta_with("", None)),
            None,
            Path(id.to_owned()),
            Body::from(patch.to_string()),
        )
    };
    db.execute(
        "UPDATE api_keys SET user_id='u-a' WHERE id IN ($1,$2)",
        &[&id, &default_id],
    )
    .await
    .unwrap();
    let renamed = user_patch(id, json!({"name":"alice"})).await;
    let (_, _, _, all) = read_res(user_patch(default_id, json!({"name":"all"})).await).await;
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(all["item"]["access_mode"], "all");
    assert_eq!(all["item"]["platforms"], json!([]));
    let (_, _, _, renamed) = read_res(renamed).await;
    assert_eq!(renamed["item"]["platforms"], key["platforms"]);
    assert_eq!(renamed["item"]["allowed_pool_ids"], key["allowed_pool_ids"]);
    assert_eq!(
        user_patch(id, json!({"platforms":["openai"]}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    db.execute(
        "UPDATE api_keys SET user_id=NULL WHERE id IN ($1,$2)",
        &[&id, &default_id],
    )
    .await
    .unwrap();
    let default_auth = async || {
        auth.authenticate_api_key(default_token)
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(default_auth().await.policy_str("access_mode"), Some("all"));
    for (patch, rollback) in [
        (
            json!({"access_mode":"scoped","platforms":["openai"]}),
            false,
        ),
        (json!({"access_mode":"all"}), true),
        (json!({"allowed_pool_ids":["pool-strict-1"]}), false),
        (json!({"allowed_pool_ids":[]}), true),
    ] {
        let (status, _, _, saved) = send("PATCH", &default_url, patch).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(legacy_lookup(default_token).await.is_some(), rollback);
        let fresh = default_auth().await;
        assert_eq!(
            json!(fresh.policy_str("access_mode")),
            saved["item"]["access_mode"]
        );
        assert_eq!(
            json!(fresh.allowed_pool_ids),
            saved["item"]["allowed_pool_ids"]
        );
    }
    for bind in [true, false, true] {
        store
            .scheduler_pools()
            .change_resource_binding(default_id, "pool-strict-1", bind, true)
            .await
            .unwrap()
            .publish(store.cache().as_ref());
        assert_eq!(legacy_lookup(default_token).await.is_some(), !bind);
        assert_eq!(
            default_auth().await.allowed_pool_ids.len(),
            usize::from(bind)
        );
    }
    let url = format!("{path}/{id}");
    let (status, _, _, saved) = send(
        "PATCH",
        &url,
        json!({"name":"renamed","group_id":1,"expires_at":"2030-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["item"]["name"], "renamed");
    assert_eq!(saved["item"]["platforms"], key["platforms"]);
    assert_eq!(saved["item"]["rate_limit_7d"].as_f64(), Some(4.0));
    let (status, _, _, _) =
        send("PATCH", &url, json!({"platforms":[],"allowed_pool_ids":[]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _, _) = send("PATCH", &url, json!({"platforms":[]})).await;
    assert_eq!(status, StatusCode::OK);
    let pool_only = auth.authenticate_api_key(token).await.unwrap().unwrap();
    assert_eq!(pool_only.allowed_pool_ids, ["pool-strict-1"]);
    assert!(pool_only.policy_string_list("platforms").is_empty());
    store
        .scheduler_pools()
        .change_resource_binding(id, "pool-strict-1", false, false)
        .await
        .unwrap()
        .publish(store.cache().as_ref());
    let empty = auth.authenticate_api_key(token).await.unwrap().unwrap();
    assert!(empty.allowed_pool_ids.is_empty());
    assert_eq!(empty.policy_str("access_mode"), Some("scoped"));
    assert!(empty.policy_string_list("platforms").is_empty());
    store
        .scheduler_pools()
        .change_resource_binding(id, "pool-strict-1", true, true)
        .await
        .unwrap()
        .publish(store.cache().as_ref());
    db.execute("INSERT INTO scheduler_pools(id,slug,name,created_at,updated_at) VALUES('target','target','target','now','now')", &[]).await.unwrap();
    db.batch_execute(
            "INSERT INTO api_keys(id,name,key,status,max_concurrency,created_at,updated_at,key_hash,key_prefix,key_suffix,group_type,vm_pool_id)
             VALUES ('legacy-direct','legacy','legacy-test','active',1,'now','now','legacy-test','leg','test','all','pool-strict-1')",
        ).await.unwrap();
    let pools = store.scheduler_pools();
    assert_eq!(pools.count_bound_keys("pool-strict-1").await.unwrap(), 3);
    assert!(matches!(
        pools.remove_with_options("pool-strict-1", false, None).await,
        Err(e) if e.code() == Some("scheduler_pool_in_use")
    ));
    assert!(matches!(
        pools.change_legacy_binding(id, "target", true, true, None).await,
        Err(e) if e.code() == Some("key_config_conflict")
    ));
    store
        .scheduler_pools()
        .force_remove("pool-strict-1", Some("target"))
        .await
        .unwrap()
        .publish(store.cache().as_ref());
    let after_delete = auth.authenticate_api_key(token).await.unwrap().unwrap();
    assert!(after_delete.allowed_pool_ids.is_empty());
    assert!(after_delete.default_bound_pool_id().is_none());
    assert!(legacy_lookup(token).await.is_none());
    assert!(legacy_lookup(default_token).await.is_some());
    assert!(default_auth().await.allowed_pool_ids.is_empty());
    let migrated = pools.list_bindings_by_key("legacy-direct").await.unwrap();
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].pool_id, "target");
    assert!(migrated[0].is_default);
    for bind in [false, true, false] {
        let bindings = pools
            .change_legacy_binding("legacy-direct", "target", bind, true, None)
            .await
            .unwrap()
            .publish(store.cache().as_ref());
        assert_eq!(bindings.len(), usize::from(bind));
    }
    let (status, _, _, rotated) = send("POST", &format!("{default_url}/rotate"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert!(
        legacy_lookup(rotated["item"]["key"].as_str().unwrap())
            .await
            .is_some()
    );
    assert!(
        auth.authenticate_api_key(default_token)
            .await
            .unwrap()
            .is_none()
    );
    let (status, _, _, converted) = send(
        "PATCH",
        "/api/panel/api-keys/k-strict-1",
        json!({"access_mode":"all"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{converted}");
    assert_eq!(converted["item"]["allowed_vms"], json!([]));
    assert_eq!(converted["item"]["scope_summary"]["channel_count"], 0);
    assert_eq!(converted["item"]["scope_summary"]["account_count"], 1);
    let preview = "/api/panel/api-keys/scope-preview";
    for selection in [
        json!({"access_mode":"all"}),
        json!({"access_mode":"scoped","platforms":["openai"]}),
        json!({"access_mode":"scoped","platforms":["google"]}),
        json!({"access_mode":"scoped","platforms":[],"allowed_pool_ids":["target"]}),
    ] {
        let mut query = selection.clone();
        query["key_id"] = json!(id);
        query["platforms"] = selection.get("platforms").cloned().unwrap_or(json!([]));
        query["allowed_pool_ids"] = selection
            .get("allowed_pool_ids")
            .cloned()
            .unwrap_or(json!([]));
        let (status, _, _, seen) = send("POST", preview, query.clone()).await;
        assert_eq!(status, StatusCode::OK, "{seen}");
        query.as_object_mut().unwrap().remove("key_id");
        let (status, _, _, saved) = send("PATCH", &url, query).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        for field in ["account_count", "channel_count"] {
            assert_eq!(
                seen[field], saved["item"]["scope_summary"][field],
                "{selection}"
            );
        }
    }
    let (status, _, _, empty) = send(
        "POST",
        preview,
        json!({"access_mode":"scoped","platforms":[]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["account_count"], 0);
    assert_eq!(
        empty["platforms"],
        json!({"anthropic":0,"openai":1,"google":0})
    );
    let _ = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
    send("POST", preview, json!({"access_mode":"all"})).await;
    let (_, cache, _, _) = read_res(app.clone().oneshot(get_req()).await.unwrap()).await;
    assert_eq!(cache, "hit", "a preview must not clear the key list cache");
    let as_user = |input: Value| {
        resources::preview(
            State(state.clone()),
            Extension(session_auth("alice", "user", "u-a")),
            Body::from(input.to_string()),
        )
    };
    assert_eq!(
        as_user(json!({"key_id":id,"access_mode":"all"}))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let (status, _, _, own) =
        read_res(as_user(json!({"access_mode":"all","owner_id":"u-b"})).await).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert!(own["account_count"].is_null(), "unknown owner role: {own}");
    assert_eq!(own["platforms"], json!({"anthropic":null,"openai":null}));
    let reset = json!({"access_mode":"all","platforms":[],"allowed_pool_ids":[]});
    assert_eq!(send("PATCH", &url, reset).await.0, StatusCode::OK);
    db.batch_execute("ALTER TABLE api_key_pool_bindings ADD CHECK (pool_id <> 'target')")
        .await
        .unwrap();
    let fail = json!({"name":"must roll back", "access_mode":"all", "allowed_pool_ids":["target"]});
    assert!(!send("POST", path, fail.clone()).await.0.is_success());
    assert!(!send("PATCH", &url, fail).await.0.is_success());
    assert!(
        db.query_opt("SELECT id FROM api_keys WHERE name='must roll back'", &[])
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .api_keys()
            .get_by_id(id)
            .await
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("renamed")
    );

    use vm2_store::repos::api_keys::{KeyMutation, KeyWriteHook};
    struct Hook {
        reject: bool,
        committed: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl KeyWriteHook for Hook {
        fn before_in_tx<'a>(
            &'a self,
            tx: &'a tokio_postgres::Transaction<'_>,
            op: KeyMutation,
            key: &'a ApiKeyRecord,
        ) -> vm2_store::repos::api_keys::KeyHookFuture<'a> {
            Box::pin(async move {
                if op == KeyMutation::Update && self.reject {
                    let old = tx
                        .query_one("SELECT name FROM api_keys WHERE id=$1", &[&key.id])
                        .await?
                        .get::<_, String>(0);
                    assert_eq!(old, "prepared");
                }
                Ok(())
            })
        }
        fn in_tx<'a>(
            &'a self,
            tx: &'a tokio_postgres::Transaction<'_>,
            op: KeyMutation,
            key: &'a ApiKeyRecord,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = vm2_store::error::Result<()>> + Send + 'a>,
        > {
            Box::pin(async move {
                let n = tx
                    .execute(
                        "INSERT INTO ext_key_events SELECT id, name FROM api_keys WHERE id=$1",
                        &[&key.id],
                    )
                    .await?;
                assert_eq!(n, 1);
                if self.reject {
                    return Err(vm2_store::StoreError::rejected(
                        "policy_rejected",
                        "rejected",
                    ));
                }
                assert!(matches!(
                    op,
                    KeyMutation::Create | KeyMutation::Update | KeyMutation::Delete
                ));
                Ok(())
            })
        }
        fn after_commit(&self, _: &str, _: KeyMutation) {
            self.committed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    struct ExtensionProbe(Arc<std::sync::atomic::AtomicUsize>);
    impl crate::ext::PanelExtension for ExtensionProbe {
        fn key_view(&self, _: &AuthContext, meta: &RequestMeta) -> Option<crate::ext::KeyView> {
            if meta.search != "?probe" {
                return None;
            }
            Some(Box::new(|row| {
                row["decorated"] = json!(true);
                row["name"] == "prepared"
            }))
        }
        fn prepare_key(
            &self,
            _: crate::ext::KeyWriteContext<'_>,
            body: &mut Value,
        ) -> Result<Option<Arc<dyn KeyWriteHook>>, KeyError> {
            let reject = body["name"] == "rollback";
            if body["name"] == "prepare" {
                body["name"] = json!("prepared");
            }
            Ok(Some(Arc::new(Hook {
                reject,
                committed: self.0.clone(),
            })))
        }
    }
    db.batch_execute("CREATE TABLE ext_key_events(id text, name text)")
        .await
        .unwrap();
    let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([("KIN_API_KEY", "sk-p0-keys-master")])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .extension(Arc::new(ExtensionProbe(commits.clone())))
    .data(PanelData::new(store.clone(), Arc::new(OneOpenAiSlot)))
    .build();
    let hooked = crate::app::panel_app(state);
    let change = |method: &str, path: &str, body: Value| {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer sk-p0-keys-master")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = hooked.clone();
        async move { read_res(router.oneshot(req).await.unwrap()).await }
    };
    let (status, _, _, created) = change(
        "POST",
        path,
        json!({"name":"prepare","access_mode":"scoped","platforms":["openai"]}),
    )
    .await;
    assert!(status.is_success(), "{}", created["error"]);
    let hook_id = created["item"]["id"].as_str().unwrap();
    let hook_path = format!("{path}/{hook_id}");
    let (_, _, _, filtered) = change("GET", &format!("{path}?probe"), json!({})).await;
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["keys"][0]["decorated"], true);
    let (_, _, _, normal) = change("GET", path, json!({})).await;
    assert!(
        normal["keys"]
            .as_array()
            .unwrap()
            .iter()
            .all(|key| key.get("decorated").is_none())
    );
    assert!(
        !change("PATCH", &hook_path, json!({"name":"rollback"}))
            .await
            .0
            .is_success()
    );
    assert_eq!(
        store
            .api_keys()
            .get_by_id(hook_id)
            .await
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("prepared")
    );
    assert!(
        change("PATCH", &hook_path, json!({"name":"updated"}))
            .await
            .0
            .is_success()
    );
    db.execute(
        "INSERT INTO request_quota_holds (op_id, api_key_id, request_id, dispatch_intent_at)
             VALUES ('req:delete', $1, 'delete', clock_timestamp())",
        &[&hook_id],
    )
    .await
    .unwrap();
    let mut gateway = admin.get().await.unwrap();
    gateway
        .batch_execute(&format!(r#"SET search_path TO "{schema}""#))
        .await
        .unwrap();
    let tx = gateway.transaction().await.unwrap();
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:'||$1::text,0))",
        &[&hook_id],
    )
    .await
    .unwrap();
    tx.execute(
        "SELECT 1 FROM api_keys WHERE id=$1 FOR KEY SHARE",
        &[&hook_id],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO request_quota_holds (op_id, api_key_id, request_id, hold_xid)
             VALUES ('req:open', $1, 'open', pg_current_xact_id())",
        &[&hook_id],
    )
    .await
    .unwrap();
    let delete = tokio::spawn(change("DELETE", &hook_path, json!({})));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted
                     AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))",
                &[],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("removal must wait for the open reservation");
    tx.commit().await.unwrap();
    gateway.batch_execute("RESET search_path").await.unwrap();
    drop(gateway);
    let (status, _, _, deleted) = delete.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert!(store.api_keys().get_by_id(hook_id).await.unwrap().is_none());
    assert!(
        db.query_opt(
            "SELECT 1 FROM request_quota_holds WHERE api_key_id=$1",
            &[&hook_id],
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(commits.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(
        db.query_one("SELECT count(*) FROM ext_key_events", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        3
    );

    for (id, setup, first, then) in [
        (
            "k-legacy",
            "",
            "SELECT 1 FROM api_keys WHERE id='k-legacy' FOR NO KEY UPDATE",
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:legacy','k-legacy','legacy')",
        ),
        (
            "k-settle",
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:settle','k-settle','settle')",
            "DELETE FROM request_quota_holds WHERE op_id='req:settle'",
            "UPDATE api_keys SET quota_requests_used=1 WHERE id='k-settle'",
        ),
    ] {
        db.execute(
            "INSERT INTO api_keys (id, name, key, created_at, updated_at)
                 VALUES ($1, $1, $1, $2, $2)",
            &[&id, &now_iso],
        )
        .await
        .unwrap();
        db.batch_execute(setup).await.unwrap();
        let gateway = admin.get().await.unwrap();
        gateway
            .batch_execute(&format!(r#"SET search_path TO "{schema}"; BEGIN; {first}"#))
            .await
            .unwrap();
        let pid: i32 = gateway
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        let remover = store.clone();
        let delete = tokio::spawn(async move { remover.api_keys().remove(id).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !db
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE $1 = ANY(pg_blocking_pids(pid)))",
                    &[&pid],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("removal must wait for the holder");
        let held = gateway.batch_execute(then).await;
        gateway
            .batch_execute("COMMIT; RESET search_path")
            .await
            .unwrap();
        let removed = delete.await.unwrap();
        assert!(held.is_ok(), "{id} holder: {held:?}");
        assert!(matches!(removed, Ok(true)), "{id} removal: {removed:?}");
    }

    db.batch_execute(
            "UPDATE api_keys SET quota_requests=3, quota_requests_used=0 WHERE id='k-strict-1';
             INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until,hold_xid)
             VALUES ('req:r1','k-strict-1','r1','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id()),
                    ('req:r2','k-strict-1','r2','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id()),
                    ('req:r3','k-strict-1','r3','gone',clock_timestamp()+interval '1 hour',pg_current_xact_id())",
        )
        .await
        .unwrap();
    db.batch_execute(
        "UPDATE request_quota_holds SET prepare_until=NULL, dispatch_intent_at=clock_timestamp()
              WHERE op_id IN ('req:r2','req:r3');
             UPDATE api_keys SET quota_requests_used=2 WHERE id='k-strict-1'",
    )
    .await
    .unwrap();
    let debt =
        "SELECT string_agg(op_id||':'||(dispatch_intent_at IS NOT NULL)::text, ',' ORDER BY op_id)
                      FROM request_quota_holds WHERE api_key_id='k-strict-1'";
    let before: String = db.query_one(debt, &[]).await.unwrap().get(0);
    assert_eq!(before, "req:r1:false,req:r2:true,req:r3:true");
    let file = std::env::temp_dir().join(format!("{schema}.pg.ndjson.gz"));
    crate::backup::dump_pg_logical_ndjson_gz(&store, &file, store.now_ms())
        .await
        .unwrap();
    crate::backup::restore_pg_logical_ndjson_gz(&store, &file)
        .await
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    let after: Option<String> = db.query_one(debt, &[]).await.unwrap().get(0);
    assert_eq!(after.as_deref(), Some(before.as_str()));
    assert_eq!(
        db.execute(
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 VALUES ('req:r4','k-strict-1','r4')",
            &[],
        )
        .await
        .unwrap(),
        0
    );

    if let Ok(c) = admin.get().await {
        let _ = c
            .batch_execute(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
            .await;
    }
}
