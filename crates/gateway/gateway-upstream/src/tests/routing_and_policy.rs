use super::*;

pub(super) async fn api_key_scope_enforces_owner_id_allowed_models_and_key_bound_default_pool() {
    let h_other = Arc::new(AtomicUsize::new(0));
    let h_own = Arc::new(AtomicUsize::new(0));
    let ok_chunks: Vec<&'static [u8]> = vec![
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_scope\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    let (url_other, t_other) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        ok_chunks.clone(),
        Arc::clone(&h_other),
    )
    .await;
    let (url_own, t_own) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        ok_chunks,
        Arc::clone(&h_own),
    )
    .await;

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![
            BackendNodeConfig {
                node_key: CompactString::const_new("api_endpoint:ep-other"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ep-other"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: Some(CompactString::const_new("tenant-99")),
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
            },
            BackendNodeConfig {
                node_key: CompactString::const_new("api_endpoint:ep-own"),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("ep-own"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: Some(CompactString::const_new("tenant-42")),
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
            },
        ],
        pools: vec![PoolConfig {
            id: CompactString::const_new("__virtual_claude__"),
            members: vec![
                PoolMemberConfig {
                    node_key: CompactString::const_new("api_endpoint:ep-other"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep-other"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
                PoolMemberConfig {
                    node_key: CompactString::const_new("api_endpoint:ep-own"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep-own"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(5),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 2,
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: snap,
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep-other", url_other), ("ep-own", url_own)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let make_scoped_key = || {
        let mut key = sample_api_key();
        key.owner_id = Some(CompactString::const_new("tenant-42"));
        key.allowed_models = vec![CompactString::const_new("claude-sonnet-4-6")];
        key.allowed_pool_ids = vec![CompactString::const_new("__virtual_claude__")];
        key.tier_policy = Some(serde_json::json!({ "permission_tier": "own" }));
        key
    };

    // 1. Disallowed model MUST be rejected by scheduler scope with 0 upstream hits.
    let mut ctx_bad_model = sample_unified_stream_ctx("req-scope-model", "claude-opus-4-6");
    ctx_bad_model.api_key = make_scoped_key();
    let bad_model_res = runner.execute_unified(ctx_bad_model).await;
    match bad_model_res {
        Ok(UnifiedExecutionOutcome::Immediate(resp)) => {
            assert!(
                matches!(resp.status.as_u16(), 403 | 503),
                "expected 403/503 model rejection, got {}",
                resp.status
            );
        }
        Err(GatewayError::Schedule(_)) => {}
        other => panic!("expected model-scope rejection, got {other:?}"),
    }
    assert_eq!(h_other.load(Ordering::SeqCst), 0);
    assert_eq!(h_own.load(Ordering::SeqCst), 0);

    // 2. Forged `x-vm2api-pool` outside `allowed_pool_ids` MUST NOT escape key-bound default pool.
    let scoped_key = make_scoped_key();
    let (bind_mode, default_pool, allowed_pools) =
        scoped_key.resolve_scheduler_pool_scope(&CompactString::const_new("pool-forged-by-header"));
    assert_eq!(bind_mode, scheduler_proto::PoolBindingMode::StrictPool);
    assert_eq!(default_pool.as_deref(), Some("__virtual_claude__"));
    assert_eq!(
        allowed_pools,
        vec![CompactString::const_new("__virtual_claude__")]
    );
    let mut ctx_forged = sample_unified_stream_ctx("req-scope-forged", "claude-sonnet-4-6");
    ctx_forged.api_key = scoped_key;
    ctx_forged.headers.insert(
        "x-vm2api-pool",
        HeaderValue::from_static("pool-forged-by-header"),
    );
    match runner.execute_unified(ctx_forged).await {
        Ok(UnifiedExecutionOutcome::Stream(resp_forged)) => {
            // `execute_unified` clamps forged `x-vm2api-pool` back to key-bound `__virtual_claude__`
            // and strict tenant owner `tenant-42`, never touching `ep-other` (`tenant-99`).
            assert_eq!(
                resp_forged.selected_node.as_deref(),
                Some("api_endpoint:ep-own")
            );
            let _ = collect_rx_bytes(resp_forged.body_rx).await;
            wait_until_zero_leases(&engine, 1000).await;
        }
        Ok(UnifiedExecutionOutcome::Immediate(resp)) => {
            assert!(matches!(resp.status.as_u16(), 403 | 503));
        }
        Err(GatewayError::Schedule(_)) => {}
        other => panic!("unexpected forged pool outcome: {other:?}"),
    }
    assert_eq!(h_other.load(Ordering::SeqCst), 0);

    // 3. Valid request uses key-bound default_pool_id + strict owner_id="tenant-42":
    //    MUST skip higher-tier `ep-other` (tenant-99) and route to `ep-own` (tenant-42)!
    let hits_own_before = h_own.load(Ordering::SeqCst);
    let mut ctx_ok = sample_unified_stream_ctx("req-scope-ok", "claude-sonnet-4-6");
    ctx_ok.api_key = make_scoped_key();
    let out_ok = runner
        .execute_unified(ctx_ok)
        .await
        .expect("scoped request should route to tenant-42 node");
    let UnifiedExecutionOutcome::Stream(resp_ok) = out_ok else {
        panic!("expected Stream outcome, got {out_ok:?}");
    };
    assert_eq!(
        resp_ok.selected_node.as_deref(),
        Some("api_endpoint:ep-own")
    );
    let _ = collect_rx_bytes(resp_ok.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(h_other.load(Ordering::SeqCst), 0);
    assert_eq!(h_own.load(Ordering::SeqCst), hits_own_before + 1);
    assert_eq!(engine.health().active_leases, 0);

    t_other.abort();
    t_own.abort();
}

pub(super) async fn solution_a_headless_two_projects_run_concurrently_without_session_gate_collision_and_keep_sticky()
 {
    let release_a1 = Arc::new(tokio::sync::Notify::new());
    let a1_entered = Arc::new(tokio::sync::Notify::new());
    let a1_held_once = Arc::new(AtomicUsize::new(0));

    let spawn_project_server = |release: Arc<tokio::sync::Notify>,
                                entered: Arc<tokio::sync::Notify>,
                                held_flag: Arc<AtomicUsize>| async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let release = Arc::clone(&release);
                let entered = Arc::clone(&entered);
                let held_flag = Arc::clone(&held_flag);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let release = Arc::clone(&release);
                        let entered = Arc::clone(&entered);
                        let held_flag = Arc::clone(&held_flag);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body_str = String::from_utf8_lossy(&bytes).into_owned();
                            let should_hold = body_str.contains("Project Alpha")
                                && !body_str.contains("Next step?")
                                && held_flag.fetch_add(1, Ordering::SeqCst) == 0;
                            let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(8);
                            tokio::spawn(async move {
                                let _ = tx
                                    .send(Ok(Frame::data(Bytes::from_static(
                                        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sol_a\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                                    ))))
                                    .await;
                                if should_hold {
                                    entered.notify_one();
                                    release.notified().await;
                                }
                                let _ = tx
                                    .send(Ok(Frame::data(Bytes::from_static(
                                        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                    ))))
                                    .await;
                            });
                            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|item| (item, rx))
                            });
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(stream))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    };

    let (url1, t1) = spawn_project_server(
        Arc::clone(&release_a1),
        Arc::clone(&a1_entered),
        Arc::clone(&a1_held_once),
    )
    .await;
    let (url2, t2) = spawn_project_server(
        Arc::clone(&release_a1),
        Arc::clone(&a1_entered),
        Arc::clone(&a1_held_once),
    )
    .await;

    let engine = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet = MockFleetStore::default();
    for (id, url) in [("ep1", url1), ("ep2", url2)] {
        fleet.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    ));

    let proj_a_t1 = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Alpha\nToday's date is 2026-12-06\n<system-reminder>t1</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"}]}"#,
    );
    let proj_b_t1 = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Beta (different workspace length & rules)\nToday's date is 2026-12-06\n<system-reminder>t1</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"}]}"#,
    );
    let proj_a_t2 = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","stream":true,"system":[{"type":"text","text":"AlterDo AGENTS.md Project Alpha\nToday's date is 2026-12-07\n<system-reminder>t2 changed</system-reminder>"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"What did we do so far?"},{"role":"assistant","content":"Done."},{"role":"user","content":"Next step?"}]}"#,
    );

    // 1. Start Project A Turn 1 and hold it in flight so its SessionGate is active.
    let out_a1 = runner
        .execute_unified(sample_unified_ctx("req-a1", proj_a_t1, HeaderMap::new()))
        .await
        .expect("project A turn 1 should start");
    let UnifiedExecutionOutcome::Stream(mut resp_a1) = out_a1 else {
        panic!("expected Stream for project A turn 1");
    };
    let pinned_a = resp_a1.selected_node.clone().expect("project A node");
    let _ = resp_a1.body_rx.recv().await.expect("first chunk for A1");
    assert_eq!(engine.health().active_leases, 1);

    // 2. While Project A Turn 1 is still active, Project B Turn 1 MUST NOT block on Project A's SessionGate!
    let out_b1 = tokio::time::timeout(
        Duration::from_millis(1000),
        runner.execute_unified(sample_unified_ctx("req-b1", proj_b_t1, HeaderMap::new())),
    )
    .await
    .expect("project B must complete without waiting on project A SessionGate")
    .expect("project B turn 1 should succeed");
    let UnifiedExecutionOutcome::Stream(resp_b1) = out_b1 else {
        panic!("expected Stream for project B turn 1");
    };
    let _ = collect_rx_bytes(resp_b1.body_rx).await;

    // 3. Release Project A Turn 1 and wait for leases to drain to 0.
    release_a1.notify_one();
    let _ = collect_rx_bytes(resp_a1.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);

    // 4. Project A Turn 2 MUST stick to the exact same L1 sticky node!
    let out_a2 = runner
        .execute_unified(sample_unified_ctx("req-a2", proj_a_t2, HeaderMap::new()))
        .await
        .expect("project A turn 2 should succeed");
    let UnifiedExecutionOutcome::Stream(resp_a2) = out_a2 else {
        panic!("expected Stream for project A turn 2");
    };
    assert_eq!(
        resp_a2.selected_node,
        Some(pinned_a),
        "Project A turn 2 must stick to the same L1 sticky node"
    );
    let _ = collect_rx_bytes(resp_a2.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(engine.health().active_leases, 0);

    t1.abort();
    t2.abort();
}

pub(super) async fn c4_remote_image_materialization_validates_png_dimensions_and_rewrites_to_base64()
 {
    use gateway_ir::{
        FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind, MediaSource, NormalizedFlatRequest,
        RoutingFacts, WireProtocol,
    };

    // Construct a minimal valid 2x3 PNG header (8-byte sig + IHDR chunk)
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.extend_from_slice(&13u32.to_be_bytes());
    png_bytes.extend_from_slice(b"IHDR");
    png_bytes.extend_from_slice(&2u32.to_be_bytes()); // width = 2
    png_bytes.extend_from_slice(&3u32.to_be_bytes()); // height = 3
    png_bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);

    let meta = validate_image_dimensions(&png_bytes, 8000).unwrap();
    assert_eq!(meta.media_type, "image/png");
    assert_eq!((meta.width, meta.height), (2, 3));
    assert!(validate_image_dimensions(&png_bytes, 2).is_err());

    // Serve PNG over local HTTP and materialize a remote `MediaSource::Url`
    let served = png_bytes.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let body = served.clone();
            let _ = hyper_http1::Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |_req: Request<Incoming>| {
                        let b = Bytes::from(body.clone());
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "image/png")
                                    .body(StreamBody::new(futures_util::stream::once(async move {
                                        Ok::<_, Infallible>(Frame::data(b))
                                    })))
                                    .unwrap(),
                            )
                        }
                    }),
                )
                .await;
        }
    });

    let mut facts = RoutingFacts::new(WireProtocol::OpenAiChat, "gpt-5.4", false);
    facts.has_remote_images = true;
    let mut req = NormalizedFlatRequest::new(facts);
    req.items.push(FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::Media(FlatMedia {
            kind: MediaKind::Image,
            media_type: CompactString::const_new("application/octet-stream"),
            source: MediaSource::Url {
                url: format!("http://{addr}/test.png"),
            },
            detail: None,
            filename: None,
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
            media_options: None,
        }),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: false,
        readonly_protected: true,
    });

    let client = reqwest::Client::new();
    // Default `RemoteImageMaterializeOptions` (`block_private_ips: true`) MUST reject loopback/private SSRF!
    let ssrf_err = materialize_remote_image_sources(
        &mut req,
        &client,
        &RemoteImageMaterializeOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        ssrf_err.to_string().contains("SSRF guard blocked"),
        "expected SSRF guard rejection on 127.0.0.1, got: {ssrf_err}"
    );
    assert!(is_disallowed_remote_ip("169.254.169.254".parse().unwrap()));
    assert!(is_disallowed_remote_ip("10.0.0.1".parse().unwrap()));
    assert!(is_disallowed_remote_ip("fd00::1".parse().unwrap()));
    assert!(!is_disallowed_remote_ip("8.8.8.8".parse().unwrap()));

    let local_opts = RemoteImageMaterializeOptions {
        block_private_ips: false,
        ..RemoteImageMaterializeOptions::default()
    };
    let count = materialize_remote_image_sources(&mut req, &client, &local_opts)
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert!(!req.facts.has_remote_images);
    match &req.items[0].block {
        FlatBlock::Media(m) => {
            assert_eq!(m.media_type.as_str(), "image/png");
            assert!(matches!(m.source, MediaSource::Base64 { ref data } if !data.is_empty()));
        }
        other => panic!("expected Media block, got {other:?}"),
    }

    srv.abort();

    // Verify `build_gemini_waf_config_from_routing` reads production `routing.json` Gemini WAF knobs!
    let routing_json = serde_json::json!({
        "compatibility": {
            "craggemini_persona_preset": "zero",
            "craggemini_inbound_system_mode": "keyword_replace",
            "craggemini_system_prompt": "Always follow safety rules.",
            "craggemini_system_prompt_rules": [
                { "id": "r1", "action": "replace", "pattern": "FOO", "replacement": "BAR" }
            ]
        },
        "gemini": {
            "waf_sanitizer": {
                "enabled": false
            }
        }
    });
    let waf_cfg = build_gemini_waf_config_from_routing(&routing_json);
    assert_eq!(waf_cfg.persona_preset.as_deref(), Some("zero"));
    assert_eq!(
        waf_cfg.inbound_system_mode,
        gateway_sanitize::gemini_waf::InboundSystemMode::KeywordReplace
    );
    assert_eq!(
        waf_cfg.global_prompt.as_deref(),
        Some("Always follow safety rules.")
    );
    assert!(!waf_cfg.waf_enabled);
    assert_eq!(waf_cfg.system_prompt_rules.len(), 1);
}

