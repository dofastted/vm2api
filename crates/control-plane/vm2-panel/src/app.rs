//! The panel entry gate: everything `server.mjs` and `handlePanelInner` do before and after a
//! panel handler runs, in Node's order.
//!
//! Before: baseline security headers (server.mjs:2443), WHATWG URL normalization (respond.mjs:289),
//! `Cache-Control: no-store` on CRAG shop paths, CORS preflight, controller role / shutdown 503s
//! (server.mjs:2735-2781), WebSocket tickets, public routes (login/logout/device checkout),
//! CRAG shop buyer sessions, `requireAuthAsync`, the managed-key 403, `/me` and `/2fa` (before
//! RBAC), `authorizePanelRoute`, tenant 404s (`denyIfUserMissesVm/Proxy`) and the migration 409.
//! After: CORS + `x-kin-rewrite` + JSON compression (`json()`, respond.mjs:425-508) and the
//! post-write hooks (`handlePanel`, panel-routes.mjs:12209-12226).

use crate::acl::{PanelRole, authorize_panel_route};
use crate::auth::{AuthContext, AuthMode, AuthOutcome, AuthRequest, authenticate};
use crate::handlers::RequestMeta;
use crate::lifecycle::Gate;
use crate::mutation::{mutation_plan, should_sync_scheduler};
use crate::node_headers::NodeHeaders;
use crate::origin::parse_request_url;
use crate::response::{JsonBody, json, negotiate_encoding};
use crate::shop_route::{
    crag_shop_route, gemini_crag_shop_route, is_crag_device_shop_path, is_crag_shop_path,
    is_gemini_crag_shop_path,
};
use crate::state::PanelState;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use http_body_util::BodyExt;
use regex::Regex;
use serde_json::json;
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::LazyLock;

/// Marker extension: the request comes from `/api/integration/v1/*` delegation (`req[INTEGRATION_DELEGATED]`).
#[derive(Clone, Copy, Debug)]
pub struct IntegrationDelegated;

/// The integration token behind a delegated request (`req[INTEGRATION_TOKEN_ID]`); the embedding
/// server inserts it next to [`IntegrationDelegated`] (P6b: credential clear ownership check).
#[derive(Clone, Debug)]
pub struct IntegrationTokenId(pub String);

/// Optional transport facts the embedding server may attach (`req.socket`).
#[derive(Clone, Debug, Default)]
pub struct TransportInfo {
    pub remote_addr: Option<SocketAddr>,
    pub encrypted: bool,
}

/// Paths this router owns (`p.startsWith('/admin') || p.startsWith('/api/panel')` + pool-share pages).
pub fn is_panel_path(path: &str) -> bool {
    path.starts_with("/admin")
        || path.starts_with("/api/panel")
        || crate::pool_share::is_pool_share_path(path)
}

/// The panel as a service: the gate wraps the routing table so URL normalization happens before
/// route matching. Mount it for `/api/panel*` and `/admin*`.
pub fn panel_app(state: PanelState) -> axum::Router {
    panel_app_with(state, Vec::new(), |r| r)
}

/// [`panel_app`] with extra route handlers (see [`crate::routes::router_with`]) and a hook to add
/// layers to the routing table *inside* the gate (e.g. an `Extension` the extra handlers read).
pub fn panel_app_with(
    state: PanelState,
    extra: Vec<(
        crate::routes::spec::Method,
        &'static str,
        axum::routing::MethodRouter<PanelState>,
    )>,
    layer: impl FnOnce(axum::Router) -> axum::Router,
) -> axum::Router {
    let routes = layer(crate::routes::router_with(state.clone(), extra));
    let gated = tower::ServiceBuilder::new()
        .layer(axum::middleware::from_fn_with_state(state, gate))
        .service(routes);
    axum::Router::new().fallback_service(gated)
}

