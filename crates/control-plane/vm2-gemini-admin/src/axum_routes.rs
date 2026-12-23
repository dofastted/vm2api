//! The Gemini panel on vm2-panel's router: `(method, path) -> MethodRouter` pairs for the panel's
//! handler registry (P1 `handlers::registry()`), one shared [`GeminiPanel`].
//!
//! Integration: `vm2_panel::handlers::registry()` extends with [`handlers`] when a Gemini panel is
//! configured (the panel's ACL / auth / tenant gate runs before; the Gemini routes only see
//! authorized callers, as in Node). The terminal WebSocket stays on the panel's own upgrade
//! handler with [`crate::terminal_ws::GeminiTerminalWs`] as its `WsAttach`.

use crate::answer::PanelAnswer;
use crate::panel::GeminiPanel;
use crate::request::{PanelIdentity, PanelRequest};
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use std::sync::Arc;
use vm2_panel::auth::{AuthContext, AuthKind};
use vm2_panel::handlers::RequestMeta;
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;

/// Largest body any Gemini route reads (`POST /package`: 2 MiB); a route applies its own
/// smaller limit through `readBody`.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024 + 1;

/// Renders a handler answer the way the panel's `json()` does.
pub fn render(answer: PanelAnswer) -> Response {
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut res = match &answer.body {
        Some(body) => vm2_panel::response::json(status, body),
        None => {
            let mut r = Response::new(Body::empty());
            *r.status_mut() = status;
            r
        }
    };
    for (name, value) in &answer.headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            res.headers_mut().insert(n, v);
        }
    }
    res
}

fn identity_of(ctx: Option<&AuthContext>) -> PanelIdentity {
    let Some(ctx) = ctx else {
        return PanelIdentity {
            role: "user".into(),
            user: None,
            user_id: None,
        };
    };
    let id = ctx.identity();
    PanelIdentity {
        role: id.role.as_str().to_owned(),
        user: id.user,
        user_id: ctx.user_id.clone(),
    }
}

/// Dispatches a pre-buffered HTTP request into `panel` under the given `method` and `path`
/// (shared by the Gemini route handlers and `POST /api/panel/vms/package` delegation).
pub async fn dispatch_buffered(
    panel: &Arc<GeminiPanel>,
    meta: &RequestMeta,
    ctx: Option<&AuthContext>,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> Response {
    let mut preq = PanelRequest::new(method, path);
    let orig_target = format!("{}{}", meta.path, meta.search);
    preq.raw_url = if path == orig_target {
        meta.raw_url.clone()
    } else {
        path.to_owned()
    };
    preq.headers = meta
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
        .collect();
    preq.body = body;
    preq.identity = identity_of(ctx);
    preq.api_key_master =
        ctx.is_some_and(|c| matches!(c.kind, AuthKind::Master | AuthKind::Integration));
    preq.integration = ctx.is_some_and(|c| matches!(c.kind, AuthKind::Integration));
    preq.same_origin = meta.same_origin_post(panel.public_base_url());
    match panel.handle(&preq).await {
        Some(answer) => render(answer),
        None => {
            let plain_path = path.split('?').next().unwrap_or(path);
            vm2_panel::response::not_implemented(method, plain_path)
        }
    }
}

async fn dispatch(
    State(_state): State<PanelState>,
    Extension(panel): Extension<Arc<GeminiPanel>>,
    Extension(meta): Extension<RequestMeta>,
    req: Request,
) -> Response {
    let ctx = req.extensions().get::<AuthContext>().cloned();
    let body: Bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(b) => b,
        // Over the largest route limit: every route answers its own 413 for this.
        Err(_) => Bytes::from(vec![b' '; MAX_BODY_BYTES]),
    };
    let target = format!("{}{}", meta.path, meta.search);
    dispatch_buffered(
        &panel,
        &meta,
        ctx.as_ref(),
        &meta.method,
        &target,
        body.to_vec(),
    )
    .await
}