pub(super) fn wave3_gemini_cross_pool_routing_and_nano_banana_2() {
    let gem_claude_ep = InboundEndpointKind::Gemini {
        path_and_query: "/v1beta/models/claude-sonnet-4-6:generateContent".to_owned(),
    };
    let generic_key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_generic"),
        tier_policy: Some(serde_json::json!({ "group_type": "all" })),
        ..ApiKeyAuthRecord::default()
    };
    let gemini_scoped_key = ApiKeyAuthRecord {
        id: CompactString::const_new("k_gemini"),
        tier_policy: Some(serde_json::json!({ "group_type": "gemini" })),
        ..ApiKeyAuthRecord::default()
    };
    let empty_routing = serde_json::json!({});

    // #70 B2 fix: Gemini wire endpoint calling `claude-sonnet-4-6` with a generic key MUST
    // classify as `ModelFamily::Claude` (`__virtual_claude__`), NEVER leaking into `GeminiEnv`!
    assert_eq!(
        classify_model_family_for_request(
            &gem_claude_ep,
            "claude-sonnet-4-6",
            &generic_key,
            None,
            &empty_routing,
        ),
        Some((ModelFamily::Claude, "__virtual_claude__"))
    );
    // Even on a `group_type == "gemini"` key, bare `claude-*` and `gpt-*`/`codex*`/`o1..o4`
    // MUST stay on their true family (NEVER silently redirected into `__virtual_gemini__`)!
    assert_eq!(
        classify_model_family_for_request(
            &InboundEndpointKind::AnthropicMessages,
            "claude-sonnet-4-6",
            &gemini_scoped_key,
            None,
            &empty_routing,
        ),
        Some((ModelFamily::Claude, "__virtual_claude__"))
    );
    for openai_model in [
        "gpt-6.3-astra",
        "gpt-6.1-sol",
        "gpt-6-luna",
        "gpt-5.4",
        "gpt-4o",
        "codex-mini",
        "o3",
    ] {
        assert_eq!(
            classify_model_family_for_request(
                &InboundEndpointKind::OpenAiResponsesHttp,
                openai_model,
                &gemini_scoped_key,
                None,
                &empty_routing,
            ),
            Some((ModelFamily::Openai, "__virtual_codex__")),
            "expected {openai_model} on group_type=gemini to stay on ModelFamily::Openai"
        );
    }
    // Legacy `ag-claude-*` must be strictly rejected (`None`).
    assert_eq!(
        classify_model_family_for_request(
            &InboundEndpointKind::AnthropicMessages,
            "ag-claude-sonnet-4-6",
            &gemini_scoped_key,
            None,
            &empty_routing,
        ),
        None
    );
    // Explicit `anti-claude-*`, `ag-gpt-*`, `nano-banana-2`, and `gemini-*` route into `GeminiEnv`.
    for model in [
        "anti-claude-sonnet-4-6",
        "ag-gpt-oss-120b-medium",
        "nano-banana-2",
        "gemini-2.5-pro",
    ] {
        assert_eq!(
            classify_model_family_for_request(
                &InboundEndpointKind::OpenAiChatCompletions,
                model,
                &generic_key,
                None,
                &empty_routing,
            ),
            Some((ModelFamily::Gemini, "__virtual_gemini__")),
            "expected {model} to route to ModelFamily::Gemini"
        );
    }
}

pub(super) async fn unified_enforces_pool_header_acl_group_type_resource_pins_and_api_category_isolation()
 {
    use http::{HeaderMap, HeaderValue, StatusCode};
    use serde_json::{Value, json};

    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let spawn_mock_anthropic = |tag: &'static str, hits: Arc<Mutex<Vec<String>>>| async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let hits = Arc::clone(&hits);
                                async move {
                                    let _ = req.into_body().collect().await;
                                    hits.lock().unwrap().push(tag.to_owned());
                                    let body = Bytes::from(
                                        serde_json::to_vec(&json!({
                                            "id": format!("msg_{tag}"),
                                            "type": "message",
                                            "role": "assistant",
                                            "model": "claude-sonnet-4-6",
                                            "content": [{ "type": "text", "text": tag }],
                                            "stop_reason": "end_turn",
                                            "usage": { "input_tokens": 10, "output_tokens": 5 }
                                        }))
                                        .unwrap(),
                                    );
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/json")
                                            .body(StreamBody::new(futures_util::stream::once(
                                                async move {
                                                    Ok::<_, Infallible>(Frame::data(body))
                                                },
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        (addr, srv)
    };

    let (ep1_addr, ep1_srv) = spawn_mock_anthropic("ep_api_1", Arc::clone(&hits)).await;
    let (vip_addr, vip_srv) = spawn_mock_anthropic("ep_vip", Arc::clone(&hits)).await;

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mk_node = |key: &str, nt: NodeType, id: &str, prov: Provider| BackendNodeConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        provider: prov,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: Some(CompactString::const_new("__platform__")),
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 9,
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
    let mk_member = |key: &str, nt: NodeType, id: &str| PoolMemberConfig {
        node_key: CompactString::from(key),
        node_type: nt,
        node_id: CompactString::from(id),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: 1,
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-acl"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                mk_node(
                    "claude_vm:vm1",
                    NodeType::ClaudeVm,
                    "vm1",
                    Provider::Anthropic,
                ),
                mk_node(
                    "api_endpoint:ep_api",
                    NodeType::ApiEndpoint,
                    "ep_api",
                    Provider::Anthropic,
                ),
                mk_node(
                    "api_endpoint:ep_vip",
                    NodeType::ApiEndpoint,
                    "ep_vip",
                    Provider::Anthropic,
                ),
                mk_node(
                    "gemini_env:gem1",
                    NodeType::GeminiEnv,
                    "gem1",
                    Provider::Google,
                ),
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![mk_member("claude_vm:vm1", NodeType::ClaudeVm, "vm1")],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_api__"),
                    members: vec![mk_member(
                        "api_endpoint:ep_api",
                        NodeType::ApiEndpoint,
                        "ep_api",
                    )],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![mk_member("gemini_env:gem1", NodeType::GeminiEnv, "gem1")],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_vip"),
                    members: vec![mk_member(
                        "api_endpoint:ep_vip",
                        NodeType::ApiEndpoint,
                        "ep_vip",
                    )],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep_api".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep_api"),
            node_key: CompactString::const_new("api_endpoint:ep_api"),
            base_url: format!("http://{ep1_addr}"),
            api_key: "sk-api".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    fleet.endpoints.insert(
        "ep_vip".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep_vip"),
            node_key: CompactString::const_new("api_endpoint:ep_vip"),
            base_url: format!("http://{vip_addr}"),
            api_key: "sk-vip".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/nonexistent-crag-uds"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let msg_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 32,
            "stream": false,
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .unwrap(),
    );

    // 1) `category = "api"` key routes directly to `__virtual_api__` (`ep_api_1`), AND
    //    ignores a spoofed `x-vm2api-pool: pool_vip` header!
    let mut spoof_headers = HeaderMap::new();
    spoof_headers.insert("x-vm2api-pool", HeaderValue::from_static("pool_vip"));
    let api_only_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_api_only"),
        role: CompactString::const_new("admin"),
        tier_policy: Some(json!({
            "category": "api",
            "group_type": "all",
            "permission_tier": "platform",
            "pool_binding_mode": "legacy_scope",
        })),
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let out_api = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_api_1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: spoof_headers.clone(),
            raw_body: msg_body.clone(),
            api_key: api_only_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_api) = out_api else {
        panic!("expected Immediate 200 from __virtual_api__");
    };
    assert_eq!(resp_api.status, StatusCode::OK);
    assert_eq!(hits.lock().unwrap().as_slice(), &["ep_api_1"]);

    // 2) Master session CAN select `x-vm2api-pool: pool_vip`
    let master_key = ApiKeyAuthRecord {
        id: CompactString::const_new("__master__"),
        role: CompactString::const_new("master"),
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let out_master = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_master_vip"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: spoof_headers,
            raw_body: msg_body.clone(),
            api_key: master_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_master) = out_master else {
        panic!("expected Immediate 200 from pool_vip");
    };
    assert_eq!(resp_master.status, StatusCode::OK);
    assert_eq!(hits.lock().unwrap().as_slice(), &["ep_api_1", "ep_vip"]);

    // 3) `group_type = "openai"` rejects Claude (`key_group_mismatch`) & native Gemini (`gemini_key_required`)
    let openai_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_oai_only"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "openai",
            "permission_tier": "platform",
        })),
        ..Default::default()
    };
    let out_mismatch = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_grp_1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: msg_body.clone(),
            api_key: openai_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_mm) = out_mismatch else {
        panic!("expected 403 key_group_mismatch");
    };
    assert_eq!(resp_mm.status, StatusCode::FORBIDDEN);
    let mm_json: Value = serde_json::from_slice(&resp_mm.body).unwrap();
    assert_eq!(mm_json["error"]["code"], "key_group_mismatch");

    let gem_body = Bytes::from(
        serde_json::to_vec(&json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
        }))
        .unwrap(),
    );
    let out_gem_req = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_grp_gem"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: gem_body.clone(),
            api_key: openai_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_gem_req) = out_gem_req else {
        panic!("expected 403 PERMISSION_DENIED on Gemini wire protocol");
    };
    assert_eq!(resp_gem_req.status, StatusCode::FORBIDDEN);
    let gem_req_json: Value = serde_json::from_slice(&resp_gem_req.body).unwrap();
    assert_eq!(gem_req_json["error"]["code"], 403);
    assert_eq!(gem_req_json["error"]["status"], "PERMISSION_DENIED");
    assert_eq!(
        gem_req_json["error"]["message"],
        "This endpoint requires a Gemini or all-access API key."
    );

    let compact_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "gemini-2.5-pro",
            "input": "hello"
        }))
        .unwrap(),
    );
    let out_compact_req = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_grp_compact"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesCompact,
            method: "POST".to_owned(),
            path: "/v1/responses/compact".to_owned(),
            headers: HeaderMap::new(),
            raw_body: compact_body,
            api_key: openai_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_compact_req) = out_compact_req else {
        panic!("expected 403 gemini_key_required on /v1/responses/compact");
    };
    assert_eq!(resp_compact_req.status, StatusCode::FORBIDDEN);
    let compact_req_json: Value = serde_json::from_slice(&resp_compact_req.body).unwrap();
    assert_eq!(compact_req_json["error"]["code"], "gemini_key_required");

    // 4) `permission_tier = "resource"` pinned ONLY to `vm1` (`allowed_gemini_envs = []`, `group_type = "all"`)
    //    MUST NOT escalate onto platform `gemini_env:gem1` (`allowed_node_keys = ["__no_eligible_node__"]` -> 503)!
    let vm_only_resource = ApiKeyAuthRecord {
        id: CompactString::const_new("key_res_vm_only"),
        role: CompactString::const_new("user"),
        allowed_vms: vec![CompactString::const_new("vm1")],
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "all",
            "permission_tier": "resource",
            "allowed_gemini_envs": [],
        })),
        ..Default::default()
    };
    let out_res_gem = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req_acl_res_gem"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            headers: HeaderMap::new(),
            raw_body: gem_body,
            api_key: vm_only_resource,
            client_ip: None,
            device_id: None,
        })
        .await;
    let Err(GatewayError::Schedule(scheduler_proto::ScheduleError::PoolExhausted {
        explain, ..
    })) = out_res_gem
    else {
        panic!(
            "expected ScheduleError::PoolExhausted on unpinned Gemini resource tier, got: {out_res_gem:?}"
        );
    };
    assert_eq!(explain.origin_pool_id.as_str(), "__virtual_gemini__");
    assert!(
        explain
            .excluded
            .iter()
            .any(|e| e.node.as_str() == "gemini_env:gem1"),
        "gemini_env:gem1 must be excluded by api_key_scope, got: {:?}",
        explain.excluded
    );
    assert_eq!(
        engine.health().active_leases,
        0,
        "must never acquire a lease on gemini_env:gem1"
    );

    let mut scoped = ApiKeyAuthRecord {
        id: "key_scope".into(),
        role: "admin".into(),
        rate_multiplier: 1.0,
        tier_policy: Some(json!({"access_mode":"scoped", "platforms":["anthropic","google"]})),
        ..Default::default()
    };
    let mut config = engine.config_snapshot().raw.clone();
    let route_ids = |key: &ApiKeyAuthRecord, snap: &ConfigSnapshot| {
        key.resource_routes(snap, None, None, false)
            .into_iter()
            .flat_map(|route| route.node_keys)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        route_ids(&scoped, &config),
        ["claude_vm:vm1", "gemini_env:gem1"]
    );
    config.nodes.push(mk_node(
        "claude_vm:new",
        NodeType::ClaudeVm,
        "new",
        Provider::Anthropic,
    ));
    config
        .pools
        .iter_mut()
        .find(|p| p.id == "__virtual_claude__")
        .unwrap()
        .members
        .push(mk_member("claude_vm:new", NodeType::ClaudeVm, "new"));
    assert!(
        route_ids(&scoped, &config)
            .iter()
            .any(|id| id == "claude_vm:new")
    );
    config.nodes.last_mut().unwrap().owner_id = Some("foreign".into());
    assert_eq!(route_ids(&scoped, &config).len(), 2);
    scoped.allowed_pool_ids = vec!["pool_vip".into()];
    assert_eq!(
        route_ids(&scoped, &config),
        ["claude_vm:vm1", "gemini_env:gem1", "api_endpoint:ep_vip"]
    );
    let routes = scoped.resource_routes(&config, None, Some(ModelFamily::Claude), false);
    let (origin_pool_id, api_key_scope) =
        scoped.resource_scheduler_scope(routes, Default::default());
    let mut explain = scheduler_proto::AcquireRequest {
        origin_pool_id,
        api_key_scope,
        model_family: ModelFamily::Claude,
        model: "claude-sonnet-4-6".into(),
        protocol: "anthropic".into(),
        no_queue: true,
        ..Default::default()
    };
    assert_eq!(
        engine
            .explain(explain.clone())
            .await
            .unwrap()
            .selected_node
            .unwrap()
            .node_key,
        "claude_vm:vm1"
    );
    explain.exclude_nodes.push("claude_vm:vm1".into());
    assert_eq!(
        engine
            .explain(explain)
            .await
            .unwrap()
            .selected_node
            .unwrap()
            .node_key,
        "api_endpoint:ep_vip"
    );
    let request = |key: ApiKeyAuthRecord, id: &str, headers| UnifiedRequestContext {
        request_id: id.into(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        method: "POST".into(),
        path: "/v1/messages".into(),
        headers,
        raw_body: msg_body.clone(),
        api_key: key,
        client_ip: None,
        device_id: None,
    };
    scoped.tier_policy.as_mut().unwrap()["default_pool_id"] = json!("pool_vip");
    let result = runner
        .execute_unified(request(scoped.clone(), "scope_priority", HeaderMap::new()))
        .await
        .unwrap();
    assert!(matches!(result, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));
    assert_eq!(hits.lock().unwrap().last().unwrap(), "ep_vip");
    scoped.allowed_pool_ids.clear();
    let mut forged = HeaderMap::new();
    forged.insert("x-vm2api-pool", HeaderValue::from_static("pool_vip"));
    let denied = runner
        .execute_unified(request(scoped.clone(), "scope_denied", forged))
        .await
        .unwrap();
    assert!(
        matches!(denied,UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::FORBIDDEN)
    );
    scoped.tier_policy.as_mut().unwrap()["platforms"] = json!([]);
    assert!(route_ids(&scoped, &config).is_empty());
    let denied = runner
        .execute_unified(request(scoped, "scope_empty", HeaderMap::new()))
        .await
        .unwrap();
    assert!(
        matches!(denied,UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::FORBIDDEN)
    );

    ep1_srv.abort();
    vip_srv.abort();
}

