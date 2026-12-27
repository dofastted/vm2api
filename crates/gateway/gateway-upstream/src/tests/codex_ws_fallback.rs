//! WebSocket -> HTTP resend before the first output and zero-output stall isolation, against a
//! mock kernel on a real UDS (the `http_mock` dataplane hides `options.upstream_transport`).

use super::codex_cancel_billing::{codex_uds_runner_for_slot, responses_sse_request};
use super::*;
use http_body_util::{Full, combinators::BoxBody};
use serde_json::{Value, json};
use std::collections::VecDeque;

const CREATED: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n";
const TEXT: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello\"}\n\n";
const COMPLETED: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n";

#[derive(Clone, Copy)]
enum Turn {
    /// HTTP 502 before the first upstream event.
    WsBroken,
    /// These frames, then the connection is lost.
    Reset(&'static [&'static str]),
    /// These frames, then silence.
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
        let root = PathBuf::from("/tmp").join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir_all(&root).unwrap();
        let sock = root.join("codex.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let turns = Arc::new(Mutex::new(VecDeque::from(turns)));
        let transports = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(AtomicUsize::new(0));
        let (seen, cancelled) = (Arc::clone(&transports), Arc::clone(&cancels));
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (turns, seen, cancelled) = (turns.clone(), seen.clone(), cancelled.clone());
                let service = service_fn(move |req: Request<Incoming>| {
                    let (turns, seen, cancelled) = (turns.clone(), seen.clone(), cancelled.clone());
                    async move {
                        let path = req.uri().path().to_owned();
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        if path == "/internal/v1/cancel" {
                            cancelled.fetch_add(1, Ordering::SeqCst);
                            return Ok::<_, Infallible>(full(StatusCode::OK, "{}"));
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
                        let wire = if transport == "http" {
                            "http"
                        } else {
                            "websocket"
                        };
                        let timing = json!({ "transport": wire }).to_string();
                        let mut response = respond(turn);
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

fn respond(turn: Turn) -> Response<MockBody> {
    let (frames, reset, stall): (&'static [&'static str], bool, bool) = match turn {
        Turn::WsBroken => {
            return full(
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"upstream_transport","message":"websocket closed before the first event","type":"upstream_error"}}"#,
            );
        }
        Turn::Reset(frames) => (frames, true, false),
        Turn::Stall(frames) => (frames, false, true),
        Turn::Complete => (&[CREATED, TEXT, COMPLETED], false, false),
    };
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
    tokio::spawn(async move {
        for frame in frames {
            let frame = Frame::data(Bytes::from_static(frame.as_bytes()));
            let _ = tx.send(Ok(frame)).await;
        }
        if reset {
            // Let the frames reach the gateway before the connection goes away.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Err(std::io::Error::other("ws_reset"))).await;
        } else if stall {
            tx.closed().await;
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "text/event-stream")
        .header("x-tap-interrupt", "unavailable")
        .body(BoxBody::new(StreamBody::new(body)))
        .unwrap()
}

/// Run one streaming request to its end: the SSE text, or `None` for an immediate error.
async fn run(runner: &FailoverRunner, engine: &SchedulerEngine, id: &str) -> Option<String> {
    let outcome = runner
        .execute_unified(responses_sse_request(id))
        .await
        .unwrap();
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
async fn ws_failure_before_output_is_resent_once_over_http_and_cools_the_slot() {
    for (first, cancels) in [(Turn::WsBroken, 0), (Turn::Reset(&[CREATED]), 1)] {
        let kernel = Kernel::spawn(vec![first, Turn::Complete, Turn::Complete]);
        let (runner, engine, _, _) =
            codex_uds_runner_for_slot(&kernel.root, &kernel.sock, json!({}), "cvm-ws-1", 180_000);
        let text = run(&runner, &engine, "ws-1").await.expect("stream");
        assert_eq!(text.matches("\"delta\":\"hello\"").count(), 1, "{text}");
        assert!(text.contains("response.completed"), "{text}");
        assert_eq!(kernel.transports(), ["prefer_websocket", "http"]);
        assert_eq!(kernel.cancels.load(Ordering::SeqCst), cancels);
        // A transport fault does not count against the slot.
        assert_eq!(engine.live_snapshot().nodes[0].sink_seq, 0);

        // The slot's next request skips WebSocket.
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
    // The first request stalls over WebSocket and again on its HTTP resend: one count, not two.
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
