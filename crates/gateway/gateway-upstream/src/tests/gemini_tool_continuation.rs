use super::*;

#[test]
fn gemini_continuation_requires_one_idle_owner_and_a_complete_batch() {
    let store = crate::unified::GeminiToolContinuationStore::new();
    let scoped = store.scoped(Some("user:one"), "pool", "key", "session");
    let call = |id: &str| gateway_platform::gemini_native::GeminiObservedToolCall {
        call_id: id.to_owned(),
        raw_call_id: Some(format!("raw_{id}")),
        name: "read".into(),
    };
    let ids = ["raw_second".to_owned(), "first".to_owned()];
    let batch = [call("first"), call("second")];
    scoped.record("a", "conv_one", None, "parent", &batch, &[]);
    assert!(scoped.resolve_by_call_ids(&ids[..1]).is_none());
    assert!(
        scoped
            .resolve_by_call_ids(&["first".into(), "raw_first".into()])
            .is_none()
    );
    for other in [
        store.scoped(Some("user:two"), "pool", "key", "session"),
        store.scoped(Some("user:one"), "pool", "other", "session"),
    ] {
        assert!(other.resolve_by_call_ids(&ids).is_none());
        other.record("b", "conv_two", None, "other", &batch, &[]);
        assert_eq!(other.resolve_by_call_ids(&ids).unwrap().account_id, "b");
    }
    assert_eq!(
        scoped.resolve_by_call_ids(&ids).unwrap().conversation_id,
        "conv_one"
    );
    let other = store.scoped(Some("user:one"), "pool", "key", "other");
    assert!(other.resolve_by_call_ids(&ids).is_none());
    let anonymous = store.scoped(Some("user:one"), "pool", "key", "");
    assert_eq!(
        anonymous.resolve_by_call_ids(&ids).unwrap().conversation_id,
        "conv_one"
    );
    other.record("a", "conv_other", None, "other", &batch, &[]);
    assert!(anonymous.resolve_by_call_ids(&ids).is_none());
    assert!(other.resolve_by_call_ids(&ids).is_none());
    scoped.record("a", "conv_two", None, "other", &[call("first")], &[]);
    assert!(scoped.resolve_by_call_ids(&ids).is_none());
    assert!(scoped.resolve_by_call_ids(&ids[1..]).is_none());

    let lineage = crate::unified::GeminiConversationLineageStore::default();
    let lease = lineage.reserve_conv_inflight("a", "conv_one").unwrap();
    assert!(lineage.reserve_conv_inflight("a", "conv_one").is_none());
    assert_ne!(
        lineage
            .resolve_conversation_id("a", "conv_one", &[], false, true, &ids[..1], 1, None)
            .routed_conv_id,
        "conv_one"
    );
    drop(lease);
    assert!(lineage.reserve_conv_inflight("a", "conv_one").is_some());
    lineage.mark_conv_conflicted("a", "conv_one", "conv_one");
    assert!(lineage.reserve_conv_inflight("a", "conv_one").is_none());
}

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
    let release_eof = Arc::new(tokio::sync::Notify::new());
    let server_eof = release_eof.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let server_eof = server_eof.clone();
            let scripted = Arc::clone(&srv_scripted);
            let captured = Arc::clone(&srv_captured);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let server_eof = server_eof.clone();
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
                        let hold = reply.sse_body.contains("call_a1");
                        let frames =
                            futures_util::stream::unfold(Some(reply.sse_body), move |body| {
                                let server_eof = server_eof.clone();
                                async move {
                                    if let Some(body) = body {
                                        return Some((
                                            Ok::<_, Infallible>(Frame::data(Bytes::from(body))),
                                            None,
                                        ));
                                    }
                                    if hold {
                                        server_eof.notified().await;
                                    }
                                    None
                                }
                            });
                        Ok::<_, Infallible>(builder.body(StreamBody::new(frames)).unwrap())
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
    let mut first_rx = s1.body_rx;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(chunk) = first_rx.recv().await {
            if String::from_utf8_lossy(&chunk).contains("message_stop") {
                return;
            }
        }
        panic!("missing terminal frame");
    })
    .await
    .unwrap();
    let active = captured.lock().unwrap()[0]
        .envelope_conv_id
        .clone()
        .unwrap();
    assert!(
        runner
            .gemini_conversation_lineage()
            .reserve_conv_inflight("gem-a", &active)
            .is_none()
    );
    assert_eq!(engine.health().active_leases, 1);

    // Turn 2 (header-based local_tool_drain, stateless caller)
    let continuation = runner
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
        });
    tokio::pin!(continuation);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut continuation)
            .await
            .is_err()
    );
    assert_eq!(captured.lock().unwrap().len(), 1);
    release_eof.notify_one();
    let _ = collect_rx_bytes(first_rx).await;
    assert_eq!(log_sink.usage.lock().unwrap().len(), 1);
    assert_eq!(log_sink.attempts.lock().unwrap().len(), 1);
    assert_eq!(auth_store.deltas.lock().unwrap().len(), 1);
    assert_eq!(log_sink.merges.lock().unwrap().len(), 0);
    let out2 = tokio::time::timeout(Duration::from_secs(2), continuation)
        .await
        .unwrap()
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
            .scoped(Some("user:user_1"), "__virtual_gemini__", "ak_gem_cont", "")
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
    let output = collect_rx_bytes(rs1.body_rx).await;
    let previous_id = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .find_map(|event| event["response"]["id"].as_str().map(str::to_owned))
        .unwrap();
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
                    "previous_response_id": previous_id,
                    "input": [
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
        captured
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .envelope_conv_id
            .as_deref(),
        Some("conv_resp_1")
    );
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
        runner
            .gemini_tool_continuations()
            .scoped(Some("user:user_1"), "__virtual_gemini__", "ak_neg", "")
            .record(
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
            enabled_platforms: EnabledTargetPlatforms::all(),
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
    #[derive(Default)]
    struct SettleAtAdmission {
        pending: Mutex<
            Option<(
                crate::unified::GeminiToolContinuationStore,
                crate::unified::GeminiToolContinuationEntry,
            )>,
        >,
    }

    #[async_trait]
    impl PreDispatchGate for SettleAtAdmission {
        async fn evaluate(
            &self,
            _: &PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, RiskError> {
            Ok(PreDispatchDecision::Allow)
        }

        fn evaluate_admission(&self, _: &PreDispatchInput<'_>) -> Option<PreDispatchDecision> {
            // Admission runs after ingress looks up the IDs and before the attempt is built.
            if let Some((store, batch)) = self.pending.lock().unwrap().take() {
                store.record(
                    &batch.account_id,
                    &batch.conversation_id,
                    batch.session_id.as_deref(),
                    &batch.parent_request_id,
                    &batch.pending_tool_calls,
                    &[],
                );
            }
            None
        }
    }

    #[derive(Debug, Clone)]
    struct SeenReq {
        conv_id: String,
        reset_hdr: Option<String>,
    }

    #[derive(Clone, Copy)]
    enum MismatchMode {
        Http400Batch,
        PreCommitSseNoMatch,
        Ownership,
        ResumeAfterFailover,
        LateBinding,
        DifferentAccount,
        DifferentSession,
    }

    for (stream, mode) in [
        (false, MismatchMode::Http400Batch),
        (true, MismatchMode::Http400Batch),
        (false, MismatchMode::PreCommitSseNoMatch),
        (true, MismatchMode::PreCommitSseNoMatch),
        (false, MismatchMode::ResumeAfterFailover),
        (false, MismatchMode::LateBinding),
        (false, MismatchMode::DifferentAccount),
        (false, MismatchMode::DifferentSession),
        (false, MismatchMode::Ownership),
    ] {
        let failover = matches!(
            mode,
            MismatchMode::ResumeAfterFailover
                | MismatchMode::LateBinding
                | MismatchMode::DifferentAccount
                | MismatchMode::DifferentSession
        );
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
                            let first_account = req.uri().path().contains("/accounts/gem-first/");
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
                            let ownership_error = br#"{"error":{"code":400,"message":"tool results do not belong to the requested conversation","details":[{"reason":"unmatched_tool_result"}]}}"#;
                            if failover {
                                let seen = seen.lock().unwrap();
                                let (status, content_type, body) = if first_account {
                                    (429, "application/json", Bytes::from_static(br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#))
                                } else if seen.len() == 2 {
                                    (200, "text/event-stream", Bytes::from_static(concat!(
                                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_cold_1\",\"name\":\"read_file\",\"args\":{\"path\":\"foo.rs\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
                                        "event: kin_provider_result\ndata: {\"awaiting_tool_results\":true}\n\ndata: [DONE]\n\n"
                                    ).as_bytes()))
                                } else if seen.get(1).is_some_and(|prior| conv_id == prior.conv_id)
                                {
                                    (200, "text/event-stream", Bytes::from_static(b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n"))
                                } else {
                                    (400, "application/json", Bytes::from_static(ownership_error))
                                };
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header("content-type", content_type)
                                        .body(http_body_util::Full::new(body))
                                        .unwrap(),
                                );
                            }
                            if conv_id == stale_base {
                                return match mode {
                                    MismatchMode::Ownership => Ok(Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .header("content-type", "application/json")
                                        .body(http_body_util::Full::new(Bytes::from_static(ownership_error)))
                                        .unwrap()),
                                    MismatchMode::ResumeAfterFailover | MismatchMode::LateBinding | MismatchMode::DifferentAccount | MismatchMode::DifferentSession => unreachable!(),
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
        let mut bootstrap = BootstrapRequest {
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
        };
        if failover {
            let snap = &mut bootstrap.config_snapshot;
            let mut first = snap.nodes[0].clone();
            first.node_id = "gem-first".into();
            first.node_key = "gemini_env:gem-first".into();
            let mut member = snap.pools[0].members[0].clone();
            member.node_id = first.node_id.clone();
            member.node_key = first.node_key.clone();
            snap.nodes[0].weight_tier = 5;
            snap.pools[0].members[0].weight_tier_override = Some(5);
            snap.nodes.push(first);
            snap.pools[0].members.push(member);
            let mut replacement = snap.nodes[0].clone();
            replacement.node_id = "gem-replacement".into();
            replacement.node_key = "gemini_env:gem-replacement".into();
            replacement.enabled = false;
            let mut member = snap.pools[0].members[0].clone();
            member.node_id = replacement.node_id.clone();
            member.node_key = replacement.node_key.clone();
            snap.nodes.push(replacement);
            snap.pools[0].members.push(member);
        }
        engine.bootstrap(bootstrap.clone());
        let mut fleet = MockFleetStore::default();
        for node in &bootstrap.config_snapshot.nodes {
            fleet.vms.insert(
                node.node_id.to_string(),
                Arc::new(VmRuntimeRecord {
                    vm_id: node.node_id.clone(),
                    node_key: node.node_key.clone(),
                    dataplane: CompactString::const_new("http_mock"),
                    account_id: Some(
                        if node.node_id == "gem-replacement"
                            && !matches!(mode, MismatchMode::DifferentAccount)
                        {
                            "gem-cold".into()
                        } else {
                            node.node_id.clone()
                        },
                    ),
                    proxy_url: Some(format!("http://{addr}")),
                    schedulable: true,
                    ..VmRuntimeRecord::default()
                }),
            );
        }
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let gate = Arc::new(SettleAtAdmission::default());
        let runner = FailoverRunner::with_config(
            Arc::clone(&engine),
            Arc::new(MockAuthStore::default()),
            Arc::clone(&fleet_arc),
            Arc::new(MockLogSink::default()) as Arc<dyn LogSink>,
            gate.clone(),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
            FailoverConfig {
                delivery_mode: SseMode::Realtime,
                max_accounts_per_request: bootstrap.config_snapshot.nodes.len(),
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
            let mut body = serde_json::json!({
                "model": "gemini-3-pro",
                "stream": stream,
                "max_tokens": 128,
                "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
                "messages": messages,
            });
            if matches!(mode, MismatchMode::DifferentSession) {
                body["cachedContent"] = serde_json::json!("cachedContents/shared");
            }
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
                enabled_platforms: EnabledTargetPlatforms::all(),
            }
        };

        let t1_messages = serde_json::json!([
            {"role": "user", "content": "Read foo.rs"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_cold_1", "name": "read_file", "input": {"path": "foo.rs"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_cold_1", "content": "ok"}]}
        ]);
        if failover {
            let first = runner
                .execute_unified(make_req("req-before", serde_json::json!([t1_messages[0]])))
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(first) = first else {
                panic!()
            };
            assert_eq!(first.status, StatusCode::OK);
            assert_eq!(seen.lock().unwrap().len(), 2);
            if matches!(mode, MismatchMode::LateBinding) {
                let store = runner.gemini_tool_continuations().scoped(
                    Some("user:user_cold_v2"),
                    "__virtual_gemini__",
                    "ak_cold_v2",
                    "sess-cold-v2",
                );
                let ids = ["call_cold_1".to_owned()];
                let batch = store.resolve_by_call_ids(&ids).unwrap();
                store.clear(&[&batch.conversation_id], &ids);
                assert!(store.resolve_by_call_ids(&ids).is_none());
                *gate.pending.lock().unwrap() = Some((store, batch));
            } else {
                // Force a node switch independently of whether the account and session match.
                bootstrap.config_snapshot.nodes[0].temp_unschedulable_until_ms =
                    Some(scheduler_core::now_ms() + 60_000);
                bootstrap.config_snapshot.nodes[2].enabled = true;
                engine.bootstrap(bootstrap);
            }
        }
        let mut request = make_req("req-cold-1", t1_messages);
        if matches!(mode, MismatchMode::DifferentSession) {
            request
                .headers
                .insert("x-session-id", HeaderValue::from_static("other-session"));
        }
        let out = runner.execute_unified(request).await.unwrap();
        assert!(gate.pending.lock().unwrap().is_none());
        if failover || matches!(mode, MismatchMode::Ownership) {
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!()
            };
            let cap = seen.lock().unwrap();
            if matches!(mode, MismatchMode::Ownership) {
                assert_eq!(cap.len(), 1);
                assert_eq!(resp.status, StatusCode::BAD_REQUEST);
            } else if matches!(
                mode,
                MismatchMode::DifferentAccount | MismatchMode::DifferentSession
            ) {
                assert_eq!(cap.len(), 3);
                if matches!(mode, MismatchMode::DifferentAccount) {
                    assert!(cap[2].reset_hdr.is_some());
                }
                assert_ne!(cap[2].conv_id, cap[1].conv_id);
                assert_eq!(resp.status, StatusCode::BAD_REQUEST);
            } else {
                assert_eq!(cap[2].conv_id, cap[1].conv_id);
                assert_eq!(cap.len(), 3);
                assert!(cap[2].reset_hdr.is_none());
                assert_eq!(resp.status, StatusCode::OK);
            }
            server.abort();
            continue;
        }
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
                enabled_platforms: EnabledTargetPlatforms::all(),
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
            enabled_platforms: EnabledTargetPlatforms::all(),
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
            enabled_platforms: EnabledTargetPlatforms::all(),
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
            enabled_platforms: EnabledTargetPlatforms::all(),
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
