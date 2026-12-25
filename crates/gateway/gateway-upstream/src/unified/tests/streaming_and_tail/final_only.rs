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

struct PendingFinal;
#[async_trait::async_trait]
impl crate::prompt_translation::ReplyInjection for PendingFinal {
    fn final_only(&self) -> bool {
        true
    }
    fn echo(&self) -> String {
        String::new()
    }
    async fn translate(&self, _: &str, _: bool) -> String {
        std::future::pending().await
    }
    fn segment(&self, _: &str, _: &str) -> String {
        unreachable!()
    }
}

#[tokio::test]
async fn same_batch_english_arrives_before_translation_and_disconnect_cancels_it() {
    let (tx, rx) = mpsc::channel(1);
    let mut reply = crate::reply_injection::ReplyStream::new(Arc::new(PendingFinal), tx, None);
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
