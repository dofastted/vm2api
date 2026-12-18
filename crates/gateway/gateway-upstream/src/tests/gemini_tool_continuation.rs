use super::*;

#[tokio::test]
async fn gemini_tool_continuation_folds_local_drains_across_all_4_protocols_and_3_meta_shapes() {
    #[derive(Clone)]
    struct MockGemReply {
        headers: Vec<(&'static str, String)>,
        sse_body: String,
    }

    #[derive(Debug)]
    struct CapturedGemReq {
        conv_header: Option<String>,
        ephemeral_header: Option<String>,
        envelope_conv_id: Option<String>,
    }

    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<MockGemReply>::new()));
    let captured = Arc::new(Mutex::new(Vec::<CapturedGemReq>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_scripted = Arc::clone(&scripted);
    let srv_captured = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let scripted = Arc::clone(&srv_scripted);
            let captured = Arc::clone(&srv_captured);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let scripted = Arc::clone(&scripted);
                    let captured = Arc::clone(&captured);
                    async move {
                        let conv_header = req
                            .headers()
                            .get("x-craggemini-conversation-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let ephemeral_header = req
                            .headers()
                            .get("x-craggemini-session-ephemeral")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let envelope_conv_id =
                            serde_json::from_slice::<serde_json::Value>(&body_bytes)
                                .ok()
                                .and_then(|v| {
                                    v.get("conversation_id")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                });
                        captured.lock().unwrap().push(CapturedGemReq {
                            conv_header,
                            ephemeral_header,
                            envelope_conv_id,
                        });

                        let reply = scripted
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("missing scripted Gemini mock reply");
                        let mut builder = Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream");
                        for (k, v) in reply.headers {
                            builder = builder.header(k, v);
                        }
                        Ok::<_, Infallible>(
                            builder
                                .body(http_body_util::Full::new(Bytes::from(reply.sse_body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let make_gem_node = |id: &'static str, weight: u16| BackendNodeConfig {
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
    };
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-cont"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![make_gem_node("gem-a", 10)],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-a"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-a"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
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

    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "gem-a".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-a"),
            node_key: CompactString::const_new("gemini_env:gem-a"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-a")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let auth_store = Arc::new(MockAuthStore::default());
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::clone(&auth_store) as Arc<dyn AuthStore>,
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            stream_channel_capacity: 16,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );

    let gem_api_key = || ApiKeyAuthRecord {
        id: CompactString::const_new("ak_gem_cont"),
        owner_id: Some(CompactString::const_new("user_1")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        quota_requests: 100,
        rate_multiplier: 1.0,
        ..Default::default()
    };

    // --- 1. Anthropic stream: Turn 1 (parent) -> Turn 2 (header drain) -> Turn 3 (chained craggeminiMeta drain) -> Turn 4 (final normal answer) ---
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a1\",\"name\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":120,\"candidatesTokenCount\":30,\"totalTokenCount\":150},\"modelVersion\":\"gemini-3-pro\"}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":true,\"usage\":{\"input_tokens\":120,\"output_tokens\":30}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![(
            "x-kin-provider-result",
            r#"{"conversation_id":"conv_anth_1","awaiting_tool_results":true,"local_tool_drain":true}"#.to_owned(),
        )],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a2\",\"name\":\"run_cmd\",\"args\":{\"cmd\":\"ls\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a3\",\"name\":\"write_file\",\"args\":{\"path\":\"b.rs\"}}}]},\"finishReason\":\"STOP\"}]},\"craggeminiMeta\":{\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":200,\"candidatesTokenCount\":40,\"totalTokenCount\":240},\"modelVersion\":\"gemini-3-pro\"}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_anth_1\",\"awaiting_tool_results\":false}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });

    let anth_tools = serde_json::json!([
        {"name": "read_file", "input_schema": {"type": "object"}},
        {"name": "run_cmd", "input_schema": {"type": "object"}},
        {"name": "write_file", "input_schema": {"type": "object"}}
    ]);
    // Turn 1
    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-anth-1"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "max_tokens": 128,
                    "tools": anth_tools,
                    "messages": [{"role": "user", "content": "Inspect project"}]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s1) = out1 else {
        panic!("expected stream");
    };
    assert!(s1.headers.get("x-vm2api-local-tool-drain").is_none());
    let _ = collect_rx_bytes(s1.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
    assert_eq!(log_sink.attempts.lock().unwrap().len(), 1);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
    assert_eq!(log_sink.merges.lock().unwrap().len(), 0);

    // Turn 2 (header-based local_tool_drain, stateless caller)
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-anth-2"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "max_tokens": 128,
                    "tools": anth_tools,
                    "messages": [
                        {"role": "user", "content": "Inspect project"},
                        {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a1", "name": "read_file", "input": {"path": "a.rs"}}]},
                        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a1", "content": "ok"}]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s2) = out2 else {
        panic!("expected stream");
    };
    assert_eq!(
        s2.headers
            .get("x-vm2api-local-tool-drain")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let _ = collect_rx_bytes(s2.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    {
        let caps = captured.lock().unwrap();
        assert_eq!(caps[1].conv_header.as_deref(), Some("conv_anth_1"));
        assert_eq!(caps[1].envelope_conv_id.as_deref(), Some("conv_anth_1"));
        assert!(caps[1].ephemeral_header.is_none());
    }
    assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
    assert_eq!(log_sink.attempts.lock().unwrap().len(), 1);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
    assert!(log_sink.inflight.lock().unwrap().is_empty());
    {
        let merges = log_sink.merges.lock().unwrap();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0].0, "req-anth-1");
        assert_eq!(merges[0].2.request_id, "req-anth-2");
        assert_eq!(merges[0].2.conversation_id.as_deref(), Some("conv_anth_1"));
        assert_eq!(merges[0].2.tools, vec!["run_cmd".to_owned()]);
    }

    // Turn 3 (chained craggeminiMeta drain MUST fold into root parent `req-anth-1`)
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-anth-3"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "max_tokens": 128,
                    "tools": anth_tools,
                    "messages": [
                        {"role": "user", "content": "Inspect project"},
                        {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a2", "name": "run_cmd", "input": {"cmd": "ls"}}]},
                        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a2", "content": "a.rs"}]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s3) = out3 else {
        panic!("expected stream");
    };
    assert_eq!(
        s3.headers
            .get("x-vm2api-local-tool-drain")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let _ = collect_rx_bytes(s3.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
    {
        let merges = log_sink.merges.lock().unwrap();
        assert_eq!(merges.len(), 2);
        assert_eq!(merges[1].0, "req-anth-1");
        assert_eq!(merges[1].2.request_id, "req-anth-3");
        assert_eq!(merges[1].2.tools, vec!["write_file".to_owned()]);
    }

    // Turn 4 (final normal answer logs normally & clears continuation)
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-anth-4"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "max_tokens": 128,
                    "tools": anth_tools,
                    "messages": [
                        {"role": "user", "content": "Inspect project"},
                        {"role": "assistant", "content": [{"type": "tool_use", "id": "call_a3", "name": "write_file", "input": {"path": "b.rs"}}]},
                        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a3", "content": "written"}]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s4) = out4 else {
        panic!("expected stream");
    };
    let _ = collect_rx_bytes(s4.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 2);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 2);
    assert!(
        runner
            .gemini_tool_continuations()
            .resolve_by_conv_id("conv_anth_1")
            .is_none()
    );

    // --- 2. OpenAI Chat (stream: false, non-streaming drain via SSE kin_provider_result) ---
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_c1\",\"name\":\"get_weather\",\"args\":{\"city\":\"NYC\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":50,\"candidatesTokenCount\":15}}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_chat_1\",\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_c2\",\"name\":\"get_time\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_chat_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    let chat_tools = serde_json::json!([
        {"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}},
        {"type": "function", "function": {"name": "get_time", "parameters": {"type": "object"}}}
    ]);
    let chat1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-chat-1"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": false,
                    "tools": chat_tools,
                    "messages": [{"role": "user", "content": "weather?"}]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    assert!(matches!(chat1, UnifiedExecutionOutcome::Immediate(_)));
    let chat2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-chat-2"),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": false,
                    "tools": chat_tools,
                    "messages": [
                        {"role": "user", "content": "weather?"},
                        {"role": "assistant", "tool_calls": [{"id": "call_c1", "type": "function", "function": {"name": "get_weather", "arguments": "{}"}}]},
                        {"role": "tool", "tool_call_id": "call_c1", "content": "sunny"}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(chat2_resp) = chat2 else {
        panic!("expected immediate response");
    };
    assert_eq!(
        chat2_resp
            .headers
            .get("x-vm2api-local-tool-drain")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(log_sink.usage.lock().unwrap().len(), 3);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 3);
    {
        let merges = log_sink.merges.lock().unwrap();
        assert_eq!(merges.len(), 3);
        assert_eq!(merges[2].0, "req-chat-1");
        assert_eq!(merges[2].2.request_id, "req-chat-2");
        assert_eq!(merges[2].2.tools, vec!["get_time".to_owned()]);
    }

    // --- 3. OpenAI Responses (stream: true, function_call_output drain) ---
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_r1\",\"name\":\"search_docs\",\"args\":{\"q\":\"rust\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":60,\"candidatesTokenCount\":12}}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_resp_1\",\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![(
            "x-kin-provider-result",
            r#"{"conversation_id":"conv_resp_1","awaiting_tool_results":true,"local_tool_drain":true}"#.to_owned(),
        )],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_r2\",\"name\":\"fetch_doc\",\"args\":{\"id\":1}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    let resp_tools = serde_json::json!([
        {"type": "function", "name": "search_docs", "parameters": {"type": "object"}},
        {"type": "function", "name": "fetch_doc", "parameters": {"type": "object"}}
    ]);
    let r1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-resp-1"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "tools": resp_tools,
                    "input": [{"role": "user", "content": "find docs"}]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(rs1) = r1 else {
        panic!("expected stream");
    };
    let _ = collect_rx_bytes(rs1.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let r2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-resp-2"),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gemini-3-pro",
                    "stream": true,
                    "tools": resp_tools,
                    "input": [
                        {"role": "user", "content": "find docs"},
                        {"type": "function_call", "call_id": "call_r1", "name": "search_docs", "arguments": "{\"q\":\"rust\"}"},
                        {"type": "function_call_output", "call_id": "call_r1", "output": "hit"}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(rs2) = r2 else {
        panic!("expected stream");
    };
    assert_eq!(
        rs2.headers
            .get("x-vm2api-local-tool-drain")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let _ = collect_rx_bytes(rs2.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 4);
    {
        let merges = log_sink.merges.lock().unwrap();
        assert_eq!(merges.len(), 4);
        assert_eq!(merges[3].0, "req-resp-1");
        assert_eq!(merges[3].2.request_id, "req-resp-2");
        assert_eq!(merges[3].2.tools, vec!["fetch_doc".to_owned()]);
    }

    // --- 4. Gemini native (functionResponse WITHOUT explicit `id` -> `by_conv_id` fallback) ---
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"args\":{\"k\":\"v\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":70,\"candidatesTokenCount\":10}}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    scripted.lock().unwrap().push_back(MockGemReply {
        headers: vec![],
        sse_body: concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"lookup_next\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    });
    let mut gem_hdrs = HeaderMap::new();
    gem_hdrs.insert("x-session-id", HeaderValue::from_static("sess-gem-conv-1"));
    let g1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-gem-1"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
            headers: gem_hdrs.clone(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "tools": [{"functionDeclarations": [
                        {"name": "lookup", "parameters": {"type": "object"}},
                        {"name": "lookup_next", "parameters": {"type": "object"}}
                    ]}],
                    "contents": [{"role": "user", "parts": [{"text": "lookup key"}]}]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(gs1) = g1 else {
        panic!("expected stream");
    };
    let _ = collect_rx_bytes(gs1.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let g2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-gem-2"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse".to_owned(),
            headers: gem_hdrs,
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "tools": [{"functionDeclarations": [
                        {"name": "lookup", "parameters": {"type": "object"}},
                        {"name": "lookup_next", "parameters": {"type": "object"}}
                    ]}],
                    "contents": [
                        {"role": "user", "parts": [{"text": "lookup key"}]},
                        {"role": "model", "parts": [{"functionCall": {"name": "lookup", "args": {"k": "v"}}}]},
                        {"role": "user", "parts": [{"functionResponse": {"name": "lookup", "response": {"result": "42"}}}]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: gem_api_key(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(gs2) = g2 else {
        panic!("expected stream");
    };
    let _ = collect_rx_bytes(gs2.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 5);
    {
        let merges = log_sink.merges.lock().unwrap();
        assert_eq!(merges.len(), 5);
        assert_eq!(merges[4].0, "req-gem-1");
        assert_eq!(merges[4].2.request_id, "req-gem-2");
        assert_eq!(merges[4].2.tools, vec!["lookup_next".to_owned()]);
    }

    server.abort();
}

#[tokio::test]
async fn gemini_tool_continuation_negative_guards_never_false_fold() {
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_scripted = Arc::clone(&scripted);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let scripted = Arc::clone(&srv_scripted);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let scripted = Arc::clone(&scripted);
                    async move {
                        let body = scripted.lock().unwrap().pop_front().unwrap();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-neg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-neg"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-neg"),
                provider: Provider::Google,
                protocol: None,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-neg"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-neg"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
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
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "gem-neg".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-neg"),
            node_key: CompactString::const_new("gemini_env:gem-neg"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-neg")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let log_sink = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::clone(&log_sink) as Arc<dyn LogSink>,
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&fleet_arc),
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_neg"),
        owner_id: Some(CompactString::const_new("user_1")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };

    let seed_binding = |call_id: &str, acct: &str| {
        runner.gemini_tool_continuations().record(
            acct,
            "conv_neg_1",
            Some("sess_neg"),
            "req-parent-neg",
            &[gateway_platform::gemini_native::GeminiObservedToolCall {
                call_id: call_id.to_owned(),
                raw_call_id: Some(call_id.to_owned()),
                name: "read_file".to_owned(),
            }],
            &[],
        );
    };
    let run_tool_result_turn = |req_id: &'static str, call_id: &'static str| {
        let runner = &runner;
        let api_key = api_key.clone();
        async move {
            let body = serde_json::json!({
                "model": "gemini-3-pro",
                "stream": false,
                "max_tokens": 128,
                "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": [{"type": "tool_use", "id": call_id, "name": "read_file", "input": {}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": "ok"}]}
                ]
            });
            runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::const_new(req_id),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                    api_key,
                    client_ip: None,
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap()
        }
    };

    // 1. Non-zero tokens -> MUST NOT fold
    seed_binding("call_neg_tok", "gem-neg");
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_1\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let _ = run_tool_result_turn("req-neg-tok", "call_neg_tok").await;

    // 2. Native `modelVersion` WITHOUT explicit `local_tool_drain: true` (#2435) -> MUST NOT fold
    seed_binding("call_neg_mv", "gem-neg");
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"modelVersion\":\"gemini-3-pro-preview\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_2\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let _ = run_tool_result_turn("req-neg-mv", "call_neg_mv").await;

    // 3. Account mismatch (`other-acct` vs `gem-neg`) -> MUST NOT fold
    seed_binding("call_neg_acct", "other-acct");
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_3\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let _ = run_tool_result_turn("req-neg-acct", "call_neg_acct").await;

    // 4. `awaiting_tool_results: false` -> MUST NOT fold
    seed_binding("call_neg_await", "gem-neg");
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_next_4\",\"name\":\"read_file\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":false,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let _ = run_tool_result_turn("req-neg-await", "call_neg_await").await;

    // 5. No tool calls emitted -> MUST NOT fold
    seed_binding("call_neg_notool", "gem-neg");
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"plain text\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"conversation_id\":\"conv_neg_1\",\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let _ = run_tool_result_turn("req-neg-notool", "call_neg_notool").await;

    assert_eq!(
        log_sink.merges.lock().unwrap().len(),
        0,
        "none of the 5 negative counterexamples may fold into parent"
    );
    assert_eq!(
        log_sink.usage.lock().unwrap().len(),
        5,
        "all 5 negative counterexamples must emit standalone usage_logs rows"
    );

    server.abort();
}

#[tokio::test]
async fn gemini_idless_multi_tool_continuation_restores_upstream_call_ids_end_to_end() {
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let captured_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_scripted = Arc::clone(&scripted);
    let srv_captured = Arc::clone(&captured_bodies);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let scripted = Arc::clone(&srv_scripted);
            let captured = Arc::clone(&srv_captured);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let scripted = Arc::clone(&scripted);
                    let captured = Arc::clone(&captured);
                    async move {
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        captured.lock().unwrap().push(req_json);
                        let body = scripted.lock().unwrap().pop_front().unwrap();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-idless"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-idless"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-idless"),
                provider: Provider::Google,
                protocol: None,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-idless"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-idless"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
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
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "gem-idless".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-idless"),
            node_key: CompactString::const_new("gemini_env:gem-idless"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-idless")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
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
            delivery_mode: SseMode::Realtime,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_idless"),
        owner_id: Some(CompactString::const_new("user_idless")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let tools_json = serde_json::json!([{
        "functionDeclarations": [
            {"name": "Read", "parameters": {"type": "object"}},
            {"name": "Glob", "parameters": {"type": "object"}},
            {"name": "Bash", "parameters": {"type": "object"}}
        ]
    }]);
    let make_headers = || {
        let mut h = HeaderMap::new();
        h.insert("user-agent", HeaderValue::from_static("Go-http-client/1.1"));
        h
    };

    // Turn 1: initial user prompt -> CRAGGemini emits 2 parallel functionCalls (`Read`, `Glob`).
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
            "{\"functionCall\":{\"id\":\"call_1092aadf21cd4e9491fb8cbc421d553b\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"a.rs\"}}},",
            "{\"functionCall\":{\"id\":\"call_4cfdd45d577946c6863f9a8f487d6494\",\"name\":\"mcp__ext__Glob\",\"args\":{\"pattern\":\"*.rs\"}}}",
            "]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let t1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-idless-1"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
            headers: make_headers(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "tools": tools_json,
                    "contents": [
                        {"role": "user", "parts": [{"text": "inspect repository files"}]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s1) = t1 else {
        panic!("expected stream for turn 1");
    };
    let _ = collect_rx_bytes(s1.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Turn 2: New API Go client omits BOTH `functionCall.id` and `functionResponse.id` AND
    // returns results in REVERSED order (`Glob`, `Read`). CRAGGemini then emits 3x `Read` + 1x `Bash`.
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
            "{\"functionCall\":{\"id\":\"call_r1_111111111111111111111111111111\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"1.rs\"}}},",
            "{\"functionCall\":{\"id\":\"call_r2_222222222222222222222222222222\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"2.rs\"}}},",
            "{\"functionCall\":{\"id\":\"call_r3_333333333333333333333333333333\",\"name\":\"mcp__ext__Read\",\"args\":{\"path\":\"3.rs\"}}},",
            "{\"functionCall\":{\"id\":\"call_b1_444444444444444444444444444444\",\"name\":\"mcp__ext__Bash\",\"args\":{\"cmd\":\"ls\"}}}",
            "]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let t2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-idless-2"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
            headers: make_headers(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "tools": tools_json,
                    "contents": [
                        {"role": "user", "parts": [{"text": "inspect repository files"}]},
                        {"role": "model", "parts": [
                            {"functionCall": {"name": "Read", "args": {"path": "a.rs"}}},
                            {"functionCall": {"name": "Glob", "args": {"pattern": "*.rs"}}}
                        ]},
                        {"role": "user", "parts": [
                            {"functionResponse": {"name": "Glob", "response": {"result": "a.rs,b.rs"}}},
                            {"functionResponse": {"name": "Read", "response": {"result": "fn main(){}"}}}
                        ]}
                    ]
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s2) = t2 else {
        panic!("expected stream for turn 2");
    };
    let _ = collect_rx_bytes(s2.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Turn 3: Multi-turn history with duplicate same-name batch (3x `Read` + 1x `Bash`)
    // returned reordered (`Bash`, `Read`, `Read`, `Read`), all id-less.
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":false}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let t3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-idless-3"),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                    .to_owned(),
            },
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
            headers: make_headers(),
            raw_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "tools": tools_json,
                    "contents": [
                        {"role": "user", "parts": [{"text": "inspect repository files"}]},
                        {"role": "model", "parts": [
                            {"functionCall": {"name": "Read", "args": {"path": "a.rs"}}},
                            {"functionCall": {"name": "Glob", "args": {"pattern": "*.rs"}}}
                        ]},
                        {"role": "user", "parts": [
                            {"functionResponse": {"name": "Glob", "response": {"result": "a.rs,b.rs"}}},
                            {"functionResponse": {"name": "Read", "response": {"result": "fn main(){}"}}}
                        ]},
                        {"role": "model", "parts": [
                            {"functionCall": {"name": "Read", "args": {"path": "1.rs"}}},
                            {"functionCall": {"name": "Read", "args": {"path": "2.rs"}}},
                            {"functionCall": {"name": "Read", "args": {"path": "3.rs"}}},
                            {"functionCall": {"name": "Bash", "args": {"cmd": "ls"}}}
                        ]},
                        {"role": "user", "parts": [
                            {"functionResponse": {"name": "Bash", "response": {"result": "1.rs 2.rs 3.rs"}}},
                            {"functionResponse": {"name": "Read", "response": {"result": "content-1"}}},
                            {"functionResponse": {"name": "Read", "response": {"result": "content-2"}}},
                            {"functionResponse": {"name": "Read", "response": {"result": "content-3"}}}
                        ]}
                    ]
                }))
                .unwrap(),
            ),
            api_key,
            client_ip: None,
            device_id: None,
            enabled_platforms: EnabledTargetPlatforms::all(),
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s3) = t3 else {
        panic!("expected stream for turn 3");
    };
    let _ = collect_rx_bytes(s3.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;

    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);

    fn extract_contents(v: &serde_json::Value) -> &[serde_json::Value] {
        v.get("body")
            .unwrap_or(v)
            .get("contents")
            .and_then(serde_json::Value::as_array)
            .expect("captured CRAGGemini request must carry contents array")
    }

    // Verify Turn 2 outbound restored exact upstream IDs onto reversed `Glob`, `Read` results.
    let t2_contents = extract_contents(&bodies[1]);
    let t2_model_parts = t2_contents[1]["parts"].as_array().unwrap();
    assert_eq!(
        t2_model_parts[0]["functionCall"]["id"].as_str(),
        Some("call_1092aadf21cd4e9491fb8cbc421d553b")
    );
    assert_eq!(
        t2_model_parts[1]["functionCall"]["id"].as_str(),
        Some("call_4cfdd45d577946c6863f9a8f487d6494")
    );
    let t2_user_parts = t2_contents[2]["parts"].as_array().unwrap();
    assert_eq!(
        t2_user_parts[0]["functionResponse"]["id"].as_str(),
        Some("call_4cfdd45d577946c6863f9a8f487d6494")
    );
    assert_eq!(
        t2_user_parts[1]["functionResponse"]["id"].as_str(),
        Some("call_1092aadf21cd4e9491fb8cbc421d553b")
    );

    // Verify Turn 3 outbound left Turn 1 history untouched (no id) and restored Turn 2's
    // duplicate same-name batch `[3x Read + 1x Bash]` accurately across reordered responses.
    let t3_contents = extract_contents(&bodies[2]);
    let t3_old_model = t3_contents[1]["parts"].as_array().unwrap();
    assert!(t3_old_model[0]["functionCall"].get("id").is_none());
    assert!(t3_old_model[1]["functionCall"].get("id").is_none());

    let t3_last_model = t3_contents[3]["parts"].as_array().unwrap();
    let restored_fc_ids: Vec<Option<&str>> = t3_last_model
        .iter()
        .map(|p| {
            p["functionCall"]
                .get("id")
                .and_then(serde_json::Value::as_str)
        })
        .collect();
    assert_eq!(
        restored_fc_ids,
        vec![
            Some("call_r1_111111111111111111111111111111"),
            Some("call_r2_222222222222222222222222222222"),
            Some("call_r3_333333333333333333333333333333"),
            Some("call_b1_444444444444444444444444444444"),
        ]
    );
    let t3_last_user = t3_contents[4]["parts"].as_array().unwrap();
    let restored_fr_ids: Vec<Option<&str>> = t3_last_user
        .iter()
        .map(|p| {
            p["functionResponse"]
                .get("id")
                .and_then(serde_json::Value::as_str)
        })
        .collect();
    assert_eq!(
        restored_fr_ids,
        vec![
            Some("call_b1_444444444444444444444444444444"),
            Some("call_r1_111111111111111111111111111111"),
            Some("call_r2_222222222222222222222222222222"),
            Some("call_r3_333333333333333333333333333333"),
        ]
    );

    server.abort();
}

#[tokio::test]
async fn gemini_idless_continuation_call_id_restore_negative_guards() {
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let captured_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_scripted = Arc::clone(&scripted);
    let srv_captured = Arc::clone(&captured_bodies);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let scripted = Arc::clone(&srv_scripted);
            let captured = Arc::clone(&srv_captured);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let scripted = Arc::clone(&scripted);
                    let captured = Arc::clone(&captured);
                    async move {
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        captured.lock().unwrap().push(req_json);
                        let body = scripted.lock().unwrap().pop_front().unwrap();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-idless-neg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-idless-neg"),
                provider: Provider::Google,
                protocol: None,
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
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-idless-neg"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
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
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        "gem-idless-neg".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-idless-neg"),
            node_key: CompactString::const_new("gemini_env:gem-idless-neg"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-idless-neg")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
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
            delivery_mode: SseMode::Realtime,
            max_accounts_per_request: 1,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_idless_neg"),
        owner_id: Some(CompactString::const_new("user_idless_neg")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let tools_json = serde_json::json!([{
        "functionDeclarations": [
            {"name": "Read", "parameters": {"type": "object"}},
            {"name": "Glob", "parameters": {"type": "object"}},
            {"name": "Write", "parameters": {"type": "object"}}
        ]
    }]);

    let run_case = |req_id: &'static str, contents: serde_json::Value| {
        let runner = &runner;
        let engine = &engine;
        let scripted = &scripted;
        let api_key = api_key.clone();
        let tools_json = tools_json.clone();
        async move {
            // Seed Turn 1 via real `execute_unified` so `by_conv_id` holds exact pending `[Read, Glob]`.
            scripted.lock().unwrap().push_back(
                concat!(
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                    "{\"functionCall\":{\"id\":\"call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"name\":\"mcp__ext__Read\",\"args\":{}}},",
                    "{\"functionCall\":{\"id\":\"call_p2_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"name\":\"mcp__ext__Glob\",\"args\":{}}}",
                    "]},\"finishReason\":\"STOP\"}]}\n\n",
                    "event: kin_provider_result\n",
                    "data: {\"awaiting_tool_results\":true}\n\n",
                    "data: [DONE]\n\n"
                )
                .to_owned(),
            );
            let seed_out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("{req_id}-seed")),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query:
                            "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                                .to_owned(),
                    },
                    method: "POST".to_owned(),
                    path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(
                        serde_json::to_vec(&serde_json::json!({
                            "tools": tools_json,
                            "contents": [{"role": "user", "parts": [{"text": req_id}]}]
                        }))
                        .unwrap(),
                    ),
                    api_key: api_key.clone(),
                    client_ip: None,
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap();
            if let UnifiedExecutionOutcome::Stream(s) = seed_out {
                let _ = collect_rx_bytes(s.body_rx).await;
            }
            wait_until_zero_leases(engine, 500).await;
            tokio::time::sleep(Duration::from_millis(15)).await;

            scripted.lock().unwrap().push_back(
                concat!(
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                    "event: kin_provider_result\n",
                    "data: {\"awaiting_tool_results\":false}\n\n",
                    "data: [DONE]\n\n"
                )
                .to_owned(),
            );
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::const_new(req_id),
                    endpoint_kind: InboundEndpointKind::Gemini {
                        path_and_query:
                            "/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
                                .to_owned(),
                    },
                    method: "POST".to_owned(),
                    path: "/v1beta/models/gemini-4-carbon:streamGenerateContent".to_owned(),
                    headers: HeaderMap::new(),
                    raw_body: Bytes::from(
                        serde_json::to_vec(&serde_json::json!({
                            "tools": tools_json,
                            "contents": contents
                        }))
                        .unwrap(),
                    ),
                    api_key,
                    client_ip: None,
                    device_id: None,
                    enabled_platforms: EnabledTargetPlatforms::all(),
                })
                .await
                .unwrap();
            if let UnifiedExecutionOutcome::Stream(s) = out {
                let _ = collect_rx_bytes(s.body_rx).await;
            }
            wait_until_zero_leases(engine, 500).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };

    // Counterexample 1: partial-ID malformed batch (`id` present on one result, omitted on the other)
    run_case(
        "neg-partial-id",
        serde_json::json!([
            {"role": "user", "parts": [{"text": "neg-partial-id"}]},
            {"role": "model", "parts": [
                {"functionCall": {"id": "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "name": "Read", "args": {}}},
                {"functionCall": {"name": "Glob", "args": {}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"id": "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "name": "Read", "response": {"result": "a"}}},
                {"functionResponse": {"name": "Glob", "response": {"result": "b"}}}
            ]}
        ]),
    )
    .await;

    // Counterexample 2: incomplete batch (only 1 functionResponse for 2 pending tools;
    // `flush_unpaired_calls` synthesizes the 2nd ToolResult, raw count guard must reject restore)
    run_case(
        "neg-incomplete",
        serde_json::json!([
            {"role": "user", "parts": [{"text": "neg-incomplete"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "Read", "args": {}}},
                {"functionCall": {"name": "Glob", "args": {}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "Read", "response": {"result": "only-one"}}}
            ]}
        ]),
    )
    .await;

    // Counterexample 3: mismatched tool name (`Write` instead of `Glob`)
    run_case(
        "neg-wrong-name",
        serde_json::json!([
            {"role": "user", "parts": [{"text": "neg-wrong-name"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "Read", "args": {}}},
                {"functionCall": {"name": "Write", "args": {}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "Read", "response": {"result": "a"}}},
                {"functionResponse": {"name": "Write", "response": {"result": "b"}}}
            ]}
        ]),
    )
    .await;

    // Counterexample 4: explicit distinct IDs already provided -> never overwritten
    run_case(
        "neg-explicit-ids",
        serde_json::json!([
            {"role": "user", "parts": [{"text": "neg-explicit-ids"}]},
            {"role": "model", "parts": [
                {"functionCall": {"id": "call_custom_11111111", "name": "Read", "args": {}}},
                {"functionCall": {"id": "call_custom_22222222", "name": "Glob", "args": {}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"id": "call_custom_11111111", "name": "Read", "response": {"result": "a"}}},
                {"functionResponse": {"id": "call_custom_22222222", "name": "Glob", "response": {"result": "b"}}}
            ]}
        ]),
    )
    .await;

    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 8);

    fn extract_contents(v: &serde_json::Value) -> &[serde_json::Value] {
        v.get("body")
            .unwrap_or(v)
            .get("contents")
            .and_then(serde_json::Value::as_array)
            .expect("captured CRAGGemini request must carry contents array")
    }

    // 1. Partial-ID: 2nd functionResponse MUST stay without `call_p2_*`
    let b1_user = extract_contents(&bodies[1])[2]["parts"].as_array().unwrap();
    assert!(
        b1_user[1]["functionResponse"].get("id").is_none(),
        "partial-ID batch must never synthesize/restore missing second id: {b1_user:?}"
    );

    // 2. Incomplete batch: NEITHER functionResponse may receive pending `call_p1_*` / `call_p2_*`
    let b2_user = extract_contents(&bodies[3])[2]["parts"].as_array().unwrap();
    for p in b2_user {
        assert!(
            p["functionResponse"].get("id").is_none(),
            "incomplete batch must not restore pending call_ids: {b2_user:?}"
        );
    }

    // 3. Mismatched tool name: NEITHER functionResponse may receive pending `call_p1_*` / `call_p2_*`
    let b3_user = extract_contents(&bodies[5])[2]["parts"].as_array().unwrap();
    for p in b3_user {
        assert!(
            p["functionResponse"].get("id").is_none(),
            "mismatched tool name batch must not restore pending call_ids: {b3_user:?}"
        );
    }

    // 4. Explicit IDs: must NOT be overwritten with `call_p1_*` / `call_p2_*`
    let b4_user = extract_contents(&bodies[7])[2]["parts"].as_array().unwrap();
    for p in b4_user {
        let id = p["functionResponse"]["id"].as_str().unwrap_or("");
        assert!(
            !id.is_empty()
                && id != "call_p1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                && id != "call_p2_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "explicit IDs must not be overwritten with pending call_ids: {b4_user:?}"
        );
    }

    server.abort();
}
