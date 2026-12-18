//! #4590: `wrap` slots (`kin-kernel` + `cli-node`) deliver the upstream
//! `anthropic-ratelimit-unified-*` headers only in-stream, as a trailing
//! `event: response_headers` frame after `message_stop`. Both passive sinks (scheduler
//! telemetry and the `accounts.extra` write-behind) must see them on every response path, and
//! the frame must never reach the client.

use super::*;
use crate::quota_headers::AnthropicQuotaPersistEvent;
use serde_json::{Value, json};

const MESSAGE_SSE: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"id\":\"msg_wrap\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":8,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

struct Readings {
    reset_5h_sec: u64,
    reset_7d_sec: u64,
}

impl Readings {
    fn now() -> Self {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self {
            reset_5h_sec: now_sec + 3_600,
            reset_7d_sec: now_sec + 3 * 86_400,
        }
    }

    /// The frame `kin-kernel` writes for `cli-node`'s trailing `response_headers` event.
    fn kernel_frame(&self) -> String {
        format!(
            "event: response_headers\ndata: {}\n\n",
            json!({"type":"response_headers","headers":{
                "anthropic-ratelimit-unified-5h-utilization": "0.42",
                "anthropic-ratelimit-unified-5h-reset": self.reset_5h_sec.to_string(),
                "anthropic-ratelimit-unified-5h-status": "allowed",
                "anthropic-ratelimit-unified-7d-utilization": "0.17",
                "anthropic-ratelimit-unified-7d-reset": self.reset_7d_sec.to_string(),
                "anthropic-ratelimit-unified-7d-status": "allowed",
                "anthropic-ratelimit-unified-representative-claim": "five_hour",
                "anthropic-ratelimit-unified-status": "allowed",
                "request-id": "req_wrap_4590",
            }})
        )
    }
}

struct Slot {
    engine: Arc<SchedulerEngine>,
    runner: FailoverRunner,
    persisted: Arc<Mutex<Vec<AnthropicQuotaPersistEvent>>>,
    _sock: TempSocketGuard,
    server: tokio::task::JoinHandle<()>,
}

/// One Claude slot behind a mock kernel UDS that answers every hop with `head` as HTTP response
/// headers and `body` as the SSE stream, delivered in 13-byte chunks so every frame spans reads.
async fn slot(dataplane: &str, head: Vec<(&'static str, String)>, body: String) -> Slot {
    let sock = unique_uds_path("wrap-quota");
    let listener = UnixListener::bind(&sock.0).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (head, body) = (head.clone(), body.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (head, body) = (head.clone(), body.clone());
                    async move {
                        let _ = req.into_body().collect().await;
                        let chunks: Vec<_> = body
                            .as_bytes()
                            .chunks(13)
                            .map(|p| Ok::<_, Infallible>(Frame::data(Bytes::copy_from_slice(p))))
                            .collect();
                        let mut resp = Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream");
                        for (k, v) in head {
                            resp = resp.header(k, v);
                        }
                        Ok::<_, Infallible>(
                            resp.body(StreamBody::new(futures_util::stream::iter(chunks)))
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
    let token = PathBuf::from("/virtual/vm1/internal.token");
    let mut fleet = MockFleetStore::default();
    fleet.tokens.insert(token.clone(), Arc::from("tok-vm1"));
    fleet.vms.insert(
        "vm1".into(),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm1"),
            node_key: CompactString::const_new("claude_vm:vm1"),
            account_id: Some(CompactString::const_new("acc-1")),
            dataplane: dataplane.into(),
            kernel_socket: Some(sock.0.clone()),
            worker_token_file: Some(token),
            ..Default::default()
        }),
    );
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let engine = sample_engine_with_claude_vm();
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    let persisted = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&persisted);
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(MockAuthStore::default()),
        Arc::clone(&fleet),
        Arc::new(MockLogSink::default()),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
    )
    .with_anthropic_quota_persist_hook(Arc::new(move |ev| sink.lock().unwrap().push(ev)));
    Slot {
        engine,
        runner,
        persisted,
        _sock: sock,
        server,
    }
}

