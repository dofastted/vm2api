//! Image generation/edit routes (`POST /v1/images/{generations,edits}`, image-model bridge),
//! including the independent Gemini-images failover chain and Codex-images SSE/JSON dispatch.

use super::image_keepalive::{self, Heartbeat};
use super::image_only::delivery;
use super::{
    ActionAcquireSpec, ActionBillingLogSpec, ActionRisk, CodexAccountOpSpec,
    CodexImageStreamEvidence, ImageBridgeRendered, MAX_ACTION_RESPONSE_BYTES, QueueBudget,
    acquire_action_conc_and_recheck_quota, action_failure_report, body_has_gif_data_url,
    build_action_acquire_request, canonicalize_gemini_image_model, classify_action_failed_node,
    codex_vm_is_free_plan, desensitize_action_terminal_outcome,
    execute_codex_account_op_stream_with_failover, execute_codex_account_op_with_failover,
    forward_codex_image_quota_headers, header_trimmed, images_request_from_turn,
    is_failoverable_action_status, is_failoverable_gemini_image_response,
    is_gemini_routed_image_model, is_multipart_form_data, map_remote_image_materialize_error,
    materialize_images_request_body, normalize_gemini_image_outbound_body,
    normalize_image_edit_body, parse_json_object_or_400, parse_retry_after_header,
    payload_image_count, prepare_redacted_action_body, read_decompressed_request_parts,
    record_action_billing_and_log, render_image_model_answer, schedule_error_to_response,
};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, authenticate_and_gate_quota_bounded,
    is_model_allowed_by_key, localized_error_response, rollback_rpm_bounded,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{IMAGE_MODELS, ImageProvider, WireProtocol, resolve_image_model};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_sanitize::redactor::NativeRedactor;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord};
use gateway_upstream::LeaseGuard;
use gateway_upstream::craggemini_client::{
    GeminiHostWait, INVENTORY_UNAVAILABLE, inventory_withdrawn,
};
use scheduler_proto::{ModelFamily, NodeKey, NodeType};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) fn gemini_image_attempts(
    cfg: &gateway_upstream::FailoverConfig,
    routing: &Value,
) -> usize {
    cfg.resolve_gemini_max_switches(routing)
        .saturating_add(1)
        .min(cfg.max_total_attempts.max(1))
        .min(cfg.effective_account_cap())
        .clamp(1, 16)
}

pub(super) fn gemini_image_quota_failure(
    headers: &HeaderMap,
    raw: &str,
    now: u64,
) -> Option<scheduler_proto::FailureReport> {
    let class = gateway_upstream::quota_headers::classify_gemini_upstream_response(
        StatusCode::TOO_MANY_REQUESTS,
        headers,
        Some(raw),
        now,
    );
    if class.reason != scheduler_core::health::GEMINI_MODEL_QUOTA_EXHAUSTED {
        return None;
    }
    Some(scheduler_proto::FailureReport {
        http_status: 429,
        error_class: class.error_class,
        error_signature: Some(class.reason.to_string()),
        retry_after_sec: Some(class.retry_after_sec?),
        ..Default::default()
    })
}

pub(super) fn image_quota_response(reset: Option<u64>, now: u64) -> Response {
    let (payload, retry) = image_quota_payload(reset, now);
    let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(payload)).into_response();
    response.headers_mut().insert(header::RETRY_AFTER, retry);
    response
}

fn image_quota_payload(reset: Option<u64>, now: u64) -> (Value, HeaderValue) {
    let (error, delay) = gateway_upstream::gemini_pool_quota_error(reset, now);
    (
        json!({"error":{"type":"rate_limit_error", "code":error.code, "message":error.message}}),
        HeaderValue::from(delay),
    )
}

pub(super) fn image_schedule_error(
    dp: &GatewayDataPlane,
    model: &str,
    err: scheduler_proto::ScheduleError,
) -> Response {
    if let Some(until) =
        gateway_upstream::quota_headers::gemini_pool_reset_ms(&dp.engine, model, &err)
    {
        return image_quota_response(Some(until), dp.engine.now_ms());
    }
    schedule_error_to_response(err)
}

