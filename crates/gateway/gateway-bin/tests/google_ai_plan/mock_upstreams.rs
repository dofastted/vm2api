use axum::http::{HeaderValue, Request, StatusCode, header};
use bytes::Bytes;
use gateway_bin::encode_base64url_nopad;
use gateway_platform::google_interactions::GOOGLE_AI_PLAN_OAUTH_SCOPES;
use gateway_upstream::current_unix_secs;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::convert::Infallible;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;

pub(crate) async fn spawn_mock_google_server(
    fail_interactions: Arc<AtomicBool>,
    expected_nonce: Arc<Mutex<String>>,
) -> (
    String,
    Arc<Mutex<Vec<(String, String, Option<String>, bool, Value)>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::<(
        String,
        String,
        Option<String>,
        bool,
        Value,
    )>::new()));
    let cap_srv = Arc::clone(&captured);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let fail_flag = Arc::clone(&fail_interactions);
            let nonce_ref = Arc::clone(&expected_nonce);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    let fail_flag = Arc::clone(&fail_flag);
                    let nonce_ref = Arc::clone(&nonce_ref);
                    async move {
                        let path = req.uri().path().to_owned();
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let ua = req
                            .headers()
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let has_dpop = req.headers().get("dpop").is_some();
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_json =
                            serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
                        cap.lock().unwrap().push((
                            path.clone(),
                            auth,
                            ua,
                            has_dpop,
                            body_json.clone(),
                        ));

                        if path == "/token" {
                            let nonce = nonce_ref.lock().unwrap().clone();
                            let claims = json!({
                                "iss": "https://accounts.google.com",
                                "aud": "e2e-cid",
                                "nonce": nonce,
                                "exp": current_unix_secs() + 3600,
                                "email": "e2e@ultra.dev",
                                "sub": "sub-e2e"
                            });
                            let id_token = format!(
                                "{}.{}.sig",
                                encode_base64url_nopad(br#"{"alg":"RS256"}"#),
                                encode_base64url_nopad(&serde_json::to_vec(&claims).unwrap())
                            );
                            let body = json!({
                                "access_token": "e2e-access-token",
                                "refresh_token": "e2e-refresh-token",
                                "expires_in": 3599,
                                "scope": GOOGLE_AI_PLAN_OAUTH_SCOPES,
                                "id_token": id_token
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }

                        if fail_flag.load(Ordering::SeqCst) {
                            return Ok(axum::http::Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .body(Full::new(Bytes::from(
                                    r#"{"error":{"message":"Interactions temporarily unavailable"}}"#,
                                )))
                                .unwrap());
                        }

                        let model = body_json
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("gemini-4-hydrogen");
                        let echo = if body_json["system_instruction"]
                            == "Official preamble\n\nCaller sys"
                        {
                            "Official preamble"
                        } else {
                            ""
                        };
                        let sse = format!(
                            concat!(
                                "data: {{\"event_type\":\"step.start\",\"index\":0,\"step\":{{\"type\":\"thought\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_summary\",\"content\":{{\"type\":\"text\",\"text\":\"Reasoning on {model}{echo}\"}}}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_signature\",\"signature\":\"sig_e2e_1\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.stop\",\"index\":0}}\n\n",
                                "data: {{\"event_type\":\"step.start\",\"index\":1,\"step\":{{\"type\":\"model_output\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.delta\",\"index\":1,\"delta\":{{\"type\":\"text\",\"text\":\"Hello from Google AI Plan ({model}){echo}\"}}}}\n\n",
                                "data: {{\"event_type\":\"step.stop\",\"index\":1}}\n\n",
                                "data: {{\"event_type\":\"interaction.completed\",\"interaction\":{{\"id\":\"inter_e2e\",\"status\":\"completed\",\"usage\":{{\"total_input_tokens\":120,\"total_cached_tokens\":20,\"total_output_tokens\":15,\"total_thought_tokens\":5,\"total_tokens\":140}}}}}}\n\n",
                                "data: [DONE]\n\n"
                            ),
                            model = model,
                            echo = echo
                        );
                        Ok(axum::http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://127.0.0.1:{port}"), captured)
}

#[cfg(unix)]
pub(crate) async fn spawn_mock_craggemini_uds(sock_path: &Path) -> Arc<AtomicUsize> {
    let _ = std::fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let h = Arc::clone(&h);
                    async move {
                        let inference = req.uri().path().ends_with("/messages");
                        let _ = req.into_body().collect().await;
                        if inference {
                            h.fetch_add(1, Ordering::SeqCst);
                        }
                        let sse = concat!(
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello from CRAGGemini fallback\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":8,\"totalTokenCount\":28}}\n\n"
                        );
                        Ok::<_, Infallible>(
                            axum::http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    hits
}

#[derive(Clone, Debug)]
pub(crate) enum MockInteractionsMode {
    Normal,
    DisconnectBeforeHeaders,
    TruncatedAfterFirstDelta,
    SseErrorFrame,
    QuotaPerDayExhausted,
    QuotaPerDayZero,
    ServiceDisabled,
}

pub(crate) async fn spawn_controllable_google_server(
    mode: Arc<Mutex<MockInteractionsMode>>,
) -> (
    String,
    Arc<Mutex<Vec<(String, Option<String>, Value)>>>,
    Arc<AtomicUsize>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::<(String, Option<String>, Value)>::new()));
    let interactions_hits = Arc::new(AtomicUsize::new(0));
    let cap_srv = Arc::clone(&captured);
    let hits_srv = Arc::clone(&interactions_hits);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&cap_srv);
            let mode_ref = Arc::clone(&mode);
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    let mode_ref = Arc::clone(&mode_ref);
                    let hits = Arc::clone(&hits);
                    async move {
                        let path = req.uri().path().to_owned();
                        let ua = req
                            .headers()
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let body_json =
                            serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
                        cap.lock()
                            .unwrap()
                            .push((path.clone(), ua, body_json.clone()));
                        hits.fetch_add(1, Ordering::SeqCst);

                        if let Some(text) = body_json["input"]
                            .as_str()
                            .and_then(|v| v.strip_prefix("fail:"))
                        {
                            let error = serde_json::json!({
                                "event_type":"error", "error":{"message":text}
                            });
                            return Ok(axum::http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(format!("data: {error}\n\n"))))
                                .unwrap());
                        }
                        if let Some(text) = body_json["input"]
                            .as_str()
                            .and_then(|v| v.strip_prefix("echo:"))
                        {
                            let system = body_json["system_instruction"].as_str().unwrap();
                            if text == "native-private" {
                                let expected = serde_json::json!({
                                    "model":"gemini-4-carbon", "stream":true,
                                    "input":"echo:native-private", "store":false,
                                    "system_instruction":"SYN_PLAN_INJECTED_123"
                                });
                                assert_eq!(body_bytes, serde_json::to_vec(&expected).unwrap());
                            }
                            let (first, second) = text.split_at(5);
                            let mut frames = String::new();
                            for part in [first, second] {
                                let delta = serde_json::json!({"type":"text","text":part});
                                frames.push_str(&format!(
                                    "data: {{\"event_type\":\"step.delta\",\"index\":0,\r\ndata: \"delta\":{delta}}}\r\n\r\n"
                                ));
                            }
                            let echo_system = serde_json::json!({
                                "event_type":"step.delta", "index":1,
                                "delta":{"type":"text","text":system}
                            });
                            frames.push_str(&format!("data: {echo_system}\n\n"));
                            let completed = serde_json::json!({
                                "event_type":"interaction.completed", "interaction":{
                                    "id":"inter_echo", "status":"completed", "error":null,
                                    "outputs":[{"text":text},{"text":system}],
                                    "usage":{"total_input_tokens":1,"total_output_tokens":1}
                                }
                            });
                            frames.push_str(&format!("data: {completed}\n\ndata: [DONE]\n\n"));
                            return Ok(axum::http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(frames)))
                                .unwrap());
                        }
                        let current_mode = mode_ref.lock().unwrap().clone();
                        match current_mode {
                            MockInteractionsMode::DisconnectBeforeHeaders => {
                                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
                            }
                            MockInteractionsMode::QuotaPerDayExhausted => {
                                let raw = r#"{"error":{"code":429,"message":"Resource exhausted.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"1000000"}]}]}}"#;
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::TOO_MANY_REQUESTS)
                                    .header("content-type", "application/json")
                                    .header("retry-after", "3660")
                                    .body(Full::new(Bytes::from(raw)))
                                    .unwrap())
                            }
                            MockInteractionsMode::QuotaPerDayZero => {
                                let raw = r#"{"error":{"code":429,"message":"Resource exhausted.","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"0"}]}]}}"#;
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::TOO_MANY_REQUESTS)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(raw)))
                                    .unwrap())
                            }
                            MockInteractionsMode::ServiceDisabled => {
                                let raw = r#"[{"error":{"code":403,"message":"Service disabled.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]}}]"#;
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::FORBIDDEN)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(raw)))
                                    .unwrap())
                            }
                            MockInteractionsMode::TruncatedAfterFirstDelta => {
                                let partial = concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"Partial chunk before drop\"}}\n\n"
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(partial)))
                                    .unwrap())
                            }
                            MockInteractionsMode::SseErrorFrame => {
                                let err_sse = concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"error\",\"error\":{\"code\":\"internal\",\"message\":\"Upstream generation exploded\"}}\n\n"
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(err_sse)))
                                    .unwrap())
                            }
                            MockInteractionsMode::Normal => {
                                let model = body_json
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .unwrap_or("gemini-4-hydrogen");
                                let sse = format!(
                                    concat!(
                                        "data: {{\"event_type\":\"step.start\",\"index\":0,\"step\":{{\"type\":\"thought\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_summary\",\"content\":{{\"type\":\"text\",\"text\":\"Thinking\"}}}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"thought_signature\",\"signature\":\"sig_real_google_e2e\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.stop\",\"index\":0}}\n\n",
                                        "data: {{\"event_type\":\"step.start\",\"index\":1,\"step\":{{\"type\":\"model_output\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.delta\",\"index\":1,\"delta\":{{\"type\":\"text\",\"text\":\"Reply ({model})\"}}}}\n\n",
                                        "data: {{\"event_type\":\"step.stop\",\"index\":1}}\n\n",
                                        "data: {{\"event_type\":\"interaction.completed\",\"interaction\":{{\"id\":\"inter_reg\",\"status\":\"completed\",\"usage\":{{\"total_input_tokens\":50,\"total_cached_tokens\":10,\"total_output_tokens\":12,\"total_thought_tokens\":4,\"total_tokens\":62}}}}}}\n\n",
                                        "data: [DONE]\n\n"
                                    ),
                                    model = model
                                );
                                Ok(axum::http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(sse)))
                                    .unwrap())
                            }
                        }
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (
        format!("http://127.0.0.1:{port}"),
        captured,
        interactions_hits,
    )
}

