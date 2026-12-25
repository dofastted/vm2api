//! `POST /codex/batch/preview` and `GET /codex/batch/capacity`: what the batch onboarding page needs
//! before it creates slots. Slots, credentials and boots go through the single-slot routes.

use super::authlink::codex_err_response;
use super::port::CodexCredError;
use super::{commit_ctx, ok};
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::handlers::slots::list::query_param;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

/// 200 account files with three JWTs each, JSON-escaped once more.
const PREVIEW_BODY_MAX: usize = 8 * 1024 * 1024;

fn answer(res: Result<Value, CodexCredError>) -> Response {
    match res {
        Ok(data) => ok(data),
        Err(e) => codex_err_response(e),
    }
}

/// `POST /api/panel/codex/batch/preview`.
pub async fn preview(State(state): State<PanelState>, body: Body) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, PREVIEW_BODY_MAX).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    answer(cx.rt.codex_batch_preview(&body).await)
}

/// `GET /api/panel/codex/batch/capacity?proxy_id=`.
pub async fn capacity(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let proxy_id = query_param(&meta.search, "proxy_id").filter(|s| !s.is_empty());
    answer(cx.rt.codex_batch_capacity(proxy_id.as_deref()).await)
}