pub(super) fn gemini_host_error(proto: WireProtocol, code: &str) -> Response {
    let error = gateway_ir::CanonicalStreamError {
        code: code.into(),
        message: format!("Gemini temporarily unavailable ({code})"),
        status: 503,
        retryable: true,
        is_context_length_exceeded: false,
    };
    let mut response = crate::proxy::rendered_to_axum_response(
        gateway_proto::wire::error_localize::write_error_as(proto, &error),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Plan an authenticated Images or restricted Chat/Responses bridge request before admission.
pub async fn prepare_image_acquire(
    dp: &GatewayDataPlane,
    key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    body: &Value,
    path: &str,
    request_id: CompactString,
    deadline: tokio::time::Instant,
) -> Result<scheduler_proto::AcquireRequest, Response> {
    use super::image_routes::{ImageRouteError, ImageSnapshot, eligible_image_routes};
    use gateway_ir::ImageOperation;
    if crate::proxy::contains_forbidden(body) {
        return Err(crate::proxy::image_forbidden());
    }
    let operation = match path {
        "/v1/images/generations" => ImageOperation::Generations,
        "/v1/images/edits" => ImageOperation::Edits,
        "/v1/chat/completions" | "/v1/responses" => {
            let protocol = if path == "/v1/responses" {
                WireProtocol::OpenAiResponses
            } else {
                WireProtocol::OpenAiChat
            };
            let turn = images_request_from_turn(protocol, body)
                .map_err(|e| localized_error_response(protocol, 400, e.code, e.message))?;
            if turn.kind == "edits" {
                ImageOperation::Edits
            } else {
                ImageOperation::Generations
            }
        }
        _ => return Err(crate::proxy::image_forbidden()),
    };
    let spec = body
        .get("model")
        .and_then(Value::as_str)
        .and_then(gateway_ir::resolve_image_model)
        .ok_or_else(|| ImageRouteError::ModelDenied.into_response())?;
    let snapshot = tokio::time::timeout_at(deadline, ImageSnapshot::load(dp, key, headers))
        .await
        .map_err(|_| ImageRouteError::PolicyUnavailable.into_response())?
        .map_err(IntoResponse::into_response)?;
    let route = eligible_image_routes(key, spec, operation, &snapshot)
        .map_err(|err| match err {
            ImageRouteError::Unavailable
                if spec.provider == gateway_ir::ImageProvider::Google
                    && dp.engine.config_snapshot().raw.gemini_inventory_unavailable =>
            {
                gemini_host_error(WireProtocol::OpenAiResponses, INVENTORY_UNAVAILABLE)
            }
            _ => err.into_response(),
        })?
        .into_iter()
        .next()
        .ok_or_else(|| ImageRouteError::Unavailable.into_response())?;
    let default_pool = route.chosen_pool_id.as_str();
    build_action_acquire_request(
        dp,
        key,
        headers,
        ActionAcquireSpec {
            request_id,
            image_route: Some(&route),
            codex_body: Some(body),
            attempt_no: 1,
            model_family: route.family,
            protocol: "openai.images",
            model: route.canonical_id,
            default_pool,
            jev_downgrade_pool_id: None,
            exclude_nodes: Vec::new(),
            transient_tried_nodes: Vec::new(),
            force_no_queue: false,
            session_id_override: None,
            max_wait_ms: Some(
                deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64,
            ),
        },
    )
    .map_err(IntoResponse::into_response)
}

enum ImagesAuthorizedOutcome {
    DirectResponse(Response),
    Json {
        status: StatusCode,
        headers: HeaderMap,
        payload: Value,
    },
}

/// Bridges Chat Completions / Responses turns targeting `gpt-image-*` through the unified
/// `/v1/images/{generations,edits}` execution chain and renders back in the caller's protocol.
#[expect(
    clippy::too_many_arguments,
    reason = "Image model bridge inherits already-authenticated unified HTTP request context"
)]
pub(crate) async fn handle_image_model_bridge(
    dp: &GatewayDataPlane,
    proto: WireProtocol,
    req_id: CompactString,
    parts: http::request::Parts,
    inbound_body: Value,
    requested_model: String,
    api_key: ApiKeyAuthRecord,
    conc_permit: gateway_store::ConcurrencyPermit,
    inflight: InflightGuard,
    started_at: Instant,
    action_deadline: tokio::time::Instant,
) -> Response {
    if !crate::proxy::authorize_key_operation(&api_key, crate::proxy::KeyOperation::Other) {
        return crate::proxy::image_forbidden();
    }
    let turn = match images_request_from_turn(proto, &inbound_body) {
        Ok(t) => t,
        Err(err) => {
            let mut err_obj = serde_json::Map::new();
            err_obj.insert("type".to_owned(), json!("invalid_request_error"));
            err_obj.insert("code".to_owned(), json!(err.code));
            err_obj.insert("message".to_owned(), json!(err.message));
            if let Some(param) = err.param {
                err_obj.insert("param".to_owned(), json!(param));
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": Value::Object(err_obj) })),
            )
                .into_response();
        }
    };

    let stream = inbound_body.get("stream").and_then(Value::as_bool) == Some(true);
    let include_usage = inbound_body
        .get("stream_options")
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        == Some(true);

    // On the heap, so that the shared text route does not carry the image chain on its stack.
    let outcome = Box::pin(execute_images_authorized(
        dp,
        dp.fleet_store.routing(),
        turn.kind,
        req_id,
        parts,
        turn.body,
        false,
        api_key,
        conc_permit,
        inflight,
        started_at,
        action_deadline,
        None,
        proto,
        None,
    ))
    .await;

    match outcome {
        ImagesAuthorizedOutcome::DirectResponse(resp) => resp,
        ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        } => {
            if status.is_success() {
                match render_image_model_answer(
                    proto,
                    &payload,
                    &requested_model,
                    stream,
                    include_usage,
                ) {
                    Ok(ImageBridgeRendered::Json(answer)) => {
                        let mut resp = (StatusCode::OK, Json(answer)).into_response();
                        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                        resp
                    }
                    Ok(ImageBridgeRendered::Sse(sse)) => {
                        let mut resp = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                            .header(header::CACHE_CONTROL, "no-cache")
                            .body(Body::from(sse))
                            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                        resp
                    }
                    Err(err) => localized_error_response(proto, 502, err.code, err.message),
                }
            } else {
                let mut resp = (status, Json(payload)).into_response();
                if let Some(ra) = parse_retry_after_header(&up_headers) {
                    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                        resp.headers_mut().insert(header::RETRY_AFTER, hv);
                    }
                }
                forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                resp
            }
        }
    }
}

pub async fn handle_images(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    kind: &'static str,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let ingress = crate::proxy::IngressIdentity::new(req.headers_mut());
    let resp = Box::pin(handle_images_inner(
        state,
        dp,
        kind,
        ingress.id.clone(),
        req,
        inflight,
    ))
    .await;
    ingress.finish(resp, WireProtocol::OpenAiResponses).await
}

async fn handle_images_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    kind: &'static str,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().before_classification(&routing.raw);
    let eff_deadline_ms =
        gateway_upstream::effective_image_deadline_ms(eff_cfg.total_retry_deadline_ms);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(eff_deadline_ms);
    let (parts, plain_bytes) = match read_decompressed_request_parts(
        state,
        &routing.raw,
        req,
        action_deadline,
        eff_deadline_ms,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let ct = header_trimmed(&parts.headers, "content-type").unwrap_or_default();
    let parsed_from_multipart = kind == "edits" && is_multipart_form_data(&ct);
    let body = if parsed_from_multipart {
        match normalize_image_edit_body(&plain_bytes, &ct, true) {
            Ok(v) => v,
            Err(msg) => {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_image_edit",
                    msg,
                );
            }
        }
    } else {
        match parse_json_object_or_400(&plain_bytes) {
            Ok(v) => v,
            Err(resp) => return resp,
        }
    };

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let key_id_for_rb = api_key.id.clone();

    let (conc_permit, api_key) = match tokio::time::timeout_at(
        action_deadline,
        acquire_action_conc_and_recheck_quota(
            dp,
            &parts.headers,
            &parts.uri,
            api_key,
            WireProtocol::OpenAiResponses,
        ),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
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
                    key_id_for_rb.as_str(),
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "gateway_timeout",
                format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };
    let model = body["model"].as_str().map(str::trim).unwrap_or_default();
    let dispatch = match plan_image_dispatch(
        dp,
        &api_key,
        &parts.headers,
        model,
        true,
        WireProtocol::OpenAiResponses,
    ) {
        Ok(dispatch) => dispatch,
        Err(resp) => return resp,
    };
    let gemini_stream = body["stream"] == true
        && dispatch.wants_gemini_images
        && parts
            .headers
            .get(header::ACCEPT)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"text/event-stream"));
    let streams = body["stream"] == true && !model.is_empty() && !dispatch.wants_gemini_images;
    let keepalive = if streams {
        let routing = dp.fleet_store.routing_for_vendor(routing.clone(), "openai");
        gateway_upstream::plan_image_keepalive(None, &parts.headers, &routing.raw)
    } else {
        None
    };
    let (dp, plan) = (dp.clone(), keepalive.clone());
    let run = Box::pin(async move {
        match Box::pin(execute_images_authorized(
            &dp,
            routing,
            kind,
            req_id,
            parts,
            body,
            parsed_from_multipart,
            api_key,
            conc_permit,
            inflight,
            started_at,
            action_deadline,
            Some(dispatch),
            WireProtocol::OpenAiResponses,
            plan,
        ))
        .await
        {
            ImagesAuthorizedOutcome::DirectResponse(resp) => resp,
            ImagesAuthorizedOutcome::Json {
                status,
                headers: up_headers,
                payload,
            } => {
                if gemini_stream && status.is_success() {
                    return match super::image_only::delivery::render_json_stream(payload, kind) {
                        Ok((frames, _)) => (
                            [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
                            frames,
                        )
                            .into_response(),
                        Err(err) => err,
                    };
                }
                let mut resp = (status, Json(payload)).into_response();
                if let Some(ra) = parse_retry_after_header(&up_headers) {
                    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                        resp.headers_mut().insert(header::RETRY_AFTER, hv);
                    }
                }
                forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
                resp
            }
        }
    });
    image_keepalive::respond(keepalive, None, String::new(), run).await
}

