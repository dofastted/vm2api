//! Small fixed-answer slot routes.

use crate::response::json;
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use serde_json::json;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(
        Method::Post,
        "/api/panel/vms/:id/update-claude-code",
        post(update_claude_code),
    )]
}

/// `POST /api/panel/vms/:id/update-claude-code` (panel-routes.mjs:7479-7488): the Claude CLI
/// runtime was removed; the route answers a fixed 410 for every slot id.
async fn update_claude_code() -> Response {
    json(
        StatusCode::GONE,
        &json!({
            "ok": false,
            "error": {
                "code": "claude_cli_removed",
                "message": "Claude CLI runtime was replaced by the Go slot worker; build and roll out the worker instead",
            }
        }),
    )
}
