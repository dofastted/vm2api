use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use super::*;

#[derive(Default)]
struct Panel {
    limited: AtomicUsize,
    health_delay: Duration,
    upgrade: Value,
}

async fn serve(panel: Arc<Panel>) -> SlotEnv {
    let app = Router::new()
        .route(
            "/health",
            get(|State(p): State<Arc<Panel>>| async move {
                tokio::time::sleep(p.health_delay).await;
                "ok"
            }),
        )
        .route(
            "/api/panel/version",
            get(|State(p): State<Arc<Panel>>| async move {
                Json(
                    json!({ "ok": true, "data": { "current_tag": "v9.0.0", "upgrade":p.upgrade } }),
                )
            }),
        )
        .route(
            "/api/panel/vms",
            get(|State(p): State<Arc<Panel>>| async move {
                if p.limited
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "0")]).into_response();
                }
                let items = json!([
                    { "id": "vm-ok", "status": "running" },
                    { "id": "vm-codex", "status": "running" },
                    { "id": "vm-down", "status": "running" },
                    { "id": "vm-off", "status": "stopped" },
                ]);
                Json(json!({ "data": { "items": items } })).into_response()
            }),
        )
        .route(
            "/api/panel/vms/{id}",
            get(|Path(id): Path<String>| async move {
                if matches!(id.as_str(), "vm-deleted" | "vm-unknown") {
                    let code = if id == "vm-deleted" {
                        "vm_not_found"
                    } else {
                        "not_found"
                    };
                    return (StatusCode::NOT_FOUND, Json(json!({"error":{"code":code}})))
                        .into_response();
                }
                let kernel = match id.as_str() {
                    "vm-ok" => json!({ "rust_health": { "status": 200, "healthy": true } }),
                    "vm-codex" => json!({ "codex_health": { "status": 200 } }),
                    "vm-down" => {
                        json!({ "rust_health": { "status": 200, "process_up": false } })
                    }
                    _ => Value::Null,
                };
                Json(json!({ "data": { "kernel": kernel } })).into_response()
            }),
        )
        .with_state(panel);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = SlotEnv::empty()
        .with("PORT", &listener.local_addr().unwrap().port().to_string())
        .with("KIN_RATE_REFILL", "1000");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    env
}

