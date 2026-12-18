use super::fixtures::{
    AllowAllLicense, FileBackedTestFleet, TestAuthStore, TestLogSink, bootstrap_gemini_engine,
    temp_test_dir,
};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use gateway_bin::{
    DataplaneMode, DataplanePlatforms, GatewayDataPlane, GatewayHttpState, GatewayRole,
    HandoverCoordinator, build_gateway_router,
};
use gateway_risk::NoopPreDispatchGate;
use gateway_upstream::{
    AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragGeminiClient, CragUdsClient,
    FailoverRunner, PriceCatalog,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;
use tower::ServiceExt;

pub(crate) async fn audio_transcriptions_route_through_gemini_with_auth_scope_billing_and_guards_e2e()
 {
    let dir = temp_test_dir("audio-tx");
    let data_dir = dir.join("data");
    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({ "gemini": { "enabled": true } }),
    );
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-audio"]);

    // CRAGGemini mock: records each envelope; `reply` picks the model output.
    let sock = dir.join("craggemini-audio.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reply = Arc::new(Mutex::new(String::new()));
    let (cap_srv, reply_srv) = (Arc::clone(&captured), Arc::clone(&reply));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (cap, reply) = (Arc::clone(&cap_srv), Arc::clone(&reply_srv));
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (cap, reply) = (Arc::clone(&cap), Arc::clone(&reply));
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        let parts = reply.lock().unwrap().clone();
                        let sse = format!(
                            "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":{parts}}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":40,\"candidatesTokenCount\":6,\"totalTokenCount\":46}}}}\n\n"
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

    let api_direct = Arc::new(ApiDirectClient::default());
    let crag_client = Arc::new(CragUdsClient::new(
        dir.clone(),
        fleet.clone(),
        Arc::new(AllowAllLicense),
    ));
    let gemini_client = Arc::new(
        CragGeminiClient::new(dir.clone(), fleet.clone(), Arc::clone(&api_direct))
            .with_craggemini_socket(sock),
    );
    let failover = Arc::new(
        FailoverRunner::new(
            Arc::clone(&engine),
            auth_store.clone(),
            fleet.clone(),
            log_sink.clone(),
            Arc::new(NoopPreDispatchGate),
            Arc::clone(&crag_client),
            api_direct,
        )
        .with_gemini_client(gemini_client),
    );
    let dataplane = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: auth_store.clone(),
        fleet_store: fleet.clone(),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: log_sink.clone(),
        agent_sessions: Arc::new(AgentSessionClient::new(crag_client)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let make_app = |platforms: DataplanePlatforms| {
        build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::Anthropic,
                "127.0.0.1:1",
                Some(dataplane.clone()),
            )
            .with_dataplane_platforms(platforms),
        )
    };
    let app = make_app(DataplanePlatforms::all());

    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + 32_000).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\x00\x10\x00data");
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.resize(44 + 32_000, 0);

    let boundary = "----kinTx42";
    let multipart = |fields: &[(&str, &str)], filename: &str, data: &[u8]| {
        let mut raw = Vec::new();
        for (k, v) in fields {
            raw.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        raw.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n")
                .as_bytes(),
        );
        raw.extend_from_slice(data);
        raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        raw
    };
    let post = |app: axum::Router, key: Option<&str>, path: &str, body: Vec<u8>| {
        let mut b = Request::builder().method(Method::POST).uri(path).header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(k) = key {
            b = b.header("authorization", format!("Bearer {k}"));
        }
        let req = b.body(Body::from(body)).unwrap();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (status, ct, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let json_of = |s: &str| serde_json::from_str::<Value>(s).unwrap();
    let wav_fields = [("model", "whisper-1"), ("language", "en")];

    // 1. No API key -> OpenAI-shaped 401 before the upload is inspected (a bogus file would
    //    otherwise be a 400); nothing reaches upstream.
    let (st, _, body) = post(
        app.clone(),
        None,
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", b"not audio"),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{body}");
    assert!(json_of(&body)["error"]["type"].is_string());
    assert!(captured.lock().unwrap().is_empty());

    // 2. whisper-1 -> Gemini Flash with the audio as inlineData; thought parts are dropped.
    *reply.lock().unwrap() =
        r#"[{"thought":true,"text":"Listening"},{"text":"Hello from the meeting."}]"#.to_owned();
    let (st, ct, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(ct.starts_with("application/json"));
    let v = json_of(&body);
    assert_eq!(v["text"], "Hello from the meeting.");
    assert_eq!(v["usage"]["input_tokens"], 40);
    {
        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        let env = caps[0].to_string();
        assert!(env.contains("gemini-3.8-flash"), "{env}");
        assert!(env.contains("audio/wav"), "{env}");
        assert!(env.contains(&gateway_bin::encode_base64_std(&wav[..300])[..200]));
    }
    {
        let usage = log_sink.usage.lock().unwrap();
        let row = usage.last().expect("transcription must write a usage row");
        assert_eq!(row.path.as_deref(), Some("/v1/audio/transcriptions"));
        assert_eq!(row.api_key_id.as_deref(), Some("ak_user_all"));
        assert_eq!(row.status, Some(200));
    }

    // 3. Alias path + srt: one cue spanning the exact WAV length (1 s).
    let (st, ct, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/audio/transcriptions",
        multipart(
            &[("model", "gpt-4o-transcribe"), ("response_format", "srt")],
            "a.wav",
            &wav,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(ct.starts_with("text/plain"));
    assert_eq!(
        body,
        "1\n00:00:00,000 --> 00:00:01,000\nHello from the meeting.\n\n"
    );

    // 4. A renamed non-audio payload is refused before dispatch.
    let before = captured.lock().unwrap().len();
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "secret.mp3", br#"{"api_key":"sk-secret"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "invalid_audio_file");
    assert_eq!(captured.lock().unwrap().len(), before);

    // 5. Key scope: a key limited to another model cannot reach the transcription model.
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-hydrogen-only"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "model_not_allowed");
    assert_eq!(captured.lock().unwrap().len(), before);

    // 6. A short "please provide the audio" reply is a refusal, not a transcript.
    *reply.lock().unwrap() =
        r#"[{"text":"Please provide the audio file you would like me to transcribe."}]"#.to_owned();
    let (st, _, body) = post(
        app.clone(),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(json_of(&body)["error"]["code"], "transcription_refused");

    // 7. Gemini and API platforms both off -> explicit 503, never a Node fallback.
    let (st, _, body) = post(
        make_app(DataplanePlatforms {
            anthropic: true,
            codex: true,
            gemini: false,
            api: false,
        }),
        Some("sk-user-all"),
        "/v1/audio/transcriptions",
        multipart(&wav_fields, "a.wav", &wav),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        json_of(&body)["error"]["code"],
        "transcription_backend_disabled"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
