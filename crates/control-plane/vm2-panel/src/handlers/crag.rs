//! CRAG license, host subscription and shop routes (package P8).
//!
//! * `/api/panel/crag-shop/*`, `/crag-shop/device/*`, `/gemini/crag-shop/*` →
//!   `vm2_crag::shop::ShopService::handle` (admin/crag-shop.mjs `handleCragShop`, dispatched from
//!   panel-routes.mjs:3040-3070). The gate already did the buyer authentication and the RBAC
//!   check; this adapter builds the request facts (`ShopRequest`), passes the route name and
//!   renders the answer. Response headers (`Cache-Control`, `ETag`, `X-Snapshot-Cache`,
//!   `Set-Cookie`) come from the service; CORS is the gate's, on the 304 as well
//!   (`corsHeadersForRequest(req, {...})` in `servePlans`).
//! * `/api/panel/crag-subscription*`, `POST /api/panel/vms/:id/crag-license/bind` →
//!   `vm2_crag::routes::handle_crag_subscription` (admin/crag-subscription-routes.mjs).
//! * `GET|POST /api/panel/vms/:id/crag-license` (panel-routes.mjs:6332-6412).
//!
//! The Gemini `crag-subscription*` / `environments/:id/crag-license*` routes belong to
//! vm2-gemini-admin (G4) and are registered through its adapter, not here.