async fn select_default_image_model(
    dp: &GatewayDataPlane,
    provider: ImageProvider,
    deadline: tokio::time::Instant,
    proto: WireProtocol,
) -> Result<String, Response> {
    use super::image_routes::{ImageRouteError, disabled_models};
    let (gpt, google) = tokio::time::timeout_at(deadline, dp.auth_store.image_model_policies())
        .await
        .map_err(|_| {
            localized_error_response(
                proto,
                504,
                "gateway_timeout",
                "Image model policy deadline exceeded",
            )
        })?
        .map_err(|_| ImageRouteError::PolicyUnavailable.into_response())?;
    let disabled = match provider {
        ImageProvider::Openai => gateway_ir::IMAGE_TOOL_MODELS
            .iter()
            .filter(|m| gateway_ir::is_image_tool_model_enabled(gpt.as_ref(), m.id) == Some(false))
            .map(|m| m.id)
            .collect(),
        ImageProvider::Google => {
            disabled_models(google, provider).map_err(IntoResponse::into_response)?
        }
    };
    let selected = IMAGE_MODELS
        .iter()
        .filter(|m| m.provider == provider && !disabled.contains(m.id))
        .min_by_key(|m| {
            let preferred = match provider {
                ImageProvider::Openai => m.upstream_default,
                ImageProvider::Google => m.id == super::image_params::DEFAULT_GEMINI_IMAGE_MODEL,
            };
            (!preferred, m.sort)
        })
        .ok_or_else(|| {
            localized_error_response(
                proto,
                400,
                "model_disabled",
                "All image models for this provider are disabled",
            )
        })?;
    Ok(selected.id.to_owned())
}

fn named_image_model(dp: &GatewayDataPlane, raw: &str) -> Option<String> {
    let bare = raw.rsplit('/').find(|s| !s.is_empty())?;
    let provider = if is_gemini_routed_image_model(raw) {
        ImageProvider::Google
    } else {
        ImageProvider::Openai
    };
    let known = |id: &str| {
        resolve_image_model(id).is_some() || dp.price_catalog.has_custom_image_price(id, provider)
    };
    if known(bare) {
        return Some(raw.to_owned());
    }
    gateway_upstream::pricing::catalog_id_candidates(raw, None)
        .into_iter()
        .find(|id| known(id))
}

struct ImageDispatch {
    named_model: Option<String>,
    wants_gemini_images: bool,
    is_gemini_image_key: bool,
    has_pool_binding: bool,
    resolved_explicit_pool: Option<CompactString>,
    scoped_members: Option<Vec<scheduler_proto::ResourceRoute>>,
    snap: Arc<scheduler_core::snapshot::IndexedSnapshot>,
    overlay: Option<gateway_store::resource_scope::ScopeOverride>,
}

