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
    /// `GET /vms` answers 429 this many times first.
    limited: AtomicUsize,
    /// `/health` takes this long, as a gateway still warming up after the swap.
    health_delay: Duration,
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
            get(|| async { Json(json!({ "ok": true, "data": { "current_tag": "v9.0.0" } })) }),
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
                let kernel = match id.as_str() {
                    "vm-ok" => json!({ "rust_health": { "status": 200, "healthy": true } }),
                    "vm-codex" => json!({ "codex_health": { "status": 200 } }),
                    "vm-down" => {
                        json!({ "rust_health": { "status": 200, "process_up": false } })
                    }
                    _ => Value::Null,
                };
                Json(json!({ "data": { "kernel": kernel } }))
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
async fn a_snapshot_lists_the_running_slots_with_a_healthy_kernel() {
    let panel = Arc::new(Panel::default());
    panel.limited.store(1, Ordering::SeqCst);
    let env = serve(panel).await;
    let healthy = probe(&env, Mode::Snapshot).await.unwrap().unwrap();
    assert_eq!(healthy, ["vm-ok", "vm-codex"]);
}

#[tokio::test]
async fn verify_needs_the_target_version_and_the_baseline_slots() {
    let env = serve(Arc::new(Panel::default())).await;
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

/// The script asked the local port only; another base would verify some other server.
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