use super::RequestMeta;
use crate::auth::AuthContext;
use crate::p8::{LicenseFailure, P8Deps, unconfigured};
use crate::response::{fail_body, json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_crag::shop::view::ShopRequest;
use vm2_crag::shop::{ShopResponse, ShopService};

/// `MAX_BODY` of crag-shop.mjs (`readRawBody(req, 4096)`).
const SHOP_MAX_BODY: usize = 4096;
/// `readRawBody(req, 8192)` of crag-subscription-routes.mjs.
const SUBSCRIPTION_MAX_BODY: usize = 8192;

const SHOP_ROUTES: &[(Method, &str)] = &[
    (Method::Get, "/api/panel/crag-shop/access-pass"),
    (Method::Get, "/api/panel/crag-shop/activation-targets"),
    (Method::Get, "/api/panel/crag-shop/device/orders"),
    (Method::Post, "/api/panel/crag-shop/device/orders"),
    (Method::Get, "/api/panel/crag-shop/device/orders/:id"),
    (Method::Post, "/api/panel/crag-shop/device/orders/:id/apply"),
    (
        Method::Post,
        "/api/panel/crag-shop/device/orders/:id/cancel",
    ),
    (Method::Post, "/api/panel/crag-shop/device/orders/:id/claim"),
    (
        Method::Post,
        "/api/panel/crag-shop/device/orders/:id/recover",
    ),
    (
        Method::Post,
        "/api/panel/crag-shop/device/orders/:id/resume",
    ),
    (Method::Get, "/api/panel/crag-shop/device/plans"),
    (Method::Post, "/api/panel/crag-shop/device/quote"),
    (Method::Get, "/api/panel/crag-shop/orders"),
    (Method::Post, "/api/panel/crag-shop/orders"),
    (Method::Get, "/api/panel/crag-shop/orders/:id"),
    (
        Method::Post,
        "/api/panel/crag-shop/orders/:id/apply-renewal",
    ),
    (Method::Post, "/api/panel/crag-shop/orders/:id/cancel"),
    (Method::Post, "/api/panel/crag-shop/orders/:id/claim"),
    (Method::Post, "/api/panel/crag-shop/orders/:id/resume"),
    (
        Method::Post,
        "/api/panel/crag-shop/orders/:id/retry-activation",
    ),
    (Method::Get, "/api/panel/crag-shop/plans"),
    (Method::Post, "/api/panel/crag-shop/quote"),
    (Method::Get, "/api/panel/crag-shop/slots"),
];

const GEMINI_SHOP_ROUTES: &[(Method, &str)] = &[
    (Method::Get, "/api/panel/gemini/crag-shop/access-pass"),
    (Method::Get, "/api/panel/gemini/crag-shop/orders"),
    (Method::Post, "/api/panel/gemini/crag-shop/orders"),
    (Method::Get, "/api/panel/gemini/crag-shop/orders/:id"),
    (
        Method::Post,
        "/api/panel/gemini/crag-shop/orders/:id/apply-renewal",
    ),
    (
        Method::Post,
        "/api/panel/gemini/crag-shop/orders/:id/cancel",
    ),
    (Method::Post, "/api/panel/gemini/crag-shop/orders/:id/claim"),
    (
        Method::Post,
        "/api/panel/gemini/crag-shop/orders/:id/resume",
    ),
    (
        Method::Post,
        "/api/panel/gemini/crag-shop/orders/:id/retry-activation",
    ),
    (Method::Get, "/api/panel/gemini/crag-shop/plans"),
    (Method::Post, "/api/panel/gemini/crag-shop/quote"),
];

const SUBSCRIPTION_ROUTES: &[(Method, &str)] = &[
    (Method::Get, "/api/panel/crag-subscription"),
    (Method::Post, "/api/panel/crag-subscription/claim-by-order"),
    (Method::Post, "/api/panel/crag-subscription/migrate"),
    (Method::Get, "/api/panel/crag-subscription/orders"),
    (
        Method::Post,
        "/api/panel/crag-subscription/rebuild-identity",
    ),
    (Method::Post, "/api/panel/crag-subscription/recover"),
    (Method::Post, "/api/panel/crag-subscription/redeem"),
    (Method::Post, "/api/panel/crag-subscription/unbind"),
    (Method::Post, "/api/panel/crag-subscription/upgrade"),
    (Method::Post, "/api/panel/vms/:id/crag-license/bind"),
];

fn on(m: Method, mr: fn() -> MethodRouter<PanelState>) -> MethodRouter<PanelState> {
    let _ = m;
    mr()
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let mut out: Vec<(Method, &'static str, MethodRouter<PanelState>)> = Vec::new();
    for &(m, p) in SHOP_ROUTES {
        let mr = match m {
            Method::Get => on(m, || get(crag_shop)),
            _ => on(m, || post(crag_shop)),
        };
        out.push((m, p, mr));
    }
    for &(m, p) in GEMINI_SHOP_ROUTES {
        let mr = match m {
            Method::Get => on(m, || get(gemini_crag_shop)),
            _ => on(m, || post(gemini_crag_shop)),
        };
        out.push((m, p, mr));
    }
    for &(m, p) in SUBSCRIPTION_ROUTES {
        let mr = match m {
            Method::Get => on(m, || get(crag_subscription)),
            _ => on(m, || post(crag_subscription)),
        };
        out.push((m, p, mr));
    }
    out.push((
        Method::Get,
        "/api/panel/vms/:id/crag-license",
        get(slot_license),
    ));
    out.push((
        Method::Post,
        "/api/panel/vms/:id/crag-license",
        post(slot_license),
    ));
    out
}

/// Number of routes this module registers (route-table bookkeeping).
pub const ROUTE_COUNT: usize = 22 + 10 + 10 + 2;

pub(crate) fn p8(state: &PanelState) -> Option<Arc<P8Deps>> {
    state.p8.clone()
}

/// The request facts the CRAG services read (`req.apiKeyKind`, `req.panelUser`,
/// `req.panelBuyerOwner`, `req.panelRole`, headers, socket, raw body).
pub fn shop_request(
    meta: &RequestMeta,
    auth: Option<&AuthContext>,
    body: Vec<u8>,
    body_status: Option<u16>,
) -> ShopRequest {
    let query = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let headers = meta
        .headers
        .iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let (api_key_kind, panel_user, panel_role, buyer) = match auth {
        None => (None, None, None, None),
        Some(a) => {
            let kind = match a.kind {
                crate::auth::AuthKind::Session => None,
                crate::auth::AuthKind::Master | crate::auth::AuthKind::Integration => {
                    Some("master".to_owned())
                }
                crate::auth::AuthKind::Managed => Some("managed".to_owned()),
            };
            let user = if a.is_master_kind() {
                a.user.clone().or_else(|| Some("master".into()))
            } else {
                a.user.clone()
            };
            let role = if a.is_master_kind() {
                Some("admin".to_owned())
            } else {
                a.role.clone()
            };
            (kind, user, role, a.buyer_owner.clone())
        }
    };
    ShopRequest {
        method: meta.method.clone(),
        path: meta.path.clone(),
        query,
        headers,
        body,
        body_status,
        encrypted: meta.encrypted,
        api_key_kind,
        panel_user,
        panel_buyer_owner: buyer,
        panel_role,
    }
}

/// `readRawBody(req, max)`: `(bytes, None)`, or `(…, Some(413))` over the limit, `Some(400)` on
/// a stream failure.
pub async fn raw_body(body: Body, max: usize) -> (Vec<u8>, Option<u16>) {
    match crate::body::read_raw_body(body, max).await {
        Ok(b) => (b, None),
        Err(e) => {
            let status = e.status.as_u16();
            (Vec::new(), Some(if status == 413 { 413 } else { 400 }))
        }
    }
}

/// Render a shop answer: JSON body with the service headers, or a bare 304.
pub fn render_shop(resp: ShopResponse) -> Response {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut res = match &resp.body {
        Some(b) => json(status, b),
        None => {
            let mut r = Response::new(Body::empty());
            *r.status_mut() = status;
            r
        }
    };
    for (k, v) in &resp.headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            if n == header::SET_COOKIE {
                res.headers_mut().append(n, v);
            } else {
                res.headers_mut().insert(n, v);
            }
        }
    }
    res
}