pub(super) async fn execute_unified_wires_exit_id_to_suppress_shared_proxy_poison_abort() {
    use scheduler_proto::{ApiKeyScope, ReleaseOutcome, ReleaseRequest};
    use serde_json::json;

    // 1. Unit assertions for `parse_vm_runtime_record` + credential-free `exit_id()`.
    let parsed = gateway_store::parse_vm_runtime_record(
        Path::new("/tmp/vm2api-exit-id-test"),
        &json!({
            "id": "vm-parsed",
            "status": "running",
            "proxy": {
                "id": "px-managed",
                "url": "socks5://alice:s3cr3t@10.1.2.3:1080/x?y=1"
            }
        }),
        &json!({}),
    )
    .expect("vm record parses");
    assert_eq!(parsed.proxy_id.as_deref(), Some("px-managed"));
    assert_eq!(parsed.exit_id().as_deref(), Some("px-managed"));

    let url_only = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-url"),
        node_key: CompactString::const_new("claude_vm:vm-url"),
        dataplane: CompactString::const_new("crag"),
        proxy_url: Some("HTTP://bob:p@ss@10.9.8.7:8080/sub?tok=1".to_owned()),
        ..VmRuntimeRecord::default()
    };
    assert_eq!(url_only.exit_id().as_deref(), Some("http://10.9.8.7:8080"));
    assert!(
        !url_only.exit_id().unwrap().contains("p@ss"),
        "exit_id must never leak proxy credentials"
    );

    let ep = ApiEndpointRecord {
        id: CompactString::const_new("ep-proxy"),
        node_key: CompactString::const_new("api_endpoint:ep-proxy"),
        proxy_url: Some("socks5://u:pw@[2001:DB8::1]:1080".to_owned()),
        ..ApiEndpointRecord::default()
    };
    assert_eq!(ep.exit_id().as_deref(), Some("socks5://[2001:db8::1]:1080"));

    // 2. End-to-end 3-node failover through real `FailoverRunner::execute_unified` + `SchedulerEngine`.
    for (case_name, proxy_ids, expect_third_hit) in [
        ("shared_exit", ["px-shared", "px-shared", "px-other"], true),
        ("distinct_exit", ["px-a", "px-b", "px-c"], false),
    ] {
        let h_a = Arc::new(AtomicUsize::new(0));
        let h_b = Arc::new(AtomicUsize::new(0));
        let h_c = Arc::new(AtomicUsize::new(0));
        let (url_a, ta) = spawn_mock_http_endpoint(
            StatusCode::INTERNAL_SERVER_ERROR,
            vec![("content-type", "application/json")],
            vec![br#"{"error":{"code":500,"message":"edge backend error","status":"INTERNAL"}}"#],
            Arc::clone(&h_a),
        )
        .await;
        let (url_b, tb) = spawn_mock_http_endpoint(
            StatusCode::INTERNAL_SERVER_ERROR,
            vec![("content-type", "application/json")],
            vec![br#"{"error":{"code":500,"message":"edge backend error","status":"INTERNAL"}}"#],
            Arc::clone(&h_b),
        )
        .await;
        let (url_c, tc) = spawn_mock_http_endpoint(
            StatusCode::OK,
            vec![("content-type", "application/json")],
            vec![br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}"#],
            Arc::clone(&h_c),
        )
        .await;

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mk_node = |id: &'static str, weight: u16| BackendNodeConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new(id),
            provider: Provider::Google,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: weight,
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
        let mk_member = |id: &'static str, weight: u16, order: i32| PoolMemberConfig {
            node_key: CompactString::from(format!("gemini_env:{id}")),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new(id),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: Some(weight),
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        let snap = ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                mk_node("genv-a", 10),
                mk_node("genv-b", 8),
                mk_node("genv-c", 5),
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![
                    mk_member("genv-a", 10, 1),
                    mk_member("genv-b", 8, 2),
                    mk_member("genv-c", 5, 3),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-exit"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            daily_session_creations: vec![],
            ..Default::default()
        });

        // Warm up Provider::Google so `poison_tracker` treats the provider as healthy.
        let warm = engine
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req_warm"),
                attempt_no: 1,
                controller_epoch: CompactString::const_new("ep-exit"),
                min_config_version: 1,
                origin_pool_id: CompactString::const_new("__virtual_gemini__"),
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("key_warm"),
                    allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
                    ..ApiKeyScope::default()
                },
                model: CompactString::const_new("gemini-2.5-pro"),
                model_family: ModelFamily::Gemini,
                protocol: CompactString::const_new("google.gemini"),
                machine_id: None,
                session_id: CompactString::const_new("sess_warm"),
                raw_session_id: None,
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: false,
                no_queue: true,
                is_admin_diagnostic: true,
                pin_node_key: Some(CompactString::const_new("gemini_env:genv-c")),
                exclude_nodes: vec![],
                keep_pin_on_model_gate: false,
                model_gated_node_keys: vec![],
                skip_session_gate: true,
                session_affinity_first: false,
                continuing_node_keys: vec![],
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            })
            .await
            .unwrap();
        engine.release(ReleaseRequest {
            lease_id: warm.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: Some(200),
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: Some(10),
            tokens_used: Some(2),
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });

        let mut fleet = MockFleetStore {
            routing_raw: json!({
                "failover": {
                    "max_accounts_per_request": 3,
                    "max_account_switches": 3,
                    "max_total_attempts": 4,
                    "max_same_account_retries": 0
                },
                "gemini": {
                    "failover": { "max_account_switches": 3 }
                }
            }),
            ..Default::default()
        };
        for ((id, url), px) in [("genv-a", url_a), ("genv-b", url_b), ("genv-c", url_c)]
            .into_iter()
            .zip(proxy_ids)
        {
            fleet.vms.insert(
                id.to_owned(),
                Arc::new(VmRuntimeRecord {
                    vm_id: CompactString::from(id),
                    node_key: CompactString::from(format!("gemini_env:{id}")),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(CompactString::from(id)),
                    proxy_id: Some(CompactString::from(px)),
                    proxy_url: Some(url),
                    schedulable: true,
                    ..VmRuntimeRecord::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                max_accounts_per_request: 3,
                max_account_switches: 3,
                max_total_attempts: 4,
                max_same_account_retries: 0,
                ..Default::default()
            },
        );

        let path = "/v1beta/models/gemini-2.5-pro:generateContent";
        let _ = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req_exit_{case_name}")),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: path.to_owned(),
                },
                method: "POST".to_owned(),
                path: path.to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                ),
                api_key: ApiKeyAuthRecord {
                    id: CompactString::const_new("key_exit"),
                    rate_multiplier: 1.0,
                    ..ApiKeyAuthRecord::default()
                },
                client_ip: Some(CompactString::const_new("127.0.0.1")),
                device_id: None,
            })
            .await;

        assert_eq!(h_a.load(Ordering::SeqCst), 1, "{case_name}: genv-a hit");
        assert_eq!(h_b.load(Ordering::SeqCst), 1, "{case_name}: genv-b hit");
        if expect_third_hit {
            assert_eq!(
                h_c.load(Ordering::SeqCst),
                1,
                "{case_name}: shared proxy_id must NOT trigger false PoisonAbort and must reach genv-c"
            );
        } else {
            assert_eq!(
                h_c.load(Ordering::SeqCst),
                0,
                "{case_name}: distinct proxy_ids must trigger real PoisonAbort before genv-c"
            );
        }

        ta.abort();
        tb.abort();
        tc.abort();
    }
}

