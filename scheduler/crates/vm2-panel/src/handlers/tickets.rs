//! Ticket endpoints for the panel WebSockets (session-authenticated; the socket itself only
//! presents the one-time ticket):
//!
//! * `POST /api/panel/vms/:id/shell-ticket` — `panel-routes.mjs:6270-6287` + `slot-shell.mjs:333-349`
//! * `POST /api/panel/vms/:id/desktop-ticket` — `panel-routes.mjs:6264-6268` + `slot-desktop.mjs:358-377`
//! * `POST /api/panel/cluster/nodes/:id/shell-ticket` — `cluster-routes.mjs:223` +
//!   `cluster-manager.mjs:1228-1235`

use super::RequestMeta;
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::ws::console::Refusal;
use crate::ws::{MAX_TICKETS, TicketError, WsKind};
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use serde_json::{Value, json};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Post,
            "/api/panel/vms/:id/shell-ticket",
            post(slot_shell_ticket),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/desktop-ticket",
            post(slot_desktop_ticket),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/shell-ticket",
            post(cluster_shell_ticket),
        ),
    ]
}

/// `p.split('/')[4]` (raw segment, not URI-decoded, as Node passes it to `issueTicket`).
fn raw_segment(path: &str, idx: usize) -> String {
    path.split('/').nth(idx).unwrap_or("").to_owned()
}

fn refused(r: &Refusal) -> Response {
    let status = StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json(
        status,
        &json!({ "ok": false, "error": { "code": r.code, "message": r.message } }),
    )
}

/// `POST /api/panel/vms/:id/shell-ticket`.
async fn slot_shell_ticket(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    // `readBody(req, 1024).catch(() => ({}))`, then `body.login === true`.
    let body = read_json_body(body, 1024).await.unwrap_or(Value::Null);
    let login = body.get("login") == Some(&Value::Bool(true));
    let identity = auth.identity();
    let actor = identity
        .user
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| identity.role.as_str().to_owned());
    let vm_id = raw_segment(&meta.path, 4);
    match state.shell.issue_ticket(&state, &vm_id, login, &actor) {
        Ok((ticket, expires_in, cli_bin)) => {
            let mut data = json!({ "ticket": ticket, "expires_in": expires_in });
            if let Some(bin) = cli_bin.filter(|b| !b.is_empty()) {
                data["cli_bin"] = json!(bin);
            }
            json(StatusCode::OK, &ok(data))
        }
        Err(r) => refused(&r),
    }
}

/// `POST /api/panel/vms/:id/desktop-ticket`.
async fn slot_desktop_ticket(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let vm_id = raw_segment(&meta.path, 4);
    match state.desktop.issue_ticket(&state, &vm_id).await {
        Ok((ticket, expires_in)) => json(
            StatusCode::OK,
            &ok(json!({ "ticket": ticket, "expires_in": expires_in })),
        ),
        Err(r) => refused(&r),
    }
}

/// `POST /api/panel/cluster/nodes/:id/shell-ticket` (`fail(res, err)` envelope on refusal).
async fn cluster_shell_ticket(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let node_id = raw_segment(&meta.path, 5);
    if let Some(r) = state.node_console.check_node(&node_id).refusal() {
        let status = StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return json(
            status,
            &json!({ "ok": false, "error": { "type": "cluster", "code": r.code, "message": r.message } }),
        );
    }
    match state.tickets.issue(
        WsKind::ClusterShell,
        &node_id,
        Value::Null,
        None,
        state.now(),
    ) {
        Ok((ticket, expires_in)) => json(
            StatusCode::OK,
            &ok(json!({ "ticket": ticket, "expires_in": expires_in })),
        ),
        Err(TicketError::TooMany) => json(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "ok": false, "error": { "type": "cluster", "code": "shell_limit", "message": format!("终端 ticket 过多（{MAX_TICKETS}），请稍后再试") } }),
        ),
    }
}
