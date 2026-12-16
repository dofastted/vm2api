use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use proxy_core::{Config, EngineOptions, ProxyEngine, ProxyEventKind, Route, start_data_plane};
use proxy_daemon::auth::INTERNAL_TOKEN_HEADER;
use proxy_daemon::cli::{CliAction, DaemonArgs};
use proxy_daemon::control::{BoundControlEndpoint, build_control_router, start_control_server};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn cli_supports_go_single_dash_and_extended_flags_plus_fail_closed_token() {
    assert_eq!(
        DaemonArgs::parse_from(&svec(&["--version"])).unwrap(),
        CliAction::PrintVersion
    );
    assert_eq!(
        DaemonArgs::parse_from(&svec(&["--print-capabilities"])).unwrap(),
        CliAction::PrintCapabilities
    );
    let CliAction::Run(a) = DaemonArgs::parse_from(&svec(&[
        "-config",
        "/etc/kin-egress/egress.json",
        "-socks",
        "socks5h://127.0.0.1:1080",
        "-listen=127.0.0.1:15001",
        "-dns",
        "127.0.0.1:15053",
        "-proxy-id",
        "px-1",
        "--control-sock",
        "/run/kin-proxy.sock",
        "--snapshot-path",
        "/var/lib/kin-proxy/snap.json",
        "--token-env",
        "UNSET_TEST_TOKEN_VAR_99999",
        "--cap-file",
        "/run/kin-proxy.cap.json",
    ]))
    .unwrap() else {
        panic!("expected CliAction::Run");
    };
    assert_eq!(a.proxy_url.as_deref(), Some("socks5h://127.0.0.1:1080"));
    assert_eq!(a.listen_tcp.as_deref(), Some("127.0.0.1:15001"));
    assert_eq!(a.listen_dns.as_deref(), Some("127.0.0.1:15053"));
    assert_eq!(a.proxy_id.as_deref(), Some("px-1"));
    assert!(a.has_control_api());
    // Fail-closed: control API without token must error.
    assert!(a.resolve_control_token().is_err());

    // Flag overrides beat config file fields; Debug output redacts secrets.
    let mut cfg = Config {
        proxy_url: "socks5h://old:pw@old:1080".to_owned(),
        listen_tcp: "0.0.0.0:9999".to_owned(),
        ..Default::default()
    };
    a.apply_overrides(&mut cfg);
    assert_eq!(cfg.proxy_url, "socks5h://127.0.0.1:1080");
    assert_eq!(cfg.listen_tcp, "127.0.0.1:15001");
    let dbg_args = format!(
        "{:?}",
        DaemonArgs {
            token: Some("SECRET_DAEMON_TOKEN_123".to_owned()),
            proxy_url: Some("socks5h://u:SECRET_PROXY_PW@1.2.3.4:1080".to_owned()),
            ..Default::default()
        }
    );
    assert!(!dbg_args.contains("SECRET_DAEMON_TOKEN_123"));
    assert!(!dbg_args.contains("SECRET_PROXY_PW"));
    let dbg_cap = format!(
        "{:?}",
        proxy_daemon::control::CapabilityFile {
            transport: "unix".to_owned(),
            socket_path: Some("/run/x.sock".to_owned()),
            addr: None,
            host: None,
            port: None,
            token: "SECRET_CAP_TOKEN_456".to_owned(),
            pid: 1,
        }
    );
    assert!(!dbg_cap.contains("SECRET_CAP_TOKEN_456"));
}

