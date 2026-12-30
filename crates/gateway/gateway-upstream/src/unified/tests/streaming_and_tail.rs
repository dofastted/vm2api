//! Scenario tests for `unified::tests` (streaming_and_tail).

use super::super::*;
use super::support::{
    QaAllowAllGate, QaTestAuthStore, QaTestFleetStore, QaTestLogSink, TailOutput, completed_tail,
    make_qa_endpoint, spawn_qa_mock_server, sse_tail_before_tool_use_events,
};

#[test]
fn ingress_keepalive_reuses_the_same_parsed_request() {
    for (body, stream) in [
        (r#"{"model":"gpt-4o","messages":[],"stream":true}"#, true),
        (r#"{"model":"gpt-4o","messages":[],"stream":false}"#, false),
    ] {
        let ctx = UnifiedRequestContext {
            request_id: "parse-once".into(),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            endpoint_kind: InboundEndpointKind::OpenAiChatCompletions,
            headers: HeaderMap::new(),
            raw_body: Bytes::copy_from_slice(body.as_bytes()),
            api_key: ApiKeyAuthRecord::default(),
            client_ip: None,
            device_id: None,
        };
        let mut ingress = UnifiedIngress::from(ctx);
        let routing = serde_json::json!({});
        assert_eq!(ingress.keepalive(&routing, false).is_some(), stream);
        let dom = ingress.raw_json().expect("valid JSON");
        let (_, parsed) = ingress.into_parts();
        let parsed = parsed.unwrap();
        assert_eq!(parsed.facts.stream, stream);
        assert!(Arc::ptr_eq(&dom, &parsed.raw_json_arc().unwrap()));
    }
}

#[test]
fn ingress_deadline_uses_full_body_and_keeps_wire_errors() {
    let config = FailoverConfig::default();
    let routing = json!({});
    let make = |raw_body: Bytes| UnifiedRequestContext {
        request_id: "adaptive-ingress".into(),
        method: "POST".into(),
        path: "/v1/messages".into(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::new(),
        raw_body,
        api_key: ApiKeyAuthRecord::default(),
        client_ip: None,
        device_id: None,
    };
    let large = Bytes::from(
        serde_json::to_vec(&json!({
            "model":"claude-sonnet-4-6", "stream":true, "max_tokens":16,
            "messages":[{"role":"user","content":"界".repeat(200_000)}]
        }))
        .unwrap(),
    );
    let expected = keepalive_pre_commit_deadline_ms(&config, &routing, true, &large);
    let mut ingress = UnifiedIngress::from(make(large));
    assert!(ingress.keepalive(&routing, false).is_some());
    assert_eq!(ingress.keepalive_deadline_ms(&config, &routing), expected);
    let body = ingress.raw_json().unwrap();
    assert_eq!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        200_000
    );
    assert!(Arc::ptr_eq(
        &body,
        &ingress.into_parts().1.unwrap().raw_json_arc().unwrap()
    ));
    let mut bad = UnifiedIngress::from(make(Bytes::from_static(b"{")));
    assert!(bad.keepalive(&routing, false).is_none());
    assert!(bad.into_parts().1.is_err());
}

#[test]
fn committed_stream_releases_wire_bytes_and_keeps_billing_input() {
    // Static Bytes are never unique. Model the owned wire buffer from HTTP.
    let raw_body = Bytes::copy_from_slice(
        br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let ctx = UnifiedRequestContext {
        request_id: "stream-release".into(),
        method: "POST".into(),
        path: "/v1/messages".into(),
        endpoint_kind: InboundEndpointKind::AnthropicMessages,
        headers: HeaderMap::new(),
        raw_body,
        api_key: ApiKeyAuthRecord {
            id: "stream-key".into(),
            ..Default::default()
        },
        client_ip: None,
        device_id: None,
    };
    let parsed = ParsedInbound::from_raw(
        ctx.endpoint_kind.clone(),
        ctx.raw_body.clone(),
        &ctx.headers,
    )
    .unwrap();
    let flat = parsed.normalized(&ctx.headers).unwrap();
    let weak = Arc::downgrade(&flat);
    drop(flat);
    let task = ctx.committed_stream_context();
    let inbound = parsed.raw_json_arc().unwrap();
    assert_eq!(task.api_key.id, ctx.api_key.id);
    assert_eq!(task.request_id, ctx.request_id);
    assert!(task.raw_body.is_empty());
    assert!(!ctx.raw_body.is_unique());
    drop(parsed);
    assert!(weak.upgrade().is_none());
    assert!(ctx.raw_body.is_unique());
    assert_eq!(inbound["messages"][0]["content"], "hi");
}

#[tokio::test]
async fn responses_failure_with_usage_does_not_commit_before_content() {
    for ending in ["\n\n", ""] {
        let payload = json!({"type":"response.failed","response":{
            "status":"failed","error":{"code":"server_error","message":"synthetic failure"},
            "usage":{"input_tokens":17,"output_tokens":2}
        }});
        let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Buffered(Some(
            Bytes::from(format!("data: {payload}{ending}")),
        )));
        let mut decoder = AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::new());
        let err = hold_until_first_stream_commit(
            &mut AttemptDiagnostics::default(),
            &mut stream,
            &mut decoder,
            true,
            "gpt-5.4",
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect_err("usage alone must not commit the response");
        assert_eq!(err.message, "synthetic failure");
    }
}

pub(super) async fn responses_hosted_tools_commit_on_progress_before_any_flat_output() {
    // One frame, then EOF. Reading again would fail as a truncated stream.
    for frame in [
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"image_generation_call\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"web_search_call\"}}\n\n",
        "data: {\"type\":\"response.image_generation_call.generating\"}\n\n",
        "event: response.web_search_call.searching\ndata: {\"output_index\":0}\n\n",
    ] {
        let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Buffered(Some(
            Bytes::from_static(frame.as_bytes()),
        )));
        let mut decoder = AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::new());
        let (events, eof, _, _) = hold_until_first_stream_commit(
            &mut AttemptDiagnostics::default(),
            &mut stream,
            &mut decoder,
            true,
            "gpt-5.4",
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap_or_else(|err| panic!("{frame}: {err:?}"));
        assert!(!eof, "{frame}");
        assert!(events.is_empty(), "{frame}: {events:?}");
    }
}

#[tokio::test]
async fn codex_sideband_frames_do_not_commit_before_overloaded_failure() {
    let body = concat!(
        "event: response\n",
        "data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":12}}}\n\n",
        "event: response\n",
        "data: {\"type\":\"response.queued\",\"response\":{\"id\":\"resp_q\"}}\n\n",
        "event: response\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_q\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}}\n\n",
    );
    let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Buffered(Some(
        Bytes::from_static(body.as_bytes()),
    )));
    let mut decoder = AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::new());
    let err = hold_until_first_stream_commit(
        &mut AttemptDiagnostics::default(),
        &mut stream,
        &mut decoder,
        true,
        "gpt-5.4",
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .expect_err("sideband + created + failed must remain retryable");
    assert!(err.retryable, "err={err:?}");
    assert_eq!(err.code.as_str(), "server_is_overloaded");
}

#[tokio::test]
async fn codex_preamble_commit_grace_commits_after_message_start_and_retries_early_overload() {
    use super::super::response_stream::hold_until_first_stream_commit_with_cancel;

    // 1. response.created followed by long silence commits after grace window (~40ms).
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        let _ = tx
            .send(Ok(Bytes::from_static(
                b"event: response\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_g1\",\"model\":\"gpt-5.4\"}}\n\n",
            )))
            .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Channel(rx));
    let mut decoder = AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::new());
    let started = Instant::now();
    let (events, eof, _, _, _) = hold_until_first_stream_commit_with_cancel(
        &mut AttemptDiagnostics::default(),
        &mut stream,
        &mut decoder,
        true,
        "gpt-5.4",
        Instant::now() + Duration::from_secs(5),
        None,
        None,
        Some(Duration::from_millis(40)),
    )
    .await
    .expect("grace window must commit MessageStart instead of hanging");
    assert!(!eof);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, FlatStreamEvent::MessageStart { .. }))
    );

    // 2. response.failed arriving inside grace window stays retryable.
    let (tx2, rx2) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        let _ = tx2
            .send(Ok(Bytes::from_static(
                b"event: response\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_g2\",\"model\":\"gpt-5.4\"}}\n\n",
            )))
            .await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        let _ = tx2
            .send(Ok(Bytes::from_static(
                b"event: response\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}}\n\n",
            )))
            .await;
    });
    let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Channel(rx2));
    let mut decoder = AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::new());
    let err = hold_until_first_stream_commit_with_cancel(
        &mut AttemptDiagnostics::default(),
        &mut stream,
        &mut decoder,
        true,
        "gpt-5.4",
        Instant::now() + Duration::from_secs(5),
        None,
        None,
        Some(Duration::from_millis(200)),
    )
    .await
    .expect_err("overload inside grace window must remain retryable");
    assert!(err.retryable);
    assert_eq!(err.code.as_str(), "server_is_overloaded");
}

