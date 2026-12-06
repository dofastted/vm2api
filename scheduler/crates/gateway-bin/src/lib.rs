pub mod cache_bridge;
pub mod config;
pub mod handover;
pub mod node_supervisor;
pub mod proxy;
pub mod scheduler_host;
pub mod telemetry;
pub mod wiring;

pub use cache_bridge::*;
pub use config::*;
pub use handover::*;
pub use node_supervisor::*;
pub use proxy::*;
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
    use gateway_store::CacheInvalidator;
    use http_body_util::BodyExt;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_daemon::router::CacheInvalidationSink;
    use serde_json::{Value, json};
    use std::convert::Infallible;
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
        assert_eq!(
            DataplaneMode::parse_env(Some("shadow")),
            DataplaneMode::Shadow
        );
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
        let allowed = vec![
            CompactString::const_new("pool_a"),
            CompactString::const_new("pool_b"),
        ];

        // Allowed header override is accepted
        let mut h_ok = HeaderMap::new();
        h_ok.insert("x-vm2api-pool", HeaderValue::from_static("pool_b"));
        assert_eq!(resolve_origin_pool_id(&h_ok, &allowed).as_str(), "pool_b");

        // Spoofed/unauthorized pool header is rejected in favor of key's bound default pool
        let mut h_spoof = HeaderMap::new();
        h_spoof.insert("x-vm2api-pool", HeaderValue::from_static("pool_evil"));
        assert_eq!(
            resolve_origin_pool_id(&h_spoof, &allowed).as_str(),
            "pool_a"
        );

        // Unrestricted key adopts header or falls back to __virtual_claude__
        assert_eq!(resolve_origin_pool_id(&h_spoof, &[]).as_str(), "pool_evil");
        assert_eq!(
            resolve_origin_pool_id(&HeaderMap::new(), &[]).as_str(),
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
        assert_eq!(body["db_driver"], "sqlite");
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
        assert_eq!(body["db_driver"], "sqlite");

        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn wired_runtime_spawns_and_stops_background_tasks_cleanly() {
        let tmp = std::env::temp_dir().join(format!("kin-gw-wired-rt-test-{}", std::process::id()));
        let data_dir = tmp.join("data");
        let _ = std::fs::create_dir_all(&data_dir);
        let cfg = GatewayConfig {
            project_root: tmp.clone(),
            data_dir,
            routing_file: tmp.join("config").join("routing.json"),
            db_driver: gateway_store::DbBackend::Sqlite,
            database_url: None,
            redis_url: None,
            ..GatewayConfig::default()
        };

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let mut runtime = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
            .await
            .expect("sqlite WiredGatewayRuntime should open");

        let names = runtime.background_task_names();
        assert!(names.contains(&"billing_flusher"));
        assert!(names.contains(&"log_sink_flusher"));
        assert!(names.contains(&"risk_snapshot_refresher"));
        assert!(names.contains(&"runtime_view_watcher"));
        assert!(!names.contains(&"pg_notify_listener"));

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
        assert_eq!(snap.db_driver, gateway_store::DbBackend::Sqlite);
        assert!(!snap.redis_configured);
        assert!(!snap.redis_connected);
        assert_eq!(snap.billing_pending, 0);

        runtime
            .stop_background_jobs_graceful(Duration::from_secs(2))
            .await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