pub(super) async fn failover_runner_wires_model_gated_and_continuing_node_keys() {
    // 1. Static `model_denied_until` + `continuing_node_keys` on `claude_vm:vm1` -> skips vm1
    //    for denied model `claude-sonnet-4-6` and lands on healthy `claude_vm:vm2`.
    let sock1 = unique_uds_path("mg-vm1");
    let sock2 = unique_uds_path("mg-vm2");
    let l1 = UnixListener::bind(&sock1.0).expect("bind vm1 uds");
    let l2 = UnixListener::bind(&sock2.0).expect("bind vm2 uds");
    let h_vm1 = Arc::new(AtomicUsize::new(0));
    let h_vm2 = Arc::new(AtomicUsize::new(0));

    let spawn_uds_ok = |listener: UnixListener, hits: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let _ = req.into_body().collect().await;
                            let chunks = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_mg\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                            )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(futures_util::stream::iter(chunks)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        })
    };
    let t_vm1 = spawn_uds_ok(l1, Arc::clone(&h_vm1));
    let t_vm2 = spawn_uds_ok(l2, Arc::clone(&h_vm2));

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::ApiEndpoint]);
    let make_vm_cfg = |id: &str, tier: u16| BackendNodeConfig {
        node_key: CompactString::from(format!("claude_vm:{id}")),
        node_type: NodeType::ClaudeVm,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: None,
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: tier,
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
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-mg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![make_vm_cfg("vm1", 10), make_vm_cfg("vm2", 5)],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm1"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(10),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                    PoolMemberConfig {
                        node_key: CompactString::const_new("claude_vm:vm2"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm2"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: Some(5),
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 2,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let now = engine.now_ms();
    engine.hydrate_daily_session_creations(
        &[scheduler_proto::DailySessionCreationDto {
            platform: CompactString::const_new("anthropic"),
            account_key: CompactString::const_new("vm1"),
            day_key: CompactString::const_new("2026-02-07"),
            session_id: CompactString::const_new("sess-continuing-1"),
            vm_id: CompactString::const_new("vm1"),
            created_at_ms: now.saturating_sub(1_000),
        }],
        now,
    );
    assert!(
        engine
            .continuing_node_keys_for_session("sess-continuing-1", Some("anthropic"))
            .contains(&NodeKey::from("claude_vm:vm1"))
    );

    let mut denied = BTreeMap::new();
    denied.insert("claude-sonnet-4-6".to_owned(), u64::MAX / 2);
    let tok1 = PathBuf::from("/virtual/vm1/internal.token");
    let tok2 = PathBuf::from("/virtual/vm2/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(tok1.clone(), Arc::from("tok-vm1"));
    fleet.tokens.insert(tok2.clone(), Arc::from("tok-vm2"));
    fleet.vms.insert(
        "vm1".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("vm1")),
            model_denied_until: denied,
            kernel_socket: Some(sock1.0.clone()),
            worker_token_file: Some(tok1),
            ..Default::default()
        }),
    );
    fleet.vms.insert(
        "vm2".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm2"),
            node_key: CompactString::const_new("claude_vm:vm2"),
            account_id: Some(CompactString::const_new("vm2")),
            kernel_socket: Some(sock2.0.clone()),
            worker_token_file: Some(tok2),
            ..Default::default()
        }),
    );
    fleet.routing_raw = serde_json::json!({
        "pool": { "keep_pin_on_model_gate": true }
    });
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig::default(),
    );

    let mut ctx = sample_unified_stream_ctx("req-p1-wiring", "claude-sonnet-4-6");
    ctx.headers.insert(
        "x-session-id",
        HeaderValue::from_static("sess-continuing-1"),
    );
    let out = runner
        .execute_unified(ctx)
        .await
        .expect("model-gated vm1 must be skipped in favor of vm2");
    let UnifiedExecutionOutcome::Stream(resp) = out else {
        panic!("expected Stream outcome on vm2, got {out:?}");
    };
    assert_eq!(resp.selected_node.as_deref(), Some("claude_vm:vm2"));
    let _ = collect_rx_bytes(resp.body_rx).await;
    wait_until_zero_leases(&engine, 1000).await;
    assert_eq!(h_vm1.load(Ordering::SeqCst), 0);
    assert_eq!(h_vm2.load(Ordering::SeqCst), 1);

    // 2. Runtime upstream model-gate 404 on ep1 excludes ep1 on hop 2 and fails over to ep2.
    let h_ep1 = Arc::new(AtomicUsize::new(0));
    let h_ep2 = Arc::new(AtomicUsize::new(0));
    let (url_ep1, t_ep1) = spawn_mock_http_endpoint(
        StatusCode::NOT_FOUND,
        vec![("content-type", "application/json")],
        vec![br#"{"type":"error","error":{"type":"not_found_error","message":"model claude-sonnet-4-6 not found"}}"#],
        Arc::clone(&h_ep1),
    )
    .await;
    let (url_ep2, t_ep2) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        vec![
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_mg2\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ],
        Arc::clone(&h_ep2),
    )
    .await;
    let engine_ep = engine_with_api_endpoints(&["ep1", "ep2"]);
    let mut fleet_ep = MockFleetStore::default();
    for (id, url) in [("ep1", url_ep1), ("ep2", url_ep2)] {
        fleet_ep.endpoints.insert(
            id.to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::from(id),
                node_key: CompactString::from(format!("api_endpoint:{id}")),
                base_url: url,
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
    }
    let fleet_ep_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet_ep);
    let runner_ep = FailoverRunner::with_config(
        Arc::clone(&engine_ep),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_ep_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_ep_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            max_accounts_per_request: 2,
            max_account_switches: 2,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    let out_ep = runner_ep
        .execute_unified(sample_unified_stream_ctx(
            "req-mg-hop2",
            "claude-sonnet-4-6",
        ))
        .await
        .expect("model-gate 404 on ep1 must fail over to ep2");
    let UnifiedExecutionOutcome::Stream(resp_ep) = out_ep else {
        panic!("expected Stream outcome on ep2, got {out_ep:?}");
    };
    assert_eq!(resp_ep.selected_node.as_deref(), Some("api_endpoint:ep2"));
    let _ = collect_rx_bytes(resp_ep.body_rx).await;
    wait_until_zero_leases(&engine_ep, 1000).await;
    assert_eq!(h_ep1.load(Ordering::SeqCst), 1);
    assert_eq!(h_ep2.load(Ordering::SeqCst), 1);

    t_vm1.abort();
    t_vm2.abort();
    t_ep1.abort();
    t_ep2.abort();
}

