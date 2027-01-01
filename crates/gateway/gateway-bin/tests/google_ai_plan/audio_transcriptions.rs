use super::fixtures::{
    AllowAllLicense, FileBackedTestFleet, TestAuthStore, TestLogSink, bootstrap_gemini_engine,
    temp_test_dir,
};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bytes::Bytes;
use gateway_bin::{
    GatewayDataPlane, GatewayHttpState, GatewayRole, HandoverCoordinator, build_gateway_router,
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

struct MediaGateway {
    app: axum::Router,
    captured: Arc<Mutex<Vec<Value>>>,
    reply: Arc<Mutex<String>>,
    log_sink: Arc<TestLogSink>,
    dir: std::path::PathBuf,
}

fn media_gateway(tag: &str, protocol: Value) -> MediaGateway {
    let dir = temp_test_dir(tag);
    let data_dir = dir.join("data");
    let fleet = FileBackedTestFleet::new(
        data_dir.join("routing.json"),
        json!({ "gemini": { "enabled": true } }),
    );
    let auth_store = TestAuthStore::new();
    let log_sink = Arc::new(TestLogSink::default());
    let engine = bootstrap_gemini_engine(&["env-audio", "env-spare"]);

    let sock = dir.join("media.sock");
    let health = Bytes::from(json!({"protocol_capabilities":protocol}).to_string());
    let listener = UnixListener::bind(&sock).unwrap();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reply = Arc::new(Mutex::new(String::new()));
    let (cap_srv, reply_srv) = (Arc::clone(&captured), Arc::clone(&reply));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (cap, reply) = (Arc::clone(&cap_srv), Arc::clone(&reply_srv));
            let health = health.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (cap, reply) = (Arc::clone(&cap), Arc::clone(&reply));
                    let health = health.clone();
                    async move {
                        if req.uri().path() == "/internal/health" {
                            return Ok(axum::http::Response::new(Full::new(health)));
                        }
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
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dataplane.clone()),
    ));

    MediaGateway {
        app,
        captured,
        reply,
        log_sink,
        dir,
    }
}

fn office_docx_fixture() -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }
    let entries = [
        (
            "[Content_Types].xml",
            br#"<Types><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.as_slice(),
        ),
        ("word/document.xml", "办公数据 日本語 😀".as_bytes()),
    ];
    let mut zip = Vec::new();
    let mut central = Vec::new();
    for (name, body) in entries {
        let name = name.as_bytes();
        let crc = crc32(body);
        let offset = zip.len() as u32;
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0x0800u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(body);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let central_offset = zip.len() as u32;
    zip.extend_from_slice(&central);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&2u16.to_le_bytes());
    zip.extend_from_slice(&2u16.to_le_bytes());
    zip.extend_from_slice(&(central.len() as u32).to_le_bytes());
    zip.extend_from_slice(&central_offset.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip
}