pub(crate) async fn spawn_recording_http_proxy(
    target_origin: String,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&proxy_hits);

    tokio::spawn(async move {
        let forward_client = reqwest::Client::builder().no_proxy().build().unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            let fwd = forward_client.clone();
            let origin = target_origin.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    let fwd = fwd.clone();
                    let origin = origin.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let path_q = req
                            .uri()
                            .path_and_query()
                            .map(|pq| pq.as_str())
                            .unwrap_or("/");
                        let url = format!("{origin}{path_q}");
                        let method =
                            reqwest::Method::from_bytes(req.method().as_str().as_bytes()).unwrap();
                        let mut rb = fwd.request(method, &url);
                        for (k, v) in req.headers() {
                            if k != header::HOST && k != header::CONTENT_LENGTH {
                                if let Ok(val) = v.to_str() {
                                    rb = rb.header(k.as_str(), val);
                                }
                            }
                        }
                        let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                        let up = rb.body(body_bytes).send().await.unwrap();
                        let status = StatusCode::from_u16(up.status().as_u16()).unwrap();
                        let mut builder = axum::http::Response::builder().status(status);
                        for (k, v) in up.headers() {
                            if let Ok(val) = HeaderValue::from_bytes(v.as_bytes()) {
                                builder = builder.header(k.as_str(), val);
                            }
                        }
                        let bytes = up.bytes().await.unwrap();
                        Ok::<_, Infallible>(builder.body(Full::new(bytes)).unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://127.0.0.1:{port}"), proxy_hits)
}
