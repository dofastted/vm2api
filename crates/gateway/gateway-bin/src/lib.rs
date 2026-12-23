pub mod cache_bridge;
pub mod cli_ops;
pub mod cluster_ready;
pub mod codex_cooldown_revalidation;
pub mod codex_supervisor;
pub mod config;
pub mod control_plane;
pub mod cp_routes;
pub mod cp_wire;
pub mod decompress;
pub mod events;
mod execution;
pub mod extensions;
pub mod foreign_load;
pub mod google_ai_plan_routes;
pub mod handover;
pub mod image_transport;
mod native_redaction;
pub mod node_supervisor;
pub mod p2_routes;
pub mod proxy;
pub mod route_manifest;
pub mod scheduler_host;
pub mod telemetry;
pub mod wiring;

pub use cache_bridge::*;
pub use codex_cooldown_revalidation::*;
pub use codex_supervisor::*;
pub use config::*;
pub use control_plane::*;
pub use decompress::*;
pub use google_ai_plan_routes::*;
pub use handover::*;
pub use node_supervisor::*;
pub use p2_routes::*;
pub use proxy::*;
pub use route_manifest::{OwnerConfig, RouteClass, RouteManifest, RouteOwnership};
pub use scheduler_host::*;
pub use telemetry::*;
pub use wiring::*;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use bytes::Bytes;
    use compact_str::CompactString;
    use futures_util::stream;
    use gateway_store::{ApiKeyAuthRecord, CacheInvalidator};
    use http_body_util::BodyExt;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_daemon::router::CacheInvalidationSink;
    use serde_json::{Value, json};

    /// The gateway adds four internal endpoints to the scheduler's (Node reaches two of them over the
    /// scheduler socket); contracts/scheduler-ipc.json is the shared list. The scheduler's own 18 are
    /// proven against its real router in scheduler-daemon/tests/ipc_contract.rs.
    #[test]
    fn gateway_internal_endpoints_match_the_ipc_manifest() {
        use std::collections::BTreeSet;
        let contract: Value =
            serde_json::from_str(include_str!("../../../../contracts/scheduler-ipc.json")).unwrap();
        let declared: BTreeSet<String> = contract["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| {
                e["served_on"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s == "scheduler_uds_embedded" || s == "gateway_http")
            })
            .map(|e| e["path"].as_str().unwrap().to_owned())
            .collect();
        let mut found = BTreeSet::new();
        for src in [include_str!("scheduler_host.rs"), include_str!("proxy.rs")] {
            let production = src.split("\n#[cfg(test)]").next().unwrap();
            for line in production.lines() {
                let t = line.trim_start();
                if t.starts_with("//") {
                    continue;
                }
                let mut rest = t;
                while let Some(i) = rest.find("\"/internal/v1/") {
                    let tail = &rest[i + 1..];
                    let end = tail.find('"').unwrap();
                    found.insert(tail[..end].to_owned());
                    rest = &tail[end..];
                }
            }
        }
        assert_eq!(
            found, declared,
            "gateway route literals vs contracts/scheduler-ipc.json"
        );
    }
    use std::convert::Infallible;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    struct CountingInvalidator(AtomicUsize);

    impl CacheInvalidator for CountingInvalidator {
        fn invalidate_prefixes(&self, prefixes: &[String], _reason: Option<&str>) -> usize {
            self.0.fetch_add(prefixes.len(), Ordering::SeqCst);
            prefixes.len()
        }
    }

    #[test]
    fn dataplane_mode_defaults_to_off_safely() {
        assert_eq!(DataplaneMode::parse_env(None), DataplaneMode::Off);
        assert_eq!(
            DataplaneMode::parse_env(Some("unknown")),
            DataplaneMode::Off
        );
        assert_eq!(DataplaneMode::parse_env(Some("shadow")), DataplaneMode::Off);
        assert_eq!(
            DataplaneMode::parse_env(Some("ANTHROPIC")),
            DataplaneMode::Anthropic
        );
    }

    #[test]
    fn telemetry_paths_match_node_parity() {
        assert!(is_telemetry_path("/api/event_logging/batch"));
        assert!(is_telemetry_path("/api/eval/sdk-123"));
        assert!(is_telemetry_path("/api/claude_code/metrics"));
        assert!(is_telemetry_path(
            "/api/claude_code/organizations/metrics_enabled"
        ));
        assert!(!is_telemetry_path("/v1/messages"));
        assert!(!is_telemetry_path("/api/panel/overview"));

        assert_eq!(
            telemetry_intercept_response("/api/claude_code/organizations/metrics_enabled"),
            json!({ "metrics_logging_enabled": true })
        );
        assert_eq!(
            telemetry_intercept_response("/api/event_logging/batch"),
            json!({})
        );
    }

    #[test]
    fn handover_health_payload_matches_bg_deploy_contract() {
        let coord = HandoverCoordinator::new(GatewayRole::Leader, None);
        let leader_json = serde_json::to_string(&coord.health_payload()).unwrap();
        assert!(!leader_json.contains("\"role\""));
        assert!(leader_json.contains("\"ok\":true"));

        coord.set_role(GatewayRole::Standby);
        let standby_json = serde_json::to_string(&coord.health_payload()).unwrap();
        assert!(standby_json.contains("\"role\":\"standby\""));

        coord.set_role(GatewayRole::Draining);
        let draining_json = serde_json::to_string(&coord.health_payload()).unwrap();
        assert!(draining_json.contains("\"role\":\"draining\""));

        coord.set_shutting_down(true);
        let shutting_json = serde_json::to_string(&coord.health_payload()).unwrap();
        assert!(shutting_json.contains("\"status\":\"shutting_down\""));

        assert_eq!(
            HandoverCoordinator::format_event("handover-released", true),
            r#"{"event":"handover-released","ok":true}"#
        );
    }

    #[test]
    fn store_cache_bridge_forwards_to_invalidator() {
        let inv = Arc::new(CountingInvalidator(AtomicUsize::new(0)));
        let sink = StoreCacheInvalidationSink::new(inv.clone());
        let prefixes = vec!["apikey:".to_owned(), "entity:".to_owned()];
        assert_eq!(sink.invalidate_prefixes(&prefixes, Some("restore")), 2);
        assert_eq!(inv.0.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn gateway_healthz_telemetry_and_streaming_http_proxy_work_end_to_end() {
        // Start a mock hosted Node HTTP/SSE backend
        let mock_node = Router::new()
            .route(
                "/api/panel/ping",
                get(|| async { Json(json!({ "from": "node", "ok": true })) }),
            )
            .route(
                "/v1/messages",
                post(|headers: HeaderMap, body: Bytes| async move {
                    let key = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let echoed = String::from_utf8_lossy(&body).into_owned();
                    let chunks = vec![
                        Ok::<Bytes, Infallible>(Bytes::from(format!(
                            "event: ping\ndata: {{\"key\":\"{key}\"}}\n\n"
                        ))),
                        Ok::<Bytes, Infallible>(Bytes::from(format!(
                            "event: echo\ndata: {echoed}\n\n"
                        ))),
                    ];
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let node_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_node).await;
        });

        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let state = GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Off,
            node_addr.to_string(),
            None,
        );
        let app = build_gateway_router(state);

        // 1. /healthz leader + HEAD
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["ok"], true);
        assert!(body.get("role").is_none());

        // 2. Telemetry path short-circuit (never hits mock Node)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/claude_code/organizations/metrics_enabled")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["metrics_logging_enabled"], true);

        // 3. Unmatched panel route proxies transparently to Node
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/panel/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["from"], "node");

        // 4. mode=off POST /v1/messages streams SSE back transparently
        let raw_payload = r#"{"model":"claude-sonnet-4-6","stream":true}"#;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header("x-api-key", "sk-test-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(raw_payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sse_text = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(sse_text.contains("sk-test-123"));
        assert!(sse_text.contains(raw_payload));

        // 5. Standby mode returns role=standby on /healthz and 429/503 on traffic
        handover.set_role(GatewayRole::Standby);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["role"], "standby");

        let blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/panel/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);

        server_task.abort();
    }

    #[tokio::test]
    async fn gateway_websocket_upgrade_proxy_tunnels_bidirectionally() {
        // Minimal raw TCP mock WebSocket upgrade echo server
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = ws_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy==\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                let mut frame = [0u8; 64];
                if let Ok(n) = sock.read(&mut frame).await {
                    let _ = sock.write_all(&frame[..n]).await;
                }
            }
        });

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let state = GatewayHttpState::new(handover, DataplaneMode::Off, ws_addr.to_string(), None);
        let app = build_gateway_router(state);
        let gw_task = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, app).await;
        });

        let mut client = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
        let handshake = "GET /api/panel/ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        client.write_all(handshake.as_bytes()).await.unwrap();

        let mut resp_buf = vec![0u8; 512];
        let n = client.read(&mut resp_buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(resp_str.starts_with("HTTP/1.1 101"), "got: {resp_str}");

        client.write_all(b"ping-ws-tunnel").await.unwrap();
        let mut echo = [0u8; 14];
        client.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"ping-ws-tunnel");

        gw_task.abort();
        ws_task.abort();
    }

    #[tokio::test]
    async fn gateway_http_proxy_preserves_client_host_header() {
        let seen_host = Arc::new(tokio::sync::Mutex::new(None::<String>));
        let seen_host_clone = Arc::clone(&seen_host);
        let upstream_app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let seen = Arc::clone(&seen_host_clone);
            async move {
                let host = req
                    .headers()
                    .get(http::header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *seen.lock().await = host;
                (StatusCode::OK, "ok")
            }
        });
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_task = tokio::spawn(async move {
            let _ = axum::serve(up_listener, upstream_app).await;
        });

        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let state = GatewayHttpState::new(handover, DataplaneMode::Off, up_addr.to_string(), None);
        let app = build_gateway_router(state);
        let gw_task = tokio::spawn(async move {
            let _ = axum::serve(gw_listener, app).await;
        });

        let mut client = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
        let raw_req = "POST /api/panel/crag-subscription/redeem HTTP/1.1\r\nHost: panel.example.com:8787\r\nOrigin: http://panel.example.com:8787\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}";
        client.write_all(raw_req.as_bytes()).await.unwrap();

        let mut resp_buf = Vec::new();
        client.read_to_end(&mut resp_buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf);
        assert!(resp_str.starts_with("HTTP/1.1 200"), "got: {resp_str}");
        assert_eq!(
            seen_host.lock().await.as_deref(),
            Some("panel.example.com:8787"),
            "proxied panel requests must preserve client Host header for sameOriginPost checks"
        );

        gw_task.abort();
        up_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_scheduler_uds_serves_health_and_cache_invalidate() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-gw-uds-test-{}-{}",
            std::process::id(),
            CompactString::const_new("a")
        ));
        let sock = tmp.join("scheduler.sock");
        let token_file = tmp.join("scheduler.token");
        let cap_file = tmp.join("scheduler.cap.json");
        let token = "tok_gw_embedded_123".to_owned();

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let inv = Arc::new(CountingInvalidator(AtomicUsize::new(0)));
        let sink: Arc<dyn CacheInvalidationSink> =
            Arc::new(StoreCacheInvalidationSink::new(inv.clone()));

        let host = start_embedded_scheduler_uds(
            Arc::clone(&engine),
            sock.clone(),
            Some(token_file.clone()),
            Some(cap_file.clone()),
            token.clone(),
            Some(sink),
            5_000,
        )
        .await
        .expect("embedded scheduler UDS should start");

        assert!(token_file.exists());
        assert!(cap_file.exists());

        // Send POST /internal/v1/cache/invalidate over real UnixStream
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .method(Method::POST)
            .uri("/internal/v1/cache/invalidate")
            .header("host", "localhost")
            .header("x-kin-internal-token", &token)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"prefixes":["apikey:","risk:"],"reason":"test"}"#,
            ))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["invalidated"], 2);
        assert_eq!(inv.0.load(Ordering::SeqCst), 2);

        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_origin_pool_id_enforces_allowed_pool_whitelist() {
        let bound_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_bound"),
            role: CompactString::const_new("user"),
            allowed_pool_ids: vec![
                CompactString::const_new("pool_a"),
                CompactString::const_new("pool_b"),
            ],
            ..Default::default()
        };

        // Allowed header override is accepted
        let mut h_ok = HeaderMap::new();
        h_ok.insert("x-vm2api-pool", HeaderValue::from_static("pool_b"));
        assert_eq!(resolve_origin_pool_id(&h_ok, &bound_key).as_str(), "pool_b");

        // Spoofed/unauthorized pool header is rejected in favor of key's bound default pool
        let mut h_spoof = HeaderMap::new();
        h_spoof.insert("x-vm2api-pool", HeaderValue::from_static("pool_evil"));
        assert_eq!(
            resolve_origin_pool_id(&h_spoof, &bound_key).as_str(),
            "pool_a"
        );

        // Unbound managed key MUST ignore spoofed `x-vm2api-pool` and fall back to `__virtual_claude__`
        let unbound_managed = ApiKeyAuthRecord {
            id: CompactString::const_new("ak_unbound"),
            role: CompactString::const_new("admin"),
            ..Default::default()
        };
        assert_eq!(
            resolve_origin_pool_id(&h_spoof, &unbound_managed).as_str(),
            "__virtual_claude__"
        );

        // Master session adopts header or falls back to `__virtual_claude__`
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        };
        assert_eq!(
            resolve_origin_pool_id(&h_spoof, &master_key).as_str(),
            "pool_evil"
        );
        assert_eq!(
            resolve_origin_pool_id(&HeaderMap::new(), &master_key).as_str(),
            "__virtual_claude__"
        );
    }

    #[tokio::test]
    async fn inflight_drain_waits_for_active_requests() {
        let coord = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let guard = coord.track_request();
        assert_eq!(coord.in_flight_count(), 1);

        let coord_clone = Arc::clone(&coord);
        let drain_task = tokio::spawn(async move {
            coord_clone
                .wait_inflight_drain(Duration::from_secs(2))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(guard);
        assert!(drain_task.await.unwrap());
        assert_eq!(coord.in_flight_count(), 0);
    }

    #[test]
    fn worker_threads_resolution_defaults_to_host_cores_and_clamps() {
        assert_eq!(resolve_worker_threads_from_raw(None, 16), 16);
        assert_eq!(resolve_worker_threads_from_raw(Some("  "), 12), 12);
        assert_eq!(resolve_worker_threads_from_raw(Some("8"), 16), 8);
        assert_eq!(resolve_worker_threads_from_raw(Some("0"), 16), 16);
        assert_eq!(resolve_worker_threads_from_raw(Some("abc"), 16), 16);
        assert_eq!(
            resolve_worker_threads_from_raw(Some("9999"), 16),
            MAX_WORKER_THREADS
        );
        assert_eq!(resolve_worker_threads_from_raw(None, 0), MIN_WORKER_THREADS);
    }

    #[test]
    fn path_override_blank_or_absent_falls_back_to_the_default() {
        let default = || PathBuf::from("/opt/vm2api/legacy/node/src/server.mjs");
        assert_eq!(
            resolve_path_override_from_raw(None, default),
            PathBuf::from("/opt/vm2api/legacy/node/src/server.mjs")
        );
        assert_eq!(
            resolve_path_override_from_raw(Some(""), default),
            PathBuf::from("/opt/vm2api/legacy/node/src/server.mjs")
        );
        assert_eq!(
            resolve_path_override_from_raw(Some("   "), default),
            PathBuf::from("/opt/vm2api/legacy/node/src/server.mjs")
        );
    }

    #[test]
    fn path_override_non_blank_wins_verbatim_and_skips_the_default() {
        let unused =
            || -> PathBuf { panic!("default must not be evaluated when an override is set") };
        assert_eq!(
            resolve_path_override_from_raw(Some("/srv/node/server.mjs"), unused),
            PathBuf::from("/srv/node/server.mjs")
        );
    }

    #[tokio::test]
    async fn internal_gateway_stats_enforces_token_and_reports_runtime_fields() {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let collector = GatewayStatsCollector {
            engine: Arc::clone(&engine),
            handover: Arc::clone(&handover),
            store: None,
            dataplane_mode: DataplaneMode::Anthropic,
            worker_threads: 8,
            background_tasks: Arc::new(vec!["billing_flusher", "pg_notify_listener"]),
        };
        let state = GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Anthropic,
            "127.0.0.1:8788",
            None,
        )
        .with_internal_stats("tok_stats_secret", collector);
        let app = build_gateway_router(state);

        // Missing token -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/internal/v1/gateway/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Wrong token -> 401
        let wrong = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/internal/v1/gateway/stats")
                    .header("x-kin-internal-token", "wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        // Valid token with active inflight stream and Standby role -> 200
        let _inflight_guard = handover.track_request();
        handover.set_role(GatewayRole::Standby);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/internal/v1/gateway/stats")
                    .header("x-kin-internal-token", "tok_stats_secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["role"], "standby");
        assert_eq!(body["dataplane_mode"], "anthropic");
        assert_eq!(body["worker_threads"], 8);
        assert_eq!(body["inflight_streams"], 1);
        assert_eq!(body["active_leases"], 0);
        assert_eq!(body["db_driver"], "postgres");
        assert_eq!(body["redis_connected"], false);
        assert_eq!(body["log_queue_depth"], 0);
        assert_eq!(body["billing_pending"], 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_scheduler_uds_serves_gateway_stats_with_token() {
        let tmp =
            std::env::temp_dir().join(format!("kin-gw-uds-stats-test-{}", std::process::id()));
        let sock = tmp.join("scheduler.sock");
        let token = "tok_uds_stats_456".to_owned();

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let collector = GatewayStatsCollector {
            engine: Arc::clone(&engine),
            handover: Arc::clone(&handover),
            store: None,
            dataplane_mode: DataplaneMode::Anthropic,
            worker_threads: 4,
            background_tasks: Arc::new(vec!["billing_flusher"]),
        };

        let host = start_embedded_scheduler_uds_with_stats(
            Arc::clone(&engine),
            sock.clone(),
            None,
            None,
            token.clone(),
            None,
            Some(collector),
            5_000,
        )
        .await
        .expect("embedded scheduler UDS with stats should start");

        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = http::Request::builder()
            .method(Method::GET)
            .uri("/internal/v1/gateway/stats")
            .header("host", "localhost")
            .header("x-kin-internal-token", &token)
            .body(Body::empty())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["worker_threads"], 4);
        assert_eq!(body["active_leases"], 0);
        assert_eq!(body["inflight_streams"], 0);
        assert_eq!(body["db_driver"], "postgres");

        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn wired_runtime_spawns_and_stops_background_tasks_cleanly() {
        let tmp = std::env::temp_dir().join(format!("kin-gw-wired-rt-test-{}", std::process::id()));
        let data_dir = tmp.join("data");
        let _ = std::fs::create_dir_all(&data_dir);
        let db_url = std::env::var("TEST_PG_URL")
            .or_else(|_| std::env::var("VM2API_TEST_PG_URL"))
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "postgresql://vm2api:test@127.0.0.1:1/vm2api".to_owned());
        let cfg = GatewayConfig {
            project_root: tmp.clone(),
            data_dir,
            routing_file: tmp.join("config").join("routing.json"),
            db_driver: gateway_store::DbBackend::Postgres,
            database_url: Some(db_url),
            pg_connect_timeout_ms: 1_000,
            redis_url: None,
            redis_state_url: None,
            ..GatewayConfig::default()
        };

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut runtime = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
            .await
            .expect("postgres WiredGatewayRuntime should open");

        let names = runtime.background_task_names();
        assert!(names.contains(&"billing_flusher"));
        assert!(names.contains(&"log_sink_flusher"));
        assert!(names.contains(&"risk_snapshot_refresher"));
        assert!(names.contains(&"runtime_view_watcher"));
        assert!(names.contains(&"pg_notify_listener"));

        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let collector = GatewayStatsCollector {
            engine: Arc::clone(&engine),
            handover,
            store: Some(Arc::clone(&runtime.store)),
            dataplane_mode: DataplaneMode::Anthropic,
            worker_threads: cfg.worker_threads,
            background_tasks: Arc::new(names),
        };
        let snap = collector.snapshot();
        assert_eq!(snap.db_driver, gateway_store::DbBackend::Postgres);
        assert!(!snap.redis_configured);
        assert!(!snap.redis_connected);
        assert!(!snap.redis_state_configured);
        assert!(!snap.redis_state_separate);
        assert_eq!(snap.billing_pending, 0);

        runtime
            .stop_background_jobs_graceful(Duration::from_secs(2))
            .await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn internal_spec_reload_http_and_uds_reload_registry_and_fanout_to_crag_slot() {
        use gateway_proto::{EMBEDDED_CLAUDE_CODE_SPEC_JSON, SpecRegistry, SpecSourceTier};
        use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier};
        use gateway_store::{
            ApiEndpointRecord, FleetSnapshotStore, RoutingSnapshot, StoreError, VmRuntimeRecord,
        };
        use gateway_upstream::{CragUdsClient, HEADER_KIN_INTERNAL_TOKEN};
        use http_body_util::StreamBody;
        use hyper::body::{Frame, Incoming};
        use hyper::server::conn::http1 as hyper_http1;
        use hyper::service::service_fn;
        use std::collections::HashMap;
        use std::path::{Path, PathBuf};
        use std::sync::Mutex;
        use tokio::net::UnixListener;

        struct AllowAllLicense;
        impl CragLicenseVerifier for AllowAllLicense {
            fn check_slot(
                &self,
                _project_root: &Path,
                _vm: &VmRuntimeRecord,
                _now_sec: i64,
            ) -> CragLicenseVerdict {
                CragLicenseVerdict::Allowed
            }
        }

        struct TestFleet {
            vm: Arc<VmRuntimeRecord>,
            tokens: HashMap<PathBuf, Arc<str>>,
        }
        impl FleetSnapshotStore for TestFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                (self.vm.vm_id.as_str() == vm_id).then(|| Arc::clone(&self.vm))
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![Arc::clone(&self.vm)]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
                self.tokens
                    .get(path)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound("missing token".to_owned()))
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "kin-gw-spec-reload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let override_path = data_dir.join("claude-code-spec.override.json");
        let crag_sock = tmp.join("crag-slot.sock");
        let sched_sock = tmp.join("scheduler.sock");

        // Start mock CRAG UDS listener enforcing `x-kin-internal-token` on `POST /internal/v1/spec/reload`.
        let crag_listener = UnixListener::bind(&crag_sock).unwrap();
        let crag_seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        // 0 = normal load from path, 1 = mismatch hash/rev, 2 = empty hash/rev
        let mock_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let srv_seen = Arc::clone(&crag_seen);
        let srv_mode = Arc::clone(&mock_mode);
        let crag_task = tokio::spawn(async move {
            while let Ok((stream, _)) = crag_listener.accept().await {
                let store = Arc::clone(&srv_seen);
                let mode = Arc::clone(&srv_mode);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: http::Request<Incoming>| {
                        let store = Arc::clone(&store);
                        let mode = Arc::clone(&mode);
                        async move {
                            let tok = req
                                .headers()
                                .get(HEADER_KIN_INTERNAL_TOKEN)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                            store.lock().unwrap().push((tok, body.clone()));
                            let (rev, sha, ver) = match mode
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                1 => (
                                    "2026-12-06.00".to_owned(),
                                    "deadbeef".to_owned(),
                                    "2.1.337".to_owned(),
                                ),
                                2 => (String::new(), String::new(), "2.1.337".to_owned()),
                                _ => {
                                    if let Some(spec_path) =
                                        body.get("path").and_then(Value::as_str)
                                    {
                                        match gateway_proto::spec::ClaudeCodeSpec::load_from_path(
                                            std::path::Path::new(spec_path),
                                        ) {
                                            Ok(s) => (s.spec_revision, s.sha256, s.claude_version),
                                            Err(_) => (
                                                "invalid".to_owned(),
                                                "invalid".to_owned(),
                                                "0".to_owned(),
                                            ),
                                        }
                                    } else {
                                        (
                                            "embedded".to_owned(),
                                            "embedded".to_owned(),
                                            "2.1.337".to_owned(),
                                        )
                                    }
                                }
                            };
                            let resp_bytes = serde_json::to_vec(&json!({
                                "ok": true,
                                "reloaded": true,
                                "protocol_spec_version": ver,
                                "protocol_spec_sha256": sha,
                                "spec_revision": rev,
                                "source": "file:override"
                            }))
                            .unwrap();
                            Ok::<_, Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(StreamBody::new(futures_util::stream::iter(vec![Ok::<
                                        _,
                                        Infallible,
                                    >(
                                        Frame::data(Bytes::from(resp_bytes)),
                                    )])))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        // Write override spec file with custom revision
        let mut raw_spec: Value = serde_json::from_str(EMBEDDED_CLAUDE_CODE_SPEC_JSON).unwrap();
        raw_spec["spec_revision"] = json!("2026-12-06.77");
        std::fs::write(
            &override_path,
            serde_json::to_string_pretty(&raw_spec).unwrap(),
        )
        .unwrap();

        let token_file = tmp.join("crag.token");
        let mut tokens = HashMap::new();
        tokens.insert(token_file.clone(), Arc::from("crag-slot-secret-tok"));
        let vm = Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-crag-1"),
            node_key: CompactString::const_new("claude_vm:vm-crag-1"),
            dataplane: CompactString::const_new("crag"),
            kernel_socket: Some(crag_sock.clone()),
            worker_token_file: Some(token_file),
            ..Default::default()
        });
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(TestFleet { vm, tokens });
        let crag_client = Arc::new(CragUdsClient::new(
            tmp.clone(),
            Arc::clone(&fleet),
            Arc::new(AllowAllLicense),
        ));
        let registry = Arc::new(SpecRegistry::with_tier_paths(
            Some(override_path.clone()),
            None,
        ));
        let coord = SpecReloadCoordinator::new(
            Arc::clone(&registry),
            Some(Arc::clone(&fleet)),
            Some(Arc::clone(&crag_client)),
        )
        .with_sync_global(false);

        // Verify `resolve_effective_crag_spec_path` propagates file-backed path.
        let cfg = GatewayConfig::default();
        assert_eq!(
            resolve_effective_crag_spec_path(&cfg, Some(&registry)),
            Some(override_path.clone())
        );

        let token = "gw_reload_secret_999".to_owned();
        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let http_state = GatewayHttpState::new(
            Arc::clone(&handover),
            DataplaneMode::Off,
            "127.0.0.1:8788",
            None,
        )
        .with_spec_reload(token.clone(), coord.clone());
        let app = build_gateway_router(http_state);

        // 1. Unauthorized POST -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/internal/v1/spec/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. GET -> 405
        let wrong_method = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/internal/v1/spec/reload")
                    .header("x-kin-internal-token", &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);

        // 3. Invalid path traversal -> 400
        let bad_body = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/internal/v1/spec/reload")
                    .header("x-kin-internal-token", &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"/etc/../etc/passwd"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_body.status(), StatusCode::BAD_REQUEST);

        // 4. Valid HTTP POST /internal/v1/spec/reload -> 200 + CRAG UDS fanout with internal token!
        raw_spec["spec_revision"] = json!("2026-12-06.88");
        std::fs::write(
            &override_path,
            serde_json::to_string_pretty(&raw_spec).unwrap(),
        )
        .unwrap();
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/internal/v1/spec/reload")
                    .header("x-kin-internal-token", &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_json: Value =
            serde_json::from_slice(&ok_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(ok_json["ok"], true);
        assert_eq!(ok_json["reloaded"], true);
        assert_eq!(ok_json["spec_revision"], "2026-12-06.88");
        assert_eq!(
            ok_json["source_tier"],
            SpecSourceTier::ManualOverride.as_str()
        );
        assert_eq!(ok_json["crag_slots"]["attempted"], 1);
        assert_eq!(ok_json["crag_slots"]["reloaded"], 1);
        assert_eq!(registry.spec().spec_revision, "2026-12-06.88");

        // 5. Embedded scheduler UDS also exposes POST /internal/v1/spec/reload with token guard.
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let sched_host = start_embedded_scheduler_uds_with_services(
            engine,
            sched_sock.clone(),
            None,
            None,
            token.clone(),
            None,
            None,
            Some(coord),
            5_000,
        )
        .await
        .expect("embedded scheduler UDS with spec reload should start");

        raw_spec["spec_revision"] = json!("2026-12-06.99");
        std::fs::write(
            &override_path,
            serde_json::to_string_pretty(&raw_spec).unwrap(),
        )
        .unwrap();

        let stream = tokio::net::UnixStream::connect(&sched_sock).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let uds_req = http::Request::builder()
            .method(Method::POST)
            .uri("/internal/v1/spec/reload")
            .header("host", "localhost")
            .header("x-kin-internal-token", &token)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let uds_resp = sender.send_request(uds_req).await.unwrap();
        assert_eq!(uds_resp.status(), StatusCode::OK);
        let uds_json: Value =
            serde_json::from_slice(&uds_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(uds_json["ok"], true);
        assert_eq!(uds_json["reloaded"], true);
        assert_eq!(uds_json["spec_revision"], "2026-12-06.99");
        assert_eq!(uds_json["crag_slots"]["reloaded"], 1);

        // 6. Slot revision/sha256 mismatch AND empty revision/sha256 MUST fail closed (`ok: false, reloaded: false`)!
        for bad_mode in [1u8, 2u8] {
            mock_mode.store(bad_mode, std::sync::atomic::Ordering::SeqCst);
            let mismatch_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/internal/v1/spec/reload")
                        .header("x-kin-internal-token", &token)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(mismatch_resp.status(), StatusCode::OK);
            let mismatch_json: Value = serde_json::from_slice(
                &mismatch_resp
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes(),
            )
            .unwrap();
            assert_eq!(mismatch_json["ok"], false);
            assert_eq!(mismatch_json["reloaded"], false);
            assert_eq!(mismatch_json["crag_slots"]["reloaded"], 0);
            assert_eq!(
                mismatch_json["crag_slots"]["failed"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        mock_mode.store(0, std::sync::atomic::Ordering::SeqCst);

        // 7. Explicit missing override path MUST fail closed (`ok: false, reloaded: false`)
        //    and keep active spec intact (`2026-12-06.99`).
        let missing_path = tmp.join("missing-spec.json");
        let missing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/internal/v1/spec/reload")
                    .header("x-kin-internal-token", &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "path": missing_path.to_string_lossy().as_ref()
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::OK);
        let missing_json: Value =
            serde_json::from_slice(&missing_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(missing_json["ok"], false);
        assert_eq!(missing_json["reloaded"], false);
        assert_eq!(registry.spec().spec_revision, "2026-12-06.99");

        {
            let crag_hits = crag_seen.lock().unwrap();
            assert_eq!(crag_hits.len(), 4);
            assert_eq!(crag_hits[0].0, "crag-slot-secret-tok");
            assert_eq!(
                crag_hits[0].1["path"],
                override_path.to_string_lossy().as_ref()
            );
        }

        sched_host.shutdown().await;
        crag_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn inbound_body_limit_follows_web_routing_failover_max_request_mib_and_env_ceiling() {
        const MIB: usize = 1024 * 1024;
        assert_eq!(parse_max_body_env(None), 128 * MIB);
        assert_eq!(parse_max_body_env(Some("0")), 128 * MIB);
        assert_eq!(parse_max_body_env(Some("104857600")), 104_857_600);

        // Absent/invalid falls back to 32 MiB (matches Node `DEFAULT_MAX_REQUEST_BYTES`).
        assert_eq!(
            resolve_inbound_body_limit_bytes(&json!({}), 128 * MIB),
            32 * MIB
        );
        assert_eq!(
            resolve_inbound_body_limit_bytes(
                &json!({ "failover": { "max_request_mib": 0 } }),
                128 * MIB
            ),
            32 * MIB
        );
        // Valid Web panel values override the old hardcoded 64 MiB and clamp to 8..=128 MiB.
        assert_eq!(
            resolve_inbound_body_limit_bytes(
                &json!({ "failover": { "max_request_mib": 96 } }),
                128 * MIB
            ),
            96 * MIB
        );
        assert_eq!(
            resolve_inbound_body_limit_bytes(
                &json!({ "failover": { "max_request_mib": 2 } }),
                128 * MIB
            ),
            8 * MIB
        );
        assert_eq!(
            resolve_inbound_body_limit_bytes(
                &json!({ "failover": { "max_request_mib": 256 } }),
                128 * MIB
            ),
            128 * MIB
        );
        // Process ceiling (`KIN_MAX_BODY`) caps larger panel values.
        assert_eq!(
            resolve_inbound_body_limit_bytes(
                &json!({ "failover": { "max_request_mib": 96 } }),
                48 * MIB
            ),
            48 * MIB
        );
    }

    #[tokio::test]
    async fn readonly_models_usage_count_tokens_and_unified_node_fallback_preserve_rpm_budget() {
        use crate::config::DataplanePlatforms;
        use async_trait::async_trait;
        use axum::Router;
        use axum::routing::post;
        use gateway_store::{
            ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, RpmCheckResult,
            RpmReservation, StoreError,
        };
        use std::collections::HashMap;
        use tower::ServiceExt;

        struct InMemoryRpmAuth {
            inner: Arc<dyn AuthStore>,
            keys: HashMap<String, ApiKeyAuthRecord>,
        }

        #[async_trait]
        impl AuthStore for InMemoryRpmAuth {
            async fn authenticate_api_key(
                &self,
                raw_key: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
                Ok(self.keys.get(raw_key).cloned())
            }

            async fn acquire_concurrency(
                &self,
                key_id: &str,
                max: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                self.inner.acquire_concurrency(key_id, max).await
            }

            async fn acquire_key_and_user_concurrency(
                &self,
                key_id: &str,
                key_max: u32,
                user_id: Option<&str>,
                user_max: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                self.inner
                    .acquire_key_and_user_concurrency(key_id, key_max, user_id, user_max)
                    .await
            }

            async fn check_and_incr_rpm(
                &self,
                key_id: &str,
                limit: u32,
                now_ms: u64,
            ) -> Result<RpmCheckResult, StoreError> {
                self.inner.check_and_incr_rpm(key_id, limit, now_ms).await
            }

            async fn check_rpm_peek(
                &self,
                key_id: &str,
                limit: u32,
                now_ms: u64,
            ) -> Result<RpmCheckResult, StoreError> {
                self.inner.check_rpm_peek(key_id, limit, now_ms).await
            }

            async fn peek_rpm_count(&self, key_id: &str, now_ms: u64) -> u32 {
                self.inner.peek_rpm_count(key_id, now_ms).await
            }

            async fn rollback_rpm(&self, key_id: &str, reset_at_ms: u64) {
                self.inner.rollback_rpm(key_id, reset_at_ms).await;
            }

            async fn rollback_rpm_reservation(&self, key_id: &str, reservation: RpmReservation) {
                self.inner
                    .rollback_rpm_reservation(key_id, reservation)
                    .await;
            }

            async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
                self.inner.record_billing_delta(delta).await
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "kin-gw-rpm-peek-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = tmp.join("data");
        let _ = std::fs::create_dir_all(&data_dir);
        let cfg = GatewayConfig {
            project_root: tmp.clone(),
            data_dir,
            routing_file: tmp.join("config").join("routing.json"),
            db_driver: gateway_store::DbBackend::Postgres,
            database_url: Some("postgresql://vm2api:test@127.0.0.1:1/vm2api".to_owned()),
            pg_connect_timeout_ms: 1_000,
            redis_url: None,
            redis_state_url: None,
            ..GatewayConfig::default()
        };
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut runtime = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
            .await
            .unwrap();

        let inner_auth = Arc::clone(&runtime.dataplane.auth_store);
        let mut keys = HashMap::new();
        keys.insert(
            "sk-rpm1-all".to_owned(),
            ApiKeyAuthRecord {
                id: "ak_rpm1_all".into(),
                status: "active".into(),
                tier_policy: Some(json!({ "group_type": "all" })),
                rpm: 1,
                ..ApiKeyAuthRecord::default()
            },
        );
        keys.insert(
            "sk-rpm1-gem".to_owned(),
            ApiKeyAuthRecord {
                id: "ak_rpm1_gem".into(),
                status: "active".into(),
                tier_policy: Some(json!({ "group_type": "gemini" })),
                rpm: 1,
                ..ApiKeyAuthRecord::default()
            },
        );

        let auth_store: Arc<dyn AuthStore> = Arc::new(InMemoryRpmAuth {
            inner: inner_auth,
            keys,
        });
        let mut dp = runtime.dataplane.clone();
        dp.auth_store = Arc::clone(&auth_store);

        // Mock hosted Node server verifying RPM is 0 when `FallbackToNode` hands off the request.
        let auth_for_node = Arc::clone(&auth_store);
        let node_app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let auth = Arc::clone(&auth_for_node);
                async move {
                    let now_ms = crate::proxy::current_time_ms();
                    let rpm_seen = auth.peek_rpm_count("ak_rpm1_all", now_ms).await;
                    axum::Json(json!({ "via": "node-chat-fallback", "rpm_seen": rpm_seen }))
                }
            }),
        );
        let node_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let node_addr = node_listener.local_addr().unwrap();
        let node_srv = tokio::spawn(async move {
            let _ = axum::serve(node_listener, node_app).await;
        });

        let handover = Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None));
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::clone(&handover),
                DataplaneMode::All,
                node_addr.to_string(),
                Some(dp.clone()),
            )
            .with_dataplane_platforms(DataplanePlatforms {
                anthropic: true,
                codex: true,
                gemini: false,
                api: false,
            }),
        );
        let app_codex_off = build_gateway_router(
            GatewayHttpState::new(
                handover,
                DataplaneMode::All,
                node_addr.to_string(),
                Some(dp),
            )
            .with_dataplane_platforms(DataplanePlatforms {
                anthropic: true,
                codex: false,
                gemini: true,
                api: false,
            }),
        );

        // 1. Repeated read-only & count_tokens calls must consume 0 RPM on an `rpm=1` key.
        for _ in 0..2 {
            let r_models = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::GET)
                        .uri("/v1/models")
                        .header("x-api-key", "sk-rpm1-all")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_models.status(), StatusCode::OK);

            let r_usage = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::GET)
                        .uri("/v1/usage?platform=claude")
                        .header("x-api-key", "sk-rpm1-all")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_usage.status(), StatusCode::SERVICE_UNAVAILABLE);

            let r_input_tok = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::POST)
                        .uri("/v1/responses/input_tokens")
                        .header("x-api-key", "sk-rpm1-all")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"model":"gpt-5","input":"hello world"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_input_tok.status(), StatusCode::OK);

            let r_gem_ct = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::POST)
                        .uri("/v1beta/models/gemini-2.5-flash:countTokens")
                        .header("x-api-key", "sk-rpm1-all")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            // `gemini=false` falls back to Node, or returns 200 when enabled; either way 0 RPM burned.
            assert_ne!(r_gem_ct.status(), StatusCode::TOO_MANY_REQUESTS);

            let r_ct_default = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::POST)
                        .uri("/v1/messages/count_tokens")
                        .header("x-api-key", "sk-rpm1-all")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            // `count_tokens` defaults to enabled and local-only; with no VMs it returns 200 and burns 0 RPM.
            assert_eq!(r_ct_default.status(), StatusCode::OK);
            let ct_json: Value = serde_json::from_slice(
                &r_ct_default.into_body().collect().await.unwrap().to_bytes(),
            )
            .unwrap();
            assert!(ct_json["input_tokens"].as_u64().unwrap() > 0);
        }
        let now_ms = crate::proxy::current_time_ms();
        assert_eq!(auth_store.peek_rpm_count("ak_rpm1_all", now_ms).await, 0);

        // 2a. `group_type=gemini` calling an OpenAI model (`gpt-4o`) on `/v1/chat/completions`
        //     must be rejected with `403 key_group_mismatch` (never misclassified as Gemini).
        let r_gem_mismatch = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("x-api-key", "sk-rpm1-gem")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_gem_mismatch.status(), StatusCode::FORBIDDEN);
        let mm_json: Value = serde_json::from_slice(
            &r_gem_mismatch
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(mm_json["error"]["code"], "key_group_mismatch");

        // 2b. Unified HTTP `FallbackToNode` (`codex-auto-review` -> `gpt-6-luna` inside
        //     `execute_unified` with `codex=false`) must roll back RPM before proxying to Node.
        let r_fb = app_codex_off
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("x-api-key", "sk-rpm1-all")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"codex-auto-review","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_fb.status(), StatusCode::OK);
        let fb_json: Value =
            serde_json::from_slice(&r_fb.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(fb_json["via"], "node-chat-fallback");
        assert_eq!(fb_json["rpm_seen"], 0);

        // 3. Once the `rpm=1` slot is actually consumed, read-only & count_tokens routes enforce
        //    `429 api_key_rate_limit` + `Retry-After` (matching Node `canAcceptAsync`).
        let acq = auth_store
            .check_and_incr_rpm("ak_rpm1_all", 1, crate::proxy::current_time_ms())
            .await
            .unwrap();
        assert!(acq.allowed && acq.current == 1);

        for req in [
            http::Request::builder()
                .method(Method::GET)
                .uri("/v1/models")
                .header("x-api-key", "sk-rpm1-all")
                .body(Body::empty())
                .unwrap(),
            http::Request::builder()
                .method(Method::GET)
                .uri("/v1/usage?platform=claude")
                .header("x-api-key", "sk-rpm1-all")
                .body(Body::empty())
                .unwrap(),
            http::Request::builder()
                .method(Method::POST)
                .uri("/v1/responses/input_tokens")
                .header("x-api-key", "sk-rpm1-all")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model":"gpt-5","input":"hello"}"#))
                .unwrap(),
        ] {
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().get("retry-after").is_some());
            let body: Value =
                serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["error"]["code"], "api_key_rate_limit");
        }

        node_srv.abort();
        runtime
            .stop_background_jobs_graceful(Duration::from_secs(2))
            .await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn gateway_echoes_x_request_id_generates_uuid_v4_fallback_and_stamps_error_request_id() {
        use crate::config::DataplanePlatforms;
        use async_trait::async_trait;
        use gateway_store::{
            ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit, RpmCheckResult,
            RpmReservation, StoreError,
        };
        use std::collections::HashMap;
        use tower::ServiceExt;

        struct InMemoryAuth {
            inner: Arc<dyn AuthStore>,
            keys: HashMap<String, ApiKeyAuthRecord>,
        }

        #[async_trait]
        impl AuthStore for InMemoryAuth {
            async fn authenticate_api_key(
                &self,
                raw_key: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
                Ok(self.keys.get(raw_key).cloned())
            }

            async fn acquire_concurrency(
                &self,
                key_id: &str,
                max: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                self.inner.acquire_concurrency(key_id, max).await
            }

            async fn acquire_key_and_user_concurrency(
                &self,
                key_id: &str,
                key_max: u32,
                user_id: Option<&str>,
                user_max: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                self.inner
                    .acquire_key_and_user_concurrency(key_id, key_max, user_id, user_max)
                    .await
            }

            async fn check_and_incr_rpm(
                &self,
                key_id: &str,
                limit: u32,
                now_ms: u64,
            ) -> Result<RpmCheckResult, StoreError> {
                self.inner.check_and_incr_rpm(key_id, limit, now_ms).await
            }

            async fn check_rpm_peek(
                &self,
                key_id: &str,
                limit: u32,
                now_ms: u64,
            ) -> Result<RpmCheckResult, StoreError> {
                self.inner.check_rpm_peek(key_id, limit, now_ms).await
            }

            async fn peek_rpm_count(&self, key_id: &str, now_ms: u64) -> u32 {
                self.inner.peek_rpm_count(key_id, now_ms).await
            }

            async fn rollback_rpm(&self, key_id: &str, reset_at_ms: u64) {
                self.inner.rollback_rpm(key_id, reset_at_ms).await;
            }

            async fn rollback_rpm_reservation(&self, key_id: &str, reservation: RpmReservation) {
                self.inner
                    .rollback_rpm_reservation(key_id, reservation)
                    .await;
            }

            async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
                self.inner.record_billing_delta(delta).await
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "kin-gw-reqid-ssot-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = tmp.join("data");
        let _ = std::fs::create_dir_all(&data_dir);
        let cfg = GatewayConfig {
            project_root: tmp.clone(),
            data_dir,
            routing_file: tmp.join("config").join("routing.json"),
            db_driver: gateway_store::DbBackend::Postgres,
            database_url: Some("postgresql://vm2api:test@127.0.0.1:1/vm2api".to_owned()),
            pg_connect_timeout_ms: 1_000,
            redis_url: None,
            redis_state_url: None,
            ..GatewayConfig::default()
        };
        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut runtime = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
            .await
            .unwrap();

        let mut keys = HashMap::new();
        keys.insert(
            "sk-reqid-ok".to_owned(),
            ApiKeyAuthRecord {
                id: "ak_reqid_ok".into(),
                status: "active".into(),
                tier_policy: Some(json!({ "group_type": "all" })),
                ..ApiKeyAuthRecord::default()
            },
        );
        keys.insert(
            "sk-reqid-gem".to_owned(),
            ApiKeyAuthRecord {
                id: "ak_reqid_gem".into(),
                status: "active".into(),
                tier_policy: Some(json!({ "group_type": "gemini" })),
                ..ApiKeyAuthRecord::default()
            },
        );
        let mut dp = runtime.dataplane.clone();
        dp.auth_store = Arc::new(InMemoryAuth {
            inner: Arc::clone(&runtime.dataplane.auth_store),
            keys,
        });
        let app = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::All,
                "127.0.0.1:9",
                Some(dp.clone()),
            )
            .with_dataplane_platforms(DataplanePlatforms {
                anthropic: true,
                codex: true,
                gemini: true,
                api: true,
            }),
        );

        // 1. Missing `x-request-id` on Anthropic 401 -> canonical lowercase UUID v4 in header & `error.request_id`.
        let r_unauth = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);
        let hdr_id = r_unauth
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .expect("x-request-id header must be present")
            .to_owned();
        let parsed_uuid = uuid::Uuid::parse_str(&hdr_id).expect("fallback must be RFC 4122 UUID");
        assert_eq!(parsed_uuid.get_version_num(), 4);
        assert_eq!(parsed_uuid.to_string(), hdr_id);
        let unauth_json: Value =
            serde_json::from_slice(&r_unauth.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(unauth_json["type"], "error");
        assert_eq!(unauth_json["error"]["request_id"], hdr_id);
        assert!(unauth_json.get("request_id").is_none());

        // 2. Inbound `x-request-id` with surrounding whitespace -> trimmed & echoed on 2xx AND 403 `claude_code_only`.
        let r_models = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::GET)
                    .uri("/v1/models")
                    .header("x-api-key", "sk-reqid-ok")
                    .header("x-request-id", "  req-custom-200  ")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_models.status(), StatusCode::OK);
        assert_eq!(
            r_models
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("req-custom-200")
        );

        let r_sched = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("x-api-key", "sk-reqid-ok")
                    .header("x-request-id", "  req-sched-503  ")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"gpt-5","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_sched.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            r_sched
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("req-sched-503")
        );
        let sched_json: Value =
            serde_json::from_slice(&r_sched.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(sched_json["error"]["request_id"], "req-sched-503");

        // 3. Oversized inbound `x-request-id` (> 128 bytes) -> replaced by canonical UUID v4 (matching Node `newRequestId`).
        let oversized = "x".repeat(129);
        let r_over = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header("x-request-id", oversized.as_str())
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"gpt-5","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_over.status(), StatusCode::UNAUTHORIZED);
        let over_hdr = r_over
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        assert_ne!(over_hdr, oversized);
        assert!(uuid::Uuid::parse_str(&over_hdr).is_ok());
        let over_json: Value =
            serde_json::from_slice(&r_over.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(over_json["error"]["request_id"], over_hdr);

        // 4. Gemini wire protocol (`/v1beta/models/...:generateContent`) echoes `x-request-id` header
        //    without mutating Google's strict `{"error":{"code","message","status"}}` schema.
        let r_gem = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1beta/models/gemini-2.5-pro:generateContent")
                    .header("x-request-id", "gem-req-401")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_gem.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            r_gem
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("gem-req-401")
        );
        let gem_json: Value =
            serde_json::from_slice(&r_gem.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(gem_json["error"]["status"], "UNAUTHENTICATED");
        assert!(gem_json["error"].get("request_id").is_none());

        // 5. Every Rust-owned entry point (not just `/v1/messages`) stamps one id on header and error body.
        for (method, uri, body) in [
            (Method::GET, "/v1/me/quota", ""),
            (Method::GET, "/v1/me/usage", ""),
            (Method::GET, "/v1/usage?platform=claude", ""),
            (Method::POST, "/v1/alpha/search", r#"{"query":"x"}"#),
            (
                Method::POST,
                "/v1/images/generations",
                r#"{"model":"gpt-image-1","prompt":"x"}"#,
            ),
            (Method::POST, "/v1/agent/sessions", r#"{"prompt":"x"}"#),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-request-id", "rid-entry-point")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(
                resp.headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok()),
                Some("rid-entry-point"),
                "{uri}"
            );
            let json: Value =
                serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(json["error"]["request_id"], "rid-entry-point", "{uri}");
        }

        // 6. Responses streamed back from hosted Node stay exactly as Node produced them: Node owns
        //    its response ids, so Rust adds neither a header nor an `error.request_id` of its own.
        //    (This Node answers without `x-request-id`, which is what tells "untouched" apart from
        //    "stamped with a Rust id".)
        let node_app = Router::new().fallback(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": { "type": "node_error", "message": "from node" } })),
            )
        });
        let node_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let node_addr = node_listener.local_addr().unwrap();
        let node_srv = tokio::spawn(async move {
            let _ = axum::serve(node_listener, node_app).await;
        });
        let app_fallback = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::All,
                node_addr.to_string(),
                Some(dp.clone()),
            )
            .with_dataplane_platforms(DataplanePlatforms {
                anthropic: true,
                codex: false,
                gemini: false,
                api: false,
            }),
        );
        for (uri, key, body) in [
            // Gemini wire endpoint with no enabled platform: pre-body fast fallback.
            (
                "/v1beta/models/gemini-2.5-pro:generateContent",
                "sk-reqid-ok",
                r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            ),
            // Model family disabled: pre-auth fallback.
            (
                "/v1/chat/completions",
                "sk-reqid-ok",
                r#"{"model":"gemini-2.5-pro","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            // `FallbackToNode` returned by the failover runner after auth.
            (
                "/v1/messages",
                "sk-reqid-gem",
                r#"{"model":"anti-claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
        ] {
            let resp = app_fallback
                .clone()
                .oneshot(
                    http::Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header("x-api-key", key)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert!(resp.headers().get("x-request-id").is_none(), "{uri}");
            let json: Value =
                serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(
                json,
                json!({ "error": { "type": "node_error", "message": "from node" } }),
                "{uri}"
            );
        }

        // `/v1/images/*` only reaches the handler when codex or gemini is on; with Gemini off, a
        // Gemini image model falls back to Node from inside `handle_images_inner`.
        let app_images = build_gateway_router(
            GatewayHttpState::new(
                Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
                DataplaneMode::All,
                node_addr.to_string(),
                Some(dp.clone()),
            )
            .with_dataplane_platforms(DataplanePlatforms {
                anthropic: false,
                codex: true,
                gemini: false,
                api: false,
            }),
        );
        let resp = app_images
            .oneshot(
                http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/images/generations")
                    .header("x-api-key", "sk-reqid-ok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"gemini-3.1-flash-image","prompt":"x"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(resp.headers().get("x-request-id").is_none());
        let json: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            json,
            json!({ "error": { "type": "node_error", "message": "from node" } })
        );
        node_srv.abort();

        runtime
            .stop_background_jobs_graceful(Duration::from_secs(2))
            .await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_request_id_matches_node_new_request_id() {
        use crate::proxy::resolve_request_id;
        let with = |v: &[u8]| {
            let mut h = HeaderMap::new();
            h.insert("x-request-id", HeaderValue::from_bytes(v).unwrap());
            resolve_request_id(&h)
        };
        let is_fresh_uuid = |s: &str| {
            let u = uuid::Uuid::parse_str(s).unwrap();
            u.get_version_num() == 4 && u.to_string() == s
        };

        assert_eq!(with(b"  req-1  "), "req-1");
        // Node keeps ids up to and including 128 characters and replaces longer ones.
        let at_limit = "a".repeat(128);
        assert_eq!(with(at_limit.as_bytes()), at_limit.as_str());
        assert!(is_fresh_uuid(&with("a".repeat(129).as_bytes())));
        // Empty / whitespace-only / non-ASCII values and a missing header all fall back to a UUID v4.
        assert!(is_fresh_uuid(&with(b"   ")));
        assert!(is_fresh_uuid(&with("请求".as_bytes())));
        assert!(is_fresh_uuid(&resolve_request_id(&HeaderMap::new())));
        assert_ne!(
            resolve_request_id(&HeaderMap::new()),
            resolve_request_id(&HeaderMap::new())
        );
    }

    #[tokio::test]
    async fn stamp_dataplane_response_buffers_only_small_sized_json_errors() {
        use crate::proxy::{mark_node_proxied, stamp_dataplane_response};
        use axum::response::Response;
        use gateway_ir::WireProtocol;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        /// Reports an exact size but fails on first read.
        struct FailingBody;
        impl hyper::body::Body for FailingBody {
            type Data = Bytes;
            type Error = std::io::Error;
            fn poll_frame(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
                Poll::Ready(Some(Err(std::io::Error::other("boom"))))
            }
            fn size_hint(&self) -> hyper::body::SizeHint {
                hyper::body::SizeHint::with_exact(16)
            }
        }

        fn json_resp(status: u16, body: Body, len: Option<usize>) -> Response {
            let mut b = http::Response::builder()
                .status(status)
                .header("content-type", "application/json");
            if let Some(len) = len {
                b = b.header("content-length", len.to_string());
            }
            b.body(body).unwrap()
        }
        fn sized(status: u16, json: &Value) -> Response {
            let bytes = serde_json::to_vec(json).unwrap();
            let len = bytes.len();
            json_resp(status, Body::from(bytes), Some(len))
        }
        async fn body_json(resp: Response) -> Value {
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap()
        }
        fn rid(resp: &Response) -> Option<&str> {
            resp.headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
        }
        let proto = Some(WireProtocol::OpenAiChat);

        // Small sized JSON error: header + `error.request_id`, `Content-Length` follows the rewrite.
        let r = stamp_dataplane_response(
            sized(500, &json!({ "error": { "message": "boom" } })),
            proto,
            "rid-1",
        )
        .await;
        assert_eq!(rid(&r), Some("rid-1"));
        let new_len = r.headers().get("content-length").cloned().unwrap();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(new_len.to_str().unwrap(), b.len().to_string());
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"]["request_id"], "rid-1");

        // An existing `error.request_id` is never overwritten.
        let r = stamp_dataplane_response(
            sized(500, &json!({ "error": { "request_id": "kept" } })),
            proto,
            "rid-2",
        )
        .await;
        assert_eq!(body_json(r).await["error"]["request_id"], "kept");

        // Success, Gemini and encoded bodies get the header only.
        let ok = json!({ "error": { "message": "not really an error" } });
        let r = stamp_dataplane_response(sized(200, &ok), proto, "rid-3").await;
        assert_eq!(rid(&r), Some("rid-3"));
        assert_eq!(body_json(r).await, ok);
        let r =
            stamp_dataplane_response(sized(500, &ok), Some(WireProtocol::Gemini), "rid-4").await;
        assert_eq!(rid(&r), Some("rid-4"));
        assert_eq!(body_json(r).await, ok);
        let mut enc = sized(500, &ok);
        enc.headers_mut()
            .insert("content-encoding", HeaderValue::from_static("gzip"));
        let r = stamp_dataplane_response(enc, proto, "rid-5").await;
        assert_eq!(rid(&r), Some("rid-5"));
        assert_eq!(body_json(r).await, ok);

        // Bodies over 64 KiB or of unknown size are passed through unread, byte for byte.
        let big = json!({ "error": { "message": "x".repeat(70_000) } });
        let big_bytes = serde_json::to_vec(&big).unwrap();
        let r = stamp_dataplane_response(sized(500, &big), proto, "rid-6").await;
        assert_eq!(rid(&r), Some("rid-6"));
        assert_eq!(
            r.into_body().collect().await.unwrap().to_bytes(),
            Bytes::from(big_bytes)
        );
        let streamed = Body::from_stream(stream::iter([Ok::<_, Infallible>(Bytes::from(
            r#"{"error":{"message":"streamed"}}"#,
        ))]));
        let r = stamp_dataplane_response(json_resp(500, streamed, None), proto, "rid-7").await;
        assert_eq!(rid(&r), Some("rid-7"));
        assert_eq!(
            body_json(r).await,
            json!({ "error": { "message": "streamed" } })
        );

        // A response that already carries its own `x-request-id` keeps it.
        let mut own = sized(500, &ok);
        own.headers_mut()
            .insert("x-request-id", HeaderValue::from_static("already-set"));
        let r = stamp_dataplane_response(own, proto, "rid-13").await;
        assert_eq!(rid(&r), Some("already-set"));

        // The 64 KiB limit is inclusive: exactly 65_536 bytes is stamped, one more byte is not.
        let padded = |total: usize| {
            let base = serde_json::to_vec(&json!({ "error": { "message": "" } })).unwrap();
            let pad = "x".repeat(total - base.len());
            json!({ "error": { "message": pad } })
        };
        let at_limit = padded(65_536);
        assert_eq!(serde_json::to_vec(&at_limit).unwrap().len(), 65_536);
        let r = stamp_dataplane_response(sized(500, &at_limit), proto, "rid-10").await;
        assert_eq!(body_json(r).await["error"]["request_id"], "rid-10");
        let over_limit = padded(65_537);
        assert_eq!(serde_json::to_vec(&over_limit).unwrap().len(), 65_537);
        let r = stamp_dataplane_response(sized(500, &over_limit), proto, "rid-11").await;
        assert_eq!(rid(&r), Some("rid-11"));
        assert!(body_json(r).await["error"].get("request_id").is_none());

        // Only `application/json` bodies are rewritten, even if the text happens to parse as JSON.
        let mut text = sized(500, &ok);
        text.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let r = stamp_dataplane_response(text, proto, "rid-12").await;
        assert_eq!(rid(&r), Some("rid-12"));
        assert_eq!(body_json(r).await, ok);

        // A body that cannot be read must not keep a `Content-Length` it no longer matches.
        let r = stamp_dataplane_response(
            json_resp(502, Body::new(FailingBody), Some(16)),
            proto,
            "rid-8",
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(rid(&r), Some("rid-8"));
        assert!(r.headers().get("content-length").is_none());

        // Responses proxied from hosted Node are left untouched.
        let r = stamp_dataplane_response(mark_node_proxied(sized(500, &ok)), proto, "rid-9").await;
        assert_eq!(rid(&r), None);
        assert_eq!(body_json(r).await, ok);
    }
}
