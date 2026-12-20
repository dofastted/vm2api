//! 设置 + 通知 groups: `GET` / `PUT /api/panel/routing` and the 7 notify routes.
//!
//! Ports panel-routes.mjs:11123-11141, :11178-11197 (routing) and :11428-11590 (notify) over
//! [`crate::routing::RoutingRuntime`] and [`crate::notify::NotifyService`].

use crate::body::{read_finite_json_body, read_json_body, read_json_body_or_empty};
use crate::p5::unavailable;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::routing::js::*;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post, put};
use http::StatusCode;
use serde_json::{Value, json};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/routing", get(routing_get)),
        (Method::Put, "/api/panel/routing", put(routing_put)),
        (Method::Get, "/api/panel/notify", get(notify_get)),
        (
            Method::Get,
            "/api/panel/notify/efficiency",
            get(notify_efficiency),
        ),
        (
            Method::Get,
            "/api/panel/notify/deliveries",
            get(notify_deliveries),
        ),
        (
            Method::Post,
            "/api/panel/notify/preview",
            post(notify_preview),
        ),
        (
            Method::Post,
            "/api/panel/notify/send-report",
            post(notify_send_report),
        ),
        (Method::Post, "/api/panel/notify/check", post(notify_check)),
        (Method::Post, "/api/panel/notify/test", post(notify_test)),
    ]
}

fn store_failed(e: &vm2_store::StoreError) -> Response {
    tracing::warn!(error = %e, "panel settings route store failure");
    crate::response::internal_error()
}

/// `GET /api/panel/routing`.
async fn routing_get(State(state): State<PanelState>) -> Response {
    let Some(rt) = state.p5.as_ref().and_then(|d| d.routing.clone()) else {
        return unavailable();
    };
    json(StatusCode::OK, &rt.view().await)
}

/// `PUT /api/panel/routing`.
async fn routing_put(State(state): State<PanelState>, body: Body) -> Response {
    let Some(rt) = state.p5.as_ref().and_then(|d| d.routing.clone()) else {
        return unavailable();
    };
    let body = match read_finite_json_body(body, rt.max_body_bytes as usize).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    match rt.put(body).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(r) => json(
            StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_REQUEST),
            &r.body,
        ),
    }
}

fn notify(state: &PanelState) -> Option<std::sync::Arc<crate::notify::NotifyService>> {
    state.p5.as_ref().and_then(|d| d.notify.clone())
}

/// `GET /api/panel/notify`.
async fn notify_get(State(state): State<PanelState>) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    match n.status().await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => store_failed(&e),
    }
}

/// `GET /api/panel/notify/efficiency?range=`.
async fn notify_efficiency(
    State(state): State<PanelState>,
    Extension(meta): Extension<super::RequestMeta>,
) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    let q = crate::usage::Query::from_meta(&meta);
    let range = q.non_empty("range").unwrap_or("24h").to_owned();
    if n.backend.as_ref().and_then(|b| b.monitor_state()).is_none() {
        return json(
            StatusCode::OK,
            &ok(json!({
                "range": range, "kpi": null, "series": [], "by_decision": [], "by_event_type": [],
                "by_platform": [], "active_incidents": [],
            })),
        );
    }
    match n.store.notify_audit().get_efficiency(&range, None).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => store_failed(&e),
    }
}

/// `GET /api/panel/notify/deliveries`.
async fn notify_deliveries(
    State(state): State<PanelState>,
    Extension(meta): Extension<super::RequestMeta>,
) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    if n.backend.as_ref().and_then(|b| b.monitor_state()).is_none() {
        return json(
            StatusCode::OK,
            &ok(json!({ "items": [], "next_cursor": null, "has_more": false })),
        );
    }
    let q = crate::usage::Query::from_meta(&meta);
    let s_ = |k: &str| q.non_empty(k).map(str::to_owned);
    let f = vm2_store::repos::notify_audit::DeliveryFilter {
        decision: s_("decision"),
        category: s_("category"),
        channel: s_("channel"),
        limit: Some(q.non_empty("limit").map_or(50.0, crate::config::js_number)),
        cursor: s_("cursor"),
    };
    match n.store.notify_audit().list_deliveries(&f).await {
        Ok(p) => json(
            StatusCode::OK,
            &ok(serde_json::to_value(&p).unwrap_or(Value::Null)),
        ),
        Err(e) => store_failed(&e),
    }
}

