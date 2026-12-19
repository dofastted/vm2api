use super::fixtures::TempDir;
use super::fixtures::http::resp_json_and_status;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, request::Builder};
use gateway_bin::{
    DataplaneMode, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{
    DbBackend, FleetSnapshotStore, KeyMode, VmRuntimeRecord, hmac_sha256_hex,
    resolve_api_key_hash_secret,
};
use scheduler_core::{EngineOptions, SchedulerEngine};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const IMAGE: &str = "sk-vm-image-test";
const STANDARD: &str = "sk-vm-standard-test";
const MIGRATION: &str = include_str!("../../../../../migrations/042_api_keys_image_policy.sql");

struct ImageFleet(Arc<dyn FleetSnapshotStore>);

impl FleetSnapshotStore for ImageFleet {
    fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
        self.0.routing()
    }
    fn get_vm(&self, id: &str) -> Option<Arc<VmRuntimeRecord>> {
        let kind = match id {
            "g" => "gemini_env",
            "o" | "free" => "codex_vm",
            _ => return None,
        };
        Some(Arc::new(VmRuntimeRecord {
            vm_id: id.into(),
            node_key: format!("{kind}:{id}").into(),
            schedulable: true,
            account_id: Some(format!("account-{id}").into()),
            plan_tier: Some(if id == "free" { "free" } else { "plus" }.into()),
            ..Default::default()
        }))
    }
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        ["o", "g", "free"]
            .into_iter()
            .filter_map(|id| self.get_vm(id))
            .collect()
    }
    fn get_api_endpoint(&self, id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
        self.0.get_api_endpoint(id)
    }
    fn read_token_cached(
        &self,
        path: &std::path::Path,
    ) -> Result<Arc<str>, gateway_store::StoreError> {
        self.0.read_token_cached(path)
    }
}

fn image_topology(engine: &SchedulerEngine, mixed: bool) {
    let member = |kind: &str, id: &str| json!({"node_key":format!("{kind}:{id}"),"node_type":kind,"node_id":id});
    let o = member("codex_vm", "o");
    let g = member("gemini_env", "g");
    let free = member("codex_vm", "free");
    let pools = if mixed {
        json!([{"id":"p1","members":[o,g,free]}])
    } else {
        json!([
            {"id":"p1","provider_scope":"openai","members":[o,free]},
            {"id":"p2","provider_scope":"google","members":[g],"allowed_models":["nano-banana-2"]},
            {"id":"p3","members":[free]}, {"id":"p4","enabled":false,"members":[o]}
        ])
    };
    let mut nodes = vec![o, g, free];
    for n in &mut nodes {
        if n["node_id"] == "g" {
            n["provider"] = json!("google");
            n["supported_models"] = json!(["nano-banana-2"]);
        } else {
            n["provider"] = json!("openai");
            n["plan_tier"] = json!("plus");
        }
    }
    let version = engine.config_snapshot().config_version() + 1;
    assert!(
        engine
            .sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: version,
                config_snapshot: serde_json::from_value(
                    json!({"config_version":version,"pools":pools,"nodes":nodes})
                )
                .unwrap(),
            })
            .applied
    );
}

#[test]
fn google_seed_matches_image_registry() {
    let seed = vm2_catalog::gemini::seed("2026-12-19T00:00:00Z");
    for spec in gateway_ir::IMAGE_MODELS
        .iter()
        .filter(|m| m.provider == gateway_ir::ImageProvider::Google)
    {
        let row = &seed["models"][spec.id];
        assert_eq!(row["id"], spec.id);
        assert_eq!(row["display_name"], spec.display_name);
        assert_eq!(row["aliases"], json!(spec.aliases));
        assert_eq!(row["sort"], spec.sort);
    }
}

async fn seed(pg: &TestPg) {
    seed_e2e_pg(&pg.pool, STANDARD, "http://127.0.0.1:1").await;
    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute("UPDATE api_keys SET allowed_models = 'legacy,not-json'")
        .await
        .unwrap();
    client.batch_execute(MIGRATION).await.unwrap();
    let row = client
        .query_one(
            "SELECT key_mode, allowed_models, image_billing IS NULL FROM api_keys",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "standard");
    assert_eq!(row.get::<_, String>(1), "legacy,not-json");
    assert!(row.get::<_, bool>(2));
    let hash = hmac_sha256_hex(
        resolve_api_key_hash_secret(None).as_bytes(),
        IMAGE.as_bytes(),
    );
    client
        .execute(
            r#"INSERT INTO api_keys (id, key, key_hash, key_mode, allowed_models,
                                 pool_binding_mode, default_pool_id, image_billing, rpm)
           VALUES ('images', 'redacted', $1, 'image_only',
                   '["gpt-image-2.6-flare","gemini-3.1-flash-image","gpt-image-2"]',
                   'strict_pool', 'p1', '{"mode":"per_image","unit_price_usd":0.04}', 1)"#,
            &[&hash],
        )
        .await
        .unwrap();
    client.batch_execute(
        "INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default) VALUES ('images','p1',1)",
    ).await.unwrap();
}

