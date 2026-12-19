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
    TenantView, ViewerPolicyDecision, render_scheduler_event, scheduler_events_params,
    scheduler_lag_frame,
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
    let tenant = match identity.role {
        PanelRole::User => Some(TenantView::for_user(auth.user_id.as_deref())),
        PanelRole::PoolViewer => {
            // Refresh live scope before subscribing so `live_viewer_vm_ids` is populated.
            let _ = crate::pool_share::pool_viewer_scope(&state).await;
            let state_ref = state.clone();
            let stateless_claims = crate::pool_share::parse_stateless_pv_claims_ms(&auth.token);
            Some(TenantView::for_dynamic_viewer(
                "pool_viewer",
                std::sync::Arc::new(move || {
                    let now = state_ref.now();
                    if let Some((iat_ms, exp_ms)) = stateless_claims {
                        // P1-J: Fail closed (suspend) while cutoff is dirty/retrying.
                        if state_ref.pool_share.is_cutoff_dirty() {
                            crate::pool_share::spawn_cutoff_retry(state_ref.clone());
                            return ViewerPolicyDecision::Suspend;
                        }
                        let nb = state_ref.pool_share.current_not_before_ms();
                        // P1-6: Match stateless verification cutoff (`<=`, `pool_viewer.rs:94`).
                        if (nb > 0 && iat_ms <= nb) || now >= exp_ms {
                            return ViewerPolicyDecision::Revoked;
                        }
                    }
                    // P1-6 / P1-J: NEVER serve stale old `live_viewer_vm_ids` while scope is
                    // dirty or expired! Suspend delivery and trigger single-flight reload.
                    if state_ref.pool_share.is_scope_dirty()
                        || state_ref.pool_share.is_scope_expired(now)
                    {
                        if state_ref.pool_share.try_begin_bg_refresh() {
                            let st = state_ref.clone();
                            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                                handle.spawn(async move {
                                    let _ = crate::pool_share::pool_viewer_scope(&st).await;
                                    st.pool_share.end_bg_refresh();
                                    st.pool_stream.enforce_viewer_policies();
                                    st.pool_stream.notify_seat_change();
                                });
                            } else {
                                state_ref.pool_share.end_bg_refresh();
                            }
                        }
                        return ViewerPolicyDecision::Suspend;
                    }
                    ViewerPolicyDecision::Allow(state_ref.pool_share.current_live_viewer_vm_ids())
                }),
            ))
        }
        PanelRole::GeminiViewer => {
            let state_ref = state.clone();
            let stateless_claims = crate::pool_share::parse_stateless_pv_claims_ms(&auth.token);
            let empty = std::sync::Arc::new(std::collections::HashSet::new());
            Some(TenantView::for_dynamic_viewer(
                "gemini_viewer",
                std::sync::Arc::new(move || {
                    let now = state_ref.now();
                    if let Some((iat_ms, exp_ms)) = stateless_claims {
                        // P1-J: Fail closed (suspend) while cutoff is dirty/retrying.
                        if state_ref.pool_share.is_cutoff_dirty() {
                            crate::pool_share::spawn_cutoff_retry(state_ref.clone());
                            return ViewerPolicyDecision::Suspend;
                        }
                        let nb = state_ref.pool_share.current_not_before_ms();
                        // P1-6: Match stateless verification cutoff (`<=`, `pool_viewer.rs:94`).
                        if (nb > 0 && iat_ms <= nb) || now >= exp_ms {
                            return ViewerPolicyDecision::Revoked;
                        }
                    }
                    ViewerPolicyDecision::Allow(std::sync::Arc::clone(&empty))
                }),
            ))
        }
        PanelRole::Admin | PanelRole::Super => None,
    };
    let ticket = state.streams.register();
    let sub = state.pool_stream.subscribe(tenant);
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
        },
    )
}