async fn serve_shop(
    shop: Option<Arc<ShopService>>,
    meta: RequestMeta,
    auth: Option<AuthContext>,
    body: Body,
    gemini: bool,
) -> Response {
    let Some(shop) = shop else {
        return unconfigured();
    };
    let (raw, status) = if meta.method == "POST" {
        raw_body(body, SHOP_MAX_BODY).await
    } else {
        (Vec::new(), None)
    };
    let req = shop_request(&meta, auth.as_ref(), raw, status);
    let route = if gemini {
        vm2_crag::shop::view::gemini_crag_shop_route(&meta.method, &meta.path)
    } else {
        vm2_crag::shop::view::crag_shop_route(&meta.method, &meta.path)
    };
    render_shop(shop.handle(&req, route).await)
}

async fn crag_shop(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    auth: Option<Extension<AuthContext>>,
    body: Body,
) -> Response {
    let shop = p8(&state).and_then(|d| d.shop.clone());
    serve_shop(shop, meta, auth.map(|a| a.0), body, false).await
}

async fn gemini_crag_shop(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    auth: Option<Extension<AuthContext>>,
    body: Body,
) -> Response {
    let shop = p8(&state).and_then(|d| d.gemini_shop.clone());
    serve_shop(shop, meta, auth.map(|a| a.0), body, true).await
}

