use super::auth_quota::authenticate_and_gate_quota_inner;
use super::{
    GatewayDataPlane, GatewayHttpState, acquire_key_and_user_conc_or_429, answer_unhandled,
    extract_api_key_token_with_uri, extract_client_ip, extract_device_id, rollback_rpm_bounded,
};
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use futures_util::stream;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::error_localize::write_error_as;
use gateway_store::{ApiKeyAuthRecord, UsageLogRow};
use gateway_upstream::{
    GatewayError, InboundEndpointKind, UnifiedExecutionOutcome, UnifiedRequestContext,
};
use http_body_util::BodyExt;
use scheduler_proto::PoolBindingMode;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

pub(crate) fn rendered_to_axum_response(
    rendered: gateway_proto::wire::RenderedClientResponse,
) -> Response {
    let mut builder = Response::builder().status(rendered.status);
    for (k, v) in &rendered.headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from(rendered.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn localized_error_response(
    proto: WireProtocol,
    status: u16,
    code: &'static str,
    message: impl Into<String>,
) -> Response {
    let canonical = CanonicalStreamError {
        code: CompactString::const_new(code),
        message: message.into(),
        status,
        retryable: matches!(status, 429 | 502 | 503 | 504),
        is_context_length_exceeded: false,
    };
    rendered_to_axum_response(write_error_as(proto, &canonical))
}

/// The pool-busy `429` in `proto`'s error envelope.
pub(crate) fn pool_busy_response(proto: WireProtocol, retry_after_sec: u64) -> Response {
    let canonical = gateway_upstream::pool_busy_canonical();
    let mut resp = rendered_to_axum_response(write_error_as(proto, &canonical));
    if let Ok(val) = HeaderValue::from_str(&retry_after_sec.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

/// Context for one structured `warn!` per pre-commit failure in [`handle_unified_http_inner`].
/// The original ingress clock includes time spent uploading, even when the dispatch clock pauses.
struct PreCommitFailureLog<'a> {
    request_id: &'a str,
    path: String,
    content_length: Option<u64>,
    bytes_read: usize,
    ingress_started_at: std::time::Instant,
}

impl PreCommitFailureLog<'_> {
    fn emit(&self, stage: &'static str, error_code: &'static str) {
        warn!(
            request_id = %self.request_id,
            path = %self.path,
            content_length = self.content_length,
            bytes_read = self.bytes_read,
            stage = %stage,
            elapsed_ms = self.ingress_started_at.elapsed().as_millis() as u64,
            error_code = %error_code,
            "pre-commit failure before upstream dispatch"
        );
    }

    fn record_upload_failure(
        &self,
        dp: &GatewayDataPlane,
        parts: &http::request::Parts,
        endpoint: &InboundEndpointKind,
        key: Option<&ApiKeyAuthRecord>,
        (status, code, reason): (u16, &'static str, &'static str),
    ) {
        self.emit("reading_body", code);
        // Only credential inspection can establish ownership. Never persist a presented token,
        // partial body, query string or error text supplied by the client.
        let Some(key) = key else { return };
        let log = gateway_upstream::resolve_request_log(&dp.fleet_store.routing(), &parts.headers);
        if log.is_off() {
            return;
        }
        let elapsed_ms = self.ingress_started_at.elapsed().as_millis() as i64;
        dp.log_sink.enqueue_usage(UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: self.request_id.to_owned(),
            created_at: gateway_upstream::format_utc_rfc3339_ms(dp.engine.now_ms()),
            log_mode: Some(log.as_str().to_owned()),
            method: Some(parts.method.to_string()),
            path: Some(self.path.clone()),
            protocol: Some(endpoint.log_protocol().to_owned()),
            api_key_kind: Some(gateway_upstream::api_key_kind_for_log(key).to_owned()),
            api_key_id: Some(key.id.to_string()),
            user_id: key.owner_id.as_ref().map(ToString::to_string),
            group_id: gateway_upstream::group_id_for_log(key),
            status: Some(status.into()),
            duration_ms: Some(elapsed_ms),
            attempt_count: Some(0),
            final_state: Some("rejected".to_owned()),
            actual_cost: Some(0.0),
            total_cost: Some(0.0),
            error_code: Some(code.to_owned()),
            error_message: Some(reason.to_owned()),
            error_details: Some(
                serde_json::json!({
                    "stage": "reading_body", "bytes_read": self.bytes_read,
                    "content_length": self.content_length, "elapsed_ms": elapsed_ms,
                })
                .to_string(),
            ),
            ..UsageLogRow::default()
        });
    }
}

// A 10 MiB upload at 26 KiB/s needs almost seven minutes. Limit both silence and
// total occupancy, and only grant extra time for wire bytes already received.
const MAX_UPLOAD_TIME: Duration = Duration::from_secs(600);
const UPLOAD_BYTES_PER_SEC: u64 = 16 * 1024;

async fn read_upload(
    mut body: Body,
    limit: usize,
    idle: Duration,
    hard_deadline: Instant,
    bytes_read: &mut usize,
) -> Result<Bytes, (u16, &'static str, &'static str)> {
    let grace = Instant::now() + idle;
    let mut idle_deadline = grace;
    let mut rate_deadline = grace;
    let mut buf = BytesMut::new();
    loop {
        let deadline = idle_deadline.min(rate_deadline).min(hard_deadline);
        let frame = tokio::time::timeout_at(deadline, body.frame()).await;
        // timeout_at can return a ready frame after its deadline. Late data must not renew it.
        let Some(frame) = frame.ok().filter(|_| Instant::now() < deadline) else {
            let reason = if deadline == hard_deadline {
                "request body upload deadline exceeded"
            } else if deadline == idle_deadline {
                "request body upload stalled"
            } else {
                "request body upload too slow"
            };
            return Err((504, "gateway_timeout", reason));
        };
        let Some(frame) = frame else {
            return Ok(buf.freeze());
        };
        let frame = frame.map_err(|e| {
            if is_body_length_limit_error(&e) {
                (413, "payload_too_large", "request body exceeds size limit")
            } else {
                (400, "request_stream_error", "request body read error")
            }
        })?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        *bytes_read = bytes_read.saturating_add(data.len());
        if *bytes_read > limit {
            return Err((413, "payload_too_large", "request body exceeds size limit"));
        }
        if buf.is_empty() && body.is_end_stream() {
            return Ok(data);
        }
        buf.extend_from_slice(&data);
        idle_deadline = Instant::now() + idle;
        rate_deadline =
            grace + Duration::from_millis(*bytes_read as u64 * 1000 / UPLOAD_BYTES_PER_SEC);
    }
}

pub(crate) fn is_body_length_limit_error(err: &axum::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        cur = e.source();
    }
    err.to_string()
        .to_ascii_lowercase()
        .contains("length limit exceeded")
}