pub(super) async fn unified_cross_platform_group_type_and_strict_pool_isolation_matrix() {
    use http::{HeaderMap, StatusCode};
    use serde_json::{Value, json};

    // Build a realistic fleet containing:
    // - Disabled/banned Gemini envs in `__virtual_gemini__` and `pool_gemini_only` (reproducing PH24)
    // - Healthy OpenAI `api_endpoint` / `codex_vm` nodes in `__virtual_codex__` and `pool_openai_only`
    // - Healthy Anthropic `claude_vm` in `__virtual_claude__` and `pool_claude_only`
    // - Healthy Gemini `gemini_env` in `pool_gemini_only`
    let ep_oai_hits = Arc::new(AtomicUsize::new(0));
    let (ep_oai_url, ep_oai_task) = spawn_mock_http_endpoint(
        StatusCode::OK,
        vec![("content-type", "application/json")],
        vec![
            br#"{"id":"resp_ok_1","object":"response","status":"completed","model":"gpt-6.3-astra","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":2,"output_tokens":1}}"#,
        ],
        Arc::clone(&ep_oai_hits),
    )
    .await;

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let make_node = |node_key: &str,
                     node_type: NodeType,
                     node_id: &str,
                     provider: Provider,
                     protocol: Option<&str>,
                     enabled: bool| BackendNodeConfig {
        node_key: CompactString::from(node_key),
        node_type,
        node_id: CompactString::from(node_id),
        provider,
        protocol: protocol.map(CompactString::from),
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
    };
    let make_member =
        |node_key: &str, node_type: NodeType, node_id: &str, enabled: bool| PoolMemberConfig {
            node_key: CompactString::from(node_key),
            node_type,
            node_id: CompactString::from(node_id),
            enabled,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        };

    let snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![
            make_node(
                "gemini_env:gem_off",
                NodeType::GeminiEnv,
                "gem_off",
                Provider::Google,
                Some("google"),
                false,
            ),
            make_node(
                "gemini_env:gem_ok",
                NodeType::GeminiEnv,
                "gem_ok",
                Provider::Google,
                Some("google"),
                true,
            ),
            make_node(
                "codex_vm:vm_oai_1",
                NodeType::CodexVm,
                "vm_oai_1",
                Provider::Openai,
                Some("openai"),
                true,
            ),
            make_node(
                "claude_vm:vm_cc_1",
                NodeType::ClaudeVm,
                "vm_cc_1",
                Provider::Anthropic,
                Some("anthropic"),
                true,
            ),
            make_node(
                "api_endpoint:ep_oai",
                NodeType::ApiEndpoint,
                "ep_oai",
                Provider::Openai,
                Some("openai_responses"),
                true,
            ),
        ],
        pools: vec![
            PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![make_member(
                    "gemini_env:gem_off",
                    NodeType::GeminiEnv,
                    "gem_off",
                    false,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: vec![make_member(
                    "codex_vm:vm_oai_1",
                    NodeType::CodexVm,
                    "vm_oai_1",
                    true,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![make_member(
                    "claude_vm:vm_cc_1",
                    NodeType::ClaudeVm,
                    "vm_cc_1",
                    true,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("__virtual_api__"),
                members: vec![make_member(
                    "api_endpoint:ep_oai",
                    NodeType::ApiEndpoint,
                    "ep_oai",
                    true,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("pool_gemini_only"),
                provider_scope: scheduler_proto::ProviderScope::Google,
                members: vec![make_member(
                    "gemini_env:gem_ok",
                    NodeType::GeminiEnv,
                    "gem_ok",
                    true,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("pool_openai_only"),
                provider_scope: scheduler_proto::ProviderScope::Openai,
                members: vec![make_member(
                    "api_endpoint:ep_oai",
                    NodeType::ApiEndpoint,
                    "ep_oai",
                    true,
                )],
                ..Default::default()
            },
            PoolConfig {
                id: CompactString::const_new("pool_claude_only"),
                provider_scope: scheduler_proto::ProviderScope::Anthropic,
                members: vec![make_member(
                    "claude_vm:vm_cc_1",
                    NodeType::ClaudeVm,
                    "vm_cc_1",
                    true,
                )],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    engine.bootstrap(BootstrapRequest {
        config_version: Some(1),
        config_snapshot: snap,
        ..Default::default()
    });

    let mut fleet = MockFleetStore::default();
    fleet.endpoints.insert(
        "ep_oai".to_owned(),
        Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep_oai"),
            node_key: CompactString::const_new("api_endpoint:ep_oai"),
            base_url: ep_oai_url,
            api_key: "sk-ep-oai".to_owned(),
            protocol: CompactString::const_new("openai_responses"),
            enabled: true,
            ..Default::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    );

    let responses_gpt = Bytes::from(
        serde_json::to_vec(&json!({ "model": "gpt-6.3-astra", "input": "hi", "stream": false }))
            .unwrap(),
    );
    let chat_gpt = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "stream": false,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap(),
    );
    let messages_claude = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 16,
            "stream": false,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap(),
    );
    let responses_gemini = Bytes::from(
        serde_json::to_vec(&json!({ "model": "gemini-2.5-pro", "input": "hi", "stream": false }))
            .unwrap(),
    );
    let gemini_native_body = Bytes::from(
        serde_json::to_vec(&json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
        }))
        .unwrap(),
    );

    let make_ctx = |req_id: &str,
                    ep: InboundEndpointKind,
                    path: &str,
                    body: Bytes,
                    api_key: ApiKeyAuthRecord| UnifiedRequestContext {
        request_id: CompactString::from(req_id),
        endpoint_kind: ep,
        method: "POST".to_owned(),
        path: path.to_owned(),
        headers: HeaderMap::new(),
        raw_body: body,
        api_key,
        client_ip: None,
        device_id: None,
    };

    // 1. PH24 exact repro: `group_type="gemini"` calling `/v1/responses` (`gpt-6.3-astra`),
    //    `/v1/chat/completions` (`gpt-5.4`), and `/v1/messages` (`claude-sonnet-4-6`) MUST all
    //    return `403 key_group_mismatch` BEFORE hitting the scheduler (never `503 pool_exhausted`!).
    let gemini_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_c6df16c5415f"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "gemini",
            "permission_tier": "platform",
        })),
        ..Default::default()
    };
    for (rid, ep, path, body) in [
        (
            "req_gem_resp_gpt",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gpt.clone(),
        ),
        (
            "req_gem_chat_gpt",
            InboundEndpointKind::OpenAiChatCompletions,
            "/v1/chat/completions",
            chat_gpt.clone(),
        ),
        (
            "req_gem_msg_claude",
            InboundEndpointKind::AnthropicMessages,
            "/v1/messages",
            messages_claude.clone(),
        ),
    ] {
        let out = runner
            .execute_unified(make_ctx(rid, ep, path, body, gemini_key.clone()))
            .await
            .expect("group_type mismatch must short-circuit with 403, not ScheduleError 503");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("{rid}: expected Immediate 403");
        };
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{rid}");
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["error"]["code"], "key_group_mismatch", "{rid}: {v}");
    }

    // 2. `group_type="anthropic"` calling OpenAI (`/v1/responses`, `/v1/chat/completions`) and
    //    Gemini (`/v1beta/...`, `/v1/responses` with `gemini-*`) -> 403.
    let anthropic_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_anth_only"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "anthropic",
            "permission_tier": "platform",
        })),
        ..Default::default()
    };
    for (rid, ep, path, body, want_code) in [
        (
            "req_anth_resp_gpt",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gpt.clone(),
            "key_group_mismatch",
        ),
        (
            "req_anth_chat_gpt",
            InboundEndpointKind::OpenAiChatCompletions,
            "/v1/chat/completions",
            chat_gpt.clone(),
            "key_group_mismatch",
        ),
        (
            "req_anth_resp_gem",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gemini.clone(),
            "key_group_mismatch",
        ),
    ] {
        let out = runner
            .execute_unified(make_ctx(rid, ep, path, body, anthropic_key.clone()))
            .await
            .expect("anthropic mismatch must return 403");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("{rid}: expected Immediate 403");
        };
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{rid}");
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["error"]["code"], want_code, "{rid}: {v}");
    }
    let out_anth_v1beta = runner
        .execute_unified(make_ctx(
            "req_anth_v1beta",
            InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            "/v1beta/models/gemini-2.5-pro:generateContent",
            gemini_native_body.clone(),
            anthropic_key,
        ))
        .await
        .expect("anthropic calling /v1beta must return 403");
    let UnifiedExecutionOutcome::Immediate(resp_anth_v1beta) = out_anth_v1beta else {
        panic!("expected Immediate 403 on /v1beta");
    };
    assert_eq!(resp_anth_v1beta.status, StatusCode::FORBIDDEN);
    let v_anth_v1beta: Value = serde_json::from_slice(&resp_anth_v1beta.body).unwrap();
    assert_eq!(v_anth_v1beta["error"]["status"], "PERMISSION_DENIED");

    // 3. `group_type="openai"` calling Anthropic (`/v1/messages`) and Gemini (`/v1/responses`
    //    with `gemini-*`, `/v1beta/...`) -> 403.
    let openai_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_oai_only_2"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "openai",
            "permission_tier": "platform",
        })),
        ..Default::default()
    };
    for (rid, ep, path, body) in [
        (
            "req_oai_msg_claude",
            InboundEndpointKind::AnthropicMessages,
            "/v1/messages",
            messages_claude.clone(),
        ),
        (
            "req_oai_resp_gem",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gemini.clone(),
        ),
    ] {
        let out = runner
            .execute_unified(make_ctx(rid, ep, path, body, openai_key.clone()))
            .await
            .expect("openai mismatch must return 403");
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("{rid}: expected Immediate 403");
        };
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{rid}");
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["error"]["code"], "key_group_mismatch", "{rid}: {v}");
    }

    // 4. `category="api"` + `group_type="gemini"` calling `/v1/responses` with a custom unrecognized
    //    model (`ModelFamily::Other` -> effective `Openai`) MUST still be rejected with 403 `key_group_mismatch`.
    let api_gemini_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_api_gem"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({
            "category": "api",
            "group_type": "gemini",
            "permission_tier": "platform",
        })),
        ..Default::default()
    };
    let custom_resp_body = Bytes::from(
        serde_json::to_vec(&json!({ "model": "my-custom-model", "input": "hi", "stream": false }))
            .unwrap(),
    );
    let out_api_gem = runner
        .execute_unified(make_ctx(
            "req_api_gem_custom",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            custom_resp_body,
            api_gemini_key,
        ))
        .await
        .expect("category=api group_type=gemini calling /v1/responses must return 403");
    let UnifiedExecutionOutcome::Immediate(resp_api_gem) = out_api_gem else {
        panic!("expected Immediate 403");
    };
    assert_eq!(resp_api_gem.status, StatusCode::FORBIDDEN);
    let v_api_gem: Value = serde_json::from_slice(&resp_api_gem.body).unwrap();
    assert_eq!(v_api_gem["error"]["code"], "key_group_mismatch");

    // 5. `strict_pool` bound to `pool_gemini_only` calling `/v1/responses` (`gpt-6.3-astra`) ->
    //    403 `pool_unavailable` BEFORE hitting the scheduler (NOT `503 pool_exhausted`!).
    let strict_gem_pool_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_strict_gem"),
        role: CompactString::const_new("user"),
        allowed_pool_ids: vec![CompactString::const_new("pool_gemini_only")],
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "all",
            "pool_binding_mode": "strict_pool",
            "default_pool_id": "pool_gemini_only",
        })),
        ..Default::default()
    };
    let out_strict_gem = runner
        .execute_unified(make_ctx(
            "req_strict_gem_oai",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gpt.clone(),
            strict_gem_pool_key,
        ))
        .await
        .expect("strict_pool bound to Gemini-only pool calling OpenAI must return 403, not 503");
    let UnifiedExecutionOutcome::Immediate(resp_strict_gem) = out_strict_gem else {
        panic!("expected Immediate 403");
    };
    assert_eq!(resp_strict_gem.status, StatusCode::FORBIDDEN);
    let v_strict_gem: Value = serde_json::from_slice(&resp_strict_gem.body).unwrap();
    assert_eq!(v_strict_gem["error"]["code"], "pool_unavailable");

    // 6. `strict_pool` bound to `pool_openai_only` WITH stale `group_type="gemini"` calling
    //    `/v1/responses` (`gpt-6.3-astra`) MUST succeed on `ep_oai` (never hijacked to Gemini!),
    //    and calling `/v1/messages` (`claude-sonnet-4-6`) or `/v1beta/...` MUST fail fast with 403!
    let strict_oai_stale_gem = ApiKeyAuthRecord {
        id: CompactString::const_new("key_strict_oai_stale_gem"),
        role: CompactString::const_new("user"),
        allowed_pool_ids: vec![CompactString::const_new("pool_openai_only")],
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "gemini",
            "pool_binding_mode": "strict_pool",
            "default_pool_id": "pool_openai_only",
        })),
        ..Default::default()
    };
    let out_strict_oai_ok = runner
        .execute_unified(make_ctx(
            "req_strict_oai_ok",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gpt.clone(),
            strict_oai_stale_gem.clone(),
        ))
        .await
        .expect("strict_pool bound to OpenAI pool with stale group_type=gemini must succeed");
    let UnifiedExecutionOutcome::Immediate(resp_strict_oai_ok) = out_strict_oai_ok else {
        panic!("expected Immediate 200");
    };
    assert_eq!(resp_strict_oai_ok.status, StatusCode::OK);
    assert_eq!(ep_oai_hits.load(Ordering::SeqCst), 1);

    let mut union = ApiKeyAuthRecord {
        id: "union".into(),
        allowed_pool_ids: vec!["pool_gemini_only".into(), "pool_openai_only".into()],
        tier_policy: Some(
            json!({"access_mode":"scoped","platforms":["anthropic"], "default_pool_id":"pool_gemini_only"}),
        ),
        ..Default::default()
    };
    let snapshot = engine.config_snapshot();
    assert_eq!(
        union.resource_routes(&snapshot.raw, None, Some(ModelFamily::Claude), false)[0].pool_id,
        "__virtual_claude__"
    );
    assert_eq!(
        union.resource_routes(&snapshot.raw, None, Some(ModelFamily::Gemini), false)[0].pool_id,
        "pool_gemini_only"
    );
    union.tier_policy.as_mut().unwrap()["platforms"] = json!([]);
    let routed = runner
        .execute_unified(make_ctx(
            "union_second_pool",
            InboundEndpointKind::OpenAiResponsesHttp,
            "/v1/responses",
            responses_gpt.clone(),
            union,
        ))
        .await
        .unwrap();
    assert!(
        matches!(routed, UnifiedExecutionOutcome::Immediate(resp) if resp.status == StatusCode::OK)
    );
    assert_eq!(ep_oai_hits.load(Ordering::SeqCst), 2);

    let out_strict_oai_cc = runner
        .execute_unified(make_ctx(
            "req_strict_oai_cc",
            InboundEndpointKind::AnthropicMessages,
            "/v1/messages",
            messages_claude,
            strict_oai_stale_gem.clone(),
        ))
        .await
        .expect("strict_pool OpenAI pool calling Claude must return 403");
    let UnifiedExecutionOutcome::Immediate(resp_strict_oai_cc) = out_strict_oai_cc else {
        panic!("expected Immediate 403");
    };
    assert_eq!(resp_strict_oai_cc.status, StatusCode::FORBIDDEN);
    let v_strict_oai_cc: Value = serde_json::from_slice(&resp_strict_oai_cc.body).unwrap();
    assert_eq!(v_strict_oai_cc["error"]["code"], "pool_unavailable");

    let out_strict_oai_gem = runner
        .execute_unified(make_ctx(
            "req_strict_oai_gem",
            InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            "/v1beta/models/gemini-2.5-pro:generateContent",
            gemini_native_body,
            strict_oai_stale_gem,
        ))
        .await
        .expect("strict_pool OpenAI pool calling /v1beta must return 403");
    let UnifiedExecutionOutcome::Immediate(resp_strict_oai_gem) = out_strict_oai_gem else {
        panic!("expected Immediate 403");
    };
    assert_eq!(resp_strict_oai_gem.status, StatusCode::FORBIDDEN);
    let v_strict_oai_gem: Value = serde_json::from_slice(&resp_strict_oai_gem.body).unwrap();
    assert_eq!(v_strict_oai_gem["error"]["status"], "PERMISSION_DENIED");

    // 7. `group_type="all"` resolves each protocol to its matching virtual pool (verifying
    //    `__virtual_codex__` / `__virtual_claude__` / `__virtual_gemini__` via classifier).
    let all_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_all"),
        role: CompactString::const_new("user"),
        tier_policy: Some(json!({ "category": "oauth", "group_type": "all" })),
        ..Default::default()
    };
    assert_eq!(
        classify_model_family_for_request(
            &InboundEndpointKind::OpenAiResponsesHttp,
            "gpt-6.3-astra",
            &all_key,
            None,
            &json!({}),
        ),
        Some((ModelFamily::Openai, "__virtual_codex__"))
    );
    assert_eq!(
        classify_model_family_for_request(
            &InboundEndpointKind::AnthropicMessages,
            "claude-sonnet-4-6",
            &all_key,
            None,
            &json!({}),
        ),
        Some((ModelFamily::Claude, "__virtual_claude__"))
    );
    assert_eq!(
        classify_model_family_for_request(
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            "gemini-2.5-pro",
            &all_key,
            None,
            &json!({}),
        ),
        Some((ModelFamily::Gemini, "__virtual_gemini__"))
    );

    ep_oai_task.abort();
}