#[tokio::test]
async fn native_office_worker_gate_is_explicit_and_non_retryable() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let bytes = office_docx_fixture();
    let encoded = STANDARD.encode(&bytes);
    let resource = json!({"type":"resource","resource":{
        "mimeType":"application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "uri":"file:///资料/报告-日本語😀.docx","filename":"报告-日本語😀.docx","blob":encoded
    }});
    let post = |app: axum::Router, body: Value| async move {
        let request = Request::post("/v1beta/models/gemini-3.8-flash:generateContent")
            .header("authorization", "Bearer sk-user-all")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let no_retry = response
            .headers()
            .get("x-should-retry")
            .is_some_and(|v| v == "false");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, no_retry, String::from_utf8(body.to_vec()).unwrap())
    };
    let request_body = |part: Value| {
        json!({"contents":[{"role":"user","parts":[
            {"text":"read office"}, part
        ]}]})
    };

    for (tag, caps) in [
        ("oa", json!({"acp_admission_v1": true})),
        ("od", json!({"native_office_documents_v1": false})),
        ("oo", json!({"supports_office_documents": false})),
        ("uv", json!({"native_office_documents_v1": true})),
    ] {
        let mock = media_gateway(tag, caps);
        let (status, no_retry, body) = post(mock.app, request_body(resource.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{tag} {body}");
        assert!(
            no_retry && body.contains("unsupported_media_type") && body.contains("native_office"),
            "{tag} {body}"
        );
        assert!(mock.captured.lock().unwrap().is_empty());
        std::fs::remove_dir_all(mock.dir).unwrap();
    }

    let mock = media_gateway(
        "or",
        json!({
            "native_office_documents_v1": true,
            "native_office_documents_runtime_ready": true
        }),
    );
    *mock.reply.lock().unwrap() = r#"[{"text":"Office reply"}]"#.to_owned();
    let (status, no_retry, body) = post(mock.app.clone(), request_body(resource)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!no_retry);
    assert!(body.contains("Office reply"));
    let captured = mock.captured.lock().unwrap();
    let part = captured[0]["body"]["contents"][0]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|part| part.get("inlineData"))
        .unwrap();
    assert_eq!(
        part["mimeType"],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(
        STANDARD.decode(part["data"].as_str().unwrap()).unwrap(),
        bytes
    );
    std::fs::remove_dir_all(mock.dir).unwrap();
}

#[tokio::test]
async fn native_heic_requires_worker_and_runtime_support_before_dispatch() {
    for (tag, caps, supported) in [
        ("old", json!({"native_office_documents_v1":true}), false),
        (
            "cli",
            json!({"native_heic_images_v1":true,"native_heic_images_runtime_ready":false}),
            false,
        ),
        (
            "off",
            json!({"native_heic_images_v1":false,"native_heic_images_runtime_ready":true}),
            false,
        ),
        (
            "new",
            json!({"native_heic_images_v1":true,"native_heic_images_runtime_ready":true}),
            true,
        ),
    ] {
        let mock = media_gateway(tag, caps);
        *mock.reply.lock().unwrap() = r#"[{"text":"image received"}]"#.to_owned();
        let embedded = format!("AAAAGGZ0eXBoZWlj{}", "A".repeat(8192));
        for (mime, data, in_text) in [
            ("image/heic", "AAAAGGZ0eXBoZWljAAAAAAAAAAAA", false),
            ("image/heif", "AAAAGGZ0eXBtaWYxAAAAAAAAAAAA", false),
            ("image/heic", embedded.as_str(), true),
        ] {
            let image = json!({"mimeType":mime,"data":data});
            let part = if in_text {
                json!({"text":format!("data:{mime};base64,{data}")})
            } else {
                json!({"inlineData":image})
            };
            let body = json!({"contents":[{"role":"user","parts":[{"text":"describe"},part]}]});
            let request = Request::post("/v1beta/models/gemini-3.8-flash:generateContent")
                .header("authorization", "Bearer sk-user-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = mock.app.clone().oneshot(request).await.unwrap();
            let (parts, body) = response.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&bytes);
            let mut captured = mock.captured.lock().unwrap();
            if !supported {
                assert_eq!(parts.status, StatusCode::BAD_REQUEST, "{tag} {text}");
                assert_eq!(parts.headers["x-should-retry"], "false");
                assert!(text.contains("unsupported_media_type") && text.contains("native_heic"));
                assert!(captured.is_empty());
                continue;
            }
            assert_eq!(parts.status, StatusCode::OK, "{text}");
            assert!(text.contains("image received"));
            assert_eq!(captured.len(), 1);
            let sent = captured.pop().unwrap();
            assert!(
                sent["body"]["contents"][0]["parts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["inlineData"] == image)
            );
        }
        std::fs::remove_dir_all(mock.dir).unwrap();
    }
}

#[tokio::test]
async fn native_pdf_worker_gate_bytes_and_usage() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};

    let pages = b"%PDF-1.7\n1 0 obj <</Type /Pages /Count 2 /Kids [2 0 R 3 0 R]>> endobj\n2 0 obj <</Type /Page>> stream\nBT (ORCHID-5197) Tj ET\nendstream endobj\n3 0 obj <</Type /Page>> stream\nBT (RAVEN-422) Tj ET\nendstream endobj\ntrailer <</EncryptMetadata false>>\n%%EOF\n";
    let scan = b"%PDF-1.5\n4 0 obj <</Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray /Length 4>>\nstream\n\x00\xff\x18\xa1\nendstream\nendobj\n%%EOF";
    let inline = |data: &str| json!({"inlineData":{"mimeType":"application/pdf","data":data}});
    let resource = json!({"type":"resource","resource":{
        "mimeType":"application/pdf","uri":"file:///document.pdf","blob":STANDARD.encode(scan)
    }});
    let post = |app: axum::Router, path: &str, body: Value| {
        let request = Request::post(path)
            .header("authorization", "Bearer sk-user-all")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let no_retry = response
                .headers()
                .get("x-should-retry")
                .is_some_and(|v| v == "false");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, no_retry, String::from_utf8(bytes.to_vec()).unwrap())
        }
    };
    let path = "/v1beta/models/gemini-3.8-flash:generateContent";
    let one =
        |part: Value| json!({"contents":[{"role":"user","parts":[{"text":"read file"},part]}]});
    for (tag, caps) in [
        ("legacy", json!({"acp_admission_v1":true})),
        ("disabled", json!({"native_pdf_v1":false})),
        ("old-agy", json!({"supports_pdf":true})),
    ] {
        let mock = media_gateway(tag, caps);
        let (status, no_retry, body) = post(mock.app, path, one(resource.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{tag} {body}");
        assert!(
            no_retry && body.contains("unsupported_media_type") && body.contains("CRAGGemini"),
            "{tag} {body}"
        );
        assert!(mock.captured.lock().unwrap().is_empty());
        std::fs::remove_dir_all(mock.dir).unwrap();
    }
    let unsupported = media_gateway("unsupported-model", json!({"native_pdf_v1":true}));
    let (status, no_retry, body) = post(
        unsupported.app,
        "/v1beta/models/gemini-nano-banana-3:generateContent",
        one(resource.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        no_retry && body.contains("unsupported_media_type"),
        "{body}"
    );
    assert!(unsupported.captured.lock().unwrap().is_empty());
    std::fs::remove_dir_all(unsupported.dir).unwrap();
    let mock = media_gateway(
        "pdf",
        json!({"native_pdf_v1":true,"native_pdf_runtime_ready":true}),
    );
    *mock.reply.lock().unwrap() = r#"[{"text":"PDF reply"}]"#.to_owned();
    let raw = STANDARD.encode(pages);
    let gemini = json!({"contents":[
        {"role":"user","parts":[{"text":"Compare reports"},inline(&raw)]},
        {"role":"model","parts":[{"functionCall":{"name":"scan","id":"call_a","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"scan","id":"call_a","response":{"ok":true},
            "parts":[inline(&STANDARD.encode(scan))]}}]}
    ]});
    let chat = json!({"model":"gemini-3.8-flash","stream":true,"messages":[
        {"role":"user","content":[{"type":"text","text":"Compare reports"},
            {"type":"file","file":{"filename":"report.pdf","file_data":format!("data:application/pdf;base64,{raw}")}}]},
        {"role":"assistant","tool_calls":[{"type":"function","id":"call_a","function":{"name":"scan","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"call_a","content":[resource]}
    ]});
    for (idx, (route, payload)) in [(path, gemini), ("/v1/chat/completions", chat)]
        .into_iter()
        .enumerate()
    {
        let (status, _, body) = post(mock.app.clone(), route, payload).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("PDF reply"));
        assert_eq!(body.contains("data: "), idx == 1);
        let captured = mock.captured.lock().unwrap();
        assert_eq!(captured.len(), idx + 1);
        let request = &captured[idx]["body"];
        assert!(!request.to_string().contains("file:///"));
        let parts = request["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|turn| turn["parts"].as_array().unwrap())
            .collect::<Vec<_>>();
        let top = parts.iter().find_map(|p| p.get("inlineData")).unwrap();
        let tool = parts
            .iter()
            .find_map(|p| p.get("functionResponse"))
            .unwrap();
        for (data, original) in [
            (top, pages.as_slice()),
            (&tool["parts"][0]["inlineData"], scan.as_slice()),
        ] {
            assert_eq!(data["mimeType"], "application/pdf");
            let decoded = STANDARD.decode(data["data"].as_str().unwrap()).unwrap();
            assert_eq!(Sha256::digest(&decoded), Sha256::digest(original));
        }
        let logs = mock.log_sink.usage.lock().unwrap();
        let row = logs.last().unwrap();
        assert_eq!((row.input_tokens, row.output_tokens), (40, 6));
    }
    for payload in [
        inline("%%%"),
        inline(&STANDARD.encode(b"%PDF-1.7\n/Encrypt 3 0 R\n%%EOF")),
        json!({"type":"resource","resource":{"uri":"file:///test.pdf","mimeType":"application/pdf"}}),
        json!({"type":"resource_link","uri":"file:///test.pdf"}),
        json!({"fileData":{"mimeType":"application/pdf","fileUri":"file:///test.pdf"}}),
        json!({"fileData":{"mimeType":"application/pdf","fileUri":"https://example.org/test.pdf"}}),
    ] {
        let (status, no_retry, body) = post(mock.app.clone(), path, one(payload)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            no_retry && body.contains("unsupported_media_type"),
            "{body}"
        );
    }
    assert_eq!(mock.captured.lock().unwrap().len(), 2);
    std::fs::remove_dir_all(mock.dir).unwrap();
}

pub(crate) async fn audio_transcriptions_route_through_gemini_with_auth_scope_billing_and_guards_e2e()
 {
    let MediaGateway {
        app,
        captured,
        reply,
        log_sink,
        dir,
    } = media_gateway("audio-tx", json!({}));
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
        assert!(env.contains("gemini-3-flash"), "{env}");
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

    let _ = std::fs::remove_dir_all(&dir);
}
