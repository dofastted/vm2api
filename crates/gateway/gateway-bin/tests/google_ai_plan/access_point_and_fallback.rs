use super::fixtures::{
    AllowAllLicense, FileBackedTestFleet, TestAuthStore, TestLogSink, bootstrap_gemini_engine,
    json_body, temp_test_dir,
};
#[cfg(unix)]
use super::mock_upstreams::spawn_mock_craggemini_uds;
use super::mock_upstreams::spawn_mock_google_server;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayDataPlane, GatewayHttpState, GatewayRole,
    GatewayRuntimeMeta, HandoverCoordinator, build_gateway_router,
};
use gateway_platform::google_interactions::{
    GOOGLE_AI_PLAN_SECRET_MASK, GoogleAiPlanTransportMode,
};
use gateway_risk::NoopPreDispatchGate;
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, generate_dpop_key,
};
use http_body_util::BodyExt;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

pub(crate) async fn standalone_access_point_panel_api_and_dual_transport_auto_fallback_e2e() {
    let dir = temp_test_dir("full");
    let data_dir = dir.join("data");
    let routing_path = data_dir.join("routing.json");
    let fail_interactions = Arc::new(AtomicBool::new(false));
    let expected_nonce = Arc::new(Mutex::new(String::new()));
    let (mock_base, google_hits) =
        spawn_mock_google_server(Arc::clone(&fail_interactions), Arc::clone(&expected_nonce)).await;

    let initial_routing = json!({
        "compatibility": {
            "count_tokens": true,
            "craggemini_persona_preset": "zero",
            "craggemini_usage_passthrough_presets": {"zero":true}
        },
        "gemini": {
            "enabled": true,
            "protocols": {
                "google.gemini": { "mode": "native", "enabled": true },
                "anthropic.messages": { "mode": "convert", "enabled": true },
                "openai.chat": { "mode": "convert", "enabled": true },
                "openai.responses": { "mode": "convert", "enabled": true }
            },
            "official_forward": {
                "enabled": true,
                "default_transport": "craggemini",
                "base_url": format!("{mock_base}/v1beta"),
                "oauth_client_id": "e2e-cid",
                "oauth_client_secret": "e2e-secret",
                "user_agent": "vm2api-pi/1.2.3",
                "custom_headers": { "X-Gateway-Mode": "ultra" },
                "system_prompt_mode": "prepend",
                "system_prompt_text": "Official preamble"
            }
        }
    });

    let fleet = FileBackedTestFleet::new(routing_path, initial_routing);
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-shared"]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    gap_store
        .save_credential(
            "env-shared",
            StoredGoogleAiPlanCredential {
                access_token: "tok-shared".to_owned(),
                refresh_token: "rt-shared".to_owned(),
                expires_at_ms: current_time_ms() + 3_600_000,
                dpop_key: generate_dpop_key().unwrap(),
                dpop_nonce: None,
                granted_scopes: vec!["openid".to_owned()],
                email: Some("shared@ultra.dev".to_owned()),
                sub: Some("sub-shared".to_owned()),
                reauth_required: false,
                last_error: None,
                updated_at_ms: current_time_ms(),
            },
        )
        .await
        .unwrap();
    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));

    #[cfg(unix)]
    let craggemini_sock = dir.join("craggemini.sock");
    #[cfg(unix)]
    let craggemini_hits = spawn_mock_craggemini_uds(&craggemini_sock).await;

    #[cfg(unix)]
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(craggemini_sock),
    );
    #[cfg(not(unix))]
    let gemini_client = Arc::new(CragGeminiClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::clone(&api_direct),
    ));

    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client)
        .with_google_ai_plan_client(Arc::clone(&gap_client)),
    );

    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        handover,
        DataplaneMode::Anthropic,
        "127.0.0.1:1",
        Some(dataplane),
    )
    .with_dataplane_platforms(DataplanePlatforms {
        anthropic: true,
        codex: true,
        gemini: true,
        api: true,
    })
    .with_runtime_meta(GatewayRuntimeMeta {
        project_root: Some(dir.clone()),
        data_dir: Some(data_dir.clone()),
        base_url: Some("https://gw.example.test".to_owned()),
        rewrite_enabled: false,
    });
    let app = build_gateway_router(state);

    // 1. Standalone model catalog respects API key `allowed_models`
    let models_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-user-hydrogen-only")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(models_resp.status(), StatusCode::OK);
    let models_json = json_body(models_resp).await;
    assert_eq!(models_json["data"].as_array().unwrap().len(), 1);
    assert_eq!(models_json["data"][0]["id"], "gemini-4-hydrogen");

    // 2. Standalone Anthropic Messages endpoint -> Google Interactions API (with UA, preamble, Bearer, NO DPoP)
    let anth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 256,
                        "system": "Caller sys",
                        "messages": [{ "role": "user", "content": "Hello" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_resp.status(), StatusCode::OK);
    let anth_json = json_body(anth_resp).await;
    assert!(!anth_json.to_string().contains("Official preamble"));
    assert_eq!(anth_json["usage"]["cache_read_input_tokens"], 16);
    {
        let logs = log_sink.usage.lock().unwrap();
        let billing = auth_store.billing.lock().unwrap();
        assert_eq!((logs.len(), billing.len()), (1, 1));
        assert_eq!((logs[0].input_tokens, logs[0].cache_read_tokens), (100, 16));
        assert_eq!((billing[0].tokens_in, billing[0].cache_read), (100, 16));
        assert_eq!(logs[0].actual_cost, Some(billing[0].cost_usd));
    }
    assert_eq!(
        anth_json["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "text")
            .unwrap()["text"],
        "Hello from Google AI Plan (gemini-4-hydrogen)"
    );
    {
        let hits = google_hits.lock().unwrap();
        let last = hits.last().unwrap();
        assert_eq!(last.0, "/v1beta/interactions:createPerUserQuota");
        assert_eq!(last.1, "Bearer tok-shared");
        assert_eq!(last.2.as_deref(), Some("vm2api-pi/1.2.3"));
        assert!(!last.3, "Interactions request MUST NOT send DPoP header");
        assert_eq!(
            last.4["system_instruction"],
            "Official preamble\n\nCaller sys"
        );
        assert_eq!(last.4["store"], false);
    }

    // 3. Standalone endpoint rejects unsupported model with 400 (never falls back to CRAGGemini!)
    let bad_model = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-2.5-pro",
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);

    // 4. Direct native `pi` Interactions endpoint (`POST /v1/google-ai-plan/v1beta/interactions:createPerUserQuota`)
    let native_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "store": true,
                        "stream": true,
                        "generation_config": { "temperature": 0.8, "thinking_level": "xhigh" },
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Native pi test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(native_resp.status(), StatusCode::OK);
    assert_eq!(
        native_resp.headers().get("x-vm2api-via"),
        Some(&HeaderValue::from_static("google-ai-plan"))
    );
    let sse_text = String::from_utf8(
        native_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("Hello from Google AI Plan (gemini-4-carbon)"));
    {
        let hits = google_hits.lock().unwrap();
        let last = hits.last().unwrap();
        assert_eq!(last.4["store"], false);
        assert_eq!(last.4["generation_config"]["thinking_level"], "high");
        assert!(last.4["generation_config"].get("temperature").is_none());
    }

    // 5. Panel API auth guard: regular user key -> 403, admin key -> 200 & masked secret!
    let forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/panel/gemini/google-ai-plan/status")
                .header("authorization", "Bearer sk-user-all")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/panel/gemini/google-ai-plan/status")
                .header("authorization", "Bearer sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = json_body(status_resp).await;
    assert_eq!(status_json["runtime"], "rust");
    assert_eq!(
        status_json["config"]["oauth_client_secret"],
        GOOGLE_AI_PLAN_SECRET_MASK
    );
    assert_eq!(
        status_json["endpoints"]["interactions"],
        "https://gw.example.test/v1/google-ai-plan/v1beta/interactions:createPerUserQuota"
    );

    // 6. Per-account transport switch via Rust Panel API (`PATCH /environments/env-shared/transport`)
    //    and test same-account `auto_fallback` from failing Google AI Plan -> CRAGGemini!
    let patch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri("/api/panel/gemini/google-ai-plan/environments/env-shared/transport")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "transport_mode": "auto_fallback" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    assert_eq!(
        gap_store.get_transport_mode("env-shared"),
        GoogleAiPlanTransportMode::AutoFallback
    );

    #[cfg(unix)]
    {
        fail_interactions.store(true, Ordering::SeqCst);
        let fallback_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Test fallback" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fallback_resp.status(), StatusCode::OK);
        let fb_json = json_body(fallback_resp).await;
        assert_eq!(
            fb_json["choices"][0]["message"]["content"],
            "Hello from CRAGGemini fallback"
        );
        assert_eq!(craggemini_hits.load(Ordering::SeqCst), 1);
        fail_interactions.store(false, Ordering::SeqCst);
    }

    // 7. Create standalone Google AI Plan account + complete OAuth login via Rust Panel API!
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "gap-solo", "name": "Standalone Ultra" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/start")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json = json_body(start_resp).await;
    let auth_url = start_json["session"]["auth_url"].as_str().unwrap();
    let redirect_uri = start_json["session"]["redirect_uri"].as_str().unwrap();
    let parsed_auth = reqwest::Url::parse(auth_url).unwrap();
    let state_param = parsed_auth
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let nonce_param = parsed_auth
        .query_pairs()
        .find(|(k, _)| k == "nonce")
        .unwrap()
        .1
        .into_owned();
    *expected_nonce.lock().unwrap() = nonce_param;

    // Bad state must fail 400 before hitting /token!
    let bad_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/complete")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "callback_url": format!("{redirect_uri}?code=4%2F0Abad&state=wrong") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_cb.status(), StatusCode::BAD_REQUEST);

    // Valid state completes OAuth and binds credential!
    let good_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/oauth/complete")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "callback_url": format!("{redirect_uri}?code=4%2F0Agood&state={state_param}") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(good_cb.status(), StatusCode::OK);
    let good_json = json_body(good_cb).await;
    assert_eq!(good_json["credential"]["ready"], true);
    assert_eq!(good_json["credential"]["email"], "e2e@ultra.dev");

    // Test-chat via Rust Panel API on the newly bound standalone account!
    let tc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo/test-chat")
                .header("authorization", "Bearer sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "model": "gemini-3.5-flash-lite", "prompt": "Say OK" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tc_resp.status(), StatusCode::OK);
    let tc_json = json_body(tc_resp).await;
    assert_eq!(tc_json["ok"], true);
    assert_eq!(
        tc_json["text"],
        "Hello from Google AI Plan (gemini-3.5-flash-lite)"
    );

    // Verify usage logs captured `via = "google-ai-plan"`
    {
        let logs = log_sink.usage.lock().unwrap();
        assert!(
            logs.iter()
                .any(|r| r.via.as_deref() == Some("google-ai-plan")),
            "expected at least one usage log with via='google-ai-plan'"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