/// A mock upstream account: answers `status` (0 = not before it changes), keeps every body it got.
struct SealedUpstream {
    url: String,
    status: Arc<std::sync::atomic::AtomicU16>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl SealedUpstream {
    /// `issues` are the output items of every successful turn.
    async fn spawn(issues: Vec<serde_json::Value>) -> Self {
        use serde_json::json;
        let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (state, bodies) = (Arc::clone(&status), Arc::clone(&seen));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (state, bodies, issues) = (state.clone(), bodies.clone(), issues.clone());
                let service = service_fn(move |req: Request<Incoming>| {
                    let (state, bodies, issues) = (state.clone(), bodies.clone(), issues.clone());
                    async move {
                        let chat = req.uri().path().ends_with("/chat/completions");
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let body = String::from_utf8_lossy(&body).into_owned();
                        bodies.lock().unwrap().push(body);
                        while state.load(Ordering::SeqCst) == 0 {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        let status = state.load(Ordering::SeqCst);
                        let answer = Response::builder().status(status);
                        let (answer, body) = if status != 200 {
                            let code = match status {
                                429 => "rate_limit_exceeded",
                                503 => "server_is_overloaded",
                                _ => "server_error",
                            };
                            let error = json!({"error": {"code": code, "message": code}});
                            let answer = answer.header("content-type", "application/json");
                            (answer.header("retry-after", "30"), error.to_string())
                        } else if chat {
                            let chunk = json!({"id": "c", "choices": [{"index": 0,
                                "delta": {"content": "OK"}, "finish_reason": "stop"}]});
                            let answer = answer.header("content-type", "text/event-stream");
                            (answer, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
                        } else {
                            let mut events = vec![json!({"type": "response.created",
                                "response": {"id": "resp_x", "model": "gpt-5.4"}})];
                            for (index, item) in issues.iter().enumerate() {
                                events.push(json!({"type": "response.output_item.done",
                                    "output_index": index, "item": item}));
                            }
                            events.push(json!({"type": "response.completed", "response": {
                                "id": "resp_x", "status": "completed",
                                "usage": {"input_tokens": 5, "output_tokens": 2}}}));
                            let sse = events.iter().map(|event| {
                                let kind = event["type"].as_str().unwrap();
                                format!("event: {kind}\ndata: {event}\n\n")
                            });
                            let answer = answer.header("content-type", "text/event-stream");
                            (answer, sse.collect::<String>())
                        };
                        let body = http_body_util::Full::new(Bytes::from(body));
                        Ok::<_, Infallible>(answer.body(body).unwrap())
                    }
                });
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                });
            }
        });
        Self { url, status, seen }
    }

    fn answers(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    /// `(requests, requests holding text)` so far.
    fn got(&self, text: &str) -> (usize, usize) {
        let seen = self.seen.lock().unwrap();
        let holding = seen.iter().filter(|body| body.contains(text)).count();
        (seen.len(), holding)
    }

    fn last_input(&self) -> Vec<serde_json::Value> {
        let body: serde_json::Value =
            serde_json::from_str(self.seen.lock().unwrap().last().unwrap()).unwrap();
        let input = body.pointer("/body/input").or_else(|| body.get("input"));
        input
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default()
    }
}

/// Two accounts behind one gateway, `a` preferred. Ownership records are process-wide, so each test
/// has a `tag` of its own.
struct SealedRig {
    tag: String,
    model: &'static str,
    a: SealedUpstream,
    b: SealedUpstream,
    clock: Arc<scheduler_core::ManualClock>,
    engine: Arc<SchedulerEngine>,
    runner: FailoverRunner,
}

impl SealedRig {
    /// `direct` = API endpoint protocol; `None` = Codex OAuth slots. `edit` changes the topology,
    /// plus `sticky` (bindings a restart brought back), `routing` and `accounts`. `b` answers with
    /// `issues`.
    async fn new(
        tag: &str,
        direct: Option<&str>,
        edit: impl FnOnce(&mut serde_json::Value),
        issues: Vec<serde_json::Value>,
    ) -> Self {
        use serde_json::json;
        let a = SealedUpstream::spawn(vec![]).await;
        let b = SealedUpstream::spawn(issues).await;
        let kind = direct.map_or("codex_vm", |_| "api_endpoint");
        let id = |side: &str| format!("{tag}-{side}");
        let node = |side: &str, tier: u16| {
            json!({"node_key": format!("{kind}:{}", id(side)), "node_type": kind,
                "node_id": id(side), "provider": "openai", "protocol": direct,
                "weight_tier_mode": "manual", "weight_tier": tier, "sub_weight": 10,
                "capacity": {"max_concurrency": 4}, "enabled": true})
        };
        let member = |side: &str| {
            json!({"node_key": format!("{kind}:{}", id(side)), "node_type": kind,
                "node_id": id(side), "enabled": true, "member_role": "active", "member_order": 1})
        };
        let main = direct.map_or("__virtual_codex__", |_| "__virtual_api__");
        let mut snapshot = json!({"config_version": 1, "nodes": [node("a", 9), node("b", 8)],
            "pools": [
                {"id": main, "queue_wait_ms": 50, "recovery_wait_ms": 0,
                    "members": [member("a"), member("b")]},
                {"id": "pool-b", "queue_wait_ms": 50, "recovery_wait_ms": 0,
                    "members": [member("b")]}],
            "accounts": {"a": format!("acct-{tag}-a"), "b": format!("acct-{tag}-b")}});
        edit(&mut snapshot);
        let (routing, accounts) = (snapshot["routing"].take(), snapshot["accounts"].take());
        let nodes = snapshot["nodes"].clone();
        let clock = Arc::new(scheduler_core::ManualClock::new(1_800_000_000_000));
        let engine = Arc::new(SchedulerEngine::with_clock(
            EngineOptions::default(),
            clock.clone(),
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::CodexVm, NodeType::ApiEndpoint]);
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "ep-sealed".into(),
            role: Role::Leader,
            config_version: Some(1),
            active_sticky_bindings: serde_json::from_value(snapshot["sticky"].take())
                .unwrap_or_default(),
            config_snapshot: serde_json::from_value(snapshot).unwrap(),
            ..Default::default()
        });
        let mut fleet = MockFleetStore {
            routing_raw: routing,
            ..Default::default()
        };
        for (side, upstream, node) in [("a", &a, &nodes[0]), ("b", &b, &nodes[1])] {
            let node_key = CompactString::from(node["node_key"].as_str().unwrap());
            if let Some(protocol) = node["protocol"].as_str() {
                let endpoint = ApiEndpointRecord {
                    id: id(side).into(),
                    node_key,
                    base_url: upstream.url.clone(),
                    api_key: "sk-test".to_owned(),
                    protocol: protocol.into(),
                    enabled: true,
                    ..Default::default()
                };
                fleet.endpoints.insert(id(side), Arc::new(endpoint));
            } else {
                let slot = VmRuntimeRecord {
                    vm_id: id(side).into(),
                    node_key,
                    status: "running".into(),
                    dataplane: "http_mock".into(),
                    proxy_url: Some(upstream.url.clone()),
                    account_id: accounts[side].as_str().map(Into::into),
                    schedulable: true,
                    ..Default::default()
                };
                fleet.vms.insert(id(side), Arc::new(slot));
            }
        }
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let root = PathBuf::from("/virtual");
        let api_direct = Arc::new(ApiDirectClient::default());
        let codex = CodexUdsClient::new(root.clone(), fleet.clone(), api_direct.clone());
        let license = Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed));
        let runner = FailoverRunner::with_config(
            engine.clone(),
            Arc::new(MockAuthStore::default()),
            fleet.clone(),
            Arc::new(MockLogSink::default()),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(root, fleet, license)),
            api_direct,
            FailoverConfig {
                same_account_retry_delay_ms: 1,
                ..Default::default()
            },
        )
        .with_codex_client(Arc::new(codex));
        Self {
            tag: tag.to_owned(),
            model: "gpt-5.4",
            a,
            b,
            clock,
            engine,
            runner,
        }
    }

    fn key(&self) -> ApiKeyAuthRecord {
        ApiKeyAuthRecord {
            id: format!("ak-{}", self.tag).into(),
            rate_multiplier: 1.0,
            ..Default::default()
        }
    }

    fn api_key(&self) -> ApiKeyAuthRecord {
        ApiKeyAuthRecord {
            allowed_pool_ids: vec!["__virtual_api__".into()],
            tier_policy: Some(serde_json::json!({"category": "api"})),
            ..self.key()
        }
    }

    /// What the client gets: the status, and the body or the scheduler's verdict.
    async fn send(
        &self,
        key: &ApiKeyAuthRecord,
        session: &str,
        history: &[serde_json::Value],
    ) -> (u16, String) {
        use serde_json::json;
        let session = format!("{}-{session}", self.tag);
        let mut input = vec![json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "go"}]})];
        input.extend_from_slice(history);
        let mut request = codex_cancel_billing::responses_sse_request("sealed");
        request.request_id = uuid::Uuid::new_v4().to_string().into();
        request.api_key = key.clone();
        request
            .headers
            .insert("session-id", session.parse().unwrap());
        request.raw_body = Bytes::from(
            json!({"model": self.model, "stream": true, "prompt_cache_key": session,
                "input": input})
            .to_string(),
        );
        match self.runner.execute_unified(request).await {
            Ok(UnifiedExecutionOutcome::Stream(mut stream)) => {
                let mut body = Vec::new();
                while let Some(chunk) = stream.body_rx.recv().await {
                    body.extend_from_slice(&chunk);
                }
                wait_until_zero_leases(&self.engine, 1000).await;
                (stream.status.as_u16(), String::from_utf8(body).unwrap())
            }
            Ok(UnifiedExecutionOutcome::Immediate(resp)) => (
                resp.status.as_u16(),
                String::from_utf8_lossy(&resp.body).into_owned(),
            ),
            Ok(_) => panic!("unexpected outcome"),
            // The status the HTTP layer gives a scheduler refusal.
            Err(GatewayError::Schedule(err)) => {
                let busy = crate::unified::schedule_busy_retry_after(&err).is_some();
                (if busy { 429 } else { 503 }, format!("scheduler: {err:?}"))
            }
            Err(err) => panic!("{err:?}"),
        }
    }
}

/// Histories holding ciphertext that cannot be taken out: `(kind, ciphertext, items)`.
fn sealed_histories(tag: &str) -> Vec<(&'static str, String, Vec<serde_json::Value>)> {
    use serde_json::json;
    let output = |kind: &str, blob: &str| {
        json!({"type": kind, "call_id": "call_1", "output": [
            {"type": "input_text", "text": "visible"},
            {"type": "encrypted_content", "encrypted_content": blob}]})
    };
    [
        "argument",
        "agent message",
        "function output",
        "custom output",
        "compaction",
    ]
    .into_iter()
    .map(|kind| {
        let blob = format!("gAAAAA-{tag}-{kind}");
        let items = match kind {
            "argument" => vec![
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
                        "namespace": "collaboration", "name": "send_message",
                        "arguments": json!({"target": "w", "message": blob}).to_string(),
                        "encrypted_function_args": ["message"]}),
                json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"}),
            ],
            "agent message" => vec![json!({"type": "agent_message", "id": "am_1",
                    "author": "/root", "recipient": "/root/w", "content": [
                        {"type": "input_text", "text": "Payload:\n"},
                        {"type": "encrypted_content", "encrypted_content": blob}]})],
            "function output" => vec![
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
                        "name": "lookup", "arguments": "{\"q\": 1}"}),
                output("function_call_output", &blob),
            ],
            "custom output" => vec![
                json!({"type": "custom_tool_call", "id": "ct_1", "call_id": "call_1",
                        "name": "exec", "input": "ls"}),
                output("custom_tool_call_output", &blob),
            ],
            _ => vec![json!({"type": "compaction", "id": "cmp_1", "encrypted_content": blob})],
        };
        (kind, blob, items)
    })
    .collect()
}

/// What went wrong, collected so that one run shows every case.
struct SealedFaults(Vec<String>);

impl SealedFaults {
    fn check(&mut self, rig: &SealedRig, step: &str, ok: bool, got: &(u16, String)) {
        if !ok {
            let (a, b) = (rig.a.got("gAAAAA-"), rig.b.got("gAAAAA-"));
            let body: String = got.1.chars().take(170).collect();
            let fault = format!("{}, {step}: {} a={a:?} b={b:?} {body}", rig.tag, got.0);
            self.0.push(fault);
        }
    }

    fn none(self) {
        assert!(self.0.is_empty(), "\n{}", self.0.join("\n"));
    }
}

fn is_sealed_refusal(got: &(u16, String)) -> bool {
    got.0 == 400 && got.1.contains("start a new conversation") && !got.1.contains("gAAAAA")
}