fn baseline_security_headers(h: &mut HeaderMap, headers: &NodeHeaders, encrypted: bool) {
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert(
        "referrer-policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    let proto = crate::jscompat_local::js_trim(
        headers
            .get_or_empty("x-forwarded-proto")
            .split(',')
            .next()
            .unwrap_or(""),
    )
    .to_lowercase();
    if proto == "https" || encrypted {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
}

fn admin_forbidden() -> Response {
    json(
        StatusCode::FORBIDDEN,
        &crate::response::make_error_body(
            "permission_error",
            "forbidden",
            "Admin routes require an administrator",
        ),
    )
}

fn operator_required() -> Response {
    json(
        StatusCode::FORBIDDEN,
        &crate::response::make_error_body(
            "permission_error",
            "forbidden",
            "Panel requires admin login or master API key",
        ),
    )
}

static AFO_VM_ROUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/[^/]+/(supplier|restart)$").unwrap());
static VM_ID_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)").unwrap());
static VM_ID_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)(?:/|$)").unwrap());
static MIGRATION_ROUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)/migration$").unwrap());
static PROXY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/proxies/([^/]+)").unwrap());
static SUBSCRIPTION_BIND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)/crag-license/bind$").unwrap());

/// `cragSubscriptionRoute(method, path)` is non-null (crag-subscription-routes.mjs:7-20).
fn is_crag_subscription_route(method: &str, path: &str) -> bool {
    const ROOT: &str = "/api/panel/crag-subscription";
    if method == "GET" && (path == ROOT || path == "/api/panel/crag-subscription/orders") {
        return true;
    }
    if method != "POST" {
        return false;
    }
    matches!(
        path.strip_prefix(ROOT),
        Some(
            "/redeem"
                | "/recover"
                | "/upgrade"
                | "/unbind"
                | "/claim-by-order"
                | "/rebuild-identity"
                | "/migrate"
        )
    ) || SUBSCRIPTION_BIND.is_match(path)
}

/// Routes Node dispatches before the tenant/migration checks (panel-routes.mjs:3167-3215).
fn dispatched_before_tenant_checks(method: &str, path: &str, delegated: bool) -> bool {
    path == "/api/panel/gemini"
        || path.starts_with("/api/panel/gemini/")
        || path == "/api/panel/pools"
        || path.starts_with("/api/panel/pools/")
        || path.starts_with("/api/panel/scheduler/")
        || (!delegated && path.starts_with("/api/panel/integration"))
        || path == "/api/panel/afo/mode"
        || path == "/api/panel/suppliers"
        || AFO_VM_ROUTE.is_match(path)
        || is_crag_subscription_route(method, path)
}

const VM_COLLECTION: &[&str] = &[
    "create",
    "create-options",
    "import",
    "package",
    "fleet-status",
    "fleet-update",
    "reconcile-fingerprints",
];
const PROXY_COLLECTION: &[&str] = &["import", "config", "probe"];
const RESERVED_VM_IDS: &[&str] = &["active", "create", "create-options", "import", "package"];

/// `isValidVmId(id)` (vm-file.mjs:26-34).
pub fn is_valid_vm_id(id: &str) -> bool {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    let lower = id.to_lowercase();
    !RESERVED_VM_IDS.contains(&lower.as_str()) && !lower.ends_with("-chat")
}

fn normalize_owner(id: Option<&str>) -> Option<String> {
    let s = crate::jscompat_local::js_trim(id.unwrap_or(""));
    (!s.is_empty()).then(|| s.to_owned())
}

/// `denyIfUserMissesVm` / `denyIfUserMissesProxy` (panel-tenant.mjs:16-48,99-116).
async fn tenant_denial(state: &PanelState, auth: &AuthContext, path: &str) -> Option<Response> {
    let ident = auth.identity();
    if ident.role != PanelRole::User {
        return None;
    }
    let mine = normalize_owner(auth.user_id.as_deref());
    if let Some(c) = VM_ID_HEAD.captures(path) {
        let id = &c[1];
        if !VM_COLLECTION.contains(&id) {
            let owner = state.ownership.vm_owner(id).await.ok().flatten();
            let owned = matches!(owner, Some(o) if normalize_owner(o.as_deref()) == mine);
            if !owned {
                return Some(json(
                    StatusCode::NOT_FOUND,
                    &crate::response::make_error_body(
                        "not_found_error",
                        "vm_not_found",
                        "vm not found",
                    ),
                ));
            }
        }
    }
    if let Some(c) = PROXY_ID.captures(path) {
        let id = &c[1];
        if !PROXY_COLLECTION.contains(&id) {
            let owner = state.ownership.proxy_owner(id).await.ok().flatten();
            let owned = matches!(owner, Some(o) if normalize_owner(o.as_deref()) == mine);
            if !owned {
                return Some(json(
                    StatusCode::NOT_FOUND,
                    &json!({ "ok": false, "error": { "message": "proxy not found" } }),
                ));
            }
        }
    }
    None
}