pub(crate) fn body_read_error_response(
    proto: WireProtocol,
    err: axum::Error,
    limit: usize,
) -> Response {
    if is_body_length_limit_error(&err) {
        localized_error_response(
            proto,
            413,
            "payload_too_large",
            format!("request body error: {err} (limit: {limit} bytes)"),
        )
    } else {
        localized_error_response(
            proto,
            400,
            "request_stream_error",
            format!("request body read error: {err}"),
        )
    }
}

/// Response extension set on the fallback answer of [`answer_unhandled`]:
/// [`stamp_dataplane_response`] adds neither `x-request-id` nor `error.request_id` to it.
#[derive(Clone, Copy)]
struct UnstampedResponse;

pub(crate) fn mark_unstamped(mut resp: Response) -> Response {
    resp.extensions_mut().insert(UnstampedResponse);
    resp
}

/// Resolve per-request correlation ID matching Node `newRequestId` SSOT (`src/lib/admin/request-log.mjs`):
/// adopt trimmed inbound `x-request-id` when non-empty, visible ASCII and `<= 128` bytes (Node counts
/// UTF-16 units, identical for ASCII); otherwise generate a canonical lowercase RFC 4122 UUID v4.
pub fn resolve_request_id(headers: &http::HeaderMap) -> CompactString {
    if let Some(incoming) = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        return CompactString::from(incoming);
    }
    CompactString::from(uuid::Uuid::new_v4().to_string())
}

/// Keep client-facing correlation separate from the immutable identity used
/// by scheduling, cancellation, quota and PG logs. Internal retries keep it.
pub(crate) struct IngressIdentity {
    pub(crate) id: CompactString,
    correlation: CompactString,
}

impl IngressIdentity {
    pub(crate) fn new(headers: &mut http::HeaderMap) -> Self {
        headers.remove("x-kin-ingress-id");
        let correlation = resolve_request_id(headers);
        let id = if headers.contains_key("x-request-id") {
            CompactString::from(uuid::Uuid::new_v4().to_string())
        } else {
            correlation.clone()
        };
        Self { id, correlation }
    }

    pub(crate) async fn finish(self, mut response: Response, proto: WireProtocol) -> Response {
        if response.extensions().get::<UnstampedResponse>().is_some() {
            return response;
        }
        if let Ok(id) = HeaderValue::from_str(&self.id) {
            // The agent transport can echo the server id. Restore the public
            // correlation header without overwriting a provider's own id.
            if self.correlation != self.id && response.headers().get("x-request-id") == Some(&id) {
                response.headers_mut().remove("x-request-id");
            }
            response.headers_mut().insert("x-kin-ingress-id", id);
        }
        stamp_dataplane_response(response, Some(proto), &self.correlation).await
    }
}

/// Largest error body [`stamp_dataplane_response`] will buffer to backfill `error.request_id`.
const STAMP_MAX_ERROR_BODY_BYTES: u64 = 65_536;

