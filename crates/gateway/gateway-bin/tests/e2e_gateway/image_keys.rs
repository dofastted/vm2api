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
use gateway_store::{DbBackend, KeyMode, hmac_sha256_hex, resolve_api_key_hash_secret};
use scheduler_core::{EngineOptions, SchedulerEngine};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const IMAGE: &str = "sk-vm-image-test";
const STANDARD: &str = "sk-vm-standard-test";
const MIGRATION: &str = include_str!("../../../../../migrations/042_api_keys_image_policy.sql");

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
    let google = check(&app, Request::get("/v1beta/models"), "", 200, "").await;
    assert_eq!(google["models"].as_array().unwrap().len(), 1);
    assert_eq!(google["models"][0]["supportedGenerationMethods"], json!([]));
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
        check(&app, Request::get(path), "", 200, "").await;
    }
    assert_eq!(engine.health().active_leases, 0);
    assert_eq!(ownership.snapshot(), before);
    assert_eq!(auth.peek_rpm_count("images", engine.now_ms()).await, 0);
    let client = pg.pool.get().await.unwrap();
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