async fn crag_subscription(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    auth: Option<Extension<AuthContext>>,
    body: Body,
) -> Response {
    let Some(deps) = p8(&state) else {
        return unconfigured();
    };
    let Some(sub) = deps.subscription.clone() else {
        return unconfigured();
    };
    let Some((action, id)) = vm2_crag::routes::crag_subscription_route(&meta.method, &meta.path)
    else {
        return crate::response::panel_route_not_found();
    };
    let (raw, status) = if meta.method == "POST" {
        raw_body(body, SUBSCRIPTION_MAX_BODY).await
    } else {
        (Vec::new(), None)
    };
    let req = shop_request(&meta, auth.as_ref().map(|a| &a.0), raw, status);
    let slots = deps.slots.clone();
    let r = vm2_crag::routes::handle_crag_subscription(
        sub.as_ref(),
        &req,
        state.config.base_url.as_deref(),
        action,
        id.as_deref(),
        move |vid| {
            if crate::app::is_valid_vm_id(vid) {
                slots.get(vid)
            } else {
                None
            }
        },
    )
    .await;
    let mut res = json(
        StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &r.body,
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn license_failure_response(e: &LicenseFailure) -> Response {
    let typed =
        e.license_error || (e.status.is_some_and(|s| (400..=599).contains(&s)) && coded(&e.code));
    let status = if typed { e.status.unwrap_or(400) } else { 400 };
    let body = json!({
        "ok": false,
        "error": {
            "code": if typed { e.code.as_str() } else { "license_invalid" },
            "message": if e.license_error { e.message.as_str() } else { "CRAG activation did not complete." },
        }
    });
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        &body,
    )
}

/// `/^[a-z][a-z0-9_]{1,63}$/`.
pub(crate) fn coded(code: &str) -> bool {
    let b = code.as_bytes();
    (2..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// `GET|POST /api/panel/vms/:id/crag-license` (panel-routes.mjs:6332-6412).
async fn slot_license(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    no_store(slot_license_inner(&state, &meta, &auth, &id, body).await)
}

async fn slot_license_inner(
    state: &PanelState,
    meta: &RequestMeta,
    auth: &AuthContext,
    id: &str,
    body: Body,
) -> Response {
    let identity = auth.identity();
    if identity.role != crate::acl::PanelRole::Admin {
        return json(
            StatusCode::FORBIDDEN,
            &fail_body("forbidden", "CRAG activation requires an administrator."),
        );
    }
    let Some(deps) = p8(state) else {
        return unconfigured();
    };
    let Some(licenses) = deps.licenses.clone() else {
        return unconfigured();
    };
    let Some(vm) = deps.slots.get(id) else {
        return json(
            StatusCode::NOT_FOUND,
            &fail_body("vm_not_found", "vm not found"),
        );
    };
    let codex = is_codex(&vm);
    if codex || deps.slots.is_native_node(&vm) {
        return json(
            StatusCode::BAD_REQUEST,
            &fail_body(
                "crag_v2_unsupported_placement",
                if codex {
                    "请选择 Claude 虚拟机"
                } else {
                    "CRAG v2 不支持 macOS 原生节点"
                },
            ),
        );
    }
    let device_unsupported = truthy(vm.get("node_id")) || is_kvm(&vm);
    if meta.method == "GET" {
        return json(StatusCode::OK, &ok(licenses.get(&vm, true, true)));
    }
    // `readBody` throws inside the route's try: its coded error (400 `invalid_json`, 413
    // `body_too_large`) goes through the same catch as an activation failure.
    let b = match crate::body::read_json_body(body, 32_768).await {
        Ok(b) => b,
        Err(e) => {
            let code = e.body["error"]["code"].as_str().unwrap_or("").to_owned();
            return license_failure_response(&LicenseFailure {
                code,
                status: Some(e.status.as_u16()),
                message: String::new(),
                license_error: false,
            });
        }
    };
    let registration_code = b
        .get("registration_code")
        .and_then(Value::as_str)
        .map(|s| crate::jscompat_local::js_trim(s).to_owned())
        .unwrap_or_default();
    let online = registration_code.starts_with("CRAGR1.");
    if device_unsupported && !online && !registration_code.starts_with("CRAGU1.") {
        return json(
            StatusCode::BAD_REQUEST,
            &fail_body(
                "crag_v2_unsupported_placement",
                "设备注册码需要本机 Linux Docker 槽；也可使用 CRAGU1 离线码。",
            ),
        );
    }
    if online
        && !auth.is_master_kind()
        && (auth.has_api_key_kind()
            || identity.user.as_deref().is_none_or(str::is_empty)
            || !meta.same_origin_post(state.config.base_url.as_deref()))
    {
        return json(
            StatusCode::FORBIDDEN,
            &fail_body("license_redeem_origin", "Same origin required."),
        );
    }
    let activated: Result<Value, LicenseFailure> = async {
        if online {
            let kind = licenses.voucher_kind(&vm, &registration_code).await?;
            if kind == "host" {
                return licenses
                    .activate_host_voucher(&vm, &registration_code)
                    .await;
            }
            if device_unsupported {
                return Err(LicenseFailure {
                    code: "__placement".into(),
                    status: None,
                    message: String::new(),
                    license_error: false,
                });
            }
            licenses
                .redeem_device_voucher(&vm, &registration_code)
                .await
        } else {
            licenses.activate(&vm, &registration_code)
        }
    }
    .await;
    match activated {
        Ok(v) => {
            let kernel_scope = v
                .get("license")
                .and_then(|l| l.get("scope"))
                .and_then(Value::as_str)
                == Some("kernel");
            if kernel_scope {
                licenses.distribute_universal().await;
            }
            json(StatusCode::OK, &ok(v))
        }
        Err(e) if e.code == "__placement" => json(
            StatusCode::BAD_REQUEST,
            &fail_body(
                "crag_v2_unsupported_placement",
                "设备兑换码需要本机 Linux Docker 槽。",
            ),
        ),
        Err(e) => license_failure_response(&e),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    crate::jscompat_local::truthy(v)
}

/// `isCodexVm(vm)` (vm-kind.mjs `normalizeVmKind`): the Rust panel has no Codex slots, but a
/// stray record still gets Node's answer.
pub(crate) fn is_codex(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm))
}

/// `isKvmRuntime(vm)` (runtime-kind.mjs).
pub(crate) fn is_kvm(vm: &Value) -> bool {
    vm2_crag::subscription::is_kvm_runtime(vm)
}