fn plan_image_dispatch(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    raw_model: &str,
    direct_images: bool,
    error_proto: WireProtocol,
) -> Result<ImageDispatch, Response> {
    let named_model = if direct_images {
        named_image_model(dp, raw_model)
    } else {
        Some(raw_model.to_owned())
    };
    let needs_default = named_model.is_none();
    let mut is_gemini_image_model =
        is_gemini_routed_image_model(named_model.as_deref().unwrap_or(raw_model));
    let group_type = api_key.effective_group_type();
    let requested_pool_hdr = header_trimmed(headers, "x-vm2api-pool");
    let resolved_explicit_pool = api_key.resolve_requested_pool_id(requested_pool_hdr.as_deref());
    let has_pool_binding = resolved_explicit_pool.is_some() || api_key.has_pool_binding();
    let snap = dp.engine.config_snapshot();
    let overlay = dp.fleet_store.key_scope(api_key, &snap.raw);
    let image_routes = |family| {
        let mut routes =
            api_key.resource_routes(&snap.raw, requested_pool_hdr.as_deref(), Some(family), true);
        if let Some(overlay) = &overlay {
            overlay.restrict_routes(&mut routes);
        }
        routes
    };
    let (resolved_explicit_pool, scoped_members) = if api_key.has_resource_scope() {
        let mut routes = image_routes(if is_gemini_image_model {
            ModelFamily::Gemini
        } else {
            ModelFamily::Openai
        });
        if routes.is_empty() && needs_default && !is_gemini_image_model {
            routes = image_routes(ModelFamily::Gemini);
            is_gemini_image_model = true;
        }
        let Some(first) = routes.first() else {
            return Err(localized_error_response(
                error_proto,
                403,
                "pool_forbidden",
                "No authorized image accounts",
            ));
        };
        (Some(first.pool_id.clone()), Some(routes))
    } else {
        (resolved_explicit_pool, None)
    };
    let bound_pool_gemini_only = resolved_explicit_pool.as_deref().is_some_and(|pid| {
        snap.get_pool(pid).is_some_and(|p| {
            let has_gem = p
                .members
                .iter()
                .any(|m| m.enabled && m.node_type == NodeType::GeminiEnv);
            let has_codex = p
                .members
                .iter()
                .any(|m| m.enabled && m.node_type == NodeType::CodexVm);
            has_gem && !has_codex
        })
    });
    let is_gemini_image_key =
        !api_key.is_master_session() && !has_pool_binding && group_type == "gemini";
    let wants_gemini_images =
        is_gemini_image_key || is_gemini_image_model || (needs_default && bound_pool_gemini_only);
    if !api_key.is_master_session() && api_key.effective_category() == "api" && !has_pool_binding {
        return Err(localized_error_response(
            error_proto,
            403,
            "image_generation_unavailable",
            "API-only key cannot access OAuth image generation.",
        ));
    }

    if !api_key.is_master_session()
        && !api_key.allowed_models.is_empty()
        && (raw_model.is_empty() || !is_model_allowed_by_key(&api_key.allowed_models, raw_model))
    {
        return Err(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("此密钥不允许调用模型 {raw_model}"),
        ));
    }

    if is_gemini_image_key && !needs_default && !is_gemini_image_model {
        return Err(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("Gemini API key cannot access non-Gemini image model '{raw_model}'."),
        ));
    }

    Ok(ImageDispatch {
        named_model,
        wants_gemini_images,
        is_gemini_image_key,
        has_pool_binding,
        resolved_explicit_pool,
        scoped_members,
        snap,
        overlay,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Unified images execution shares auth, routing, failover, billing, and quota headers"
)]
async fn execute_images_authorized(
    dp: &GatewayDataPlane,
    routing: Arc<gateway_store::RoutingSnapshot>,
    kind: &'static str,
    req_id: CompactString,
    parts: http::request::Parts,
    mut body: Value,
    parsed_from_multipart: bool,
    api_key: ApiKeyAuthRecord,
    conc_permit: gateway_store::ConcurrencyPermit,
    inflight: InflightGuard,
    started_at: Instant,
    action_deadline: tokio::time::Instant,
    direct_dispatch: Option<ImageDispatch>,
    error_proto: WireProtocol,
    keepalive: Option<gateway_upstream::PreCommitKeepalivePlan>,
) -> ImagesAuthorizedOutcome {
    let requested_model = body["model"].as_str().unwrap_or_default().to_owned();
    let raw_model = requested_model.trim();
    let direct_images = direct_dispatch.is_some();
    let ImageDispatch {
        named_model,
        wants_gemini_images,
        is_gemini_image_key,
        has_pool_binding,
        resolved_explicit_pool,
        scoped_members,
        snap,
        overlay,
    } = match direct_dispatch {
        Some(dispatch) => dispatch,
        None => {
            match plan_image_dispatch(dp, &api_key, &parts.headers, raw_model, false, error_proto) {
                Ok(dispatch) => dispatch,
                Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
            }
        }
    };
    let group_type = api_key.effective_group_type();
    let routing = dp.fleet_store.routing_for_vendor(
        routing,
        if wants_gemini_images {
            "google"
        } else {
            "openai"
        },
    );
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let action_deadline = if routing.raw.get("vendors").is_some() {
        tokio::time::Instant::from_std(started_at)
            + Duration::from_millis(gateway_upstream::effective_image_deadline_ms(
                eff_cfg.total_retry_deadline_ms,
            ))
    } else {
        action_deadline
    };
    let mut conc = Some(conc_permit);
    let needs_default = named_model.is_none();
    let rewrite = named_model.as_deref() != Some(raw_model);
    let effective_model = if wants_gemini_images && (!needs_default || raw_model.is_empty()) {
        canonicalize_gemini_image_model(named_model.as_deref().unwrap_or(raw_model))
    } else if let Some(model) = named_model {
        model
    } else {
        let provider = if wants_gemini_images {
            ImageProvider::Google
        } else {
            ImageProvider::Openai
        };
        match select_default_image_model(dp, provider, action_deadline, error_proto).await {
            Ok(model) => model,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        }
    };
    if rewrite
        && !api_key.is_master_session()
        && !is_model_allowed_by_key(&api_key.allowed_models, &effective_model)
    {
        return ImagesAuthorizedOutcome::DirectResponse(
            super::image_routes::ImageRouteError::ModelDenied.into_response(),
        );
    }

    // P0-12: Materialize remote `http(s):` URLs in `image` / `images` / `mask` through
    // `gateway_upstream::media_materialize` (SSRF + 20 MiB + dimension validation).
    let mat_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
    if mat_rem.is_zero() {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            504,
            "gateway_timeout",
            "Images pre-commit deadline exceeded before remote image materialization",
        ));
    }
    let mut mat_opts = gateway_upstream::RemoteImageMaterializeOptions::default();
    mat_opts.fetch_timeout = mat_opts.fetch_timeout.min(mat_rem);
    if let Err(err) = materialize_images_request_body(&mut body, &mat_opts).await {
        return ImagesAuthorizedOutcome::DirectResponse(map_remote_image_materialize_error(
            error_proto,
            err,
        ));
    }

    if wants_gemini_images {
        let requested_pool_hdr = header_trimmed(&parts.headers, "x-vm2api-pool");
        let has_explicit_pool = !api_key.is_master_session()
            && (requested_pool_hdr.is_some() || api_key.has_pool_binding());
        let can_use_gemini = is_gemini_image_key
            || api_key.is_master_session()
            || group_type == "all"
            || has_explicit_pool;
        if !can_use_gemini {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                403,
                "gemini_key_required",
                format!(
                    "API key group '{group_type}' cannot access Gemini image model '{raw_model}'."
                ),
            ));
        }
        if !api_key.is_master_session() {
            if let Some(pid) = resolved_explicit_pool.as_deref().filter(|pid| {
                !scheduler_core::snapshot::IndexedSnapshot::is_builtin_virtual_pool_id(pid)
            }) {
                if let Some(pool) = snap
                    .get_pool(pid)
                    .filter(|p| p.enabled && p.members.iter().any(|m| m.enabled))
                {
                    let has_gemini_member = pool
                        .members
                        .iter()
                        .any(|m| m.enabled && m.node_type == NodeType::GeminiEnv);
                    if !has_gemini_member {
                        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                            error_proto,
                            403,
                            "gemini_key_required",
                            format!("Pool '{pid}' does not provide Gemini image access."),
                        ));
                    }
                }
            }
        }
        if routing
            .raw
            .get("gemini")
            .and_then(|g| g.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                400,
                "gemini_disabled",
                "Gemini routing is disabled.",
            ));
        }

        let mut risk = match ActionRisk::admit(
            dp,
            &api_key,
            &parts.headers,
            &req_id,
            "openai.images",
            &effective_model,
            "__virtual_gemini__",
            ModelFamily::Gemini,
            &body,
        ) {
            Ok(risk) => risk,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };

        let mut outbound = body.clone();
        if let Err(msg) = normalize_gemini_image_outbound_body(&mut outbound, &effective_model) {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                400,
                "invalid_image_request",
                msg,
            ));
        }
        let (redaction_enabled, id_map) =
            match prepare_redacted_action_body(&routing.raw, &mut outbound) {
                Ok(v) => v,
                Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
            };
        let (fb_ms, idle_ms) = eff_cfg.resolve_gemini_timeouts_ms(&routing.raw);
        let fb_timeout =
            gateway_upstream::effective_image_timeout(Duration::from_millis(fb_ms.max(1)));
        let idle_timeout =
            gateway_upstream::effective_image_timeout(Duration::from_millis(idle_ms.max(1)));
        let max_attempts = gemini_image_attempts(&eff_cfg, &routing.raw);

        let dp = &match dp
            .for_billable_dispatch(&api_key, &req_id, error_proto, action_deadline)
            .await
        {
            Ok(scoped) => scoped,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };
        let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
        let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
            std::collections::HashMap::new();
        let mut queue_recovered = false;
        let mut queue = QueueBudget::new("openai.images");
        let mut active_lease: Option<LeaseGuard> = None;
        let mut last_outcome: Option<(
            StatusCode,
            HeaderMap,
            Value,
            String,
            String,
            Option<scheduler_proto::QuotaHeaders>,
        )> = None;
        let mut attempts_done: u32 = 0;
        let mut pool_reset = None;
        let mut quota_failure = None;
        let mut last_was_quota = false;

        let mut host_wait = GeminiHostWait::default();
        let mut attempt_idx = 0;
        while attempt_idx < max_attempts {
            attempt_idx += 1;
            let attempt_rem =
                action_deadline.saturating_duration_since(tokio::time::Instant::now());
            let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
            let max_wait_ms = Some(queue.wait_ms(attempt_rem_ms));
            let force_no_queue = queue_recovered || queue.spent();
            let build_request = |risk: &ActionRisk<'_>| {
                build_action_acquire_request(
                    dp,
                    &api_key,
                    &parts.headers,
                    ActionAcquireSpec {
                        image_route: None,
                        request_id: risk.scheduler_request_id(),
                        codex_body: None,
                        attempt_no: host_wait.scheduler_attempt(attempt_idx as u32),
                        model_family: ModelFamily::Gemini,
                        protocol: "openai.images",
                        model: &effective_model,
                        default_pool: "__virtual_gemini__",
                        jev_downgrade_pool_id: risk.downgrade_pool_id(),
                        exclude_nodes: hard_exclude_nodes.clone(),
                        transient_tried_nodes: transient_tried_nodes.clone(),
                        force_no_queue,
                        session_id_override: None,
                        max_wait_ms,
                    },
                )
            };
            let req_acq = match build_request(&risk) {
                Ok(req) => req,
                Err(err) => return ImagesAuthorizedOutcome::DirectResponse(err.into_response()),
            };
            let queued = tokio::time::Instant::now();
            let acquired = if let Some(prev_guard) = active_lease.take() {
                let (st_code, fail_code, fail_msg, ra, prev_qh) = last_outcome
                    .as_ref()
                    .map(|(st, hdrs, val, _, _, qh)| {
                        (
                            st.as_u16(),
                            val.get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str)
                                .or_else(|| val.get("code").and_then(Value::as_str))
                                .map(str::to_owned),
                            val.get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(Value::as_str)
                                .or_else(|| val.get("error").and_then(Value::as_str))
                                .map(str::to_owned),
                            parse_retry_after_header(hdrs),
                            qh.clone(),
                        )
                    })
                    .unwrap_or((
                        502,
                        Some("gemini_inference_failed".to_owned()),
                        None,
                        None,
                        None,
                    ));
                let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
                let fail = quota_failure.take().unwrap_or_else(|| {
                    action_failure_report(
                        st_code,
                        fail_code.as_deref(),
                        fail_msg.as_deref(),
                        ra,
                        prev_exit_id,
                        prev_qh,
                    )
                });
                if attempt_rem_ms == 0 {
                    prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                    if last_was_quota {
                        pool_reset =
                            gateway_upstream::gemini_pool_reset_after_release(&dp.engine, req_acq)
                                .await;
                    }
                    if last_outcome.is_some() {
                        break;
                    }
                    return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                        error_proto,
                        504,
                        "gemini_inference_failed",
                        "Gemini images retry deadline exceeded",
                    ));
                }
                match prev_guard
                    .switch_to_before(fail, req_acq, action_deadline)
                    .await
                {
                    Ok((next, next_guard)) => {
                        active_lease = Some(next_guard);
                        next
                    }
                    Err(sched_err) => {
                        if last_outcome.is_some() {
                            if last_was_quota {
                                pool_reset = gateway_upstream::gemini_pool_reset_ms(
                                    &dp.engine,
                                    &effective_model,
                                    &sched_err,
                                );
                            }
                            break;
                        }
                        return ImagesAuthorizedOutcome::DirectResponse(
                            schedule_error_to_response(sched_err),
                        );
                    }
                }
            } else {
                match dp
                    .engine
                    .acquire_with_deadline(req_acq, Some(action_deadline))
                    .await
                {
                    Ok(acq) => {
                        active_lease = Some(
                            LeaseGuard::with_node(
                                Arc::clone(&dp.engine),
                                acq.lease_id.clone(),
                                acq.selected_node.node_key.clone(),
                            )
                            .renewing(),
                        );
                        acq
                    }
                    Err(sched_err) if inventory_withdrawn(&dp.engine, &sched_err) => {
                        if host_wait
                            .recovered(
                                dp.failover.gemini_client(),
                                &dp.engine,
                                INVENTORY_UNAVAILABLE,
                                None,
                                action_deadline.into_std(),
                            )
                            .await
                        {
                            attempt_idx -= 1;
                            continue;
                        }
                        return ImagesAuthorizedOutcome::DirectResponse(gemini_host_error(
                            error_proto,
                            INVENTORY_UNAVAILABLE,
                        ));
                    }
                    Err(sched_err) => {
                        return ImagesAuthorizedOutcome::DirectResponse(image_schedule_error(
                            dp,
                            &effective_model,
                            sched_err,
                        ));
                    }
                }
            };
            queue.charge(queued);

            match risk
                .review(dp, &acquired, &mut active_lease, action_deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    // The reviewed account was never used: the reselection is this attempt.
                    attempt_idx -= 1;
                    continue;
                }
                Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
            }
            attempts_done = attempt_idx as u32;
            let node = &acquired.selected_node;
            *node_attempt_counts
                .entry(node.node_key.clone())
                .or_insert(0) += 1;
            if acquired.explain.affinity.why
                == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake)
            {
                queue_recovered = true;
            }
            let vm_rec = dp.fleet_store.get_vm(node.node_id.as_str());
            let vm_exit_id = vm_rec.as_deref().and_then(VmRuntimeRecord::exit_id);
            if let Some(ref mut guard) = active_lease {
                guard.set_exit_id(vm_exit_id.clone());
            }
            let vm_id = node.node_id.to_string();
            let acct_id = vm_rec
                .as_ref()
                .and_then(|v| v.account_id.as_deref())
                .unwrap_or(node.node_id.as_str())
                .to_owned();

            let mut fwd_hdrs = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(req_id.as_str()) {
                fwd_hdrs.insert(header::HeaderName::from_static("x-request-id"), hv);
            }
            if !acct_id.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(acct_id.as_str()) {
                    fwd_hdrs.insert(header::HeaderName::from_static("x-account-id"), hv);
                }
            }
            let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
            if hop_rem.is_zero() {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                }
                if last_outcome.is_some() {
                    break;
                }
                return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                    error_proto,
                    504,
                    "gemini_inference_failed",
                    "Gemini images retry deadline exceeded",
                ));
            }
            let dispatch_fut = dp.failover.gemini_client().dispatch_images(
                vm_rec.as_deref(),
                kind,
                &outbound,
                &fwd_hdrs,
                fb_timeout.min(hop_rem),
                idle_timeout.min(hop_rem),
                node.gemini_binding.as_deref(),
            );
            let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
                Ok(res) => res,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                504,
                                Some("gemini_inference_failed"),
                                Some("Gemini images retry deadline exceeded"),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    if last_outcome.is_some() {
                        break;
                    }
                    return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                        error_proto,
                        504,
                        "gemini_inference_failed",
                        "Gemini images retry deadline exceeded",
                    ));
                }
            };
            match dispatch_res {
                Ok(mut resp) => {
                    let raw = match tokio::time::timeout_at(
                        action_deadline,
                        resp.body.collect_bounded(MAX_ACTION_RESPONSE_BYTES),
                    )
                    .await
                    {
                        Ok(Ok(b)) => b,
                        Ok(Err(e)) => {
                            let is_to = matches!(
                                e.kind,
                                gateway_upstream::UpstreamTransportKind::Timeout
                                    | gateway_upstream::UpstreamTransportKind::IdleTimeout
                            );
                            let st = if is_to { 504 } else { 502 };
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        st,
                                        Some("gemini_inference_failed"),
                                        Some(&e.to_string()),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return ImagesAuthorizedOutcome::DirectResponse(
                                localized_error_response(
                                    error_proto,
                                    st,
                                    "gemini_inference_failed",
                                    e.to_string(),
                                ),
                            );
                        }
                        Err(_) => {
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        504,
                                        Some("gemini_inference_failed"),
                                        Some("Gemini images response body deadline exceeded"),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return ImagesAuthorizedOutcome::DirectResponse(
                                localized_error_response(
                                    error_proto,
                                    504,
                                    "gemini_inference_failed",
                                    "Gemini images response body deadline exceeded",
                                ),
                            );
                        }
                    };
                    let raw_text = String::from_utf8_lossy(&raw).into_owned();
                    let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
                        json!({
                            "error": {
                                "type": if resp.status.is_server_error() { "server_error" } else { "invalid_request_error" },
                                "code": "gemini_inference_failed",
                                "message": raw_text.chars().take(300).collect::<String>(),
                            }
                        })
                    });
                    let qh = if !resp.status.is_success() {
                        let image_blocked =
                            gateway_upstream::quota_headers::is_craggemini_image_blocked(
                                resp.status.as_u16(),
                                &parsed,
                            );
                        let diagnostic_body = (!image_blocked).then_some(raw_text.as_str());
                        let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                            &dp.engine,
                            node.node_key.clone(),
                            resp.status,
                            &resp.headers,
                            diagnostic_body,
                        );
                        gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                            &resp.headers,
                            diagnostic_body,
                            dp.engine.now_ms(),
                        )
                    } else {
                        None
                    };
                    if resp.status == StatusCode::TOO_MANY_REQUESTS {
                        quota_failure = gemini_image_quota_failure(
                            &resp.headers,
                            &raw_text,
                            dp.engine.now_ms(),
                        );
                    }
                    last_was_quota = quota_failure.is_some();
                    let can_failover = payload_image_count(&parsed) == 0
                        && is_failoverable_gemini_image_response(
                            resp.status,
                            &resp.headers,
                            &raw_text,
                        );
                    if !can_failover || attempt_idx == max_attempts {
                        if let Some(guard) = active_lease.take() {
                            if let Some(fail) = quota_failure.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    fail,
                                    None,
                                );
                                if let Ok(req) = build_request(&risk) {
                                    pool_reset = gateway_upstream::gemini_pool_reset_after_release(
                                        &dp.engine, req,
                                    )
                                    .await;
                                }
                            } else if resp.status.is_success()
                                || !is_failoverable_action_status(resp.status)
                            {
                                guard.commit();
                                guard.release_ok(None, None, None);
                            } else {
                                let ra = parse_retry_after_header(&resp.headers);
                                let code = parsed
                                    .get("error")
                                    .and_then(|e| e.get("code"))
                                    .and_then(Value::as_str);
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        resp.status.as_u16(),
                                        code,
                                        None,
                                        ra,
                                        vm_exit_id.clone(),
                                        qh.clone(),
                                    ),
                                    None,
                                );
                            }
                        }
                        last_outcome =
                            Some((resp.status, resp.headers, parsed, vm_id, acct_id, qh));
                        break;
                    }
                    if last_was_quota {
                        hard_exclude_nodes.push(node.node_key.clone());
                        last_outcome =
                            Some((resp.status, resp.headers, parsed, vm_id, acct_id, qh));
                        continue;
                    }
                    classify_action_failed_node(
                        node.node_key.clone(),
                        resp.status.as_u16(),
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    last_outcome = Some((resp.status, resp.headers, parsed, vm_id, acct_id, qh));
                }
                Err(gateway_upstream::GatewayError::Blocked {
                    http_status: 503,
                    code,
                    ..
                }) if code == gateway_upstream::GEMINI_ENV_COLD => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_aborted(Some(code.to_string()));
                    }
                    if attempt_idx == max_attempts {
                        return ImagesAuthorizedOutcome::DirectResponse(gemini_host_error(
                            error_proto,
                            &code,
                        ));
                    }
                    hard_exclude_nodes.push(node.node_key.clone());
                }
                Err(gateway_upstream::GatewayError::Blocked {
                    http_status: 503,
                    code,
                    ..
                }) if gateway_upstream::is_host_block(&code) => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_aborted(Some(code.to_string()));
                    }
                    let generation = node
                        .gemini_binding
                        .as_ref()
                        .and_then(|b| b.credential_generation.as_deref());
                    if host_wait
                        .recovered(
                            dp.failover.gemini_client(),
                            &dp.engine,
                            &code,
                            Some((&acct_id, generation)),
                            action_deadline.into_std(),
                        )
                        .await
                    {
                        if let Some(count) = node_attempt_counts.get_mut(&node.node_key) {
                            *count -= 1;
                        }
                        attempt_idx -= 1;
                        continue;
                    }
                    return ImagesAuthorizedOutcome::DirectResponse(gemini_host_error(
                        error_proto,
                        &code,
                    ));
                }
                Err(e) => {
                    let is_to = e.is_timeout();
                    let st = if is_to { 504 } else { 502 };
                    if is_to || attempt_idx == max_attempts {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                action_failure_report(
                                    st,
                                    Some("gemini_inference_failed"),
                                    Some(&e.to_string()),
                                    None,
                                    vm_exit_id.clone(),
                                    None,
                                ),
                                None,
                            );
                        }
                        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                            error_proto,
                            st,
                            "gemini_inference_failed",
                            e.to_string(),
                        ));
                    }
                    classify_action_failed_node(
                        node.node_key.clone(),
                        st,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    last_outcome = Some((
                        if is_to {
                            StatusCode::GATEWAY_TIMEOUT
                        } else {
                            StatusCode::BAD_GATEWAY
                        },
                        HeaderMap::new(),
                        json!({
                            "error": {
                                "type": "server_error",
                                "code": "gemini_inference_failed",
                                "message": e.to_string(),
                            }
                        }),
                        vm_id,
                        acct_id,
                        None,
                    ));
                }
            }
        }

        let Some((mut status, mut up_headers, mut payload, vm_id, acct_id, _)) = last_outcome
        else {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                502,
                "gemini_inference_failed",
                "Gemini image request failed.",
            ));
        };
        if redaction_enabled {
            NativeRedactor::restore_json_value(&mut payload, &id_map);
        }
        let panel_diagnostics =
            gateway_upstream::unified::is_panel_diagnostics_request(&api_key, &parts.headers);
        if status == StatusCode::TOO_MANY_REQUESTS && last_was_quota {
            let (body, retry) = image_quota_payload(pool_reset, dp.engine.now_ms());
            payload = body;
            up_headers.insert(header::RETRY_AFTER, retry);
        } else {
            status = desensitize_action_terminal_outcome(
                status,
                &mut up_headers,
                &mut payload,
                panel_diagnostics,
            );
        }
        let usage_val = payload
            .get("usageMetadata")
            .or_else(|| payload.get("usage"))
            .filter(|v| v.is_object() && payload_image_count(&payload) > 0)
            .cloned();
        let err_code = if status.is_success() {
            None
        } else {
            payload
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let err_msg = if status.is_success() {
            None
        } else {
            payload
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        record_action_billing_and_log(
            dp,
            &api_key,
            &parts.headers,
            conc.take(),
            inflight,
            action_deadline,
            ActionBillingLogSpec {
                request_id: &req_id,
                method: "POST",
                path: parts.uri.path(),
                protocol: "openai.images",
                via: "gemini-images",
                req_model: &requested_model,
                up_model: &effective_model,
                vm_id: Some(&vm_id),
                account_id: Some(&acct_id),
                status: status.as_u16(),
                attempt_count: attempts_done as i32,
                duration_ms: started_at.elapsed().as_millis() as i64,
                usage_json: usage_val.as_ref(),
                is_images: true,
                codex_images: None,
                media: None,
                inbound_val: Some(&body),
                outbound_val: None,
                response_val: Some(&payload),
                response_headers: Some(&up_headers),
                error_code: err_code,
                error_message: err_msg,
            },
        )
        .await;
        return ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        };
    }

    // Codex Images Path
    if !api_key.is_master_session() && !has_pool_binding && !matches!(group_type, "all" | "openai")
    {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        ));
    }
    if !api_key.is_master_session() {
        if let Some(pid) = resolved_explicit_pool.as_deref().filter(|pid| {
            !scheduler_core::snapshot::IndexedSnapshot::is_builtin_virtual_pool_id(pid)
        }) {
            if let Some(pool) = snap
                .get_pool(pid)
                .filter(|p| p.enabled && p.members.iter().any(|m| m.enabled))
            {
                let has_codex_member = pool
                    .members
                    .iter()
                    .any(|m| m.enabled && m.node_type == NodeType::CodexVm);
                if !has_codex_member {
                    return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                        error_proto,
                        403,
                        "pool_unavailable",
                        format!("Pool '{pid}' has no enabled members for openai image models."),
                    ));
                }
            }
        }
    }
    if parsed_from_multipart && body_has_gif_data_url(&body) {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            400,
            "invalid_image_edit",
            "Image edit uploads must be PNG, JPEG or WebP",
        ));
    }
    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        ));
    }
    if !needs_default && gateway_ir::canonical_image_tool_model(&effective_model).is_some() {
        let gpt_policy = match tokio::time::timeout_at(
            action_deadline,
            dp.auth_store.read_setting_json("gpt_model_policy"),
        )
        .await
        {
            Ok(Ok(val)) => val,
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    model = %raw_model,
                    "failed to read gpt_model_policy for Codex image gate; failing open"
                );
                None
            }
            Err(_) => {
                return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                    error_proto,
                    504,
                    "gateway_timeout",
                    "Images pre-commit deadline exceeded before GPT image model policy check",
                ));
            }
        };
        if gateway_ir::is_image_tool_model_enabled(gpt_policy.as_ref(), &effective_model)
            == Some(false)
        {
            return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
                error_proto,
                400,
                "model_disabled",
                format!("image model '{raw_model}' is disabled by gateway GPT model policy"),
            ));
        }
    }

    // Exclude Free-plan GPT slots globally (`handle-codex.mjs:2655-2672`).
    let mut free_excluded_nodes: Vec<NodeKey> = Vec::new();
    let mut free_excluded_count = 0usize;
    let mut usable_count = 0usize;
    let (owner_id_opt, owner_strict) = api_key.resolve_scheduler_owner_scope(false);
    let effective_pool_id = resolved_explicit_pool
        .clone()
        .unwrap_or_else(|| CompactString::const_new("__virtual_codex__"));
    let pool_cfg = snap.raw.pools.iter().find(|p| p.id == effective_pool_id);
    let has_fallback_pool = pool_cfg.is_some_and(|p| p.fallback_pool_id.is_some());
    let managed_pool_members: Option<Vec<&NodeKey>> = if let Some(routes) = &scoped_members {
        Some(routes.iter().flat_map(|r| &r.node_keys).collect())
    } else if has_pool_binding {
        pool_cfg.map(|p| {
            p.members
                .iter()
                .filter(|m| m.enabled)
                .map(|m| &m.node_key)
                .collect()
        })
    } else {
        None
    };

    for node in snap
        .raw
        .nodes
        .iter()
        .filter(|n| n.enabled && n.node_type == NodeType::CodexVm)
    {
        if overlay
            .as_ref()
            .is_some_and(|o| !o.nodes.contains(&node.node_key))
        {
            continue;
        }
        if managed_pool_members.is_none() {
            if let Some(ref owner) = owner_id_opt {
                let mismatch = match node.owner_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(no) => no != owner.as_str(),
                    None => owner.as_str() != "__platform__" && owner_strict,
                };
                if mismatch {
                    continue;
                }
            }
        }
        let in_scope = match managed_pool_members.as_ref() {
            Some(members) => members.iter().any(|nk| **nk == node.node_key),
            None => {
                api_key.allowed_vms.is_empty()
                    || api_key
                        .allowed_vms
                        .iter()
                        .any(|id| id == node.node_id || id == node.node_key)
            }
        };
        let is_free = node
            .plan_tier
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("free"))
            || dp
                .fleet_store
                .get_vm(node.node_id.as_str())
                .is_some_and(|vm| codex_vm_is_free_plan(&vm));
        if is_free {
            free_excluded_nodes.push(node.node_key.clone());
            if in_scope {
                free_excluded_count += 1;
            }
        } else if in_scope {
            usable_count += 1;
        }
    }
    if usable_count == 0 && free_excluded_count > 0 && !has_fallback_pool {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "image_generation_unavailable",
            "Image generation is not available on Free-plan GPT slots",
        ));
    }

    let mut risk = match ActionRisk::admit(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.images",
        &effective_model,
        "__virtual_codex__",
        ModelFamily::Openai,
        &body,
    ) {
        Ok(risk) => risk,
        Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
    };

    let mut outbound = body.clone();
    if rewrite {
        outbound["model"] = json!(effective_model);
    }
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };
    if let Some(scope) = CodexKeyScope::from_routing(&routing.raw, api_key.id.as_str()) {
        scope.body(&mut outbound);
    }
    let op = if kind == "edits" {
        "images_edit"
    } else {
        "images_generate"
    };
    let dp = &match dp
        .for_billable_dispatch(&api_key, &req_id, error_proto, action_deadline)
        .await
    {
        Ok(scoped) => scoped,
        Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
    };
    let wants_stream =
        direct_images && outbound.get("stream").and_then(Value::as_bool) == Some(true);
    let spec = CodexAccountOpSpec {
        request_id: &req_id,
        op,
        protocol: "openai.images",
        model: &effective_model,
        outbound_body: &outbound,
        exclude_nodes: free_excluded_nodes,
        action_deadline,
    };
    let mut json_lease = None;
    let (mut status, mut up_headers, mut payload, vm_id, account_id, attempts) = 'dispatch: {
        if !wants_stream {
            break 'dispatch match execute_codex_account_op_with_failover(
                dp,
                &api_key,
                &parts.headers,
                spec,
                &mut risk,
            )
            .await
            {
                Ok(result) => result,
                Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
            };
        }
        let start = match execute_codex_account_op_stream_with_failover(
            dp,
            &api_key,
            &parts.headers,
            spec,
            &mut risk,
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };

        let status = start.status;
        let up_headers = start.headers;
        let mut up_body = start.body;
        let lease_opt = start.lease;
        let vm_id = start.vm_id;
        let account_id = start.account_id;
        let attempts = start.attempts;
        if status.is_success()
            && delivery::media_type(&up_headers).eq_ignore_ascii_case("application/json")
        {
            // Keep the lease until the buffered response has produced complete events.
            json_lease = lease_opt;
            let (status, payload) =
                match read_image_stream_json(&mut up_body, action_deadline).await {
                    Ok(payload) => (StatusCode::OK, payload),
                    Err((status, code)) => (status, image_stream_error(code)),
                };
            break 'dispatch (status, up_headers, payload, vm_id, account_id, attempts);
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

        let dp_bg = dp.clone();
        let api_key_bg = api_key.clone();
        let req_headers_bg = parts.headers.clone();
        let up_headers_bg = up_headers.clone();
        let req_path_bg = parts.uri.path().to_owned();
        let req_id_bg = req_id.clone();
        let inbound_bg = body.clone();
        let outbound_bg = outbound.clone();
        let mut conc_bg = conc.take();
        let risk_guard = risk.guard.take();

        tokio::spawn(async move {
            let _risk_guard = risk_guard;
            let mut decoder =
                gateway_proto::sse::Utf8SseFrameDecoder::new(MAX_ACTION_RESPONSE_BYTES);
            let mut evidence = CodexImageStreamEvidence::default();
            let mut transport_err: Option<String> = None;
            let mut beat = Heartbeat::new(keepalive.as_ref());
            loop {
                let read = beat.during(up_body.next_chunk(), &tx, decoder.at_frame_boundary());
                let chunk = match tokio::time::timeout_at(action_deadline, read).await {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(e))) => {
                        transport_err = Some(e.to_string());
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        transport_err = Some("Image stream deadline exceeded".to_owned());
                        break;
                    }
                };
                let Ok(events) = decoder.push_events(&chunk) else {
                    transport_err =
                        Some("Image stream frame exceeded the response limit".to_owned());
                    break;
                };
                for (name, data) in events {
                    evidence.observe(name.as_deref(), &data);
                }
                // A client which stopped reading must not hold the account past the deadline.
                let sent = tokio::time::timeout_at(action_deadline, tx.send(Ok(chunk))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
                beat.reset();
            }
            if let Some(err) = &transport_err {
                // An event inside an unfinished frame would be read as a part of it.
                let last = if decoder.at_frame_boundary() {
                    Ok(image_keepalive::error_event(
                        "image_stream_failed",
                        "Image request could not be completed",
                    ))
                } else {
                    Err(std::io::Error::other(err.clone()))
                };
                let _ = tokio::time::timeout_at(action_deadline, tx.send(last)).await;
            }
            if let Some((name, data)) = decoder.finish_events() {
                evidence.observe(name.as_deref(), &data);
            }
            let success = transport_err.is_none() && status.is_success() && evidence.delivered();
            drop(tx);

            if let Some(guard) = lease_opt {
                if success {
                    guard.commit_images(evidence.completed);
                    guard.release_ok(None, None, None);
                } else {
                    guard.release_failure(
                        scheduler_proto::ReleaseOutcome::Error,
                        action_failure_report(
                            502,
                            Some("image_stream_failed"),
                            transport_err.as_deref(),
                            None,
                            None,
                            None,
                        ),
                        None,
                    );
                }
            }

            let billing_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            record_action_billing_and_log(
                &dp_bg,
                &api_key_bg,
                &req_headers_bg,
                conc_bg.take(),
                inflight,
                billing_deadline,
                ActionBillingLogSpec {
                    request_id: &req_id_bg,
                    method: "POST",
                    path: &req_path_bg,
                    protocol: "openai.images",
                    via: "codex-images-sse",
                    req_model: &requested_model,
                    up_model: &effective_model,
                    vm_id: Some(&vm_id),
                    account_id: Some(&account_id),
                    status: if success { status.as_u16() } else { 502 },
                    attempt_count: attempts as i32,
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    usage_json: evidence.usage.as_ref(),
                    is_images: true,
                    codex_images: success.then_some(evidence.completed),
                    media: None,
                    inbound_val: Some(&inbound_bg),
                    outbound_val: Some(&outbound_bg),
                    response_val: None,
                    response_headers: Some(&up_headers_bg),
                    error_code: if transport_err.is_some() {
                        Some("upstream_transport".to_owned())
                    } else {
                        (!success).then(|| "image_stream_failed".to_owned())
                    },
                    error_message: transport_err,
                },
            )
            .await;
        });

        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let content_type = up_headers
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("text/event-stream; charset=utf-8"));
        let mut resp = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
        return ImagesAuthorizedOutcome::DirectResponse(resp);
    };

    if redaction_enabled {
        NativeRedactor::restore_json_value(&mut payload, &id_map);
    }
    let panel_diagnostics =
        gateway_upstream::unified::is_panel_diagnostics_request(&api_key, &parts.headers);
    status = desensitize_action_terminal_outcome(
        status,
        &mut up_headers,
        &mut payload,
        panel_diagnostics,
    );
    let images = payload_image_count(&payload);
    let mut usage_val = payload
        .get("usage")
        .filter(|v| v.is_object() && images > 0)
        .cloned();
    let mut events = None;
    if wants_stream && status.is_success() {
        if delivery::has_completed_images(&payload)
            && let Ok((bytes, _)) = delivery::render_json_stream(payload.take(), kind)
        {
            events = Some(bytes);
        } else {
            status = StatusCode::BAD_GATEWAY;
            payload = image_stream_error("invalid_image_response");
            usage_val = None;
        }
    }
    let err_code = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let err_msg = if status.is_success() {
        None
    } else {
        payload
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if let Some(guard) = json_lease {
        if events.is_some() {
            guard.commit_images(images);
            guard.release_ok(None, None, None);
        } else {
            guard.release_failure(
                scheduler_proto::ReleaseOutcome::Error,
                action_failure_report(
                    status.as_u16(),
                    err_code.as_deref(),
                    err_msg.as_deref(),
                    None,
                    None,
                    None,
                ),
                None,
            );
        }
    }
    record_action_billing_and_log(
        dp,
        &api_key,
        &parts.headers,
        conc.take(),
        inflight,
        action_deadline,
        ActionBillingLogSpec {
            request_id: &req_id,
            method: "POST",
            path: parts.uri.path(),
            protocol: "openai.images",
            via: "codex-images",
            req_model: &requested_model,
            up_model: &effective_model,
            vm_id: Some(&vm_id),
            account_id: Some(&account_id),
            status: status.as_u16(),
            attempt_count: attempts as i32,
            duration_ms: started_at.elapsed().as_millis() as i64,
            usage_json: usage_val.as_ref(),
            is_images: true,
            codex_images: status.is_success().then_some(images),
            media: None,
            inbound_val: Some(&body),
            outbound_val: Some(&outbound),
            response_val: events.is_none().then_some(&payload),
            response_headers: Some(&up_headers),
            error_code: err_code,
            error_message: err_msg,
        },
    )
    .await;

    if let Some(bytes) = events {
        let mut resp = Response::new(Body::from(bytes));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        forward_codex_image_quota_headers(&up_headers, resp.headers_mut());
        return ImagesAuthorizedOutcome::DirectResponse(resp);
    }
    ImagesAuthorizedOutcome::Json {
        status,
        headers: up_headers,
        payload,
    }
}

fn image_stream_error(code: &str) -> Value {
    json!({"error": {"type": "api_error", "code": code, "message": "Image request could not be completed"}})
}

async fn read_image_stream_json(
    body: &mut gateway_upstream::CodexBodyStream,
    deadline: tokio::time::Instant,
) -> Result<Value, (StatusCode, &'static str)> {
    let timeout = (StatusCode::GATEWAY_TIMEOUT, "worker_timeout");
    let bytes = tokio::time::timeout_at(deadline, body.collect_bounded(MAX_ACTION_RESPONSE_BYTES))
        .await
        .map_err(|_| timeout)?
        .map_err(|err| match err.kind {
            gateway_upstream::UpstreamTransportKind::Timeout
            | gateway_upstream::UpstreamTransportKind::IdleTimeout => timeout,
            _ => (StatusCode::BAD_GATEWAY, "upstream_transport"),
        })?;
    serde_json::from_slice(&bytes).map_err(|_| (StatusCode::BAD_GATEWAY, "upstream_invalid_body"))
}