enum Pre {
    Continue(Option<AuthContext>),
    Respond(Response),
}

/// Cross-site write gate (SECURITY.md S-1; not in Node). A state-changing request whose panel
/// session came from the cookie, and which the browser marks as started by another site
/// (`Sec-Fetch-Site: cross-site | same-site`), is refused with 403. `SameSite=Lax` already keeps the
/// cookie off cross-site writes; this also covers sibling subdomains (same site), where Lax still
/// sends it and the body reader accepts `text/plain` JSON. The console is same-origin, and clients
/// that send the token in a header (Bearer, `x-panel-token`, master key) are never affected.
fn cross_site_cookie_write(meta: &RequestMeta) -> Option<Response> {
    if matches!(meta.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
        return None;
    }
    if !crate::security::panel_token_from_cookie(&meta.headers)
        || !crate::origin::fetch_site_is_foreign(&meta.headers)
    {
        return None;
    }
    Some(json(
        StatusCode::FORBIDDEN,
        &crate::response::make_error_body(
            "permission_error",
            "cross_site_request_denied",
            "跨站请求已拒绝，请在面板页面内操作",
        ),
    ))
}

/// The pre-routing half of `handlePanelInner`.
async fn admit(state: &PanelState, meta: &RequestMeta, delegated: bool, upgrade: bool) -> Pre {
    let p = meta.path.as_str();
    let m = meta.method.as_str();
    let now = state.now();
    let areq = AuthRequest {
        headers: &meta.headers,
        raw_url: &meta.raw_url,
        method: m,
        path: p,
    };

    if p.starts_with("/admin") {
        return match authenticate(state, &areq, AuthMode::Standard, now).await {
            AuthOutcome::Authenticated(ctx) if ctx.identity().role == PanelRole::Admin => {
                match cross_site_cookie_write(meta) {
                    Some(res) => Pre::Respond(res),
                    None => Pre::Continue(Some(ctx)),
                }
            }
            AuthOutcome::Authenticated(_) => Pre::Respond(admin_forbidden()),
            AuthOutcome::Anonymous => Pre::Respond(crate::auth::missing_credentials()),
            AuthOutcome::Rejected(r) => Pre::Respond(r),
        };
    }

    // WebSockets authenticate with their one-time ticket only (server.on('upgrade')).
    if upgrade && m == "GET" && crate::ws::classify_upgrade(p).is_some() {
        return Pre::Continue(None);
    }

    if m == "POST"
        && matches!(
            p,
            "/api/panel/login" | "/api/panel/login/totp" | "/api/panel/logout"
        )
    {
        return Pre::Continue(None);
    }

    if is_crag_shop_path(p) || is_gemini_crag_shop_path(p) {
        let gemini = !is_crag_shop_path(p);
        let route = if gemini {
            gemini_crag_shop_route(m, p)
        } else {
            crag_shop_route(m, p)
        };
        if !gemini && is_crag_device_shop_path(p) {
            return Pre::Continue(None);
        }
        let optional = route == Some("plans");
        return match authenticate(state, &areq, AuthMode::Buyer { optional }, now).await {
            AuthOutcome::Anonymous => Pre::Continue(None),
            AuthOutcome::Rejected(r) => Pre::Respond(r),
            AuthOutcome::Authenticated(ctx) => {
                // `plans` never reaches the RBAC check in Node; every other shop route does.
                let role = ctx.identity().role;
                if !optional
                    && route.is_some()
                    && !authorize_panel_route(m, p, Some(role.as_str())).ok
                {
                    return Pre::Respond(json(
                        StatusCode::FORBIDDEN,
                        &crate::response::fail_body("forbidden", "Forbidden"),
                    ));
                }
                Pre::Continue(Some(ctx))
            }
        };
    }

    let ctx = if delegated {
        AuthContext::integration()
    } else {
        match authenticate(state, &areq, AuthMode::Standard, now).await {
            AuthOutcome::Authenticated(ctx) => {
                if !ctx.is_panel_operator() {
                    return Pre::Respond(operator_required());
                }
                if let Some(res) = cross_site_cookie_write(meta) {
                    return Pre::Respond(res);
                }
                ctx
            }
            AuthOutcome::Anonymous => return Pre::Respond(crate::auth::missing_credentials()),
            AuthOutcome::Rejected(r) => return Pre::Respond(r),
        }
    };

    if m == "GET" && p == "/api/panel/me" {
        return Pre::Continue(Some(ctx));
    }
    // Two-factor management runs before RBAC: every role manages its own second factor.
    if p == "/api/panel/2fa" || p.starts_with("/api/panel/2fa/") {
        let known = matches!(
            (m, p),
            ("GET", "/api/panel/2fa")
                | ("POST", "/api/panel/2fa/setup")
                | ("POST", "/api/panel/2fa/enable")
                | ("POST", "/api/panel/2fa/disable")
                | ("POST", "/api/panel/2fa/recovery")
        );
        if known {
            return Pre::Continue(Some(ctx));
        }
        if crate::handlers::auth::two_factor_self(&ctx).is_none() {
            return Pre::Respond(crate::handlers::auth::panel_session_required());
        }
        return Pre::Respond(json(
            StatusCode::NOT_FOUND,
            &crate::response::fail_body("not_found", "Not found"),
        ));
    }

    let identity = ctx.identity();
    let decision = authorize_panel_route(m, p, Some(identity.role.as_str()));
    if !decision.ok {
        return Pre::Respond(json(
            StatusCode::FORBIDDEN,
            &crate::response::make_error_body(
                "permission_error",
                decision.code.unwrap_or("forbidden"),
                decision
                    .message
                    .unwrap_or(crate::acl::MSG_FORBIDDEN_DEFAULT),
            ),
        ));
    }

    if !dispatched_before_tenant_checks(m, p, delegated) {
        if let Some(res) = tenant_denial(state, &ctx, p).await {
            return Pre::Respond(res);
        }
        let migration_route = MIGRATION_ROUTE.is_match(p) && (m == "GET" || m == "POST");
        if m != "GET" && !migration_route {
            if let Some(c) = VM_ID_SEGMENT.captures(p) {
                let id = &c[1];
                if is_valid_vm_id(id) && state.migrations.migration_busy(id).await {
                    return Pre::Respond(json(
                        StatusCode::CONFLICT,
                        &crate::response::fail_body(
                            "migration_busy",
                            "槽位迁移中或待人工恢复，暂不能修改",
                        ),
                    ));
                }
                let retire_exempt = (m == "DELETE" && p == format!("/api/panel/vms/{id}"))
                    || (m == "POST"
                        && (p == format!("/api/panel/vms/{id}/retire")
                            || p == format!("/api/panel/vms/{id}/retire/cancel")));
                if !retire_exempt
                    && is_valid_vm_id(id)
                    && let Some(svc) = state.slots.as_ref()
                    && let Some(lc) = svc.lifecycle.as_ref()
                    && let Ok(Some(rec)) = lc.deps.store.read(id)
                    && rec
                        .get("lifecycle")
                        .and_then(|l| l.get("state"))
                        .and_then(vm2_slot::jscompat_local::json::JsValue::as_str)
                        == Some("retiring")
                {
                    return Pre::Respond(json(
                        StatusCode::CONFLICT,
                        &crate::response::fail_body("slot_retiring", "槽位正在退役中，暂不能修改"),
                    ));
                }
            }
        }
    }
    Pre::Continue(Some(ctx))
}

