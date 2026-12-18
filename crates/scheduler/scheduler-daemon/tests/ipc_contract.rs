//! The scheduler's internal HTTP API as declared in `contracts/scheduler-ipc.json`.
//!
//! The manifest is shared with the Node client test (`legacy-node/test/unit/scheduler-ipc-contract.test.mjs`);
//! this side proves the real router serves exactly the endpoints the manifest says it does.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_daemon::auth::INTERNAL_TOKEN_HEADER;
use scheduler_daemon::router::build_router;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const CONTRACT: &str = include_str!("../../../../contracts/scheduler-ipc.json");
const ROUTER_SOURCE: &str = include_str!("../src/router.rs");

#[derive(Deserialize)]
struct Contract {
    endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
struct Endpoint {
    name: String,
    method: String,
    path: String,
    served_on: Vec<String>,
}

fn base_endpoints() -> Vec<Endpoint> {
    let contract: Contract = serde_json::from_str(CONTRACT).expect("contract parses");
    contract
        .endpoints
        .into_iter()
        .filter(|e| e.served_on.iter().any(|s| s == "scheduler_uds"))
        .collect()
}

async fn status(app: &axum::Router, method: &str, path: &str) -> StatusCode {
    let req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(INTERNAL_TOKEN_HEADER, TOKEN)
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

fn app() -> axum::Router {
    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    build_router(engine, Arc::new(TOKEN.to_owned()))
}

#[tokio::test]
async fn every_declared_scheduler_endpoint_is_routed_with_exactly_its_methods() {
    let app = app();
    let endpoints = base_endpoints();
    assert!(
        endpoints.len() >= 17,
        "manifest lost endpoints: {}",
        endpoints.len()
    );
    let methods_for = |path: &str| -> BTreeSet<String> {
        endpoints
            .iter()
            .filter(|e| e.path == path)
            .map(|e| e.method.clone())
            .collect()
    };
    for e in &endpoints {
        let got = status(&app, &e.method, &e.path).await;
        assert!(
            got != StatusCode::NOT_FOUND && got != StatusCode::METHOD_NOT_ALLOWED,
            "{} {} ({}) is declared but the router answered {got}",
            e.method,
            e.path,
            e.name
        );
        // A method the manifest does not list for this path must be refused.
        let declared = methods_for(&e.path);
        for other in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            if declared.contains(other) {
                continue;
            }
            assert_eq!(
                status(&app, other, &e.path).await,
                StatusCode::METHOD_NOT_ALLOWED,
                "{other} {} is not declared but is routed",
                e.path
            );
        }
    }
    assert_eq!(
        status(&app, "GET", "/internal/v1/not-in-the-manifest").await,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn the_router_source_has_no_route_the_manifest_does_not_declare() {
    let in_source: BTreeSet<String> = ROUTER_SOURCE
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let rest = l
                .strip_prefix(".route(\"")
                .or_else(|| l.strip_prefix("\""))?;
            let end = rest.find('"')?;
            let path = &rest[..end];
            path.starts_with("/internal/v1/").then(|| path.to_owned())
        })
        .collect();
    let declared: BTreeSet<String> = base_endpoints().into_iter().map(|e| e.path).collect();
    assert_eq!(
        in_source, declared,
        "router.rs routes and contracts/scheduler-ipc.json disagree"
    );
}
