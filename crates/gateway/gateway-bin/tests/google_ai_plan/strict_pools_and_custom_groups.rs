use super::fixtures::{
    AllowAllLicense, FileBackedTestFleet, TestAuthStore, TestLogSink, bootstrap_gemini_engine,
    json_body, temp_test_dir,
};
use super::mock_upstreams::spawn_mock_google_server;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use compact_str::CompactString;
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayDataPlane, GatewayHttpState, GatewayRole,
    GatewayRuntimeMeta, HandoverCoordinator, build_gateway_router,
};
use gateway_risk::NoopPreDispatchGate;
use gateway_store::ApiKeyAuthRecord;
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, generate_dpop_key,
};
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

pub(crate) async fn strict_pool_google_ai_plan_exhausted_returns_actionable_hint_with_boundaries() {
    use gateway_upstream::StandaloneGoogleAiPlanEnv;
    use scheduler_proto::{
        NodeTelemetryUpdate, PoolBindingMode, ProviderScope, TelemetryBatchRequest, TelemetrySource,
    };

    let dir = std::env::temp_dir().join(format!(
        "vm2api-gap-strict-pool-hint-{}",
        uuid::Uuid::new_v4()
    ));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let (mock_base, google_hits) = spawn_mock_google_server(
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(String::new())),
    )
    .await;

    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({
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
                    "oauth_client_secret": "e2e-csec",
                    "user_agent": "pi/0.68.0"
                }
            }
        }),
    );

    let mut keys = HashMap::new();
    // Strict-pool key bound to custom Gemini pool `pool-gem-no-gap` whose CRAGGemini member lacks Google AI Plan OAuth
    keys.insert(
        "sk-strict-no-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_no_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-no-gap")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-no-gap"
            })),
            ..Default::default()
        },
    );
    // Strict-pool key bound to custom Gemini pool `pool-gem-ready-gap` whose member DOES have ready Google AI Plan OAuth
    keys.insert(
        "sk-strict-ready-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_ready_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-ready-gap")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-ready-gap"
            })),
            ..Default::default()
        },
    );
    // Strict-pool key bound to custom Gemini pool `pool-gem-cooldown` (exhausted non-google-ai-plan route boundary)
    keys.insert(
        "sk-strict-non-gap-exhausted".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_non_gap_exhausted"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-cooldown")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-cooldown"
            })),
            ..Default::default()
        },
    );
    // Legacy-scope key pinned to CRAGGemini member without Google AI Plan OAuth (non-strict_pool boundary)
    keys.insert(
        "sk-legacy-pinned-no-gap".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_legacy_pinned_no_gap"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "pool_binding_mode": "legacy_scope",
                "allowed_gemini_envs": ["env-crag-unbound"]
            })),
            ..Default::default()
        },
    );
    // Legacy-scope unbound key (can schedule standalone Google AI Plan account via built-in virtual pool)
    keys.insert(
        "sk-legacy-unbound".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_legacy_unbound"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "pool_binding_mode": "legacy_scope"
            })),
            ..Default::default()
        },
    );

    let auth_store = Arc::new(TestAuthStore {
        keys,
        billing: Mutex::new(Vec::new()),
    });
    let log_sink = Arc::new(TestLogSink::default());

    let mk_node = |id: &str, enabled: bool| BackendNodeConfig {
        node_key: CompactString::from(format!("gemini_env:{id}")),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::from(id),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 4,
            ..Default::default()
        },
        enabled,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let mk_member = |id: &str, order: i32| PoolMemberConfig {
        node_key: CompactString::from(format!("gemini_env:{id}")),
        node_type: NodeType::GeminiEnv,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: Some(5),
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: order,
    };

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-4162"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                mk_node("env-crag-unbound", true),
                mk_node("env-crag-ready-gap", true),
                mk_node("env-crag-cooldown", true),
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    provider_scope: ProviderScope::Google,
                    members: vec![
                        mk_member("env-crag-unbound", 1),
                        mk_member("env-crag-ready-gap", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_all__"),
                    provider_scope: ProviderScope::Mixed,
                    members: vec![
                        mk_member("env-crag-unbound", 1),
                        mk_member("env-crag-ready-gap", 2),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-no-gap"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-unbound", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-ready-gap"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-ready-gap", 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-cooldown"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-crag-cooldown", 1)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });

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
    // Bind Google AI Plan OAuth on `env-crag-ready-gap`, then mark it temporarily unschedulable (cooldown)
    // so `pool-gem-ready-gap` exhausts despite having a ready Google AI Plan member.
    gap_store
        .save_credential("env-crag-ready-gap", make_cred("tok-ready-gap"))
        .await
        .unwrap();
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:env-crag-ready-gap"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(Some(CompactString::const_new("cooldown"))),
                    ..NodeTelemetryUpdate::default()
                },
                NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:env-crag-cooldown"),
                    schedulable: Some(false),
                    unschedulable_reason: Some(Some(CompactString::const_new("cooldown"))),
                    ..NodeTelemetryUpdate::default()
                },
            ],
        },
    );

    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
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
        auth_store,
        fleet_store: fleet,
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink,
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let app = build_gateway_router(
        GatewayHttpState::new(
            handover,
            DataplaneMode::Anthropic,
            "127.0.0.1:1",
            Some(dataplane),
        )
        .with_dataplane_platforms(DataplanePlatforms::all())
        .with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        }),
    );

    let _ = PoolBindingMode::StrictPool;

    // Boundary 1: BEFORE any standalone Google AI Plan account exists, `strict_pool` on `pool-gem-no-gap`
    // MUST keep the default `503 pool_exhausted` message without falsely claiming standalone accounts exist.
    let no_standalone_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_standalone_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let no_standalone_json = json_body(no_standalone_resp).await;
    assert_eq!(no_standalone_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        no_standalone_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Now add a ready standalone Google AI Plan account and sync it to built-in virtual pools.
    gap_store
        .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
            id: "gap-solo-1".to_owned(),
            name: "Ultra Solo 01".to_owned(),
            proxy_id: None,
            proxy_url: None,
            schedulable: true,
            schedule_level: Some(5),
            weight: 10,
            pool_ids: vec![],
            created_at_ms: 0,
            updated_at_ms: 0,
        })
        .await
        .unwrap();
    gap_store
        .save_credential("gap-solo-1", make_cred("tok-solo-1"))
        .await
        .unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    // Positive 1: Anthropic Messages on `/v1/google-ai-plan/v1/messages` with `strict_pool` key ->
    // STILL 503 + `pool_exhausted`, with clear actionable hint!
    let msg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(msg_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let msg_json = json_body(msg_resp).await;
    assert_eq!(msg_json["error"]["code"], "pool_exhausted");
    let msg_text = msg_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg_text.starts_with("no eligible available node in pool"),
        "expected backward-compatible prefix, got: {msg_text}"
    );
    assert!(
        msg_text.contains("pool-gem-no-gap")
            && msg_text.contains("__virtual_gemini__")
            && msg_text.contains("strict_pool")
            && msg_text.contains("legacy_scope")
            && msg_text.contains("CRAGGemini"),
        "expected actionable standalone Google AI Plan hint, got: {msg_text}"
    );

    // Positive 2: OpenAI Chat on `/v1/google-ai-plan/v1/chat/completions` with `strict_pool` key ->
    // STILL 503 + `pool_exhausted`, with actionable hint!
    let chat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let chat_json = json_body(chat_resp).await;
    assert_eq!(chat_json["error"]["code"], "pool_exhausted");
    let chat_text = chat_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        chat_text.contains("pool-gem-no-gap")
            && chat_text.contains("__virtual_gemini__")
            && chat_text.contains("legacy_scope"),
        "expected actionable hint on OpenAI Chat, got: {chat_text}"
    );

    // Positive 2b: OpenAI Responses on `/v1/google-ai-plan/v1/responses` & Gemini v1beta on
    // `/v1/google-ai-plan/v1beta/models/gemini-4-neon:generateContent` -> STILL 503 with actionable hint!
    let resp_api_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/responses")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": "hi"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_api_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let resp_api_json = json_body(resp_api_resp).await;
    assert_eq!(resp_api_json["error"]["code"], "pool_exhausted");
    let resp_api_text = resp_api_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        resp_api_text.contains("pool-gem-no-gap")
            && resp_api_text.contains("__virtual_gemini__")
            && resp_api_text.contains("legacy_scope"),
        "expected actionable hint on OpenAI Responses, got: {resp_api_text}"
    );

    let gemini_v1b_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/models/gemini-4-neon:generateContent")
                .header("x-goog-api-key", "sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gemini_v1b_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let gemini_v1b_json = json_body(gemini_v1b_resp).await;
    assert_eq!(gemini_v1b_json["error"]["code"], 503);
    assert_eq!(gemini_v1b_json["error"]["status"], "UNAVAILABLE");
    let gemini_v1b_text = gemini_v1b_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        gemini_v1b_text.contains("pool-gem-no-gap")
            && gemini_v1b_text.contains("__virtual_gemini__")
            && gemini_v1b_text.contains("legacy_scope"),
        "expected actionable hint on Gemini v1beta, got: {gemini_v1b_text}"
    );

    // Positive 3: Native Interactions on `/v1/google-ai-plan/v1beta/interactions:createPerUserQuota` ->
    // preserves 503 Gemini `UNAVAILABLE` (`schedule_unavailable` branch) AND includes actionable hint + summary!
    let inter_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-strict-no-gap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "hi" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inter_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let inter_json = json_body(inter_resp).await;
    assert_eq!(inter_json["error"]["code"], 503);
    assert_eq!(inter_json["error"]["status"], "UNAVAILABLE");
    let inter_text = inter_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        inter_text.contains("pool-gem-no-gap")
            && inter_text.contains("__virtual_gemini__")
            && inter_text.contains("legacy_scope")
            && inter_text.contains("resolved_pool=pool-gem-no-gap"),
        "expected actionable hint + summary on native interactions, got: {inter_text}"
    );

    // Boundary 2: Non-`google-ai-plan` route (`/v1/chat/completions`) with `strict_pool` exhausted pool ->
    // MUST preserve exact default message `"no eligible available node in pool"`.
    let non_gap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-strict-non-gap-exhausted")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let non_gap_status = non_gap_resp.status();
    let non_gap_json = json_body(non_gap_resp).await;
    assert_eq!(
        non_gap_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "unexpected non_gap_resp: {non_gap_json}"
    );
    assert_eq!(non_gap_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        non_gap_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Boundary 3: Non-`strict_pool` (`legacy_scope`) key on `/v1/google-ai-plan/v1/messages` ->
    // MUST preserve exact default message `"no eligible available node in pool"`.
    let legacy_pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-legacy-pinned-no-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_pin_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let legacy_pin_json = json_body(legacy_pin_resp).await;
    assert_eq!(legacy_pin_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        legacy_pin_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Boundary 4: `strict_pool` key whose custom pool DOES have a ready Google AI Plan member
    // (temporarily in cooldown) -> MUST preserve exact default message `"no eligible available node in pool"`.
    let ready_pool_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-strict-ready-gap")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready_pool_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let ready_pool_json = json_body(ready_pool_resp).await;
    assert_eq!(ready_pool_json["error"]["code"], "pool_exhausted");
    assert_eq!(
        ready_pool_json["error"]["message"],
        "no eligible available node in pool"
    );

    // Sanity check (#4162): `legacy_scope` unbound key succeeds 200 on the standalone account.
    let legacy_ok_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/messages")
                .header("x-api-key", "sk-legacy-unbound")
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "max_tokens": 32,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let legacy_ok_status = legacy_ok_resp.status();
    let legacy_ok_json = json_body(legacy_ok_resp).await;
    assert_eq!(
        legacy_ok_status,
        StatusCode::OK,
        "unexpected legacy_ok_resp: {legacy_ok_json}"
    );
    assert!(
        !google_hits.lock().unwrap().is_empty(),
        "legacy_scope key should dispatch to standalone Google AI Plan account"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// #4162 (option 2): standalone Google AI Plan accounts join CUSTOM Gemini group pools via
/// the explicit `pool_ids` field, not automatically. A `strict_pool` key whose default pool
/// is a custom Gemini group can then schedule onto them; accounts without explicit
/// memberships stay in the virtual pools only (actionable-hint 503 boundary unchanged).
pub(crate) async fn standalone_accounts_join_custom_gemini_pools() {
    use gateway_upstream::StandaloneGoogleAiPlanEnv;
    let engine = bootstrap_gemini_engine(&["env-a"]);
    // Add two custom Gemini group pools, each with one CRAGGemini member. Only `team-gemini`
    // is opted into below; `other-gemini` must NOT receive the standalone account.
    {
        let mut snap = engine.config_snapshot().raw.clone();
        snap.config_version += 1;
        for (pool_id, order) in [("team-gemini", 1), ("other-gemini", 2)] {
            snap.pools.push(PoolConfig {
                id: CompactString::const_new(pool_id),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:env-a"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("env-a"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: order,
                }],
                ..Default::default()
            });
        }
        let resp = engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: snap.config_version,
            config_snapshot: snap,
        });
        assert!(resp.ok && resp.applied, "custom pools must be synced");
    }

    let dir = temp_test_dir("custom-pool-join");
    let gap_store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
    gap_store
        .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
            id: "gap-standalone-1".to_owned(),
            name: "standalone-1".to_owned(),
            proxy_id: None,
            proxy_url: None,
            schedulable: true,
            schedule_level: Some(5),
            weight: 10,
            // Explicit membership; the bogus id exercises the skip-unknown-pool guard.
            pool_ids: vec!["team-gemini".to_owned(), "no-such-pool".to_owned()],
            created_at_ms: current_time_ms(),
            updated_at_ms: current_time_ms(),
        })
        .await
        .unwrap();
    let cred = StoredGoogleAiPlanCredential {
        access_token: "tok-standalone".to_owned(),
        refresh_token: "rt-standalone".to_owned(),
        expires_at_ms: current_time_ms() + 3_600_000,
        dpop_key: generate_dpop_key().unwrap(),
        dpop_nonce: None,
        granted_scopes: vec!["openid".to_owned()],
        email: Some("standalone@ultra.dev".to_owned()),
        sub: Some("sub-standalone".to_owned()),
        reauth_required: false,
        last_error: None,
        updated_at_ms: current_time_ms(),
    };
    gap_store
        .save_credential("gap-standalone-1", cred)
        .await
        .unwrap();

    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let snap = engine.config_snapshot();
    let custom = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "team-gemini")
        .expect("custom pool present");
    assert!(
        custom
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must join the opted-in custom Gemini group pool: {:?}",
        custom.members
    );
    // Pools that were NOT opted into must not receive the account (no auto-join), and the
    // bogus pool id must have been skipped silently.
    let other = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "other-gemini")
        .expect("other custom pool present");
    assert!(
        !other
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must NOT auto-join pools without explicit pool_ids membership"
    );
    assert!(
        !snap
            .raw
            .pools
            .iter()
            .any(|p| p.id.as_str() == "no-such-pool"),
        "unknown pool ids must be skipped, never invented"
    );
    // The built-in virtual pools keep it as well.
    let virtual_gemini = snap
        .raw
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_gemini__")
        .unwrap();
    assert!(
        virtual_gemini
            .members
            .iter()
            .any(|m| m.node_key.as_str() == "gemini_env:gap-standalone-1"),
        "standalone account must stay in __virtual_gemini__"
    );
}