/// The gate middleware (see module docs).
pub async fn gate(State(state): State<PanelState>, mut req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_owned();
    let raw_url = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    let headers = NodeHeaders::from_header_map(req.headers());
    let transport = req
        .extensions()
        .get::<TransportInfo>()
        .cloned()
        .unwrap_or_default();
    let remote_addr = transport
        .remote_addr
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0)
        })
        .map(|a| a.ip().to_string());
    let delegated = req.extensions().get::<IntegrationDelegated>().is_some();
    let upgrade = headers
        .get("upgrade")
        .is_some_and(|u| u.to_ascii_lowercase().contains("websocket"));

    let parsed = parse_request_url(&raw_url, headers.get("host"));
    let path_for_shop = parsed.as_ref().map(|(p, _)| p.clone()).unwrap_or_default();
    let shop = is_crag_shop_path(&path_for_shop) || is_gemini_crag_shop_path(&path_for_shop);
    let cors = state.cors.headers_for(&headers, &raw_url);

    let finish = |mut res: Response, extra_vary: bool| -> Response {
        let h = res.headers_mut();
        baseline_security_headers(h, &headers, transport.encrypted);
        if shop && !h.contains_key(header::CACHE_CONTROL) {
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        apply_cors(h, &cors, extra_vary);
        res
    };

    if method == "OPTIONS" {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = StatusCode::NO_CONTENT;
        return finish(res, false);
    }
    let Some((path, search)) = parsed else {
        let res = json(
            StatusCode::BAD_REQUEST,
            &json!({ "error": { "message": "Invalid URL", "type": "invalid_request" } }),
        );
        return finish(post_json(&state, &headers, &method, res).await, false);
    };

    if let Gate::Closed(code, message) = state.lifecycle.gate() {
        let mut res = json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": { "type": "overloaded_error", "code": code, "message": message } }),
        );
        res.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        return finish(post_json(&state, &headers, &method, res).await, false);
    }

    let mut meta = RequestMeta {
        method: method.clone(),
        raw_url: raw_url.clone(),
        path: path.clone(),
        search: search.clone(),
        headers: headers.clone(),
        remote_addr,
        encrypted: transport.encrypted,
    };

    // Pool share links (`/cc/pool-share`, `/cc/pool-enter`, `/api/panel/pool-share*`) handle their
    // own X-Pool-Share / panel auth and exact security/CSP headers.
    if crate::pool_share::is_pool_share_path(&path) {
        let res =
            crate::pool_share::handle_pool_share(&state, &meta, delegated, req.into_body()).await;
        let is_html = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/html"));
        if is_html {
            return res;
        }
        return finish(post_json(&state, &headers, &method, res).await, false);
    }

    let mut auth = match admit(&state, &meta, delegated, upgrade).await {
        Pre::Respond(res) => return finish(post_json(&state, &headers, &method, res).await, false),
        Pre::Continue(ctx) => ctx,
    };

    // Node only dispatches the five methods it implements; anything else falls to the 404s.
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        let res = crate::routes::not_found_for(&path);
        return finish(post_json(&state, &headers, &method, res).await, false);
    }

    // Viewer roles (`gemini_viewer` / `pool_viewer`): prepare key scope & bypass 304 ETag on
    // routes whose sanitized output carries viewer-specific fields.
    let viewer_role = auth.as_ref().map(|c| c.identity().role);
    let viewer_user = auth.as_ref().and_then(|c| c.identity().user);
    let sanitize_viewer = !delegated
        && !crate::gemini_viewer::is_gemini_viewer_path(&path)
        && matches!(
            viewer_role,
            Some(PanelRole::GeminiViewer | PanelRole::PoolViewer)
        );
    let mut pool_viewer_vm_ids: Option<std::collections::HashSet<String>> = None;
    if sanitize_viewer {
        match viewer_role {
            Some(PanelRole::PoolViewer) => {
                let scope = crate::pool_share::pool_viewer_scope(&state).await;
                if let Some(ctx) = auth.as_mut() {
                    ctx.key_scope = Some(scope.keys);
                }
                pool_viewer_vm_ids = Some(scope.vm_ids);
                if path == "/api/panel/vms" || path == "/api/panel/gemini" {
                    meta.headers.remove("if-none-match");
                    req.headers_mut().remove(header::IF_NONE_MATCH);
                }
            }
            Some(PanelRole::GeminiViewer) => {
                if path == "/api/panel/vms" {
                    meta.headers.remove("if-none-match");
                    req.headers_mut().remove(header::IF_NONE_MATCH);
                }
            }
            _ => {}
        }
    }

    // Route on the normalized URL.
    if let Ok(uri) = format!("{path}{search}").parse::<http::Uri>() {
        *req.uri_mut() = uri;
    }
    req.extensions_mut().insert(meta);
    if let Some(ctx) = auth {
        req.extensions_mut().insert(ctx);
    }
    // `panelStreams.add(res)` (server.mjs:2756-2763); the dedicated stream handlers register themselves.
    let stream_ticket =
        (crate::sse::is_panel_stream_request(&path, headers.get("accept").unwrap_or(""))
            && path != "/api/panel/pool/stream"
            && path != "/api/panel/scheduler/events"
            && path != "/api/panel/usage-logs/stream")
            .then(|| state.streams.register());
    let mut res = next.run(req).await;
    if let Some(ticket) = stream_ticket {
        let body = std::mem::take(res.body_mut());
        *res.body_mut() = crate::sse::guard_body(ticket, body);
    }

    // Sanitize successful JSON payloads for read-only viewer roles before compression.
    if sanitize_viewer && res.status().as_u16() < 400 && res.status() != StatusCode::NOT_MODIFIED {
        let is_json = res.extensions().get::<JsonBody>().is_some()
            || res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("application/json"));
        if is_json {
            let (mut parts, body) = res.into_parts();
            if let Ok(collected) = body.collect().await {
                let raw = collected.to_bytes();
                if let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    let proxy_map = if path == "/api/panel/gemini" {
                        Some(crate::handlers::proxies::admin_proxy_map(&state).await)
                    } else {
                        None
                    };
                    let sanitized = match viewer_role {
                        Some(PanelRole::PoolViewer) => {
                            crate::pool_viewer::sanitize_pool_viewer_payload(
                                &path,
                                parsed,
                                pool_viewer_vm_ids.as_ref(),
                                proxy_map.as_ref(),
                            )
                        }
                        Some(PanelRole::GeminiViewer) => {
                            let vu = if path == "/api/panel/vms" {
                                Some(
                                    crate::gemini_viewer::viewer_usage(
                                        &state,
                                        viewer_user.as_deref(),
                                    )
                                    .await,
                                )
                            } else {
                                None
                            };
                            crate::gemini_viewer::sanitize_viewer_payload(
                                &path,
                                parsed,
                                vu,
                                proxy_map.as_ref(),
                                false,
                            )
                        }
                        _ => parsed,
                    };
                    let out_bytes = serde_json::to_vec(&sanitized).unwrap_or_else(|_| raw.to_vec());
                    parts.headers.remove(header::ETAG);
                    parts.headers.remove(header::CONTENT_LENGTH);
                    parts.headers.remove(header::CONTENT_ENCODING);
                    if let Ok(v) = HeaderValue::from_str(&out_bytes.len().to_string()) {
                        parts.headers.insert(header::CONTENT_LENGTH, v);
                    }
                    res = Response::from_parts(parts, Body::from(out_bytes));
                } else {
                    res = Response::from_parts(parts, Body::from(raw));
                }
            } else {
                res = Response::from_parts(parts, Body::empty());
            }
        }
    }

    let is_mutating = matches!(method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE");
    if res.status().as_u16() < 400 {
        if method != "GET"
            && (path == "/api/panel/logout"
                || path.starts_with("/api/panel/users")
                || path.starts_with("/api/panel/2fa"))
        {
            if let Some(u) = state.usage.as_ref() {
                u.log_stream.bump_auth_revision();
            }
        }
        if method != "GET"
            && path != crate::mutation::KEY_SCOPE_PREVIEW
            && (path.starts_with("/api/panel/api-keys") || path.starts_with("/api/panel/keys"))
        {
            if let Some(u) = state.usage.as_ref() {
                u.log_stream.notify_key_ownership_changed();
            }
        }
        // Pool writes have no mutation plan, but the key list shows each key's pools. A stale list
        // would hand the key editor a pool that was just unbound.
        if method != "GET" && path.starts_with("/api/panel/pools/") {
            if let Some(d) = state.data.as_ref() {
                d.key_list_cache.invalidate_namespace("panel");
            }
        }
        let (plan, sync) = match mutation_plan(&method, &path) {
            Ok(p) => (p, should_sync_scheduler(&method, &path)),
            Err(_) => (None, false),
        };
        if plan.is_some() || sync || is_mutating {
            state
                .mutations
                .on_mutation(&method, &path, plan.as_ref(), sync);
        }
        if let (Some(p), Some(d)) = (plan.as_ref(), state.data.as_ref()) {
            if p.namespaces.contains(&"panel") {
                d.key_list_cache.invalidate_namespace("panel");
            }
        }
        // P6: the slot list SWR lives in-process (`invalidateNamespaces(['panel', ...])`).
        if let (Some(p), Some(slots)) = (plan.as_ref(), state.slots.as_ref()) {
            if p.namespaces.contains(&"panel") {
                slots.list_cache.invalidate();
            }
            // So does the `/dashboard` + `/usage` SWR. The panel refetches the dashboard right
            // after a write; answered from the 5 s / 15 s old entry, a slot just created or an
            // exit just bound still reads as missing.
            if let (Some(p), Some(d)) = (plan.as_ref(), state.p10.as_ref()) {
                if p.namespaces.contains(&"panel") {
                    d.pool_cache.invalidate_namespace("panel");
                }
            }
        }
    }
    let res = post_json(&state, &headers, &method, res).await;
    finish(res, false)
}