#[tokio::test]
async fn image_key_migration_preserves_legacy_text_and_enforces_exclusive_policy() {
    let Some(pg) = TestPg::open("image_policy").await else {
        return;
    };
    seed(&pg).await;
    let client = pg.pool.get().await.unwrap();
    for assignment in [
        "key_mode='standard'",
        "key_mode='unknown'",
        "default_pool_id=NULL",
        "default_pool_id=' '",
        "pool_binding_mode='legacy_scope'",
        "vm_pool_id='vm'",
        "permission_tier='resource'",
        r#"allowed_vms='["vm"]'"#,
        r#"allowed_gemini_envs='["env"]'"#,
        r#"allowed_endpoints='["ep"]'"#,
        "allowed_models='[]'",
        "image_billing=NULL",
        "image_billing='{}'",
        r#"image_billing='{"mode":"actual","unit_price_usd":1}'"#,
        r#"image_billing='{"mode":"per_request","model_prices_usd":[]}'"#,
        r#"image_billing='{"mode":"per_image","unit_price_usd":"1"}'"#,
        r#"image_billing='{"mode":"per_image","extra":1}'"#,
    ] {
        let err = client
            .execute(
                &format!("UPDATE api_keys SET {assignment} WHERE id='images'"),
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.as_db_error().unwrap().constraint(),
            Some("api_keys_image_policy_ck"),
            "{assignment}"
        );
    }
    for billing in [
        r#"{"mode":"actual"}"#,
        r#"{"mode":"per_request","model_prices_usd":{"gpt-image-2":0.1}}"#,
        r#"{"mode":"per_image"}"#,
    ] {
        client
            .execute(
                "UPDATE api_keys SET image_billing=$1::text::jsonb WHERE id='images'",
                &[&billing],
            )
            .await
            .unwrap();
    }
    drop(client);
    pg.cleanup().await;
}

async fn image_runtime(pg: &TestPg, tmp: &TempDir) -> WiredGatewayRuntime {
    std::fs::write(tmp.path.join("routing.json"), "{}").unwrap();
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.clone(),
        routing_file: tmp.path.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Anthropic,
        manage_node: false,
        ..Default::default()
    };
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut wired = WiredGatewayRuntime::open(&cfg, engine.clone())
        .await
        .unwrap();
    wired.dataplane.fleet_store = Arc::new(ImageFleet(wired.dataplane.fleet_store.clone()));
    wired
}

