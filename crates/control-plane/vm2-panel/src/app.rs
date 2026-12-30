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

use crate::acl::PanelRole;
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

/// Capabilities supplied by the authenticated in-process dispatcher, never from HTTP headers.
#[derive(Clone, Default)]
pub struct IntegrationPermissions {
    pub read_endpoints: bool,
    pub read_keys: bool,
    pub manage_all_keys: bool,
    pub key_scope_guard: Option<vm2_store::repos::api_keys::KeyScopeGuard>,
}

/// Optional transport facts the embedding server may attach (`req.socket`).
#[derive(Clone, Debug, Default)]
pub struct TransportInfo {
    pub remote_addr: Option<SocketAddr>,
    pub encrypted: bool,
}

/// Paths this router owns (`p.startsWith('/admin') || p.startsWith('/api/panel')`).
pub fn is_panel_path(path: &str) -> bool {
    path.starts_with("/admin") || path.starts_with("/api/panel")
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
    "account-import",
    "package",
    "fleet-status",
    "fleet-update",
    "reconcile-fingerprints",
];
const PROXY_COLLECTION: &[&str] = &["import", "config", "probe", "refresh-helpers"];
const RESERVED_VM_IDS: &[&str] = &[
    "active",
    "create",
    "create-options",
    "import",
    "account-import",
    "package",
];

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
                if !optional && route.is_some() && !state.authorize(m, p, role).ok {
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
    if p.starts_with("/api/panel/2fa")
        && matches!(ctx.identity().role, PanelRole::Extension(_))
        && !state.authorize(m, p, ctx.identity().role).ok
    {
        return Pre::Respond(admin_forbidden());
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
    let decision = state.authorize(m, p, identity.role);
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

    if let Some(ext) = &state.extension
        && ext.owns_path(&path)
        && let Some(res) = ext.pre_admit(&state, &meta, &mut req).await
    {
        return finish(post_json(&state, &headers, &method, res).await, false);
    }
    let mut auth = match admit(&state, &meta, delegated, upgrade).await {
        Pre::Respond(res) => return finish(post_json(&state, &headers, &method, res).await, false),
        Pre::Continue(ctx) => ctx,
    };

    if let (Some(ext), Some(ctx)) = (&state.extension, auth.as_mut())
        && let Some(res) = ext.pre_handle(&state, ctx, &meta).await
    {
        return finish(post_json(&state, &headers, &method, res).await, false);
    }
    let key_view = if method == "GET" && path == "/api/panel/api-keys" {
        state
            .extension
            .as_ref()
            .zip(auth.as_ref())
            .and_then(|(ext, ctx)| ext.key_view(ctx, &meta))
    } else {
        None
    };
    let rewrite = state
        .extension
        .as_ref()
        .zip(auth.as_ref())
        .filter(|(ext, ctx)| ext.rewrite_json_for(ctx, &path))
        .map(|(ext, ctx)| (ext, ctx.clone()));
    if rewrite.is_some() || key_view.is_some() {
        req.headers_mut().remove(header::IF_NONE_MATCH);
        meta.headers.remove("if-none-match");
    }

    // Node only dispatches the five methods it implements; anything else falls to the 404s.
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        let res = crate::routes::not_found_for(&path);
        return finish(post_json(&state, &headers, &method, res).await, false);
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
        invalidate_mutation(&state, &method, &path);
    }
    if (rewrite.is_some() || key_view.is_some())
        && res.status().is_success()
        && res.status() != StatusCode::NO_CONTENT
        && res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("application/json"))
    {
        let (mut parts, body) = res.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, 64 << 20).await else {
            return finish(crate::response::internal_error(), false);
        };
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return finish(crate::response::internal_error(), false);
        };
        if let Some(view) = key_view {
            let Some(keys) = value["keys"].as_array_mut() else {
                return finish(crate::response::internal_error(), false);
            };
            keys.retain_mut(view);
            let total = keys.len();
            let active = keys.iter().filter(|key| key["status"] == "active").count();
            value["total"] = json!(total);
            value["active"] = json!(active);
        }
        if let Some((ext, ctx)) = rewrite
            && let Err(rejected) = ext.rewrite_json(&ctx, &path, &mut value).await
        {
            return finish(rejected, false);
        }
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.remove(header::ETAG);
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        res = Response::from_parts(parts, Body::from(value.to_string()));
    }
    if method == "GET" && tracing::enabled!(target: "panel_read", tracing::Level::DEBUG) {
        let operation = match path.as_str() {
            "/api/panel/api-keys" => Some("panel_keys"),
            "/api/panel/risk/aggregated-logs" => Some("risk_usage_logs"),
            _ => None,
        };
        if let Some(operation) = operation {
            res.extensions_mut().insert(CompressionTiming(operation));
        }
    }
    let res = post_json(&state, &headers, &method, res).await;
    finish(res, false)
}