/// Runs one `/v1/messages` turn and returns the full client-visible body. `max_tokens` below
/// the CC outbound baseline puts a `ClientOutputLimiter` on the attempt, which routes it through
/// the decoded stream task / `FlatResultCollector` instead of raw passthrough / native assembly.
async fn turn(slot: &Slot, req_id: &str, stream: bool, max_tokens: u32) -> String {
    let raw = json!({"model":"claude-sonnet-4-6","stream":stream,"max_tokens":max_tokens,
        "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}});
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let ctx = sample_unified_ctx(req_id, Bytes::from(raw.to_string()), headers);
    let body = match slot.runner.execute_unified(ctx).await.unwrap() {
        UnifiedExecutionOutcome::Stream(resp) if stream => {
            assert_eq!(resp.status, StatusCode::OK);
            String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap()
        }
        UnifiedExecutionOutcome::Immediate(resp) if !stream => {
            assert_eq!(resp.status, StatusCode::OK, "{resp:?}");
            String::from_utf8(resp.body.to_vec()).unwrap()
        }
        other => panic!("unexpected outcome {other:?}"),
    };
    wait_until_zero_leases(&slot.engine, 2_000).await;
    assert_eq!(slot.engine.health().active_leases, 0);
    body
}

fn live_vm1(engine: &SchedulerEngine) -> scheduler_proto::LiveNodeSnapshot {
    engine
        .live_snapshot()
        .nodes
        .into_iter()
        .find(|n| n.node_key == "claude_vm:vm1")
        .unwrap()
}

fn assert_client_body_is_clean(body: &str, stream: bool) {
    assert!(body.contains("hello"), "{body}");
    if stream {
        assert!(body.contains("message_stop"), "{body}");
    } else {
        let msg: Value = serde_json::from_str(body).unwrap();
        assert_eq!(msg["content"][0]["text"], "hello");
    }
    assert!(!body.contains("response_headers"), "{body}");
    assert!(!body.contains("anthropic-ratelimit"), "{body}");
    assert!(!body.contains("req_wrap_4590"), "{body}");
}

async fn wrap_inline_frame_feeds_scheduler_and_accounts_extra(stream: bool, max_tokens: u32) {
    let r = Readings::now();
    // HTTP 200 head carries no quota headers, exactly like `kin-kernel`'s `cli_hop`.
    let slot = slot("wrap", vec![], format!("{MESSAGE_SSE}{}", r.kernel_frame())).await;
    let before = live_vm1(&slot.engine);
    assert!(before.quota_util_5h_pct.abs() < 0.01);

    let body = turn(&slot, "req-wrap-4590", stream, max_tokens).await;
    assert_client_body_is_clean(&body, stream);

    // 1. Scheduler telemetry (`DataPlane`).
    let live = live_vm1(&slot.engine);
    assert!((live.quota_util_5h_pct - 42.0).abs() < 0.01, "{live:?}");
    assert!((live.quota_util_7d_pct - 17.0).abs() < 0.01, "{live:?}");
    assert_eq!(live.quota_reset_7d_at_ms, Some(r.reset_7d_sec * 1000));

    // 2. `accounts.extra` write-behind: exactly one snapshot for the hop.
    let persisted = slot.persisted.lock().unwrap().clone();
    assert_eq!(persisted.len(), 1, "{persisted:?}");
    let ev = &persisted[0];
    assert_eq!(ev.vm_id, "vm1");
    assert_eq!(ev.account_id, "vm1");
    assert_eq!(ev.http_status, 200);
    assert!(ev.request_started_at_ms > 0 && ev.request_started_at_ms <= ev.sampled_at_ms);
    let five = ev.five_hour.as_ref().unwrap();
    assert_eq!(five.utilization, Some(0.42));
    assert_eq!(
        five.reset.as_deref(),
        Some(r.reset_5h_sec.to_string().as_str())
    );
    assert_eq!(five.status.as_deref(), Some("allowed"));
    let seven = ev.seven_day.as_ref().unwrap();
    assert_eq!(seven.utilization, Some(0.17));
    assert_eq!(
        seven.reset.as_deref(),
        Some(r.reset_7d_sec.to_string().as_str())
    );
    assert_eq!(ev.representative_claim.as_deref(), Some("five_hour"));
    slot.server.abort();
}

#[tokio::test]
async fn wrap_stream_raw_passthrough_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(true, 128_000).await;
}

#[tokio::test]
async fn wrap_stream_decoded_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(true, 128).await;
}