/// Stamp `x-request-id` on Rust dataplane HTTP responses (`src/lib/http/respond.mjs` SSOT),
/// and backfill `error.request_id` on non-Gemini 4xx/5xx JSON error envelopes (`src/lib/core/errors.mjs` SSOT).
///
/// This is the single place the id is attached: handlers render errors without knowing the
/// request id, and the entry wrappers call this once on the way out. Fallback answers
/// ([`mark_unstamped`]) are left as they are. Only bodies whose size is known up
/// front and `<= 64 KiB` are buffered; streamed or larger bodies keep the header but are never read.
pub(crate) async fn stamp_dataplane_response(
    mut resp: Response,
    proto: Option<WireProtocol>,
    req_id: &str,
) -> Response {
    if resp.extensions().get::<UnstampedResponse>().is_some() {
        return resp;
    }
    let rid = req_id.trim();
    if rid.is_empty() {
        return resp;
    }
    if !resp.headers().contains_key("x-request-id") {
        if let Ok(hv) = HeaderValue::from_str(rid) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-request-id"), hv);
        }
    }
    if resp.status().as_u16() < 400 || matches!(proto, Some(WireProtocol::Gemini)) {
        return resp;
    }
    if resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let is_json = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
    if !is_json {
        return resp;
    }

    if resp
        .body()
        .size_hint()
        .exact()
        .is_none_or(|n| n > STAMP_MAX_ERROR_BODY_BYTES)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let Ok(collected) = body.collect().await else {
        // The body is already consumed and cannot be restored; do not leave a stale length behind.
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::empty());
    };
    let bytes = collected.to_bytes();
    let rewritten = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|mut val| {
            let err_obj = val
                .get_mut("error")
                .and_then(serde_json::Value::as_object_mut)?;
            if err_obj.contains_key("request_id") {
                return None;
            }
            err_obj.insert(
                "request_id".to_owned(),
                serde_json::Value::String(rid.to_owned()),
            );
            serde_json::to_vec(&val).ok()
        });
    let Some(rewritten) = rewritten else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if parts.headers.contains_key(header::CONTENT_LENGTH) {
        if let Ok(cl) = HeaderValue::from_str(&rewritten.len().to_string()) {
            parts.headers.insert(header::CONTENT_LENGTH, cl);
        }
    }
    Response::from_parts(parts, Body::from(rewritten))
}

pub(crate) async fn handle_unified_http(
    state: &GatewayHttpState,
    endpoint_kind: InboundEndpointKind,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let proto = endpoint_kind.wire_protocol();
    let ingress = IngressIdentity::new(req.headers_mut());
    // Keep the large inference future off the router stack, including internal rewrites.
    let resp = Box::pin(handle_unified_http_inner(
        state,
        endpoint_kind,
        proto,
        ingress.id.clone(),
        req,
        inflight,
    ))
    .await;
    ingress.finish(resp, proto).await
}