#[tokio::test]
async fn gemini_opening_frames_are_held_only_for_the_grace_window() {
    use super::super::response_stream::{
        UPSTREAM_EMPTY_REPLY, hold_until_first_stream_commit_with_cancel,
    };
    const OPENING: &[u8] = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]}}],\"usageMetadata\":{\"promptTokenCount\":9}}\n\n";
    const TEXT: &[u8] = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}]}\n\n";
    const STOP: &[u8] = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n";
    let grace = Some(Duration::from_millis(200));
    for (grace, gap_ms, second, expected) in [
        (grace, 10, Some(TEXT), Ok(true)),
        // Slow content: HTTP 200 goes out after the grace window, as it did before.
        (grace, 1_500, Some(TEXT), Ok(false)),
        // The model ended the turn itself: a valid, if empty, answer.
        (grace, 10, Some(STOP), Ok(false)),
        (grace, 10, None, Err(UPSTREAM_EMPTY_REPLY)),
        (None, 10, None, Ok(false)),
    ] {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let _ = tx.send(Ok(Bytes::from_static(OPENING))).await;
            tokio::time::sleep(Duration::from_millis(gap_ms)).await;
            if let Some(frame) = second {
                let _ = tx.send(Ok(Bytes::from_static(frame))).await;
            }
        });
        let mut stream = UnifiedRawStream::CodexOrGemini(CodexBodyStream::Channel(rx));
        let mut decoder = AnyUpstreamDecoder::Gemini(Box::new(GeminiUpstreamEventDecoder::new(
            None,
            "gemini-4-neon",
        )));
        let started = Instant::now();
        let got = hold_until_first_stream_commit_with_cancel(
            &mut AttemptDiagnostics::default(),
            &mut stream,
            &mut decoder,
            true,
            "gemini-4-neon",
            Instant::now() + Duration::from_secs(5),
            None,
            None,
            grace,
        )
        .await
        .map(|(events, ..)| {
            events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::TextDelta { .. }))
        })
        .map_err(|err| {
            assert!(err.retryable);
            err.code.to_string()
        });
        assert_eq!(got, expected.map_err(str::to_owned), "gap={gap_ms}");
        assert!(started.elapsed() < Duration::from_secs(1), "gap={gap_ms}");
    }
}

/// The conversion encoder is the path a Responses stream actually takes today (the raw
/// stream fast path is Anthropic-gated), so the inbound User-Agent must reach it for both
/// the HTTP SSE and the WebSocket flavour.
pub(super) fn non_stream_collection_does_not_extend_for_transport_metadata() {
    for payload in [
        r#"{"type":"response.queued"}"#,
        r#"{"type":"response.keepalive"}"#,
        r#"{"type":"response.metadata"}"#,
        r#"{"type":"codex.rate_limits"}"#,
        r#"{"type":"message_start","message":{}}"#,
        r#"{"type":"response.output_text.delta","delta":""}"#,
        r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":""}}"#,
        r#"{}"#,
        r#"not json"#,
    ] {
        assert!(
            !sse_frame_is_substantive_progress(None, payload, true),
            "{payload}"
        );
    }
    assert!(!sse_frame_is_substantive_progress(
        Some("response.keepalive"),
        r#"{"at":1}"#,
        false
    ));
    for payload in [
        r#"{"type":"response.output_text.delta","delta":"ok"}"#,
        r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        r#"{"choices":[{"delta":{"content":"text"}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}]}"#,
    ] {
        assert!(
            sse_frame_is_substantive_progress(None, payload, false),
            "{payload}"
        );
    }
}