#[tokio::test]
async fn wrap_non_stream_native_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(false, 128_000).await;
}

#[tokio::test]
async fn wrap_non_stream_collected_ingests_trailing_response_headers() {
    wrap_inline_frame_feeds_scheduler_and_accounts_extra(false, 128).await;
}

/// `crag-v2` already puts the reading on the UDS response head. The head stays the hop's single
/// reading: an in-stream frame (diagnostic-only, or repeating the response) neither overrides it
/// nor causes a second `accounts.extra` write.
#[tokio::test]
async fn crag_v2_head_reading_stays_single_source() {
    let r = Readings::now();
    let device_only = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{"x-device-id":"dev"}})
    );
    for stream in [true, false] {
        let slot = slot(
            "crag",
            vec![
                (
                    "anthropic-ratelimit-unified-5h-utilization",
                    "0.55".to_owned(),
                ),
                (
                    "anthropic-ratelimit-unified-5h-reset",
                    r.reset_5h_sec.to_string(),
                ),
            ],
            format!("{device_only}{MESSAGE_SSE}{}", r.kernel_frame()),
        )
        .await;
        let body = turn(&slot, "req-crag-4590", stream, 128_000).await;
        assert_client_body_is_clean(&body, stream);
        let live = live_vm1(&slot.engine);
        assert!((live.quota_util_5h_pct - 55.0).abs() < 0.01, "{live:?}");
        let persisted = slot.persisted.lock().unwrap().clone();
        assert_eq!(persisted.len(), 1, "{persisted:?}");
        assert_eq!(
            persisted[0].five_hour.as_ref().unwrap().utilization,
            Some(0.55)
        );
        assert!(persisted[0].seven_day.is_none());
        slot.server.abort();
    }
}

/// `wrap` realtime mode commits the HTTP 200 head before the CLI job runs. When upstream then
/// answers 429, `cli-node` still emits its `response_headers` event before the terminal error, so
/// the in-band rejection reaches both sinks even though the hop fails.
#[tokio::test]
async fn wrap_in_band_error_still_ingests_response_headers() {
    let r = Readings::now();
    let frame = format!(
        "event: response_headers\ndata: {}\n\n",
        json!({"type":"response_headers","headers":{
            "anthropic-ratelimit-unified-5h-utilization": "1.0",
            "anthropic-ratelimit-unified-5h-reset": r.reset_5h_sec.to_string(),
            "anthropic-ratelimit-unified-5h-status": "rejected",
            "anthropic-ratelimit-unified-status": "rejected",
            "retry-after": "60",
        }})
    );
    let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\",\"status\":429}}\n\n";
    for stream in [true, false] {
        let slot = slot("wrap", vec![], format!("{frame}{error}")).await;
        let raw = json!({"model":"claude-sonnet-4-6","stream":stream,"max_tokens":128_000,
            "messages":[{"role":"user","content":"hello"}],"metadata":{"user_id":"sess-1"}});
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let ctx = sample_unified_ctx("req-wrap-429", Bytes::from(raw.to_string()), headers);
        let body = match slot.runner.execute_unified(ctx).await.unwrap() {
            UnifiedExecutionOutcome::Stream(resp) => {
                String::from_utf8(collect_rx_bytes(resp.body_rx).await).unwrap()
            }
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_ne!(resp.status, StatusCode::OK, "{resp:?}");
                String::from_utf8(resp.body.to_vec()).unwrap()
            }
            other => panic!("unexpected outcome {other:?}"),
        };
        wait_until_zero_leases(&slot.engine, 2_000).await;
        assert!(!body.contains("response_headers"), "{body}");
        assert!(!body.contains("anthropic-ratelimit"), "{body}");

        let live = live_vm1(&slot.engine);
        assert!((live.quota_util_5h_pct - 100.0).abs() < 0.01, "{live:?}");
        let persisted = slot.persisted.lock().unwrap().clone();
        assert!(!persisted.is_empty());
        for ev in &persisted {
            let five = ev.five_hour.as_ref().unwrap();
            assert_eq!(five.utilization, Some(1.0));
            assert_eq!(five.status.as_deref(), Some("rejected"));
            assert_eq!(
                five.reset.as_deref(),
                Some(r.reset_5h_sec.to_string().as_str())
            );
        }
        slot.server.abort();
    }
}
