//! ARCHIVED — NOT COMPILED. Retired Wave-2 unit tests & test helpers from
//! `crates/gateway/gateway-upstream/src/lib.rs` (baseline `origin/dev` `e0c1f9774`).
//! Superseded by `execute_unified` tests in `crates/gateway/gateway-upstream/src/lib.rs`,
//! `crates/gateway/gateway-upstream/src/tests/unified_raw_sse.rs`, and
//! `crates/gateway/gateway-upstream/src/unified.rs`.
//! See `README.md` in this directory.

    fn sample_ctx(req_id: &str) -> AnthropicRequestContext {
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("prompt-caching-2024-07-31"),
        );
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer caller-secret-must-not-leak"),
        );
        AnthropicRequestContext {
            request_id: CompactString::from(req_id),
            api_key: sample_api_key(),
            headers,
            client_ip: Some(CompactString::const_new("127.0.0.1")),
            device_id: Some(CompactString::const_new("dev-1")),
            origin_pool_id: CompactString::const_new("__virtual_claude__"),
            ..Default::default()
        }
    }

    fn sample_inbound_stream(model: &str) -> gateway_proto::AnthropicInboundRequest {
        let raw = Bytes::from(format!(
            r#"{{"model":"{model}","stream":true,"max_tokens":128,"messages":[{{"role":"user","content":"hello"}}],"metadata":{{"user_id":"sess-1"}}}}"#
        ));
        parse_anthropic_inbound(raw).unwrap()
    }

    #[tokio::test]
    async fn failover_non_passthrough_body_prep_and_native_handoff_strips_internal_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_upstream_body = Arc::new(Mutex::new(Vec::<u8>::new()));
        let srv_body = Arc::clone(&seen_upstream_body);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body_store = Arc::clone(&srv_body);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let body_store = Arc::clone(&body_store);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *body_store.lock().unwrap() = bytes.to_vec();
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            let rewritten_tool = parsed["tools"][0]["name"]
                                .as_str()
                                .unwrap_or("my_custom_tool")
                                .to_owned();

                            let frame_hdr = Bytes::from_static(
                                b"event: kin_outbound_headers\ndata: {\"type\":\"kin_outbound_headers\",\"headers\":{\"x-internal\":\"secret\"}}\n\n",
                            );
                            let frame_start = Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_nh\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":10}}}\n\n",
                            );
                            let frame_tool = Bytes::from(format!(
                                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"{rewritten_tool}\",\"input\":{{}}}}}}\n\n"
                            ));
                            let frame_stop_blk = Bytes::from_static(
                                b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            );
                            let frame_delta = Bytes::from_static(
                                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
                            );
                            let frame_stop = Bytes::from_static(
                                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                            );
                            let frame_pr = Bytes::from_static(
                                b"event: kin_provider_result\ndata: {\"type\":\"kin_provider_result\",\"schema_version\":2,\"provider_complete\":true,\"usage_complete\":true,\"http_status\":200,\"message_id\":\"msg_nh\",\"model\":\"claude-sonnet-4-6\",\"stop_reason\":\"tool_use\",\"usage\":{\"input_tokens\":2000,\"output_tokens\":1000,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}\n\n",
                            );
                            let frames = vec![
                                Ok::<_, Infallible>(Frame::data(frame_hdr)),
                                Ok::<_, Infallible>(Frame::data(frame_start)),
                                Ok::<_, Infallible>(Frame::data(frame_tool)),
                                Ok::<_, Infallible>(Frame::data(frame_stop_blk)),
                                Ok::<_, Infallible>(Frame::data(frame_delta)),
                                Ok::<_, Infallible>(Frame::data(frame_stop)),
                                Ok::<_, Infallible>(Frame::data(frame_pr)),
                            ];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..Default::default()
            }),
        );
        let auth_store = Arc::new(MockAuthStore::default());
        let log_sink = Arc::new(MockLogSink::default());
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            Arc::clone(&fleet_arc),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                Arc::clone(&fleet_arc),
                Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
            )),
            Arc::new(ApiDirectClient::default()),
        );

        let raw = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":128,"tools":[{"name":"my_custom_tool","input_schema":{"type":"object"}},{"name":"bad tool!","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"call tool"}]}"#,
        );
        let inbound = parse_anthropic_inbound(raw).unwrap();
        let ctx = sample_ctx("req-nh-1")
            .with_strict_passthrough(false)
            .with_native_handoff(true);

        let resp = runner
            .execute_anthropic(ctx, inbound)
            .await
            .expect("native handoff stream should succeed");
        let downstream = String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap();
        wait_until_zero_leases(&engine, 1000).await;

        // 1. Upstream received prepared body (non-official tools rewritten to 3-segment mcp__ext__*, eager_input_streaming injected).
        let sent_json: serde_json::Value =
            serde_json::from_slice(&seen_upstream_body.lock().unwrap()).unwrap();
        let sent_tool_name = sent_json["tools"][0]["name"].as_str().unwrap();
        assert_eq!(
            sent_tool_name, "mcp__ext__my_custom_tool",
            "expected mcp__ext__ bridge rewrite for non-official tool, got {sent_tool_name}"
        );
        assert_eq!(sent_json["tools"][1]["name"], "mcp__ext__bad_tool_");
        assert_eq!(sent_json["tools"][0]["eager_input_streaming"], true);

        // 2. Downstream NEVER sees internal frames (`kin_outbound_headers` / `kin_provider_result`).
        assert!(!downstream.contains("kin_outbound_headers"));
        assert!(!downstream.contains("kin_provider_result"));
        // 3. Downstream tool name matches `my_custom_tool`!
        assert!(
            downstream.contains("\"name\":\"my_custom_tool\""),
            "expected tool name in downstream SSE, got: {downstream}"
        );

        // 4. Authoritative billing from `kin_provider_result` (2000 in / 1000 out -> $0.006 + $0.015 = $0.021).
        let deltas = auth_store.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].tokens_in, 2000);
        assert_eq!(deltas[0].tokens_out, 1000);
        assert!((deltas[0].cost_usd - 0.021).abs() < 1e-6);

        server_task.abort();
    }

    #[tokio::test]
    async fn failover_strict_passthrough_forwards_raw_bytes_verbatim() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_raw = Arc::new(Mutex::new(Bytes::new()));
        let srv_raw = Arc::clone(&seen_raw);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let raw_store = Arc::clone(&srv_raw);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let raw_store = Arc::clone(&raw_store);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *raw_store.lock().unwrap() = bytes;
                            let frames = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sp\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                            )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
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

        // Deliberately non-canonical whitespace & key order to prove zero re-serialization.
        let exact_raw = Bytes::from_static(
            br#"{  "stream" : true , "model" : "claude-sonnet-4-6" , "tools":[{"name":"custom_untouched"}], "messages":[{"role":"user","content":"hi"}]  }"#,
        );
        let inbound = parse_anthropic_inbound(exact_raw.clone()).unwrap();
        let ctx = sample_ctx("req-sp-1").with_strict_passthrough(true);

        let resp = runner.execute_anthropic(ctx, inbound).await.unwrap();
        let _ = collect_rx_bytes(resp.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        assert_eq!(*seen_raw.lock().unwrap(), exact_raw);
        server_task.abort();
    }

    #[tokio::test]
    async fn non_streaming_2xx_restores_tool_names_and_tool_ids() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_body = Arc::new(Mutex::new(Vec::<u8>::new()));
        let srv_body = Arc::clone(&seen_body);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body_store = Arc::clone(&srv_body);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let body_store = Arc::clone(&body_store);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *body_store.lock().unwrap() = bytes.to_vec();
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            let wire_tool_0 = parsed["tools"][0]["name"]
                                .as_str()
                                .unwrap_or("custom_calc")
                                .to_owned();
                            let wire_tool_1 = parsed["tools"][1]["name"]
                                .as_str()
                                .unwrap_or("bad_tool_")
                                .to_owned();
                            let mapped_tool_id = parsed["messages"][1]["content"][0]["id"]
                                .as_str()
                                .unwrap_or("toolu_01AAAAAAAAAAAAAAAAAAAAAA")
                                .to_owned();

                            let resp_json = serde_json::json!({
                                "id": "msg_nonstream_1",
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-6",
                                "stop_reason": "tool_use",
                                "content": [
                                    {
                                        "type": "tool_use",
                                        "id": mapped_tool_id,
                                        "name": wire_tool_0,
                                        "input": {"x": 1}
                                    },
                                    {
                                        "type": "tool_addition",
                                        "tool": {
                                            "type": "tool_definition",
                                            "definition": {"name": wire_tool_1}
                                        }
                                    }
                                ],
                                "usage": {"input_tokens": 100, "output_tokens": 25}
                            });
                            let body_bytes = Bytes::from(serde_json::to_vec(&resp_json).unwrap());
                            let frames = vec![Ok::<_, Infallible>(Frame::data(body_bytes))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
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

        let orig_tool_id = "toolu_01ABCDEFGHIJKLMNOPQRSTUV";
        let raw = Bytes::from(format!(
            r#"{{"model":"claude-sonnet-4-6","stream":false,"max_tokens":128,"tools":[{{"name":"custom_calc","input_schema":{{"type":"object","properties":{{"x":{{"type":"number"}}}}}}}},{{"name":"bad tool!","input_schema":{{"type":"object"}}}}],"messages":[{{"role":"user","content":"run"}},{{"role":"assistant","content":[{{"type":"tool_use","id":"{orig_tool_id}","name":"custom_calc","input":{{"x":1}}}}]}},{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{orig_tool_id}","content":"ok"}}]}}]}}"#
        ));
        let inbound = parse_anthropic_inbound(raw).unwrap();
        let opts = gateway_proto::AnthropicBodyPrepOptions {
            tool_id_seed: Some("seed-nonstream-restore-1".to_owned()),
            ..Default::default()
        };
        let ctx = sample_ctx("req-nonstream-restore-1").with_body_prep_options(opts);

        let resp = runner
            .execute_anthropic(ctx, inbound)
            .await
            .expect("non-streaming request should succeed");
        assert_eq!(resp.status, StatusCode::OK);

        // Upstream received 3-segment `mcp__ext__*` wire names & anonymized Feistel ID.
        let sent_json: serde_json::Value =
            serde_json::from_slice(&seen_body.lock().unwrap()).unwrap();
        assert_eq!(sent_json["tools"][0]["name"], "mcp__ext__custom_calc");
        assert_eq!(sent_json["tools"][1]["name"], "mcp__ext__bad_tool_");
        assert_eq!(
            sent_json["tools"][0]["input_schema"]["properties"]["x"]["type"],
            "number"
        );
        assert_ne!(sent_json["messages"][1]["content"][0]["id"], orig_tool_id);

        // Downstream non-streaming 2xx JSON restores BOTH bridged tool names (`custom_calc`, `bad tool!`) and Feistel tool ID!
        let downstream_bytes = collect_rx_bytes(resp.body_rx).await;
        let downstream_json: serde_json::Value =
            serde_json::from_slice(&downstream_bytes).expect("valid non-stream json");
        assert_eq!(downstream_json["content"][0]["name"], "custom_calc");
        assert_eq!(downstream_json["content"][0]["id"], orig_tool_id);
        assert_eq!(
            downstream_json["content"][1]["tool"]["definition"]["name"],
            "bad tool!"
        );
        assert_eq!(engine.health().active_leases, 0);
        server_task.abort();
    }

    #[tokio::test]
    async fn crag_uds_fixed_official_strips_prefix_relocates_extra_and_preserves_3057_exemptions() {
        let sock_guard = unique_uds_path("crag-fixed-official");
        let listener = UnixListener::bind(&sock_guard.0).expect("bind uds");
        let seen_envelopes = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let srv_envelopes = Arc::clone(&seen_envelopes);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let store = Arc::clone(&srv_envelopes);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let store = Arc::clone(&store);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let val: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap_or_default();
                            store.lock().unwrap().push(val);
                            let frames = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                b"data: {\"type\":\"message_start\"}\n\ndata: {\"type\":\"message_stop\"}\n\n",
                            )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let token_path = PathBuf::from("/virtual/vm1/internal.token");
        let mut fleet = MockFleetStore::default();
        fleet
            .tokens
            .insert(token_path.clone(), Arc::from("tok-crag-1"));
        fleet.vms.insert(
            "vm1".to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: CompactString::const_new("vm1"),
                node_key: CompactString::const_new("claude_vm:vm1"),
                account_id: Some(CompactString::const_new("acc-crag")),
                dataplane: CompactString::const_new("crag"),
                kernel_capabilities: vec![
                    CompactString::const_new(gateway_store::CAP_HEADLESS_CLAUDE_BRIDGE_V1),
                    CompactString::const_new(gateway_store::CAP_PROMPT_SPEC_V1),
                ],
                kernel_socket: Some(sock_guard.0.clone()),
                worker_token_file: Some(token_path),
                ..Default::default()
            }),
        );
        let fleet_arc: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
        let engine = sample_engine_with_claude_vm();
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

        let official_raw = Bytes::from_static(
            br#"{
                "model": "claude-sonnet-4-6",
                "stream": true,
                "max_tokens": 128,
                "system": [
                    {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=08053;"},
                    {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                    {"type": "text", "text": "Custom MCP Workspace Guide: always run unit tests."}
                ],
                "tools": [
                    {"name": "Read", "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}}}},
                    {"name": "MyVerifiedTool", "input_schema": {"type": "object", "properties": {"a": {"type": "string"}}}}
                ],
                "messages": [{"role": "user", "content": "hello"}]
            }"#,
        );

        let mut official_ctx = sample_ctx("req-crag-official-1")
            .with_strict_passthrough(true)
            .with_official_verdict(gateway_proto::OfficialCcDetailedVerdict {
                tier: gateway_proto::OfficialCcTier::OfficialDirect,
                official: true,
                direct: true,
                proxied: false,
                auxiliary: false,
                allow_passthrough: true,
                has_foreign_system: false,
                has_non_official_tools: false,
                clone_id: None,
                fail_reasons: Vec::new(),
                user_id: None,
                billing: gateway_proto::BillingHeaderVerdict::default(),
            });
        official_ctx.headers.insert(
            "x-claude-1p-request-class",
            HeaderValue::from_static("main"),
        );

        let resp1 = runner
            .execute_anthropic(
                official_ctx,
                parse_anthropic_inbound(official_raw.clone()).unwrap(),
            )
            .await
            .expect("official crag dispatch should succeed");
        let _ = collect_rx_bytes(resp1.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        let env1 = seen_envelopes.lock().unwrap()[0].clone();
        assert_eq!(env1["prompt_spec"]["caller_system"]["policy"], "replace");
        assert_eq!(env1["prompt_spec"]["passthrough"], false);
        assert_eq!(env1["prompt_spec"]["native_tools_mode"], "caller");
        assert_eq!(
            env1["body"]["crag_prompt_spec"]["caller_system"]["policy"],
            "replace"
        );
        assert_eq!(env1["body"]["crag_prompt_spec"]["passthrough"], false);
        assert_eq!(
            env1["body"]["crag_prompt_spec"]["native_tools_mode"],
            "caller"
        );
        assert!(
            env1["body"].get("system").is_none(),
            "fixed-official CRAG dispatch must strip body.system"
        );
        let first_user_blocks = env1["body"]["messages"][0]["content"].as_array().unwrap();
        let relocated_text = first_user_blocks
            .last()
            .and_then(|b| b.get("text"))
            .and_then(serde_json::Value::as_str)
            .unwrap();
        assert!(
            !first_user_blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains("<system-reminder>"),
            "user body must come before relocated system reminder"
        );
        assert!(relocated_text.contains("<system-reminder>"));
        assert!(relocated_text.contains("Custom MCP Workspace Guide"));
        assert!(!relocated_text.contains("x-anthropic-billing-header"));
        assert!(!relocated_text.contains("You are Claude Code"));
        assert_eq!(env1["body"]["tools"][0]["name"], "Read");
        assert_eq!(env1["body"]["tools"][1]["name"], "mcp__ext__MyVerifiedTool");
        assert_eq!(
            env1["body"]["tools"][1]["input_schema"]["properties"]["a"]["type"],
            "string"
        );
        assert_eq!(env1["headers"]["x-claude-1p-request-class"], "main");
        assert!(env1["headers"].get("authorization").is_none());

        let aux_ctx = sample_ctx("req-crag-aux-1")
            .with_strict_passthrough(true)
            .with_official_verdict(gateway_proto::OfficialCcDetailedVerdict {
                tier: gateway_proto::OfficialCcTier::OfficialAuxiliary,
                official: true,
                direct: true,
                proxied: false,
                auxiliary: true,
                allow_passthrough: true,
                has_foreign_system: false,
                has_non_official_tools: false,
                clone_id: None,
                fail_reasons: Vec::new(),
                user_id: None,
                billing: gateway_proto::BillingHeaderVerdict::default(),
            });
        let resp2 = runner
            .execute_anthropic(
                aux_ctx,
                parse_anthropic_inbound(official_raw.clone()).unwrap(),
            )
            .await
            .expect("aux crag dispatch should succeed");
        let _ = collect_rx_bytes(resp2.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        let env2 = seen_envelopes.lock().unwrap()[1].clone();
        assert_eq!(env2["prompt_spec"]["passthrough"], true);
        assert_eq!(env2["prompt_spec"]["caller_system"]["policy"], "preserve");
        assert!(env2["body"].get("system").is_some());

        let zero_ctx = sample_ctx("req-crag-zero-1").with_slot_persona_preset("zero");
        let resp3 = runner
            .execute_anthropic(
                zero_ctx,
                parse_anthropic_inbound(official_raw.clone()).unwrap(),
            )
            .await
            .expect("zero preset crag dispatch should succeed");
        let _ = collect_rx_bytes(resp3.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        let env3 = seen_envelopes.lock().unwrap()[2].clone();
        assert_eq!(env3["prompt_spec"]["mode"], "zero");
        assert_eq!(env3["prompt_spec"]["caller_system"]["policy"], "preserve");
        assert!(env3["body"].get("system").is_some());

        let append_ctx = sample_ctx("req-crag-append-1").with_pool_prompt_mode("append");
        let resp4 = runner
            .execute_anthropic(
                append_ctx,
                parse_anthropic_inbound(official_raw.clone()).unwrap(),
            )
            .await
            .expect("pool append crag dispatch should succeed");
        let _ = collect_rx_bytes(resp4.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        let env4 = seen_envelopes.lock().unwrap()[3].clone();
        assert_eq!(env4["prompt_spec"]["caller_system"]["policy"], "preserve");
        assert!(env4["body"].get("system").is_some());

        let pt_ctx = sample_ctx("req-crag-pt-1").with_pool_prompt_mode("passthrough");
        let resp5 = runner
            .execute_anthropic(pt_ctx, parse_anthropic_inbound(official_raw).unwrap())
            .await
            .expect("pool passthrough crag dispatch should succeed");
        let _ = collect_rx_bytes(resp5.body_rx).await;
        wait_until_zero_leases(&engine, 1000).await;

        let env5 = seen_envelopes.lock().unwrap()[4].clone();
        assert_eq!(env5["prompt_spec"]["passthrough"], true);
        assert!(env5["body"].get("system").is_some());

        let custom_routing = serde_json::json!({
            "compatibility": {
                "persona_preset": "official_full",
                "persona_templates": {
                    "official_full": [{"type": "text", "text": "custom template"}]
                }
            }
        });
        let spec = gateway_proto::current_spec();
        let (fixed_dedup, ps) = failover::resolve_crag_prompt_spec_for_dispatch(
            &sample_ctx("req-custom-tpl"),
            "vm1",
            &custom_routing,
            &spec,
        );
        assert!(!fixed_dedup);
        assert_eq!(ps.caller_system.policy, CragCallerSystemPolicy::Preserve);
        assert_eq!(ps.native_tools_mode, "caller");

        server_task.abort();
    }

    #[tokio::test]
    async fn api_direct_strips_spoofed_1p_headers_for_non_official_and_filters_response_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_headers = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
        let srv_hdrs = Arc::clone(&seen_headers);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let store = Arc::clone(&srv_hdrs);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let store = Arc::clone(&store);
                        async move {
                            store.lock().unwrap().push(req.headers().clone());
                            let _ = req.into_body().collect().await;
                            let frames =
                                vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                    br#"{"id":"msg_1","type":"message","content":[]}"#,
                                )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .header("request-id", "req_upstream_123")
                                    .header("cf-ray", "ray-abc")
                                    .header("anthropic-ratelimit-unified-5h-utilization", "0.22")
                                    .header("set-cookie", "session=evil")
                                    .header("x-secret-debug", "must-drop")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let client = ApiDirectClient::default();
        let endpoint = ApiEndpointRecord {
            id: CompactString::const_new("ep-hdr"),
            node_key: CompactString::const_new("api_endpoint:ep-hdr"),
            base_url: format!("http://{addr}"),
            api_key: "sk-ant-up".to_owned(),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            ..Default::default()
        };

        let mut caller_headers = HeaderMap::new();
        caller_headers.insert(
            "x-claude-1p-request-class",
            HeaderValue::from_static("main"),
        );
        caller_headers.insert("x-claude-1p-spoof", HeaderValue::from_static("spoofed"));
        caller_headers.insert("x-claude-code-prompt-id", HeaderValue::from_static("p-1"));
        caller_headers.insert("x-app", HeaderValue::from_static("cli"));
        caller_headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("advanced-tool-use-2025-11-20,prompt-caching-2024-07-31"),
        );

        let raw_body = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#,
        );

        let resp_non_official = client
            .dispatch_anthropic_with_rejected_betas(
                &endpoint,
                &ApiDirectRequest {
                    model: "claude-sonnet-4-6".to_owned(),
                    raw_body_bytes: raw_body.clone(),
                    fallback_body_json: None,
                    caller_headers: caller_headers.clone(),
                    passthrough: true,
                    official_traffic: false,
                    tls_mode: UpstreamTlsMode::Default,
                    first_byte_timeout: Duration::from_secs(5),
                    stream_idle_timeout: Duration::from_secs(5),
                },
                &["advanced-tool-use-2025-11-20".to_owned()],
            )
            .await
            .unwrap();

        assert_eq!(
            resp_non_official.headers.get("request-id").unwrap(),
            "req_upstream_123"
        );
        assert_eq!(resp_non_official.headers.get("cf-ray").unwrap(), "ray-abc");
        assert_eq!(
            resp_non_official
                .headers
                .get("anthropic-ratelimit-unified-5h-utilization")
                .unwrap(),
            "0.22"
        );
        assert!(resp_non_official.headers.get("set-cookie").is_none());
        assert!(resp_non_official.headers.get("x-secret-debug").is_none());

        let _resp_official = client
            .dispatch_anthropic(
                &endpoint,
                &ApiDirectRequest {
                    model: "claude-sonnet-4-6".to_owned(),
                    raw_body_bytes: raw_body,
                    fallback_body_json: None,
                    caller_headers,
                    passthrough: false,
                    official_traffic: true,
                    tls_mode: UpstreamTlsMode::Default,
                    first_byte_timeout: Duration::from_secs(5),
                    stream_idle_timeout: Duration::from_secs(5),
                },
            )
            .await
            .unwrap();

        let captured = seen_headers.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[0].get("x-claude-1p-request-class").is_none());
        assert!(captured[0].get("x-claude-1p-spoof").is_none());
        assert_eq!(
            captured[0].get("anthropic-beta").unwrap(),
            "prompt-caching-2024-07-31"
        );
        assert_eq!(
            captured[1].get("x-claude-1p-request-class").unwrap(),
            "main"
        );
        assert_eq!(captured[1].get("x-claude-1p-spoof").unwrap(), "spoofed");
        assert_eq!(captured[1].get("x-claude-code-prompt-id").unwrap(), "p-1");

        server_task.abort();
    }

    #[tokio::test]
    async fn failover_sticky_rejected_betas_atomic_strip_spec_stripped_header_and_reject_unrepresentable()
     {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_body = Arc::new(Mutex::new(Vec::<u8>::new()));
        let seen_beta = Arc::new(Mutex::new(String::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_body = Arc::clone(&seen_body);
        let srv_beta = Arc::clone(&seen_beta);
        let srv_hits = Arc::clone(&hits);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let body_store = Arc::clone(&srv_body);
                let beta_store = Arc::clone(&srv_beta);
                let h = Arc::clone(&srv_hits);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let body_store = Arc::clone(&body_store);
                        let beta_store = Arc::clone(&beta_store);
                        let h = Arc::clone(&h);
                        async move {
                            h.fetch_add(1, Ordering::SeqCst);
                            *beta_store.lock().unwrap() = req
                                .headers()
                                .get("anthropic-beta")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *body_store.lock().unwrap() = bytes.to_vec();
                            let frames = vec![Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                                br#"{"id":"msg_strip_1","type":"message","content":[{"type":"text","text":"ok"}]}"#,
                            )))];
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let engine = engine_with_api_endpoints(&["ep1"]);
        let mut fleet = MockFleetStore::default();
        fleet.endpoints.insert(
            "ep1".to_owned(),
            Arc::new(ApiEndpointRecord {
                id: CompactString::const_new("ep1"),
                node_key: CompactString::const_new("api_endpoint:ep1"),
                base_url: format!("http://{addr}"),
                api_key: "sk-test".to_owned(),
                protocol: CompactString::const_new("anthropic"),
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

        runner.record_sticky_rejected_beta("ep1", "advanced-tool-use-2025-11-20");
        runner.record_sticky_rejected_beta("ep1", "structured-outputs-2025-12-15");

        let raw = Bytes::from_static(
            br#"{
                "model": "claude-sonnet-4-6",
                "stream": false,
                "max_tokens": 128,
                "future_unknown_knob": true,
                "tools": [{
                    "name": "Read",
                    "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
                    "defer_loading": true,
                    "allowed_callers": ["direct"],
                    "strict": true
                }],
                "messages": [{"role": "user", "content": "hi"}]
            }"#,
        );
        let mut ctx = sample_ctx("req-strip-1");
        ctx.headers.insert(
            "anthropic-beta",
            HeaderValue::from_static(
                "advanced-tool-use-2025-11-20,structured-outputs-2025-12-15,prompt-caching-2024-07-31",
            ),
        );

        let resp = runner
            .execute_anthropic(ctx, parse_anthropic_inbound(raw).unwrap())
            .await
            .expect("unknown field should strip cleanly");
        assert_eq!(resp.status, StatusCode::OK);
        let stripped_hdr = resp
            .headers
            .get(HEADER_KIN_SPEC_STRIPPED)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            stripped_hdr.contains("future_unknown_knob"),
            "expected x-kin-spec-stripped to include future_unknown_knob, got: {stripped_hdr}"
        );

        let sent_json: serde_json::Value =
            serde_json::from_slice(&seen_body.lock().unwrap()).unwrap();
        assert!(sent_json.get("future_unknown_knob").is_none());
        assert!(sent_json["tools"][0].get("defer_loading").is_none());
        assert!(sent_json["tools"][0].get("allowed_callers").is_none());
        assert!(sent_json["tools"][0].get("strict").is_none());
        assert_eq!(
            sent_json["tools"][0]["input_schema"]["properties"]["path"]["type"],
            "string"
        );
        let sent_beta = seen_beta.lock().unwrap().clone();
        assert!(!sent_beta.contains("advanced-tool-use-2025-11-20"));
        assert!(!sent_beta.contains("structured-outputs-2025-12-15"));
        assert!(sent_beta.contains("prompt-caching-2024-07-31"));

        let bad_raw = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","stream":false,"seed":42,"messages":[{"role":"user","content":"hi"}]}"#,
        );
        let err = runner
            .execute_anthropic(
                sample_ctx("req-unrep-1"),
                parse_anthropic_inbound(bad_raw).unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.http_status(), 400);
        assert!(matches!(
            err,
            GatewayError::Proto(gateway_proto::ProtoError::UnrepresentableField(ref f)) if f == "seed"
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(engine.health().active_leases, 0);

        server_task.abort();
    }
