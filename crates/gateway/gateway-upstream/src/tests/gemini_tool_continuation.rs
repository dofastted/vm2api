use super::*;

pub(super) async fn gemini_tool_continuation_folds_local_drains_across_all_4_protocols_and_3_meta_shapes()
 {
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
        codex_trust_theta: None,
        codex_plan_kappa: None,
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

pub(super) async fn gemini_tool_continuation_negative_guards_never_false_fold() {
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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

pub(super) async fn gemini_idless_multi_tool_continuation_restores_upstream_call_ids_end_to_end() {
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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

pub(super) async fn gemini_idless_continuation_call_id_restore_negative_guards() {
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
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

pub(super) async fn gemini_lineage_isolates_concurrent_branches_and_preserves_multi_turn_continuity()
 {
    #[derive(Debug, Clone)]
    struct CapturedTurn {
        conv_header: Option<String>,
        reset_header: Option<String>,
        env_conv_id: Option<String>,
    }

    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
    let captured = Arc::new(Mutex::new(Vec::<CapturedTurn>::new()));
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
                        let reset_header = req
                            .headers()
                            .get("x-craggemini-session-reset")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        let env_conv_id = req_json
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        captured.lock().unwrap().push(CapturedTurn {
                            conv_header,
                            reset_header,
                            env_conv_id,
                        });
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
        controller_epoch: CompactString::const_new("ep-lineage-v2"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-lin"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-lin"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-lin"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-lin"),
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
        "gem-lin".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-lin"),
            node_key: CompactString::const_new("gemini_env:gem-lin"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-lin")),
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
        id: CompactString::const_new("ak_lin_v2"),
        owner_id: Some(CompactString::const_new("user_lin_v2")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };

    let make_req = |req_id: &str, messages: serde_json::Value, stream: bool| {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-session-id",
            HeaderValue::from_static("shared-sess-anchor-v2"),
        );
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": stream,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    // Branch 1 Turn 1: emits pending tool call `call_b1_1` on `base_conv_id`
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_b1_1\",\"name\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let out_b1_t1 = runner
        .execute_unified(make_req(
            "req-b1-t1",
            serde_json::json!([{"role": "user", "content": "Inspect a.rs"}]),
            false,
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out_b1_t1 else {
        panic!("expected immediate response for b1 t1");
    };
    assert_eq!(resp.status, StatusCode::OK);
    let base_conv_id = captured.lock().unwrap()[0]
        .env_conv_id
        .clone()
        .expect("b1 t1 must emit conversation_id");

    // Branch 2 Turn 2 (shares X-Session-Id while Branch 1 awaits `call_b1_1`):
    // self-consistent tool pair with DIFFERENT explicit ID `call_b2_1`, settles as plain text.
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Branch 2 answer\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":false}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let out_b2_t2 = runner
        .execute_unified(make_req(
            "req-b2-t2",
            serde_json::json!([
                {"role": "user", "content": "Inspect a.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_b2_1", "name": "read_file", "input": {"path": "b.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_b2_1", "content": "fn b(){}"}]}
            ]),
            false,
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out_b2_t2 else {
        panic!("expected immediate response for b2 t2");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert!(
        resp.headers.get("x-vm2api-local-tool-drain").is_none(),
        "Branch 2 must never falsely mark itself as Branch 1's local tool drain"
    );
    let branch_conv_id = captured.lock().unwrap()[1]
        .env_conv_id
        .clone()
        .expect("b2 t2 must emit conversation_id");
    assert!(
        branch_conv_id.starts_with("cs_"),
        "Branch 2 must isolate onto cs_<24hex>, got {branch_conv_id}"
    );
    assert_ne!(branch_conv_id, base_conv_id);
    assert_eq!(log_sink.merges.lock().unwrap().len(), 0);

    // Branch 2 Turn 3: plain-text follow-up echoing Turn 1 + Turn 2 (after plain-text settlement!)
    // MUST stay on the exact same `branch_conv_id` (not snap back to `base_conv_id`).
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Branch 2 turn 3\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":false}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let out_b2_t3 = runner
        .execute_unified(make_req(
            "req-b2-t3",
            serde_json::json!([
                {"role": "user", "content": "Inspect a.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_b2_1", "name": "read_file", "input": {"path": "b.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_b2_1", "content": "fn b(){}"}]},
                {"role": "assistant", "content": "Branch 2 answer"},
                {"role": "user", "content": "Follow up on branch 2"}
            ]),
            false,
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out_b2_t3 else {
        panic!("expected immediate response for b2 t3");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(
        captured.lock().unwrap()[2].env_conv_id.as_deref(),
        Some(branch_conv_id.as_str()),
        "Branch 2 Turn 3 must stay on branch conversation_id after plain-text settlement"
    );

    // Branch 2 Turn 4 (streaming): continues on `branch_conv_id` with another tool batch
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Branch 2 turn 4\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":false}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let out_b2_t4 = runner
        .execute_unified(make_req(
            "req-b2-t4",
            serde_json::json!([
                {"role": "user", "content": "Inspect a.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_b2_1", "name": "read_file", "input": {"path": "b.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_b2_1", "content": "fn b(){}"}]},
                {"role": "assistant", "content": "Branch 2 answer"},
                {"role": "user", "content": "Follow up on branch 2"},
                {"role": "assistant", "content": "Branch 2 turn 3"},
                {"role": "user", "content": "And one more question"}
            ]),
            true,
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(s) = out_b2_t4 else {
        panic!("expected stream response for b2 t4");
    };
    let _ = collect_rx_bytes(s.body_rx).await;
    wait_until_zero_leases(&engine, 500).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(
        captured.lock().unwrap()[3].env_conv_id.as_deref(),
        Some(branch_conv_id.as_str()),
        "Branch 2 Turn 4 must stay on branch conversation_id"
    );

    // Branch 1 Turn 2: now sends `call_b1_1` tool result -> MUST still route to `base_conv_id` and fold!
    scripted.lock().unwrap().push_back(
        concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_b1_2\",\"name\":\"read_file\",\"args\":{\"path\":\"c.rs\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "event: kin_provider_result\n",
            "data: {\"awaiting_tool_results\":true,\"local_tool_drain\":true}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned(),
    );
    let out_b1_t2 = runner
        .execute_unified(make_req(
            "req-b1-t2",
            serde_json::json!([
                {"role": "user", "content": "Inspect a.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_b1_1", "name": "read_file", "input": {"path": "a.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_b1_1", "content": "fn a(){}"}]}
            ]),
            false,
        ))
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out_b1_t2 else {
        panic!("expected immediate response for b1 t2");
    };
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(
        captured.lock().unwrap()[4].env_conv_id.as_deref(),
        Some(base_conv_id.as_str()),
        "Branch 1 Turn 2 must still route to base_conv_id untouched by Branch 2"
    );
    assert_eq!(
        resp.headers
            .get("x-vm2api-local-tool-drain")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let merges = log_sink.merges.lock().unwrap();
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0].0, "req-b1-t1");

    let cap = captured.lock().unwrap();
    for (idx, turn) in cap.iter().enumerate() {
        assert!(
            turn.reset_header.is_none(),
            "turn {idx} must never emit x-craggemini-session-reset on shared session"
        );
        assert_eq!(turn.conv_header, turn.env_conv_id);
    }
    server.abort();
}

pub(super) async fn gemini_cold_start_400_self_heals_once_on_same_slot_without_reset_or_ban() {
    #[derive(Debug, Clone)]
    struct SeenReq {
        conv_id: String,
        reset_hdr: Option<String>,
    }

    #[derive(Clone, Copy)]
    enum MismatchMode {
        Http400Batch,
        PreCommitSseNoMatch,
    }

    for (stream, mode) in [
        (false, MismatchMode::Http400Batch),
        (true, MismatchMode::Http400Batch),
        (false, MismatchMode::PreCommitSseNoMatch),
        (true, MismatchMode::PreCommitSseNoMatch),
    ] {
        let stale_base_conv_id =
            gateway_platform::gemini_native::derive_scoped_gemini_conversation_id_with_reset(
                Some("user:user_cold_v2"),
                Some("__virtual_gemini__"),
                Some("ak_cold_v2"),
                "gem-cold",
                "sess-cold-v2",
                0,
            );
        let srv_stale_base = stale_base_conv_id.clone();
        let seen = Arc::new(Mutex::new(Vec::<SeenReq>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_seen = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = Arc::clone(&srv_seen);
                let stale_base = srv_stale_base.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let seen = Arc::clone(&seen);
                        let stale_base = stale_base.clone();
                        async move {
                            let reset_hdr = req
                                .headers()
                                .get("x-craggemini-session-reset")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                                .await
                                .unwrap()
                                .to_bytes();
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&req_bytes).unwrap();
                            let conv_id = req_json
                                .get("conversation_id")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            seen.lock().unwrap().push(SeenReq {
                                conv_id: conv_id.clone(),
                                reset_hdr,
                            });
                            if conv_id == stale_base {
                                return match mode {
                                    MismatchMode::Http400Batch => Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::BAD_REQUEST)
                                            .header("content-type", "application/json")
                                            .body(http_body_util::Full::new(Bytes::from_static(
                                                br#"{"error":{"type":"invalid_request_error","code":"unmatched_tool_result","message":"a tool batch requires exactly one result for each tool_use id"}}"#,
                                            )))
                                            .unwrap(),
                                    ),
                                    MismatchMode::PreCommitSseNoMatch => Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .body(http_body_util::Full::new(Bytes::from_static(
                                                b"event: error\ndata: {\"error\":{\"code\":\"unmatched_tool_result\",\"status\":400,\"message\":\"no matching call in this conversation\"}}\n\n",
                                            )))
                                            .unwrap(),
                                    ),
                                };
                            }
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Healed OK\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n",
                                    )))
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
            controller_epoch: CompactString::const_new("ep-cold-heal"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: CompactString::const_new("gemini_env:gem-cold"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-cold"),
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
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("gemini_env:gem-cold"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("gem-cold"),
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
            "gem-cold".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("gem-cold"),
                node_key: CompactString::const_new("gemini_env:gem-cold"),
                dataplane: CompactString::const_new("http_mock"),
                account_id: Some(CompactString::const_new("gem-cold")),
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
            id: CompactString::const_new("ak_cold_v2"),
            owner_id: Some(CompactString::const_new("user_cold_v2")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
            rate_multiplier: 1.0,
            ..Default::default()
        };

        let make_req = |req_id: &str, messages: serde_json::Value| {
            let mut headers = HeaderMap::new();
            headers.insert("x-session-id", HeaderValue::from_static("sess-cold-v2"));
            let body = serde_json::json!({
                "model": "gemini-3-pro",
                "stream": stream,
                "max_tokens": 128,
                "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
                "messages": messages,
            });
            UnifiedRequestContext {
                request_id: CompactString::from(req_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers,
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            }
        };

        let t1_messages = serde_json::json!([
            {"role": "user", "content": "Read foo.rs"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_cold_1", "name": "read_file", "input": {"path": "foo.rs"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_cold_1", "content": "ok"}]}
        ]);
        let out = runner
            .execute_unified(make_req("req-cold-1", t1_messages))
            .await
            .unwrap();
        match out {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK);
                assert!(String::from_utf8_lossy(&resp.body).contains("Healed OK"));
            }
            UnifiedExecutionOutcome::Stream(s) => {
                let bytes = collect_rx_bytes(s.body_rx).await;
                assert!(String::from_utf8_lossy(&bytes).contains("Healed OK"));
                wait_until_zero_leases(&engine, 500).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            UnifiedExecutionOutcome::FallbackToNode => {
                panic!("unexpected FallbackToNode");
            }
        }

        let healed_conv_id = {
            let cap = seen.lock().unwrap();
            assert_eq!(cap.len(), 2, "must perform exactly 1 reactive retry");
            assert_eq!(
                cap[0].conv_id, stale_base_conv_id,
                "hop 1 must attempt base_conv_id"
            );
            assert!(
                cap[1].conv_id.starts_with("cs_") && cap[1].conv_id != stale_base_conv_id,
                "hop 2 must isolate onto a distinct cs_<24hex> branch: {}",
                cap[1].conv_id
            );
            assert!(cap.iter().all(|r| r.reset_hdr.is_none()));
            cap[1].conv_id.clone()
        };

        // Follow-up turn continues on the healed `cs_<24hex>` branch without hitting 400 again!
        let t2_messages = serde_json::json!([
            {"role": "user", "content": "Read foo.rs"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_cold_1", "name": "read_file", "input": {"path": "foo.rs"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_cold_1", "content": "ok"}]},
            {"role": "assistant", "content": "Healed OK"},
            {"role": "user", "content": "Continue please"}
        ]);
        let out2 = runner
            .execute_unified(make_req("req-cold-2", t2_messages))
            .await
            .unwrap();
        match out2 {
            UnifiedExecutionOutcome::Immediate(resp) => assert_eq!(resp.status, StatusCode::OK),
            UnifiedExecutionOutcome::Stream(s) => {
                let _ = collect_rx_bytes(s.body_rx).await;
                wait_until_zero_leases(&engine, 500).await;
            }
            UnifiedExecutionOutcome::FallbackToNode => {
                panic!("unexpected FallbackToNode");
            }
        }
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 3);
        assert_eq!(
            cap[2].conv_id, healed_conv_id,
            "follow-up must stay on healed cs_<24hex> branch"
        );
        server.abort();
    }
}

pub(super) async fn gemini_validator_rejects_broken_histories_without_reactive_retry() {
    use gateway_ir::{AttemptDraft, WireProtocol};
    use gateway_store::RiskPrincipal;
    let parse_and_validate = |proto: WireProtocol, body: serde_json::Value| {
        let endpoint = match proto {
            WireProtocol::Anthropic => InboundEndpointKind::AnthropicMessages,
            WireProtocol::Gemini => InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-3-pro:generateContent".to_owned(),
            },
            WireProtocol::OpenAiResponses => InboundEndpointKind::OpenAiResponsesHttp,
            WireProtocol::OpenAiChat => InboundEndpointKind::OpenAiChatCompletions,
        };
        let raw = Bytes::from(serde_json::to_vec(&body).unwrap());
        let flat =
            gateway_proto::convert::parse_inbound_normalized(&endpoint, &raw, &HeaderMap::new())
                .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(flat));
        validate_gemini_tool_history_strictly_paired(proto, Some(&body), &draft)
    };

    // 1. Missing 1 of 2 tool results (invariants.rs synthesizes `[tool_result unavailable]`)
    assert!(
        !parse_and_validate(
            WireProtocol::Anthropic,
            serde_json::json!({
                "model": "gemini-3-pro",
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "call_m1", "name": "Read", "input": {}},
                        {"type": "tool_use", "id": "call_m2", "name": "Glob", "input": {}}
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_m1", "content": "only one"}
                    ]}
                ]
            }),
        )
        .is_self_consistent()
    );

    // 2. Orphan tool result (invariants.rs downgrades to `[tool_result (...)]: ...` text)
    assert!(
        !parse_and_validate(
            WireProtocol::Anthropic,
            serde_json::json!({
                "model": "gemini-3-pro",
                "messages": [
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_orphan_1", "content": "stray"}
                    ]}
                ]
            }),
        )
        .is_self_consistent()
    );

    // 3. Id-less Gemini functionResponse
    assert_eq!(
        parse_and_validate(
            WireProtocol::Gemini,
            serde_json::json!({
                "contents": [
                    {"role": "user", "parts": [{"text": "hi"}]},
                    {"role": "model", "parts": [{"functionCall": {"name": "Read", "args": {}}}]},
                    {"role": "user", "parts": [{"functionResponse": {"name": "Read", "response": {"ok": true}}}]}
                ]
            }),
        ),
        DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds
    );

    // 4. Unresolved previous_response_id
    assert_eq!(
        parse_and_validate(
            WireProtocol::OpenAiResponses,
            serde_json::json!({
                "model": "gemini-3-pro",
                "previous_response_id": "resp_missing_123",
                "input": "continue"
            }),
        ),
        DraftToolHistoryValidation::UnresolvedPreviousResponseId
    );

    // End-to-end: mock returns CRAGGemini 400 unmatched_tool_result.
    // - Broken client histories make EXACTLY 1 hop (zero reactive retry).
    // - Self-consistent history exhausting its 1 reactive retry records `state_reference_invalid`
    //   into PreDispatchGate (never `tool_pair_broken` or `unmatched_tool_result`).
    struct RecordingGate {
        replay_codes: Mutex<Vec<Option<String>>>,
        refusal_codes: Mutex<Vec<Option<String>>>,
    }
    #[async_trait]
    impl PreDispatchGate for RecordingGate {
        async fn evaluate(
            &self,
            _input: &PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, RiskError> {
            Ok(PreDispatchDecision::Allow)
        }
        fn remember_upstream_400_replay(
            &self,
            _api_key_id: Option<&str>,
            _protocol: &str,
            _path: &str,
            _raw_body: &[u8],
            _http_status: u16,
            error_code: Option<&str>,
            _error_message: &str,
            _stop_reason: Option<&str>,
            _request_id: &str,
        ) {
            self.replay_codes
                .lock()
                .unwrap()
                .push(error_code.map(str::to_owned));
        }
        async fn record_upstream_400_refusal_or_session_ban(
            &self,
            _principal: &RiskPrincipal,
            _request_id: &str,
            _http_status: u16,
            error_code: Option<&str>,
            _error_message: &str,
            _stop_reason: Option<&str>,
        ) -> Result<Option<gateway_store::BanRecord>, RiskError> {
            self.refusal_codes
                .lock()
                .unwrap()
                .push(error_code.map(str::to_owned));
            Ok(None)
        }
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&srv_hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"error":{"type":"invalid_request_error","code":"unmatched_tool_result","message":"a tool batch requires exactly one result for each tool_use id"}}"#,
                                )))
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
        controller_epoch: CompactString::const_new("ep-val-neg"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-val"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-val"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-val"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-val"),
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
        "gem-val".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-val"),
            node_key: CompactString::const_new("gemini_env:gem-val"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-val")),
            proxy_url: Some(format!("http://{addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let gate = Arc::new(RecordingGate {
        replay_codes: Mutex::new(Vec::new()),
        refusal_codes: Mutex::new(Vec::new()),
    });
    let runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet_arc),
        Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
        Arc::clone(&gate) as Arc<dyn PreDispatchGate>,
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
        id: CompactString::const_new("ak_val_neg"),
        owner_id: Some(CompactString::const_new("user_val_neg")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };

    for (req_id, body) in [
        (
            "req-broken-missing",
            serde_json::json!({
                "model": "gemini-3-pro",
                "stream": false,
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "call_m1", "name": "Read", "input": {}},
                        {"type": "tool_use", "id": "call_m2", "name": "Glob", "input": {}}
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_m1", "content": "only one"}
                    ]}
                ]
            }),
        ),
        (
            "req-broken-orphan",
            serde_json::json!({
                "model": "gemini-3-pro",
                "stream": false,
                "messages": [
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_orphan_1", "content": "stray"}
                    ]}
                ]
            }),
        ),
    ] {
        hits.store(0, Ordering::SeqCst);
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-val-neg"));
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new(req_id),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers,
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected immediate 400");
        };
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{req_id} must NOT trigger reactive retry"
        );
    }

    // Broken cases must NOT receive the `state_reference_invalid` override.
    assert!(
        gate.replay_codes
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.as_deref() != Some("state_reference_invalid"))
    );

    // Self-consistent history that still gets 400 on retry hop MUST pass `state_reference_invalid`.
    gate.replay_codes.lock().unwrap().clear();
    gate.refusal_codes.lock().unwrap().clear();
    hits.store(0, Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert("x-session-id", HeaderValue::from_static("sess-val-ok"));
    let ok_body = serde_json::json!({
        "model": "gemini-3-pro",
        "stream": false,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_ok_1", "name": "Read", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_ok_1", "content": "ok"}
            ]}
        ]
    });
    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-ok-still-400"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&ok_body).unwrap()),
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp) = out else {
        panic!("expected immediate 400");
    };
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "must retry exactly once");
    assert_eq!(
        gate.replay_codes.lock().unwrap().as_slice(),
        &[Some("state_reference_invalid".to_owned())]
    );
    assert_eq!(
        gate.refusal_codes.lock().unwrap().as_slice(),
        &[Some("state_reference_invalid".to_owned())]
    );

    server.abort();

    // P1-1: Broken client history returning "tool result has no matching call in this conversation"
    // must NOT be de-poisoned via text matching — unified.rs leaves the upstream code unoverridden
    // and gateway-risk classifies it as blockable `tool_pair_broken`.
    let no_match_hits = Arc::new(AtomicUsize::new(0));
    let nm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nm_addr = nm_listener.local_addr().unwrap();
    let nm_srv_hits = Arc::clone(&no_match_hits);
    let nm_server = tokio::spawn(async move {
        while let Ok((stream, _)) = nm_listener.accept().await {
            let hits = Arc::clone(&nm_srv_hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .header("content-type", "application/json")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"error":{"type":"invalid_request_error","code":"unmatched_tool_result","message":"tool result has no matching call in this conversation"}}"#,
                                )))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    let mut nm_fleet = MockFleetStore::default();
    nm_fleet.vms.insert(
        "gem-val".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-val"),
            node_key: CompactString::const_new("gemini_env:gem-val"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-val")),
            proxy_url: Some(format!("http://{nm_addr}")),
            schedulable: true,
            ..VmRuntimeRecord::default()
        }),
    );
    let nm_fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(nm_fleet);
    let nm_gate = Arc::new(RecordingGate {
        replay_codes: Mutex::new(Vec::new()),
        refusal_codes: Mutex::new(Vec::new()),
    });
    let nm_runner = FailoverRunner::with_config(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&nm_fleet_arc),
        Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
        Arc::clone(&nm_gate) as Arc<dyn PreDispatchGate>,
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            Arc::clone(&nm_fleet_arc),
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
    let mut nm_headers = HeaderMap::new();
    nm_headers.insert("x-session-id", HeaderValue::from_static("sess-p1-1-broken"));
    let orphan_body = serde_json::json!({
        "model": "gemini-3-pro",
        "stream": false,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_orphan_p1_1", "content": "stray"}
            ]}
        ]
    });
    let nm_out = nm_runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-p1-1-broken-nomatch"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: nm_headers,
            raw_body: Bytes::from(serde_json::to_vec(&orphan_body).unwrap()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak_val_neg"),
                owner_id: Some(CompactString::const_new("user_val_neg")),
                role: CompactString::const_new("user"),
                status: CompactString::const_new("active"),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
                rate_multiplier: 1.0,
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(nm_resp) = nm_out else {
        panic!("expected immediate 400");
    };
    assert_eq!(nm_resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(no_match_hits.load(Ordering::SeqCst), 1);
    let recorded_codes = nm_gate.replay_codes.lock().unwrap().clone();
    assert_eq!(recorded_codes.len(), 1);
    assert_ne!(
        recorded_codes[0].as_deref(),
        Some("state_reference_invalid"),
        "broken history must NOT be overridden to state_reference_invalid"
    );
    let raw_nm_err = r#"{"error":{"type":"invalid_request_error","code":"unmatched_tool_result","message":"tool result has no matching call in this conversation"}}"#;
    let verdict = gateway_risk::classify_upstream_400_error(
        400,
        recorded_codes[0].as_deref(),
        raw_nm_err,
        None,
    )
    .expect("tool_pair_broken verdict");
    assert_eq!(verdict.category, "tool_pair_broken");
    assert!(verdict.block_session);
    nm_server.abort();
}

pub(super) async fn gemini_lineage_isolates_concurrent_inflight_requests_before_settlement() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let use_barrier = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let seen_conv_ids = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_barrier = Arc::clone(&barrier);
    let srv_use_barrier = Arc::clone(&use_barrier);
    let srv_seen = Arc::clone(&seen_conv_ids);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let barrier = Arc::clone(&srv_barrier);
            let use_barrier = Arc::clone(&srv_use_barrier);
            let seen = Arc::clone(&srv_seen);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let barrier = Arc::clone(&barrier);
                    let use_barrier = Arc::clone(&use_barrier);
                    let seen = Arc::clone(&seen);
                    async move {
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        let conv_id = req_json
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        seen.lock().unwrap().push(conv_id);
                        if use_barrier.load(Ordering::SeqCst) {
                            // Hold both concurrent requests in-flight simultaneously before returning.
                            let _ =
                                tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await;
                        }
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Turn reply\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n",
                                )))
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
        controller_epoch: CompactString::const_new("ep-inflight-v2"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::const_new("gemini_env:gem-inf"),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::const_new("gem-inf"),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::const_new("gemini_env:gem-inf"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("gem-inf"),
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
        "gem-inf".to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("gem-inf"),
            node_key: CompactString::const_new("gemini_env:gem-inf"),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::const_new("gem-inf")),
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
        id: CompactString::const_new("ak_inf_v2"),
        owner_id: Some(CompactString::const_new("user_inf_v2")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, messages: serde_json::Value| {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-session-id",
            HeaderValue::from_static("shared-inflight-sess"),
        );
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };
    let base_conv_id =
        gateway_platform::gemini_native::derive_scoped_gemini_conversation_id_with_reset(
            Some("user:user_inf_v2"),
            Some("__virtual_gemini__"),
            Some("ak_inf_v2"),
            "gem-inf",
            "shared-inflight-sess",
            0,
        );

    // Case A: Two concurrent Turn-1 requests with identical initial prompt MUST receive distinct conv IDs.
    let (r1, r2) = tokio::join!(
        runner.execute_unified(make_req(
            "req-inf-a1",
            serde_json::json!([{"role": "user", "content": "Same initial prompt"}]),
        )),
        runner.execute_unified(make_req(
            "req-inf-a2",
            serde_json::json!([{"role": "user", "content": "Same initial prompt"}]),
        )),
    );
    assert!(
        matches!(r1.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    assert!(
        matches!(r2.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    let pair_a = seen_conv_ids.lock().unwrap().clone();
    assert_eq!(pair_a.len(), 2);
    assert_ne!(
        pair_a[0], pair_a[1],
        "concurrent Turn-1 requests must not share conversation_id: {pair_a:?}"
    );
    assert!(
        pair_a.iter().any(|id| id == &base_conv_id),
        "one concurrent Turn-1 request should claim base_conv_id: {pair_a:?}"
    );

    // Case B: Two concurrent Turn-2 forks from the exact same settled Turn-1 prefix
    // MUST receive distinct conversation IDs (in-flight lease prevents both reusing `base_conv_id`).
    seen_conv_ids.lock().unwrap().clear();
    let (f1, f2) = tokio::join!(
        runner.execute_unified(make_req(
            "req-inf-b1",
            serde_json::json!([
                {"role": "user", "content": "Same initial prompt"},
                {"role": "assistant", "content": "Turn reply"},
                {"role": "user", "content": "Fork A"}
            ]),
        )),
        runner.execute_unified(make_req(
            "req-inf-b2",
            serde_json::json!([
                {"role": "user", "content": "Same initial prompt"},
                {"role": "assistant", "content": "Turn reply"},
                {"role": "user", "content": "Fork B"}
            ]),
        )),
    );
    assert!(
        matches!(f1.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    assert!(
        matches!(f2.unwrap(), UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK)
    );
    let pair_b = seen_conv_ids.lock().unwrap().clone();
    assert_eq!(pair_b.len(), 2);
    assert_ne!(
        pair_b[0], pair_b[1],
        "concurrent Turn-2 forks from identical prefix must receive distinct conversation IDs: {pair_b:?}"
    );

    use_barrier.store(false, Ordering::SeqCst);
    server.abort();
}

pub(super) fn gemini_lineage_digest_distinguishes_same_length_base64_media() {
    use gateway_ir::{FlatBlock, FlatItem, FlatMedia, FlatRole, MediaKind, MediaSource};
    let mk_item = |b64: &str| {
        vec![FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Base64 {
                    data: b64.to_owned(),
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
        }]
    };
    let d1 = compute_gemini_items_lineage_digest(&mk_item("AAAA"));
    let d2 = compute_gemini_items_lineage_digest(&mk_item("BBBB"));
    assert!(d1.is_some() && d2.is_some());
    assert_ne!(
        d1, d2,
        "same-length distinct Base64 media must not collide in lineage digest"
    );
}

#[derive(Debug, Clone)]
struct OwnershipSeenReq {
    conv_id: String,
    reset_hdr: Option<String>,
    trailing_fc: Vec<(String, String)>,
    trailing_fr: Vec<(String, String)>,
    historical_result_texts: Vec<String>,
}

/// `(name, call_id)` pairs in wire order.
type ToolIds = Vec<(String, String)>;
/// `(call_ids to park, SSE body)` replies served in order.
type ScriptedReplies = std::collections::VecDeque<(Vec<String>, String)>;

fn extract_trailing_fc_fr(req_json: &serde_json::Value) -> (ToolIds, ToolIds, Vec<String>) {
    let contents = req_json
        .get("body")
        .unwrap_or(req_json)
        .get("contents")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut historical_result_texts = Vec::new();
    let last_model_idx = contents
        .iter()
        .rposition(|t| t.get("role").and_then(serde_json::Value::as_str) == Some("model"));
    for (idx, turn) in contents.iter().enumerate() {
        if last_model_idx.is_some_and(|lm| idx > lm) {
            continue;
        }
        if let Some(parts) = turn.get("parts").and_then(serde_json::Value::as_array) {
            for p in parts {
                if let Some(fr) = p.get("functionResponse") {
                    if let Some(s) = fr
                        .get("response")
                        .and_then(|r| {
                            r.get("result")
                                .or_else(|| r.get("content"))
                                .or_else(|| r.get("output"))
                        })
                        .and_then(serde_json::Value::as_str)
                    {
                        historical_result_texts.push(s.to_owned());
                    }
                }
            }
        }
    }
    let Some(lm) = last_model_idx else {
        return (Vec::new(), Vec::new(), historical_result_texts);
    };
    let mut trailing_fc = Vec::new();
    if let Some(parts) = contents[lm]
        .get("parts")
        .and_then(serde_json::Value::as_array)
    {
        for p in parts {
            if let Some(fc) = p.get("functionCall") {
                trailing_fc.push((
                    fc.get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    fc.get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                ));
            }
        }
    }
    let mut trailing_fr = Vec::new();
    for turn in contents.iter().skip(lm + 1) {
        if let Some(parts) = turn.get("parts").and_then(serde_json::Value::as_array) {
            for p in parts {
                if let Some(fr) = p.get("functionResponse") {
                    trailing_fr.push((
                        fr.get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        fr.get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ));
                }
            }
        }
    }
    (trailing_fc, trailing_fr, historical_result_texts)
}

fn spawn_ownership_guard_mock(
    pending_by_conv: Arc<Mutex<HashMap<String, Vec<String>>>>,
    pending_owner: Arc<Mutex<HashMap<String, String>>>,
    scripted: Arc<Mutex<ScriptedReplies>>,
    seen: Arc<Mutex<Vec<OwnershipSeenReq>>>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let pending_by_conv = Arc::clone(&pending_by_conv);
            let pending_owner = Arc::clone(&pending_owner);
            let scripted = Arc::clone(&scripted);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let pending_by_conv = Arc::clone(&pending_by_conv);
                    let pending_owner = Arc::clone(&pending_owner);
                    let scripted = Arc::clone(&scripted);
                    let seen = Arc::clone(&seen);
                    async move {
                        let reset_hdr = req
                            .headers()
                            .get("x-craggemini-session-reset")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        let conv_id = req_json
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let (trailing_fc, trailing_fr, historical_result_texts) =
                            extract_trailing_fc_fr(&req_json);
                        seen.lock().unwrap().push(OwnershipSeenReq {
                            conv_id: conv_id.clone(),
                            reset_hdr,
                            trailing_fc,
                            trailing_fr: trailing_fr.clone(),
                            historical_result_texts,
                        });

                        let fr_ids: Vec<String> = trailing_fr
                            .iter()
                            .map(|(_, id)| id.clone())
                            .filter(|id| !id.is_empty())
                            .collect();
                        let reject = {
                            let mut by_conv = pending_by_conv.lock().unwrap();
                            let mut owner = pending_owner.lock().unwrap();
                            let foreign = fr_ids
                                .iter()
                                .any(|id| owner.get(id).is_some_and(|o| o != &conv_id));
                            if foreign {
                                true
                            } else if let Some(expected) = by_conv.get(&conv_id).cloned() {
                                let mut got_sorted = fr_ids.clone();
                                got_sorted.sort();
                                let mut exp_sorted = expected.clone();
                                exp_sorted.sort();
                                if got_sorted != exp_sorted {
                                    true
                                } else {
                                    by_conv.remove(&conv_id);
                                    for id in expected {
                                        owner.remove(&id);
                                    }
                                    false
                                }
                            } else {
                                false
                            }
                        };
                        if reject {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"tool results do not belong to the requested conversation","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"unmatched_tool_result"}]}}"#,
                                    )))
                                    .unwrap(),
                            );
                        }

                        let (new_pending, body) = scripted.lock().unwrap().pop_front().unwrap();
                        if !new_pending.is_empty() {
                            pending_by_conv
                                .lock()
                                .unwrap()
                                .insert(conv_id.clone(), new_pending.clone());
                            let mut owner = pending_owner.lock().unwrap();
                            for id in new_pending {
                                owner.insert(id, conv_id.clone());
                            }
                        }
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
    (addr, server)
}

fn build_single_gemini_runner(
    node_id: &str,
    addr: std::net::SocketAddr,
    sticky_bindings: Vec<scheduler_proto::StickyBindingDto>,
    watermarks: Vec<scheduler_proto::StickyResetWatermarkDto>,
) -> (Arc<SchedulerEngine>, Arc<MockLogSink>, FailoverRunner) {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let node_key = format!("gemini_env:{node_id}");
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gem-fix"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::from(node_key.as_str()),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::from(node_id),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::from(node_key.as_str()),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::from(node_id),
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
        active_sticky_bindings: sticky_bindings,
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: watermarks,
        ..Default::default()
    });
    let mut fleet = MockFleetStore::default();
    fleet.vms.insert(
        node_id.to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::from(node_id),
            node_key: CompactString::from(node_key.as_str()),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::from(node_id)),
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
    (engine, log_sink, runner)
}

pub(super) async fn gemini_mutated_batch_split_tool_call_proactively_isolates_with_fresh_call_ids()
{
    let pending_by_conv = Arc::new(Mutex::new(HashMap::new()));
    let pending_owner = Arc::new(Mutex::new(HashMap::new()));
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (addr, server) = spawn_ownership_guard_mock(
        Arc::clone(&pending_by_conv),
        Arc::clone(&pending_owner),
        Arc::clone(&scripted),
        Arc::clone(&seen),
    );
    let (_engine, log_sink, runner) = build_single_gemini_runner("gem-mut", addr, vec![], vec![]);
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_mut"),
        owner_id: Some(CompactString::const_new("user_mut")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, messages: serde_json::Value| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-mut-batch"));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "tools": [
                {"name": "tool_call", "input_schema": {"type": "object"}},
                {"name": "terminal", "input_schema": {"type": "object"}},
                {"name": "read_file", "input_schema": {"type": "object"}}
            ],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    let c1 = "call_real_11111111111111111111111111111111";
    let c2 = "call_real_22222222222222222222222222222222";
    let c_synth = "call_7a5b9e23b026";
    let c_next = "call_b_next_111111111111111111111111";

    scripted.lock().unwrap().push_back((
        vec![c1.to_owned(), c2.to_owned()],
        format!(
            concat!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                "{{\"functionCall\":{{\"id\":\"{c1}\",\"name\":\"tool_call\",\"args\":{{\"calls\":[1,2]}}}}}},",
                "{{\"functionCall\":{{\"id\":\"{c2}\",\"name\":\"terminal\",\"args\":{{\"cmd\":\"ls\"}}}}}}",
                "]}},\"finishReason\":\"STOP\"}}]}}\n\n",
                "event: kin_provider_result\n",
                "data: {{\"awaiting_tool_results\":true}}\n\n",
                "data: [DONE]\n\n"
            ),
            c1 = c1,
            c2 = c2
        ),
    ));
    let UnifiedExecutionOutcome::Immediate(r1) = runner
        .execute_unified(make_req(
            "req-mut-t1",
            serde_json::json!([{"role": "user", "content": "Run batch"}]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r1.status, StatusCode::OK);
    let conv_a = seen.lock().unwrap()[0].conv_id.clone();

    // Turn 2: client splits tool_call into [c1, c_synth, c2]. Must proactively isolate onto B on Hop 1!
    scripted.lock().unwrap().push_back((
        vec![c_next.to_owned()],
        format!(
            concat!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                "{{\"functionCall\":{{\"id\":\"{c_next}\",\"name\":\"read_file\",\"args\":{{\"path\":\"x.rs\"}}}}}}",
                "]}},\"finishReason\":\"STOP\"}}]}}\n\n",
                "event: kin_provider_result\n",
                "data: {{\"awaiting_tool_results\":true}}\n\n",
                "data: [DONE]\n\n"
            ),
            c_next = c_next
        ),
    ));
    let UnifiedExecutionOutcome::Immediate(r2) = runner
        .execute_unified(make_req(
            "req-mut-t2",
            serde_json::json!([
                {"role": "user", "content": "Run batch"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c1, "name": "tool_call", "input": {"calls": [1]}},
                    {"type": "tool_use", "id": c_synth, "name": "tool_call", "input": {"calls": [2]}},
                    {"type": "tool_use", "id": c2, "name": "terminal", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c1, "content": "r1"},
                    {"type": "tool_result", "tool_use_id": c_synth, "content": "r_synth"},
                    {"type": "tool_result", "tool_use_id": c2, "content": "r2"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r2.status, StatusCode::OK);
    let r2_text = String::from_utf8_lossy(&r2.body);
    assert!(
        r2_text.contains(c_next),
        "newly emitted call_id on branch B must remain untouched: {r2_text}"
    );
    let conv_b = {
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 2, "must succeed on Hop 1 with zero retries");
        let t2 = &cap[1];
        assert!(t2.conv_id.starts_with("cs_") && t2.conv_id != conv_a);
        assert!(t2.reset_hdr.is_none());
        assert_eq!(t2.trailing_fc.len(), 3);
        assert_eq!(t2.trailing_fr.len(), 3);
        let fc_ids: Vec<&str> = t2.trailing_fc.iter().map(|(_, id)| id.as_str()).collect();
        let fr_ids: Vec<&str> = t2.trailing_fr.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(fc_ids, fr_ids, "isolated trailing FC/FR IDs must match 1:1");
        for id in fc_ids {
            assert!(id.starts_with("call_") && id.len() == 37, "bad id: {id}");
            assert_ne!(id, c1);
            assert_ne!(id, c2);
            assert_ne!(id, c_synth);
        }
        t2.conv_id.clone()
    };

    // Turn 3 on branch B continues cleanly with untouched c_next.
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Branch B done\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Immediate(r3) = runner
        .execute_unified(make_req(
            "req-mut-t3",
            serde_json::json!([
                {"role": "user", "content": "Run batch"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c1, "name": "tool_call", "input": {"calls": [1]}},
                    {"type": "tool_use", "id": c_synth, "name": "tool_call", "input": {"calls": [2]}},
                    {"type": "tool_use", "id": c2, "name": "terminal", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c1, "content": "r1"},
                    {"type": "tool_result", "tool_use_id": c_synth, "content": "r_synth"},
                    {"type": "tool_result", "tool_use_id": c2, "content": "r2"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c_next, "name": "read_file", "input": {"path": "x.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c_next, "content": "contents"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r3.status, StatusCode::OK);
    assert_eq!(seen.lock().unwrap()[2].conv_id, conv_b);

    // Sibling Turn 2b returning the exact original [c1, c2] MUST still route to conv_a and fold!
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Sibling A done\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false,\"local_tool_drain\":true}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Immediate(r2b) = runner
        .execute_unified(make_req(
            "req-mut-t2b",
            serde_json::json!([
                {"role": "user", "content": "Run batch"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c1, "name": "tool_call", "input": {"calls": [1, 2]}},
                    {"type": "tool_use", "id": c2, "name": "terminal", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c1, "content": "r1"},
                    {"type": "tool_result", "tool_use_id": c2, "content": "r2"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r2b.status, StatusCode::OK);
    assert_eq!(seen.lock().unwrap()[3].conv_id, conv_a);
    assert!(pending_by_conv.lock().unwrap().is_empty());
    assert!(log_sink.merges.lock().unwrap().is_empty());
    server.abort();
}

pub(super) async fn gemini_cold_start_400_retry_isolates_trailing_call_ids_against_real_ownership_guard()
 {
    let stale_base =
        gateway_platform::gemini_native::derive_scoped_gemini_conversation_id_with_reset(
            Some("user:user_cs_own"),
            Some("__virtual_gemini__"),
            Some("ak_cs_own"),
            "gem-cs-own",
            "sess-cs-own",
            0,
        );
    let c_stale = "call_stale_11111111111111111111111111111";
    let c_extra = "call_b01d9207b72c";
    let pending_by_conv = Arc::new(Mutex::new(HashMap::from([(
        stale_base.clone(),
        vec![c_stale.to_owned()],
    )])));
    let pending_owner = Arc::new(Mutex::new(HashMap::from([(
        c_stale.to_owned(),
        stale_base.clone(),
    )])));
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::from([
        (
            vec![],
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Healed against ownership guard\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
        ),
        (
            vec![],
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Follow up OK\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
        ),
    ])));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (addr, server) = spawn_ownership_guard_mock(
        Arc::clone(&pending_by_conv),
        Arc::clone(&pending_owner),
        Arc::clone(&scripted),
        Arc::clone(&seen),
    );
    let (_engine, log_sink, runner) =
        build_single_gemini_runner("gem-cs-own", addr, vec![], vec![]);
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_cs_own"),
        owner_id: Some(CompactString::const_new("user_cs_own")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, messages: serde_json::Value| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-cs-own"));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    let UnifiedExecutionOutcome::Immediate(r1) = runner
        .execute_unified(make_req(
            "req-cs-own-1",
            serde_json::json!([
                {"role": "user", "content": "Inspect"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c_stale, "name": "read_file", "input": {"path": "a"}},
                    {"type": "tool_use", "id": c_extra, "name": "read_file", "input": {"path": "b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c_stale, "content": "ok1"},
                    {"type": "tool_result", "tool_use_id": c_extra, "content": "ok2"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r1.status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&r1.body).contains("Healed against ownership guard"));

    let healed_conv_id = {
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 2, "must hit base once then self-heal once");
        assert_eq!(cap[0].conv_id, stale_base);
        let h2 = &cap[1];
        assert!(h2.conv_id.starts_with("cs_") && h2.conv_id != stale_base);
        assert!(h2.reset_hdr.is_none());
        let fc_ids: Vec<&str> = h2.trailing_fc.iter().map(|(_, id)| id.as_str()).collect();
        let fr_ids: Vec<&str> = h2.trailing_fr.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(fc_ids.len(), 2);
        assert_eq!(fc_ids, fr_ids);
        for id in fc_ids {
            assert!(id.starts_with("call_") && id.len() == 37);
            assert_ne!(id, c_stale);
            assert_ne!(id, c_extra);
        }
        h2.conv_id.clone()
    };

    let err_details_str = log_sink
        .usage
        .lock()
        .unwrap()
        .iter()
        .find(|u| u.request_id == "req-cs-own-1")
        .expect("usage row for req-cs-own-1")
        .error_details
        .clone()
        .unwrap_or_default();
    assert!(
        !err_details_str.contains(c_stale) && !err_details_str.contains(&stale_base),
        "telemetry must hash conv IDs and omit plaintext call IDs: {err_details_str}"
    );
    let err_details: serde_json::Value = serde_json::from_str(&err_details_str).unwrap();
    let tel = err_details
        .get("gemini_lineage_telemetry")
        .expect("gemini_lineage_telemetry present");
    assert_eq!(tel["retry_salt"], serde_json::json!(1));
    assert_eq!(tel["trailing_tool_ids_isolated"], serde_json::json!(2));
    assert_eq!(
        tel["hop1_state_mismatch_error"],
        serde_json::json!("tool_results_wrong_conversation")
    );
    assert!(
        tel["hop1_account_hash"]
            .as_str()
            .is_some_and(|s| s.len() == 12)
    );
    assert!(
        tel["base_conv_hash"]
            .as_str()
            .is_some_and(|s| s.len() == 12)
    );
    assert!(
        tel["routed_conv_hash"]
            .as_str()
            .is_some_and(|s| s.len() == 12)
    );

    let UnifiedExecutionOutcome::Immediate(r2) = runner
        .execute_unified(make_req(
            "req-cs-own-2",
            serde_json::json!([
                {"role": "user", "content": "Inspect"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c_stale, "name": "read_file", "input": {"path": "a"}},
                    {"type": "tool_use", "id": c_extra, "name": "read_file", "input": {"path": "b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c_stale, "content": "ok1"},
                    {"type": "tool_result", "tool_use_id": c_extra, "content": "ok2"}
                ]},
                {"role": "assistant", "content": "Healed against ownership guard"},
                {"role": "user", "content": "Next turn"}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r2.status, StatusCode::OK);
    assert_eq!(seen.lock().unwrap()[2].conv_id, healed_conv_id);
    server.abort();
}

pub(super) async fn gemini_lineage_state_transitions_branch_isolation_and_stream_settlement_ordering()
 {
    let pending_by_conv = Arc::new(Mutex::new(HashMap::new()));
    let pending_owner = Arc::new(Mutex::new(HashMap::new()));
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (addr, server) = spawn_ownership_guard_mock(
        Arc::clone(&pending_by_conv),
        Arc::clone(&pending_owner),
        Arc::clone(&scripted),
        Arc::clone(&seen),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_st"),
        owner_id: Some(CompactString::const_new("user_st")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, sess: &'static str, stream: bool, messages: serde_json::Value| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static(sess));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": stream,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    // (a) sticky_generation > 1 & reset watermark telemetry + base_conv_id rotation.
    let (_e0, log0, r0) = build_single_gemini_runner("gem-st", addr, vec![], vec![]);
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"g0\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let _ = r0
        .execute_unified(make_req(
            "req-st-g0",
            "sess-st-a",
            false,
            serde_json::json!([{"role": "user", "content": "hi"}]),
        ))
        .await
        .unwrap();
    let base_g0 = seen.lock().unwrap()[0].conv_id.clone();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let (_e1, log1, r1) = build_single_gemini_runner(
        "gem-st",
        addr,
        vec![scheduler_proto::StickyBindingDto {
            scope_kind: scheduler_proto::StickyScopeKind::Session,
            pool_id: CompactString::const_new("__virtual_gemini__"),
            model_family: ModelFamily::Gemini,
            identity_id: CompactString::const_new("sess-st-a"),
            node_key: CompactString::const_new("gemini_env:gem-st"),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("gem-st"),
            machine_id: None,
            stood_in: false,
            bound_at_ms: now_ms,
            last_seen_ms: now_ms,
            expires_at_ms: now_ms + 600_000,
            hits: 1,
            generation: 2,
        }],
        vec![scheduler_proto::StickyResetWatermarkDto {
            scope_key: CompactString::const_new("all"),
            reset_generation: 3,
            updated_at_ms: now_ms,
        }],
    );
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"g2\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let _ = r1
        .execute_unified(make_req(
            "req-st-g2",
            "sess-st-a",
            false,
            serde_json::json!([{"role": "user", "content": "hi"}]),
        ))
        .await
        .unwrap();
    let base_g2 = seen.lock().unwrap()[1].conv_id.clone();
    assert_ne!(
        base_g0, base_g2,
        "generation/reset must rotate base_conv_id"
    );
    assert!(
        log0.usage.lock().unwrap()[0].error_details.is_none(),
        "routine healthy Gemini 200 row must not populate error_details"
    );
    assert!(
        log1.usage.lock().unwrap()[0].error_details.is_none(),
        "ordinary healthy Gemini 200 row with sticky_generation/reset_generation must not bloat error_details"
    );
    // Trigger an actual lineage branch on r1 so the notable event persists telemetry
    // including session_purified / sticky_generation / reset_generation context.
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"g2-branch\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let _ = r1
        .execute_unified(make_req(
            "req-st-g2-branch",
            "sess-st-a",
            false,
            serde_json::json!([{"role": "user", "content": "branch prompt"}]),
        ))
        .await
        .unwrap();
    let tel1: serde_json::Value = serde_json::from_str(
        log1.usage.lock().unwrap()[1]
            .error_details
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tel1["gemini_lineage_telemetry"]["lineage_branched"], true);
    assert_eq!(tel1["gemini_lineage_telemetry"]["session_purified"], true);
    assert!(
        tel1["gemini_lineage_telemetry"]["sticky_generation"]
            .as_u64()
            .unwrap_or(0)
            >= 2
            || tel1["gemini_lineage_telemetry"]["reset_generation"]
                .as_u64()
                .unwrap_or(0)
                >= 3
    );

    // (b) Large historical tool result + isolated branch trailing-ID rewrite.
    let (_ew, _logw, rw) = build_single_gemini_runner("gem-st", addr, vec![], vec![]);
    let cw1 = "call_waf_1111111111111111111111111111111";
    let cw2 = "call_waf_2222222222222222222222222222222";
    let cw_extra = "call_aabbccddeeff";
    let big_hist = "X".repeat(220_000);
    scripted.lock().unwrap().push_back((
        vec![cw1.to_owned(), cw2.to_owned()],
        format!(
            concat!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                "{{\"functionCall\":{{\"id\":\"{cw1}\",\"name\":\"read_file\",\"args\":{{\"path\":\"1\"}}}}}},",
                "{{\"functionCall\":{{\"id\":\"{cw2}\",\"name\":\"read_file\",\"args\":{{\"path\":\"2\"}}}}}}",
                "]}},\"finishReason\":\"STOP\"}}]}}\n\n",
                "event: kin_provider_result\n",
                "data: {{\"awaiting_tool_results\":true}}\n\n",
                "data: [DONE]\n\n"
            ),
            cw1 = cw1,
            cw2 = cw2
        ),
    ));
    let _ = rw
        .execute_unified(make_req(
            "req-waf-t1",
            "sess-waf-iso",
            false,
            serde_json::json!([{"role": "user", "content": "start"}]),
        ))
        .await
        .unwrap();
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"waf ok\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Immediate(rw2) = rw
        .execute_unified(make_req(
            "req-waf-t2",
            "sess-waf-iso",
            false,
            serde_json::json!([
                {"role": "user", "content": "start"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_hist_00000000000000000000000000000", "name": "read_file", "input": {"path": "big"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_hist_00000000000000000000000000000", "content": big_hist}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": cw1, "name": "read_file", "input": {"path": "1"}},
                    {"type": "tool_use", "id": cw_extra, "name": "read_file", "input": {"path": "e"}},
                    {"type": "tool_use", "id": cw2, "name": "read_file", "input": {"path": "2"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": cw1, "content": "ok1"},
                    {"type": "tool_result", "tool_use_id": cw_extra, "content": "oke"},
                    {"type": "tool_result", "tool_use_id": cw2, "content": "ok2"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(rw2.status, StatusCode::OK);
    {
        let cap = seen.lock().unwrap();
        let waf_req = &cap[cap.len() - 1];
        assert!(
            !waf_req.historical_result_texts.is_empty(),
            "historical tool result must remain present"
        );
        let fc_ids: Vec<&str> = waf_req
            .trailing_fc
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        let fr_ids: Vec<&str> = waf_req
            .trailing_fr
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(fc_ids.len(), 3);
        assert_eq!(fc_ids, fr_ids);
        assert!(
            fc_ids
                .iter()
                .all(|id| id.starts_with("call_") && id.len() == 37)
        );
    }

    // (c) Streaming Turn 1 followed IMMEDIATELY upon EOF (zero sleep!) by Turn 2.
    let (_es, _logs, rs) = build_single_gemini_runner("gem-st", addr, vec![], vec![]);
    let cs1 = "call_stream_settle_1111111111111111";
    scripted.lock().unwrap().push_back((
        vec![cs1.to_owned()],
        format!(
            concat!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                "{{\"functionCall\":{{\"id\":\"{cs1}\",\"name\":\"read_file\",\"args\":{{\"path\":\"s\"}}}}}}",
                "]}},\"finishReason\":\"STOP\"}}]}}\n\n",
                "event: kin_provider_result\n",
                "data: {{\"awaiting_tool_results\":true}}\n\n",
                "data: [DONE]\n\n"
            ),
            cs1 = cs1
        ),
    ));
    let UnifiedExecutionOutcome::Stream(s1) = rs
        .execute_unified(make_req(
            "req-st-s1",
            "sess-stream-order",
            true,
            serde_json::json!([{"role": "user", "content": "stream go"}]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected stream response");
    };
    let _ = collect_rx_bytes(s1.body_rx).await;
    // Zero sleep: continuation store MUST already contain cs1 right when EOF/[DONE] arrived!
    assert!(
        rs.gemini_tool_continuations()
            .resolve_by_call_ids(&[cs1.to_owned()])
            .is_some(),
        "continuation binding must be committed BEFORE [DONE] reaches client"
    );
    let stream_conv_a = seen.lock().unwrap().last().unwrap().conv_id.clone();

    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"stream done\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false,\"local_tool_drain\":true}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Immediate(s2) = rs
        .execute_unified(make_req(
            "req-st-s2",
            "sess-stream-order",
            false,
            serde_json::json!([
                {"role": "user", "content": "stream go"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": cs1, "name": "read_file", "input": {"path": "s"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": cs1, "content": "ok"}]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(s2.status, StatusCode::OK);
    assert_eq!(seen.lock().unwrap().last().unwrap().conv_id, stream_conv_a);
    server.abort();
}

pub(super) async fn gemini_partial_overlap_broken_batch_never_proactively_isolates_or_retries() {
    let pending_by_conv = Arc::new(Mutex::new(HashMap::new()));
    let pending_owner = Arc::new(Mutex::new(HashMap::new()));
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (addr, server) = spawn_ownership_guard_mock(
        Arc::clone(&pending_by_conv),
        Arc::clone(&pending_owner),
        Arc::clone(&scripted),
        Arc::clone(&seen),
    );
    let (_engine, log_sink, runner) = build_single_gemini_runner("gem-brk", addr, vec![], vec![]);
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_brk"),
        owner_id: Some(CompactString::const_new("user_brk")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, messages: serde_json::Value| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-brk-neg"));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    let c1 = "call_brk_1111111111111111111111111111111";
    let c2 = "call_brk_2222222222222222222222222222222";
    scripted.lock().unwrap().push_back((
        vec![c1.to_owned(), c2.to_owned()],
        format!(
            concat!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                "{{\"functionCall\":{{\"id\":\"{c1}\",\"name\":\"read_file\",\"args\":{{}}}}}},",
                "{{\"functionCall\":{{\"id\":\"{c2}\",\"name\":\"read_file\",\"args\":{{}}}}}}",
                "]}},\"finishReason\":\"STOP\"}}]}}\n\n",
                "event: kin_provider_result\n",
                "data: {{\"awaiting_tool_results\":true}}\n\n",
                "data: [DONE]\n\n"
            ),
            c1 = c1,
            c2 = c2
        ),
    ));
    let UnifiedExecutionOutcome::Immediate(r1) = runner
        .execute_unified(make_req(
            "req-brk-t1",
            serde_json::json!([{"role": "user", "content": "hi"}]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r1.status, StatusCode::OK);
    let conv_a = seen.lock().unwrap()[0].conv_id.clone();

    // Turn 2: partial overlap with c1 + orphan tool_result (no matching tool_use).
    let UnifiedExecutionOutcome::Immediate(r2) = runner
        .execute_unified(make_req(
            "req-brk-t2",
            serde_json::json!([
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c1, "name": "read_file", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c1, "content": "ok"},
                    {"type": "tool_result", "tool_use_id": "call_orphan_9999999999999999999999", "content": "stray"}
                ]}
            ]),
        ))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(r2.status, StatusCode::BAD_REQUEST);
    {
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 2, "broken partial-overlap batch must NOT retry");
        assert_eq!(cap[1].conv_id, conv_a);
        assert!(
            cap[1].trailing_fc.iter().any(|(_, id)| id == c1),
            "broken batch must NOT rewrite trailing call IDs: {:?}",
            cap[1].trailing_fc
        );
    }
    let usage_rows = log_sink.usage.lock().unwrap();
    let row = usage_rows
        .iter()
        .find(|u| u.request_id == "req-brk-t2")
        .expect("usage row for req-brk-t2");
    let tel: serde_json::Value =
        serde_json::from_str(row.error_details.as_deref().unwrap()).unwrap();
    let lt = &tel["gemini_lineage_telemetry"];
    assert_eq!(lt["trailing_tool_ids_isolated"], serde_json::json!(0));
    assert_eq!(lt["tool_validation"], serde_json::json!("broken_pairing"));
    assert!(lt["retry_salt"].is_null());
    server.abort();
}

pub(super) fn gemini_isolate_trailing_branch_ids_unit_edge_cases() {
    use crate::unified::isolate_trailing_branch_tool_call_ids;
    use gateway_ir::{AttemptDraft, FlatBlock, FlatItem};
    let parse_draft = |messages: serde_json::Value| -> AttemptDraft {
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": messages,
        });
        let raw = Bytes::from(serde_json::to_vec(&body).unwrap());
        let parsed = gateway_proto::convert::parse_inbound_normalized(
            &InboundEndpointKind::AnthropicMessages,
            &raw,
            &HeaderMap::new(),
        )
        .unwrap();
        AttemptDraft::from_shared(Arc::new(parsed))
    };
    let branch = "cs_111122223333444455556666";

    // 1. Valid 2-call trailing batch after an earlier historical batch.
    let mut draft = parse_draft(serde_json::json!([
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_hist_1", "name": "read_file", "input": {"path": "h"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_hist_1", "content": "hist"}
        ]},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_tail_a", "name": "read_file", "input": {"path": "a"}},
            {"type": "tool_use", "id": "call_tail_b", "name": "read_file", "input": {"path": "b"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_tail_a", "content": "ra"},
            {"type": "tool_result", "tool_use_id": "call_tail_b", "content": "rb"}
        ]}
    ]));
    let id_map_before = draft.id_map.clone();
    assert_eq!(isolate_trailing_branch_tool_call_ids(&mut draft, branch), 2);
    assert_eq!(
        draft.id_map.to_upstream_tool_id("call_tail_a"),
        id_map_before.to_upstream_tool_id("call_tail_a"),
        "draft.id_map must stay untouched"
    );
    let mut hist_ids = Vec::new();
    let mut tail_fc_ids = Vec::new();
    let mut tail_fr_ids = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        match &item.block {
            FlatBlock::ToolCall { call_id, .. } if idx <= 2 => hist_ids.push(call_id.clone()),
            FlatBlock::ToolResult { call_id, .. } if idx <= 2 => hist_ids.push(call_id.clone()),
            FlatBlock::ToolCall { call_id, .. } => tail_fc_ids.push(call_id.clone()),
            FlatBlock::ToolResult { call_id, .. } => tail_fr_ids.push(call_id.clone()),
            _ => {}
        }
    }
    assert_eq!(hist_ids, vec!["call_hist_1", "call_hist_1"]);
    assert_eq!(tail_fc_ids.len(), 2);
    assert_eq!(tail_fc_ids, tail_fr_ids);
    assert!(tail_fc_ids.iter().all(|id| {
        id.starts_with("call_") && id.len() == 37 && id != "call_tail_a" && id != "call_tail_b"
    }));

    let make_clean_two_call = || -> AttemptDraft {
        parse_draft(serde_json::json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_u1", "name": "read_file", "input": {}},
                {"type": "tool_use", "id": "call_u2", "name": "read_file", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_u1", "content": "r1"},
                {"type": "tool_result", "tool_use_id": "call_u2", "content": "r2"}
            ]}
        ]))
    };
    let make_clean_one_call = || -> AttemptDraft {
        parse_draft(serde_json::json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_one", "name": "read_file", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_one", "content": "r1"}
            ]}
        ]))
    };

    // 2. Duplicate trailing ToolCall ID -> fail-open (0, untouched).
    let mut dup_fc = make_clean_two_call();
    for idx in [1usize, 2] {
        if let FlatBlock::ToolCall { call_id, .. } = &mut dup_fc.items_mut()[idx].block {
            *call_id = "call_dup".to_owned();
        }
    }
    let before_dup_fc: Vec<FlatItem> = dup_fc.items().to_vec();
    assert_eq!(
        isolate_trailing_branch_tool_call_ids(&mut dup_fc, branch),
        0
    );
    assert_eq!(dup_fc.items().len(), before_dup_fc.len());
    assert!(
        matches!(&dup_fc.items()[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_dup")
    );

    // 3. Duplicate trailing ToolResult ID -> fail-open (0, untouched).
    let mut dup_fr = make_clean_two_call();
    for idx in [3usize, 4] {
        if let FlatBlock::ToolResult { call_id, .. } = &mut dup_fr.items_mut()[idx].block {
            *call_id = "call_u1".to_owned();
        }
    }
    assert_eq!(
        isolate_trailing_branch_tool_call_ids(&mut dup_fr, branch),
        0
    );
    assert!(
        matches!(&dup_fr.items()[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_u1")
    );

    // 4. Unpaired/orphan ToolResult -> fail-open (0, untouched).
    let mut orphan = make_clean_two_call();
    if let FlatBlock::ToolResult { call_id, .. } = &mut orphan.items_mut()[4].block {
        *call_id = "call_orphan".to_owned();
    }
    assert_eq!(
        isolate_trailing_branch_tool_call_ids(&mut orphan, branch),
        0
    );
    assert!(
        matches!(&orphan.items()[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_u1")
    );

    // 5. Synthetic `call_auto_1` ID -> fail-open (0, untouched).
    let mut synth = make_clean_one_call();
    if let FlatBlock::ToolCall { call_id, .. } = &mut synth.items_mut()[1].block {
        *call_id = "call_auto_1".to_owned();
    }
    if let FlatBlock::ToolResult { call_id, .. } = &mut synth.items_mut()[2].block {
        *call_id = "call_auto_1".to_owned();
    }
    assert_eq!(isolate_trailing_branch_tool_call_ids(&mut synth, branch), 0);
    assert!(
        matches!(&synth.items()[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_auto_1")
    );

    // 6. Empty call_id -> fail-open (0, untouched).
    let mut empty_id = make_clean_one_call();
    if let FlatBlock::ToolCall { call_id, .. } = &mut empty_id.items_mut()[1].block {
        call_id.clear();
    }
    if let FlatBlock::ToolResult { call_id, .. } = &mut empty_id.items_mut()[2].block {
        call_id.clear();
    }
    assert_eq!(
        isolate_trailing_branch_tool_call_ids(&mut empty_id, branch),
        0
    );
    assert!(
        matches!(&empty_id.items()[1].block, FlatBlock::ToolCall { call_id, .. } if call_id.is_empty())
    );

    // 7. Trailing plain user text (no trailing tool results) -> fail-open (0).
    let mut plain_tail = parse_draft(serde_json::json!([
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": "hello"},
        {"role": "user", "content": "next"}
    ]));
    assert_eq!(
        isolate_trailing_branch_tool_call_ids(&mut plain_tail, branch),
        0
    );
}

pub(super) fn gemini_lineage_avoid_conv_id_fallback_and_prefix_route_idless_continuation() {
    use crate::unified::derive_branched_gemini_conversation_id;
    use gateway_ir::{FlatBlock, FlatItem};
    let parse_items = |messages: serde_json::Value| -> Vec<FlatItem> {
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": false,
            "max_tokens": 128,
            "messages": messages,
        });
        let raw = Bytes::from(serde_json::to_vec(&body).unwrap());
        gateway_proto::convert::parse_inbound_normalized(
            &InboundEndpointKind::AnthropicMessages,
            &raw,
            &HeaderMap::new(),
        )
        .unwrap()
        .items
    };

    let base = "cs_aabbccdd0011223344556677";
    let acct = "acct-fb";
    let shared_items = parse_items(serde_json::json!([
        {"role": "user", "content": "fallback trigger"}
    ]));
    let full_digest = compute_gemini_items_lineage_digest(&shared_items).unwrap();

    // (a) Regular fallback path (`force_branch_salt = None`) skips `avoid_conv_id`.
    let store = GeminiConversationLineageStore::new();
    store.mark_conv_conflicted(acct, base, base);
    let mut occupied = std::collections::HashSet::new();
    for s in 0..=32u8 {
        let cand = derive_branched_gemini_conversation_id(base, &full_digest, s);
        store.mark_conv_conflicted(acct, base, &cand);
        occupied.insert(cand);
    }
    let first_fb = derive_branched_gemini_conversation_id(base, &format!("{full_digest}:seq1"), 0);
    let res = store.resolve_conversation_id(
        acct,
        base,
        &shared_items,
        true,
        false,
        &[],
        0,
        None,
        Some(&first_fb),
    );
    assert!(res.branched && res.fresh_branch);
    assert_ne!(
        res.routed_conv_id, first_fb,
        "regular fallback must enforce avoid_conv_id"
    );
    assert!(!occupied.contains(&res.routed_conv_id));
    drop(res.inflight_guard);

    // (b) `force_branch_salt` fallback path also skips `avoid_conv_id`.
    let store_salt = GeminiConversationLineageStore::new();
    store_salt.mark_conv_conflicted(acct, base, base);
    let mut occupied_salt = std::collections::HashSet::new();
    for s in 1..=33u8 {
        let cand = derive_branched_gemini_conversation_id(base, &full_digest, s);
        store_salt.mark_conv_conflicted(acct, base, &cand);
        occupied_salt.insert(cand);
    }
    let first_salt_fb =
        derive_branched_gemini_conversation_id(base, &format!("{full_digest}:seq1"), 1);
    let res_salt = store_salt.resolve_conversation_id(
        acct,
        base,
        &shared_items,
        true,
        false,
        &[],
        0,
        Some(1),
        Some(&first_salt_fb),
    );
    assert!(res_salt.branched && res_salt.fresh_branch);
    assert_ne!(
        res_salt.routed_conv_id, first_salt_fb,
        "force_branch_salt fallback must enforce avoid_conv_id"
    );
    assert!(!occupied_salt.contains(&res_salt.routed_conv_id));
    drop(res_salt.inflight_guard);

    // (c) `lookup_prefix_route_conv_id` resolves a settled branch for id-less continuation.
    let branch_b = "cs_11223344556677889900aabb";
    let prefix_req_items = parse_items(serde_json::json!([
        {"role": "user", "content": "start"}
    ]));
    let resp_blocks = vec![FlatBlock::Text {
        text: "branched reply".to_owned(),
        signature: None,
        phase: None,
    }];
    store.record_settled_turn(
        acct,
        base,
        branch_b,
        &prefix_req_items,
        &resp_blocks,
        &[],
        false,
    );
    let followup_items = parse_items(serde_json::json!([
        {"role": "user", "content": "start"},
        {"role": "assistant", "content": "branched reply"},
        {"role": "user", "content": "follow up without id"}
    ]));
    assert_eq!(
        store.lookup_prefix_route_conv_id(acct, base, &followup_items),
        Some(branch_b.to_owned())
    );
    store.mark_conv_conflicted(acct, base, branch_b);
    assert_eq!(
        store.lookup_prefix_route_conv_id(acct, base, &followup_items),
        None,
        "conflicted branch must not be returned by lookup_prefix_route_conv_id"
    );

    // (d) 64-step exhaustion + active inflight guard -> bounded UUID v4 fallback.
    let store_exhaust = GeminiConversationLineageStore::new();
    store_exhaust.mark_conv_conflicted(acct, base, base);
    let mut occupied_all = std::collections::HashSet::new();
    for s in 0..=32u8 {
        let cand = derive_branched_gemini_conversation_id(base, &full_digest, s);
        store_exhaust.mark_conv_conflicted(acct, base, &cand);
        occupied_all.insert(cand);
    }
    for seq in 1..=63u64 {
        let cand =
            derive_branched_gemini_conversation_id(base, &format!("{full_digest}:seq{seq}"), 0);
        store_exhaust.mark_conv_conflicted(acct, base, &cand);
        occupied_all.insert(cand);
    }
    let seq64_cand =
        derive_branched_gemini_conversation_id(base, &format!("{full_digest}:seq64"), 0);
    let _seq64_inflight = store_exhaust
        .reserve_conv_inflight(acct, &seq64_cand)
        .expect("reserve seq64 inflight");
    occupied_all.insert(seq64_cand.clone());
    let res_uuid = store_exhaust.resolve_conversation_id(
        acct,
        base,
        &shared_items,
        true,
        false,
        &[],
        0,
        None,
        Some(&seq64_cand),
    );
    assert!(res_uuid.branched && res_uuid.fresh_branch);
    assert!(
        res_uuid.routed_conv_id.starts_with("cs_") && res_uuid.routed_conv_id.len() == 27,
        "exhausted 64-step fallback must mint cs_<24hex> UUID: {}",
        res_uuid.routed_conv_id
    );
    assert_ne!(res_uuid.routed_conv_id, seq64_cand);
    assert!(!occupied_all.contains(&res_uuid.routed_conv_id));
    drop(res_uuid.inflight_guard);
    drop(_seq64_inflight);
}

pub(super) async fn gemini_cold_start_400_sse_error_retries_both_nonstream_and_stream_paths() {
    let pending_by_conv = Arc::new(Mutex::new(HashMap::<String, Vec<String>>::new()));
    let pending_owner = Arc::new(Mutex::new(HashMap::<String, String>::new()));
    let scripted = Arc::new(Mutex::new(std::collections::VecDeque::<(
        Vec<String>,
        String,
    )>::new()));
    let seen = Arc::new(Mutex::new(Vec::<OwnershipSeenReq>::new()));

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();
    let srv_by_conv = Arc::clone(&pending_by_conv);
    let srv_owner = Arc::clone(&pending_owner);
    let srv_scripted = Arc::clone(&scripted);
    let srv_seen = Arc::clone(&seen);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let pending_by_conv = Arc::clone(&srv_by_conv);
            let pending_owner = Arc::clone(&srv_owner);
            let scripted = Arc::clone(&srv_scripted);
            let seen = Arc::clone(&srv_seen);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let pending_by_conv = Arc::clone(&pending_by_conv);
                    let pending_owner = Arc::clone(&pending_owner);
                    let scripted = Arc::clone(&scripted);
                    let seen = Arc::clone(&seen);
                    async move {
                        let reset_hdr = req
                            .headers()
                            .get("x-craggemini-session-reset")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        let conv_id = req_json
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let (trailing_fc, trailing_fr, historical_result_texts) =
                            extract_trailing_fc_fr(&req_json);
                        seen.lock().unwrap().push(OwnershipSeenReq {
                            conv_id: conv_id.clone(),
                            reset_hdr,
                            trailing_fc,
                            trailing_fr: trailing_fr.clone(),
                            historical_result_texts,
                        });
                        let fr_ids: Vec<String> = trailing_fr
                            .iter()
                            .map(|(_, id)| id.clone())
                            .filter(|id| !id.is_empty())
                            .collect();
                        let reject = {
                            let by_conv = pending_by_conv.lock().unwrap();
                            let owner = pending_owner.lock().unwrap();
                            fr_ids
                                .iter()
                                .any(|id| owner.get(id).is_some_and(|o| o != &conv_id))
                                || by_conv.get(&conv_id).is_some_and(|exp| {
                                    let mut a = fr_ids.clone();
                                    let mut b = exp.clone();
                                    a.sort();
                                    b.sort();
                                    a != b
                                })
                        };
                        if reject {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        b"event: error\ndata: {\"error\":{\"code\":\"unmatched_tool_result\",\"status\":400,\"message\":\"tool results do not belong to the requested conversation\"}}\n\n",
                                    )))
                                    .unwrap(),
                            );
                        }
                        let (new_pending, body) = scripted.lock().unwrap().pop_front().unwrap();
                        if !new_pending.is_empty() {
                            pending_by_conv
                                .lock()
                                .unwrap()
                                .insert(conv_id.clone(), new_pending.clone());
                            let mut owner = pending_owner.lock().unwrap();
                            for id in new_pending {
                                owner.insert(id, conv_id.clone());
                            }
                        }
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

    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_sse_err"),
        owner_id: Some(CompactString::const_new("user_sse_err")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, sess: &'static str, stream: bool, c1: &str, c2: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static(sess));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": stream,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "Inspect"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": c1, "name": "read_file", "input": {"path": "a"}},
                    {"type": "tool_use", "id": c2, "name": "read_file", "input": {"path": "b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": c1, "content": "ok1"},
                    {"type": "tool_result", "tool_use_id": c2, "content": "ok2"}
                ]}
            ],
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    // (a) Non-stream SSE collection retry site (`unified.rs:3911`).
    let (_e1, log1, r1) = build_single_gemini_runner("gem-sse-ns", addr, vec![], vec![]);
    let c_ns_1 = "call_ns_sse_111111111111111111111111";
    let c_ns_2 = "call_ns_sse_222222222222222222222222";
    pending_by_conv
        .lock()
        .unwrap()
        .insert("cs_other_ns".to_owned(), vec![c_ns_1.to_owned()]);
    pending_owner
        .lock()
        .unwrap()
        .insert(c_ns_1.to_owned(), "cs_other_ns".to_owned());
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ns sse healed\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Immediate(resp_ns) = r1
        .execute_unified(make_req("req-sse-ns", "sess-sse-ns", false, c_ns_1, c_ns_2))
        .await
        .unwrap()
    else {
        panic!("expected immediate response");
    };
    assert_eq!(resp_ns.status, StatusCode::OK);
    let ns_hop1;
    {
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 2);
        ns_hop1 = cap[0].conv_id.clone();
        let h2 = &cap[1];
        assert_ne!(h2.conv_id, ns_hop1);
        assert!(h2.reset_hdr.is_none());
        let fc_ids: Vec<&str> = h2.trailing_fc.iter().map(|(_, id)| id.as_str()).collect();
        let fr_ids: Vec<&str> = h2.trailing_fr.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(fc_ids.len(), 2);
        assert_eq!(fc_ids, fr_ids);
        assert!(
            fc_ids.iter().all(|id| id.starts_with("call_")
                && id.len() == 37
                && *id != c_ns_1
                && *id != c_ns_2)
        );
    }
    {
        let rows = log1.usage.lock().unwrap();
        let ed = rows[0].error_details.as_deref().unwrap();
        assert!(!ed.contains(c_ns_1) && !ed.contains(&ns_hop1));
        let v: serde_json::Value = serde_json::from_str(ed).unwrap();
        let tel = &v["gemini_lineage_telemetry"];
        assert_eq!(tel["retry_salt"], serde_json::json!(1));
        assert_eq!(tel["trailing_tool_ids_isolated"], serde_json::json!(2));
        assert_eq!(
            tel["hop1_state_mismatch_error"],
            serde_json::json!("tool_results_wrong_conversation")
        );
        assert!(
            tel["hop1_account_hash"]
                .as_str()
                .is_some_and(|s| s.len() == 12)
        );
    }

    // (b) Pre-commit SSE streaming retry site (`unified.rs:4845`).
    let (_e2, log2, r2) = build_single_gemini_runner("gem-sse-st", addr, vec![], vec![]);
    let c_st_1 = "call_st_sse_111111111111111111111111";
    let c_st_2 = "call_st_sse_222222222222222222222222";
    pending_by_conv
        .lock()
        .unwrap()
        .insert("cs_other_st".to_owned(), vec![c_st_1.to_owned()]);
    pending_owner
        .lock()
        .unwrap()
        .insert(c_st_1.to_owned(), "cs_other_st".to_owned());
    scripted.lock().unwrap().push_back((
        vec![],
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"st sse healed\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned(),
    ));
    let UnifiedExecutionOutcome::Stream(resp_st) = r2
        .execute_unified(make_req("req-sse-st", "sess-sse-st", true, c_st_1, c_st_2))
        .await
        .unwrap()
    else {
        panic!("expected stream response");
    };
    let stream_text = String::from_utf8(collect_rx_bytes(resp_st.body_rx).await).unwrap();
    assert!(stream_text.contains("st sse healed"), "{stream_text}");
    let st_hop1;
    {
        let cap = seen.lock().unwrap();
        assert_eq!(cap.len(), 4);
        st_hop1 = cap[2].conv_id.clone();
        let h2 = &cap[3];
        assert_ne!(h2.conv_id, st_hop1);
        assert!(h2.reset_hdr.is_none());
        let fc_ids: Vec<&str> = h2.trailing_fc.iter().map(|(_, id)| id.as_str()).collect();
        let fr_ids: Vec<&str> = h2.trailing_fr.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(fc_ids.len(), 2);
        assert_eq!(fc_ids, fr_ids);
        assert!(
            fc_ids.iter().all(|id| id.starts_with("call_")
                && id.len() == 37
                && *id != c_st_1
                && *id != c_st_2)
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        if !log2.usage.lock().unwrap().is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let rows = log2.usage.lock().unwrap();
        let ed = rows[0].error_details.as_deref().unwrap();
        assert!(!ed.contains(c_st_1) && !ed.contains(&st_hop1));
        let v: serde_json::Value = serde_json::from_str(ed).unwrap();
        let tel = &v["gemini_lineage_telemetry"];
        assert_eq!(tel["retry_salt"], serde_json::json!(1));
        assert_eq!(tel["trailing_tool_ids_isolated"], serde_json::json!(2));
        assert_eq!(
            tel["hop1_state_mismatch_error"],
            serde_json::json!("tool_results_wrong_conversation")
        );
        assert!(
            tel["hop1_account_hash"]
                .as_str()
                .is_some_and(|s| s.len() == 12)
        );
    }
    server.abort();
}

pub(super) async fn gemini_stream_terminal_disconnect_marks_conv_conflicted_and_clears_continuation()
 {
    let seen_convs = Arc::new(Mutex::new(Vec::<String>::new()));
    let call_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cs_disc = "call_disc_11111111111111111111111111";

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = TcpListener::from_std(std_listener).unwrap();
    let srv_seen = Arc::clone(&seen_convs);
    let srv_idx = Arc::clone(&call_idx);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen_convs = Arc::clone(&srv_seen);
            let call_idx = Arc::clone(&srv_idx);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let seen_convs = Arc::clone(&seen_convs);
                    let call_idx = Arc::clone(&call_idx);
                    async move {
                        let req_bytes = http_body_util::BodyExt::collect(req.into_body())
                            .await
                            .unwrap()
                            .to_bytes();
                        let req_json: serde_json::Value =
                            serde_json::from_slice(&req_bytes).unwrap();
                        let conv_id = req_json
                            .get("conversation_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        seen_convs.lock().unwrap().push(conv_id);
                        let n = call_idx.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = if n == 0 {
                            format!(
                                concat!(
                                    "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[",
                                    "{{\"functionCall\":{{\"id\":\"{cs_disc}\",\"name\":\"read_file\",\"args\":{{\"path\":\"x\"}}}}}}",
                                    "]}},\"finishReason\":\"STOP\"}}],",
                                    "\"usageMetadata\":{{\"promptTokenCount\":321,\"candidatesTokenCount\":7,\"totalTokenCount\":328}}}}\n\n",
                                    "event: kin_provider_result\n",
                                    "data: {{\"awaiting_tool_results\":true}}\n\n",
                                    "data: [DONE]\n\n"
                                ),
                                cs_disc = cs_disc
                            )
                        } else {
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"retry ok\"}]},\"finishReason\":\"STOP\"}]}\n\nevent: kin_provider_result\ndata: {\"awaiting_tool_results\":false}\n\ndata: [DONE]\n\n".to_owned()
                        };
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

    let node_id = "gem-disc";
    let node_key = format!("gemini_env:{node_id}");
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-gem-disc"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: CompactString::from(node_key.as_str()),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::from(node_id),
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
                codex_trust_theta: None,
                codex_plan_kappa: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_gemini__"),
                members: vec![PoolMemberConfig {
                    node_key: CompactString::from(node_key.as_str()),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::from(node_id),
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
        node_id.to_owned(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::from(node_id),
            node_key: CompactString::from(node_key.as_str()),
            dataplane: CompactString::const_new("http_mock"),
            account_id: Some(CompactString::from(node_id)),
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
            stream_channel_capacity: 1,
            ..Default::default()
        },
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_disc"),
        owner_id: Some(CompactString::const_new("user_disc")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        rate_multiplier: 1.0,
        ..Default::default()
    };
    let make_req = |req_id: &str, stream: bool| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("sess-disc"));
        let body = serde_json::json!({
            "model": "gemini-3-pro",
            "stream": stream,
            "max_tokens": 128,
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "trigger disconnect"}],
        });
        UnifiedRequestContext {
            request_id: CompactString::from(req_id),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        }
    };

    // With `stream_channel_capacity: 1` and a full SSE body, `first_bytes` fills the 1/1 slot
    // and the terminal frame (`encoder.finish()`) parks deterministically inside
    // `tx.reserve().await` BEFORE committing continuation/lineage.
    let UnifiedExecutionOutcome::Stream(s1) = runner
        .execute_unified(make_req("req-disc-1", true))
        .await
        .unwrap()
    else {
        panic!("expected stream response");
    };
    let seen_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while seen_convs.lock().unwrap().is_empty() && tokio::time::Instant::now() < seen_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let conv_a = seen_convs.lock().unwrap()[0].clone();
    assert!(
        runner
            .gemini_tool_continuations()
            .resolve_by_call_ids(&[cs_disc.to_owned()])
            .is_none(),
        "continuation must NOT be exposed before tx.reserve() succeeds"
    );

    // A concurrent lineage resolution while `s1` is parked in `tx.reserve().await` must NOT
    // collide with uncommitted `conv_a` (its inflight lineage lease is still held even though
    // `stream_tasks` has not committed yet).
    let probe_items = gateway_proto::convert::parse_inbound_normalized(
        &InboundEndpointKind::AnthropicMessages,
        &Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "gemini-3-pro",
                "stream": false,
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "trigger disconnect"}],
            }))
            .unwrap(),
        ),
        &HeaderMap::new(),
    )
    .unwrap()
    .items;
    let conc_res = runner
        .gemini_conversation_lineage()
        .resolve_conversation_id(
            node_id,
            &conv_a,
            &probe_items,
            true,
            false,
            &[],
            0,
            None,
            None,
        );
    assert!(conc_res.branched);
    assert_ne!(
        conc_res.routed_conv_id, conv_a,
        "concurrent lineage resolution must branch away while conv_a is parked in tx.reserve()"
    );
    drop(conc_res.inflight_guard);

    // Drop `body_rx` without reading so `tx.reserve().await` wakes with `Err`, skipping commit
    // and marking `conv_a` conflicted.
    drop(s1.body_rx);
    tokio::time::sleep(Duration::from_millis(80)).await;

    {
        let usage = log_sink.usage.lock().unwrap();
        let row = usage
            .iter()
            .find(|row| row.request_id == "req-disc-1")
            .expect("a turn the upstream finished must be logged when the client is gone");
        assert_eq!(row.status, Some(499));
        assert_eq!((row.input_tokens, row.output_tokens), (321, 7));
    }

    let UnifiedExecutionOutcome::Immediate(r_after) = runner
        .execute_unified(make_req("req-disc-after-drop", false))
        .await
        .unwrap()
    else {
        panic!("expected immediate response after drop");
    };
    assert_eq!(r_after.status, StatusCode::OK);
    let conv_after = seen_convs.lock().unwrap()[1].clone();
    assert_ne!(
        conv_after, conv_a,
        "retrying prior history after terminal disconnect must branch away from conflicted conv_a"
    );
    assert!(
        runner
            .gemini_tool_continuations()
            .resolve_by_call_ids(&[cs_disc.to_owned()])
            .is_none(),
        "continuation store must remain clear of cs_disc"
    );
    server.abort();
}

/// The connection breaks after `[DONE]` but before the clean EOF. The answer is complete, so the
/// client still gets its stop reason, while the unsettled conversation must not be resumed.
pub(super) async fn gemini_stream_lost_after_stop_keeps_stop_reason_without_continuation() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let call_id = "call_lost_eof_1111111111111111111111";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = vec![0u8; 256 * 1024];
            let _ = stream.read(&mut buf).await;
            let body = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"functionCall\":{{\"id\":\"{call_id}\",\"name\":\"read_file\",\"args\":{{}}}}}}]}},\"finishReason\":\"STOP\"}}]}}\n\nevent: kin_provider_result\ndata: {{\"awaiting_tool_results\":true}}\n\ndata: [DONE]\n\n"
            );
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
                body.len() + 100
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(body.as_bytes()).await;
        }
    });
    let (_engine, _log_sink, runner) = build_single_gemini_runner("gem-lost", addr, vec![], vec![]);
    let mut headers = HeaderMap::new();
    headers.insert("x-session-id", HeaderValue::from_static("sess-lost-eof"));
    let body = serde_json::json!({
        "model": "gemini-3-pro",
        "stream": true,
        "max_tokens": 128,
        "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": "read it"}],
    });
    let UnifiedExecutionOutcome::Stream(resp) = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-lost-eof"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak_lost"),
                owner_id: Some(CompactString::const_new("user_lost")),
                role: CompactString::const_new("user"),
                status: CompactString::const_new("active"),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
                rate_multiplier: 1.0,
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected stream response");
    };
    let wire = String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap();
    assert!(wire.contains("\"stop_reason\":\"tool_use\""), "{wire}");
    assert!(
        runner
            .gemini_tool_continuations()
            .resolve_by_call_ids(&[call_id.to_owned()])
            .is_none()
    );
    server.abort();
}

#[test]
fn gemini_idless_tool_history_strict_name_pairing_and_mismatch_classifier() {
    use crate::{
        DraftToolHistoryValidation, unified::classify_craggemini_stateful_tool_mismatch_400,
        validate_gemini_tool_history_strictly_paired,
    };
    use gateway_ir::{AttemptDraft, WireProtocol};

    assert_eq!(
        classify_craggemini_stateful_tool_mismatch_400(
            400,
            None,
            "a tool batch requires one result for each pending tool call",
            None,
        ),
        Some("tool_batch_count_mismatch")
    );
    assert_eq!(
        classify_craggemini_stateful_tool_mismatch_400(
            400,
            None,
            "tool results do not match the suspended session",
            None,
        ),
        Some("suspended_session_mismatch")
    );

    let parse_and_validate = |body: serde_json::Value| {
        let endpoint = InboundEndpointKind::Gemini {
            path_and_query: "/v1beta/models/gemini-4-neon:streamGenerateContent".to_owned(),
        };
        let raw = Bytes::from(serde_json::to_vec(&body).unwrap());
        let flat =
            gateway_proto::convert::parse_inbound_normalized(&endpoint, &raw, &HeaderMap::new())
                .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(flat));
        validate_gemini_tool_history_strictly_paired(WireProtocol::Gemini, Some(&body), &draft)
    };

    // Properly paired id-less Gemini parallel tool calls (including duplicate names)
    let paired = parse_and_validate(serde_json::json!({
        "contents": [
            {"role": "user", "parts": [{"text": "inspect repo"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "exec_command", "args": {"cmd": "ls"}}},
                {"functionCall": {"name": "exec_command", "args": {"cmd": "pwd"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "exec_command", "response": {"out": "a"}}},
                {"functionResponse": {"name": "exec_command", "response": {"out": "b"}}}
            ]}
        ]
    }));
    assert_eq!(
        paired,
        DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds
    );
    assert!(paired.allows_stateful_branch_recovery(WireProtocol::Gemini));
    assert!(!paired.allows_stateful_branch_recovery(WireProtocol::Anthropic));

    // Missing 1 of 2 id-less functionResponse => BrokenToolPairing (never allow recovery)
    let missing = parse_and_validate(serde_json::json!({
        "contents": [
            {"role": "user", "parts": [{"text": "inspect repo"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "exec_command", "args": {"cmd": "ls"}}},
                {"functionCall": {"name": "exec_command", "args": {"cmd": "pwd"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "exec_command", "response": {"out": "a"}}}
            ]}
        ]
    }));
    assert_eq!(missing, DraftToolHistoryValidation::BrokenToolPairing);
    assert!(!missing.allows_stateful_branch_recovery(WireProtocol::Gemini));

    // Name mismatch in id-less functionResponse => BrokenToolPairing
    let wrong_name = parse_and_validate(serde_json::json!({
        "contents": [
            {"role": "user", "parts": [{"text": "inspect repo"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "exec_command", "args": {"cmd": "ls"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "apply_patch", "response": {"out": "a"}}}
            ]}
        ]
    }));
    assert_eq!(wrong_name, DraftToolHistoryValidation::BrokenToolPairing);
    assert!(!wrong_name.allows_stateful_branch_recovery(WireProtocol::Gemini));
}
