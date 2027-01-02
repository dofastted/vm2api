use super::RequestMeta;
use crate::acl::PanelRole;
use crate::auth::{AuthContext, AuthKind};
use crate::body::read_finite_json_body;
use crate::response::{fail_body, json};
use crate::routes::spec::Method;
use crate::services::DispatchHint;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use vm2_store::repos::quota_reconciliation::{self, Decision, Resolution};

pub(crate) const PATH: &str = "/api/panel/quota-reconciliation";

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, PATH, get(list)),
        (Method::Post, PATH, post(resolve)),
    ]
}

fn administrator(auth: &AuthContext) -> Option<&str> {
    if auth.kind != AuthKind::Session || auth.identity().role != PanelRole::Admin {
        return None;
    }
    auth.user.as_deref().filter(|s| !s.trim().is_empty())
}

fn forbidden() -> Response {
    json(
        StatusCode::FORBIDDEN,
        &fail_body("forbidden", "请使用管理员会话核对请求"),
    )
}

fn unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &fail_body(
            "reconciliation_unavailable",
            "暂时无法确认处理结果，请刷新清单后核对",
        ),
    )
}

#[derive(Deserialize)]
struct Page {
    key_id: Option<String>,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    summary: bool,
}

async fn list(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Query(page): Query<Page>,
) -> Response {
    if administrator(&auth).is_none() {
        return forbidden();
    }
    let Some(data) = &state.data else {
        return unavailable();
    };
    let read = quota_reconciliation::list(
        &data.store,
        page.key_id.as_deref(),
        i64::from(page.offset),
        page.summary,
    );
    let Ok(Ok(mut list)) = timeout(Duration::from_secs(5), read).await else {
        return unavailable();
    };
    let ids: Vec<_> = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["model"].is_null() || r["slot"].is_null())
        .filter_map(|r| r["request_id"].as_str())
        .collect();
    if !ids.is_empty()
        && let Ok(hints) = timeout(
            Duration::from_millis(250),
            data.key_inflight.dispatch_hints(&ids),
        )
        .await
    {
        fill_hints(&mut list, hints);
    }
    json(StatusCode::OK, &list)
}

fn fill_hints(list: &mut Value, hints: Vec<DispatchHint>) {
    for item in list["items"].as_array_mut().into_iter().flatten() {
        let Some(hint) = hints.iter().find(|hint| {
            item["request_id"] == hint.request_id && item["api_key_id"] == hint.api_key_id
        }) else {
            continue;
        };
        if item["model"].is_null() {
            item["model"] = json!(hint.model);
        }
        if item["slot"].is_null() {
            item["slot"] = json!(hint.vm_id);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    op_id: String,
    decision: Decision,
    #[serde(default)]
    allow_uncertain: bool,
}

async fn resolve(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(actor) = administrator(&auth) else {
        return forbidden();
    };
    if !meta.same_origin_post(state.config.base_url.as_deref()) {
        return forbidden();
    }
    let Some(data) = &state.data else {
        return unavailable();
    };
    let value = match read_finite_json_body(body, 2048).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let Ok(action) = serde_json::from_value::<Action>(value) else {
        return json(
            StatusCode::BAD_REQUEST,
            &fail_body("invalid_request", "请指定预占记录和核对结果"),
        );
    };
    let write = quota_reconciliation::resolve(
        &data.store,
        &action.op_id,
        action.decision,
        action.allow_uncertain,
        actor,
        auth.user_id.as_deref(),
    );
    match timeout(Duration::from_secs(5), write).await {
        Ok(Ok(Resolution::Conflict)) => json(
            StatusCode::CONFLICT,
            &fail_body(
                "not_pending",
                "当前预占尚不能处理或记录已变更，请刷新后核对",
            ),
        ),
        Ok(Ok(result)) => json(
            StatusCode::OK,
            &json!({"ok":true,"decision":action.decision,"replayed":result==Resolution::Replayed}),
        ),
        _ => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn reconciliation_uses_only_matching_request_and_key_for_display() {
        use crate::handlers::quota_reconciliation::fill_hints;
        use crate::services::DispatchHint;
        let mut list = json!({"items":[
            {"request_id":"r1","api_key_id":"a","model":null,"slot":null},
            {"request_id":"r2","api_key_id":"b","model":null,"slot":null},
            {"request_id":"r3","api_key_id":"a","model":"saved","slot":null}
        ]});
        fill_hints(
            &mut list,
            ["r1", "r2", "r3"]
                .into_iter()
                .map(|r| DispatchHint {
                    request_id: r.into(),
                    api_key_id: "a".into(),
                    model: Some("example-model".into()),
                    vm_id: Some("example-slot".into()),
                })
                .collect(),
        );
        assert_eq!(list["items"][0]["slot"], "example-slot");
        assert_eq!(list["items"][0]["model"], "example-model");
        assert!(list["items"][1]["slot"].is_null());
        assert_eq!(list["items"][2]["model"], "saved");
    }
}
