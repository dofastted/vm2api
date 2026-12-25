//! Built-in panel plugin management endpoints (`/api/panel/plugins*`).
//!
//! Admin-only (enforced by [`crate::acl::authorize_panel_route`]).

use super::RequestMeta;
use crate::body::{read_json_body, read_json_body_or_empty};
use crate::response::{fail_body, json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct PluginApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl PluginApiError {
    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 404,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code,
            message: message.into(),
        }
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 409,
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: "plugin_error",
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait PluginRuntime: Send + Sync {
    async fn list_plugins(&self) -> Result<Value, PluginApiError>;
    async fn get_plugin(&self, id: &str, runs_limit: i64) -> Result<Value, PluginApiError>;
    async fn update_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError>;
    async fn run_plugin(&self, id: &str, body: &Value) -> Result<Value, PluginApiError>;
    async fn recover_plugin_slot(&self, id: &str, body: &Value) -> Result<Value, PluginApiError>;
    async fn get_plugin_audio(&self, id: &str, kind: &str) -> Result<Value, PluginApiError>;
    async fn put_plugin_audio(&self, id: &str, body: &Value) -> Result<Value, PluginApiError>;
    async fn delete_plugin_audio(&self, id: &str) -> Result<Value, PluginApiError>;
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/plugins", get(list)),
        (Method::Get, "/api/panel/plugins/:id", get(detail)),
        (Method::Put, "/api/panel/plugins/:id", put(update)),
        (Method::Post, "/api/panel/plugins/:id/run", post(run_now)),
        (
            Method::Post,
            "/api/panel/plugins/:id/recover",
            post(recover),
        ),
        (Method::Get, "/api/panel/plugins/:id/audio", get(audio)),
        (
            Method::Put,
            "/api/panel/plugins/:id/audio",
            put(upload_audio),
        ),
        (
            Method::Delete,
            "/api/panel/plugins/:id/audio",
            delete(delete_audio),
        ),
    ]
}

fn unavailable() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &fail_body("plugins_unavailable", "插件系统尚未就绪"),
    )
}

fn err_response(err: PluginApiError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json(status, &fail_body(err.code, &err.message))
}

fn runtime(state: &PanelState) -> Option<Arc<dyn PluginRuntime>> {
    state.plugins.clone()
}

fn plugin_id_from_path(path: &str) -> String {
    let rest = path.strip_prefix("/api/panel/plugins/").unwrap_or("");
    let raw = rest.split('/').next().unwrap_or("");
    crate::jscompat_local::decode_uri_component(raw).unwrap_or_else(|| raw.to_owned())
}

fn runs_limit_from_search(search: &str) -> i64 {
    let query = search.strip_prefix('?').unwrap_or(search);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "runs_limit" || k == "limit" {
                if let Ok(n) = v.parse::<i64>() {
                    return n.clamp(1, 168);
                }
            }
        }
    }
    50
}

async fn list(State(state): State<PanelState>) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    match rt.list_plugins().await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn detail(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let id = plugin_id_from_path(&meta.path);
    let limit = runs_limit_from_search(&meta.search);
    match rt.get_plugin(&id, limit).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn update(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let payload = match read_json_body(body, 64 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let id = plugin_id_from_path(&meta.path);
    match rt.update_plugin(&id, &payload).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn run_now(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let payload = read_json_body_or_empty(body, 64 * 1024).await;
    let id = plugin_id_from_path(&meta.path);
    match rt.run_plugin(&id, &payload).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn recover(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let payload = match read_json_body(body, 64 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let id = plugin_id_from_path(&meta.path);
    match rt.recover_plugin_slot(&id, &payload).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

/// Base64 of the largest accepted clip (4 MB) plus its answer and prompt.
const AUDIO_BODY_LIMIT: usize = 6 * 1024 * 1024;

async fn audio(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let id = plugin_id_from_path(&meta.path);
    let kind = meta
        .search
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("kind="))
        .unwrap_or("");
    match rt.get_plugin_audio(&id, kind).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn upload_audio(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let payload = match read_json_body(body, AUDIO_BODY_LIMIT).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let id = plugin_id_from_path(&meta.path);
    match rt.put_plugin_audio(&id, &payload).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

async fn delete_audio(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(rt) = runtime(&state) else {
        return unavailable();
    };
    let id = plugin_id_from_path(&meta.path);
    match rt.delete_plugin_audio(&id).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => err_response(e),
    }
}

/// Helper for wrapping a list of plugin summaries in `{ plugins: [...] }`.
pub fn plugins_list_payload(plugins: Vec<Value>) -> Value {
    json!({ "plugins": plugins })
}

#[cfg(test)]
mod tests {
    use crate::acl::{PanelRole, authorize_panel_route, can_view_page};

    #[test]
    fn plugin_routes_are_admin_only_and_registered() {
        let routes = [
            ("GET", "/api/panel/plugins"),
            ("GET", "/api/panel/plugins/openai-degraded"),
            ("PUT", "/api/panel/plugins/openai-degraded"),
            ("POST", "/api/panel/plugins/openai-degraded/run"),
            ("POST", "/api/panel/plugins/openai-degraded/recover"),
            ("GET", "/api/panel/plugins/openai-degraded/audio"),
            ("PUT", "/api/panel/plugins/openai-degraded/audio"),
            ("DELETE", "/api/panel/plugins/openai-degraded/audio"),
        ];
        for (m, p) in routes {
            assert!(
                authorize_panel_route(m, p, Some("admin")).ok,
                "admin {m} {p}"
            );
            assert!(
                !authorize_panel_route(m, p, Some("super")).ok,
                "super {m} {p}"
            );
            assert!(
                !authorize_panel_route(m, p, Some("user")).ok,
                "user {m} {p}"
            );
        }
        assert!(can_view_page(PanelRole::Admin, "plugins"));
        assert!(!can_view_page(PanelRole::Super, "plugins"));
        assert!(!can_view_page(PanelRole::User, "plugins"));

        for (m, pattern) in [
            ("GET", "/api/panel/plugins"),
            ("GET", "/api/panel/plugins/:id"),
            ("PUT", "/api/panel/plugins/:id"),
            ("POST", "/api/panel/plugins/:id/run"),
            ("POST", "/api/panel/plugins/:id/recover"),
        ] {
            assert!(
                crate::routes::all_routes()
                    .any(|r| r.method.as_str() == m && r.path == pattern && r.implemented),
                "{m} {pattern} missing from routes/"
            );
        }
    }
}