/// An account that is limited or failing keeps the sessions whose ciphertext only it can read: they
/// get its real answer meanwhile, nothing goes to the other account, and they go on afterwards.
/// Nobody recorded an issuer here, as after a gateway restart.
pub(super) async fn codex_sealed_history_waits_for_its_account_and_then_goes_on() {
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    // Overload is sent once more to the same account, then reaches clients as the pool-busy 429,
    // like in any pool of one.
    for (failure, client, sends) in [(429u16, 429u16, 1), (500, 500, 1), (503, 429, 2)] {
        for rebuilt in [false, true] {
            for (kind, blob, history) in sealed_histories(&format!("wait-{failure}-{rebuilt}")) {
                // The rebuilt shape carries no ciphertext but arguments and compactions.
                if rebuilt && !matches!(kind, "argument" | "compaction") {
                    continue;
                }
                let tag = format!("wait-{failure}-{rebuilt}-{}", kind.replace(' ', "-"));
                let redact = |cfg: &mut serde_json::Value| {
                    cfg["routing"] = json!({"redaction": {"enabled": rebuilt}});
                };
                let rig = SealedRig::new(&tag, None, redact, vec![]).await;
                let key = rig.key();
                let got = rig.send(&key, "s", &history).await;
                faults.check(
                    &rig,
                    "healthy",
                    got.0 == 200 && rig.a.got(&blob) == (1, 1),
                    &got,
                );

                rig.a.answers(failure);
                let got = rig.send(&key, "s", &history).await;
                let asked = rig.a.got(&blob);
                let sent = asked == (1 + sends, 1 + sends);
                faults.check(&rig, "failing", got.0 == client && sent, &got);
                if failure == 429 {
                    // Cooling: the scheduler lets one probe through, then asks nobody.
                    let got = rig.send(&key, "s", &history).await;
                    let probed = rig.a.got(&blob) == (3, 3);
                    faults.check(&rig, "probe", got.0 == 429 && probed, &got);
                    rig.a.answers(200);
                    let got = rig.send(&key, "s", &history).await;
                    let quiet = rig.a.got(&blob) == (3, 3);
                    faults.check(&rig, "cooling", got.0 == 429 && quiet, &got);
                    // A conversation without ciphertext still moves to the healthy account.
                    let quiet = rig.b.got("") == (0, 0);
                    let got = rig.send(&key, "fresh", &[]).await;
                    let moved = got.0 == 200 && rig.b.got("") == (1, 1);
                    faults.check(&rig, "fresh meanwhile", quiet && moved, &got);
                }

                rig.a.answers(200);
                rig.clock.advance_ms(3_600_000);
                let (asked, others) = (rig.a.got(&blob), rig.b.got(""));
                let got = rig.send(&key, "s", &history).await;
                let once = rig.a.got(&blob) == (asked.0 + 1, asked.1 + 1);
                let sent = rig.a.last_input();
                let same = rebuilt || history.iter().all(|item| sent.contains(item));
                faults.check(&rig, "recovered", got.0 == 200 && once && same, &got);
                // The conversation grows, with ciphertext nobody has a record of either.
                let (_, more, items) = sealed_histories(&format!("{tag}-more"))
                    .into_iter()
                    .find(|(other, ..)| *other == kind)
                    .unwrap();
                let longer = [history, items].concat();
                let got = rig.send(&key, "s", &longer).await;
                let once = rig.a.got(&more) == (asked.0 + 2, 1);
                faults.check(&rig, "next turn", got.0 == 200 && once, &got);
                let quiet = rig.b.got("") == others && rig.b.got("gAAAAA-").1 == 0;
                faults.check(&rig, "other account", quiet, &got);
            }
        }
    }
    faults.none();
}

/// Nobody knows whose ciphertext it is, and the account it goes to first turns it down: that is the
/// answer, the next account does not get it as well, and the first one keeps the conversation.
pub(super) async fn codex_sealed_history_of_unknown_origin_goes_to_one_account_only() {
    let mut faults = SealedFaults(Vec::new());
    for (failure, client, sends) in [(429u16, 429u16, 1), (500, 500, 1), (503, 429, 2)] {
        for (kind, blob, history) in sealed_histories(&format!("unknown-{failure}")) {
            let tag = format!("unknown-{failure}-{}", kind.replace(' ', "-"));
            let rig = SealedRig::new(&tag, None, |_| {}, vec![]).await;
            rig.a.answers(failure);
            let got = rig.send(&rig.key(), "s", &history).await;
            let ok = got.0 == client && rig.a.got(&blob) == (sends, sends);
            faults.check(&rig, "failing", ok && rig.b.got("") == (0, 0), &got);
            rig.a.answers(200);
            rig.clock.advance_ms(3_600_000);
            let got = rig.send(&rig.key(), "s", &history).await;
            let ok = got.0 == 200 && rig.a.got(&blob) == (sends + 1, sends + 1);
            faults.check(&rig, "recovered", ok && rig.b.got("") == (0, 0), &got);
        }
    }
    faults.none();
}

/// The upstream issues the ciphertext here. The scheduler prefers `a`, the conversation lives on
/// `b`, and keeps doing so while `b` is limited or full.
pub(super) async fn codex_sealed_history_stays_with_the_account_that_issued_it() {
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    let (_, blob, history) = sealed_histories("issued").remove(0);
    let full =
        |cfg: &mut serde_json::Value| cfg["nodes"][1]["capacity"] = json!({"max_concurrency": 1});
    let rig = SealedRig::new("issued", None, full, vec![history[0].clone()]).await;
    let key = rig.key();
    rig.a.answers(429);
    let got = rig.send(&key, "s", &[]).await;
    faults.check(
        &rig,
        "moved to b",
        got.0 == 200 && rig.b.got("") == (1, 1),
        &got,
    );
    rig.a.answers(200);
    rig.clock.advance_ms(3_600_000);
    let mut bare = history.clone();
    bare[0]
        .as_object_mut()
        .unwrap()
        .remove("encrypted_function_args");
    // Neither the session ID nor the label is what decides.
    for (turn, (session, items)) in [("s", &history), ("s", &bare), ("other", &bare)]
        .into_iter()
        .enumerate()
    {
        let got = rig.send(&key, session, items).await;
        let ok = got.0 == 200 && rig.b.got(&blob) == (turn + 2, turn + 1);
        faults.check(&rig, &format!("turn {turn}"), ok, &got);
    }
    let asked = (rig.a.got(""), rig.b.got(""));
    rig.b.answers(0);
    let slow = [history[0].clone()];
    let (_, got) = tokio::join!(rig.send(&key, "busy", &slow), async {
        while rig.b.got("") == asked.1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let got = rig.send(&key, "s", &history).await;
        rig.b.answers(429);
        got
    });
    let quiet = rig.a.got("") == asked.0 && rig.b.got("").0 == asked.1.0 + 1;
    faults.check(&rig, "b full", got.0 == 429 && quiet, &got);
    let got = rig.send(&key, "s", &history).await;
    faults.check(
        &rig,
        "b limited",
        got.0 == 429 && rig.a.got("") == asked.0,
        &got,
    );
    rig.b.answers(200);
    rig.clock.advance_ms(3_600_000);
    let got = rig.send(&key, "s", &history).await;
    faults.check(
        &rig,
        "b back",
        got.0 == 200 && rig.a.got("") == asked.0,
        &got,
    );
    faults.none();
}

/// Ownership records are gone after a restart, the scheduler's bindings are not.
pub(super) async fn codex_sealed_history_finds_its_account_after_a_restart() {
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    for (generation, limited) in [(1, false), (3, false), (1, true), (3, true)] {
        for (kind, blob, mut history) in
            sealed_histories(&format!("restart-{generation}-{limited}"))
        {
            let tag = format!("restart-{generation}-{limited}-{}", kind.replace(' ', "-"));
            let node = format!("codex_vm:{tag}-b");
            let restored = |cfg: &mut serde_json::Value| {
                cfg["sticky"] = json!([{"scope_kind": "session", "pool_id": "__virtual_codex__",
                    "model_family": "openai", "identity_id": format!("{tag}-s"), "node_key": node,
                    "node_type": "codex_vm", "node_id": format!("{tag}-b"),
                    "bound_at_ms": 1_800_000_000_000u64, "last_seen_ms": 1_800_000_000_000u64,
                    "expires_at_ms": 1_900_000_000_000u64, "generation": generation}]);
            };
            let rig = SealedRig::new(&tag, None, restored, vec![]).await;
            let key = rig.key();
            if kind == "argument" {
                // The label is lost as well, only the tool list tells.
                history[0]
                    .as_object_mut()
                    .unwrap()
                    .remove("encrypted_function_args");
                history.insert(
                    0,
                    json!({"type": "additional_tools", "role": "developer",
                    "tools": [{"type": "namespace", "name": "collaboration", "tools": [
                        {"type": "function", "name": "send_message", "parameters": {
                            "type": "object", "properties": {"target": {"type": "string"},
                                "message": {"type": "string", "encrypted": true}}}}]}]}),
                );
            }
            if limited {
                rig.b.answers(429);
                let got = rig.send(&key, "s", &history).await;
                let asked = rig.b.got(&blob) == (1, 1);
                faults.check(&rig, "limited", got.0 == 429 && asked, &got);
                rig.b.answers(200);
                rig.clock.advance_ms(3_600_000);
            }
            let got = rig.send(&key, "s", &history).await;
            let asked = 1 + usize::from(limited);
            let ok = got.0 == 200 && rig.b.got(&blob) == (asked, asked);
            faults.check(&rig, "goes on", ok, &got);
            faults.check(&rig, "other account", rig.a.got("") == (0, 0), &got);
        }
    }
    faults.none();
}