#[tokio::test]
async fn image_key_pool_writes_require_an_atomic_editor_transaction() {
    use vm2_panel::{
        config::{Env, PanelConfig},
        p7,
        state::PanelStateBuilder,
        store::{MemorySessions, MemorySettings, MemoryUsers},
    };
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};
    let Some(pg) = TestPg::open("image_pools").await else {
        return;
    };
    apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(pg.url.clone()),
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
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pg.pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let client = pg.pool.get().await.unwrap();
    client.batch_execute("INSERT INTO scheduler_pools (id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p1','p1','first','',1,'mixed','now','now'), ('p2','p2','second','',1,'google','now','now')").await.unwrap();
    let image = vm2_store::repos::api_keys::ApiKeyRecord {
        id: "image-test".into(),
        key: "redacted".into(),
        key_mode: "image_only".into(),
        name: Some("fixture".into()),
        status: Some("active".into()),
        category: Some("oauth".into()),
        group_type: Some("all".into()),
        permission_tier: Some("platform".into()),
        pool_binding_mode: Some("strict_pool".into()),
        default_pool_id: Some("p1".into()),
        allowed_models: Some(r#"["gpt-image-2"]"#.into()),
        image_billing: Some(json!({"mode":"per_image","unit_price_usd":0.04})),
        created_at: Some(store.now_iso()),
        updated_at: Some(store.now_iso()),
        max_concurrency: Some(1),
        ..Default::default()
    };
    client.batch_execute("UPDATE scheduler_pools SET provider_scope='openai' WHERE id='p1';
        UPDATE scheduler_pools SET allowed_models_json='[\"nano-banana-2\"]' WHERE id='p2';
        INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,created_at,updated_at) VALUES
        ('p1','codex_vm','o','now','now'), ('p1','codex_vm','free','now','now'), ('p2','gemini_env','g','now','now')").await.unwrap();
    let tmp = TempDir::new("image-editor");
    let mut wired = image_runtime(&pg, &tmp).await;
    image_topology(&wired.dataplane.engine, false);
    let save = |pools: Vec<String>| {
        let store = store.clone();
        let image = image.clone();
        let dp = wired.dataplane.clone();
        async move {
            gateway_bin::validate_and_save_image_policy(&dp, &store, &image, &pools, true).await
        }
    };
    assert_eq!(save(vec!["p2".into()]).await.unwrap_err().status, Some(422));
    client.batch_execute("ALTER TABLE api_key_pool_bindings ADD CONSTRAINT fail_second_binding CHECK (pool_id <> 'p2')").await.unwrap();
    assert!(save(vec!["p1".into(), "p2".into()]).await.is_err());
    assert!(
        store
            .api_keys()
            .get_by_id(&image.id)
            .await
            .unwrap()
            .is_none()
    );
    client
        .batch_execute("ALTER TABLE api_key_pool_bindings DROP CONSTRAINT fail_second_binding")
        .await
        .unwrap();
    let created = save(vec!["p1".into(), "p2".into()]).await.unwrap();
    assert!(created.vm_pool_id.is_none());
    drop(client);
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([
            ("KIN_API_KEY", "sk-pools-master"),
            ("VM2API_ADMIN_PASSWORD", "test-password"),
        ])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .p7(Arc::new(p7::P7Deps {
        store: store.clone(),
        slots: Arc::new(p7::NoSlotViews),
        gemini: Arc::new(p7::NoGemini),
        scheduler: Arc::new(p7::NoSchedulerHooks),
        routing: Arc::new(p7::DefaultRouting),
        proxies: None,
        cluster: None,
        cluster_cache: Default::default(),
    }))
    .build();
    let app = vm2_panel::app::panel_app(state);
    for (method, path) in [
        ("POST", "/api/panel/pools/p2/keys"),
        ("DELETE", "/api/panel/pools/p1/keys/image-test"),
        ("DELETE", "/api/panel/pools/p2?force=1"),
        ("DELETE", "/api/panel/pools/p1?migrate_to_pool_id=p2"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer sk-pools-master")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"api_key_id":"image-test"}"#))
            .unwrap();
        let (status, _, body) = resp_json_and_status(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {path} {body}");
        assert_eq!(body["error"]["code"], "image_key_binding_conflict");
    }
    let bindings = store
        .scheduler_pools()
        .list_bindings_by_key(&image.id)
        .await
        .unwrap();
    assert_eq!(bindings.len(), 2);
    assert!(bindings[0].is_default && !bindings[1].is_default);
    assert_eq!(bindings[0].pool_id, "p1");
    let edit = |key: &vm2_store::repos::api_keys::ApiKeyRecord| {
        let key = key.clone();
        let store = store.clone();
        let dp = wired.dataplane.clone();
        async move {
            gateway_bin::validate_and_save_image_policy(&dp, &store, &key, &["p1".into()], false)
                .await
        }
    };
    let mut invalid = created.clone();
    invalid.allowed_models = Some(r#"["gemini-3.1-flash-image"]"#.into());
    let error = edit(&invalid).await.unwrap_err();
    assert_eq!(error.code.as_deref(), Some("image_model_unroutable"));
    assert_eq!(error.status, Some(422));
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute("UPDATE api_keys SET status='disabled',requests=42 WHERE id='image-test'")
        .await
        .unwrap();
    let updated = edit(&created).await.unwrap();
    assert_eq!(updated.status.as_deref(), Some("disabled"));
    assert_eq!(updated.requests, Some(42));
    assert!(updated.vm_pool_id.is_none());
    assert_eq!(
        store
            .scheduler_pools()
            .list_bindings_by_key(&image.id)
            .await
            .unwrap()
            .len(),
        1
    );
    wired.stop_background_jobs();
    pg.cleanup().await;
}

async fn check(
    app: &Router,
    req: Builder,
    body: impl Into<Body>,
    status: u16,
    code: &str,
) -> Value {
    let req = req
        .header("authorization", format!("Bearer {IMAGE}"))
        .body(body.into())
        .unwrap();
    let path = req.uri().path().to_owned();
    let response = app.clone().oneshot(req).await.unwrap();
    if (path.starts_with("/v1/models") || path.starts_with("/v1beta/models")) && status == 200 {
        assert_eq!(response.headers()["cache-control"], "private, no-store");
    }
    let (actual, _, json) = resp_json_and_status(response).await;
    assert_eq!(actual.as_u16(), status, "{path} {json}");
    if !code.is_empty() {
        assert_eq!(json["error"]["code"], code, "{path} {json}");
    }
    json
}

#[tokio::test]
async fn image_key_router_matrix_stops_before_rpm_leases_and_fallback() {
    let Some(pg) = TestPg::open("image_gate").await else {
        return;
    };
    seed(&pg).await;
    let tmp = TempDir::new("image-gate");
    let mut wired = image_runtime(&pg, &tmp).await;
    let engine = wired.dataplane.engine.clone();
    image_topology(&engine, true);
    let auth = &wired.dataplane.auth_store;
    let client = pg.pool.get().await.unwrap();
    // Malformed price overrides can pass the structural SQL check but must fail authentication.
    client.batch_execute(r#"UPDATE api_keys SET image_billing='{"mode":"per_image","model_prices_usd":{"gpt-image-2":-1}}' WHERE id='images'"#).await.unwrap();
    assert!(auth.authenticate_api_key(IMAGE).await.is_err());
    client.batch_execute(r#"UPDATE api_keys SET image_billing='{"mode":"per_image","unit_price_usd":0.04}' WHERE id='images'"#).await.unwrap();
    drop(client);
    assert_eq!(
        auth.authenticate_api_key(STANDARD)
            .await
            .unwrap()
            .unwrap()
            .key_mode,
        KeyMode::Standard
    );
    assert_eq!(
        auth.authenticate_api_key(IMAGE)
            .await
            .unwrap()
            .unwrap()
            .key_mode,
        KeyMode::ImageOnly
    );
    // Disabled Codex and Google would ordinarily delegate requests to Node.
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(wired.dataplane.clone()),
    );
    let ownership = state.route_ownership.clone();
    let before = ownership.snapshot();
    let app = build_gateway_router(state);
    let denied = "image_only_key_forbidden";
    for path in [
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/completions",
        "/v1/responses/compact",
        "/v1/responses/input_tokens",
        "/v1beta/models/nano-banana-2:generateContent",
        "/v1beta/models/nano-banana-2:streamGenerateContent",
        "/v1beta/models/nano-banana-2:countTokens",
        "/v1/agent/sessions",
        "/v1/alpha/search",
        "/v1/audio/transcriptions",
        "/v1/files",
        "/v1/realtime/calls",
        "/v1/realtime/calls/a/hangup",
        "/v1/gemini/sessions/a",
        "/v1/google-ai-plan/interactions",
        "/v1beta/interactions:createPerUserQuota",
        "/images/generations",
        "/images/edits",
        "/v1/images/variations",
        "/chat/completions",
        "/responses",
        "/v1//responses",
        "/v1/./responses",
        "/v1/a/../responses",
        "/v1/responses?_method=GET",
    ] {
        check(&app, Request::post(path), "{}", 403, denied).await;
    }
    for path in [
        "/v1/responses",
        "/v1/realtime",
        "/v1/realtime/calls/a",
        "/v1/usage",
        "/v1/gemini/sessions",
        "/v1/google-ai-plan/models",
        "/models",
        "/models/x",
        "/v1/models/..",
        "/v1/models/a%2Fb",
        "/api/panel/api-keys",
        "/api/integration/v1/keys",
        "/admin/health",
        "/internal/v1/gateway/stats",
    ] {
        check(&app, Request::get(path), "", 403, denied).await;
    }
    for path in [
        "/v1/responses",
        "/v1/realtime",
        "/v1/models",
        "/v1/me/quota",
    ] {
        check(
            &app,
            Request::get(path)
                .header("connection", "Upgrade")
                .header("upgrade", "websocket"),
            "",
            403,
            denied,
        )
        .await;
    }
    for name in [
        "x-http-method-override",
        "x-vm2api-gemini-transport",
        "upgrade",
    ] {
        check(
            &app,
            Request::post("/v1/responses").header(name, "test"),
            "{}",
            403,
            denied,
        )
        .await;
    }
    for req in [
        Request::get("/v1/models").header("x-api-key", STANDARD),
        Request::get("/v1/models").header("x-goog-api-key", STANDARD),
        Request::get(format!("/v1/models?key={STANDARD}")),
        Request::get("/v1/models").header("authorization", format!("Bearer {STANDARD}")),
        Request::get("/v1/models").header("x-api-key", IMAGE),
    ] {
        check(&app, req, "", 400, "conflicting_credentials").await;
    }
    let hidden = app
        .clone()
        .oneshot(
            Request::post("/v1/messages?key=sk%2Dvm-image-test")
                .header("x-api-key", STANDARD)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::BAD_REQUEST);
    for path in [
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/chat/completions",
        "/v1/responses",
    ] {
        let post = || Request::post(path).header("content-type", "application/json");
        check(&app, post(), "{", 400, "invalid_image_request").await;
        check(&app, post(), "{}", 400, "image_model_required").await;
        check(
            &app,
            post(),
            r#"{"model":"text","model":"gpt-image-2"}"#,
            400,
            "invalid_image_request",
        )
        .await;
        check(
            &app,
            post(),
            r#"{"model":"gpt-image-2.6-sunburst"}"#,
            403,
            "model_not_allowed",
        )
        .await;
        check(&app, post(), r#"{"model":"gpt-5"}"#, 403, denied).await;
        check(
            &app,
            post(),
            r#"{"model":"gpt-5","tools":[{"type":"image_generation"}]}"#,
            403,
            denied,
        )
        .await;
        for field in [
            "tools",
            "tool_choice",
            "functions",
            "function_call",
            "previous_response_id",
            "audio",
        ] {
            check(
                &app,
                post(),
                json!({"model":"nano-banana-2", (field):null}).to_string(),
                403,
                denied,
            )
            .await;
        }
        for model in [
            "gpt-image-2.6-flare",
            "nano-banana-2",
            "models/GPT-IMAGE-2-2026-04-21",
        ] {
            let mut payload = match path {
                "/v1/chat/completions" => json!({"messages":[{"role":"user","content":"draw"}]}),
                "/v1/responses" => json!({"input":"draw"}),
                _ => json!({"prompt":"draw"}),
            };
            payload["model"] = json!(model);
            check(
                &app,
                post(),
                payload.to_string(),
                503,
                "image_key_feature_not_ready",
            )
            .await;
        }
    }
    let multipart = "--abc\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nnano-banana-2\r\n--abc--\r\n";
    check(
        &app,
        Request::post("/v1/images/edits")
            .header("content-type", "multipart/form-data; boundary=abc"),
        multipart,
        503,
        "image_key_feature_not_ready",
    )
    .await;
    let list = check(&app, Request::get("/v1/models"), "", 200, "").await;
    assert_eq!(list["data"].as_array().unwrap().len(), 3);
    let client = pg.pool.get().await.unwrap();
    client.batch_execute("INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default) VALUES ('images','p2',0), ('images','p3',0), ('images','p4',0)").await.unwrap();
    image_topology(&engine, false);
    let both = check(&app, Request::get("/v1/models"), "", 200, "").await;
    assert_eq!(both, list);
    let scoped = |pool: &str| Request::get("/v1/models").header("x-vm2api-pool", pool);
    let filtered = check(&app, scoped("p2"), "", 200, "").await;
    assert_eq!(filtered["data"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["data"][0]["id"], "gemini-3.1-flash-image");
    for bad in ["", "p1,p2", "p1/p2", "p 1"] {
        check(&app, scoped(bad), "", 400, "invalid_pool_header").await;
    }
    check(
        &app,
        scoped("p1").header("x-vm2api-pool", "p1"),
        "",
        400,
        "invalid_pool_header",
    )
    .await;
    check(&app, scoped("p9"), "", 403, "image_pool_not_allowed").await;
    assert_eq!(
        check(&app, scoped("p3"), "", 200, "").await["data"],
        json!([])
    );
    let key = auth.authenticate_api_key(IMAGE).await.unwrap().unwrap();
    for (pool, model, status, code) in [
        (None, "nano-banana-2", 200, "p2"),
        (None, "gpt-image-2-2026-04-21", 200, "p1"),
        (Some("p1"), "nano-banana-2", 403, "image_pool_not_allowed"),
        (
            Some("p3"),
            "gpt-image-2",
            403,
            "image_generation_unavailable",
        ),
        (Some("p4"), "gpt-image-2", 503, "image_route_unavailable"),
    ] {
        let mut headers = http::HeaderMap::new();
        if let Some(id) = pool {
            headers.insert("x-vm2api-pool", id.parse().unwrap());
        }
        let result = gateway_bin::prepare_image_acquire(
            &wired.dataplane,
            &key,
            &headers,
            &json!({"model":model,"prompt":"draw"}),
            "/v1/images/generations",
            format!("plan-{model}").into(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await;
        if status != 200 {
            let (actual, _, error) = resp_json_and_status(result.unwrap_err()).await;
            assert_eq!(actual.as_u16(), status, "{error}");
            assert_eq!(error["error"]["code"], code);
            continue;
        }
        let req = result.unwrap();
        assert_eq!(req.origin_pool_id, code);
        assert_eq!(
            req.min_config_version,
            engine.config_snapshot().config_version()
        );
        let scope = &req.api_key_scope;
        assert_eq!(scope.allowed_pool_ids, [code]);
        assert_eq!(scope.default_pool_id.as_deref(), Some(code));
        assert_eq!(scope.allowed_node_keys.len(), 1);
        assert_eq!(scope.allowed_models, std::slice::from_ref(&req.model));
        assert_eq!(
            scope.image_model_ids.as_ref().unwrap()[0],
            req.model.as_str()
        );
        assert!(scope.strict_tenant_only);
        assert_eq!(scope.owner_id.as_deref(), Some("__platform__"));
        for (path, payload) in [
            ("/v1/images/edits", json!({"model":model,"prompt":"edit"})),
            (
                "/v1/chat/completions",
                json!({"model":model,"messages":[{"role":"user","content":"draw"}]}),
            ),
            ("/v1/responses", json!({"model":model,"input":"draw"})),
        ] {
            let bridge = gateway_bin::prepare_image_acquire(
                &wired.dataplane,
                &key,
                &headers,
                &payload,
                path,
                format!("bridge-{model}").into(),
                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert_eq!(bridge.api_key_scope, req.api_key_scope);
        }
        let explain = engine.explain(req).await.unwrap();
        assert!(explain.ok, "{explain:?}");
        assert_eq!(explain.resolved_pool_id.as_deref(), Some(code));
    }
    drop(client);
    let google = check(&app, Request::get("/v1beta/models"), "", 200, "").await;
    assert_eq!(google["models"].as_array().unwrap().len(), 1);
    assert_eq!(google["models"][0]["supportedGenerationMethods"], json!([]));
    assert_eq!(
        google["models"][0]["imageOperations"],
        json!(["/v1/images/generations", "/v1/images/edits"])
    );
    assert_eq!(
        check(
            &app,
            Request::get("/v1beta/models/nano-banana-2"),
            "",
            200,
            ""
        )
        .await,
        google["models"][0]
    );
    let single = check(&app, Request::get("/v1/models/nano-banana-2"), "", 200, "").await;
    assert_eq!(single["id"], "gemini-3.1-flash-image");
    for path in [
        "/v1/models/gpt-5",
        "/v1/models/nano-banana-3",
        "/v1beta/models/gpt-image-2",
    ] {
        check(&app, Request::get(path), "", 404, "model_not_found").await;
    }
    for path in ["/v1/me/quota", "/v1/me/usage"] {
        check(
            &app,
            Request::get(path).header("x-vm2api-pool", "p1"),
            "",
            400,
            "invalid_pool_header",
        )
        .await;
        check(&app, Request::get(path), "", 200, "").await;
    }
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(ownership.snapshot(), before);
    assert_eq!(auth.peek_rpm_count("images", engine.now_ms()).await, 0);
    let client = pg.pool.get().await.unwrap();
    client.batch_execute(r#"INSERT INTO settings (key,value) VALUES ('gemini_model_policy','{"models":{"nano-banana-2":{"enabled":false}}}')"#).await.unwrap();
    check(
        &app,
        Request::get("/v1/models/nano-banana-2"),
        "",
        404,
        "model_not_found",
    )
    .await;
    client
        .batch_execute("UPDATE settings SET value='{' WHERE key='gemini_model_policy'")
        .await
        .unwrap();
    check(
        &app,
        Request::get("/v1/models"),
        "",
        503,
        "image_policy_unavailable",
    )
    .await;
    client
        .batch_execute("DELETE FROM api_key_pool_bindings WHERE api_key_id='images'")
        .await
        .unwrap();
    check(
        &app,
        Request::get("/v1/models"),
        "",
        503,
        "auth_store_unavailable",
    )
    .await;
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM usage_logs", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    drop(client);
    wired.stop_background_jobs();
    pg.cleanup().await;
}