async fn handle_unified_http_inner(
    state: &GatewayHttpState,
    endpoint_kind: InboundEndpointKind,
    proto: WireProtocol,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    if tracing::enabled!(target: "gateway_dispatch::http", tracing::Level::DEBUG) {
        let timing = req
            .extensions()
            .get::<super::CredentialTiming>()
            .copied()
            .unwrap_or_default();
        // This event runs after credential policy. Keep the router clock
        // separate so delayed auth isn't counted as socket backlog.
        let route_to_http_us = req
            .extensions()
            .get::<super::IngressStart>()
            .map(|start| start.0.elapsed().as_micros() as u64);
        tracing::debug!(target: "gateway_dispatch::http", request_id = %req_id,
            route_to_http_us,
            credentials_us = timing.checked_us, lookup_us = timing.lookup_us,
            presented = timing.presented, lookups = timing.lookups);
    }
    let is_explicit_gap = crate::google_ai_plan_routes::is_explicit_google_ai_plan_request(
        req.uri().path(),
        req.headers(),
    );

    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            proto,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };

    let routing_snap = dp.fleet_store.routing();
    let eff_cfg = dp
        .failover
        .config()
        .before_classification(&routing_snap.raw);
    let ordinary_deadline_ms =
        gateway_upstream::effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, false);
    let diag_deadline_ms =
        gateway_upstream::effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, true);
    // Credential inspection is part of the existing shared pre-commit budget.
    let super::IngressStart(ingress_started_at, ingress_started_tokio) = req
        .extensions()
        .get::<super::IngressStart>()
        .copied()
        .unwrap_or_else(|| {
            super::IngressStart(std::time::Instant::now(), tokio::time::Instant::now())
        });
    let ordinary_deadline =
        ingress_started_tokio + std::time::Duration::from_millis(ordinary_deadline_ms);

    let body_ceiling = if is_explicit_gap {
        state.max_body_bytes.max(100 * 1024 * 1024)
    } else {
        state.max_body_bytes
    };
    let body_limit = if is_explicit_gap {
        body_ceiling
    } else {
        crate::config::resolve_inbound_body_limit_bytes(&routing_snap.raw, body_ceiling)
    };
    let (mut parts, body) = req.into_parts();
    let mut failure_log = PreCommitFailureLog {
        request_id: req_id.as_str(),
        path: parts.uri.path().to_owned(),
        content_length: parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok()),
        bytes_read: 0,
        ingress_started_at,
    };

    // Only a verified master pin gets the longer diagnostics idle and pre-commit budgets.
    let mut pre_auth_deadline_ms = ordinary_deadline_ms;
    let mut pre_auth_deadline = ordinary_deadline;
    let mut pre_verified_api_key = parts.extensions.get::<ApiKeyAuthRecord>().cloned();
    if diag_deadline_ms > ordinary_deadline_ms
        && gateway_upstream::extract_pinned_vm_id(&parts.headers).is_some()
    {
        if pre_verified_api_key.is_none()
            && let Some(raw_key) = extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri))
        {
            match tokio::time::timeout_at(
                ordinary_deadline,
                dp.auth_store.authenticate_api_key(&raw_key),
            )
            .await
            {
                Ok(Ok(Some(rec))) => {
                    pre_verified_api_key = Some(rec);
                }
                Ok(_) => {}
                Err(_) => {
                    failure_log.emit("auth", "gateway_timeout");
                    return localized_error_response(
                        proto,
                        504,
                        "gateway_timeout",
                        format!(
                            "pre-commit deadline ({ordinary_deadline_ms}ms) exceeded during authentication"
                        ),
                    );
                }
            }
        }
        if pre_verified_api_key
            .as_ref()
            .is_some_and(|rec| gateway_upstream::is_panel_diagnostics_request(rec, &parts.headers))
        {
            pre_auth_deadline_ms = diag_deadline_ms;
            pre_auth_deadline =
                ingress_started_tokio + std::time::Duration::from_millis(diag_deadline_ms);
        }
    }

    tracing::debug!(target: "gateway_dispatch::read_start", request_id = %req_id);
    let upload_started = Instant::now();
    let upload_started_std = std::time::Instant::now();
    let upload_deadline = if pre_verified_api_key.is_some() {
        upload_started + MAX_UPLOAD_TIME
    } else {
        pre_auth_deadline
    };
    let raw_bytes = match read_upload(
        body,
        body_limit,
        Duration::from_millis(pre_auth_deadline_ms),
        upload_deadline,
        &mut failure_log.bytes_read,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(failure @ (status, code, reason)) => {
            failure_log.record_upload_failure(
                dp,
                &parts,
                &endpoint_kind,
                pre_verified_api_key.as_ref(),
                failure,
            );
            let message = match status {
                504 => format!("{reason} (idle limit: {pre_auth_deadline_ms}ms)"),
                413 => format!("{reason} (limit: {body_limit} bytes)"),
                _ => reason.to_owned(),
            };
            return localized_error_response(proto, status, code, message);
        }
    };

    let watch =
        crate::image_transport::GatewayConnection::defer_eof(parts.version, &parts.extensions);
    // Pause only for wire I/O. Keep credential lookup, decoding, admission and the runner's
    // own per-model deadline on the same budget. Image generation keeps its original total cap.
    let upload_elapsed = upload_started.elapsed();
    let budget_start = ingress_started_tokio + upload_elapsed;
    let budget_start_std = ingress_started_at + upload_started_std.elapsed();
    tracing::debug!(target: "gateway_dispatch::body_read", request_id = %req_id);
    let plain_bytes =
        match decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit) {
            Ok(b) => b,
            Err(e) => {
                let status = e.status_code().as_u16();
                let code = match e {
                    DecompressError::PayloadTooLarge(_) => "payload_too_large",
                    DecompressError::UnsupportedEncoding(_) => "unsupported_content_encoding",
                    DecompressError::CorruptPayload { .. } => "invalid_compressed_body",
                };
                failure_log.record_upload_failure(
                    dp,
                    &parts,
                    &endpoint_kind,
                    pre_verified_api_key.as_ref(),
                    (status, code, "request body decoding failed"),
                );
                return localized_error_response(proto, status, code, e.to_string());
            }
        };

    tracing::debug!(target: "gateway_dispatch::decoded", request_id = %req_id);
    tracing::debug!(target: "gateway_dispatch::auth_start", request_id = %req_id);
    // Do not extend the lifetime of a cached credential across a long upload.
    if Instant::now() >= pre_auth_deadline {
        pre_verified_api_key = None;
    }
    let consume_rpm = !endpoint_kind.is_count_tokens();
    let (api_key, rpm_reservation, ingress_permit) = match authenticate_and_gate_quota_inner(
        dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        proto,
        consume_rpm,
        Some((
            &state.handover,
            pre_auth_deadline + upload_elapsed,
            format!(
                "pre-commit deadline ({pre_auth_deadline_ms}ms) exceeded during authentication"
            ),
        )),
        pre_verified_api_key,
        super::KeyOperation::Other,
        Some(req_id.as_str()),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => {
            if resp.status() == StatusCode::GATEWAY_TIMEOUT {
                failure_log.emit("auth", "gateway_timeout");
            }
            return resp;
        }
    };

    tracing::debug!(target: "gateway_dispatch::admitted", request_id = %req_id);
    let panel_diagnostics =
        gateway_upstream::is_panel_diagnostics_request(&api_key, &parts.headers);
    let mut ingress = gateway_upstream::UnifiedIngress::from(UnifiedRequestContext {
        request_id: req_id.clone(),
        endpoint_kind: endpoint_kind.clone(),
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        headers: parts.headers.clone(),
        raw_body: plain_bytes.clone(),
        api_key,
        client_ip: extract_client_ip(&parts.headers),
        device_id: extract_device_id(&parts.headers, None),
    });
    let routing_snap = match ingress.routing_vendor(dp.fleet_store.as_ref()) {
        Some(vendor) => dp.fleet_store.routing_for_vendor(routing_snap, vendor),
        None => routing_snap,
    };
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing_snap.raw);
    let keepalive_plan = ingress.keepalive(&routing_snap.raw, panel_diagnostics);
    if keepalive_plan.is_some() {
        drop(watch);
    } else if let Some(watch) = &watch {
        // Keep exec owned by Hyper. A transport error drops admission, the
        // scheduler lease and ClientCancelDropGuard together, even pre-commit.
        watch.watch_disconnect();
    }
    // With pre-first-byte keepalive the client is never silent, so the 55s silent cap does not
    // apply; the runner narrows this outer bound per model family (Gemini first-byte budget).
    let ingress_deadline_ms = if keepalive_plan.is_some() {
        ingress.keepalive_deadline_ms(&eff_cfg, &routing_snap.raw)
    } else {
        gateway_upstream::effective_pre_commit_deadline_ms(
            eff_cfg.total_retry_deadline_ms,
            panel_diagnostics,
        )
    };
    let req_deadline = budget_start + std::time::Duration::from_millis(ingress_deadline_ms);
    let req_deadline_std = budget_start_std + std::time::Duration::from_millis(ingress_deadline_ms);

    // `req_id` is resolved once at `handle_unified_http` entry (RFC 4122 UUID v4 fallback).

    // Inbound dual-gates (`BlockedClient`, `ClaudeDesktopProbe`, `claude_code_only`, and `#3141`
    // `panelDiagnostics` bypass across `/v1/messages` AND `/v1/messages/count_tokens`) are enforced
    // in `FailoverRunner::execute_unified` (SSOT).
    let api_key = &ingress.context().api_key;

    // Enforce API key & user concurrency limit; hold RAII permit until streaming response completes.
    let inflight = Arc::new(inflight);
    tracing::debug!(target: "gateway_dispatch::conc_start", request_id = %req_id);
    let conc_permit = if tokio::time::Instant::now() >= req_deadline {
        if let Some(reservation) = rpm_reservation {
            rollback_rpm_bounded(
                dp,
                &state.handover,
                api_key.id.as_str(),
                reservation,
                req_deadline,
            )
            .await;
        }
        failure_log.emit("concurrency", "gateway_timeout");
        return localized_error_response(
            proto,
            504,
            "gateway_timeout",
            format!(
                "pre-commit deadline ({ingress_deadline_ms}ms) exceeded waiting for concurrency slot"
            ),
        );
    } else if let Some(permit) = ingress_permit {
        permit
    } else {
        match tokio::time::timeout_at(
            req_deadline,
            acquire_key_and_user_conc_or_429(dp, api_key, proto),
        )
        .await
        {
            Ok(Ok(permit)) => {
                // This permit has its own token. An earlier combined admission
                // was refused, voided or never sent. Record which one is live.
                if tracing::enabled!(target: "gateway_dispatch::permit_fallback", tracing::Level::DEBUG)
                {
                    let lease_digest = gateway_store::sha256_hex(permit.slot_token.as_bytes());
                    tracing::debug!(target: "gateway_dispatch::permit_fallback", request_id = %req_id, %lease_digest);
                }
                permit
            }
            Ok(Err(resp)) => {
                if let Some(reservation) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        reservation,
                        req_deadline,
                    )
                    .await;
                }
                return resp;
            }
            Err(_) => {
                if let Some(reservation) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        reservation,
                        req_deadline,
                    )
                    .await;
                }
                failure_log.emit("concurrency", "gateway_timeout");
                return localized_error_response(
                    proto,
                    504,
                    "gateway_timeout",
                    format!(
                        "pre-commit deadline ({ingress_deadline_ms}ms) exceeded waiting for concurrency slot"
                    ),
                );
            }
        }
    };

    tracing::debug!(target: "gateway_dispatch::conc_end", request_id = %req_id);
    // P0-12: `image-model-bridge` — when Chat Completions or Responses requests a known
    // `gpt-image-*` model on a non-API key, serve through the unified `/v1/images/*` pipeline
    // and render the result back in the caller's protocol (non-streaming JSON or SSE).
    if matches!(
        endpoint_kind,
        InboundEndpointKind::OpenAiChatCompletions | InboundEndpointKind::OpenAiResponsesHttp
    ) && api_key.effective_category() != "api"
    {
        if let Some(inbound_val) = ingress.raw_json() {
            let req_model = inbound_val
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|m| {
                    crate::cp_routes::codex_catalog::canonical_image_tool_model(m).is_some()
                })
                .map(str::to_owned);
            if let Some(req_model) = req_model {
                let api_key = ingress.into_context().api_key;
                let inflight_owned =
                    Arc::try_unwrap(inflight).unwrap_or_else(|_| state.handover.track_request());
                let deadline = ingress_started_tokio
                    + std::time::Duration::from_millis(
                        gateway_upstream::effective_image_deadline_ms(
                            eff_cfg.total_retry_deadline_ms,
                        ),
                    );
                let user_agent = parts
                    .headers
                    .get(header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let dp = dp.clone();
                let run = Box::pin(async move {
                    crate::p2_routes::handle_image_model_bridge(
                        &dp,
                        proto,
                        req_id,
                        parts,
                        Arc::unwrap_or_clone(inbound_val),
                        req_model,
                        api_key,
                        conc_permit,
                        inflight_owned,
                        ingress_started_at,
                        deadline,
                    )
                    .await
                });
                return crate::p2_routes::image_keepalive::respond(
                    keepalive_plan,
                    Some(endpoint_kind),
                    user_agent,
                    run,
                )
                .await;
            }
        }
    }

    let api_key = &ingress.context().api_key;
    let api_key_id = api_key.id.clone();
    let (pool_binding_mode, _, _) =
        api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_gemini__"));
    let keepalive_endpoint_kind = endpoint_kind;
    let keepalive_user_agent = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    tracing::debug!(target: "gateway_dispatch::context_start", request_id = %req_id);

    let inflight_token: Arc<dyn std::any::Any + Send + Sync> =
        Arc::clone(&inflight) as Arc<dyn std::any::Any + Send + Sync>;
    let failover = Arc::clone(&dp.failover);
    let pre_commit_keepalive = keepalive_plan.as_ref().map(|plan| plan.committed.clone());
    let quota_hint_clear = conc_permit.quota_hint_clear();
    let exec = async move {
        failover
            .execute_unified_admitted(
                ingress,
                Some(budget_start_std),
                Some(req_deadline_std),
                Some(inflight_token),
                pre_commit_keepalive,
                None,
                quota_hint_clear,
            )
            .await
    };
    // Scope the execution future itself so the keepalive task also passes
    // admission ownership to its board grants, even on an early disconnect.
    let (conc_permit, exec) = crate::execution::with_admission(conc_permit, exec);
    let result = match keepalive_plan {
        None => exec.await,
        Some(plan) => {
            let err_ctx = PreCommitErrorCtx {
                dp: dp.clone(),
                proto,
                endpoint_kind: keepalive_endpoint_kind,
                user_agent: keepalive_user_agent,
                pool_binding_mode,
                is_explicit_gap,
                panel_diagnostics,
            };
            let finish = move |res: Result<
                Result<UnifiedExecutionOutcome, GatewayError>,
                tokio::task::JoinError,
            >| err_ctx.committed_tail(res);
            match race_pre_commit_keepalive(tokio::spawn(exec), plan, finish).await {
                PreCommitRace::Early(Ok(res)) => res,
                PreCommitRace::Early(Err(join_err)) => {
                    warn!(error = %join_err, "unified dataplane task failed before first byte");
                    return localized_error_response(
                        proto,
                        502,
                        "upstream_error",
                        "unified dataplane task failed",
                    );
                }
                PreCommitRace::Committed(rx) => {
                    // A committed 200 stream keeps its RPM reservation, like any streamed reply.
                    return committed_sse_response(rx, inflight, conc_permit);
                }
            }
        }
    };
    match result {
        Ok(UnifiedExecutionOutcome::FallbackToNode) => {
            drop(conc_permit);
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    api_key_id.as_str(),
                    reservation,
                    req_deadline,
                )
                .await;
            }
            let inflight_owned =
                Arc::try_unwrap(inflight).unwrap_or_else(|_| state.handover.track_request());
            let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
            mark_unstamped(answer_unhandled(state, rebuilt, inflight_owned).await)
        }
        Ok(UnifiedExecutionOutcome::Immediate(rendered)) => rendered_to_axum_response(rendered),
        Ok(UnifiedExecutionOutcome::Stream(stream_resp)) => {
            let body_stream = stream::unfold(
                (stream_resp.body_rx, inflight, conc_permit),
                |(mut rx, inflight, conc_permit)| async move {
                    rx.recv()
                        .await
                        .map(|chunk| (Ok::<Bytes, Infallible>(chunk), (rx, inflight, conc_permit)))
                },
            );
            let mut builder = Response::builder().status(stream_resp.status);
            for (k, v) in &stream_resp.headers {
                builder = builder.header(k, v);
            }
            builder
                .body(Body::from_stream(body_stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => {
            let (canonical, retry_after) = unified_error_canonical(
                dp,
                pool_binding_mode,
                is_explicit_gap,
                panel_diagnostics,
                e,
            );
            let mut resp = rendered_to_axum_response(write_error_as(proto, &canonical));
            if let Some(sec) = retry_after {
                if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
            }
            resp
        }
    }
}

/// Maps a unified-dataplane error to the client error (and optional `Retry-After` seconds).
fn unified_error_canonical(
    dp: &GatewayDataPlane,
    pool_binding_mode: PoolBindingMode,
    is_explicit_gap: bool,
    panel_diagnostics: bool,
    err: GatewayError,
) -> (CanonicalStreamError, Option<u64>) {
    match err {
        GatewayError::Blocked {
            http_status,
            code,
            message,
        } => (
            CanonicalStreamError {
                code,
                message,
                status: http_status,
                retryable: false,
                is_context_length_exceeded: false,
            },
            None,
        ),
        GatewayError::Schedule(sched_err) => {
            // Panel diagnostics keep the raw scheduler error. A strict Google AI Plan pool keeps
            // its configuration hint below.
            if !panel_diagnostics
                && let Some(sec) = gateway_upstream::schedule_busy_retry_after(&sched_err)
                && !(is_explicit_gap
                    && crate::google_ai_plan_routes::strict_pool_google_ai_plan_exhausted_hint(
                        dp,
                        pool_binding_mode,
                        &sched_err,
                    )
                    .is_some())
            {
                return (gateway_upstream::pool_busy_canonical(), Some(sec));
            }
            let is_model_unsupported = matches!(
                &sched_err,
                scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                    if !explain.excluded.is_empty()
                        && explain.order.is_empty()
                        && explain
                            .excluded
                            .iter()
                            .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
            );
            let is_queue_full = matches!(
                &sched_err,
                scheduler_proto::ScheduleError::PoolQueueFull { .. }
            );
            let (status, code_str, retryable) = if is_model_unsupported {
                (404, "model_not_found", false)
            } else if is_queue_full {
                (429, "pool_queue_full", true)
            } else {
                let st = sched_err.http_status_code();
                (st, sched_err.code().as_str(), st == 429 || st >= 500)
            };
            let message = if !is_model_unsupported && !is_queue_full && is_explicit_gap {
                crate::google_ai_plan_routes::strict_pool_google_ai_plan_exhausted_hint(
                    dp,
                    pool_binding_mode,
                    &sched_err,
                )
                .unwrap_or_else(|| sched_err.to_string())
            } else {
                sched_err.to_string()
            };
            let retry_after = sched_err
                .retry_after_sec()
                .or_else(|| is_queue_full.then_some(1));
            (
                CanonicalStreamError {
                    code: CompactString::from(code_str),
                    message,
                    status,
                    retryable,
                    is_context_length_exceeded: false,
                },
                retry_after,
            )
        }
        GatewayError::Proto(proto_err) => (
            CanonicalStreamError {
                code: CompactString::const_new("invalid_request"),
                message: proto_err.to_string(),
                status: 400,
                retryable: false,
                is_context_length_exceeded: false,
            },
            None,
        ),
        other => (gateway_error_to_canonical(other), None),
    }
}

/// Pure status/code mapping for non-scheduler `GatewayError` variants so timeouts return 504,
/// store/queue saturation returns 503, and genuine upstream transport errors remain 502.
pub(crate) fn gateway_error_to_canonical(err: GatewayError) -> CanonicalStreamError {
    match err {
        GatewayError::UpstreamTimeout(msg) => {
            warn!(error = %msg, "unified dataplane upstream timeout");
            CanonicalStreamError {
                code: CompactString::const_new("gateway_timeout"),
                message: msg,
                status: 504,
                retryable: true,
                is_context_length_exceeded: false,
            }
        }
        GatewayError::Store(store_err) => {
            warn!(error = %store_err, "unified dataplane store unavailable");
            CanonicalStreamError {
                code: CompactString::const_new("service_unavailable"),
                message: store_err.to_string(),
                status: 503,
                retryable: true,
                is_context_length_exceeded: false,
            }
        }
        e => {
            warn!(error = %e, "unified dataplane execution error");
            CanonicalStreamError {
                code: CompactString::const_new("upstream_error"),
                message: e.to_string(),
                status: 502,
                retryable: true,
                is_context_length_exceeded: false,
            }
        }
    }
}

/// Everything needed to turn a late unified outcome into SSE once keepalive committed `200`.
struct PreCommitErrorCtx {
    dp: GatewayDataPlane,
    proto: WireProtocol,
    endpoint_kind: InboundEndpointKind,
    user_agent: String,
    pool_binding_mode: PoolBindingMode,
    is_explicit_gap: bool,
    panel_diagnostics: bool,
}

impl PreCommitErrorCtx {
    fn sse_error(&self, err: CanonicalStreamError) -> PreCommitTail {
        PreCommitTail::Bytes(gateway_upstream::encode_pre_commit_stream_error(
            &self.endpoint_kind,
            &self.user_agent,
            err,
        ))
    }

    fn committed_tail(
        self,
        res: Result<Result<UnifiedExecutionOutcome, GatewayError>, tokio::task::JoinError>,
    ) -> PreCommitTail {
        match res {
            Ok(Ok(UnifiedExecutionOutcome::Stream(stream_resp))) => {
                PreCommitTail::Stream(stream_resp.body_rx)
            }
            Ok(Ok(UnifiedExecutionOutcome::Immediate(rendered))) => {
                let is_sse = rendered
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
                if rendered.status.is_success() && is_sse {
                    PreCommitTail::Bytes(rendered.body)
                } else if self.proto == WireProtocol::Gemini
                    && self.endpoint_kind.gemini_alt_sse()
                    && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&rendered.body)
                    && val
                        .get("error")
                        .and_then(|e| e.get("details"))
                        .and_then(|d| d.as_array())
                        .is_some_and(|a| !a.is_empty())
                {
                    PreCommitTail::Bytes(Bytes::from(format!(
                        "data: {}\n\n",
                        serde_json::to_string(&val).unwrap_or_default()
                    )))
                } else {
                    self.sse_error(canonical_from_rendered(self.proto, &rendered))
                }
            }
            Ok(Ok(UnifiedExecutionOutcome::FallbackToNode)) => {
                self.sse_error(CanonicalStreamError {
                    code: CompactString::const_new("upstream_error"),
                    message: "request cannot be served by the Rust dataplane".to_owned(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                })
            }
            Ok(Err(e)) => {
                let (canonical, _) = unified_error_canonical(
                    &self.dp,
                    self.pool_binding_mode,
                    self.is_explicit_gap,
                    self.panel_diagnostics,
                    e,
                );
                self.sse_error(canonical)
            }
            Err(join_err) => {
                warn!(error = %join_err, "unified dataplane task failed after keepalive commit");
                self.sse_error(CanonicalStreamError {
                    code: CompactString::const_new("upstream_error"),
                    message: "unified dataplane task failed".to_owned(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                })
            }
        }
    }
}

/// Recovers the canonical error from a rendered JSON error response so it can be re-encoded as
/// the inbound protocol's SSE error event with the same status and code.
pub(crate) fn canonical_from_rendered(
    proto: WireProtocol,
    rendered: &gateway_proto::wire::RenderedClientResponse,
) -> CanonicalStreamError {
    let body: Option<serde_json::Value> = serde_json::from_slice(&rendered.body).ok();
    let err_obj = body.as_ref().and_then(|v| v.get("error"));
    let field = |k: &str| {
        err_obj
            .and_then(|e| e.get(k))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let message = field("message")
        .unwrap_or_else(|| String::from_utf8_lossy(&rendered.body).trim().to_owned());
    let code = match proto {
        WireProtocol::Gemini => field("status"),
        _ => field("code").or_else(|| field("type")),
    }
    .unwrap_or_else(|| "upstream_error".to_owned());
    let status = rendered.status.as_u16();
    CanonicalStreamError {
        code: CompactString::from(code),
        message,
        status,
        retryable: matches!(status, 429 | 502 | 503 | 504 | 529),
        is_context_length_exceeded: false,
    }
}

/// Rest of a pre-first-byte keepalive stream once the unified task finished.
pub(crate) enum PreCommitTail {
    Stream(tokio::sync::mpsc::Receiver<Bytes>),
    Bytes(Bytes),
}

pub(crate) enum PreCommitRace<T> {
    /// The task finished before the keepalive delay: answer with its real HTTP status.
    Early(Result<T, tokio::task::JoinError>),
    /// `200 text/event-stream` committed; heartbeats then the tail flow through this channel.
    Committed(tokio::sync::mpsc::Receiver<Bytes>),
}

/// Aborts the spawned unified task when dropped, so a client disconnect drops the
/// `execute_unified` future (its `ClientCancelDropGuard` releases the scheduler lease).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Node `createDownstreamKeepalive().armAfter(delay)` for the Rust unified path: wait up to
/// `plan.delay` for the task (early failures keep their HTTP status), then commit SSE and send
/// `plan.frame` every `plan.interval` until the task yields its tail. Dropping the returned
/// receiver aborts the task.
pub(crate) async fn race_pre_commit_keepalive<T, F>(
    task: tokio::task::JoinHandle<T>,
    plan: gateway_upstream::PreCommitKeepalivePlan,
    finish: F,
) -> PreCommitRace<T>
where
    T: Send + 'static,
    F: FnOnce(Result<T, tokio::task::JoinError>) -> PreCommitTail + Send + 'static,
{
    let mut task = AbortOnDrop(task);
    tokio::select! {
        res = &mut task.0 => return PreCommitRace::Early(res),
        _ = tokio::time::sleep(plan.delay) => {}
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(32);
    plan.committed
        .store(true, std::sync::atomic::Ordering::Release);
    let _ = tx.try_send(plan.frame.clone());
    tokio::spawn(async move {
        let interval = plan.interval.max(std::time::Duration::from_millis(1));
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let res = loop {
            tokio::select! {
                _ = tx.closed() => return,
                res = &mut task.0 => break res,
                _ = ticker.tick() => {
                    if tx.send(plan.frame.clone()).await.is_err() {
                        return;
                    }
                }
            }
        };
        match finish(res) {
            PreCommitTail::Bytes(bytes) => {
                if !bytes.is_empty() {
                    let _ = tx.send(bytes).await;
                }
            }
            PreCommitTail::Stream(mut body_rx) => loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    chunk = body_rx.recv() => match chunk {
                        Some(chunk) => {
                            if tx.send(chunk).await.is_err() {
                                return;
                            }
                        }
                        None => break,
                    }
                }
            },
        }
    });
    PreCommitRace::Committed(rx)
}

fn committed_sse_response<A: Send + 'static, B: Send + 'static>(
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    inflight: A,
    conc_permit: B,
) -> Response {
    let body_stream = stream::unfold(
        (rx, inflight, conc_permit),
        |(mut rx, inflight, conc_permit)| async move {
            rx.recv()
                .await
                .map(|chunk| (Ok::<Bytes, Infallible>(chunk), (rx, inflight, conc_permit)))
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(HeaderName::from_static("x-accel-buffering"), "no")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod error_mapping_tests {
    use super::gateway_error_to_canonical;
    use gateway_upstream::GatewayError;

    #[test]
    fn gateway_error_to_canonical_splits_504_503_502() {
        let timeout_err =
            gateway_error_to_canonical(GatewayError::UpstreamTimeout("first-byte timeout".into()));
        assert_eq!(timeout_err.status, 504);
        assert_eq!(timeout_err.code.as_str(), "gateway_timeout");
        assert!(timeout_err.retryable);

        let store_err = gateway_error_to_canonical(GatewayError::Store(
            gateway_store::StoreError::Database("pool saturated".into()),
        ));
        assert_eq!(store_err.status, 503);
        assert_eq!(store_err.code.as_str(), "service_unavailable");
        assert!(store_err.retryable);

        let transport_err =
            gateway_error_to_canonical(GatewayError::Upstream("connection reset".into()));
        assert_eq!(transport_err.status, 502);
        assert_eq!(transport_err.code.as_str(), "upstream_error");
        assert!(transport_err.retryable);
    }
}
