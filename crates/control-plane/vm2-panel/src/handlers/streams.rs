//! `GET /api/panel/pool/stream` and `GET /api/panel/scheduler/events` (transport only; the data
//! comes from [`crate::streams`] hubs that other packages publish into).

use super::RequestMeta;
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::response::json;
use crate::routes::spec::Method;
use crate::sse::{SseOptions, sse_raw_response, sse_response};
use crate::state::PanelState;
use crate::streams::{
    TenantView, render_scheduler_event, scheduler_events_params, scheduler_lag_frame,
};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde_json::json;
use std::time::Duration;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/pool/stream", get(pool_stream)),
        (
            Method::Get,
            "/api/panel/scheduler/events",
            get(scheduler_events),
        ),
    ]
}

async fn pool_stream(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let identity = auth.identity();
    let tenant =
        (identity.role == PanelRole::User).then(|| TenantView::for_user(auth.user_id.as_deref()));
    let ticket = state.streams.register();
    let sub = state.pool_stream.subscribe(tenant);
    if let Some(ext) = state.extension.clone() {
        use futures_util::StreamExt;
        let policy = ext.clone();
        let subscriber = auth.clone();
        let stream = sub
            .into_stream()
            .take_while(move |_| std::future::ready(policy.pool_stream_open(&subscriber)))
            .filter_map(move |frame| {
                std::future::ready(crate::streams::pool::filter_frame(
                    ext.as_ref(),
                    &auth,
                    frame,
                ))
            });
        return sse_raw_response(ticket, stream);
    }
    sse_raw_response(ticket, sub.into_stream())
}

async fn scheduler_events(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(hub) = state.scheduler_events.clone() else {
        // `sendSchedulerError(res, new SchedulerUnavailableError(...))` (scheduler-client.mjs:61-75).
        let mut res = json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "ok": false,
                "error": {
                    "code": "scheduler_unavailable",
                    "message": "scheduler runtime is not available",
                    "retry_after_sec": 1,
                }
            }),
        );
        res.headers_mut().insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("1"),
        );
        return res;
    };
    let query = meta.search.strip_prefix('?').unwrap_or("");
    let (after, pool_filter) =
        scheduler_events_params(query, meta.headers.get_or_empty("last-event-id"));
    let clock = state.clock.clone();
    let lag_clock = state.clock.clone();
    let stream = match hub.hub.stream_with_lag(
        after.as_deref(),
        move |ev| render_scheduler_event(ev, pool_filter.as_deref(), clock()),
        move || scheduler_lag_frame(lag_clock()),
    ) {
        Ok(s) => s,
        Err(snapshot) => return json(StatusCode::CONFLICT, &snapshot.body()),
    };
    let ticket = state.streams.register();
    sse_response(
        ticket,
        stream,
        SseOptions {
            preamble: Some("connected".to_owned()),
            heartbeat: Duration::from_millis(state.stream_ping_ms),
            heartbeat_comment: "keep-alive".to_owned(),
            ..SseOptions::default()
        },
    )
}
