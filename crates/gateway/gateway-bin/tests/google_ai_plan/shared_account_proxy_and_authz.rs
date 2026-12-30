use super::fixtures::{
    AllowAllLicense, MutableTestFleet, TestAuthStore, TestLogSink, json_body, temp_test_dir,
};
#[cfg(unix)]
use super::mock_upstreams::spawn_mock_craggemini_uds;
use super::mock_upstreams::{spawn_mock_google_server, spawn_recording_http_proxy};
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use compact_str::CompactString;
use gateway_bin::{
    GatewayDataPlane, GatewayHttpState, GatewayRole, GatewayRuntimeMeta, HandoverCoordinator,
    build_gateway_router,
};
use gateway_platform::google_interactions::GoogleAiPlanTransportMode;
use gateway_risk::NoopPreDispatchGate;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord};
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore, PriceCatalog,
    StoredGoogleAiPlanCredential, current_time_ms, generate_dpop_key,
};
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, ConfigSyncRequest, MemberRole,
    NodeCapacityConfig, NodeType, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

pub(crate) async fn shared_account_overlay_proxy_and_key_authz_regressions_e2e() {
    use scheduler_proto::{
        NodeTelemetryUpdate, PoolBindingMode, ProviderScope, TelemetryBatchRequest, TelemetrySource,
    };

    let dir = temp_test_dir("audit-fixes");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let fail_interactions = Arc::new(AtomicBool::new(false));
    let expected_nonce = Arc::new(Mutex::new(String::new()));
    let (mock_base, google_hits) =
        spawn_mock_google_server(Arc::clone(&fail_interactions), Arc::clone(&expected_nonce)).await;
    let (proxy_url, proxy_hits) = spawn_recording_http_proxy(mock_base.clone()).await;

    let routing = json!({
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
                "user_agent": "vm2api-audit/1.0"
            }
        }
    });

    // Shared CRAGGemini accounts in FleetSnapshotStore:
    // - `env-shared-proxied`: has inline HTTP proxy URL (Bug 1 + Bug 2).
    // - `env-shared-bad-proxy`: has configured `proxy_id` with no PG (Bug 1 fail-closed).
    // - `env-pin-target`: second shared account for Bug 3 `allowed_gemini_envs` pinning.
    let fleet = MutableTestFleet::new(
        routing,
        vec![
            (
                "gemini_env:env-shared-proxied".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-shared-proxied"),
                    node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_url: Some(proxy_url.clone()),
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-shared-bad-proxy".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-shared-bad-proxy"),
                    node_key: CompactString::const_new("gemini_env:env-shared-bad-proxy"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-disabled-or-missing")),
                    proxy_url: None,
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-pin-target".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-pin-target"),
                    node_key: CompactString::const_new("gemini_env:env-pin-target"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_url: Some(proxy_url.clone()),
                    proxy_ready: true,
                    schedulable: true,
                    ..Default::default()
                },
            ),
        ],
    );

    let mut extra_keys = TestAuthStore::new().keys.clone();
    extra_keys.insert(
        "sk-anth-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_anth"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "group_type": "anthropic" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-openai-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_openai"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "group_type": "openai" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-api-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_api"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api", "group_type": "all" })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-target".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_target"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-pin-target"]
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-bad-proxy".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_bad_px"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-shared-bad-proxy"]
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-resource-empty".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_res_empty"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "permission_tier": "resource",
                "allowed_gemini_envs": []
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-gemini".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_gem"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-only")],
            tier_policy: Some(json!({
                "group_type": "anthropic",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-claude".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_claude"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-claude-only")],
            tier_policy: Some(json!({
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-claude-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pool-api-only".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pool_api_only"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool-gem-only")],
            tier_policy: Some(json!({
                "category": "api",
                "group_type": "all",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool-gem-only"
            })),
            ..Default::default()
        },
    );
    extra_keys.insert(
        "sk-pin-shared".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_pin_shared"),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "group_type": "gemini",
                "allowed_gemini_envs": ["env-shared-proxied"]
            })),
            ..Default::default()
        },
    );
    let auth_store = Arc::new(TestAuthStore {
        keys: extra_keys,
        billing: Mutex::new(Vec::new()),
    });
    let log_sink = Arc::new(TestLogSink::default());

    // Build SchedulerEngine where `env-shared-proxied` has:
    // - non-empty CRAGGemini `supported_models` OMITTING `gemini-3.5-flash-lite`
    // - CRAG side DISABLED (`enabled = false` on node & virtual pool members)
    // - higher priority (`weight_tier = 10`) than `env-pin-target` (`weight_tier = 5`)
    let build_shared_snapshot = |config_version: u64, shared_enabled: bool| -> ConfigSnapshot {
        let mk_node = |id: &str, tier: u16, enabled: bool, models: Vec<&str>| BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            provider: Provider::Google,
            protocol: Some(CompactString::const_new("gemini")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: tier,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: models.into_iter().map(CompactString::from).collect(),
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let mk_member = |id: &str, tier: u16, enabled: bool, order: i32| PoolMemberConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            enabled,
            member_role: MemberRole::Active,
            weight_tier_override: Some(tier),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        let nodes = vec![
            mk_node(
                "env-shared-proxied",
                10,
                shared_enabled,
                vec!["gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon"],
            ),
            mk_node(
                "env-pin-target",
                5,
                true,
                vec!["gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon"],
            ),
            mk_node("env-shared-bad-proxy", 1, true, vec![]),
        ];
        let virtual_members = vec![
            mk_member("env-shared-proxied", 10, shared_enabled, 1),
            mk_member("env-pin-target", 5, true, 2),
            mk_member("env-shared-bad-proxy", 1, true, 3),
        ];
        ConfigSnapshot {
            config_version,
            nodes,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    provider_scope: ProviderScope::Google,
                    members: virtual_members.clone(),
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_all__"),
                    provider_scope: ProviderScope::Mixed,
                    members: virtual_members,
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-gem-only"),
                    provider_scope: ProviderScope::Google,
                    members: vec![mk_member("env-pin-target", 5, true, 1)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool-claude-only"),
                    provider_scope: ProviderScope::Anthropic,
                    members: vec![],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    };

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-audit"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: build_shared_snapshot(1, false),
        ..Default::default()
    });

    // Also mark `env-shared-proxied` CRAG seat unlicensed (`crag_license_ok = false`) AND
    // CRAG-side disabled via telemetry (`schedulable = false, unschedulable_reason = "disabled"`),
    // matching Node `src/lib/gemini/scheduler.mjs` telemetry for disabled/unauthenticated CRAG accounts!
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                crag_license_ok: Some(false),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("disabled"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );
    // Also set a live telemetry override on an unrelated node (`env-pin-target`) to verify
    // `sync_standalone_envs_to_scheduler` NEVER wipes live telemetry on base nodes.
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-pin-target"),
                model_allowlist: Some(Some(vec![
                    CompactString::const_new("gemini-3.5-flash-lite"),
                    CompactString::const_new("gemini-4-hydrogen"),
                ])),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );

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
        .save_credential("env-shared-proxied", make_cred("tok-proxied"))
        .await
        .unwrap();
    gap_store
        .save_credential("env-pin-target", make_cred("tok-pin-target"))
        .await
        .unwrap();
    gap_store
        .save_credential("env-shared-bad-proxy", make_cred("tok-bad-proxy"))
        .await
        .unwrap();
    gap_store
        .set_transport_mode(
            "env-shared-proxied",
            GoogleAiPlanTransportMode::GoogleAiPlan,
        )
        .await
        .unwrap();

    let gap_client = GoogleAiPlanClient::new(Arc::clone(&gap_store), fleet.clone());
    // Sync shared-account overlay augmentation WITHOUT bumping `config_version`.
    gap_store.sync_standalone_envs_to_scheduler(&engine);
    assert_eq!(
        engine.config_snapshot().config_version(),
        1,
        "shared account overlay augmentation MUST NOT bump config_version"
    );

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    #[cfg(unix)]
    let audit_craggemini_sock = dir.join("craggemini-audit.sock");
    #[cfg(unix)]
    let audit_craggemini_hits = spawn_mock_craggemini_uds(&audit_craggemini_sock).await;
    #[cfg(unix)]
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(audit_craggemini_sock),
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
    let state =
        GatewayHttpState::new(handover, Some(dataplane)).with_runtime_meta(GatewayRuntimeMeta {
            project_root: Some(dir.clone()),
            data_dir: Some(data_dir.clone()),
            base_url: Some("https://gw.example.test".to_owned()),
            rewrite_enabled: false,
        });
    let router = build_gateway_router(state);
    // Poll each request independently, as a server would. In debug builds the
    // proxy connector otherwise shares the stack with this entire fixture.
    let app = tower::service_fn(move |request: Request<Body>| {
        let response = router.clone().oneshot(request);
        async move { tokio::spawn(response).await.expect("gateway request task") }
    });

    // ------------------------------------------------------------------------
    // Bug 1 + Bug 2: Shared CRAGGemini account (`env-shared-proxied`) whose CRAG
    // catalog omitted `gemini-3.5-flash-lite` AND whose CRAG side is disabled +
    // unlicensed MUST schedule `gemini-3.5-flash-lite` via BOTH `/v1/google-ai-plan/*`
    // and normal `/v1/chat/completions` (`transport_mode = google_ai_plan`), AND
    // traffic MUST traverse its bound FleetSnapshotStore proxy (not direct IP)!
    // ------------------------------------------------------------------------
    let proxy_before = proxy_hits.load(Ordering::SeqCst);
    let resp_gap_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Shared flash-lite via gap" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_gap_chat.status(), StatusCode::OK);
    let body_gap_chat = json_body(resp_gap_chat).await;
    assert_eq!(
        body_gap_chat["choices"][0]["message"]["content"],
        "Hello from Google AI Plan (gemini-3.5-flash-lite)"
    );
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1,
        "Bearer tok-proxied",
        "expected highest-priority augmented shared account `env-shared-proxied` to be selected"
    );
    assert!(
        proxy_hits.load(Ordering::SeqCst) > proxy_before,
        "shared CRAGGemini account request MUST traverse its FleetSnapshotStore proxy, never direct IP"
    );

    // Also verify CRAG-side `auth_unverified` telemetry STILL allows Google AI Plan scheduling,
    // AND model aliases (`gemini-3.5-flash-lite-high`, `models/gemini-3.5-flash-lite`,
    // `google-ai-plan/gemini-4-hydrogen`) schedule cleanly without 503 ModelUnsupported!
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("auth_unverified"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );
    for (alias_model, expected_canonical) in [
        ("gemini-3.5-flash-lite-high", "gemini-3.5-flash-lite"),
        ("models/gemini-3.5-flash-lite", "gemini-3.5-flash-lite"),
        ("google-ai-plan/gemini-4-hydrogen", "gemini-4-hydrogen"),
    ] {
        let alias_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1/chat/completions")
                    .header("authorization", "Bearer sk-user-all")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": alias_model,
                            "stream": false,
                            "messages": [{ "role": "user", "content": format!("Alias {alias_model}") }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            alias_resp.status(),
            StatusCode::OK,
            "model alias '{alias_model}' MUST schedule on augmented shared account (CRAG auth_unverified)"
        );
        let alias_json = json_body(alias_resp).await;
        assert_eq!(
            alias_json["choices"][0]["message"]["content"],
            format!("Hello from Google AI Plan ({expected_canonical})")
        );
        if alias_model == "gemini-3.5-flash-lite-high" {
            let last_hit = google_hits.lock().unwrap().last().unwrap().clone();
            assert_eq!(
                last_hit.4["generation_config"]["thinking_level"], "high",
                "effort suffix from 'gemini-3.5-flash-lite-high' MUST be preserved into Interactions payload"
            );
        }
    }

    // Verify `sync_standalone_envs_to_scheduler` preserved `env-pin-target`'s live `model_allowlist`
    // (which allows `gemini-3.5-flash-lite` & `gemini-4-hydrogen` but NOT `gemini-4-neon`).
    let blocked_by_live_allowlist = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-neon",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Allowlist check" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_live_allowlist.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "overlay sync MUST NOT wipe live model_allowlist telemetry on base nodes"
    );

    // Bug 4: `auto_fallback` MUST NOT fall back to CRAGGemini when the requested model
    // (`gemini-3.5-flash-lite`) is only available via Google AI Plan overlay (omitted from CRAG catalog)!
    #[cfg(unix)]
    {
        gap_store
            .set_transport_mode("env-pin-target", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();
        gap_store.sync_standalone_envs_to_scheduler(&engine);
        fail_interactions.store(true, Ordering::SeqCst);
        let crag_hits_before = audit_craggemini_hits.load(Ordering::SeqCst);
        let google_hits_before = google_hits.lock().unwrap().len();
        let no_fb_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-pin-target")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-3.5-flash-lite",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Must not fallback to CRAG" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        fail_interactions.store(false, Ordering::SeqCst);
        engine.unrest(scheduler_proto::UnrestRequest {
            node_key: CompactString::const_new("gemini_env:env-pin-target"),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: false,
        });
        assert!(
            google_hits.lock().unwrap().len() > google_hits_before,
            "auto_fallback test must hit mock Google AI Plan upstream (not scheduler-only 503)"
        );
        assert_eq!(
            no_fb_resp.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "auto_fallback on overlay-only model should fail when Google AI Plan returns 503"
        );
        assert_eq!(
            audit_craggemini_hits.load(Ordering::SeqCst),
            crag_hits_before,
            "auto_fallback MUST NOT invoke CRAGGemini when model is only from Google AI Plan overlay"
        );
        gap_store
            .set_transport_mode("env-pin-target", GoogleAiPlanTransportMode::Inherit)
            .await
            .unwrap();
        gap_store.sync_standalone_envs_to_scheduler(&engine);
    }

    // Also works on normal `/v1/chat/completions` when `transport_mode = google_ai_plan`!
    let proxy_before_2 = proxy_hits.load(Ordering::SeqCst);
    let resp_normal_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Shared flash-lite via normal route" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_normal_chat.status(), StatusCode::OK);
    assert!(proxy_hits.load(Ordering::SeqCst) > proxy_before_2);

    // Node `sync_config(config_version = 2)` MUST preserve monotonicity AND retain the overlay augmentation!
    let sync_res = engine.sync_config(ConfigSyncRequest {
        config_version: 2,
        config_snapshot: build_shared_snapshot(2, false),
    });
    assert!(sync_res.applied);
    assert_eq!(sync_res.config_version, 2);
    assert!(
        engine
            .config_snapshot()
            .get_node("gemini_env:env-shared-proxied")
            .unwrap()
            .supported_models
            .iter()
            .any(|m| m.as_str() == "gemini-3.5-flash-lite")
    );

    // Bug 1 fail-closed: shared account with unresolvable `proxy_id` MUST fail closed and NEVER
    // hit the mock Google server directly!
    let direct_hits_before = google_hits.lock().unwrap().len();
    let bad_px_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-bad-proxy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Must not leak IP" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        bad_px_resp.status().is_server_error(),
        "expected fail-closed 5xx for unresolvable proxy_id, got {}",
        bad_px_resp.status()
    );
    assert_eq!(
        google_hits.lock().unwrap().len(),
        direct_hits_before,
        "unresolvable proxy_id MUST NOT fall back to direct egress to Google"
    );

    // ------------------------------------------------------------------------
    // Bug 3: API key `group_type` platform isolation & `allowed_gemini_envs` pinning
    // on `/v1/google-ai-plan/v1beta/interactions:createPerUserQuota` & `/v1/google-ai-plan/v1/models`
    // ------------------------------------------------------------------------
    for forbidden_key in [
        "sk-anth-only",
        "sk-openai-only",
        "sk-api-only",
        "sk-pool-claude",
        "sk-pool-api-only",
    ] {
        let m_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/google-ai-plan/v1/models")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            m_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on /v1/google-ai-plan/v1/models"
        );

        let m_single = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/google-ai-plan/v1/models/gemini-4-hydrogen")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            m_single.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on single model GET"
        );

        let i_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Forbidden" }] }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            i_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on native interactions"
        );

        let chat_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/google-ai-plan/v1/chat/completions")
                    .header("authorization", format!("Bearer {forbidden_key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-hydrogen",
                            "stream": false,
                            "messages": [{ "role": "user", "content": "Forbidden chat" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            chat_resp.status(),
            StatusCode::FORBIDDEN,
            "key {forbidden_key} MUST be rejected 403 on /v1/google-ai-plan/v1/chat/completions"
        );
    }

    // Pool-bound Gemini pool key (even with `group_type: "anthropic"`) IS allowed via its Gemini pool!
    let pool_gem_models = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pool-gemini")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pool_gem_models.status(), StatusCode::OK);
    let pool_gem_body = json_body(pool_gem_models).await;
    let pool_gem_ids: Vec<&str> = pool_gem_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(pool_gem_ids.len(), 5);
    assert!(pool_gem_ids.contains(&"gemini-helium"));
    let _ = PoolBindingMode::StrictPool; // keep import explicit

    // `allowed_gemini_envs: ["env-pin-target"]` MUST bypass higher-tier `env-shared-proxied`
    // and route strictly to `env-pin-target`!
    let pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Pinned env test" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_resp.status(), StatusCode::OK);
    assert_eq!(
        pin_resp.headers().get("x-vm2api-gemini-env"),
        Some(&HeaderValue::from_static("env-pin-target"))
    );
    assert_eq!(
        google_hits.lock().unwrap().last().unwrap().1,
        "Bearer tok-pin-target"
    );

    // `permission_tier: "resource"` with empty `allowed_gemini_envs: []` MUST fail closed on BOTH routes!
    let empty_models = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-resource-empty")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_models.status(), StatusCode::OK);
    assert!(
        json_body(empty_models).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "resource-tier key with empty allowed_gemini_envs MUST see zero models"
    );
    let empty_inter = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-resource-empty")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Empty pin" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        empty_inter.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "resource-tier key with empty allowed_gemini_envs MUST fail closed on native interactions"
    );

    // Unbind `env-pin-target` OAuth while `env-shared-proxied` remains ready:
    // `sk-pin-target` MUST now see zero models AND fail closed (never widening to `env-shared-proxied`)!
    gap_store.remove_credential("env-pin-target").await.unwrap();
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let pin_models_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pin-target")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_models_after.status(), StatusCode::OK);
    assert!(
        json_body(pin_models_after).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pinned key MUST see zero models once its pinned env is no longer ready"
    );
    let pin_inter_after = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1beta/interactions:createPerUserQuota")
                .header("authorization", "Bearer sk-pin-target")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-hydrogen",
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Pinned unready" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        pin_inter_after.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "pinned key MUST NOT fall back to unpinned accounts when its pinned env is unready"
    );

    // ------------------------------------------------------------------------
    // Bug 2 manual disable check: Explicitly setting `schedulable = false` (via
    // FleetSnapshotStore AND/OR scheduler telemetry) MUST still block `env-shared-proxied`
    // even though Google AI Plan OAuth is ready and `transport_mode = google_ai_plan`!
    // ------------------------------------------------------------------------
    gap_store
        .remove_credential("env-shared-bad-proxy")
        .await
        .unwrap();
    // 1) FleetSnapshotStore manual `schedulable = false` removes `force_enable_if_disabled`
    fleet.set_vm(
        "gemini_env:env-shared-proxied",
        VmRuntimeRecord {
            vm_id: CompactString::const_new("env-shared-proxied"),
            node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
            dataplane: CompactString::const_new("crag"),
            proxy_url: Some(proxy_url.clone()),
            proxy_ready: true,
            schedulable: false,
            ..Default::default()
        },
    );
    gap_store.sync_standalone_envs_to_scheduler(&engine);

    let blocked_by_vm_sched = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/google-ai-plan/v1/chat/completions")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3.5-flash-lite",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Should be blocked by manual disable" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_vm_sched.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "manual schedulable=false on VmRuntimeRecord MUST block Google AI Plan scheduling"
    );

    // 2) Restore VmRuntimeRecord.schedulable = true, then manually disable via telemetry `schedulable=false`
    fleet.set_vm(
        "gemini_env:env-shared-proxied",
        VmRuntimeRecord {
            vm_id: CompactString::const_new("env-shared-proxied"),
            node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
            dataplane: CompactString::const_new("crag"),
            proxy_url: Some(proxy_url),
            proxy_ready: true,
            schedulable: true,
            ..Default::default()
        },
    );
    gap_store.sync_standalone_envs_to_scheduler(&engine);
    engine.update_telemetry_from(
        TelemetrySource::ControlPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new("gemini_env:env-shared-proxied"),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("schedulable_false"))),
                ..NodeTelemetryUpdate::default()
            }],
        },
    );

    let blocked_by_telemetry_sched = app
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
                        "stream": false,
                        "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "Blocked by telemetry schedulable=false" }] }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        blocked_by_telemetry_sched.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "manual schedulable=false telemetry MUST block Google AI Plan scheduling"
    );

    // Pinned key whose pinned env is manually disabled via live telemetry MUST see 0 models!
    let pin_shared_models_disabled = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/google-ai-plan/v1/models")
                .header("authorization", "Bearer sk-pin-shared")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_shared_models_disabled.status(), StatusCode::OK);
    assert!(
        json_body(pin_shared_models_disabled).await["data"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pinned key MUST see zero models when its pinned env is manually disabled via telemetry"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