#[tokio::test]
async fn control_api_auth_reload_delta_fencing_exits_events_and_409_snapshot_required() {
    let dir = std::env::temp_dir().join(format!("kin-proxy-ctrl-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let snap_path = dir.join("lkg.json");

    let cfg = Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        config_epoch: 2,
        lease_epoch: 10,
        routes: vec![Route {
            vm_ip: "10.1.0.1".to_owned(),
            proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
            proxy_id: Some("exit-1".to_owned()),
            lease_epoch: 10,
            ..Default::default()
        }],
        ..Default::default()
    };
    let engine = ProxyEngine::with_options(
        cfg,
        EngineOptions {
            snapshot_path: Some(snap_path.clone()),
            event_ring_capacity: 4,
            ..Default::default()
        },
    )
    .unwrap();

    let token = "super-secret-internal-token-abc123";
    let app = build_control_router(
        Arc::clone(&engine),
        Arc::new(DaemonArgs::default()),
        Arc::new(token.to_owned()),
    );

    // 1. Missing or wrong token -> 401 Unauthorized.
    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/internal/v1/proxy/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/internal/v1/proxy/health")
                .header(INTERNAL_TOKEN_HEADER, "wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bad.status(), StatusCode::UNAUTHORIZED);

    // 2. GET health / stats / capabilities.
    for path in [
        "/internal/v1/proxy/health",
        "/internal/v1/proxy/stats",
        "/internal/v1/proxy/capabilities",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(INTERNAL_TOKEN_HEADER, token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
    }

    // 3. POST /routes/delta: valid upsert updates route & writes 0600 snapshot.
    let delta_ok = serde_json::json!({
        "config_epoch": 2,
        "lease_epoch": 11,
        "upserts": [{
            "vm_ip": "10.1.0.2",
            "proxy_url": "socks5h://198.51.100.2:1080",
            "proxy_id": "exit-2",
            "lease_epoch": 11
        }]
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/routes/delta")
                .header(INTERNAL_TOKEN_HEADER, token)
                .header("content-type", "application/json")
                .body(Body::from(delta_ok.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["routes"], 2);
    assert_eq!(body["exits"], 2);
    assert_eq!(body["preserved_exits"], 1);
    assert!(snap_path.exists());

    // 4. Stale lease_epoch (both lower and omitted 0) -> 409 Conflict (`stale_epoch`).
    let delta_zero = serde_json::json!({
        "config_epoch": 2,
        "upserts": [{
            "vm_ip": "10.1.0.2",
            "proxy_url": "socks5h://198.51.100.88:1080"
        }]
    });
    let resp_zero = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/routes/delta")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::from(delta_zero.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_zero.status(), StatusCode::CONFLICT);
    let zero_json: serde_json::Value =
        serde_json::from_slice(&resp_zero.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(zero_json["error"]["code"], "stale_epoch");

    let delta_stale = serde_json::json!({
        "config_epoch": 2,
        "lease_epoch": 9,
        "upserts": [{
            "vm_ip": "10.1.0.2",
            "proxy_url": "socks5h://198.51.100.99:1080"
        }]
    });
    let resp_stale = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/routes/delta")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::from(delta_stale.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_stale.status(), StatusCode::CONFLICT);
    let stale_json: serde_json::Value =
        serde_json::from_slice(&resp_stale.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(stale_json["error"]["code"], "stale_epoch");

    // 5. Disable / probe (must skip & not resurrect) / enable exit-1.
    let resp_dis = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/exits/exit-1/disable")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_dis.status(), StatusCode::OK);
    let dis_json: serde_json::Value =
        serde_json::from_slice(&resp_dis.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dis_json["fsm"]["health"]["state"], "MANUALLY_DISABLED");
    assert!(dis_json["fsm"]["last_error"].is_null());

    let resp_probe = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/probe")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::from(r#"{"exit_ids":["exit-1"],"force":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_probe.status(), StatusCode::OK);
    let pj: serde_json::Value =
        serde_json::from_slice(&resp_probe.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(pj["skipped"], 1);
    assert_eq!(pj["results"][0]["health_after"], "MANUALLY_DISABLED");

    let resp_en = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/exits/exit-1/enable")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_en.status(), StatusCode::OK);

    // 6. POST /reload with inline full config preserves unchanged exits.
    let reload_cfg = serde_json::json!({
        "listen_tcp": "127.0.0.1:0",
        "config_epoch": 3,
        "routes": [{
            "vm_ip": "10.1.0.1",
            "proxy_url": "socks5h://198.51.100.1:1080",
            "proxy_id": "exit-1"
        }]
    });
    let resp_rel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/v1/proxy/reload")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::from(reload_cfg.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_rel.status(), StatusCode::OK);
    let rj: serde_json::Value =
        serde_json::from_slice(&resp_rel.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rj["epoch"], 3);
    assert_eq!(rj["preserved_exits"], 1);

    // 7. Events cursor: wrong epoch -> 409 snapshot_required; lagged seq -> 409 snapshot_required.
    for i in 0..8 {
        engine.events.push(
            i,
            ProxyEventKind::ProbeCompleted,
            None,
            serde_json::json!({ "i": i }),
        );
    }
    let resp_wrong_ep = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/internal/v1/proxy/events?after=999:1")
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_wrong_ep.status(), StatusCode::CONFLICT);

    let ep = engine.events.epoch();
    let resp_lag = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/internal/v1/proxy/events?after={ep}:1"))
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_lag.status(), StatusCode::CONFLICT);
    let lj: serde_json::Value =
        serde_json::from_slice(&resp_lag.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(lj["error"]["code"], "snapshot_required");

    let (_, _, latest) = engine.events.bounds();
    let resp_ok_ev = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/internal/v1/proxy/events?after={ep}:{}",
                    latest - 2
                ))
                .header(INTERNAL_TOKEN_HEADER, token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok_ev.status(), StatusCode::OK);
    let ej: serde_json::Value =
        serde_json::from_slice(&resp_ok_ev.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(ej["events"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn uds_control_socket_mode_0600_cap_file_and_graceful_drain() {
    use hyper_util::rt::TokioIo;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("kin-proxy-uds-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sock_path = dir.join("control.sock");
    let cap_path = dir.join("control.cap.json");

    let engine = ProxyEngine::new(Config {
        listen_tcp: "127.0.0.1:0".to_owned(),
        proxy_url: "socks5h://198.51.100.1:1080".to_owned(),
        ..Default::default()
    })
    .unwrap();

    let args = Arc::new(DaemonArgs {
        control_sock: Some(sock_path.clone()),
        cap_file: Some(cap_path.clone()),
        ..Default::default()
    });
    let ctrl = start_control_server(Arc::clone(&engine), args, "tok-uds-1".to_owned())
        .await
        .unwrap();
    assert!(matches!(ctrl.endpoint, BoundControlEndpoint::Unix(_)));
    assert_eq!(
        std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&cap_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Real HTTP/1.1 request over Unix domain socket.
    let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = hyper::Request::builder()
        .uri("http://localhost/internal/v1/proxy/health")
        .header(INTERNAL_TOKEN_HEADER, "tok-uds-1")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let _ = ctrl.shutdown_tx.send(());
    ctrl.join_handle.await.unwrap().unwrap();
    assert!(
        !sock_path.exists(),
        "socket file should be removed on clean exit"
    );

    // RAII InflightGuard drain check.
    let dp = start_data_plane(Arc::clone(&engine)).await.unwrap();
    let guard = engine.inflight.enter();
    assert_eq!(engine.inflight.active(), 1);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(guard);
    });
    let start = tokio::time::Instant::now();
    let remaining = dp.shutdown_and_drain(Duration::from_secs(2)).await;
    assert_eq!(remaining, 0);
    assert!(start.elapsed() >= Duration::from_millis(60));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rotating_log_writer_persists_rotates_and_rejects_symlinks() {
    use proxy_daemon::log_file::RotatingLogWriter;
    use std::io::Write;

    let dir = std::env::temp_dir().join(format!(
        "kin-proxy-log-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let log_path = dir.join("egress-logs").join("egress.log");

    let mut writer = RotatingLogWriter::open(&log_path, Some(64), Some(2)).unwrap();
    for i in 0..6 {
        let line = format!("kin-proxy error line-{i} {}\n", "x".repeat(30));
        writer.write_all(line.as_bytes()).unwrap();
    }
    writer.flush().unwrap();
    drop(writer);

    let active = std::fs::read(&log_path).unwrap();
    let b1 = std::fs::read(dir.join("egress-logs").join("egress.log.1")).unwrap();
    let b2 = std::fs::read(dir.join("egress-logs").join("egress.log.2")).unwrap();
    assert!(!dir.join("egress-logs").join("egress.log.3").exists());
    assert!(!active.is_empty() && active.len() <= 64);
    assert!(!b1.is_empty() && !b2.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = dir.join("egress-logs").join("symlink.log");
        std::os::unix::fs::symlink(&log_path, &link).unwrap();
        assert!(RotatingLogWriter::open(&link, Some(64), Some(2)).is_err());
    }

    let _ = std::fs::remove_dir_all(&dir);
}
