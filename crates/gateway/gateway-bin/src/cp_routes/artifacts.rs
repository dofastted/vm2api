//! `billing_shop` Wave 4.1 remaining 5 routes (brings `billing_shop` to 67/67 = 100% ported):
//! - `GET  /api/panel/artifacts`
//! - `GET  /api/panel/artifacts/catalog`
//! - `POST /api/panel/artifacts/link`
//! - `POST /api/panel/artifacts/links`
//! - `POST /api/panel/artifacts/package`
//!
//! 1:1 port of `src/lib/admin/artifact-routes.mjs` backed by `vm2_crag::artifacts`.

use super::CpRoutesState;
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_crag::artifacts::{
    ArtifactError, PRODUCTS, build_purchased_craggemini_package,
    create_purchased_artifact_bundle_links, create_purchased_artifact_link,
    get_purchased_artifact_broker, is_valid_asset, is_valid_product, is_valid_tag,
    list_purchased_artifact_releases, resolve_subscription_data_dir,
};
use vm2_panel::auth::AuthContext;
use vm2_panel::body::read_json_body;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::response::json as panel_json;
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/artifacts", get(artifacts_status)),
        (
            Method::Get,
            "/api/panel/artifacts/catalog",
            get(artifacts_catalog),
        ),
        (
            Method::Post,
            "/api/panel/artifacts/link",
            post(artifacts_link),
        ),
        (
            Method::Post,
            "/api/panel/artifacts/links",
            post(artifacts_links),
        ),
        (
            Method::Post,
            "/api/panel/artifacts/package",
            post(artifacts_package),
        ),
    ]
}

fn stamp_no_store_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

fn failure(status: StatusCode, code: &str) -> Response {
    stamp_no_store_headers(panel_json(
        status,
        &json!({ "ok": false, "error": { "code": code, "message": code } }),
    ))
}

fn map_error(err: ArtifactError) -> Response {
    let status = StatusCode::from_u16(err.mapped_status()).unwrap_or(StatusCode::BAD_GATEWAY);
    failure(status, &err.mapped_code())
}

fn same_origin_ok(auth: &AuthContext, meta: &RequestMeta, public_base_url: Option<&str>) -> bool {
    auth.is_master_kind() || meta.same_origin_post(public_base_url)
}

/// `GET /api/panel/artifacts`
async fn artifacts_status(Extension(cp): Extension<Arc<CpRoutesState>>) -> Response {
    let sub_data_dir = resolve_subscription_data_dir(&cp.project_root, Some(&cp.data_dir));
    let mut products = Map::new();
    let futs = PRODUCTS.iter().map(|product| {
        let project_root = cp.project_root.clone();
        let data_dir = sub_data_dir.clone();
        async move {
            let entry = match get_purchased_artifact_broker(&project_root, &data_dir, product, None)
                .await
            {
                Ok(_) => json!({ "download_available": true }),
                Err(err) => {
                    let purchase_code = if *product == "craggemini" {
                        "gemini_purchase_required"
                    } else {
                        "crag_purchase_required"
                    };
                    let code = if err.status == 403 || err.code.contains("purchase_required") {
                        purchase_code
                    } else {
                        "artifact_authority_unavailable"
                    };
                    json!({ "download_available": false, "code": code })
                }
            };
            (*product, entry)
        }
    });
    for (prod, entry) in futures_util::future::join_all(futs).await {
        products.insert(prod.to_owned(), entry);
    }
    stamp_no_store_headers(panel_json(
        StatusCode::OK,
        &json!({ "ok": true, "data": { "products": products, "crag_asset": vm2_crag::release_kernel::CRAG_V2_RELEASE_ASSET } }),
    ))
}

/// `GET /api/panel/artifacts/catalog?product=craggemini|crag`
async fn artifacts_catalog(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let product = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == "product")
        .map(|(_, v)| v.into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "craggemini".to_owned());
    if !is_valid_product(&product) {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    }
    let sub_data_dir = resolve_subscription_data_dir(&cp.project_root, Some(&cp.data_dir));
    match list_purchased_artifact_releases(&cp.project_root, &sub_data_dir, &product).await {
        Ok(data) => stamp_no_store_headers(panel_json(
            StatusCode::OK,
            &json!({ "ok": true, "data": data }),
        )),
        Err(err) => map_error(err),
    }
}