#[tokio::test]
async fn maintenance_recovery_skips_only_confirmed_deletions() {
    let env = serve(Arc::new(Panel::default())).await;
    let verify = |baseline| verify_recovery(&env, "v9.0.0", "v9.0.1", baseline);
    for id in ["vm-unknown", "vm-down", "vm-off"] {
        assert!(
            verify_recovery(&env, "v9.0.0", "v9.0.1", &json!([id]).to_string())
                .await
                .is_err(),
            "{id}"
        );
    }
    assert!(
        verify_recovery(&env, "v8.0.0", "v8.0.1", "[]")
            .await
            .is_err()
    );
    assert_eq!(verify(r#"["vm-deleted","vm-ok"]"#).await, Ok(()));
    assert!(verify(r#"["vm-deleted","vm-down"]"#).await.is_err());
    assert!(
        probe(
            &env,
            Mode::Verify {
                tag: "v9.0.0",
                baseline: r#"["vm-deleted"]"#
            }
        )
        .await
        .is_err()
    );
    let running = serve(Arc::new(Panel {
        upgrade: json!({"state":"running"}),
        ..Panel::default()
    }))
    .await;
    assert!(
        verify_recovery(&running, "v9.0.0", "v9.0.1", "[]")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn maintenance_probe_uses_panel_auth_and_preserves_admin_and_health_routes() {
    use crate::{
        GatewayHttpState, GatewayRole, HandoverCoordinator, RouteOwnership,
        maintenance::Maintenance,
    };
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use vm2_panel::handlers::release::{OfflineRelease, ReleaseDeps};
    use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers};
    use vm2_panel::{Env, PanelConfig, PanelStateBuilder};

    let dir = std::env::temp_dir().join(format!("probe-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("VERSION"), "9.0.0").unwrap();
    let panel = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([("VM2API_API_KEY", "test-master-key")])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .release(Arc::new(ReleaseDeps::new(
        dir.clone(),
        dir.clone(),
        &|_| None,
        Arc::new(OfflineRelease),
    )))
    .build();
    let routes = Arc::new(RouteOwnership::embedded_default());
    let gate = Arc::new(
        Maintenance::open(
            &dir,
            Arc::new(scheduler_core::SchedulerEngine::new(Default::default())),
            routes.clone(),
            false,
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = SlotEnv::empty().with("PORT", &listener.local_addr().unwrap().port().to_string());
    let panel = gate.clone().wrap(vm2_panel::panel_app(panel));
    let server = tokio::spawn(async move { axum::serve(listener, panel).await.unwrap() });
    let drain = Mode::Drain {
        target: "v9.0.1",
        baseline: "[]",
        owner: "upgrade",
    };
    assert!(probe(&env, drain).await.is_err());
    assert!(gate.admit().is_ok());
    let env = env.with("VM2API_API_KEY", "test-master-key");
    assert_eq!(probe(&env, drain).await, Ok(None));
    let info = Reader::new(&env)
        .unwrap()
        .json("/api/panel/version")
        .await
        .unwrap();
    assert_eq!(info["maintenance"]["mode"], "upgrade");
    assert_eq!(info["maintenance"]["in_flight"], 0);
    let router = gate
        .clone()
        .wrap(crate::build_gateway_router(GatewayHttpState::new(
            Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            None,
        )));
    for path in ["/health", "/healthz"] {
        assert_eq!(
            router
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            200
        );
    }
    for route in routes
        .manifest()
        .entries()
        .iter()
        .filter(|entry| entry.group == "inference")
    {
        for path in std::iter::once(&route.path).chain(&route.aliases) {
            if matches!(
                path.as_str(),
                "/v1/usage" | "/v1/me/usage" | "/v1/me/quota" | "/api/usage/token"
            ) {
                continue;
            }
            let method = if route.method == "WS" {
                "GET"
            } else {
                &route.method
            };
            let uri = path
                .replace("{model}", "example")
                .replace(":call_id", "call");
            let req = Request::builder()
                .method(method)
                .uri(&uri)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), 503, "{method} {uri}");
            assert_eq!(response.headers()["retry-after"], "600");
        }
    }
    assert_eq!(
        probe(&env, Mode::Resume { owner: "upgrade" }).await,
        Ok(None)
    );
    assert!(gate.admit().is_ok());
    assert_eq!(probe(&env, drain).await, Ok(None));
    let gateway = Gateway::new(&env).unwrap();
    let force = json!({"maintenance":"force_resume","confirm":true,"force_confirm":true,"helper_state":"failed"});
    let path = "/api/panel/update";
    let timeout = Duration::from_secs(2);
    assert!(matches!(
        gateway.post(path, &force, timeout).await,
        Err(ApiError::Refused { status: 409, .. })
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1801)).await;
    tokio::time::resume();
    assert!(gate.admit().is_err());
    assert!(
        gateway
            .post(
                path,
                &json!({"maintenance":"force_resume","confirm":true}),
                timeout
            )
            .await
            .is_err()
    );
    assert!(gateway.post(path, &force, timeout).await.is_ok());
    assert!(gate.admit().is_ok());
    assert!(!dir.join("panel-upgrade.json").exists());
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_snapshot_lists_the_running_slots_with_a_healthy_kernel() {
    let panel = Arc::new(Panel::default());
    panel.limited.store(1, Ordering::SeqCst);
    let env = serve(panel).await;
    let healthy = probe(&env, Mode::Snapshot).await.unwrap().unwrap();
    assert_eq!(healthy, ["vm-ok", "vm-codex"]);
}

#[tokio::test]
async fn verify_needs_the_target_version_and_the_baseline_slots() {
    for (exit_code, allowed) in [(1, false), (75, true)] {
        let env = serve(Arc::new(Panel {
            upgrade: json!({"state":"failed", "exit_code":exit_code}),
            ..Panel::default()
        }))
        .await;
        assert_eq!(
            verify_recovery(&env, "v8.0.0", "v9.0.0", "[]")
                .await
                .is_ok(),
            allowed
        );
    }
    let env = serve(Arc::new(Panel::default())).await;
    assert!(
        verify_recovery(&env, "v9.0.0", "v9.0.1", r#"["vm-ok"]"#)
            .await
            .is_ok()
    );
    assert!(
        verify_recovery(&env, "v9.0.0", "v9.0.1", r#"["vm-down"]"#)
            .await
            .is_err()
    );
    assert!(
        verify_recovery(&env, "v8.0.0", "v9.0.1", "[]")
            .await
            .is_err()
    );
    let verify = |tag, baseline| probe(&env, Mode::Verify { tag, baseline });
    assert_eq!(verify("v9.0.0", r#"["vm-ok"]"#).await, Ok(None));
    assert_eq!(
        verify("v9.0.1", "[]").await.unwrap_err(),
        "Backend still at v9.0.0"
    );
    assert_eq!(
        verify("v9.0.0", r#"["vm-ok","vm-down"]"#)
            .await
            .unwrap_err(),
        "Previously healthy slot vm-down failed kernel verification"
    );
}

#[tokio::test]
async fn verify_waits_as_long_as_the_script_for_the_health_answer() {
    let env = serve(Arc::new(Panel {
        health_delay: Duration::from_millis(2500),
        ..Panel::default()
    }))
    .await;
    let mode = Mode::Verify {
        tag: "v9.0.0",
        baseline: "[]",
    };
    assert_eq!(probe(&env, mode).await, Ok(None));
}

#[test]
fn the_probe_only_asks_the_local_port() {
    assert!(ENV_KEYS.contains(&"HOST"));
    assert!(!ENV_KEYS.contains(&"KIN_AUTO_SYNC_BASE"));
    assert!(!vm2_slot::env::SLOT_ENV_KEYS.contains(&"KIN_AUTO_SYNC_BASE"));
}

#[test]
fn a_wrong_shape_is_a_usage_error() {
    for args in [&[][..], &["snapshot"], &["verify", "v1"], &["other", "v1"]] {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(run(&args), 64, "{args:?}");
    }
}

#[test]
fn every_environment_key_the_command_reads_is_captured() {
    let source = include_str!("../upgrade_probe.rs");
    let captured: Vec<&str> = ENV_KEYS
        .iter()
        .chain(vm2_slot::env::SLOT_ENV_KEYS)
        .copied()
        .collect();
    for tail in source.split("env.trimmed(\"").skip(1) {
        let key = tail.split('"').next().unwrap();
        assert!(captured.contains(&key), "{key} is read but not captured");
    }
}
