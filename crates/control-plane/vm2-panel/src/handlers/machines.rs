//! 机器 (`/api/panel/machines/*`, admin only by the ACL's default): plain Docker and KVM machines over
//! [`vm2_cluster::machines::Machines`]. Slow operations answer 202 with their background job; the
//! list reports its progress. Failures use the cluster routes' envelope (never the session-expiry
//! status).

use super::RequestMeta;
use super::cluster::{ClusterFailure, body, clamp_int, fail, query};
use super::p7util::deps_or_500;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, post};
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_cluster::ClusterResult;
use vm2_cluster::machines::Machines;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/machines/:host", get(list)),
        (Method::Post, "/api/panel/machines/:host", post(create)),
        (Method::Get, "/api/panel/machines/:host/usage", get(usage)),
        (Method::Get, "/api/panel/machines/:host/kvm", get(kvm)),
        (
            Method::Delete,
            "/api/panel/machines/:host/jobs/:job",
            delete(dismiss),
        ),
        (Method::Get, "/api/panel/machines/:host/:id/logs", get(logs)),
        (
            Method::Post,
            "/api/panel/machines/:host/:id/start",
            post(start),
        ),
        (
            Method::Post,
            "/api/panel/machines/:host/:id/stop",
            post(stop),
        ),
        (
            Method::Post,
            "/api/panel/machines/:host/:id/restart",
            post(restart),
        ),
        (
            Method::Post,
            "/api/panel/machines/:host/:id/resize",
            post(resize),
        ),
        (
            Method::Delete,
            "/api/panel/machines/:host/:id",
            delete(remove),
        ),
    ]
}

fn machines(state: &PanelState) -> Result<Arc<Machines>, Box<Response>> {
    deps_or_500(state)
        .and_then(|d| d.machines)
        .ok_or_else(|| Box::new(crate::p7::missing()))
}

fn answer(status: StatusCode, r: ClusterResult<Value>) -> Response {
    match r {
        Ok(v) => json(status, &ok(v)),
        Err(e) => fail(&ClusterFailure::new(e.status, &e.code, e.message)),
    }
}

macro_rules! or_return {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return *r,
        }
    };
}

async fn list(State(state): State<PanelState>, Path(host): Path<String>) -> Response {
    let m = or_return!(machines(&state));
    answer(StatusCode::OK, m.list(&host).await)
}

async fn usage(State(state): State<PanelState>, Path(host): Path<String>) -> Response {
    let m = or_return!(machines(&state));
    answer(StatusCode::OK, m.usage(&host).await)
}

async fn kvm(State(state): State<PanelState>, Path(host): Path<String>) -> Response {
    let m = or_return!(machines(&state));
    answer(StatusCode::OK, m.kvm(&host).await)
}

async fn create(State(state): State<PanelState>, Path(host): Path<String>, b: Body) -> Response {
    let m = or_return!(machines(&state));
    let b = or_return!(body(b).await);
    answer(StatusCode::ACCEPTED, m.create(&host, &b).await)
}

async fn logs(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Path((host, id)): Path<(String, String)>,
) -> Response {
    let m = or_return!(machines(&state));
    let tail = clamp_int(query(&meta, "tail").as_deref(), 1, 5000, 200);
    answer(StatusCode::OK, m.logs(&host, &id, tail).await)
}

async fn power(state: PanelState, (host, id): (String, String), action: &'static str) -> Response {
    let m = or_return!(machines(&state));
    answer(StatusCode::ACCEPTED, m.power(&host, &id, action).await)
}

async fn start(State(s): State<PanelState>, Path(p): Path<(String, String)>) -> Response {
    power(s, p, "start").await
}

async fn stop(State(s): State<PanelState>, Path(p): Path<(String, String)>) -> Response {
    power(s, p, "stop").await
}

async fn restart(State(s): State<PanelState>, Path(p): Path<(String, String)>) -> Response {
    power(s, p, "restart").await
}

async fn resize(
    State(state): State<PanelState>,
    Path((host, id)): Path<(String, String)>,
    b: Body,
) -> Response {
    let m = or_return!(machines(&state));
    let b = or_return!(body(b).await);
    answer(StatusCode::ACCEPTED, m.resize(&host, &id, &b).await)
}

async fn remove(
    State(state): State<PanelState>,
    Path((host, id)): Path<(String, String)>,
) -> Response {
    let m = or_return!(machines(&state));
    answer(StatusCode::ACCEPTED, m.remove(&host, &id).await)
}

async fn dismiss(
    State(state): State<PanelState>,
    Path((host, job)): Path<(String, String)>,
) -> Response {
    let m = or_return!(machines(&state));
    answer(
        StatusCode::OK,
        m.dismiss(&host, &job).map(|()| json!({ "id": job })),
    )
}