/// Merge `Origin` into `vary` and add the CORS headers (`corsHeadersForRequest`).
///
/// Node builds the CORS headers first and only then runs `appendVaryHeader(headers, res,
/// 'Accept-Encoding')` (`json()` for compressible bodies, `sendCachedJson` for 304s), so the wire
/// order is `Origin, Accept-Encoding`. Here the gate adds CORS last, after `post_json` / the SWR
/// 304s already put `Accept-Encoding` on the response; the CORS token therefore goes in front of
/// that `Accept-Encoding` (P9, closes DIFFERENCES P8-02 vary order). No Node panel handler sets
/// `vary` itself (`res.setHeader('vary')` only in respond.mjs), so nothing else precedes it.
fn apply_cors(h: &mut HeaderMap, cors: &[(&'static str, String)], _extra: bool) {
    for (name, value) in cors {
        if *name == "vary" {
            vary_before_accept_encoding(h, value);
            continue;
        }
        if let Ok(v) = HeaderValue::from_str(value) {
            h.insert(HeaderName::from_static(name), v);
        }
    }
}

/// `appendVaryHeader` for the CORS token: the response's own tokens except `Accept-Encoding`,
/// then `token`, then `Accept-Encoding` if the response carried it (Node's header build order).
fn vary_before_accept_encoding(h: &mut HeaderMap, token: &str) {
    let existing: Vec<String> = h
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_owned))
        .collect();
    let mut accept_encoding: Option<String> = None;
    let mut head: Vec<String> = Vec::new();
    for raw in &existing {
        for seg in raw.split(',') {
            let clean = seg.trim();
            if clean.eq_ignore_ascii_case("accept-encoding") {
                accept_encoding.get_or_insert_with(|| clean.to_owned());
            } else if !clean.is_empty() {
                head.push(clean.to_owned());
            }
        }
    }
    h.remove(header::VARY);
    if !head.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&head.join(", ")) {
            h.insert(header::VARY, v);
        }
    }
    append_vary(h, token);
    if let Some(ae) = accept_encoding {
        append_vary(h, &ae);
    }
}