pub(crate) fn invalidate_mutation(state: &PanelState, method: &str, path: &str) {
    if let Ok(plan) = mutation_plan(method, path) {
        let sync = should_sync_scheduler(method, path);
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
        }
        // So does the `/dashboard` + `/usage` SWR. The panel refetches the dashboard right
        // after a write; answered from the 5 s / 15 s old entry, a slot just created or an
        // exit just bound still reads as missing.
        if let (Some(p), Some(d)) = (plan.as_ref(), state.p10.as_ref()) {
            if p.namespaces.contains(&"panel") {
                d.pool_cache.invalidate_namespace("panel");
            }
        }
        // A new outer generation must never be populated from a pre-write panel snapshot.
        if plan.is_some() || sync || (method != "GET" && path.starts_with("/api/panel/pools")) {
            state
                .mutations
                .on_mutation(method, path, plan.as_ref(), sync);
        }
    }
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

#[derive(Clone)]
struct CompressionTiming(&'static str);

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
    let timing = parts
        .extensions
        .remove::<CompressionTiming>()
        .map(|label| (label.0, std::time::Instant::now()));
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
    if let Some((operation, start)) = timing {
        tracing::debug!(
            target: "panel_read",
            operation,
            encoding,
            compression_us = start.elapsed().as_micros() as u64,
            input_bytes = bytes.len(),
            compressed_bytes = compressed.len(),
            "panel compression"
        );
    }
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
    use serde_json::Value;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    struct CheckInvalidated(Arc<P10Deps>, Arc<std::sync::atomic::AtomicBool>);

    impl crate::services::MutationObserver for CheckInvalidated {
        fn on_mutation(
            &self,
            _: &str,
            _: &str,
            _: Option<&crate::mutation::MutationPlan>,
            _: bool,
        ) {
            assert_eq!(
                self.0.pool_cache.metrics()["l1"]["size"],
                0,
                "outer invalidation ran before the dashboard was cleared"
            );
            self.1.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn builder(observed: Arc<std::sync::atomic::AtomicBool>) -> PanelStateBuilder {
        let deps = Arc::new(P10Deps::new(&std::env::temp_dir()));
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
        .mutations(Arc::new(CheckInvalidated(deps.clone(), observed)))
        .p10(deps)
    }

    fn state() -> PanelState {
        builder(Arc::default()).build()
    }

    struct FailedExit;

    #[async_trait::async_trait]
    impl crate::handlers::slots::SlotDataSource for FailedExit {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }
        async fn inputs(&self, _: &[Value], _: bool) -> crate::handlers::slots::ListInputs {
            Default::default()
        }
    }

    #[async_trait::async_trait]
    impl crate::handlers::slots::patch::SlotPatchRuntime for FailedExit {
        fn routing(&self) -> Value {
            json!({})
        }
        fn account_limits_changed(&self, _: &Value) {}
        fn resolve_model(&self, _: &str) -> Option<String> {
            None
        }
        async fn sync_auth_scheme(&self, _: &Value, _: &str) -> Result<(), String> {
            unreachable!()
        }
        async fn project_kernel_config(&self, _: &Value) -> bool {
            unreachable!()
        }
        async fn push_live_timezone(&self, _: &Value) {
            unreachable!()
        }
        async fn timezone_from_exit(&self, _: &str, _: bool) -> Result<(String, bool), String> {
            unreachable!()
        }
        async fn raise_memory(&self, _: &Value, _: &Value) -> Value {
            unreachable!()
        }
        fn proxy_row(&self, _: &str) -> Option<Value> {
            Some(json!({"enabled":true}))
        }
        async fn rebind_exit(
            &self,
            _: &str,
            _: Option<&str>,
            degraded_switch: bool,
        ) -> Result<(), String> {
            assert!(!degraded_switch, "a manual rebind is not held to the list");
            Err("rebind_failed".into())
        }
        fn user_exists(&self, _: &str) -> bool {
            true
        }
        fn afo_config(&self) -> Value {
            json!({})
        }
        fn apply_supplier(&self, _: &str, _: &Value, _: Option<&str>) {
            unreachable!()
        }
        fn scheduler_changed(&self) {}
    }

    #[tokio::test]
    async fn committed_owner_then_failed_proxy_invalidates_both_layers() {
        use crate::handlers::slots::{
            SlotsService, credw::refresh::admin_refresh_tests::test_lifecycle,
        };
        let root = std::env::temp_dir().join(format!("partial-patch-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let file = root.join("vms/a.json");
        std::fs::write(&file, r#"{"id":"a","owner_user_id":"old"}"#).unwrap();
        let svc = SlotsService::new(Arc::new(FailedExit), Arc::new(|| 12345))
            .with_lifecycle(test_lifecycle(&root))
            .with_patch_runtime(Arc::new(FailedExit));
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let app = panel_app(builder(observed.clone()).slots(Arc::new(svc)).build());
        for path in ["/api/panel/dashboard", "/api/panel/vms"] {
            for cache in ["miss", "hit"] {
                let res = send(&app, "GET", path).await;
                assert_eq!(res.headers()["x-snapshot-cache"], cache);
            }
        }
        let req = Request::builder()
            .method("PATCH")
            .uri("/api/panel/vms/a")
            .header("content-type", "application/json")
            .extension(IntegrationDelegated)
            .body(Body::from(r#"{"owner_user_id":"new","proxy_id":"p1"}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let persisted: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(persisted["owner_user_id"], "new");
        assert!(observed.load(std::sync::atomic::Ordering::Relaxed));
        for path in ["/api/panel/dashboard", "/api/panel/vms"] {
            assert_eq!(
                send(&app, "GET", path).await.headers()["x-snapshot-cache"],
                "miss"
            );
        }
    }

    #[tokio::test]
    async fn slot_session_limits_follow_the_vendor_range() {
        use crate::handlers::slots::{
            SlotsService, credw::refresh::admin_refresh_tests::test_lifecycle,
        };
        let root = std::env::temp_dir().join(format!("slot-limits-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let svc = SlotsService::new(Arc::new(FailedExit), Arc::new(|| 12345))
            .with_lifecycle(test_lifecycle(&root))
            .with_patch_runtime(Arc::new(FailedExit));
        let app = panel_app(builder(Arc::default()).slots(Arc::new(svc)).build());
        for (platform, max) in [("openai", 256), ("anthropic", 20)] {
            let file = root.join(format!("vms/{platform}.json"));
            let vm = json!({"id":platform,"platform":platform});
            std::fs::write(&file, vm.to_string()).unwrap();
            for (key, field) in [
                ("max_primary_sessions", "maxPrimarySessions"),
                ("max_subagents_per_session", "maxSubagentsPerSession"),
            ] {
                for value in [max, max + 1] {
                    let req = Request::builder()
                        .method("PATCH")
                        .uri(format!("/api/panel/vms/{platform}"))
                        .header("content-type", "application/json")
                        .extension(IntegrationDelegated)
                        .body(Body::from(json!({(key):value}).to_string()))
                        .unwrap();
                    let res = app.clone().oneshot(req).await.unwrap();
                    // This stub lists no slots, so a saved patch answers 404 instead of the slot.
                    let refused = res.status() == StatusCode::BAD_REQUEST;
                    assert_eq!(refused, value > max, "{platform} {key} {value}");
                    let saved: Value =
                        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                    assert_eq!(saved["policy"][field], max, "{platform} {key} {value}");
                }
            }
        }
        std::fs::remove_dir_all(root).unwrap();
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

    struct EchoRecovery;

    #[async_trait::async_trait]
    impl crate::handlers::remediation::RemediationRecoveryHook for EchoRecovery {
        async fn recover(
            &self,
            platform: &str,
            node_id: &str,
            _: bool,
            _: bool,
        ) -> Result<Value, (StatusCode, &'static str, String)> {
            Ok(json!({ "platform": platform, "node_id": node_id }))
        }
    }

    #[tokio::test]
    async fn remediation_recovery_accepts_every_platform_it_can_recover() {
        let app = panel_app(
            builder(Arc::default())
                .remediation_recovery(Arc::new(EchoRecovery))
                .build(),
        );
        for (platform, status) in [
            ("claude", StatusCode::OK),
            ("gemini", StatusCode::OK),
            ("codex", StatusCode::OK),
            ("openai", StatusCode::OK),
            ("grok", StatusCode::BAD_REQUEST),
        ] {
            let req = Request::builder()
                .method("POST")
                .uri("/api/panel/remediation/recover")
                .header("x-api-key", "test-master-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "platform": platform, "node_id": "n1" }).to_string(),
                ))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), status, "{platform}");
        }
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
