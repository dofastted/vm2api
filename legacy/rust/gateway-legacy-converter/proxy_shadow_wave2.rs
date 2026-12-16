//! Inert archival snapshot of Wave-2 Shadow mode (`DataplaneMode::Shadow` / `handle_anthropic_shadow`)
//! retired from `crates/gateway/gateway-bin/src/proxy.rs` and
//! `crates/gateway/gateway-bin/tests/e2e_gateway_integration.rs`.
//!
//! NOT compiled — preserved for historical reference only.

// --- From crates/gateway/gateway-bin/src/proxy.rs ---

fn extract_api_key_token(headers: &http::HeaderMap) -> Option<String> {
    extract_api_key_token_with_uri(headers, None)
}

pub(crate) fn flatten_headers_lowercase(headers: &http::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    out
}

async fn handle_anthropic_shadow(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let (parts, body) = req.into_parts();
    let raw_bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "invalid_request_error", "message": format!("failed to read body: {e}") } })),
            )
                .into_response();
        }
    };

    if let Some(dp) = state.dataplane.clone() {
        let headers = parts.headers.clone();
        let bytes_clone = raw_bytes.clone();
        tokio::spawn(async move {
            let routing = dp.fleet_store.routing();
            let shadow_tail_text = gateway_proto::wire::anthropic::AnthropicWireParser
                .extract_facts(&bytes_clone, &headers)
                .map(|f| f.tail_text_8kb)
                .unwrap_or_default();
            let inbound = match parse_anthropic_inbound(bytes_clone) {
                Ok(parsed) => parsed,
                Err(e) => {
                    debug!(error = %e, "shadow dataplane inbound parse failed");
                    return;
                }
            };
            let gate = evaluate_inbound_gates(&headers, &inbound, &routing.raw, false);
            let (gate_label, strict_passthrough, device_id, is_official_cc) = match &gate {
                InboundGateOutcome::BlockedClient(m) => (m.id, false, None, false),
                InboundGateOutcome::ClaudeDesktopProbe => ("desktop_probe", false, None, false),
                InboundGateOutcome::ClaudeCodeOnlyRejected { .. } => {
                    ("claude_code_only_rejected", false, None, false)
                }
                InboundGateOutcome::Allowed {
                    verdict,
                    strict_passthrough,
                    ..
                } => (
                    "allowed",
                    *strict_passthrough,
                    extract_device_id(&headers, verdict.user_id.as_ref()),
                    verdict.official,
                ),
            };
            let raw_sse = evaluate_raw_sse_gate(&RawSseGateInput {
                stream: inbound.stream,
                strict_passthrough,
                ..RawSseGateInput::default()
            });
            let auth_rec = match extract_api_key_token(&headers) {
                Some(raw) => dp
                    .auth_store
                    .authenticate_api_key(&raw)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let pre_dispatch_label = if let Some(ref api_key) = auth_rec {
                let requested_pool_hdr = headers
                    .get("x-vm2api-pool")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let resolved_pool_id = api_key
                    .resolve_requested_pool_id(requested_pool_hdr)
                    .unwrap_or_else(|| CompactString::const_new("__virtual_claude__"));
                let pool_jev_profile = dp
                    .engine
                    .config_snapshot()
                    .get_pool(resolved_pool_id.as_str())
                    .map(|p| p.jev_profile);
                let input = PreDispatchInput {
                    request_id: CompactString::const_new("shadow"),
                    protocol: CompactString::const_new("anthropic.messages"),
                    model: inbound.model.clone(),
                    api_key,
                    resolved_pool_id: Some(resolved_pool_id),
                    pool_jev_profile,
                    session_id: if inbound.session_id.is_empty() {
                        None
                    } else {
                        Some(inbound.session_id.clone())
                    },
                    device_id,
                    client_ip: extract_client_ip(&headers),
                    headers: flatten_headers_lowercase(&headers),
                    messages_tail_text: shadow_tail_text,
                    refusal_text: gateway_risk::refusal_user_text(&inbound.body_json),
                    is_auto_mode_classifier:
                        gateway_proto::inbound::is_verified_auto_mode_classifier(
                            &inbound.body_json,
                            is_official_cc,
                        ),
                };
                match dp.pre_dispatch.evaluate(&input).await {
                    Ok(PreDispatchDecision::Allow) => "allow",
                    Ok(PreDispatchDecision::Downgrade { .. }) => "downgrade",
                    Ok(PreDispatchDecision::Block { .. }) => "block",
                    Err(_) => "error",
                }
            } else {
                "skipped_unauth"
            };
            debug!(
                model = %inbound.model,
                auth_ok = auth_rec.is_some(),
                inbound_gate = gate_label,
                raw_sse_eligible = raw_sse.eligible,
                pre_dispatch = pre_dispatch_label,
                "shadow dataplane parity evaluation"
            );
        });
    }

    let rebuilt = Request::from_parts(parts, Body::from(raw_bytes));
    proxy_http_streaming(state, rebuilt, inflight).await
}

// --- From crates/gateway/gateway-bin/tests/e2e_gateway_integration.rs ---

#[cfg(unix)]
#[tokio::test]
async fn shadow_mode_runs_parity_and_forwards_streaming_response_to_node() {
    let Some(pg) = TestPg::open("shadow_mode").await else {
        return;
    };
    let tmp = TempDir::new("shadow-mode");
    let data_dir = tmp.path.join("data");
    let config_dir = tmp.path.join("config");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("routing.json"),
        r#"{"claude_code_only":false,"compatibility":{"blocked_clients":{"openclaw":true}}}"#,
    )
    .unwrap();

    let mock_node = Router::new().route(
        "/v1/messages",
        post(|body: Bytes| async move {
            let echoed = String::from_utf8_lossy(&body).into_owned();
            let chunks = vec![Ok::<Bytes, Infallible>(Bytes::from(format!(
                "event: node_shadow_ok\ndata: {echoed}\n\n"
            )))];
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                )],
                Body::from_stream(stream::iter(chunks)),
            )
        }),
    );
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = node_listener.local_addr().unwrap();
    let node_task = tokio::spawn(async move {
        let _ = axum::serve(node_listener, mock_node).await;
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let raw_key = "sk-e2e-shadow-key";
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: data_dir.clone(),
        routing_file: config_dir.join("routing.json"),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        dataplane_mode: DataplaneMode::Shadow,
        manage_node: false,
        ..Default::default()
    };
    seed_e2e_pg(&pg.pool, raw_key, "http://127.0.0.1:1").await;
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();

    let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
    let state = GatewayHttpState::new(
        Arc::clone(&handover),
        DataplaneMode::Shadow,
        node_addr.to_string(),
        Some(wired.dataplane.clone()),
    );
    let app = build_gateway_router(state);

    let payload = r#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"shadow check"}]}"#;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", raw_key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains("node_shadow_ok"));
    assert!(text.contains(payload));
    assert_eq!(handover.in_flight_count(), 0);

    // Let background shadow task finish cleanly
    tokio::time::sleep(Duration::from_millis(50)).await;
    wired.stop_background_jobs();
    node_task.abort();
    drop(wired);
    pg.cleanup().await;
}
