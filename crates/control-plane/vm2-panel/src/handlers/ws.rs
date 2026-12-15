//! The four ticketed WebSockets (`/api/panel/vms/:id/shell`, `/api/panel/vms/:id/desktop/ws`,
//! `/api/panel/gemini/environments/:id/terminal/ws`, `/api/panel/cluster/nodes/:id/shell`).
//!
//! The framework burns the one-time ticket and upgrades; what happens on the socket belongs to
//! the slot / cluster / gemini packages behind [`WsAttach`]. A plain GET (no upgrade) falls through
//! to the panel 404 like in Node, where these paths only exist on `server.on('upgrade')`.

use super::RequestMeta;
use crate::auth::ws_ticket_rejected;
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::ws::shell::ShellAdmit;
use crate::ws::{TicketEntry, WsKind, classify_upgrade, desktop, node, shell, ticket_from_query};
use async_trait::async_trait;
use axum::Extension;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::{MethodRouter, get};

/// Attaches an upgraded Gemini environment terminal socket to its backend (G4).
#[async_trait]
pub trait WsAttach: Send + Sync {
    /// Called after the ticket was accepted and before upgrading; `Err(status)` refuses the
    /// upgrade (`rejectUpgrade(socket, 404|409|429, ...)`).
    async fn admit(&self, _entry: &TicketEntry, _query: &str) -> Result<(), http::StatusCode> {
        Ok(())
    }

    async fn attach(&self, entry: TicketEntry, query: String, socket: WebSocket);
}

/// Default: close immediately (no backend wired yet).
pub struct NoWsBackend;

#[async_trait]
impl WsAttach for NoWsBackend {
    async fn attach(&self, _entry: TicketEntry, _query: String, socket: WebSocket) {
        drop(socket);
    }
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/vms/:id/shell", get(upgrade)),
        (Method::Get, "/api/panel/vms/:id/desktop/ws", get(upgrade)),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/terminal/ws",
            get(upgrade),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/shell",
            get(upgrade),
        ),
    ]
}

fn reject_upgrade(status: http::StatusCode) -> Response {
    let mut res = Response::new(axum::body::Body::empty());
    *res.status_mut() = status;
    res.headers_mut().insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("close"),
    );
    res
}

async fn upgrade(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(ws) = ws else {
        return crate::routes::not_found_for(&meta.path);
    };
    let Some((kind, resource_id)) = classify_upgrade(&meta.path) else {
        return crate::routes::not_found_for(&meta.path);
    };
    // `if (gracefulShutdown.isShuttingDown()) socket.destroy()` (server.mjs:3228-3231).
    if state.lifecycle.is_shutting_down() {
        return reject_upgrade(http::StatusCode::SERVICE_UNAVAILABLE);
    }
    let query = meta.search.strip_prefix('?').unwrap_or("").to_owned();
    match kind {
        WsKind::SlotShell => {
            let size = match state.shell.admit(&state, &resource_id, &query) {
                ShellAdmit::Accept(size) => size,
                ShellAdmit::BadTicket => return ws_ticket_rejected(),
                ShellAdmit::Reject(code) => return reject_upgrade(status(code)),
            };
            let shell = state.shell.clone();
            ws.max_message_size(shell::MAX_MESSAGE)
                .on_upgrade(move |socket| shell::attach(shell, state, resource_id, size, socket))
        }
        WsKind::SlotDesktop => {
            match state.desktop.admit(&state, &resource_id, &query) {
                Ok(()) => {}
                Err(None) => return ws_ticket_rejected(),
                Err(Some(code)) => return reject_upgrade(status(code)),
            }
            let desktop = state.desktop.clone();
            ws.protocols([desktop::SUBPROTOCOL])
                .max_message_size(desktop::MAX_MESSAGE)
                .on_upgrade(move |socket| desktop::attach(desktop, state, resource_id, socket))
        }
        WsKind::ClusterShell => {
            // `manager.consumeShellTicket(ticket, id)` only; node state is checked on open.
            let ticket = ticket_from_query(Some(&query));
            if state
                .tickets
                .consume(&ticket, kind, &resource_id, state.now())
                .is_none()
            {
                return ws_ticket_rejected();
            }
            let q = |k: &str| shell::query_param(&query, k).map(serde_json::Value::String);
            let cols = shell::clamp_int(q("cols").as_ref(), 10, 500, 80) as u32;
            let rows = shell::clamp_int(q("rows").as_ref(), 5, 200, 24) as u32;
            let console = state.node_console.clone();
            ws.max_message_size(1 << 20).on_upgrade(move |socket| {
                node::attach(console, state, resource_id, cols, rows, socket)
            })
        }
        WsKind::GeminiTerminal => {
            let ticket = ticket_from_query(Some(&query));
            let Some(entry) = state
                .tickets
                .consume(&ticket, kind, &resource_id, state.now())
            else {
                return ws_ticket_rejected();
            };
            if let Err(status) = state.ws_attach.admit(&entry, &query).await {
                return reject_upgrade(status);
            }
            let attach = state.ws_attach.clone();
            ws.max_message_size(64 * 1024)
                .on_upgrade(move |socket| async move { attach.attach(entry, query, socket).await })
        }
    }
}

fn status(code: u16) -> http::StatusCode {
    http::StatusCode::from_u16(code).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR)
}