async fn handle_link_or_links(
    cp: Arc<CpRoutesState>,
    auth: AuthContext,
    meta: RequestMeta,
    body: Body,
    is_bundle: bool,
) -> Response {
    if !same_origin_ok(&auth, &meta, cp.public_base_url.as_deref()) {
        return failure(StatusCode::FORBIDDEN, "artifact_origin_required");
    }
    let parsed = match read_json_body(body, 4096).await {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid"),
    };
    let Some(obj) = parsed.as_object() else {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    };
    let allowed: &[&str] = if is_bundle {
        &["product", "tag", "ttl_seconds"]
    } else {
        &["product", "tag", "asset", "ttl_seconds"]
    };
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    }
    let Some(product) = obj.get("product").and_then(Value::as_str) else {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    };
    let Some(tag) = obj.get("tag").and_then(Value::as_str) else {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    };
    if !is_valid_product(product) || !is_valid_tag(product, tag) {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    }
    let asset = if is_bundle {
        None
    } else if let Some(raw_asset) = obj.get("asset") {
        let Some(a) = raw_asset.as_str() else {
            return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
        };
        if !is_valid_asset(product, a) {
            return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
        }
        Some(a.to_owned())
    } else {
        Some(if product == "crag" {
            vm2_crag::release_kernel::CRAG_V2_RELEASE_ASSET.to_owned()
        } else {
            "craggemini".to_owned()
        })
    };
    let ttl_seconds = if let Some(raw_ttl) = obj.get("ttl_seconds") {
        let Some(t) = raw_ttl.as_i64() else {
            return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
        };
        if !(1..=900).contains(&t) {
            return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
        }
        t
    } else {
        300
    };

    let sub_data_dir = resolve_subscription_data_dir(&cp.project_root, Some(&cp.data_dir));
    let res = if is_bundle {
        create_purchased_artifact_bundle_links(
            &cp.project_root,
            &sub_data_dir,
            product,
            tag,
            ttl_seconds,
        )
        .await
    } else {
        create_purchased_artifact_link(
            &cp.project_root,
            &sub_data_dir,
            product,
            tag,
            asset.as_deref().unwrap_or("craggemini"),
            ttl_seconds,
        )
        .await
    };
    match res {
        Ok(data) => stamp_no_store_headers(panel_json(
            StatusCode::OK,
            &json!({ "ok": true, "data": data }),
        )),
        Err(err) => map_error(err),
    }
}

/// `POST /api/panel/artifacts/link`
async fn artifacts_link(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    handle_link_or_links(cp, auth, meta, body, false).await
}

/// `POST /api/panel/artifacts/links`
async fn artifacts_links(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    handle_link_or_links(cp, auth, meta, body, true).await
}

/// `POST /api/panel/artifacts/package`
async fn artifacts_package(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    if !same_origin_ok(&auth, &meta, cp.public_base_url.as_deref()) {
        return failure(StatusCode::FORBIDDEN, "artifact_origin_required");
    }
    let parsed = match read_json_body(body, 4096).await {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid"),
    };
    let Some(obj) = parsed.as_object() else {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    };
    if obj.keys().any(|k| k != "product" && k != "tag") {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    }
    let product = obj.get("product").and_then(Value::as_str).unwrap_or("");
    let tag = obj.get("tag").and_then(Value::as_str).unwrap_or("");
    if product != "craggemini" || !is_valid_tag("craggemini", tag) {
        return failure(StatusCode::BAD_REQUEST, "artifact_request_invalid");
    }
    let sub_data_dir = resolve_subscription_data_dir(&cp.project_root, Some(&cp.data_dir));
    match build_purchased_craggemini_package(&cp.project_root, &sub_data_dir, tag).await {
        Ok(pkg) => {
            let size = pkg.bytes.len();
            let mut resp = Response::new(Body::from(pkg.bytes));
            *resp.status_mut() = StatusCode::OK;
            let h = resp.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/gzip"),
            );
            if let Ok(v) = HeaderValue::from_str(&size.to_string()) {
                h.insert(header::CONTENT_LENGTH, v);
            }
            if let Ok(v) =
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", pkg.filename))
            {
                h.insert(header::CONTENT_DISPOSITION, v);
            }
            h.insert(
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            );
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            h.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            if let Ok(v) = HeaderValue::from_str(&pkg.version) {
                h.insert("x-artifact-version", v);
            }
            if let Ok(v) = HeaderValue::from_str(&pkg.tag) {
                h.insert("x-artifact-tag", v);
            }
            if let Ok(v) = HeaderValue::from_str(&pkg.sha256) {
                h.insert("x-artifact-sha256", v);
            }
            resp
        }
        Err(err) => map_error(err),
    }
}
