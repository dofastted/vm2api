use super::GatewayHttpState;
use crate::handover::InflightGuard;
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpStream;
use tracing::{debug, warn};

fn wrap_streaming_body<B>(body: B, inflight: InflightGuard) -> Body
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let s = stream::unfold((body, inflight), |(mut body, inflight)| async move {
        loop {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Some((Ok::<Bytes, std::io::Error>(data), (body, inflight)));
                    }
                }
                Some(Err(e)) => {
                    return Some((Err(std::io::Error::other(e.to_string())), (body, inflight)));
                }
                None => return None,
            }
        }
    });
    Body::from_stream(s)
}

/// Standard 404 for a request no Rust handler answered while no hosted Node child runs
/// (zero-Node mode): there is nothing to forward it to.
fn zero_node_route_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "type": "not_found_error",
                "code": "not_found",
                "message": "Route not found",
            }
        })),
    )
        .into_response()
}

/// Zero-buffering streaming HTTP/1.1 reverse proxy to hosted Node `127.0.0.1:<node_port>`.
/// In zero-Node mode (`!needs_node()`) the request is still counted, then answered 404 without
/// dialing the Node address.
pub(crate) async fn proxy_http_streaming(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    if let Err(resp) = super::image_key::check_credentials(
        state,
        req.headers(),
        req.uri(),
        super::KeyOperation::Other,
        None,
    )
    .await
    {
        return resp;
    }
    state
        .route_ownership
        .observe_forward(req.method().as_str(), req.uri().path());
    if !state.route_ownership.needs_node() {
        return zero_node_route_not_found();
    }
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target_uri_str = format!("http://{}{}", state.node_addr, path_and_query);
    let target_uri: Uri = match target_uri_str.parse() {
        Ok(u) => u,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "type": "invalid_request_error", "message": format!("invalid target uri: {e}") } })),
            )
                .into_response();
        }
    };

    let incoming_host = req.headers().get(header::HOST).cloned().or_else(|| {
        req.uri()
            .authority()
            .and_then(|a| HeaderValue::from_str(a.as_str()).ok())
    });

    *req.uri_mut() = target_uri;
    strip_hop_by_hop_headers(req.headers_mut(), false);
    if let Some(host_val) = incoming_host.or_else(|| HeaderValue::from_str(&state.node_addr).ok()) {
        req.headers_mut().insert(header::HOST, host_val);
    }

    match state.http_client.request(req).await {
        Ok(upstream_resp) => {
            let (mut parts, body) = upstream_resp.into_parts();
            strip_hop_by_hop_headers(&mut parts.headers, false);
            Response::from_parts(parts, wrap_streaming_body(body, inflight))
        }
        Err(e) => {
            warn!(error = %e, node = %state.node_addr, "reverse proxy to hosted Node failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": {
                        "type": "upstream_error",
                        "code": "node_control_plane_unreachable",
                        "message": "Hosted Node control-plane unreachable",
                    }
                })),
            )
                .into_response()
        }
    }
}

/// Bidirectional WebSocket Upgrade reverse proxy (`101 Switching Protocols` + `copy_bidirectional`).
/// In zero-Node mode (`!needs_node()`) the upgrade is counted, then refused with a 404.
pub(super) async fn proxy_websocket_upgrade(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    if let Err(resp) = super::image_key::check_credentials(
        state,
        req.headers(),
        req.uri(),
        super::KeyOperation::Other,
        None,
    )
    .await
    {
        return resp;
    }
    state
        .route_ownership
        .observe_forward("WS", req.uri().path());
    if !state.route_ownership.needs_node() {
        return zero_node_route_not_found();
    }
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    let client_upgrade = hyper::upgrade::on(&mut req);

    let tcp = match TcpStream::connect(state.node_addr.as_str()).await {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            s
        }
        Err(e) => {
            warn!(error = %e, node = %state.node_addr, "WS proxy TCP connect failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "type": "upstream_error", "message": "WS upstream unreachable" } })),
            )
                .into_response();
        }
    };

    let io = TokioIo::new(tcp);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(e) => {
            warn!(error = %e, "WS proxy upstream handshake failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    tokio::spawn(async move {
        if let Err(e) = conn.with_upgrades().await {
            debug!(error = %e, "WS upstream connection ended");
        }
    });

    let mut up_req_builder = http::Request::builder()
        .method(req.method().clone())
        .uri(path_and_query);
    let mut has_host = false;
    for (k, v) in req.headers() {
        if k == header::HOST {
            has_host = true;
        }
        up_req_builder = up_req_builder.header(k, v);
    }
    if !has_host {
        up_req_builder = up_req_builder.header(header::HOST, state.node_addr.as_str());
    }

    let up_req = match up_req_builder.body(Body::empty()) {
        Ok(r) => r,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let mut up_resp = match sender.send_request(up_req).await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "WS proxy upgrade request failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    if up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        tokio::spawn(async move {
            let _ws_inflight = inflight;
            match tokio::try_join!(client_upgrade, upstream_upgrade) {
                Ok((client_upgraded, upstream_upgraded)) => {
                    let mut client_io = TokioIo::new(client_upgraded);
                    let mut upstream_io = TokioIo::new(upstream_upgraded);
                    let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await;
                }
                Err(e) => {
                    debug!(error = %e, "WS bidirectional upgrade failed");
                }
            }
        });
    }

    let (parts, body) = up_resp.into_parts();
    Response::from_parts(parts, Body::new(body))
}

pub(super) fn is_websocket_upgrade(headers: &http::HeaderMap) -> bool {
    let has_upgrade_hdr = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let has_conn_upgrade = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    has_upgrade_hdr && has_conn_upgrade
}

fn strip_hop_by_hop_headers(headers: &mut http::HeaderMap, preserve_upgrade: bool) {
    let extra: Vec<HeaderName> = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|conn| {
            conn.split(',')
                .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
                .collect()
        })
        .unwrap_or_default();

    for name in extra {
        if preserve_upgrade && name == header::UPGRADE {
            continue;
        }
        headers.remove(&name);
    }

    const HOP_HEADERS: &[HeaderName] = &[
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
    ];
    for h in HOP_HEADERS {
        if preserve_upgrade && *h == header::CONNECTION {
            continue;
        }
        headers.remove(h);
    }
    if !preserve_upgrade {
        headers.remove(header::UPGRADE);
    }
}

pub(crate) fn is_agent_sessions_request(method: &Method, uri: &http::Uri) -> bool {
    if *method != Method::POST {
        return false;
    }
    let raw_target = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path());
    let normalized_path = reqwest::Url::parse("http://127.0.0.1")
        .ok()
        .and_then(|base| base.join(raw_target).ok())
        .map(|u| u.path().to_owned());
    matches!(
        normalized_path.as_deref().unwrap_or_else(|| uri.path()),
        "/v1/agent/sessions" | "/agent/sessions"
    )
}