/// `appendVaryHeader`: case-insensitive de-duplication, existing tokens first.
fn append_vary(h: &mut HeaderMap, token: &str) {
    let mut parts: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |raw: &str| {
        for seg in raw.split(',') {
            let clean = seg.trim();
            if clean.is_empty() {
                continue;
            }
            let lower = clean.to_ascii_lowercase();
            if !seen.contains(&lower) {
                seen.push(lower);
                parts.push(clean.to_owned());
            }
        }
    };
    for v in h.get_all(header::VARY) {
        if let Ok(s) = v.to_str() {
            add(s);
        }
    }
    add(token);
    if let Ok(v) = HeaderValue::from_str(&parts.join(", ")) {
        h.insert(header::VARY, v);
    }
}

const JSON_COMPRESS_MIN_BYTES: usize = 1024;

/// `x-kin-rewrite` on JSON/SSE responses and `json()`'s br/gzip compression for JSON bodies.
async fn post_json(
    state: &PanelState,
    req_headers: &NodeHeaders,
    method: &str,
    res: Response,
) -> Response {
    let ctype = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_json_body = res.extensions().get::<JsonBody>().is_some();
    let is_sse = ctype.contains("text/event-stream");
    let mut res = res;
    if is_json_body || is_sse {
        res.headers_mut().insert(
            "x-kin-rewrite",
            HeaderValue::from_static(if state.config.rewrite_enabled {
                "on"
            } else {
                "off"
            }),
        );
    }
    if !is_json_body || is_sse {
        return res;
    }
    let status = res.status().as_u16();
    let no_body_status = status == 204 || status == 304 || (100..200).contains(&status);
    let no_compress_req = req_headers
        .get("x-no-compression")
        .is_some_and(|v| !crate::jscompat_local::js_trim(v).is_empty());
    let has_enc = res.headers().contains_key(header::CONTENT_ENCODING)
        || res.headers().contains_key(header::TRANSFER_ENCODING);
    if no_body_status || no_compress_req || has_enc {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };
    if bytes.len() <= JSON_COMPRESS_MIN_BYTES {
        return Response::from_parts(parts, Body::from(bytes));
    }
    append_vary(&mut parts.headers, "Accept-Encoding");
    if method == "HEAD" {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Some(encoding) = negotiate_encoding(req_headers.get("accept-encoding")) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let compressed = match encoding {
        "br" => {
            let mut out = Vec::with_capacity(bytes.len() / 4);
            {
                let mut w = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
                let _ = w.write_all(&bytes);
            }
            out
        }
        _ => {
            let mut enc = flate2::write::GzEncoder::new(
                Vec::with_capacity(bytes.len() / 4),
                flate2::Compression::new(6),
            );
            let _ = enc.write_all(&bytes);
            enc.finish().unwrap_or_default()
        }
    };
    if compressed.is_empty() || compressed.len() >= bytes.len() {
        return Response::from_parts(parts, Body::from(bytes));
    }
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    if let Ok(v) = HeaderValue::from_str(&compressed.len().to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, v);
    }
    if let Some(etag) = parts
        .headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
    {
        if etag.starts_with('"') {
            if let Ok(v) = HeaderValue::from_str(&format!("W/{etag}")) {
                parts.headers.insert(header::ETAG, v);
            }
        }
    }
    Response::from_parts(parts, Body::from(compressed))
}

