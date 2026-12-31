use super::codex_cancel_billing::{
    codex_uds_runner_for_slot, codex_uds_runner_for_slots, responses_sse_request,
};
use super::*;
use http_body_util::{Full, combinators::BoxBody};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::Instant;

const CREATED: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n";
const TEXT: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello\"}\n\n";
const COMPLETED: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n";

const RATE_LIMITS: &str = "event: response\ndata: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":37}}}\n\n";
const METADATA: &str = "event: response\ndata: {\"type\":\"codex.response.metadata\",\"headers\":{\"x-codex-turn-state\":\"s\"}}\n\n";
const SEARCHING: &str = "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"web_search_call\"}}\n\n";

#[derive(Clone, Copy)]
enum Turn {
    WsBroken,
    Disconnect,
    Reset(&'static [&'static str]),
    Trailer(&'static [&'static str], &'static str),
    Hang,
    Oversize,
    Stall(&'static [&'static str]),
    Complete,
}

struct Kernel {
    root: PathBuf,
    sock: PathBuf,
    transports: Arc<Mutex<Vec<String>>>,
    cancels: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Kernel {
    fn spawn(turns: Vec<Turn>) -> Self {
        Self::with_cancel(turns, StatusCode::OK, r#"{"ok":true,"cancelled":true}"#)
    }

    fn with_cancel(turns: Vec<Turn>, status: StatusCode, body: &'static str) -> Self {
        Self::serve(turns, status, body, false)
    }

    fn serve(
        turns: Vec<Turn>,
        status: StatusCode,
        body: &'static str,
        wait_for_close: bool,
    ) -> Self {
        let root = PathBuf::from("/tmp").join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir_all(&root).unwrap();
        let sock = root.join("codex.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let turns = Arc::new(Mutex::new(VecDeque::from(turns)));
        let transports = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(AtomicUsize::new(0));
        let (seen, cancelled) = (Arc::clone(&transports), Arc::clone(&cancels));
        let server = tokio::spawn(async move {
            let closed = Arc::new(tokio::sync::Notify::new());
            let mut first = Some(closed.clone());
            while let Ok((stream, _)) = listener.accept().await {
                let (turns, seen, cancelled) = (turns.clone(), seen.clone(), cancelled.clone());
                let on_close = first.take();
                let wait = closed.clone();
                let service = service_fn(move |req: Request<Incoming>| {
                    let wait = wait.clone();
                    let (turns, seen, cancelled) = (turns.clone(), seen.clone(), cancelled.clone());
                    async move {
                        let path = req.uri().path().to_owned();
                        let negotiated = req.headers().get("te").is_some_and(|v| v == "trailers")
                            && req
                                .headers()
                                .get("x-kin-stream-error")
                                .is_some_and(|v| v == "v1");
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        if path == "/internal/v1/cancel" {
                            cancelled.fetch_add(1, Ordering::SeqCst);
                            if wait_for_close {
                                wait.notified().await;
                            }
                            return Ok(full(status, body));
                        }
                        if !path.ends_with("/responses") {
                            return Ok(full(StatusCode::NOT_FOUND, "{}"));
                        }
                        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
                        let transport = envelope["options"]["upstream_transport"]
                            .as_str()
                            .unwrap()
                            .to_owned();
                        seen.lock().unwrap().push(transport.clone());
                        let turn = turns.lock().unwrap().pop_front().expect("unexpected turn");
                        if matches!(turn, Turn::Disconnect) {
                            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
                        }
                        if matches!(turn, Turn::Hang) {
                            std::future::pending::<()>().await;
                        }
                        let wire = if transport == "http" {
                            "http"
                        } else {
                            "websocket"
                        };
                        let timing = json!({ "transport": wire }).to_string();
                        let mut response = respond(turn, negotiated);
                        response
                            .headers_mut()
                            .insert("x-tap-turn-timing", timing.parse().unwrap());
                        Ok(response)
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                    if let Some(closed) = on_close {
                        closed.notify_one();
                    }
                });
            }
        });
        Self {
            root,
            sock,
            transports,
            cancels,
            server,
        }
    }

    fn transports(&self) -> Vec<String> {
        self.transports.lock().unwrap().clone()
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

type MockBody = BoxBody<Bytes, std::io::Error>;

fn full(status: StatusCode, body: &'static str) -> Response<MockBody> {
    let body = Full::new(Bytes::from_static(body.as_bytes()))
        .map_err(|never: Infallible| -> std::io::Error { match never {} });
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(BoxBody::new(body))
        .unwrap()
}

fn respond(turn: Turn, negotiated: bool) -> Response<MockBody> {
    let mut trailer = None;
    let (frames, reset, stall): (&'static [&'static str], bool, bool) = match turn {
        Turn::WsBroken => {
            return full(
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"upstream_transport","message":"websocket closed before the first event","type":"upstream_error"}}"#,
            );
        }
        Turn::Hang | Turn::Disconnect => unreachable!("never answered"),
        Turn::Trailer(frames, code) if negotiated => {
            let mut trailers = HeaderMap::new();
            trailers.insert("x-tap-turn-timing", HeaderValue::from_static("{}"));
            if !code.is_empty() {
                trailers.insert("x-kin-stream-error", HeaderValue::from_static(code));
            }
            trailer = Some(trailers);
            (frames, false, false)
        }
        Turn::Trailer(frames, _) | Turn::Reset(frames) => (frames, true, false),
        Turn::Oversize => (&[CREATED], false, true),
        Turn::Stall(frames) => (frames, false, true),
        Turn::Complete => (&[CREATED, TEXT, COMPLETED], false, false),
    };
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
    tokio::spawn(async move {
        for frame in frames {
            let frame = Frame::data(Bytes::from_static(frame.as_bytes()));
            let _ = tx.send(Ok(frame)).await;
        }
        if matches!(turn, Turn::Oversize) {
            let block = Bytes::from(format!(":{}\n\n", "x".repeat(65533)));
            for _ in 0..512 {
                if tx.send(Ok(Frame::data(block.clone()))).await.is_err() {
                    return;
                }
            }
        }
        if reset {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Err(std::io::Error::other("ws_reset"))).await;
        } else if stall {
            tx.closed().await;
        } else if let Some(trailers) = trailer {
            let _ = tx.send(Ok(Frame::trailers(trailers))).await;
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "text/event-stream")
        .header("x-tap-interrupt", "unavailable")
        .header("trailer", "x-tap-turn-timing, x-kin-stream-error")
        .body(BoxBody::new(StreamBody::new(body)))
        .unwrap()
}

async fn run(runner: &FailoverRunner, engine: &SchedulerEngine, id: &str) -> Option<String> {
    let outcome = runner
        .execute_unified(responses_sse_request(id))
        .await
        .unwrap();
    finish(outcome, engine).await
}

async fn run_within(
    runner: &FailoverRunner,
    engine: &SchedulerEngine,
    id: &str,
    budget: Duration,
    keepalive: bool,
) -> Option<String> {
    let now = Instant::now();
    let outcome = runner
        .execute_unified_with_options(
            responses_sse_request(id),
            Some(now),
            Some(now + budget),
            None,
            keepalive,
        )
        .await
        .unwrap();
    finish(outcome, engine).await
}

fn ws_cooling(runner: &FailoverRunner, slot: &str) -> bool {
    runner
        .codex_client()
        .direct_ws_http()
        .recovery()
        .uses_http_at(&format!("slot:{slot}"), true, Instant::now())
}

async fn finish(outcome: UnifiedExecutionOutcome, engine: &SchedulerEngine) -> Option<String> {
    let text = match outcome {
        UnifiedExecutionOutcome::Stream(mut stream) => {
            let mut out = Vec::new();
            while let Some(chunk) = stream.body_rx.recv().await {
                out.extend_from_slice(&chunk);
            }
            Some(String::from_utf8(out).unwrap())
        }
        _ => None,
    };
    wait_until_zero_leases(engine, 3000).await;
    text
}

#[tokio::test]
async fn codex_stream_logs_terminal_usage_without_kernel_eof() {
    const FAILED: &str = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_1\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"failed\"}}}\n\n";
    for ws in [false, true] {
        let kernel = Kernel::spawn(vec![
            Turn::Stall(&[CREATED, TEXT, COMPLETED]),
            Turn::Stall(&[CREATED, COMPLETED]),
            Turn::Stall(&[CREATED, TEXT, FAILED]),
        ]);
        let (runner, engine, _, logs) =
            codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-ws-log", 180_000);
        for (index, id) in ["text", "no_delta", "failed"].into_iter().enumerate() {
            let mut req = responses_sse_request(id);
            if ws {
                req.endpoint_kind = InboundEndpointKind::OpenAiResponsesWs;
                req.method = "WS".to_owned();
            }
            let text = tokio::time::timeout(Duration::from_secs(2), async {
                let outcome = runner.execute_unified(req).await.unwrap();
                finish(outcome, &engine).await.expect("stream")
            })
            .await
            .unwrap_or_else(|_| panic!("ws={ws} {id} waited for kernel EOF"));
            let rows = logs.usage.lock().unwrap();
            assert_eq!(rows.len(), index + 1);
            let row = &rows[index];
            assert_eq!(row.request_id, id);
            if id == "failed" {
                assert!(text.contains("response.failed"), "{text}");
                assert_eq!(row.error_code.as_deref(), Some("upstream_stream_error"));
            } else {
                assert!(text.contains("response.completed"), "{text}");
                assert_eq!(row.status, Some(200));
                assert_eq!(row.output_tokens, 1);
                assert!(row.first_token_ms.is_some());
            }
        }
        assert_eq!(kernel.transports().len(), 3);
        assert_eq!(kernel.cancels.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn codex_nonstream_post_collects_terminal_usage_without_kernel_eof() {
    let kernel = Kernel::spawn(vec![Turn::Stall(&[CREATED, TEXT, COMPLETED])]);
    let (runner, engine, _, logs) = codex_uds_runner_for_slot(
        &kernel.root,
        &kernel.sock,
        json!({}),
        "cvm-post-log",
        180_000,
    );
    let mut req = responses_sse_request("post-json");
    req.raw_body = Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":false}"#);
    let outcome = tokio::time::timeout(Duration::from_secs(2), runner.execute_unified(req))
        .await
        .expect("non-streaming POST waited for kernel EOF")
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(response) = outcome else {
        panic!("expected JSON response");
    };
    assert_eq!(response.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["usage"]["output_tokens"], 1);
    wait_until_zero_leases(&engine, 3000).await;
    let rows = logs.usage.lock().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].output_tokens, 1);
}

#[tokio::test]
async fn ws_failure_before_output_is_resent_once_over_http_and_cools_the_slot() {
    for (first, cancels) in [
        (Turn::WsBroken, 0),
        (Turn::Reset(&[CREATED]), 1),
        (Turn::Reset(&[CREATED, RATE_LIMITS, METADATA]), 1),
        (Turn::Trailer(&[CREATED], "ws_reset"), 1),
    ] {
        let kernel = Kernel::spawn(vec![
            first,
            Turn::Stall(&[CREATED, TEXT, COMPLETED]),
            Turn::Complete,
        ]);
        let (runner, engine, _, _) =
            codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-ws-1", 180_000);
        let text = tokio::time::timeout(Duration::from_secs(2), run(&runner, &engine, "ws-1"))
            .await
            .expect("HTTP resend waited for kernel EOF")
            .expect("stream");
        assert_eq!(text.matches("\"delta\":\"hello\"").count(), 1, "{text}");
        assert!(text.contains("response.completed"), "{text}");
        assert_eq!(kernel.transports(), ["prefer_websocket", "http"]);
        assert_eq!(kernel.cancels.load(Ordering::SeqCst), cancels);
        assert_eq!(engine.live_snapshot().nodes[0].sink_seq, 0);

        assert!(run(&runner, &engine, "ws-2").await.is_some());
        assert_eq!(kernel.transports()[2..], ["http"]);
    }
}

#[tokio::test]
async fn http_resend_failure_is_not_resent_again() {
    let kernel = Kernel::spawn(vec![Turn::Reset(&[CREATED]), Turn::Reset(&[CREATED])]);
    let (runner, engine, _, _) =
        codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-ws-2", 180_000);
    assert!(run(&runner, &engine, "ws-loop").await.is_none());
    assert_eq!(kernel.transports(), ["prefer_websocket", "http"]);
}

#[tokio::test]
async fn disconnect_after_real_output_is_never_resent() {
    let kernel = Kernel::spawn(vec![Turn::Reset(&[CREATED, TEXT])]);
    let (runner, engine, _, _) =
        codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-ws-3", 180_000);
    let text = run(&runner, &engine, "ws-text").await.expect("stream");
    assert_eq!(text.matches("\"delta\":\"hello\"").count(), 1, "{text}");
    assert!(text.contains("response.failed"), "{text}");
    assert_eq!(kernel.transports(), ["prefer_websocket"]);
}

#[tokio::test]
async fn repeated_zero_output_stalls_isolate_the_slot_and_a_success_resets_the_count() {
    let stall = Turn::Stall(&[CREATED]);
    let kernel = Kernel::spawn(vec![
        stall,
        stall,
        stall,
        Turn::Complete,
        stall,
        stall,
        stall,
    ]);
    let (runner, engine, _, _) =
        codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-stall-1", 300);
    let cooldown = || engine.live_snapshot().nodes[0].node_cooldown_until_ms;

    for id in ["stall-1", "stall-2"] {
        assert!(run(&runner, &engine, id).await.is_none());
        assert_eq!(cooldown(), 0, "{id}: two bad requests must not isolate");
    }
    assert_eq!(kernel.transports(), ["prefer_websocket", "http", "http"]);
    assert!(run(&runner, &engine, "ok").await.is_some());
    for id in ["stall-3", "stall-4"] {
        assert!(run(&runner, &engine, id).await.is_none());
        assert_eq!(cooldown(), 0, "{id}: the success started the count over");
    }
    let before = engine.now_ms();
    assert!(run(&runner, &engine, "stall-5").await.is_none());
    let until = cooldown();
    assert!(until > before && until <= engine.now_ms() + 60_000);
    assert!(engine.live_snapshot().nodes[0].schedulable);
}

#[tokio::test]
async fn idle_timeout_trailers_count_as_stalls() {
    let kernel = Kernel::spawn(vec![
        Turn::Trailer(&[CREATED], "ws_read_idle_timeout"),
        Turn::Trailer(&[CREATED], "http_read_idle_timeout"),
        Turn::Trailer(&[CREATED], "http_read_idle_timeout"),
        Turn::Trailer(&[CREATED], "http_read_idle_timeout"),
    ]);
    let (runner, engine, _, _) = codex_uds_runner_for_slot(
        &kernel.root,
        &kernel.sock,
        json!({}),
        "cvm-trailer-1",
        180_000,
    );
    let cooldown = || engine.live_snapshot().nodes[0].node_cooldown_until_ms;
    for id in ["trailer-1", "trailer-2"] {
        assert!(run(&runner, &engine, id).await.is_none());
        assert_eq!(cooldown(), 0, "{id}");
    }
    assert_eq!(kernel.transports(), ["prefer_websocket", "http", "http"]);
    assert!(run(&runner, &engine, "trailer-3").await.is_none());
    assert!(cooldown() > engine.now_ms());
}

#[tokio::test]
async fn an_error_trailer_after_output_fails_the_stream_and_a_plain_one_does_not() {
    let kernel = Kernel::spawn(vec![
        Turn::Trailer(&[CREATED, TEXT, COMPLETED], ""),
        Turn::Trailer(&[CREATED, TEXT], "ws_close"),
    ]);
    let (runner, engine, _, _) = codex_uds_runner_for_slot(
        &kernel.root,
        &kernel.sock,
        json!({}),
        "cvm-trailer-2",
        180_000,
    );
    let text = run(&runner, &engine, "plain").await.expect("stream");
    assert!(text.contains("response.completed"), "{text}");
    assert!(!text.contains("response.failed"), "{text}");
    let text = run(&runner, &engine, "broken").await.expect("stream");
    assert!(text.contains("response.failed"), "{text}");
    assert!(!text.contains("response.completed"), "{text}");
    assert_eq!(kernel.transports(), ["prefer_websocket"; 2]);
}

#[tokio::test]
async fn keepalive_deadline_before_the_idle_timeout_counts_as_a_stall() {
    let budget = Duration::from_millis(1_500);
    let stall = Turn::Stall(&[CREATED]);
    let kernel = Kernel::spawn(vec![stall; 4]);
    let runner_for =
        |slot| codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), slot, 180_000);

    let (runner, engine, _, _) = runner_for("cvm-deadline-1");
    assert!(
        run_within(&runner, &engine, "silent", budget, false)
            .await
            .is_none()
    );
    assert!(!ws_cooling(&runner, "cvm-deadline-1"));

    let (runner, engine, _, _) = runner_for("cvm-deadline-2");
    let cooldown = || engine.live_snapshot().nodes[0].node_cooldown_until_ms;
    for id in ["deadline-1", "deadline-2", "deadline-3"] {
        assert_eq!(cooldown(), 0, "{id}");
        assert!(
            run_within(&runner, &engine, id, budget, true)
                .await
                .is_none()
        );
        assert!(ws_cooling(&runner, "cvm-deadline-2"), "{id}");
    }
    assert!(cooldown() > engine.now_ms());
    assert_eq!(
        kernel.transports(),
        ["prefer_websocket", "prefer_websocket", "http", "http"]
    );
}

#[tokio::test]
async fn codex_cancel_oversize_while_kernel_still_open() {
    check_cancel_failure(
        Turn::Oversize,
        false,
        30_000,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
    )
    .await;
}

#[tokio::test]
async fn codex_cancel_local_tool_mismatch_while_kernel_still_open() {
    const FRAMES: &str = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"echo\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_a\",\"delta\":\"{\\\"arg\\\":1}\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"item_id\":\"fc_a\",\"arguments\":\"{\\\"arg\\\":2}\"}\n\n",
    );
    check_cancel_failure(
        Turn::Stall(&[CREATED, FRAMES]),
        false,
        10_000,
        StatusCode::BAD_GATEWAY,
        "{}",
    )
    .await;
}

#[tokio::test]
async fn codex_cancel_explicit_failure_uses_event_not_code() {
    const FAILED: &str = "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"upstream_timeout\",\"message\":\"Timed out\"}}}\n\n";
    let kernel = Kernel::with_cancel(
        vec![Turn::Stall(&[CREATED, FAILED])],
        StatusCode::BAD_GATEWAY,
        "{}",
    );
    let backup = Kernel::spawn(vec![Turn::Complete]);
    let slots = [
        ("cvm-terminal-a", kernel.sock.as_path()),
        ("cvm-terminal-b", backup.sock.as_path()),
    ];
    let (runner, engine, _, _) = codex_uds_runner_for_slots(&kernel.root, &slots, json!({}), 300);
    let result = run(&runner, &engine, "terminal").await;
    assert_eq!(kernel.cancels.load(Ordering::SeqCst), 0);
    assert_eq!(kernel.transports(), ["prefer_websocket"]);
    assert_eq!(backup.transports(), ["prefer_websocket"]);
    assert!(result.unwrap().contains("response.completed"));
}

#[tokio::test]
async fn codex_cancel_drops_response_before_waiting_for_ack() {
    for stream in [true, false] {
        let kernel = Kernel::serve(
            vec![Turn::Stall(&[CREATED]), Turn::Complete],
            StatusCode::OK,
            r#"{"ok":true,"cancelled":false}"#,
            true,
        );
        let (runner, engine, _, _) = codex_uds_runner_for_slot(
            &kernel.root,
            &kernel.sock,
            json!({}),
            "cvm-close-first",
            300,
        );
        let mut request = responses_sse_request("close-first");
        if !stream {
            request.raw_body =
                Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":false}"#);
        }
        let outcome = runner.execute_unified(request).await.unwrap();
        assert_eq!(kernel.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(
            kernel.transports(),
            ["prefer_websocket", "http"],
            "stream={stream}"
        );
        match outcome {
            UnifiedExecutionOutcome::Immediate(response) if !stream => {
                assert_eq!(response.status, StatusCode::OK)
            }
            other => assert!(
                finish(other, &engine)
                    .await
                    .unwrap()
                    .contains("response.completed")
            ),
        }
        wait_until_zero_leases(&engine, 3000).await;
    }
}

#[tokio::test]
async fn codex_cancel_dispatch_failure_stops_resend() {
    check_cancel_failure(
        Turn::Hang,
        true,
        10_000,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
    )
    .await;
}

#[tokio::test]
async fn codex_cancel_disconnect_before_headers_stops_switch() {
    check_cancel_failure(Turn::Disconnect, true, 10_000, StatusCode::OK, "{}").await;
}

#[tokio::test]
async fn codex_cancel_short_budget_stops_switch() {
    check_cancel_failure(
        Turn::Hang,
        true,
        3_000,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
    )
    .await;
}

#[tokio::test]
async fn codex_cancel_nonstream_reset_stops_resend() {
    check_cancel_failure(
        Turn::Reset(&[CREATED]),
        false,
        10_000,
        StatusCode::OK,
        r#"{"ok":false}"#,
    )
    .await;
}

#[tokio::test]
async fn codex_cancel_stream_stall_stops_switch() {
    check_cancel_failure(
        Turn::Stall(&[CREATED]),
        true,
        10_000,
        StatusCode::NOT_FOUND,
        "{}",
    )
    .await;
}

async fn check_cancel_failure(
    first: Turn,
    stream: bool,
    budget: u64,
    status: StatusCode,
    body: &'static str,
) {
    let kernel = Kernel::with_cancel(vec![first, Turn::Complete], status, body);
    let backup = Kernel::spawn(vec![Turn::Complete]);
    let slots = [
        ("cvm-uncertain-1", kernel.sock.as_path()),
        ("cvm-uncertain-2", backup.sock.as_path()),
    ];
    let (runner, engine, _, logs) = codex_uds_runner_for_slots(
        &kernel.root,
        &slots,
        json!({"failover": {"first_byte_timeout_ms": 400, "total_retry_deadline_ms": budget}}),
        300,
    );
    let mut request = responses_sse_request("uncertain");
    if !stream {
        request.raw_body =
            Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello","stream":false}"#);
    }
    let outcome = runner.execute_unified(request).await.unwrap();
    assert_eq!(
        (
            kernel.transports(),
            backup.transports(),
            kernel.cancels.load(Ordering::SeqCst)
        ),
        (vec!["prefer_websocket".to_string()], vec![], 1)
    );
    let UnifiedExecutionOutcome::Immediate(response) = outcome else {
        panic!("expected terminal error")
    };
    let text = String::from_utf8_lossy(&response.body);
    assert_eq!(response.headers["x-should-retry"], "false");
    assert!(
        response.status.is_server_error() && text.contains("可能已") && text.contains("手动重试"),
        "{text}"
    );
    wait_until_zero_leases(&engine, 3000).await;
    assert_eq!(
        logs.usage.lock().unwrap()[0].error_code.as_deref(),
        Some("codex_submission_uncertain")
    );
}

#[tokio::test]
async fn codex_cancel_finished_turn_and_failed_connect_allow_recovery() {
    let kernel = Kernel::with_cancel(
        vec![Turn::Hang, Turn::Complete],
        StatusCode::OK,
        r#"{"ok":true,"cancelled":false}"#,
    );
    let (runner, engine, _, _) = codex_uds_runner_for_slot(
        &kernel.root,
        &kernel.sock,
        json!({"failover":{"first_byte_timeout_ms":400}}),
        "cvm-finished",
        180_000,
    );
    assert!(
        run(&runner, &engine, "finished")
            .await
            .unwrap()
            .contains("response.completed")
    );
    assert_eq!(kernel.transports(), ["prefer_websocket", "http"]);
    assert_eq!(kernel.cancels.load(Ordering::SeqCst), 1);

    let backup = Kernel::spawn(vec![Turn::Complete]);
    let missing = backup.root.join("missing.sock");
    let slots = [
        ("cvm-offline", missing.as_path()),
        ("cvm-online", backup.sock.as_path()),
    ];
    let (runner, engine, _, _) =
        codex_uds_runner_for_slots(&backup.root, &slots, json!({}), 180_000);
    assert!(
        run(&runner, &engine, "connect")
            .await
            .unwrap()
            .contains("response.completed")
    );
    assert_eq!(backup.transports(), ["prefer_websocket"]);
}

#[tokio::test]
async fn dispatch_timeout_cools_the_slot_and_resends_over_http() {
    let kernel = Kernel::spawn(vec![Turn::Hang, Turn::Complete, Turn::Complete]);
    let (runner, engine, _, _) = codex_uds_runner_for_slot(
        &kernel.root,
        &kernel.sock,
        json!({"failover": {"first_byte_timeout_ms": 1_000}}),
        "cvm-hang-1",
        180_000,
    );
    let text = run(&runner, &engine, "hang-1").await.expect("stream");
    assert!(text.contains("response.completed"), "{text}");
    assert_eq!(kernel.cancels.load(Ordering::SeqCst), 1);
    assert!(ws_cooling(&runner, "cvm-hang-1"));
    assert!(run(&runner, &engine, "hang-2").await.is_some());
    assert_eq!(kernel.transports(), ["prefer_websocket", "http", "http"]);
}

#[tokio::test]
async fn dispatch_timeout_without_time_left_only_cools_the_slot() {
    let kernel = Kernel::spawn(vec![Turn::Hang]);
    let (runner, engine, _, _) =
        codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-hang-2", 180_000);
    let budget = Duration::from_millis(1_000);
    assert!(
        run_within(&runner, &engine, "hang-late", budget, true)
            .await
            .is_none()
    );
    assert!(ws_cooling(&runner, "cvm-hang-2"));
    assert_eq!(kernel.transports(), ["prefer_websocket"]);
}

#[tokio::test]
async fn a_stall_moves_to_the_next_slot_and_stays_on_http() {
    let stalled = Kernel::spawn(vec![Turn::Stall(&[CREATED])]);
    let healthy = Kernel::spawn(vec![Turn::Complete]);
    let slots = [
        ("cvm-leave-1", stalled.sock.as_path()),
        ("cvm-leave-2", healthy.sock.as_path()),
    ];
    let (runner, engine, _, _) = codex_uds_runner_for_slots(&stalled.root, &slots, json!({}), 300);
    let text = run(&runner, &engine, "leave").await.expect("stream");
    assert_eq!(text.matches("\"delta\":\"hello\"").count(), 1, "{text}");
    assert!(text.contains("response.completed"), "{text}");
    assert_eq!(stalled.transports(), ["prefer_websocket"]);
    assert_eq!(stalled.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(healthy.transports(), ["http"]);
    assert!(ws_cooling(&runner, "cvm-leave-1"));
    assert!(!ws_cooling(&runner, "cvm-leave-2"));
}

#[tokio::test]
async fn a_request_counts_once_when_it_stalls_before_and_after_the_commit() {
    let committed = Turn::Stall(&[CREATED, SEARCHING]);
    let kernel = Kernel::spawn(vec![
        Turn::Stall(&[CREATED]),
        committed,
        committed,
        committed,
    ]);
    let (runner, engine, _, _) =
        codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-stall-2", 300);
    let cooldown = || engine.live_snapshot().nodes[0].node_cooldown_until_ms;
    for id in ["commit-1", "commit-2"] {
        let text = run(&runner, &engine, id).await.expect("stream");
        assert!(text.contains("response.failed"), "{text}");
        assert_eq!(cooldown(), 0, "{id}: two bad requests must not isolate");
    }
    assert_eq!(kernel.transports(), ["prefer_websocket", "http", "http"]);
    assert!(run(&runner, &engine, "commit-3").await.is_some());
    assert!(cooldown() > engine.now_ms());
}