fn bad(code: &str, message: &str) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": code, "message": message } }),
    )
}

/// `String(body?.type || 'daily').toLowerCase()`.
fn kind_of(body: &Value) -> String {
    lower(&str_truthy_or(prop(Some(body), "type"), "daily"))
}

fn no_monitor() -> Response {
    // Node with no monitor throws `Cannot read properties of null` here (500).
    crate::response::internal_error()
}

/// `POST /api/panel/notify/preview`.
async fn notify_preview(State(state): State<PanelState>, body: Body) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let kind = kind_of(&body);
    if !["daily", "weekly", "monthly", "incident", "recovery"].contains(&kind.as_str()) {
        return bad(
            "invalid_preview_type",
            "预览类型仅支持 daily / weekly / monthly / incident / recovery",
        );
    }
    let Some(b) = n.backend.clone() else {
        return no_monitor();
    };
    match b.preview(&n.config(), &kind).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(m) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "type": "internal_error", "code": "notify_preview_failed", "message": slice16(&m, 180) } }),
        ),
    }
}

/// `POST /api/panel/notify/send-report`.
async fn notify_send_report(State(state): State<PanelState>, body: Body) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let kind = kind_of(&body);
    if !["daily", "weekly", "monthly"].contains(&kind.as_str()) {
        return bad(
            "invalid_report_type",
            "报表类型仅支持 daily / weekly / monthly",
        );
    }
    let Some(b) = n.backend.clone() else {
        return no_monitor();
    };
    match b.send_report(&n.config(), &kind).await {
        Ok(r) if is_true(r.get("ok")) => json(StatusCode::OK, &ok(r)),
        Ok(r) => {
            let msg = if truthy(r.get("error")) {
                to_js_string(r.get("error"))
            } else {
                "发送报表失败，请先启用并配置至少一个通知渠道".into()
            };
            bad("notify_report_failed", &msg)
        }
        Err(m) => bad("notify_report_failed", &slice16(&m, 180)),
    }
}

/// `POST /api/panel/notify/check`.
async fn notify_check(State(state): State<PanelState>, body: Body) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let digest = is_true(prop(Some(&body), "digest"));
    let Some(b) = n.backend.clone() else {
        return no_monitor();
    };
    let r = b.run_once(&n.config(), digest).await;
    let mut out = match n.status().await {
        Ok(Value::Object(m)) => m,
        Ok(_) => serde_json::Map::new(),
        Err(e) => return store_failed(&e),
    };
    out.insert(
        "events".into(),
        r.get("events").cloned().unwrap_or(json!([])),
    );
    out.insert(
        "dispatched".into(),
        r.get("dispatched").cloned().unwrap_or(json!([])),
    );
    json(StatusCode::OK, &ok(Value::Object(out)))
}

/// `POST /api/panel/notify/test` `{ channel, [channel]: {...} }`.
async fn notify_test(State(state): State<PanelState>, body: Body) -> Response {
    let Some(n) = notify(&state) else {
        return unavailable();
    };
    let body = match read_json_body(body, 64 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let channel = lower(&to_js_string_or_empty(prop(Some(&body), "channel")));
    if !crate::notify::CHANNELS.contains(&channel.as_str()) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "type": "invalid_request_error", "code": "missing_field", "message": "请选择有效的通知渠道", "param": "channel" } }),
        );
    }
    let mut patch = serde_json::Map::new();
    if let Some(v) = prop(Some(&body), &channel) {
        patch.insert(channel.clone(), v.clone());
    }
    let trial =
        crate::routing::config::merge_notify(Some(&n.config()), Some(&Value::Object(patch)));
    let Some(b) = n.backend.clone() else {
        return bad("notify_test_failed", "notify backend unavailable");
    };
    match b.send_test(&trial, &channel).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(m) => bad("notify_test_failed", &slice16(&m, 180)),
    }
}