#[cfg(test)]
mod mutation_cache_tests {
    use super::*;
    use crate::config::{Env, PanelConfig};
    use crate::p10::P10Deps;
    use crate::routes::spec::Method;
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use axum::routing::post;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    fn state() -> PanelState {
        PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .p10(Arc::new(P10Deps::new(&std::env::temp_dir())))
        .build()
    }

    /// The panel app with stand-ins for the write handlers under test: the post-write hooks only
    /// look at the method, the path and the response status, and the real handlers need the slot
    /// and proxy services a framework state does not have.
    fn app_with_writes(state: PanelState, create: StatusCode, bind: StatusCode) -> axum::Router {
        panel_app_with(
            state,
            vec![
                (
                    Method::Post,
                    "/api/panel/vms/create",
                    post(move || async move { create }),
                ),
                (
                    Method::Post,
                    "/api/panel/proxies/:id/bind",
                    post(move || async move { bind }),
                ),
            ],
            |r| r,
        )
    }

    async fn send(app: &axum::Router, method: &str, uri: &str) -> Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-api-key", "test-master-key")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    /// `x-snapshot-cache` of a `GET /api/panel/dashboard` answer: `miss` = rebuilt, `hit` = the
    /// previously cached snapshot.
    async fn dashboard_cache_status(app: &axum::Router) -> String {
        let res = send(app, "GET", "/api/panel/dashboard").await;
        assert_eq!(res.status(), StatusCode::OK);
        res.headers()
            .get("x-snapshot-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    /// The panel refetches the dashboard right after a write. The snapshot the refetch gets must
    /// be newer than the write: a slot created or an exit bound a moment ago may not read as
    /// missing (`invalidateNamespaces(['panel', ...])` covered this in Node).
    #[tokio::test]
    async fn successful_write_drops_cached_dashboard_snapshot() {
        let app = app_with_writes(state(), StatusCode::NO_CONTENT, StatusCode::NO_CONTENT);
        assert_eq!(dashboard_cache_status(&app).await, "miss");
        assert_eq!(dashboard_cache_status(&app).await, "hit");

        assert_eq!(
            send(&app, "POST", "/api/panel/vms/create").await.status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            dashboard_cache_status(&app).await,
            "miss",
            "the dashboard served after a slot write was still the pre-write snapshot"
        );
        assert_eq!(dashboard_cache_status(&app).await, "hit");

        assert_eq!(
            send(&app, "POST", "/api/panel/proxies/px-1/bind")
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            dashboard_cache_status(&app).await,
            "miss",
            "the dashboard served after a proxy write was still the pre-write snapshot"
        );
    }

    /// Nothing changed on a refused write, so the cached snapshot stays usable.
    #[tokio::test]
    async fn refused_write_keeps_cached_dashboard_snapshot() {
        let app = app_with_writes(state(), StatusCode::CONFLICT, StatusCode::CONFLICT);
        assert_eq!(dashboard_cache_status(&app).await, "miss");
        assert_eq!(dashboard_cache_status(&app).await, "hit");

        assert_eq!(
            send(&app, "POST", "/api/panel/vms/create").await.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&app, "POST", "/api/panel/proxies/px-1/bind")
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(dashboard_cache_status(&app).await, "hit");
    }
}