/// The account that has to serve is no way around what the key may use.
pub(super) async fn codex_sealed_history_opens_no_account_the_key_may_not_use() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    use serde_json::{Value, json};
    let mut faults = SealedFaults(Vec::new());
    let in_pool_b = |key: ApiKeyAuthRecord| ApiKeyAuthRecord {
        allowed_pool_ids: vec!["pool-b".into()],
        ..key
    };
    let with = |policy: Value| {
        move |key: ApiKeyAuthRecord| ApiKeyAuthRecord {
            tier_policy: Some(policy.clone()),
            ..key
        }
    };
    let same = |key: ApiKeyAuthRecord| key;
    let a_of =
        |tenant: &'static str| move |cfg: &mut Value| cfg["nodes"][0]["owner_id"] = json!(tenant);
    type Edit = Box<dyn Fn(&mut Value)>;
    type Limit = Box<dyn Fn(ApiKeyAuthRecord) -> ApiKeyAuthRecord>;
    let scoped = |cfg: &mut Value| cfg["pools"][1]["enabled"] = json!(true);
    let cases: Vec<(&str, Edit, Limit)> = vec![
        (
            "strict pool",
            Box::new(|_: &mut Value| {}),
            Box::new(in_pool_b),
        ),
        (
            "resource scope",
            Box::new(scoped),
            Box::new(move |key| {
                in_pool_b(with(json!({"access_mode": "scoped", "platforms": []}))(key))
            }),
        ),
        (
            "slot list",
            Box::new(|_: &mut Value| {}),
            Box::new(|key| ApiKeyAuthRecord {
                allowed_vms: vec!["denied-slot-list-b".into()],
                ..key
            }),
        ),
        (
            "other tenant",
            Box::new(a_of("tenant-x")),
            Box::new(with(
                json!({"owner_id": "tenant-y", "strict_tenant_only": false}),
            )),
        ),
        (
            "disabled",
            Box::new(|cfg: &mut Value| cfg["nodes"][0]["enabled"] = json!(false)),
            Box::new(same),
        ),
        (
            "left the pool",
            Box::new(|cfg: &mut Value| cfg["pools"][0]["members"][0]["enabled"] = json!(false)),
            Box::new(same),
        ),
    ];
    for (case, edit, limit) in cases {
        let tag = format!("denied-{}", case.replace(' ', "-"));
        let (_, blob, history) = sealed_histories(&tag).remove(0);
        record_codex_encrypted_content_owner(&blob, &format!("acct-{tag}-a"));
        let rig = SealedRig::new(&tag, None, |cfg| edit(cfg), vec![]).await;
        let key = limit(rig.key());
        for turn in ["first", "again"] {
            let got = rig.send(&key, "s", &history).await;
            let quiet = rig.a.got("") == (0, 0) && rig.b.got("") == (0, 0);
            faults.check(&rig, turn, is_sealed_refusal(&got) && quiet, &got);
        }
        let got = rig.send(&key, "s", &[]).await;
        let served = got.0 == 200 && rig.b.got("") == (1, 1) && rig.a.got("") == (0, 0);
        faults.check(&rig, "without ciphertext", served, &got);
    }

    // Ciphertext of two accounts: neither may have it all.
    let tag = "denied-two-owners";
    let rig = SealedRig::new(tag, None, |_| {}, vec![]).await;
    let mut both = Vec::new();
    for side in ["a", "b"] {
        let (_, blob, history) = sealed_histories(&format!("{tag}-{side}")).remove(2);
        record_codex_encrypted_content_owner(&blob, &format!("acct-{tag}-{side}"));
        both.extend(history);
    }
    let got = rig.send(&rig.key(), "s", &both).await;
    let quiet = rig.a.got("") == (0, 0) && rig.b.got("") == (0, 0);
    faults.check(&rig, "two owners", is_sealed_refusal(&got) && quiet, &got);

    // Bindings carry no key. Another key's conversation under the same ID, on an account this key
    // may not use, neither attracts this one nor gets in its way.
    let rig = SealedRig::new("same-id", None, |_| {}, vec![]).await;
    // A lone message without tools counts as a side call, which binds nothing.
    let said = json!({"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "hi"}]});
    let got = rig.send(&rig.key(), "s", &[said]).await;
    let bound = rig.engine.query_sticky(&Default::default()).bindings;
    let bound = bound.iter().any(|b| b.node_key == "codex_vm:same-id-a");
    let asked = rig.a.got("") == (1, 1);
    faults.check(&rig, "first key", got.0 == 200 && asked && bound, &got);
    let (_, blob, history) = sealed_histories("same-id").remove(0);
    let second = in_pool_b(ApiKeyAuthRecord {
        id: "ak-same-id-second".into(),
        ..rig.key()
    });
    for turn in 1..=2 {
        let got = rig.send(&second, "s", &history).await;
        let ok = got.0 == 200 && rig.b.got(&blob) == (turn, turn);
        faults.check(&rig, "second key", ok && rig.a.got("").0 == 1, &got);
    }

    // A key for every account is not held to the pools it is bound to: this one only has `a`.
    let a_only = |cfg: &mut Value| {
        cfg["pools"][1]["members"][0] = cfg["pools"][0]["members"][0].clone();
    };
    let rig = SealedRig::new("all-access", None, a_only, vec![]).await;
    let (_, blob, history) = sealed_histories("all-access").remove(0);
    record_codex_encrypted_content_owner(&blob, "acct-all-access-b");
    let all = in_pool_b(with(json!({"access_mode": "all"}))(rig.key()));
    let got = rig.send(&all, "s", &history).await;
    let ok = got.0 == 200 && rig.b.got(&blob) == (1, 1) && rig.a.got("") == (0, 0);
    faults.check(&rig, "own account", ok, &got);

    // Two slots of one workspace: either may have it, and the limited one is left alone. The
    // scheduler knows a mapped model by the name it is mapped to.
    for model in ["gpt-5.4", "codex-auto-review"] {
        let tag = format!("team-{model}");
        let team = |cfg: &mut Value| cfg["accounts"] = json!({"a": "acct-team", "b": "acct-team"});
        let mut rig = SealedRig::new(&tag, None, team, vec![]).await;
        rig.model = model;
        let (_, blob, history) = sealed_histories(&tag).remove(0);
        let key = rig.key();
        let got = rig.send(&key, "s", &history).await;
        let ok = got.0 == 200 && rig.a.got(&blob) == (1, 1);
        faults.check(&rig, "first", ok, &got);
        rig.a.answers(429);
        let got = rig.send(&key, "s", &history).await;
        let ok = got.0 == 429 && rig.b.got("") == (0, 0);
        faults.check(&rig, "limited", ok, &got);
        let got = rig.send(&key, "s", &history).await;
        let moved = rig.a.got("") == (2, 2) && rig.b.got(&blob) == (1, 1);
        faults.check(&rig, "other slot", got.0 == 200 && moved, &got);
    }
    faults.none();
}

/// An API endpoint is an account of its own, in both shapes it can be called in.
pub(super) async fn openai_api_direct_gets_no_ciphertext_of_another_account() {
    use gateway_proto::wire::openai_responses::record_codex_encrypted_content_owner;
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    for protocol in ["openai_responses", "openai"] {
        let tag = format!("direct-{protocol}");
        let rig = SealedRig::new(&tag, Some(protocol), |_| {}, vec![]).await;
        let key = rig.api_key();
        let sealed = |owner: &str| sealed_histories(&format!("{tag}-{owner}"));
        let mut asked = 0;
        for (kind, blob, mut history) in sealed("codex") {
            record_codex_encrypted_content_owner(&blob, "acct-direct-codex");
            for label in ["labelled", "label gone"] {
                let got = rig.send(&key, &format!("{kind}-{label}"), &history).await;
                let clean = rig.a.got(&blob).1 == 0 && rig.b.got("") == (0, 0);
                // Whatever else holds ciphertext is taken out of the rebuilt request.
                let ok = if kind == "argument" {
                    is_sealed_refusal(&got) && rig.a.got("").0 == asked
                } else {
                    asked += 1;
                    got.0 == 200 && rig.a.got("").0 == asked
                };
                faults.check(&rig, &format!("{kind}, {label}"), ok && clean, &got);
                history[0]
                    .as_object_mut()
                    .unwrap()
                    .remove("encrypted_function_args");
            }
        }
        // Plain arguments and its own ciphertext go out as they are.
        let plain = json!({"type": "function_call", "call_id": "call_1", "name": "send_message",
            "arguments": r#"{ "message":"gone fishing" }"#, "encrypted_function_args": []});
        let result = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"});
        let got = rig.send(&key, "plain", &[plain, result]).await;
        let escaped = r#"{ \"message\":\"gone fishing\" }"#;
        faults.check(
            &rig,
            "plain",
            got.0 == 200 && rig.a.got(escaped).1 == 1,
            &got,
        );
        let (_, own, history) = sealed("own").remove(0);
        record_codex_encrypted_content_owner(&own, &format!("{tag}-a"));
        let got = rig.send(&key, "own", &history).await;
        faults.check(&rig, "own", got.0 == 200 && rig.a.got(&own).1 == 1, &got);
        // Unknown: goes to the endpoint it went to first, limited or not.
        let (_, unknown, history) = sealed("unknown").remove(0);
        for (step, status, client) in [
            ("first", 200, 200),
            ("limited", 429, 429),
            ("back", 200, 200),
        ] {
            rig.clock.advance_ms(3_600_000);
            rig.a.answers(status);
            let sent = rig.a.got(&unknown).1;
            let got = rig.send(&key, "unknown", &history).await;
            let ok = got.0 == client && rig.a.got(&unknown).1 == sent + 1;
            let quiet = rig.b.got("") == (0, 0);
            faults.check(&rig, &format!("unknown, {step}"), ok && quiet, &got);
        }
    }
    faults.none();
}

/// A session named the ciphertext once, on the account it went to first, and then lost the label and
/// the tool declaration. Nobody recorded an issuer. What that session said still counts for it, on
/// every way out, and for nobody else sending the same words.
pub(super) async fn codex_sealed_argument_stays_known_to_its_session_without_the_label() {
    use gateway_proto::wire::openai_responses::codex_ciphertext_claim;
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    for (way, protocol) in [
        ("responses", Some("openai_responses")),
        ("chat", Some("openai")),
        ("codex", None),
    ] {
        for marker in ["label", "declaration"] {
            let tag = format!("unlabelled-{way}-{marker}");
            let rig = SealedRig::new(
                &tag,
                None,
                |cfg| {
                    // The first turn names its account by pool; weights differ between node types.
                    let mut first = cfg["pools"][0].clone();
                    first["id"] = json!("pool-a");
                    first["members"].as_array_mut().unwrap().truncate(1);
                    cfg["pools"].as_array_mut().unwrap().push(first);
                    cfg["pools"][0]["id"] = json!("both");
                    let Some(protocol) = protocol else { return };
                    cfg["nodes"][1]["protocol"] = json!(protocol);
                    for node in ["/nodes/1", "/pools/0/members/1", "/pools/1/members/0"] {
                        let node = cfg.pointer_mut(node).unwrap();
                        node["node_key"] = json!(format!("api_endpoint:{tag}-b"));
                        node["node_type"] = json!("api_endpoint");
                    }
                },
                vec![],
            )
            .await;
            let key = |id: &str, pool: &str| ApiKeyAuthRecord {
                id: format!("ak-{tag}-{id}").into(),
                allowed_pool_ids: vec![pool.into()],
                ..rig.key()
            };
            let (_, blob, mut bare) = sealed_histories(&tag).remove(0);
            let mut marked = bare.clone();
            bare[0]
                .as_object_mut()
                .unwrap()
                .remove("encrypted_function_args");
            if marker == "declaration" {
                marked = bare.clone();
                marked.insert(
                    0,
                    json!({"type": "additional_tools", "role": "developer",
                    "tools": [{"type": "namespace", "name": "collaboration", "tools": [
                        {"type": "function", "name": "send_message", "parameters": {
                            "type": "object", "properties": {"target": {"type": "string"},
                                "message": {"type": "string", "encrypted": true}}}}]}]}),
                );
            }
            let tied_to_a =
                || codex_ciphertext_claim(&blob) == Some(format!("acct-{tag}-a").into());
            let mut check = |step: &str, got: (u16, String), status, a: usize, b: usize| {
                let sent = rig.a.got(&blob) == (a, a) && rig.b.got(&blob) == (b, b);
                let refused = status != 400 || is_sealed_refusal(&got);
                let ok = got.0 == status && sent && refused && tied_to_a();
                faults.check(&rig, step, ok, &got);
            };
            let first = key("one", "pool-a");
            check("marked", rig.send(&first, "s", &marked).await, 200, 1, 0);
            let owner = key("one", "both");
            // The key is moved to a pool without that account.
            let moved = key("one", "pool-b");
            for turn in ["moved", "moved again"] {
                check(turn, rig.send(&moved, "s", &bare).await, 400, 1, 0);
            }
            // Nor does calling it plain afterwards undo what was said.
            let mut plain = bare.clone();
            plain[0]["encrypted_function_args"] = json!([]);
            check(
                "called plain",
                rig.send(&moved, "s", &plain).await,
                400,
                1,
                0,
            );
            check("own account", rig.send(&owner, "s", &bare).await, 200, 2, 0);
            // The limited account's own answer, not another account.
            rig.a.answers(429);
            check("limited", rig.send(&owner, "s", &bare).await, 429, 3, 0);
            rig.a.answers(200);
            rig.clock.advance_ms(3_600_000);
            check("back", rig.send(&owner, "s", &bare).await, 200, 4, 0);
            // The same words of another session and of another key are just words.
            check(
                "other session",
                rig.send(&moved, "t", &bare).await,
                200,
                4,
                1,
            );
            let stranger = key("two", "pool-b");
            check(
                "other key",
                rig.send(&stranger, "s", &bare).await,
                200,
                4,
                2,
            );
            check("still there", rig.send(&owner, "s", &bare).await, 200, 5, 2);
        }
    }
    faults.none();
}

/// Waiting for a busy home account in `wait_single_node_queue` (`SessionHitAfterWait`) must not
/// flip the sticky binding to `stood_in = true`; otherwise subsequent turns carrying unrecorded
/// `inseparable_ciphertext` on the exact same account are falsely refused with HTTP 400.
pub(super) async fn codex_sealed_history_survives_single_node_queue_wait_on_home_account() {
    use serde_json::json;
    let mut faults = SealedFaults(Vec::new());
    for policy in ["wait_then_spill", "strict"] {
        for (kind, blob, history) in sealed_histories(&format!("qwait-{policy}")) {
            let tag = format!("qwait-{policy}-{}", kind.replace(' ', "-"));
            let rig = SealedRig::new(
                &tag,
                None,
                |cfg| {
                    cfg["nodes"][0]["capacity"] = json!({"max_concurrency": 1});
                    cfg["pools"][0]["session_overflow_policy"] = json!(policy);
                    cfg["pools"][0]["session_busy_wait_ms"] = json!(5_000);
                },
                vec![],
            )
            .await;
            let key = rig.key();

            // Turn 1: bind session `s` to home account `a` (include an assistant turn so it is
            // not classified as an ephemeral side-call, which skips sticky binding).
            let said = json!({"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "hi"}]});
            let got = rig.send(&key, "s", std::slice::from_ref(&said)).await;
            let bound_after_t1 = rig
                .engine
                .query_sticky(&Default::default())
                .bindings
                .iter()
                .any(|b| b.node_key == format!("codex_vm:{tag}-a") && !b.stood_in);
            faults.check(
                &rig,
                "turn 1 bind",
                got.0 == 200 && rig.a.got("") == (1, 1) && bound_after_t1,
                &got,
            );

            // Turn 2: `blocker` fills `a`'s single concurrency slot while `s` waits on `a`
            // and wakes via `SessionHitAfterWait`.
            let key_a_only = ApiKeyAuthRecord {
                allowed_vms: vec![format!("{tag}-a").into()],
                ..key.clone()
            };
            rig.a.answers(0);
            let blocker = rig.send(&key_a_only, "blocker", &[]);
            let queued_turn = async {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while rig.a.got("").0 < 2 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "{tag}: blocker never reached a (a={:?}, b={:?})",
                        rig.a.got(""),
                        rig.b.got("")
                    );
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let t2 = rig.send(&key, "s", std::slice::from_ref(&said));
                let wake = async {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    rig.a.answers(200);
                };
                let (got, ()) = tokio::join!(t2, wake);
                got
            };
            let (blk_got, got2) = tokio::join!(blocker, queued_turn);
            faults.check(&rig, "blocker", blk_got.0 == 200, &blk_got);
            faults.check(
                &rig,
                "turn 2 after wait",
                got2.0 == 200 && rig.a.got("").0 == 3 && rig.b.got("") == (0, 0),
                &got2,
            );

            // Turn 3: `s` sends unrecorded `inseparable_ciphertext` on the same home account `a`.
            let got3 = rig.send(&key, "s", &history).await;
            let ok3 = got3.0 == 200 && rig.a.got(&blob) == (4, 1) && rig.b.got("") == (0, 0);
            faults.check(&rig, "turn 3 sealed on home", ok3, &got3);
        }
    }
    faults.none();
}