/// The 47 HTTP routes of the Gemini group (the terminal WebSocket is the panel's).
pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let g = || get(dispatch);
    let p = || post(dispatch);
    vec![
        (Method::Get, "/api/panel/gemini", g()),
        (Method::Get, "/api/panel/gemini/config", g()),
        (Method::Put, "/api/panel/gemini/config", put(dispatch)),
        (Method::Patch, "/api/panel/gemini/config", patch(dispatch)),
        (Method::Post, "/api/panel/gemini/daemon-action", p()),
        (Method::Get, "/api/panel/gemini/daemon-status", g()),
        (Method::Post, "/api/panel/gemini/environments", p()),
        (Method::Get, "/api/panel/gemini/environments/:id", g()),
        (
            Method::Patch,
            "/api/panel/gemini/environments/:id",
            patch(dispatch),
        ),
        (
            Method::Delete,
            "/api/panel/gemini/environments/:id",
            delete(dispatch),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/authorization",
            p(),
        ),
        (
            Method::Put,
            "/api/panel/gemini/environments/:id/authorization",
            put(dispatch),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/auto-stop/cancel",
            p(),
        ),
        (
            Method::Put,
            "/api/panel/gemini/environments/:id/concurrency",
            put(dispatch),
        ),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/credential-json",
            g(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/disable",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/enable",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/fingerprint/reset",
            p(),
        ),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/health",
            g(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/import",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/models",
            p(),
        ),
        (
            Method::Patch,
            "/api/panel/gemini/environments/:id/owner",
            patch(dispatch),
        ),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/package",
            g(),
        ),
        (
            Method::Patch,
            "/api/panel/gemini/environments/:id/prefs",
            patch(dispatch),
        ),
        (
            Method::Put,
            "/api/panel/gemini/environments/:id/proxy",
            put(dispatch),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/proxy/probe",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/recover",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/refresh",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/schedulable",
            p(),
        ),
        (Method::Get, "/api/panel/gemini/environments/:id/stats", g()),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/onboarding",
            g(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/onboarding/retry",
            p(),
        ),
        (
            Method::Put,
            "/api/panel/gemini/environments/:id/supplier",
            put(dispatch),
        ),
        (
            Method::Patch,
            "/api/panel/gemini/environments/:id/supplier",
            patch(dispatch),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/terminal-ticket",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/test-chat",
            p(),
        ),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/test-chat/:runId",
            g(),
        ),
        (
            Method::Delete,
            "/api/panel/gemini/environments/:id/test-chat/:runId",
            delete(dispatch),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/usage",
            p(),
        ),
        (Method::Get, "/api/panel/gemini/maintenance", g()),
        (Method::Post, "/api/panel/gemini/maintenance/jobs", p()),
        (Method::Post, "/api/panel/gemini/package", p()),
        (Method::Post, "/api/panel/gemini/payload/redeem", p()),
        (
            Method::Post,
            "/api/panel/gemini/tool-description-rules/preview",
            p(),
        ),
        (Method::Get, "/api/panel/gemini/usage-probe", g()),
        (Method::Post, "/api/panel/gemini/usage-probe", p()),
        (Method::Post, "/api/panel/gemini/waf-sanitizer/preview", p()),
    ]
}

/// The Gemini CRAG subscription routes (route table group CRAG/内核, handler: the Gemini panel,
/// routes.mjs:4151-4237 / :6062-6085). Registered by whoever owns that group's registry (P8 /
/// integration) next to [`handlers`].
pub fn crag_handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let g = || get(dispatch);
    let p = || post(dispatch);
    vec![
        (Method::Get, "/api/panel/gemini/crag-subscription", g()),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/claim-by-order",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/migrate",
            p(),
        ),
        (
            Method::Get,
            "/api/panel/gemini/crag-subscription/orders",
            g(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/rebuild-identity",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/redeem",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/sync",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/crag-subscription/upgrade",
            p(),
        ),
        (
            Method::Get,
            "/api/panel/gemini/environments/:id/crag-license",
            g(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/crag-license/activate",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/crag-license/bind",
            p(),
        ),
        (
            Method::Post,
            "/api/panel/gemini/environments/:id/crag-license/release",
            p(),
        ),
    ]
}
