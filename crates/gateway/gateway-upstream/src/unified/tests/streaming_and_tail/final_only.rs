use super::*;

#[derive(Default)]
struct FinalReply(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl crate::prompt_translation::ReplyInjection for FinalReply {
    fn final_only(&self) -> bool {
        true
    }
    fn echo(&self) -> String {
        "回显".into()
    }
    async fn translate(&self, text: &str, cancelled: bool) -> String {
        assert!(!cancelled);
        self.0.lock().unwrap().push(text.to_owned());
        "译文".into()
    }
    fn segment(&self, shown: &str, translated: &str) -> String {
        format!("〔{shown}〕{translated}")
    }
}

#[tokio::test]
async fn final_only_stream_emits_english_immediately_and_translates_once_before_stop() {
    let service = Arc::new(FinalReply::default());
    let (client, _connected) = mpsc::channel(1);
    let mut reply = crate::reply_injection::ReplyStream::new(service.clone(), client, None);
    let mut events = completed_tail();
    let stop = events.pop().unwrap();
    events.insert(
        2,
        FlatStreamEvent::TextDelta {
            index: 1,
            text: "Done.".into(),
            phase: None,
        },
    );
    let mut output = TailOutput::new();
    let mut encoder = gateway_proto::wire::anthropic::AnthropicStreamEncoder::new();
    let mut mask = GenericStreamMaskState::new(None, None);
    let mut reason = None;
    let mut transcript = String::new();
    for batch in [events.clone(), vec![stop]] {
        assert!(service.0.lock().unwrap().is_empty());
        let bytes = encode_stream_events(
            batch,
            Some(&mut reply),
            &mut output.restorer,
            &mut None,
            &mut encoder,
            &mut output.usage,
            &mut output.collector,
            &mut output.saw_error_event,
            &mut output.saw_refusal,
            &mut reason,
            &output.id_map,
            &mut mask,
            None,
        )
        .await;
        for data in std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
        {
            let frame: Value = serde_json::from_str(data).unwrap();
            if let Some(text) = frame["delta"]["text"].as_str() {
                transcript.push_str(text);
            }
            if frame["type"] == "message_stop" {
                transcript.push_str("<stop>");
            }
        }
        if reason.is_none() {
            assert_eq!(transcript, "回显EOF textDone.");
        }
    }
    // final_only 整轮译文在流收尾一次发生：第二批（EndTurn）编码未被翻译阻塞。
    let Some(crate::reply_injection::ReplyDisplay::Suffix { index, text }) =
        reply.finalize_final().await
    else {
        panic!("整轮译文应产生展示段");
    };
    assert_eq!(text, "译文");
    assert_eq!(index, crate::reply_injection::FINAL_INDEX);
    assert_eq!(*service.0.lock().unwrap(), ["EOF text\n\nDone."]);
    assert_eq!(transcript, "回显EOF textDone.<stop>");
    let collected = output.collector.unwrap().finish().unwrap();
    assert_eq!(
        collected.blocks,
        [FlatBlock::text("EOF text"), FlatBlock::text("Done.")]
    );
    assert_eq!(collected.usage.output_tokens, Some(2));
    assert!(reply.flush().await.is_none());
}

#[tokio::test]
async fn final_only_skips_tools_abnormal_stops_and_truncated_streams() {
    let service = Arc::new(FinalReply::default());
    let mut cases = vec![sse_tail_before_tool_use_events()];
    let mut inconsistent = sse_tail_before_tool_use_events();
    *inconsistent.last_mut().unwrap() = completed_tail().pop().unwrap();
    cases.push(inconsistent);
    for reason in [
        FlatStopReason::MaxTokens,
        FlatStopReason::Refusal,
        FlatStopReason::PauseTurn,
        FlatStopReason::StopSequence,
        FlatStopReason::ToolUse,
    ] {
        let mut events = completed_tail();
        *events.last_mut().unwrap() = FlatStreamEvent::Stop {
            reason,
            stop_sequence: None,
            safeguard_results: None,
        };
        cases.push(events);
    }
    let mut eof = completed_tail();
    eof.pop();
    cases.push(eof);
    let mut error = completed_tail();
    error.insert(
        2,
        FlatStreamEvent::Error(gateway_ir::CanonicalStreamError {
            code: "stream_error".into(),
            message: "failed".into(),
            status: 500,
            retryable: false,
            is_context_length_exceeded: false,
        }),
    );
    cases.push(error);
    for events in cases {
        let (client, _connected) = mpsc::channel(1);
        let mut reply = crate::reply_injection::ReplyStream::new(service.clone(), client, None);
        for event in &events {
            reply.push(event).await;
        }
        assert!(reply.flush().await.is_none());
    }
    assert!(service.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn final_only_collected_omits_echo_commentary_and_cited_text() {
    use crate::reply_injection::translate_collected;
    let service = FinalReply::default();
    let mut answer = gateway_ir::CollectedFlatResponse {
        blocks: vec![
            FlatBlock::Text {
                text: "progress".into(),
                phase: Some("commentary".into()),
                signature: None,
            },
            FlatBlock::text("A"),
            FlatBlock::text("cited"),
            FlatBlock::text("B"),
        ],
        ..Default::default()
    };
    answer.text_citations.insert(2, vec![serde_json::json!({})]);
    let mut tools = answer.clone();
    tools.blocks.push(FlatBlock::ToolCall {
        call_id: "id".into(),
        name: "tool".into(),
        args_json: "{}".into(),
        signature: None,
    });
    translate_collected(&mut tools, &service, false).await;
    let mut incomplete = answer.clone();
    incomplete.stop_reason = FlatStopReason::MaxTokens;
    translate_collected(&mut incomplete, &service, false).await;
    assert!(service.0.lock().unwrap().is_empty());
    translate_collected(&mut answer, &service, false).await;
    assert_eq!(*service.0.lock().unwrap(), ["A\n\nB"]);
    assert_eq!(answer.blocks[0], FlatBlock::text("回显"));
    assert_eq!(
        answer.blocks.last().unwrap(),
        &FlatBlock::text("〔progressAcitedB〕译文")
    );
    assert!(answer.text_citations.contains_key(&3));
}

#[tokio::test]
async fn skips_server_tools_even_when_the_stop_reason_is_end_turn() {
    let service = Arc::new(FinalReply::default());
    for kind in ["server_tool_use", "mcp_tool_use"] {
        let sealed = gateway_ir::SealedBlob::Opaque {
            proto: gateway_ir::VendorProto::Anthropic,
            payload: serde_json::json!({"type":kind}),
        };
        let mut events = completed_tail();
        events.insert(
            2,
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: sealed.clone(),
            },
        );
        let (client, _connected) = mpsc::channel(1);
        let mut reply = crate::reply_injection::ReplyStream::new(service.clone(), client, None);
        for event in &events {
            reply.push(event).await;
        }
        let mut answer = gateway_ir::CollectedFlatResponse {
            blocks: vec![
                FlatBlock::text("progress"),
                FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(sealed),
                },
            ],
            ..Default::default()
        };
        crate::reply_injection::translate_collected(&mut answer, service.as_ref(), false).await;
        assert!(service.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn late_citations_and_signatures_exclude_their_text_from_the_provider() {
    for marker in [
        FlatStreamEvent::TextCitation {
            index: 0,
            citation: serde_json::json!({}),
        },
        FlatStreamEvent::TextSignature {
            index: 0,
            signature: gateway_ir::VendorSignature::new(
                gateway_ir::VendorProto::Anthropic,
                None,
                "signed",
            ),
        },
    ] {
        let service = Arc::new(FinalReply::default());
        let mut events = completed_tail();
        events.insert(2, marker);
        events.insert(
            3,
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Done.".into(),
                phase: None,
            },
        );
        let (client, _connected) = mpsc::channel(1);
        let mut reply = crate::reply_injection::ReplyStream::new(service.clone(), client, None);
        for event in &events {
            reply.push(event).await;
            reply.observe_shown(event);
        }
        reply.finalize_final().await;
        assert_eq!(*service.0.lock().unwrap(), ["Done."]);
    }
}

/// 翻译一直不返回；开始等待时通知测试。
#[derive(Default)]
struct PendingFinal(Arc<tokio::sync::Notify>);
#[async_trait::async_trait]
impl crate::prompt_translation::ReplyInjection for PendingFinal {
    fn final_only(&self) -> bool {
        true
    }
    fn echo(&self) -> String {
        String::new()
    }
    async fn translate(&self, _: &str, _: bool) -> String {
        self.0.notify_one();
        std::future::pending().await
    }
    fn segment(&self, _: &str, _: &str) -> String {
        unreachable!()
    }
}

#[tokio::test]
async fn same_batch_english_arrives_before_translation_and_disconnect_cancels_it() {
    let (tx, rx) = mpsc::channel(1);
    let mut reply =
        crate::reply_injection::ReplyStream::new(Arc::new(PendingFinal::default()), tx, None);
    let mut output = TailOutput::new();
    let mut mask = GenericStreamMaskState::default();
    let mut reason = None;
    let mut limiter = None;
    // 同批英文与 Stop 不被翻译阻塞：encode 在 EndTurn 只置位，全部事件一次性编完返回。
    let bytes = tokio::time::timeout(
        Duration::from_secs(3),
        encode_stream_events(
            completed_tail(),
            Some(&mut reply),
            &mut output.restorer,
            &mut limiter,
            &mut output.encoder,
            &mut output.usage,
            &mut output.collector,
            &mut output.saw_error_event,
            &mut output.saw_refusal,
            &mut reason,
            &output.id_map,
            &mut mask,
            None,
        ),
    )
    .await
    .unwrap();
    let english = std::str::from_utf8(&bytes).unwrap();
    assert!(english.contains("EOF text"));
    // OpenAI 风格终止帧：finish_reason 已随同批发出，未被翻译阻塞。
    assert!(english.contains("\"finish_reason\":\"stop\""));
    assert_eq!(mask.raw_usage.output_tokens, Some(2));
    assert!(reason.is_some());
    // 客户端断开后整轮翻译立即取消，收尾返回空。
    drop(rx);
    let stall = reply.finalize_final().await;
    assert!(stall.is_none());
}

struct ReplyOnly(Arc<dyn crate::prompt_translation::ReplyInjection>);

#[async_trait::async_trait]
impl crate::prompt_translation::PromptTranslator for ReplyOnly {
    fn enabled(&self) -> bool {
        true
    }
    fn direction(
        &self,
        _: crate::prompt_translation::PromptTranslationScope<'_>,
    ) -> Option<&'static str> {
        Some("zh-en")
    }
    async fn translate(
        &self,
        _: &mut [gateway_ir::FlatItem],
        _: crate::prompt_translation::PromptTranslationScope<'_>,
        _: crate::prompt_translation::PromptTranslationBudget,
        _: crate::prompt_translation::RedactionFilter<'_>,
        _: Option<crate::prompt_translation::OwnedFilter>,
    ) -> crate::prompt_translation::PromptTranslation {
        crate::prompt_translation::PromptTranslation::ReplyOnly {
            translator: Arc::clone(&self.0),
        }
    }
}

/// 按客户端收到的顺序拼出正文，结束帧记为 `<stop>`。
fn transcript(wire: &str) -> String {
    wire.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .filter_map(|frame| match frame["type"].as_str() {
            Some("message_stop") => Some("<stop>".to_owned()),
            _ => frame["delta"]["text"].as_str().map(str::to_owned),
        })
        .collect()
}

/// Claude 主链路走完整的流任务和真实编码器：译文先于结束帧到达；工具轮照常结束；
/// 等译文时客户端断开，立即释放执行位并按取消计费。
#[tokio::test]
async fn claude_stream_delivers_the_translation_before_stop_and_settles_a_disconnect() {
    use super::super::support::{CaptureLogSink, StubFleetStore};
    use scheduler_core::{EngineOptions, SchedulerEngine};

    struct Licensed;
    impl gateway_risk::CragLicenseVerifier for Licensed {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let service = Arc::new(FinalReply::default());
    let translating = Arc::new(tokio::sync::Notify::new());
    let cases: [(&str, Arc<dyn crate::prompt_translation::ReplyInjection>); 3] = [
        ("end_turn", service.clone()),
        ("tool_use", service.clone()),
        ("end_turn", Arc::new(PendingFinal(translating.clone()))),
    ];
    for (case, (stop_reason, reply)) in cases.into_iter().enumerate() {
        let mut frames = vec![
            json!({"type":"message_start","message":{"id":"msg_final","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}),
            json!({"type":"content_block_stop","index":0}),
        ];
        if stop_reason == "tool_use" {
            frames.extend([
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}}),
                json!({"type":"content_block_stop","index":1}),
            ]);
        }
        frames.extend([
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason,"stop_sequence":null},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ]);
        let body: String = frames
            .iter()
            .map(|f| format!("event: {}\ndata: {f}\n\n", f["type"].as_str().unwrap()))
            .collect();
        let (url, server) = spawn_qa_mock_server(move |_| {
            let body = Bytes::from(body.clone());
            async move {
                http::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::Full::new(body))
                    .unwrap()
            }
        })
        .await;

        let node = json!({"node_key":"claude_vm:vm-final","node_type":"claude_vm","node_id":"vm-final","provider":"anthropic"});
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        engine.bootstrap(
            serde_json::from_value(json!({
                "controller_epoch": "ep-final",
                "role": "leader",
                "config_version": 1,
                "config_snapshot": {
                    "config_version": 1,
                    "nodes": [node],
                    "pools": [{"id": "__virtual_claude__", "members": [node]}],
                },
            }))
            .unwrap(),
        );
        let fleet = Arc::new(StubFleetStore {
            vms: vec![Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: "vm-final".into(),
                node_key: "claude_vm:vm-final".into(),
                account_id: Some("11111111-1111-4111-8111-222222222222".into()),
                dataplane: "http_mock".into(),
                persona_preset: Some("official_full".to_owned()),
                proxy_url: Some(url),
                ..Default::default()
            })],
        });
        let sink = Arc::new(CaptureLogSink::new());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(QaTestAuthStore),
            fleet.clone(),
            sink.clone(),
            Arc::new(QaAllowAllGate),
            Arc::new(crate::crag_uds::CragUdsClient::new(
                "/virtual".into(),
                fleet,
                Arc::new(Licensed),
            )),
            Arc::new(crate::api_direct::ApiDirectClient::new(
                Duration::from_secs(5),
            )),
        )
        .with_prompt_translator(Arc::new(ReplyOnly(reply)));
        let outcome = runner
            .execute_unified(UnifiedRequestContext {
                request_id: "req-final-only".into(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: HeaderMap::new(),
                raw_body: Bytes::from_static(
                    br#"{"model":"claude-opus-5-5","stream":true,"max_tokens":128000,"messages":[{"role":"user","content":"hi"}]}"#,
                ),
                api_key: ApiKeyAuthRecord {
                    id: "ak-final".into(),
                    status: "active".into(),
                    allowed_pool_ids: vec!["__virtual_claude__".into()],
                    ..Default::default()
                },
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(mut stream) = outcome else {
            panic!("应返回流式响应");
        };

        let mut wire = Vec::new();
        let disconnect = case == 2;
        let read = async {
            while let Some(chunk) = stream.body_rx.recv().await {
                wire.extend_from_slice(&chunk);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            if disconnect {
                // 先读完已到达的数据：开始翻译前，英文必须已经发出。
                tokio::select! {
                    biased;
                    () = read => {}
                    () = translating.notified() => {}
                }
            } else {
                read.await;
            }
        })
        .await
        .expect("流不能卡住");
        drop(stream);
        let got = transcript(std::str::from_utf8(&wire).unwrap());
        let (expected, status) = match case {
            0 => ("回显Done.〔Done.〕译文<stop>", 200),
            1 => ("回显Done.<stop>", 200),
            _ => ("Done.", 499),
        };
        assert_eq!(got, expected);
        let row = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(row) = sink.take_usage_rows().pop() {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("应写入用量");
        assert_eq!((row.status, row.output_tokens), (Some(status), 3));
        assert_eq!(engine.health().active_leases, 0);
        server.abort();
    }
    assert_eq!(*service.0.lock().unwrap(), ["Done."]);
}