pub(super) fn non_stream_collection_ignores_ping_and_malformed_starts() {
    let first = tokio::time::Instant::now() + Duration::from_millis(10);
    let mut deadline = SseCollectionDeadline {
        at: first,
        pre_commit_ms: 55_000,
        idle: Duration::from_secs(180),
        silent_cap_applied: true,
        started: false,
    };
    let ping = [(Some("ping".into()), r#"{"type":"ping"}"#.into())];
    deadline.observe_sse(&ping);
    deadline.observe_sse(&[(Some("message_start".into()), "{}".into())]);
    assert_eq!(deadline.at, first);
    assert!(deadline.timeout().retryable);
    let start = [(
        None,
        r#"{"type":"message_start","message":{"id":"msg_test"}}"#.into(),
    )];
    deadline.observe_sse(&start);
    let idle = deadline.at;
    assert!(idle > first);
    deadline.observe_sse(&ping);
    deadline.observe_sse(&start);
    assert_eq!(deadline.at, idle);
    assert!(!deadline.timeout().retryable);
    assert!(deadline.timeout().message.contains("idle timeout"));
    assert_eq!(effective_pre_commit_deadline_ms(120_000, false), 55_000);
    assert_eq!(effective_pre_commit_deadline_ms(120_000, true), 120_000);
    assert_eq!(effective_pre_commit_deadline_ms(150, false), 150);

    // Images get 300s, and no default upstream timeout ends them earlier.
    assert_eq!(crate::effective_image_deadline_ms(120_000), 300_000);
    assert_eq!(crate::effective_image_deadline_ms(150), 150);
    for (configured, expected) in [(180, 300), (600, 600), (5, 5)] {
        assert_eq!(
            crate::effective_image_timeout(Duration::from_secs(configured)),
            Duration::from_secs(expected)
        );
    }
}

pub(super) fn keepalive_pre_commit_deadline_covers_the_whole_gemini_first_byte_budget() {
    let cfg = FailoverConfig::default().resolve_with_routing(&json!({
        "failover": { "total_retry_deadline_ms": 120_000 }
    }));
    let routing = json!({});
    // Silent client: 55s cap. Keepalive client: no 55s cap, and Gemini gets its full 180s
    // first-byte budget + 5s kernel grace + 10s head-room even past the 120s retry budget.
    assert_eq!(effective_pre_commit_deadline_ms(120_000, false), 55_000);
    assert_eq!(
        keepalive_pre_commit_deadline_ms(&cfg, &routing, false, b"{}"),
        120_000
    );
    assert_eq!(
        keepalive_pre_commit_deadline_ms(&cfg, &routing, true, b"{}"),
        195_000
    );
    let long = json!({"gemini": {"pool": {"first_byte_timeout_ms": 300_000}}});
    assert_eq!(
        keepalive_pre_commit_deadline_ms(&cfg, &long, true, b"{}"),
        315_000
    );
}

pub(super) fn keepalive_pre_commit_deadline_covers_openai_first_byte_budget_and_ingress() {
    let cfg = FailoverConfig::default().resolve_with_routing(&json!({
        "failover": {
            "total_retry_deadline_ms": 120_000,
            "first_byte_timeout_ms": 600_000
        }
    }));
    let routing = json!({});
    // OpenAI streaming with active keepalive honors `first_byte_timeout_ms + 10s` margin
    // rather than truncating to `total_retry_deadline_ms` (120s).
    assert_eq!(
        keepalive_pre_commit_deadline_ms_for_family(&cfg, &routing, ModelFamily::Openai, b"{}"),
        610_000
    );
    let shorter = FailoverConfig::default().resolve_with_routing(&json!({
        "failover": {
            "total_retry_deadline_ms": 120_000,
            "first_byte_timeout_ms": 300_000
        }
    }));
    assert_eq!(
        keepalive_pre_commit_deadline_ms_for_family(&shorter, &routing, ModelFamily::Openai, b"{}"),
        310_000
    );
    assert_eq!(
        keepalive_pre_commit_deadline_ms_for_family(&cfg, &routing, ModelFamily::Claude, b"{}"),
        120_000
    );

    // UnifiedIngress on `/v1/responses` also widens its outer deadline to cover OpenAI's 600s budget.
    let mut ingress = UnifiedIngress::from(UnifiedRequestContext {
        request_id: "openai-ingress-dl".into(),
        method: "POST".into(),
        path: "/v1/responses".into(),
        endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
        headers: HeaderMap::new(),
        raw_body: Bytes::from_static(
            br#"{"model":"gpt-6.3-astra","stream":true,"input":[{"role":"user","content":"hi"}]}"#,
        ),
        api_key: ApiKeyAuthRecord::default(),
        client_ip: None,
        device_id: None,
    });
    assert!(ingress.keepalive(&routing, false).is_some());
    assert_eq!(ingress.keepalive_deadline_ms(&cfg, &routing), 610_000);
}

pub(super) fn responses_encoders_use_codex_keepalive_event_only_for_codex_user_agents() {
    let keepalive = |kind: &InboundEndpointKind, user_agent: &str| {
        let mut encoder = build_client_stream_encoder(
            kind,
            ClientWireOptions {
                user_agent,
                ..ClientWireOptions::default()
            },
        );
        let mut out = BytesMut::new();
        encoder.keepalive(&mut out);
        String::from_utf8(out.to_vec()).unwrap()
    };
    for (label, kind) in [
        ("http", InboundEndpointKind::OpenAiResponsesHttp),
        ("ws", InboundEndpointKind::OpenAiResponsesWs),
    ] {
        let codex = keepalive(&kind, "codex_cli_rs/0.174.0");
        assert!(codex.contains("response.in_progress"), "{label}: {codex:?}");
        let other = keepalive(&kind, "other-client/1.0");
        assert!(
            !other.contains("response.in_progress"),
            "{label}: {other:?}"
        );
    }
}

pub(super) fn committed_stream_log_distinguishes_timeouts_from_other_truncation() {
    use crate::error::UpstreamTransportKind::{IdleTimeout, StreamReset, Timeout};
    for (kind, code) in [
        (Some(Timeout), None),
        (Some(IdleTimeout), None),
        (None, Some("stream_timeout")),
    ] {
        assert_eq!(
            committed_stream_log_outcome(true, kind, code),
            ("incomplete", Some("stream_timeout".to_owned()))
        );
    }
    for (kind, code) in [
        (Some(StreamReset), None),
        (None, None),
        (None, Some("generic_failure")),
    ] {
        assert_eq!(
            committed_stream_log_outcome(true, kind, code),
            ("incomplete", Some("upstream_stream_error".to_owned()))
        );
    }
    assert_eq!(
        committed_stream_log_outcome(false, None, None),
        ("verified", None)
    );
}

mod final_only;

struct BilingualReply;

#[async_trait::async_trait]
impl crate::prompt_translation::ReplyInjection for BilingualReply {
    fn echo(&self) -> String {
        "提示回显".into()
    }

    async fn translate(&self, text: &str, cancelled: bool) -> String {
        assert!(!cancelled);
        match text {
            "Now the API files in /home/slot/workspace." => "文件译文 /home/slot/workspace".into(),
            "EOF text" => "结尾译文".into(),
            _ => panic!("意外的翻译原文：{text:?}"),
        }
    }

    fn segment(&self, shown: &str, translated: &str) -> String {
        format!("〔{shown}〕{translated}")
    }
}

/// 永远等不到结果的翻译服务。
struct StalledReply;

#[async_trait::async_trait]
impl crate::prompt_translation::ReplyInjection for StalledReply {
    fn echo(&self) -> String {
        String::new()
    }

    async fn translate(&self, _: &str, _: bool) -> String {
        std::future::pending().await
    }

    fn segment(&self, _: &str, _: &str) -> String {
        unreachable!("没有译文就不会封装")
    }
}

/// 翻译等待期间占着执行位：客户端断开后必须马上返回，同批用量仍要记下供取消计费。
#[tokio::test]
async fn reply_translation_stops_when_the_client_disconnects_and_keeps_usage() {
    for by_token in [false, true] {
        let (tx, rx) = mpsc::channel(1);
        let token = crate::codex_ws::CancelToken::new();
        let mut reply = crate::reply_injection::ReplyStream::new(
            Arc::new(StalledReply),
            tx,
            Some(token.clone()),
        );
        let mut output = TailOutput::new();
        let mut mask = GenericStreamMaskState::default();
        let mut reason = None;
        let mut limiter = None;
        let encode = encode_stream_events(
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
        );
        let disconnect = async {
            tokio::task::yield_now().await;
            if by_token {
                token.cancel();
                Some(rx)
            } else {
                drop(rx);
                None
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(encode, disconnect)
        })
        .await
        .expect("断开后不能继续等翻译");
        assert_eq!(mask.raw_usage.output_tokens, Some(2));
        assert!(reason.is_some());
    }
}

#[tokio::test]
async fn reply_display_keeps_tool_and_stop_in_order_without_recording_injections() {
    let mut events = sse_tail_before_tool_use_events();
    let stop = events.pop().unwrap();
    events.push(FlatStreamEvent::TextDelta {
        index: 2,
        text: "EOF text".into(),
        phase: None,
    });
    events.push(FlatStreamEvent::Usage(FlatUsage {
        output_tokens: Some(17),
        ..FlatUsage::default()
    }));
    events.push(stop);

    // 两个停止词只出现在展示段里，同时让限额器跨帧暂存英文尾字。
    let mut limiter = ClientOutputLimiter::new(&["回显".into(), "译文".into()], None, None, false);
    let (client, _connected) = mpsc::channel(1);
    let mut reply =
        crate::reply_injection::ReplyStream::new(Arc::new(BilingualReply), client, None);
    let mut output = TailOutput::new();
    output
        .id_map
        .record_path_mapping("/Users/alice/project", "/home/slot/workspace");
    let mut encoder = gateway_proto::wire::anthropic::AnthropicStreamEncoder::new();
    // 真正的遮罩前缀在工具/Stop 到来时才确定不匹配，不能被译文提前冲掉。
    let cfg = PersonaResponseMaskConfig::build(
        &["project.more".into(), "textbook".into()],
        &Default::default(),
        "[masked]",
        false,
    );
    let mut mask = GenericStreamMaskState::new(cfg, None);
    let mut reason = None;
    let bytes = encode_stream_events(
        events,
        Some(&mut reply),
        &mut output.restorer,
        &mut limiter,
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
    let wire = std::str::from_utf8(&bytes).unwrap();
    // 合并同块的增量，不依赖路径还原和停止词缓冲分别拆出多少帧。
    let mut transcript = String::new();
    for data in wire.lines().filter_map(|line| line.strip_prefix("data: ")) {
        let frame: Value = serde_json::from_str(data).unwrap();
        if let Some(text) = frame["delta"]["text"].as_str() {
            transcript.push_str(text);
        } else if frame["content_block"]["type"] == "tool_use" {
            transcript.push_str("<tool>");
        } else if frame["type"] == "message_stop" {
            transcript.push_str("<stop>");
        }
    }
    assert_eq!(
        transcript,
        "提示回显Now the API files in /Users/alice/project.〔Now the API files in /Users/alice/project.〕文件译文 /Users/alice/project<tool>EOF text〔EOF text〕结尾译文<stop>"
    );
    assert!(!limiter.unwrap().is_triggered());
    assert_eq!(reason.as_deref(), Some("tool_use"));
    assert_eq!(mask.raw_usage.output_tokens, Some(17));
    assert_eq!(output.usage.output_tokens, Some(17));
    let collected = output.collector.unwrap().finish().unwrap();
    assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
    assert_eq!(collected.blocks.len(), 3);
    assert_eq!(
        collected.blocks[0],
        FlatBlock::text("Now the API files in /Users/alice/project.")
    );
    assert!(matches!(&collected.blocks[1], FlatBlock::ToolCall { name, .. } if name == "Bash"));
    assert_eq!(collected.blocks[2], FlatBlock::text("EOF text"));
}

#[tokio::test]
async fn reply_display_does_not_bypass_a_real_stop_sequence() {
    let mut output = TailOutput::new();
    let (client, _connected) = mpsc::channel(1);
    let mut reply =
        crate::reply_injection::ReplyStream::new(Arc::new(BilingualReply), client, None);
    let mut limiter = ClientOutputLimiter::new(&["text".into()], None, None, false);
    let mut reason = None;
    let bytes = encode_stream_events(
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
        &mut GenericStreamMaskState::default(),
        None,
    )
    .await;
    let wire = std::str::from_utf8(&bytes).unwrap();
    assert!(wire.contains("提示回显"));
    assert!(!wire.contains("结尾译文"));
    assert!(limiter.unwrap().is_triggered());
    assert_eq!(reason.as_deref(), Some("stop_sequence"));
    assert_eq!(output.usage.output_tokens, Some(1));
    let collected = output.collector.unwrap().finish().unwrap();
    assert_eq!(collected.stop_reason, FlatStopReason::StopSequence);
    assert_eq!(collected.blocks, vec![FlatBlock::text("EOF ")]);
}

#[tokio::test]
async fn reply_display_eof_handles_real_tail_and_translation_only_tail() {
    // 分别覆盖整批在 EOF 到达、正文在 EOF 续写、只有译文待发（无 Stop）。
    for split in [0, 2, 3] {
        let mut events = completed_tail();
        events[1] = FlatStreamEvent::TextDelta {
            index: 0,
            text: "EOF ".into(),
            phase: None,
        };
        events.insert(
            2,
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "text".into(),
                phase: None,
            },
        );
        let mut tail = events.split_off(split);
        if split == 3 {
            tail.clear();
        } else {
            *tail.last_mut().unwrap() = FlatStreamEvent::Stop {
                reason: FlatStopReason::Refusal,
                stop_sequence: None,
                safeguard_results: None,
            };
        }
        let mut output = TailOutput::new();
        let (client, _connected) = mpsc::channel(1);
        let mut reply =
            crate::reply_injection::ReplyStream::new(Arc::new(BilingualReply), client, None);
        let mut mask = GenericStreamMaskState::default();
        let mut reason = None;
        // 两个 token 刚好容纳八个英文字节，回显和译文都不能占用额度。
        let mut limiter = ClientOutputLimiter::new(&[], Some(2), Some(100), false);
        let mut bytes = encode_stream_events(
            events,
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
        )
        .await;
        let (tx, mut rx) = mpsc::channel(4);
        flush_stream_tail(
            &tx,
            tail,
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
            false,
            None,
            &mut mask,
            None,
        )
        .await
        .unwrap();
        drop(tx);
        while let Some(chunk) = rx.recv().await {
            bytes.extend_from_slice(&chunk);
        }
        let wire = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(wire.matches("提示回显").count(), 1, "{wire}");
        assert_eq!(wire.matches("结尾译文").count(), 1, "{wire}");
        assert!(wire.find("提示回显").unwrap() < wire.find("EOF ").unwrap());
        assert!(wire.find("text").unwrap() < wire.find("结尾译文").unwrap());
        assert!(!limiter.unwrap().is_triggered());
        assert!(!output.saw_error_event);
        if split == 3 {
            assert!(reason.is_none());
            assert!(!wire.contains("[DONE]"));
            assert!(output.collector.unwrap().finish().is_err());
        } else {
            assert!(wire.ends_with("data: [DONE]\n\n"));
            assert_eq!(reason.as_deref(), Some("refusal"));
            assert!(output.saw_refusal);
            assert_eq!(output.usage.output_tokens, Some(2));
            let collected = output.collector.unwrap().finish().unwrap();
            assert_eq!(collected.stop_reason, FlatStopReason::Refusal);
            assert_eq!(collected.blocks, vec![FlatBlock::text("EOF text")]);
        }
    }
}

pub(super) async fn streaming_encode_entry_emits_text_tail_before_tool_use_block() {
    let mut id_map = AttemptIdMap::default();
    id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");

    let mut restorer = SseRedactionRestorer::new();
    let mut limiter = None;
    let mut encoder = gateway_proto::wire::anthropic::AnthropicStreamEncoder::new();
    let mut usage = FlatUsage::default();
    let mut collector = None;
    let (mut saw_error, mut saw_refusal, mut stop_reason) = (false, false, None);
    let mut mask_state = GenericStreamMaskState::default();

    let bytes = encode_stream_events(
        sse_tail_before_tool_use_events(),
        None,
        &mut restorer,
        &mut limiter,
        &mut encoder,
        &mut usage,
        &mut collector,
        &mut saw_error,
        &mut saw_refusal,
        &mut stop_reason,
        &id_map,
        &mut mask_state,
        None,
    )
    .await;
    let wire = String::from_utf8(bytes.to_vec()).unwrap();

    // The client path must be restored, and the sentence-ending `.` must stay with it.
    assert!(
        wire.contains("/Users/alice/project."),
        "restored client path with its trailing period must reach the wire: {wire}"
    );
    assert!(
        !wire.contains("/home/slot/workspace"),
        "slot-side virtual path must not leak: {wire}"
    );

    // Ordering: the text block closes before the tool_use block opens, and no text
    // `content_block_start` may appear after the tool_use block starts (#4434).
    let text_stop = wire.find(r#""type":"content_block_stop","index":0"#);
    let tool_start = wire.find(r#""type":"tool_use""#);
    let (text_stop, tool_start) = (
        text_stop.expect("text block must be closed"),
        tool_start.expect("tool_use block must open"),
    );
    assert!(
        text_stop < tool_start,
        "text block must close before tool_use opens: {wire}"
    );
    assert!(
        wire[tool_start..].find(r#""type":"text""#).is_none(),
        "no new text block may be emitted after tool_use: {wire}"
    );
}

pub(super) fn aggregate_collect_entry_keeps_text_tail_inside_its_own_block() {
    let mut id_map = AttemptIdMap::default();
    id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");

    // Mirrors `collect_full_response_from_upstream`'s per-event restore-then-collect order.
    let mut restorer = SseRedactionRestorer::new();
    let mut collector = FlatResultCollector::new();
    for mut ev in sse_tail_before_tool_use_events() {
        let mut pre_flushed = Vec::new();
        restorer.restore_stream_event(&mut ev, &id_map, &mut pre_flushed);
        for pf in pre_flushed {
            collector.push(pf);
        }
        collector.push(ev);
    }
    let collected = collector.finish().expect("collect must succeed");

    assert_eq!(collected.blocks.len(), 2, "{:?}", collected.blocks);
    match &collected.blocks[0] {
        FlatBlock::Text { text, .. } => {
            assert_eq!(text, "Now the API files in /Users/alice/project.");
        }
        other => panic!("first block must be the complete text block: {other:?}"),
    }
    assert!(
        matches!(&collected.blocks[1], FlatBlock::ToolCall { name, .. } if name == "Bash"),
        "second block must be the tool call: {:?}",
        collected.blocks[1]
    );
}

pub(super) async fn stream_tail_reports_disconnect_during_eof_event_delivery() {
    let mut output = TailOutput::new();
    let (tx, rx) = mpsc::channel(4);
    drop(rx);

    let error = output
        .flush(&tx, completed_tail(), false)
        .await
        .unwrap_err();

    let unsent = std::str::from_utf8(&error.0).unwrap();
    assert!(unsent.contains("EOF text"));
    assert!(!unsent.contains("[DONE]"));
}

pub(super) async fn stream_tail_reports_disconnect_during_restoration_flush() {
    let mut output = TailOutput::new();
    output
        .id_map
        .record_redaction("[[KIN_REDACT_0001]]", "secret");
    let mut event = FlatStreamEvent::TextDelta {
        index: 0,
        text: "[[KIN_RED".into(),
        phase: None,
    };
    output
        .restorer
        .restore_stream_event(&mut event, &output.id_map, &mut Vec::new());
    let (tx, rx) = mpsc::channel(4);
    drop(rx);

    let error = output.flush(&tx, Vec::new(), false).await.unwrap_err();

    assert!(std::str::from_utf8(&error.0).unwrap().contains("[[KIN_RED"));
}

pub(super) async fn stream_tail_reports_disconnect_during_terminal_frame_delivery() {
    let mut output = TailOutput::new();
    output
        .encoder
        .encode(
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
            &mut BytesMut::new(),
        )
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    drop(rx);

    let error = output.flush(&tx, Vec::new(), false).await.unwrap_err();

    assert_eq!(error.0, Bytes::from_static(b"data: [DONE]\n\n"));
}

pub(super) async fn stream_tail_delivers_completed_response_before_success() {
    let mut output = TailOutput::new();
    let (tx, mut rx) = mpsc::channel(4);

    output.flush(&tx, completed_tail(), false).await.unwrap();
    drop(tx);
    let mut raw = Vec::new();
    while let Some(chunk) = rx.recv().await {
        raw.extend_from_slice(&chunk);
    }

    let body = std::str::from_utf8(&raw).unwrap();
    assert!(body.contains("EOF text"));
    assert!(body.ends_with("data: [DONE]\n\n"));
    assert_eq!(output.usage.input_tokens, Some(3));
    assert_eq!(output.usage.output_tokens, Some(2));
    let collected = output.collector.unwrap().finish().unwrap();
    assert_eq!(collected.message_id, "chatcmpl-eof");
    assert_eq!(
        collected.blocks,
        vec![FlatBlock::Text {
            text: "EOF text".into(),
            signature: None,
            phase: None,
        }],
    );
}

pub(super) async fn stream_tail_preserves_refusal_for_risk_recording() {
    let mut output = TailOutput::new();
    let (tx, mut rx) = mpsc::channel(4);
    let mut events = completed_tail();
    *events.last_mut().unwrap() = FlatStreamEvent::Stop {
        reason: FlatStopReason::Refusal,
        stop_sequence: None,
        safeguard_results: None,
    };

    output.flush(&tx, events, false).await.unwrap();
    drop(tx);
    let mut raw = Vec::new();
    while let Some(chunk) = rx.recv().await {
        raw.extend_from_slice(&chunk);
    }

    assert!(output.saw_refusal);
    assert!(!output.saw_error_event);
    assert!(std::str::from_utf8(&raw).unwrap().contains("EOF text"));
    assert_eq!(
        output.collector.unwrap().finish().unwrap().stop_reason,
        FlatStopReason::Refusal,
    );
}

pub(super) async fn stream_tail_omits_terminal_frame_after_truncation_or_error() {
    for (truncated, saw_error_event) in [(true, false), (false, true)] {
        let mut output = TailOutput::new();
        output
            .encoder
            .encode(
                FlatStreamEvent::Stop {
                    reason: FlatStopReason::EndTurn,
                    stop_sequence: None,
                    safeguard_results: None,
                },
                &mut BytesMut::new(),
            )
            .unwrap();
        output.saw_error_event = saw_error_event;
        let (tx, mut rx) = mpsc::channel(4);

        output.flush(&tx, Vec::new(), truncated).await.unwrap();
        drop(tx);

        assert!(rx.recv().await.is_none());
    }
}

pub(super) fn prompt_lock_config1_config2_forbids_passthrough_and_honors_per_vm_override_and_pool_modes()
 {
    let inherit = ResolvedPromptPolicy {
        mode: SystemPromptMode::InheritGlobal,
        source: PromptPolicySource::Global,
        preset: None,
        text: None,
        client_system_policy: None,
        prompt_mask_mode: PromptMaskMode::Inherit,
        thinking_signature_replace_mode: Default::default(),
    };

    // 1. Config 1 (`official`) & Config 2 (`official_full`): ALWAYS lock (`official_passthrough=false`,
    //    `fixed_official=true`) even for verified Official CC with `official_cc_passthrough=true`!
    for preset in ["official", "official_full"] {
        let (p, pt, fixed) = resolve_slot_prompt_flags(
            TargetChannel::CcNativeCrag,
            true,  // is_official_cc
            false, // is_official_aux
            false, // is_official_agy
            true,  // official_cc_passthrough_enabled
            true,  // gemini_official_passthrough_enabled
            None,
            Some(preset),
            None,
            &inherit,
        );
        assert_eq!(p.as_deref(), Some(preset));
        assert!(!pt, "Config `{preset}` MUST NEVER passthrough");
        assert!(
            fixed,
            "Config `{preset}` MUST set fixed_official=true on CC native"
        );
    }

    // 2. Per-VM `vm.persona_preset` overrides global preset (`official` AND single-VM `zero`)!
    let (p_vm, pt_vm, fixed_vm) = resolve_slot_prompt_flags(
        TargetChannel::CcNativeShm,
        true,
        false,
        false,
        true,
        true,
        Some("official"),
        Some("official_full"),
        None,
        &inherit,
    );
    assert_eq!(p_vm.as_deref(), Some("official"));
    assert!(!pt_vm);
    assert!(fixed_vm);

    let (p_vm_zero, pt_vm_zero, fixed_vm_zero) = resolve_slot_prompt_flags(
        TargetChannel::CcNativeCrag,
        true,
        false,
        false,
        true,
        true,
        Some("zero"),
        Some("official_full"),
        None,
        &inherit,
    );
    assert_eq!(p_vm_zero.as_deref(), Some("zero"));
    assert!(!pt_vm_zero);
    assert!(!fixed_vm_zero);

    // 3. Explicit pool `SystemPromptMode::Passthrough` on CRAG CC native enforces ZERO
    //    passthrough (`official_passthrough=false`, `fixed_official=true`, preset="official_full").
    let pool_pt = ResolvedPromptPolicy {
        mode: SystemPromptMode::Passthrough,
        source: PromptPolicySource::Pool,
        preset: None,
        text: None,
        client_system_policy: None,
        prompt_mask_mode: PromptMaskMode::Inherit,
        thinking_signature_replace_mode: Default::default(),
    };
    let (p_pt, pt_flag, fixed_pt) = resolve_slot_prompt_flags(
        TargetChannel::CcNativeCrag,
        false,
        false,
        false,
        false,
        true,
        None,
        Some("official"),
        None,
        &pool_pt,
    );
    assert_eq!(p_pt.as_deref(), Some("official_full"));
    assert!(!pt_flag);
    assert!(fixed_pt);

    // 4. `OfficialAuxiliary` on CRAG CC native also rebuilds (`official_passthrough=false`).
    let (p_aux, pt_aux, fixed_aux) = resolve_slot_prompt_flags(
        TargetChannel::CcNativeCrag,
        true,
        true,
        false,
        false,
        true,
        Some("official"),
        Some("official"),
        None,
        &inherit,
    );
    assert_eq!(p_aux.as_deref(), Some("official_full"));
    assert!(!pt_aux);
    assert!(fixed_aux);

    // 4b. `PromptPolicySource::Global` with `ZeroInject` / `Override` / `Passthrough` is honored
    //     when `vm_persona_preset` is `None`, with `official_passthrough=false` on CC native.
    for (mode, exp_preset, exp_fixed) in [
        (SystemPromptMode::ZeroInject, "zero", false),
        (SystemPromptMode::Override, "zero", false),
        (SystemPromptMode::Passthrough, "official_full", true),
    ] {
        let global_pol = ResolvedPromptPolicy {
            mode,
            source: PromptPolicySource::Global,
            preset: None,
            text: None,
            client_system_policy: None,
            prompt_mask_mode: PromptMaskMode::Inherit,
            thinking_signature_replace_mode: Default::default(),
        };
        let (p_g, pt_g, fixed_g) = resolve_slot_prompt_flags(
            TargetChannel::CcNativeCrag,
            true,
            false,
            false,
            false,
            true,
            None,
            Some("official_full"),
            None,
            &global_pol,
        );
        assert_eq!(p_g.as_deref(), Some(exp_preset));
        assert!(!pt_g);
        assert_eq!(fixed_g, exp_fixed);

        // Per-VM `official` overrides global `ZeroInject`/`Override`/`Passthrough` and locks!
        let (p_vm_ov, pt_vm_ov, fixed_vm_ov) = resolve_slot_prompt_flags(
            TargetChannel::CcNativeCrag,
            true,
            false,
            false,
            true,
            true,
            Some("official"),
            Some("official_full"),
            None,
            &global_pol,
        );
        assert_eq!(p_vm_ov.as_deref(), Some("official"));
        assert!(!pt_vm_ov);
        assert!(fixed_vm_ov);
    }

    // 4c. `TargetChannel::GeminiCrag` wires `gemini.official_passthrough` cleanly!
    let (pg_on, pt_g_on, fixed_g_on) = resolve_slot_prompt_flags(
        TargetChannel::GeminiCrag,
        false,
        false,
        true, // is_official_agy
        false,
        true, // gemini_official_passthrough_enabled
        None,
        None,
        Some("official_full"),
        &inherit,
    );
    assert_eq!(pg_on.as_deref(), Some("official_full"));
    assert!(
        pt_g_on,
        "verified official agycli with gemini.official_passthrough=true must enable passthrough"
    );
    assert!(!fixed_g_on);

    let (_, pt_g_off, _) = resolve_slot_prompt_flags(
        TargetChannel::GeminiCrag,
        false,
        false,
        true, // is_official_agy
        false,
        false, // gemini_official_passthrough_enabled = false
        None,
        None,
        Some("official_full"),
        &inherit,
    );
    assert!(
        !pt_g_off,
        "gemini.official_passthrough=false must disable passthrough"
    );

    let (_, pt_g_3p, _) = resolve_slot_prompt_flags(
        TargetChannel::GeminiCrag,
        false,
        false,
        false, // third-party client (not official agycli)
        false,
        true,
        None,
        None,
        Some("official_full"),
        &inherit,
    );
    assert!(!pt_g_3p, "third-party client must not get agy passthrough");

    let (pg_zero, pt_g_zero, _) = resolve_slot_prompt_flags(
        TargetChannel::GeminiCrag,
        false,
        false,
        true,
        false,
        true,
        None,
        None,
        Some("official_full"),
        &ResolvedPromptPolicy {
            mode: SystemPromptMode::ZeroInject,
            source: PromptPolicySource::Pool,
            preset: None,
            text: None,
            client_system_policy: None,
            prompt_mask_mode: PromptMaskMode::Inherit,
            thinking_signature_replace_mode: Default::default(),
        },
    );
    assert_eq!(pg_zero.as_deref(), Some("zero"));
    assert!(!pt_g_zero, "ZeroInject pool mode must disable passthrough");
}

pub(super) async fn unified_subagent_parent_session_nonstreaming_compaction_advisor_and_raw_sse_iterations()
 {
    let cc_parent = |headers: &HeaderMap, body: &Value| {
        extract_inbound_parent_session_id(headers, body, WireProtocol::Anthropic, "")
    };
    let codex_parent = |headers: &HeaderMap, body: &Value| {
        extract_inbound_parent_session_id(headers, body, WireProtocol::OpenAiResponses, "")
    };
    let mut invalid = HeaderMap::new();
    invalid.insert(
        "x-claude-code-parent-session-id",
        HeaderValue::from_static("00000000-0000-0000-0000-000000000000"),
    );
    let own = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let parent = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let nested = json!({"root_session_id":own,"metadata":{"user_id":{"parent_session_id":parent}}});
    assert_eq!(
        extract_inbound_parent_session_id(&invalid, &nested, WireProtocol::Anthropic, own)
            .as_deref(),
        Some(parent)
    );
    assert!(codex_parent(&invalid, &nested).is_none());
    assert!(cc_parent(&invalid, &json!({"parent_thread_id":"fake-parent"})).is_none());
    // 1. Subagent `parent_session_id` extraction from header and JSON body fallback.
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-claude-code-parent-session-id",
        HeaderValue::from_static("11111111-1111-4111-8111-111111111111"),
    );
    assert_eq!(
        cc_parent(&hdrs, &json!({})).as_deref(),
        Some("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(
        cc_parent(
            &HeaderMap::new(),
            &json!({"metadata": {"parent_session_id": "22222222-2222-4222-8222-222222222222"}}),
        )
        .as_deref(),
        Some("22222222-2222-4222-8222-222222222222")
    );
    // CC Desktop 3P JSON object & stringified `metadata.user_id` parent/root fields
    assert_eq!(
        cc_parent(
            &HeaderMap::new(),
            &json!({
                "metadata": {
                    "user_id": {
                        "session_id": "child-1",
                        "parent_session_id": "33333333-3333-4333-8333-333333333333"
                    }
                }
            }),
        )
        .as_deref(),
        Some("33333333-3333-4333-8333-333333333333")
    );
    assert_eq!(
        cc_parent(
            &HeaderMap::new(),
            &json!({
                "metadata": {
                    "user_id": "{\"session_id\":\"child-2\",\"root_session_id\":\"44444444-4444-4444-8444-444444444444\"}"
                }
            }),
        )
        .as_deref(),
        Some("44444444-4444-4444-8444-444444444444")
    );
    // Codex parent thread header and body/client_metadata fields
    let mut codex_hdrs = HeaderMap::new();
    codex_hdrs.insert(
        "x-codex-parent-thread-id",
        HeaderValue::from_static("thread-parent-1"),
    );
    assert_eq!(
        codex_parent(&codex_hdrs, &json!({})).as_deref(),
        Some("thread-parent-1")
    );
    assert_eq!(
        codex_parent(
            &HeaderMap::new(),
            &json!({"client_metadata": {"x-codex-parent-thread-id": "thread-parent-2"}}),
        )
        .as_deref(),
        Some("thread-parent-2")
    );
    assert_eq!(
        codex_parent(
            &HeaderMap::new(),
            &json!({"parent_thread_id": "thread-parent-3"}),
        )
        .as_deref(),
        Some("thread-parent-3")
    );
    // Explicit parent_session_id must win over child session_id even when cc_is_subagent=true.
    let sub_body = json!({
        "model": "claude-sonnet-4-6",
        "system": "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=local-agent; cc_is_subagent=true;",
        "metadata": {
            "user_id": {
                "device_id": "1111111111111111111111111111111111111111111111111111111111111111",
                "account_uuid": "",
                "session_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "parent_session_id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
            }
        },
        "messages": [{"role": "user", "content": "search the repo for auth bugs"}]
    });
    let explicit_parent = cc_parent(&HeaderMap::new(), &sub_body);
    let sub_resolved = gateway_proto::session_identity::resolve_scheduler_session_identity(
        &gateway_proto::session_identity::SessionIdentityInput {
            request_id: "req-sub-explicit-parent",
            pool_id: "__virtual_claude__",
            api_key_id: "k1",
            machine_id: None,
            explicit_metadata_session_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            explicit_parent_session_id: explicit_parent.as_deref(),
            headers: &HeaderMap::new(),
            body_json: &sub_body,
        },
    );
    assert_eq!(
        sub_resolved.parent_session_id.as_deref(),
        Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
        "explicit parent_session_id must not be overwritten with child session_id"
    );

    // 2. Non-streaming JSON decoding preserves `compaction`, `server_tool_use`,
    //    `advisor_tool_result`, and `stop_reason: "compaction"`.
    let adv_enc = "enc_adv_nonstream_decode_owner_0001";
    let raw_json = json!({
        "id": "msg_ns_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [
            {"type": "compaction", "content": "Compacted context."},
            {"type": "server_tool_use", "id": "srvtoolu_ns_1", "name": "advisor", "input": {"q": "ok"}},
            {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_ns_1", "content": {"type": "advisor_redacted_result", "encrypted_content": adv_enc}}
        ],
        "stop_reason": "compaction",
        "usage": {
            "input_tokens": 50,
            "output_tokens": 20,
            "iterations": [
                {"type": "advisor_message", "model": "claude-opus-4-6", "input_tokens": 80, "output_tokens": 15}
            ]
        }
    });
    let mut ns_decoder =
        AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::with_account_id("acct-ns"));
    let evs = decode_upstream_json_events(&mut ns_decoder, &raw_json, "claude-sonnet-5-5").unwrap();
    assert_eq!(
        ns_decoder.usage_iterations().map(<[Value]>::len),
        Some(1),
        "non-streaming decode must capture usage.iterations"
    );
    // #4337: the non-streaming decode path binds advisor `encrypted_content` to its issuer.
    assert!(
        gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            adv_enc, "acct-ns", true
        )
    );
    assert!(
        !gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
            adv_enc,
            "acct-other",
            false
        )
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, FlatStreamEvent::ToolCallStart { .. })),
        "server_tool_use must NEVER be decoded as client ToolCallStart"
    );
    let mut collector = FlatResultCollector::new();
    collector.extend_events(evs);
    let collected = collector.finish().unwrap();
    assert_eq!(
        collected.stop_reason,
        FlatStopReason::Other(CompactString::const_new("compaction"))
    );
    assert_eq!(collected.blocks.len(), 3);

    // 3. Raw SSE passthrough `SseStreamProcessor` extracts `usage.iterations` & `web_search_requests`
    //    into `StreamOutcome` -> `ExtraBillingUsage`!
    let (tx, mut rx) = mpsc::channel(16);
    let mut proc = gateway_proto::sse::SseStreamProcessor::new(
        gateway_proto::SseMode::Realtime,
        gateway_proto::SseTransformPlan::default(),
        tx,
    );
    let sse_payload = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw_1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"usage\":{\"input_tokens\":60,\"output_tokens\":1}}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":25,\"server_tool_use\":{\"web_search_requests\":2},\"iterations\":[{\"type\":\"advisor_message\",\"model\":\"claude-opus-4-6\",\"input_tokens\":200,\"output_tokens\":40}]}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let _ = proc.push_chunk(sse_payload.as_bytes()).await;
    let outcome = proc.finish().await.unwrap();
    while rx.try_recv().is_ok() {}
    assert_eq!(outcome.web_search_requests, 2);
    let iters = outcome
        .usage_iterations
        .as_ref()
        .expect("raw SSE must capture usage.iterations");
    assert_eq!(iters.len(), 1);

    let mut extra = ExtraBillingUsage {
        web_search_requests: outcome.web_search_requests,
        ..ExtraBillingUsage::default()
    };
    extra.merge_from_json(&json!({ "usage": { "iterations": iters } }));
    assert_eq!(extra.web_search_requests, 2);
    assert_eq!(extra.advisor_usage.len(), 1);
    assert_eq!(
        extra.advisor_usage[0].model.as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(extra.advisor_usage[0].input_tokens, 200);
    assert_eq!(extra.advisor_usage[0].output_tokens, 40);
}

pub(super) async fn anthropic_raw_sse_pre_commit_ping_then_error_silently_fails_over_to_second_account()
 {
    use http_body_util::BodyExt;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let a_hits = Arc::new(AtomicUsize::new(0));
    let b_hits = Arc::new(AtomicUsize::new(0));
    let a_hits_srv = Arc::clone(&a_hits);
    let b_hits_srv = Arc::clone(&b_hits);

    let (base_url, srv_handle) = spawn_qa_mock_server(move |req| {
        let ah = Arc::clone(&a_hits_srv);
        let bh = Arc::clone(&b_hits_srv);
        async move {
            let auth = req
                .headers()
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let _ = req.into_body().collect().await;
            if auth == "sk-ant-raw-a" {
                ah.fetch_add(1, Ordering::SeqCst);
                let err_sse = concat!(
                    "event: ping\n",
                    "data: {\"type\":\"ping\"}\n\n",
                    "event: error\n",
                    "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
                );
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::Full::new(Bytes::from(err_sse)))
                    .unwrap()
            } else {
                bh.fetch_add(1, Ordering::SeqCst);
                let ok_sse = concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw_b\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                    "event: content_block_start\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"RAW_SSE_OK_FROM_B\"}}\n\n",
                    "event: content_block_stop\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::Full::new(Bytes::from(ok_sse)))
                    .unwrap()
            }
        }
    })
    .await;

    let make_ant_node = |id: &str, wt: u16| BackendNodeConfig {
        node_key: NodeKey::from(format!("api_endpoint:{id}")),
        node_type: NodeType::ApiEndpoint,
        node_id: CompactString::from(id),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: wt,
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
    let eng = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    eng.set_dataplane_owned_node_types(&[NodeType::ApiEndpoint]);
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-raw-sse-sw"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                make_ant_node("ant-raw-a", 10),
                make_ant_node("ant-raw-b", 5),
            ],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                queue_wait_ms: 0,
                recovery_wait_ms: 0,
                members: vec![
                    PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:ant-raw-a"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ant-raw-a"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        member_order: 1,
                        prompt_mask_override: None,
                    },
                    PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:ant-raw-b"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ant-raw-b"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        member_order: 2,
                        prompt_mask_override: None,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let mut ep_a = make_qa_endpoint("ant-raw-a", &base_url, "anthropic", true);
    ep_a.api_key = "sk-ant-raw-a".to_owned();
    let mut ep_b = make_qa_endpoint("ant-raw-b", &base_url, "anthropic", true);
    ep_b.api_key = "sk-ant-raw-b".to_owned();
    let fleet = Arc::new(QaTestFleetStore {
        routing: json!({
            "failover": { "max_account_switches": 2 },
            "anthropic": { "official_cc_passthrough_enabled": false }
        }),
        endpoints: vec![ep_a, ep_b],
    });
    struct StubLicense;
    impl gateway_risk::CragLicenseVerifier for StubLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }
    let runner = FailoverRunner::new(
        Arc::clone(&eng),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::new(crate::crag_uds::CragUdsClient::new(
            std::path::PathBuf::from("/virtual"),
            fleet.clone(),
            Arc::new(StubLicense),
        )),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );

    let out = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-raw-sse-failover"),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            raw_body: Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-raw-sse"),
                status: CompactString::const_new("active"),
                tier_policy: Some(json!({ "category": "api" })),
                allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                ..Default::default()
            },
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream_resp) = out else {
        panic!("expected Stream 200 OK from ant-raw-b");
    };
    assert_eq!(stream_resp.status, StatusCode::OK);
    let mut raw_collected = Vec::new();
    while let Some(chunk) = stream_resp.body_rx.recv().await {
        raw_collected.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&raw_collected);
    assert!(text.contains("RAW_SSE_OK_FROM_B"));
    assert!(!text.contains("overloaded_error"));
    assert_eq!(a_hits.load(Ordering::SeqCst), 1);
    assert_eq!(b_hits.load(Ordering::SeqCst), 1);

    srv_handle.abort();
}

