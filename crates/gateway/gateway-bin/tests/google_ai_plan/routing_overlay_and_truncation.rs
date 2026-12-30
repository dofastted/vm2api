use super::fixtures::{AllowAllLicense, TestAuthStore, TestLogSink, json_body, temp_test_dir};
#[cfg(unix)]
use super::mock_upstreams::spawn_mock_craggemini_uds;
use super::mock_upstreams::{MockInteractionsMode, spawn_controllable_google_server};
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use compact_str::CompactString;
use gateway_bin::{
    GatewayDataPlane, GatewayHttpState, GatewayRole, GatewayRuntimeMeta, HandoverCoordinator,
    build_gateway_router,
};
use gateway_platform::google_interactions::GoogleAiPlanTransportMode;
use gateway_risk::NoopPreDispatchGate;
use gateway_store::{FleetSnapshotStore, RuntimeViewConfig, RuntimeViewStore};
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, generate_dpop_key,
};
use http_body_util::BodyExt;
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, ConfigSyncRequest, MemberRole,
    NodeCapacityConfig, NodeType, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

pub(crate) async fn regression_ssot_routing_overlay_protocols_errors_and_truncation_e2e() {
    let dir = temp_test_dir("reg");
    let data_dir = dir.join("data");
    let routing_path = dir.join("config").join("routing.json");
    std::fs::create_dir_all(routing_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let mock_mode = Arc::new(Mutex::new(MockInteractionsMode::Normal));
    let (mock_base, google_hits, interactions_hits) =
        spawn_controllable_google_server(Arc::clone(&mock_mode)).await;

    let initial_routing = json!({
        "compatibility": {
            "count_tokens": true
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
                "user_agent": "vm2api-ua/1.0"
            }
        }
    });
    std::fs::write(
        &routing_path,
        serde_json::to_vec_pretty(&initial_routing).unwrap(),
    )
    .unwrap();

    // Use the REAL RuntimeViewStore watching `<project_root>/config/routing.json`!
    let fleet = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.clone(),
            routing_file: routing_path.clone(),
            mtime_fallback_interval: std::time::Duration::from_secs(60),
            enable_watcher: false,
        },
        None,
        None,
    )
    .unwrap();
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());

    // Start with a fresh UNBOOTSTRAPPED SchedulerEngine (config_version == 0, bootstrapped == false).
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

    let gap_store = GoogleAiPlanStore::new(data_dir.clone(), None).unwrap();
    gap_store.set_token_url_override(Some(format!("{mock_base}/token")));
    let make_cred = |tok: &str| StoredGoogleAiPlanCredential {
        access_token: tok.to_owned(),
        refresh_token: format!("rt-{tok}"),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some(format!("{tok}@ultra.dev")),
        sub: Some(format!("sub-{tok}")),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    gap_store
        .save_credential("env-shared", make_cred("tok-shared"))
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
    let craggemini_sock = dir.join("craggemini-reg.sock");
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
    let state = GatewayHttpState::new(Arc::clone(&handover), Some(dataplane.clone()))
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir.clone()),
            base_url: Some("https://gw.reg.test".to_owned()),
            rewrite_enabled: false,
        });
    let app = build_gateway_router(state);

    // ------------------------------------------------------------------------
    // 1. Scheduler overlay isolation: standalone sync before Node bootstrap MUST NOT
    //    bump config_version or set control_plane_bootstrapped, and MUST survive
    //    Node bootstrap(v=1) & sync_config(v=2) and vanish immediately on DELETE!
    // ------------------------------------------------------------------------
    let create_solo = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "gap-solo-reg", "name": "Solo Reg" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_solo.status(), StatusCode::OK);
    gap_store
        .save_credential("gap-solo-reg", make_cred("tok-solo"))
        .await
        .unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    assert!(
        !engine.is_control_plane_bootstrapped(),
        "standalone overlay MUST NOT mark control_plane_bootstrapped"
    );
    assert_eq!(
        engine.config_snapshot().config_version(),
        0,
        "standalone overlay MUST NOT bump config_version"
    );
    assert!(
        engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg")
    );

    // Simulate Node bootstrap (v=1) pushing `env-shared` -> must preserve `gap-solo-reg`!
    let shared_node = BackendNodeConfig {
        node_key: CompactString::const_new("gemini_env:env-shared"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("env-shared"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 10,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    let shared_member = PoolMemberConfig {
        node_key: CompactString::const_new("gemini_env:env-shared"),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::const_new("env-shared"),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: Some(10),
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: 1,
    };
    let node_snapshot = |ver: u64| ConfigSnapshot {
        config_version: ver,
        nodes: vec![shared_node.clone()],
        pools: vec![
            PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![shared_member.clone()],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_all__"),
                members: vec![shared_member.clone()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-reg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: node_snapshot(1),
        ..Default::default()
    });
    assert!(engine.is_control_plane_bootstrapped());
    assert_eq!(engine.config_snapshot().config_version(), 1);
    assert_eq!(engine.config_snapshot().raw.nodes.len(), 2);

    // Subsequent Node config_sync(v=2) MUST be applied (not dropped as stale) AND keep standalone overlay!
    let sync_res = engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: node_snapshot(2),
    });
    assert!(sync_res.applied);
    assert_eq!(sync_res.config_version, 2);
    assert!(
        engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg")
    );

    // Creating a standalone env colliding with existing CRAGGemini `env-shared` MUST return 409!
    let collide_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/gemini/google-ai-plan/environments")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": "env-shared", "name": "Collision" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(collide_resp.status(), StatusCode::CONFLICT);

    // Deleting a non-standalone shared account MUST return removed=false and preserve its credential!
    let del_shared = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/panel/gemini/google-ai-plan/environments/env-shared")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_shared.status(), StatusCode::OK);
    assert_eq!(json_body(del_shared).await["removed"], false);
    assert!(gap_store.get_credential_status("env-shared").ready);

    // Deleting standalone `gap-solo-reg` MUST immediately remove it from scheduler nodes & pools!
    let del_solo = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/panel/gemini/google-ai-plan/environments/gap-solo-reg")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_solo.status(), StatusCode::OK);
    assert_eq!(json_body(del_solo).await["removed"], true);
    let snap_after_del = engine.config_snapshot();
    assert!(
        !snap_after_del
            .raw
            .nodes
            .iter()
            .any(|n| n.node_key == "gemini_env:gap-solo-reg"),
        "deleted standalone account MUST be evicted from scheduler immediately"
    );
    assert!(
        !snap_after_del
            .raw
            .pools
            .iter()
            .flat_map(|p| p.members.iter())
            .any(|m| m.node_key == "gemini_env:gap-solo-reg")
    );

    // ------------------------------------------------------------------------
    // 2. SSOT routing.json path (`config/routing.json`) + forced reload on
    //    same-length consecutive PUT /config + Cookie admin auth!
    // ------------------------------------------------------------------------
    let put_cfg_1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/panel/gemini/google-ai-plan/config")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "user_agent": "vm2api-ua/2.0" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_cfg_1.status(), StatusCode::OK);
    assert!(
        !data_dir.join("routing.json").exists(),
        "PUT /config MUST NOT write to data/routing.json"
    );
    let disk_routing: Value =
        serde_json::from_str(&std::fs::read_to_string(&routing_path).unwrap()).unwrap();
    assert_eq!(
        disk_routing["gemini"]["official_forward"]["user_agent"],
        "vm2api-ua/2.0"
    );

    // Second immediate same-length save (`vm2api-ua/3.0`, exact same byte length!)
    let put_cfg_2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/panel/gemini/google-ai-plan/config")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "user_agent": "vm2api-ua/3.0" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_cfg_2.status(), StatusCode::OK);
    assert_eq!(gap_client.current_config().user_agent, "vm2api-ua/3.0");

    // ------------------------------------------------------------------------
    // 3. Anthropic count_tokens MUST short-circuit locally with ZERO upstream hits!
    // ------------------------------------------------------------------------
    let hits_before_count = interactions_hits.load(Ordering::SeqCst);
    let ct_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages/count_tokens")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "messages": [{ "role": "user", "content": "Count my tokens please" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_resp.status(), StatusCode::OK);
    let ct_json = json_body(ct_resp).await;
    assert!(ct_json["input_tokens"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_before_count,
        "count_tokens MUST NOT invoke Google Interactions upstream"
    );

    // ------------------------------------------------------------------------
    // 4. All 4 Wire Protocols through `/v1/google-ai-plan/*` + UA propagation +
    //    Anthropic multi-turn thought signature preservation!
    // ------------------------------------------------------------------------
    // 4a. Anthropic Messages (non-stream) -> records `sig_real_google_e2e`
    let anth_1 = app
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
                        "max_tokens": 128,
                        "messages": [{ "role": "user", "content": "Turn 1" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_1.status(), StatusCode::OK);
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1.as_deref(),
        Some("vm2api-ua/3.0")
    );

    // 4b. Anthropic multi-turn echoing back `sig_real_google_e2e` -> preserved verbatim!
    let anth_2 = app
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
                        "max_tokens": 128,
                        "tools": [{
                            "name": "ping",
                            "description": "ping tool",
                            "input_schema": { "type": "object", "properties": {} }
                        }],
                        "messages": [
                            { "role": "user", "content": "Ping" },
                            {
                                "role": "assistant",
                                "content": [
                                    { "type": "thinking", "thinking": "Thinking", "signature": "sig_real_google_e2e" },
                                    { "type": "tool_use", "id": "tu_1", "name": "ping", "input": {} }
                                ]
                            },
                            {
                                "role": "user",
                                "content": [
                                    { "type": "tool_result", "tool_use_id": "tu_1", "content": "pong" }
                                ]
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_2.status(), StatusCode::OK);
    {
        let hits = google_hits.lock().unwrap();
        let last_body = &hits.last().unwrap().2;
        let steps = last_body["input"].as_array().unwrap();
        let thought_step = steps.iter().find(|s| s["type"] == "thought").unwrap();
        assert_eq!(thought_step["signature"], "sig_real_google_e2e");
    }

    // 4c. OpenAI Chat Completions (non-stream + stream)
    let oai_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Hello OAI chat" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_chat.status(), StatusCode::OK);
    assert_eq!(
        json_body(oai_chat).await["choices"][0]["message"]["content"],
        "Reply (gemini-4-neon)"
    );

    let oai_chat_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": true,
                        "messages": [{ "role": "user", "content": "Hello OAI stream" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_chat_stream.status(), StatusCode::OK);
    let oai_sse = String::from_utf8(
        oai_chat_stream
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(oai_sse.contains("Reply (gemini-4-neon)"));

    // 4d. OpenAI Responses API
    let oai_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/responses")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "stream": false,
                        "input": "Hello Responses"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_resp.status(), StatusCode::OK);
    let oai_resp_json = json_body(oai_resp).await;
    assert!(
        oai_resp_json
            .to_string()
            .contains("Reply (gemini-4-carbon)")
    );

    // 4e. Gemini v1beta `:generateContent` & `:streamGenerateContent?alt=sse`
    let gem_nonstream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-3.5-flash-lite:generateContent")
                .header("x-goog-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "Hello Gemini" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_nonstream.status(), StatusCode::OK);
    assert!(
        json_body(gem_nonstream)
            .await
            .to_string()
            .contains("Reply (gemini-3.5-flash-lite)")
    );

    let gem_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse")
                .header("x-goog-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "Hello Gemini SSE" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gem_stream.status(), StatusCode::OK);
    let gem_sse = String::from_utf8(
        gem_stream
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(gem_sse.contains("Reply (gemini-3.5-flash-lite)"));

    // ------------------------------------------------------------------------
    // 5. Explicit `x-vm2api-gemini-transport: google_ai_plan` override.
    // ------------------------------------------------------------------------
    let off_state = GatewayHttpState::new(Arc::clone(&handover), Some(dataplane.clone()))
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir.clone()),
            base_url: None,
            rewrite_enabled: false,
        });
    let off_app = build_gateway_router(off_state);
    let hdr_override = off_app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header("x-vm2api-gemini-transport", "google_ai_plan")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Header override" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hdr_override.status(), StatusCode::OK);

    // ------------------------------------------------------------------------
    // Verify the five aliases at the HTTP boundary, including a placeholder
    // split between two SSE deltas. Non-Google policies must not mask input.
    let saved = std::fs::read(&routing_path).unwrap();
    for vendor in ["anthropic", "openai", "google", "unconfigured"] {
        let mut policy: Value = serde_json::from_slice(&saved).unwrap();
        vm2_core::routing::vendors::migrate(&mut policy).unwrap();
        policy["compatibility"]["craggemini_persona_preset"] = "official_full".into();
        policy["compatibility"]["craggemini_usage_passthrough_presets"]["official_full"] =
            true.into();
        policy["gemini"]["official_forward"]["system_prompt_mode"] = "append".into();
        policy["gemini"]["official_forward"]["system_prompt_text"] = "SYN_PLAN_INJECTED_123".into();
        if vendor == "unconfigured" {
            policy["vendors"]["google"]["redaction"] = json!({"enabled":true,"unconfigured":true});
        } else {
            policy["vendors"][vendor]["redaction"] =
                json!({"enabled":true,"words":["native-private", "SYN_PLAN_INJECTED_123"]});
        }
        std::fs::write(&routing_path, policy.to_string()).unwrap();
        fleet.reload_routing_now();
        for (path, stream, failure) in [
            (
                "/v1/google-ai-plan/v1beta/interactions:createPerUserQuota",
                true,
                false,
            ),
            (
                "/v1/google-ai-plan/interactions:createPerUserQuota",
                false,
                false,
            ),
            (
                "/google-ai-plan/v1beta/interactions:createPerUserQuota",
                true,
                false,
            ),
            (
                "/google-ai-plan/interactions:createPerUserQuota",
                false,
                false,
            ),
            ("/v1beta/interactions:createPerUserQuota", true, false),
            ("/v1beta/interactions:createPerUserQuota", true, true),
        ] {
            if failure && vendor != "google" {
                continue;
            }
            let input = if failure {
                "fail:native-private"
            } else {
                "echo:native-private"
            };
            let req = json!({"model":"gemini-4-carbon","stream":stream,"input":input});
            let hits_before = interactions_hits.load(Ordering::SeqCst);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(path)
                        .header("authorization", "Bearer sk-user-all")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let text = std::str::from_utf8(&bytes).unwrap();
            if vendor == "unconfigured" {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                let error: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(error["error"]["status"], "UNAVAILABLE");
                assert!(!text.contains("native-private"));
                assert_eq!(hits_before, interactions_hits.load(Ordering::SeqCst));
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{path} {text}");
            let wire = google_hits.lock().unwrap().last().unwrap().2.clone();
            if vendor == "google" {
                let prefix = if failure { "fail" } else { "echo" };
                assert_eq!(wire["system_instruction"], "[[KIN_REDACT_0001]]");
                assert_eq!(wire["input"], format!("{prefix}:[[KIN_REDACT_0002]]"));
            } else {
                assert_eq!(wire["input"], input);
                assert_eq!(wire["system_instruction"], "SYN_PLAN_INJECTED_123");
            }
            assert!(!text.contains("SYN_PLAN_INJECTED_123"));
            let logs = log_sink.usage.lock().unwrap();
            let row = logs.last().unwrap();
            assert_eq!(row.path.as_deref(), Some(path));
            assert!(!format!("{row:?}").contains("native-private"));
            if failure {
                assert_eq!(row.final_state.as_deref(), Some("error"));
                assert!(text.contains("REDACT") && !text.contains("native-private"));
                continue;
            }
            assert!(!text.contains("REDACT"));
            if stream {
                let joined: String = text
                    .lines()
                    .filter_map(|line| {
                        serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok()
                    })
                    .filter(|v| v["index"] == 0)
                    .filter_map(|v| v["delta"]["text"].as_str().map(str::to_owned))
                    .collect();
                assert_eq!(joined, "native-private");
            } else {
                let body: Value = serde_json::from_str(text).unwrap();
                assert_eq!(body["outputs"][0]["text"], "native-private");
            }
        }
    }
    std::fs::write(&routing_path, saved).unwrap();
    fleet.reload_routing_now();

    // 6. Single-pass error classification & raw Google RPC `details` preservation
    // ------------------------------------------------------------------------
    // 6a. Native `:createPerUserQuota` preserves Retry-After + raw QuotaFailure details!
    *mock_mode.lock().unwrap() = MockInteractionsMode::QuotaPerDayExhausted;
    let native_429 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(native_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        native_429.headers().get("retry-after"),
        Some(&HeaderValue::from_static("3660"))
    );
    let native_429_json = json_body(native_429).await;
    assert_eq!(
        native_429_json["error"]["details"][0]["@type"],
        "type.googleapis.com/google.rpc.QuotaFailure"
    );

    // 6a-verify: DailyLimitReached MUST cool down exact model `gemini-4-hydrogen` on `env-shared`
    // (0 upstream hits on immediate retry), while leaving `gemini-4-neon` schedulable in 6b!
    let hits_after_hydro_429 = interactions_hits.load(Ordering::SeqCst);
    let hydro_cooled = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Retry cooled model" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hydro_cooled.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_after_hydro_429,
        "daily-limited model `gemini-4-hydrogen` MUST be cooled down in scheduler"
    );

    // 6b. Translated protocol gets rich classified message WITHOUT double "429 429" prefix!
    let trans_429 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trans_429.status(), StatusCode::TOO_MANY_REQUESTS);
    let trans_429_msg = json_body(trans_429).await["error"]["message"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    assert!(
        trans_429_msg.contains("resets in 1h 1m"),
        "expected formatted Retry-After reset window, got: {trans_429_msg}"
    );
    assert!(
        !trans_429_msg.contains("429 429"),
        "must not double-classify error message: {trans_429_msg}"
    );

    // 6c. 403 SERVICE_DISABLED: non-retryable (1 upstream hit) & MUST NOT set reauth_required!
    *mock_mode.lock().unwrap() = MockInteractionsMode::ServiceDisabled;
    let hits_before_sd = interactions_hits.load(Ordering::SeqCst);
    let sd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "Hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sd_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(interactions_hits.load(Ordering::SeqCst), hits_before_sd + 1);
    assert!(
        !gap_store
            .get_credential_status("env-shared")
            .reauth_required
    );

    // 6d. 429 QuotaPerDay=0 (ModelNotOnPlan): non-retryable (1 upstream hit)!
    *mock_mode.lock().unwrap() = MockInteractionsMode::QuotaPerDayZero;
    let hits_before_zero = interactions_hits.load(Ordering::SeqCst);
    let zero_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zero_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        interactions_hits.load(Ordering::SeqCst),
        hits_before_zero + 1
    );

    // ------------------------------------------------------------------------
    // 7. Native `:createPerUserQuota` truncated & SSE-error streams MUST fail
    //    closed (502 for stream=false, final_state="truncated" for stream=true)!
    // ------------------------------------------------------------------------
    *mock_mode.lock().unwrap() = MockInteractionsMode::TruncatedAfterFirstDelta;
    let trunc_nonstream = app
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
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Trunc test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        trunc_nonstream.status(),
        StatusCode::BAD_GATEWAY,
        "truncated non-stream native Interactions MUST return 502, never 200/null"
    );

    let log_len_before = log_sink.usage.lock().unwrap().len();
    let trunc_stream = app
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
                        "stream": true,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Trunc SSE" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trunc_stream.status(), StatusCode::OK);
    let _ = trunc_stream.into_body().collect().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    {
        let logs = log_sink.usage.lock().unwrap();
        assert!(logs.len() > log_len_before);
        let last = logs.last().unwrap();
        assert_eq!(
            last.final_state.as_deref(),
            Some("truncated"),
            "truncated native SSE stream MUST NOT log final_state='verified'"
        );
    }

    *mock_mode.lock().unwrap() = MockInteractionsMode::SseErrorFrame;
    let sse_err_nonstream = app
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
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "SSE err" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_err_nonstream.status(), StatusCode::BAD_GATEWAY);
    assert!(
        json_body(sse_err_nonstream)
            .await
            .to_string()
            .contains("Upstream generation exploded")
    );

    // ------------------------------------------------------------------------
    // 8. Mid-stream truncation AFTER first byte under `auto_fallback` MUST NOT
    //    trigger a secondary CRAGGemini UDS fallback!
    // ------------------------------------------------------------------------
    #[cfg(unix)]
    {
        gap_store
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();
        *mock_mode.lock().unwrap() = MockInteractionsMode::TruncatedAfterFirstDelta;
        let crag_before = craggemini_hits.load(Ordering::SeqCst);
        let mid_drop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-carbon",
                            "stream": true,
                            "messages": [{ "role": "user", "content": "Drop mid-stream" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mid_drop.status(), StatusCode::OK);
        let body_txt = String::from_utf8(
            mid_drop
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body_txt.contains("Partial chunk before drop"));
        assert_eq!(
            craggemini_hits.load(Ordering::SeqCst),
            crag_before,
            "auto_fallback MUST NEVER fire after first byte has been committed"
        );
    }

    // Exercise both writers against the same file, with the panel already loaded.
    let panel = vm2_panel::routing::RoutingRuntime::load(
        routing_path.clone(),
        Arc::new(vm2_panel::routing::NoRoutingHooks),
    )
    .unwrap();
    panel
        .put(json!({"gemini":{"default_google_search":false}}))
        .await
        .unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/panel/gemini/google-ai-plan/config")
                .header(header::COOKIE, "kin_panel_token=sk-master-admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"oauth_client_secret":"synthetic-rotation"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["config"]["oauth_client_secret"],
        "********"
    );
    assert_eq!(
        fleet.routing().raw["gemini"]["default_google_search"],
        false
    );
    panel
        .put(json!({"quota":{"exhaustion_guard":true}}))
        .await
        .unwrap();
    fleet.reload_routing_now();
    let config = gap_client.current_config();
    assert_eq!(config.oauth_client_secret, "synthetic-rotation");
    assert_eq!(config.user_agent, "vm2api-ua/3.0");
    let _ = std::fs::remove_dir_all(&dir);
}
