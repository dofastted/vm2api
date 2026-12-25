use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;

use super::*;

#[derive(Default)]
struct Panel {
    /// `GET /vms` answers 503 this many times first.
    starting: AtomicUsize,
    telemetry: Mutex<Value>,
    /// The kernel sync reports a failed slot, which the server answers with 400.
    sync_fails: std::sync::atomic::AtomicBool,
    calls: Mutex<Vec<(String, Value)>>,
    egress: Mutex<Value>,
}

impl Panel {
    fn note(&self, path: &str, body: Value) {
        self.calls.lock().push((path.to_owned(), body));
    }
}

async fn serve(panel: Arc<Panel>) -> String {
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/api/panel/vms",
            get(|State(p): State<Arc<Panel>>| async move {
                if p.starting
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "ok": false })),
                    );
                }
                p.note("vms", Value::Null);
                let items = json!([{ "id": "vm-a", "node_id": "n1" }, { "id": "vm-b" }]);
                (StatusCode::OK, Json(json!({ "data": { "items": items } })))
            }),
        )
        .route(
            "/api/panel/cluster/nodes",
            get(|State(p): State<Arc<Panel>>| async move {
                p.note("nodes", Value::Null);
                Json(json!({ "data": { "items": [{ "id": "n1", "link": { "state": "ready" } }] } }))
            }),
        )
        .route(
            "/api/panel/wrap-cli/sync",
            post(
                |State(p): State<Arc<Panel>>, Json(body): Json<Value>| async move {
                    p.note("sync", body);
                    let ok = !p.sync_fails.load(Ordering::SeqCst);
                    let status = if ok {
                        StatusCode::OK
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    let data = json!({ "ok": ok, "total": 1, "ok_count": u64::from(ok),
                        "items": [{ "id": "vm-a", "ok": ok, "kernel_changed": ok }] });
                    (status, Json(json!({ "ok": true, "data": data })))
                },
            ),
        )
        .route(
            "/api/panel/vms/fleet-update",
            post(
                |State(p): State<Arc<Panel>>, Json(body): Json<Value>| async move {
                    p.note("telemetry", body);
                    Json(json!({ "data": p.telemetry.lock().clone() }))
                },
            ),
        )
        .route(
            "/api/panel/proxies/refresh-helpers",
            post(|State(p): State<Arc<Panel>>| async move {
                p.note("egress", Value::Null);
                let report = p.egress.lock().clone();
                let idle = json!({ "ok": true, "items": [] });
                Json(json!({ "data": if report.is_null() { idle } else { report } }))
            }),
        )
        .route(
            "/api/panel/fleet/reconcile",
            post(
                |State(p): State<Arc<Panel>>, Json(body): Json<Value>| async move {
                    p.note("reconcile", body);
                    Json(json!({ "data": { "ok": true, "summary": { "failed": 0 },
                        "items": [
                            { "id": "vm-a", "action": "needs_recreate", "deferred": true },
                            { "id": "vm-b", "action": "skip", "deferred": true, "reason": "slot_status_unsupported" }
                        ] } }))
                },
            ),
        )
        .with_state(panel);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn env(base: &str) -> SlotEnv {
    SlotEnv::empty()
        .with("KIN_AUTO_SYNC_BASE", base)
        .with("VM2API_API_KEY", "sk-test")
        .with("KIN_FLEET_POLL_MS", "5")
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

fn cli(list: &[&str]) -> Cli {
    parse(&args(list), &SlotEnv::empty()).unwrap().unwrap()
}

#[test]
fn the_arguments_of_the_old_scripts_are_accepted() {
    let reconcile = cli(&[
        "/opt/vm2api",
        "--reconcile",
        "--dry-run",
        "--pull-crag",
        "--recreate-outdated",
        "--crag-tag=v1",
        "--components=crag,telemetry",
    ]);
    assert!(reconcile.reconcile && reconcile.dry_run && reconcile.recreate_outdated);
    assert_eq!(reconcile.components, ["crag", "telemetry"]);
    assert_eq!(cli(&["/srv/x/", "2"]).concurrency, 2);
    assert_eq!(cli(&["/srv/x/", "2"]).root, "/srv/x");
    assert!(parse(&args(&["--nope"]), &SlotEnv::empty()).is_err());
}

#[tokio::test]
async fn refresh_waits_for_the_panel_then_syncs_kernels_and_telemetry() {
    let panel = Arc::new(Panel::default());
    panel.starting.store(2, Ordering::SeqCst);
    // A refused launch policy and a slot without telemetry support are not failures.
    *panel.telemetry.lock() = json!({ "items": [
        { "id": "vm-a", "ok": false, "code": "telemetry_not_ready" },
        { "id": "vm-b", "ok": false, "code": "telemetry_unsupported" },
    ] });
    let base = serve(panel.clone()).await;

    let done = execute(&cli(&[]), &env(&base)).await.unwrap();

    assert!(done.ok, "{}", done.report);
    assert_eq!(done.warnings.len(), 2, "{:?}", done.warnings);
    assert_eq!(done.report["kernel_sync"]["ok_count"], 1);
    let calls = panel.calls.lock();
    let paths: Vec<&str> = calls.iter().map(|(p, _)| p.as_str()).collect();
    // A helper that is still the Go program only changes when something rebuilds it.
    assert_eq!(paths, ["vms", "nodes", "sync", "telemetry", "egress"]);
    assert_eq!(calls[2].1, json!({ "restart": true }));
    assert_eq!(
        calls[3].1,
        json!({ "action": "telemetry", "concurrency": 4 })
    );
}

#[tokio::test]
async fn a_failed_kernel_sync_still_refreshes_telemetry_and_fails() {
    let panel = Arc::new(Panel::default());
    panel.sync_fails.store(true, Ordering::SeqCst);
    *panel.telemetry.lock() = json!({ "items": [] });
    let base = serve(panel.clone()).await;

    let done = execute(&cli(&[]), &env(&base)).await.unwrap();

    assert!(!done.ok);
    assert_eq!(done.report["kernel_sync"]["ok"], false);
    assert!(panel.calls.lock().iter().any(|(p, _)| p == "telemetry"));
}

#[tokio::test]
async fn a_slot_level_telemetry_failure_fails_the_refresh() {
    let panel = Arc::new(Panel::default());
    *panel.telemetry.lock() =
        json!({ "items": [{ "id": "vm-a", "ok": false, "code": "telemetry_sync_failed" }] });
    let base = serve(panel).await;

    assert!(!execute(&cli(&[]), &env(&base)).await.unwrap().ok);
}

#[tokio::test]
async fn an_egress_helper_that_fails_to_switch_fails_the_refresh_by_name() {
    let panel = Arc::new(Panel::default());
    *panel.telemetry.lock() = json!({ "items": [] });
    *panel.egress.lock() = json!({ "ok": false, "items": [
        { "proxy_id": "px-1", "result": "replaced", "ms": 900 },
        { "proxy_id": "px-2", "result": "failed", "error": "no answer" },
        { "proxy_id": "px-3", "result": "not_attempted" },
    ] });
    let base = serve(panel).await;

    let done = execute(&cli(&[]), &env(&base)).await.unwrap();

    assert!(!done.ok);
    let text = done.warnings.join("\n");
    assert!(
        text.contains("px-2") && text.contains("no answer"),
        "{text}"
    );
    assert!(text.contains("px-3"), "{text}");
}

#[tokio::test]
async fn a_lost_egress_answer_keeps_the_slot_reports() {
    let panel = Arc::new(Panel::default());
    *panel.telemetry.lock() = json!({ "items": [] });
    // Not an object: the client cannot read it as a report.
    *panel.egress.lock() = json!("gone");
    let base = serve(panel).await;

    let done = execute(&cli(&[]), &env(&base)).await.unwrap();

    assert!(!done.ok);
    assert_eq!(done.report["kernel_sync"]["ok_count"], 1);
}

#[tokio::test]
async fn a_reconcile_preview_skips_node_links_and_reports_deferred_slots() {
    let panel = Arc::new(Panel::default());
    let base = serve(panel.clone()).await;

    let done = execute(&cli(&["--reconcile", "--dry-run"]), &env(&base))
        .await
        .unwrap();

    assert!(done.ok);
    assert!(done.warnings[0].ends_with("vm-a"), "{:?}", done.warnings);
    let calls = panel.calls.lock();
    let paths: Vec<&str> = calls.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["vms", "reconcile"]);
    assert_eq!(calls[1].1["dry_run"], true);
    assert!(calls[1].1.get("components").is_none());
}

#[tokio::test]
async fn no_key_changes_nothing() {
    let panel = Arc::new(Panel::default());
    let base = serve(panel.clone()).await;
    let env = SlotEnv::empty().with("KIN_AUTO_SYNC_BASE", &base);

    assert!(execute(&cli(&[]), &env).await.is_err());
    assert!(panel.calls.lock().is_empty());
}

/// `SlotEnv::from_process` keeps only the slot layer's keys: anything else read here must be listed.
#[test]
fn every_environment_key_the_command_reads_is_captured() {
    let source = include_str!("../fleet_services.rs");
    for part in source
        .split("env.trimmed(\"")
        .skip(1)
        .chain(source.split("millis(env, \"").skip(1))
    {
        let key = part.split('"').next().unwrap();
        assert!(ENV_KEYS.contains(&key), "{key} is not captured");
    }
}