pub(super) async fn cc_native_stop_sequences_and_max_tokens_enforced_downstream_while_preserving_cli_outbound()
 {
    use http_body_util::{BodyExt, Full};
    use hyper::server::conn::http1 as hyper_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct LimiterStubLicense;
    impl gateway_risk::CragLicenseVerifier for LimiterStubLicense {
        fn check_slot(
            &self,
            _: &std::path::Path,
            _: &gateway_store::VmRuntimeRecord,
            _: i64,
        ) -> gateway_risk::CragLicenseVerdict {
            gateway_risk::CragLicenseVerdict::Allowed
        }
    }

    let captured_outbound: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_outbound);

    let sse_body = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_lim_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Alpha beta gamma ST\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OP_HERE delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":40}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    let server_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_clone);
            tokio::spawn(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                            cap.lock().unwrap().push(v);
                        }
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from_static(sse_body.as_bytes())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct LimiterFleet {
        vms: Vec<gateway_store::VmRuntimeRecord>,
    }
    impl FleetSnapshotStore for LimiterFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({ "health_probe": { "block": { "enabled": false } } }),
                ..gateway_store::RoutingSnapshot::default()
            })
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .iter()
                .find(|v| v.vm_id.as_str() == vm_id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.iter().cloned().map(Arc::new).collect()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("uds-internal-tok"))
        }
    }

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-lim"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("claude_vm:vm-lim-1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-lim-1"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 8,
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
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("claude_vm:vm-lim-1"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-lim-1"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    let fleet = Arc::new(LimiterFleet {
        vms: vec![gateway_store::VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-lim-1"),
            node_key: CompactString::const_new("claude_vm:vm-lim-1"),
            account_id: Some(CompactString::const_new(
                "11111111-1111-4111-8111-222222222222",
            )),
            dataplane: CompactString::const_new("http_mock"),
            persona_preset: Some("official_full".to_owned()),
            proxy_url: Some(mock_url),
            ..Default::default()
        }],
    });
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(LimiterStubLicense),
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet,
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        crag_client,
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-lim"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    // 1. Streaming `stop_sequences`: outbound has NO `stop_sequences`, downstream SSE stops cleanly
    let out_stop_sse = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-stop-sse"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5-5",
                    "stream": true,
                    "max_tokens": 128000,
                    "stop_sequences": ["STOP_HERE"],
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut stream_resp) = out_stop_sse else {
        panic!("expected streaming response");
    };
    let mut sse_text = String::new();
    while let Some(chunk) = stream_resp.body_rx.recv().await {
        sse_text.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let concat_sse_deltas = |raw: &str| -> String {
        raw.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|json_str| serde_json::from_str::<Value>(json_str).ok())
            .filter(|v| v["type"] == "content_block_delta")
            .filter_map(|v| v["delta"]["text"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(
        concat_sse_deltas(&sse_text),
        "Alpha beta gamma ",
        "unexpected concatenated SSE text: {sse_text}"
    );
    assert!(
        !sse_text.contains("delta epsilon"),
        "trailing text leaked past stop_sequence: {sse_text}"
    );
    assert!(
        sse_text.contains("\"stop_reason\":\"stop_sequence\""),
        "missing stop_sequence reason: {sse_text}"
    );
    assert!(
        sse_text.contains("\"stop_sequence\":\"STOP_HERE\""),
        "missing matched stop_sequence: {sse_text}"
    );
    assert!(
        sse_text.contains("event: message_stop"),
        "missing message_stop: {sse_text}"
    );

    // 2. Streaming `max_tokens: 6`: outbound STILL sends 128000, downstream truncates with `max_tokens`
    let out_max_sse = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-max-sse"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5-5",
                    "stream": true,
                    "max_tokens": 6,
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(mut max_stream) = out_max_sse else {
        panic!("expected streaming response");
    };
    let mut max_sse_text = String::new();
    while let Some(chunk) = max_stream.body_rx.recv().await {
        max_sse_text.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert!(
        max_sse_text.contains("\"stop_reason\":\"max_tokens\""),
        "missing max_tokens stop_reason: {max_sse_text}"
    );
    assert!(
        !max_sse_text.contains("sigma tau"),
        "output not truncated at max_tokens: {max_sse_text}"
    );
    assert!(
        max_sse_text.contains("event: message_stop"),
        "missing message_stop: {max_sse_text}"
    );

    // 3. Non-streaming `stop_sequences` & `max_tokens`
    let out_stop_json = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-stop-json"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5-5",
                    "stream": false,
                    "max_tokens": 128000,
                    "stop_sequences": ["STOP_HERE"],
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_stop) = out_stop_json else {
        panic!("expected immediate response");
    };
    let stop_body: Value = serde_json::from_slice(&resp_stop.body).unwrap();
    assert_eq!(stop_body["stop_reason"], "stop_sequence");
    assert_eq!(stop_body["stop_sequence"], "STOP_HERE");
    assert_eq!(stop_body["content"][0]["text"], "Alpha beta gamma ");

    let out_max_json = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-max-json"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5-5",
                    "stream": false,
                    "max_tokens": 6,
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_max) = out_max_json else {
        panic!("expected immediate response");
    };
    let max_body: Value = serde_json::from_slice(&resp_max.body).unwrap();
    assert_eq!(max_body["stop_reason"], "max_tokens");
    assert!(max_body["stop_sequence"].is_null());
    assert!(
        !max_body["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("sigma tau")
    );

    // Verify ALL 4 outbound requests preserved official 2.1.337 CLI structure!
    let outs = captured_outbound.lock().unwrap();
    assert_eq!(outs.len(), 4);
    for body in outs.iter() {
        assert!(
            body.get("stop_sequences").is_none(),
            "outbound must never leak stop_sequences"
        );
        assert_eq!(
            body["max_tokens"], 128_000,
            "outbound must preserve 128000 CLI baseline"
        );
    }

    server_handle.abort();
}

pub(super) fn resolve_effective_prompt_mask_enabled_precedence_and_exemptions() {
    let mut policy = ResolvedPromptPolicy {
        mode: SystemPromptMode::Official,
        preset: Some("official_full".into()),
        text: None,
        client_system_policy: None,
        prompt_mask_mode: PromptMaskMode::On,
        thinking_signature_replace_mode: Default::default(),
        source: PromptPolicySource::Pool,
    };
    let routing_true = json!({
        "compatibility": {
            "usage_passthrough_presets": {
                "official_303": true,
                "official": false
            }
        }
    });
    let dir = std::env::temp_dir().join(format!("kin-unified-vmrec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("vms")).unwrap();
    std::fs::write(
        dir.join("vms").join("vm-on.json"),
        r#"{"id":"vm-on","status":"active","schedulable":true,"prompt_mask_override":"on"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("vms").join("vm-off.json"),
        r#"{"id":"vm-off","status":"active","schedulable":true,"prompt_mask_override":"off"}"#,
    )
    .unwrap();
    let view = gateway_store::RuntimeViewStore::new(
        gateway_store::RuntimeViewConfig {
            project_root: dir.clone(),
            routing_file: dir.join("routing.json"),
            mtime_fallback_interval: Duration::from_secs(60),
            enable_watcher: false,
        },
        None,
        None,
    )
    .unwrap();
    let vm_on = view.get_vm("vm-on").unwrap();
    let vm_off = view.get_vm("vm-off").unwrap();

    let google = json!({"compatibility": {
        "usage_passthrough_presets": {"official_full":true},
        "craggemini_usage_passthrough_presets": {"zero":true, "official_full":false}
    }});
    let mut slot = SlotContext::new(TargetChannel::GeminiCrag, "google-mask");
    let enabled = |slot: &SlotContext, mode, vm, routing: &Value| {
        request_prep::resolve_effective_gemini_prompt_mask_enabled(
            slot,
            &ResolvedPromptPolicy {
                prompt_mask_mode: mode,
                ..policy.clone()
            },
            vm,
            routing,
        )
    };
    use PromptMaskMode::{Inherit, Off, On};
    for channel in [TargetChannel::GeminiCrag, TargetChannel::GoogleAiPlan] {
        slot.channel = channel;
        slot.official_passthrough = false;
        slot.persona_preset = Some("official_full".into());
        assert!(!enabled(&slot, Inherit, None, &google));
        assert!(enabled(&slot, Inherit, Some(&vm_on), &google));
        assert!(!enabled(&slot, Off, Some(&vm_on), &google));
        slot.persona_preset = Some("zero_inject".into());
        assert!(!enabled(&slot, Inherit, None, &json!({})));
        assert!(enabled(&slot, Inherit, None, &google));
        assert!(!enabled(&slot, Inherit, Some(&vm_off), &google));
        assert!(enabled(&slot, On, Some(&vm_off), &google));
        slot.official_passthrough = true;
        assert!(enabled(&slot, On, Some(&vm_on), &google));
        assert!(enabled(&slot, Inherit, None, &google));
    }
    slot.channel = TargetChannel::ApiDirect(WireProtocol::Gemini);
    assert!(!enabled(&slot, On, Some(&vm_on), &google));

    // Official CC / aux / effective passthrough are always exempt even when pool says On.
    assert!(!resolve_effective_prompt_mask_enabled(
        true,
        false,
        false,
        &policy,
        Some(&vm_on),
        Some("official_full"),
        &routing_true,
    ));
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        true,
        false,
        &policy,
        Some(&vm_on),
        Some("official_full"),
        &routing_true,
    ));
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        false,
        true,
        &policy,
        Some(&vm_on),
        Some("official_full"),
        &routing_true,
    ));

    // Pool On overrides VM Off; Pool Off overrides VM On and global true.
    assert!(resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        Some(&vm_off),
        Some("official"),
        &json!({}),
    ));
    policy.prompt_mask_mode = PromptMaskMode::Off;
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        Some(&vm_on),
        Some("official_full"),
        &routing_true,
    ));

    // Pool Inherit delegates to VM override first, then global preset (with official_303 fallback).
    policy.prompt_mask_mode = PromptMaskMode::Inherit;
    assert!(resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        Some(&vm_on),
        Some("official"),
        &routing_true,
    ));
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        Some(&vm_off),
        Some("official_full"),
        &routing_true,
    ));
    assert!(resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        None,
        Some("official_full"),
        &routing_true,
    ));
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        None,
        Some("official"),
        &routing_true,
    ));
    assert!(!resolve_effective_prompt_mask_enabled(
        false,
        false,
        false,
        &policy,
        None,
        Some("official_full"),
        &json!({}),
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

pub(super) fn apply_persona_hide_to_flat_usage_handles_cache_floor_and_wipe() {
    let hide_cache = PersonaHideConfig {
        cache_hide: 130,
        input_hide: 10,
        min_input_tokens: 25,
        cache_ttl: "1h".to_owned(),
        ..Default::default()
    };
    let mut with_cache = FlatUsage {
        input_tokens: Some(30),
        cache_read_input_tokens: Some(100),
        cache_creation_input_tokens: Some(80),
        cache_creation_1h_tokens: Some(60),
        cache_creation_5m_tokens: Some(20),
        ..Default::default()
    };
    assert!(apply_persona_hide_to_flat_usage(
        &mut with_cache,
        &hide_cache
    ));
    assert_eq!(with_cache.cache_read_input_tokens, Some(0));
    assert_eq!(with_cache.cache_creation_input_tokens, Some(50));
    assert_eq!(with_cache.cache_creation_1h_tokens, Some(30));
    assert_eq!(with_cache.cache_creation_5m_tokens, Some(20));
    assert_eq!(with_cache.input_tokens, Some(25));

    let mut no_cache = FlatUsage {
        input_tokens: Some(200),
        ..Default::default()
    };
    assert!(apply_persona_hide_to_flat_usage(&mut no_cache, &hide_cache));
    assert_eq!(no_cache.input_tokens, Some(60));

    let wipe = PersonaHideConfig {
        wipe_cache: true,
        input_hide: 15,
        min_input_tokens: 5,
        ..Default::default()
    };
    let mut wiped = FlatUsage {
        input_tokens: Some(50),
        cache_read_input_tokens: Some(40),
        cache_creation_input_tokens: Some(30),
        cache_creation_5m_tokens: Some(10),
        cache_creation_1h_tokens: Some(20),
        ..Default::default()
    };
    assert!(apply_persona_hide_to_flat_usage(&mut wiped, &wipe));
    assert_eq!(wiped.cache_read_input_tokens, Some(0));
    assert_eq!(wiped.cache_creation_input_tokens, Some(0));
    assert_eq!(wiped.cache_creation_5m_tokens, Some(0));
    assert_eq!(wiped.cache_creation_1h_tokens, Some(0));
    assert_eq!(wiped.input_tokens, Some(35));
}

pub(super) fn cc_persona_mask_audit_and_generic_stream_mask_state_deduct_once_and_mask_text() {
    use gateway_ir::{AttemptDraft, SlotContext, TargetChannel};
    use gateway_platform::cc_native::{
        CcNativeBuildOptions, CcNativeBuilder, CcPromptSectionsConfig, build_cc_persona_mask_audit,
    };
    use gateway_proto::persona::mask_persona_response_message_in_place;
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;

    // Config 1 (`official`, 最简提示词) defaults to minimal (all sections false);
    // Config 2 (`official_full`, 完整版) defaults to full 4-block CC 2.1.337 sections.
    let cfg1 = CcPromptSectionsConfig::default_for_preset("official");
    assert!(!cfg1.core_prompt && !cfg1.behavior_guidance && !cfg1.environment.enabled);
    let cfg2 = CcPromptSectionsConfig::default_for_preset("official_full");
    assert!(cfg2.core_prompt && cfg2.behavior_guidance && cfg2.environment.enabled);

    let req_val = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "stream": true,
        "system": [{"type": "text", "text": "Help user debug"}],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let raw = serde_json::to_vec(&req_val).unwrap();
    let headers = HeaderMap::new();
    let mut parsed = AnthropicWireParser.parse(&raw, &headers).unwrap();
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));

    // 1) Fixed-system build with OfficialFull sections (payload.system.is_some()).
    let mut crag_ctx = SlotContext::new(TargetChannel::CcNativeCrag, "vm-mask-test");
    crag_ctx.persona_preset = Some("official_full".into());
    let fixed_opts = CcNativeBuildOptions {
        emit_fixed_system_on_crag: true,
        prompt_sections: Some(cfg2.clone()),
        ..CcNativeBuildOptions::default()
    };
    let built_fixed = CcNativeBuilder
        .fill_with_options(&draft, &crag_ctx, &fixed_opts)
        .unwrap();
    let audit_fixed = build_cc_persona_mask_audit(
        Some(&req_val),
        &draft,
        &crag_ctx,
        &built_fixed.payload,
        built_fixed.transport_envelope.as_ref(),
        &fixed_opts,
    );
    assert!(audit_fixed.hide_tokens > 0);
    assert!(audit_fixed.persona_hide.is_active());
    let mask_cfg = audit_fixed
        .persona_mask
        .clone()
        .expect("persona_mask generated");

    // 2) CRAG dynamic envelope build (payload.system == None, crag_prompt_spec).
    let dyn_opts = CcNativeBuildOptions {
        emit_fixed_system_on_crag: false,
        prompt_sections: Some(cfg2),
        ..CcNativeBuildOptions::default()
    };
    let built_dyn = CcNativeBuilder
        .fill_with_options(&draft, &crag_ctx, &dyn_opts)
        .unwrap();
    assert!(built_dyn.payload.system.is_none());
    let audit_dyn = build_cc_persona_mask_audit(
        Some(&req_val),
        &draft,
        &crag_ctx,
        &built_dyn.payload,
        built_dyn.transport_envelope.as_ref(),
        &dyn_opts,
    );
    assert!(audit_dyn.hide_tokens > 0);
    assert!(audit_dyn.persona_mask.is_some());

    // 3) Non-streaming response JSON masking in text and thinking blocks.
    let snippet = mask_cfg
        .targets
        .iter()
        .find(|t| t.len() >= 20)
        .cloned()
        .expect("mask target >= 20 bytes");
    let mut msg = json!({
        "role": "assistant",
        "content": [
            { "type": "thinking", "thinking": format!("internal: {snippet} end") },
            { "type": "text", "text": format!("answer: {snippet} ok") }
        ]
    });
    assert!(mask_persona_response_message_in_place(&mut msg, &mask_cfg));
    assert!(
        !msg["content"][0]["thinking"]
            .as_str()
            .unwrap()
            .contains(&snippet)
    );
    assert!(
        !msg["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains(&snippet)
    );

    // 4) GenericStreamMaskState single-deduct across start+delta usage & split delta masking.
    let hide_for_stream = PersonaHideConfig {
        input_hide: 40,
        ..Default::default()
    };
    let mut state = GenericStreamMaskState::new(Some(mask_cfg), Some(hide_for_stream));
    let mut out = Vec::new();
    state.process_event(
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(200),
            ..Default::default()
        }),
        &mut out,
    );
    state.process_event(
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(200),
            output_tokens: Some(40),
            ..Default::default()
        }),
        &mut out,
    );
    let mid = snippet
        .char_indices()
        .nth(snippet.chars().count() / 2)
        .map(|(i, _)| i)
        .unwrap_or(snippet.len() / 2);
    state.process_event(
        FlatStreamEvent::TextDelta {
            index: 0,
            text: format!("pre {}", &snippet[..mid]),
            phase: None,
        },
        &mut out,
    );
    state.process_event(
        FlatStreamEvent::TextDelta {
            index: 0,
            text: format!("{} post", &snippet[mid..]),
            phase: None,
        },
        &mut out,
    );
    state.flush_open_maskers(&mut out);

    let usages: Vec<FlatUsage> = out
        .iter()
        .filter_map(|e| match e {
            FlatStreamEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .collect();
    assert_eq!(usages.len(), 2);
    assert_eq!(usages[0].input_tokens, Some(160));
    assert_eq!(usages[1].input_tokens, Some(160));
    assert_eq!(usages[1].output_tokens, Some(40));

    let streamed_text: String = out
        .iter()
        .filter_map(|e| match e {
            FlatStreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(!streamed_text.contains(&snippet));
    assert!(streamed_text.contains("pre "));
    assert!(streamed_text.contains(" post"));

    let billed = state.into_billed_usage();
    assert_eq!(billed.input_tokens, Some(160));
    assert_eq!(billed.output_tokens, Some(40));
}

pub(super) fn eager_tool_streaming_respects_panel_legacy_and_per_tool_settings() {
    use gateway_proto::wire::InboundParser;
    use gateway_proto::wire::anthropic::AnthropicWireParser;

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {"name": "Auto", "input_schema": {"type": "object"}},
            {"name": "Off", "input_schema": {"type": "object"}, "eager_input_streaming": false},
            {"name": "On", "input_schema": {"type": "object"}, "eager_input_streaming": true}
        ]
    }))
    .unwrap();
    let mut parsed = AnthropicWireParser.parse(&raw, &HeaderMap::new()).unwrap();
    parsed.after_parse();
    let draft = AttemptDraft::from_shared(Arc::new(parsed));
    let slot = SlotContext::new(TargetChannel::CcNativeCrag, "vm-test");
    for (routing, expected) in [
        (json!({}), true),
        (
            json!({"compatibility": {"eager_tool_streaming": false}}),
            true,
        ),
        (json!({"failover": {"eager_tool_streaming": false}}), false),
        (
            json!({
                "failover": {"eager_tool_streaming": true},
                "compatibility": {"eager_tool_streaming": false}
            }),
            true,
        ),
    ] {
        let options = CcNativeBuildOptions {
            eager_tool_streaming: Some(eager_tool_streaming_enabled(&routing)),
            ..CcNativeBuildOptions::default()
        };
        let built = CcNativeBuilder
            .fill_with_options(&draft, &slot, &options)
            .unwrap();
        let body = serde_json::to_value(&built.payload).unwrap();
        let tools = body["tools"].as_array().unwrap();
        let eager = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap()
                .get("eager_input_streaming")
                .and_then(Value::as_bool)
        };
        assert_eq!(eager("Auto"), expected.then_some(true), "{routing}");
        assert_eq!(eager("Off"), None);
        assert_eq!(eager("On"), Some(true));
    }
}
