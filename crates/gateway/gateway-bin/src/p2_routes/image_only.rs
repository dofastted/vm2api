pub(super) mod delivery;
mod settlement;

use super::{
    ActionRisk, ImageBridgeRendered, ImageRouteError, MAX_ACTION_RESPONSE_BYTES,
    acquire_action_conc_and_recheck_quota, action_failure_report, action_timeouts_for_codex,
    build_sanitized_codex_op_headers, codex_account_ref,
    image_keepalive::{self, Heartbeat},
    image_routes::{ImageSnapshot, eligible_image_routes},
    images_request_from_turn, map_remote_image_materialize_error, materialize_images_request_body,
    normalize_gemini_image_outbound_body, prepare_image_acquire, prepare_redacted_action_body,
    render_image_model_answer, resolve_codex_env_generation,
};
use crate::handover::InflightGuard;
use crate::image_transport::GatewayConnection;
use crate::proxy::{GatewayDataPlane, current_time_ms, localized_error_response};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts};
use axum::response::{IntoResponse, Response};
use gateway_ir::{ImageModelSpec, ImageOperation, ImageProvider, WireProtocol};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_store::{ApiKeyAuthRecord, IMAGE_ALL_RESOURCES, VmRuntimeRecord};
use gateway_upstream::{
    CodexBodyStream, LeaseGuard, PreCommitKeepalivePlan, effective_image_timeout,
    quota_headers::should_failover_header_or_body,
};
use scheduler_core::health::CODEX_KERNEL_REAUTH_SIGNATURE;
use scheduler_proto::{AcquireResponse, ReleaseOutcome};
use serde_json::{Value, json};
use settlement::Settlement;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

pub(super) struct ImageTarget {
    vm_id: String,
    account_id: String,
    vm: Option<Arc<VmRuntimeRecord>>,
}

enum CodexReauth {
    Unsent,
    NoReplay,
}

// Only a shared-kernel credential rejection proves refresh is impossible; send receipt is checked separately.
async fn codex_reauth(headers: &HeaderMap, body: &mut CodexBodyStream) -> Option<CodexReauth> {
    const LIMIT: usize = 8192;
    let raw = tokio::time::timeout(Duration::from_secs(1), body.collect_bounded(LIMIT + 1))
        .await
        .ok()?
        .ok()?;
    if raw.len() > LIMIT {
        return None;
    }
    let text = std::str::from_utf8(&raw).ok()?;
    let value: Value = serde_json::from_str(text).ok()?;
    if value["error"]["type"] != "authentication_error" {
        return None;
    }
    let mut receipts = headers.get_all("x-kin-upstream-sent").iter();
    let unsent = receipts.next().is_some_and(|v| v == "0") && receipts.next().is_none();
    match value["error"]["code"].as_str()? {
        "reauth_required" => {}
        "access_token_expired" if unsent => {}
        _ => return None,
    }
    if unsent && should_failover_header_or_body(headers, Some(text)) != Some(false) {
        return Some(CodexReauth::Unsent);
    }
    Some(CodexReauth::NoReplay)
}

pub(crate) struct ImageRequest {
    pub protocol: WireProtocol,
    model: &'static ImageModelSpec,
    kind: &'static str,
    body: Value,
    n: u32,
    pub stream: bool,
    bridge: bool,
    include_usage: bool,
}

fn error(status: u16, code: &'static str) -> Response {
    localized_error_response(
        WireProtocol::OpenAiResponses,
        status,
        code,
        "Image request could not be completed",
    )
}

fn invalid() -> Response {
    error(400, "invalid_image_request")
}
fn broken() -> Response {
    error(502, "invalid_image_response")
}

impl ImageRequest {
    pub(crate) fn parse(
        mut body: Value,
        model: &'static ImageModelSpec,
        path: &str,
    ) -> Result<Self, Response> {
        let bridge = matches!(path, "/v1/responses" | "/v1/chat/completions");
        let chat = path == "/v1/chat/completions";
        let protocol = if chat {
            WireProtocol::OpenAiChat
        } else {
            WireProtocol::OpenAiResponses
        };
        let n = match body.get("n") {
            None => 1,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=u64::from(model.max_n.min(4))).contains(n))
                .ok_or_else(invalid)? as u32,
        };
        let stream = match body.get("stream") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(invalid)?,
        };
        if stream && !model.supports_stream {
            return Err(error(400, "image_stream_unsupported"));
        }
        let include_usage = body["stream_options"]["include_usage"] == true;
        let animation = !bridge && model.provider == ImageProvider::Openai;
        for (name, v) in body.as_object().ok_or_else(invalid)? {
            let valid = match name.as_str() {
                "model" | "n" | "stream" => true,
                "size" | "quality" | "background" | "output_format" | "moderation"
                | "input_fidelity" => v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 64),
                "output_compression" => v.as_u64().is_some_and(|n| n <= 100),
                "frame_count" => animation && v.as_u64().is_some_and(|n| (1..=60).contains(&n)),
                "frame_duration_ms" => {
                    animation && v.as_u64().is_some_and(|n| (1..=10_000).contains(&n))
                }
                "partial_images" => !bridge && stream && v.as_u64().is_some_and(|n| n <= 3),
                "aspect_ratio" | "aspectRatio" => !bridge && v.is_string(),
                "response_format" => !bridge && matches!(v.as_str(), Some("b64_json" | "url")),
                "prompt" => !bridge && v.is_string(),
                "image" | "images" | "mask" => path == "/v1/images/edits",
                "messages" => chat,
                "input" => path == "/v1/responses",
                "stream_options" => {
                    bridge
                        && stream
                        && v.as_object()
                            .is_some_and(|o| o.len() == 1 && v["include_usage"].is_boolean())
                }
                _ => false,
            };
            if !valid {
                return Err(invalid());
            }
        }
        let kind = if bridge {
            super::image_bridge::validate_image_turn(&body, chat).ok_or_else(invalid)?;
            let turn = images_request_from_turn(protocol, &body).map_err(|_| invalid())?;
            body = turn.body;
            turn.kind
        } else if path == "/v1/images/edits" {
            "edits"
        } else {
            "generations"
        };
        if !body["prompt"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(invalid());
        }
        if kind == "edits" {
            if body.get("images").is_some() == body.get("image").is_some() {
                return Err(invalid());
            }
            if let Some(input) = body.as_object_mut().and_then(|map| map.remove("image")) {
                body["images"] = if input.is_array() {
                    input
                } else {
                    json!([input])
                };
            }
            let refs = body["images"].as_array().ok_or_else(invalid)?;
            let count = refs.len() + usize::from(body.get("mask").is_some());
            if refs.is_empty()
                || count > 16
                || (model.provider == ImageProvider::Google && count > 3)
            {
                return Err(invalid());
            }
            for entry in refs.iter().chain(body.get("mask")) {
                if !entry.is_string()
                    && !entry
                        .as_object()
                        .is_some_and(|o| o.len() == 1 && entry["image_url"].is_string())
                {
                    return Err(invalid());
                }
            }
        }
        Ok(Self {
            protocol,
            model,
            kind,
            body,
            n,
            stream,
            bridge,
            include_usage,
        })
    }

    async fn checked_target(
        &self,
        dp: &GatewayDataPlane,
        key: &ApiKeyAuthRecord,
        headers: &HeaderMap,
        risk: &mut ActionRisk<'_>,
        (selected, guard): (&AcquireResponse, LeaseGuard),
        deadline: Instant,
    ) -> Result<(ImageTarget, LeaseGuard), Response> {
        let mut lease = Some(guard);
        let passed = risk.review(dp, selected, &mut lease, deadline).await?;
        let (true, Some(mut lease)) = (passed, lease) else {
            return Err(ImageRouteError::PolicyConflict.into_response());
        };
        let node = &selected.selected_node;
        let snapshot = ImageSnapshot::load(dp, key, headers)
            .await
            .map_err(IntoResponse::into_response)?;
        let operation = if self.kind == "edits" {
            ImageOperation::Edits
        } else {
            ImageOperation::Generations
        };
        let routes = eligible_image_routes(key, self.model, operation, &snapshot)
            .map_err(IntoResponse::into_response)?;
        if !routes.iter().any(|r| {
            r.chosen_pool_id == selected.resolved_pool_id
                && r.eligible_node_keys.contains(&node.node_key)
        }) {
            return Err(ImageRouteError::Unavailable.into_response());
        }
        let vm = dp.fleet_store.get_vm(&node.node_id);
        if vm.is_none()
            && !(self.model.provider == ImageProvider::Google
                && key.policy_str("pool_binding_mode") == Some(IMAGE_ALL_RESOURCES))
        {
            return Err(ImageRouteError::Unavailable.into_response());
        }
        lease.set_exit_id(vm.as_deref().and_then(VmRuntimeRecord::exit_id));
        let target = ImageTarget {
            vm_id: node.node_id.to_string(),
            account_id: vm
                .as_deref()
                .and_then(|v| v.account_id.as_deref())
                .unwrap_or(&node.node_id)
                .to_owned(),
            vm,
        };
        Ok((target, lease))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "an admitted request carries its identity, time limit and keepalive"
    )]
    pub(crate) async fn execute(
        mut self,
        dp: &GatewayDataPlane,
        key: ApiKeyAuthRecord,
        parts: Parts,
        id: &str,
        inflight: InflightGuard,
        deadline: Instant,
        keepalive: Option<&PreCommitKeepalivePlan>,
    ) -> Result<Response, Response> {
        let (permit, key) = acquire_action_conc_and_recheck_quota(
            dp,
            &parts.headers,
            &parts.uri,
            key,
            self.protocol,
        )
        .await?;
        let quote = dp
            .price_catalog
            .image_quote(&key, self.model, self.n, current_time_ms() as i64)
            .ok_or_else(|| error(503, "image_price_unavailable"))?;
        if self.stream && !self.bridge && self.n > 1 && quote.rates.is_some() {
            // The kernel does not distinguish per-slot from cumulative usage on multi-image SSE.
            return Err(error(400, "image_stream_unsupported"));
        }
        let path = if self.kind == "edits" {
            "/v1/images/edits"
        } else {
            "/v1/images/generations"
        };
        let acquire = prepare_image_acquire(
            dp,
            &key,
            &parts.headers,
            &self.body,
            path,
            id.into(),
            deadline,
        )
        .await?;
        let mut risk = ActionRisk::admit(
            dp,
            &key,
            &parts.headers,
            &acquire.request_id,
            "openai.images",
            &acquire.model,
            &acquire.origin_pool_id,
            acquire.model_family,
            &self.body,
        )?;
        let connection = parts
            .extensions
            .get::<ConnectInfo<GatewayConnection>>()
            .ok_or_else(|| error(503, "image_transport_unavailable"))?
            .0
            .clone();
        materialize_images_request_body(&mut self.body, &Default::default())
            .await
            .map_err(|e| map_remote_image_materialize_error(self.protocol, e))?;
        delivery::validate_references(&self.body).ok_or_else(invalid)?;
        let google = self.model.provider == ImageProvider::Google;
        if google {
            normalize_gemini_image_outbound_body(&mut self.body, self.model.id)
                .map_err(|_| invalid())?;
        }
        let routing = dp.fleet_store.routing_for_vendor(
            dp.fleet_store.routing(),
            if google { "google" } else { "openai" },
        );
        let (redacted, map) = prepare_redacted_action_body(&routing.raw, &mut self.body)?;
        if !google && let Some(scope) = CodexKeyScope::from_routing(&routing.raw, key.id.as_str()) {
            scope.body(&mut self.body);
        }
        let (first, idle, max_attempts) = action_timeouts_for_codex(dp);
        let mut spare =
            (!google && max_attempts > 1 && acquire.api_key_scope.allowed_node_keys.len() > 1)
                .then(|| scheduler_proto::AcquireRequest {
                    attempt_no: 2,
                    machine_id: None,
                    no_queue: true,
                    ..acquire.clone()
                });
        let mut next_image = google.then(|| acquire.clone());
        let mut selected = dp
            .engine
            .acquire_with_deadline(acquire, Some(deadline))
            .await
            .map_err(|err| super::images::image_schedule_error(dp, self.model.id, err))?;
        let lease = LeaseGuard::with_node(
            dp.engine.clone(),
            selected.lease_id.clone(),
            selected.selected_node.node_key.clone(),
        )
        .renewing();
        let (mut target, mut lease) = self
            .checked_target(
                dp,
                &key,
                &parts.headers,
                &mut risk,
                (&selected, lease),
                deadline,
            )
            .await?;
        let mut bill = Settlement::reserve(
            dp,
            &key,
            &self,
            &parts,
            &target,
            id,
            quote,
            permit,
            (inflight, risk.guard.take()),
            deadline,
        )
        .await?;
        let (first, idle) = (
            effective_image_timeout(first),
            effective_image_timeout(idle),
        );
        let mut signature = None;
        let upstream = if let Some(ref mut next) = next_image {
            let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
            let cap = super::images::gemini_image_attempts(&cfg, &routing.raw)
                .min(next.api_key_scope.allowed_node_keys.len());
            let mut earliest = None;
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-request-id",
                HeaderValue::from_str(id).map_err(|_| invalid())?,
            );
            loop {
                headers.insert(
                    "x-account-id",
                    HeaderValue::from_str(&target.account_id).map_err(|_| invalid())?,
                );
                bill.outcome = "cancelled";
                let response = dp
                    .failover
                    .gemini_client()
                    .dispatch_images(
                        target.vm.as_deref(),
                        self.kind,
                        &self.body,
                        &headers,
                        first,
                        idle,
                        selected.selected_node.gemini_binding.as_deref(),
                    )
                    .await
                    .map(|r| (r.status, r.headers, r.body));
                let (headers, mut body) = match response {
                    Ok((StatusCode::TOO_MANY_REQUESTS, headers, body)) => (headers, body),
                    other => break other,
                };
                bill.outcome = "failed";
                bill.row.upstream_status = Some(429);
                let bytes = tokio::time::timeout_at(deadline, body.collect_bounded(64 * 1024))
                    .await
                    .map_err(|_| error(504, "image_upstream_failed"))?
                    .map_err(|_| error(502, "image_upstream_failed"))?;
                let raw = String::from_utf8_lossy(&bytes);
                let Some(failure) = super::images::gemini_image_quota_failure(
                    &headers,
                    &raw,
                    dp.engine.now_ms(),
                    &mut earliest,
                ) else {
                    lease.release_failure(
                        ReleaseOutcome::Error,
                        action_failure_report(
                            429,
                            None,
                            None,
                            super::parse_retry_after_header(&headers),
                            None,
                            None,
                        ),
                        None,
                    );
                    return Err(error(429, "image_upstream_failed"));
                };
                let until = earliest.ok_or_else(invalid)?;
                next.exclude_nodes
                    .push(selected.selected_node.node_key.clone());
                if next.attempt_no as usize >= cap
                    || Instant::now() >= deadline
                    || should_failover_header_or_body(&headers, Some(&raw)) == Some(false)
                    || serde_json::from_slice::<Value>(&bytes)
                        .is_ok_and(|v| super::payload_image_count(&v) > 0)
                {
                    lease.release_failure(ReleaseOutcome::Error, failure, None);
                    return Err(super::images::image_quota_response(
                        until,
                        dp.engine.now_ms(),
                    ));
                }
                next.attempt_no += 1;
                let (acquired, guard) = lease
                    .switch_to_before(failure, next.clone(), deadline)
                    .await
                    .map_err(|err| {
                        let reset = gateway_upstream::quota_headers::gemini_pool_reset_ms(
                            &dp.engine,
                            self.model.id,
                            &err,
                        )
                        .map_or(until, |at| at.min(until));
                        super::images::image_quota_response(reset, dp.engine.now_ms())
                    })?;
                selected = acquired;
                (target, lease) = self
                    .checked_target(
                        dp,
                        &key,
                        &parts.headers,
                        &mut risk,
                        (&selected, guard),
                        deadline,
                    )
                    .await?;
                target.record_attempt(dp, &mut bill.row, true, next.attempt_no as i32);
            }
        } else {
            let op = if self.kind == "edits" {
                "images_edit"
            } else {
                "images_generate"
            };
            loop {
                let vm = target
                    .vm
                    .as_deref()
                    .ok_or_else(|| ImageRouteError::Unavailable.into_response())?;
                bill.outcome = "cancelled";
                let generation = resolve_codex_env_generation(dp, vm).await;
                let headers = build_sanitized_codex_op_headers(
                    &parts.headers,
                    false,
                    gateway_proto::is_codex_workspace_privacy_enabled(&routing.raw),
                    &vm.vm_id,
                    CodexKeyScope::from_routing(&routing.raw, key.id.as_str()),
                );
                let response = dp
                    .failover
                    .codex_client()
                    .dispatch_account_op(
                        vm,
                        codex_account_ref(vm),
                        op,
                        generation,
                        Some(id),
                        Some(&self.body),
                        None,
                        &headers,
                        first,
                        idle,
                    )
                    .await;
                let mut response = match response {
                    Ok(r)
                        if r.status == StatusCode::UNAUTHORIZED
                            && dp.failover.codex_client().is_shared_target(vm) =>
                    {
                        r
                    }
                    other => break other.map(|r| (r.status, r.headers, r.body)),
                };
                bill.row.upstream_status = Some(401);
                let rejection = codex_reauth(&response.headers, &mut response.body).await;
                let Some(attempt) = spare.take().filter(|_| {
                    matches!(rejection, Some(CodexReauth::Unsent)) && Instant::now() < deadline
                }) else {
                    signature = rejection.map(|_| CODEX_KERNEL_REAUTH_SIGNATURE);
                    break Ok((response.status, response.headers, response.body));
                };
                let failure = action_failure_report(
                    401,
                    Some(CODEX_KERNEL_REAUTH_SIGNATURE),
                    None,
                    None,
                    None,
                    None,
                );
                // Attribute failure to the old lease's credential generation before waking waiters.
                let (next, guard) = lease
                    .switch_to_before(failure, attempt, deadline)
                    .await
                    .map_err(|_| {
                        bill.outcome = "failed";
                        error(503, "pool_unavailable")
                    })?;
                (target, lease) = self
                    .checked_target(
                        dp,
                        &key,
                        &parts.headers,
                        &mut risk,
                        (&next, guard),
                        deadline,
                    )
                    .await
                    .inspect_err(|_| bill.outcome = "failed")?;
                target.record_attempt(dp, &mut bill.row, false, 2);
            }
        };
        bill.outcome = "failed";
        let (status, headers, body) = upstream.map_err(|err| {
            bill.row.upstream_status = Some(i32::from(err.http_status()));
            if let gateway_upstream::GatewayError::Blocked {
                http_status: 503,
                code,
                ..
            } = &err
                && gateway_upstream::is_host_block(code)
            {
                return super::images::gemini_host_error(self.protocol, code);
            }
            error(err.http_status(), "image_upstream_failed")
        })?;
        bill.row.upstream_status = Some(i32::from(status.as_u16()));
        if !status.is_success() {
            lease.release_failure(
                ReleaseOutcome::Error,
                action_failure_report(status.as_u16(), signature, None, None, None, None),
                None,
            );
            if status == StatusCode::UNAUTHORIZED {
                tracing::warn!(
                    request_id = %id,
                    vm_id = %target.vm_id,
                    upstream_status = 401,
                    "desensitizing upstream 401 to 503 pool_unavailable on image-only route"
                );
                return Err(error(503, "pool_unavailable"));
            }
            return Err(error(
                if status.is_redirection() {
                    502
                } else {
                    status.as_u16()
                },
                "image_upstream_failed",
            ));
        }
        let (data, boundaries) = if self.stream
            && !self.bridge
            && !delivery::media_type(&headers).eq_ignore_ascii_case("application/json")
        {
            let reader = delivery::EventReader::new(body, &headers);
            if bill.quote.rates.is_none() {
                let beat = Heartbeat::new(keepalive);
                return delivery::stream_fixed(reader, bill, connection, deadline, lease, beat)
                    .await;
            }
            bill.outcome = "cancelled";
            let result = delivery::read_sse(reader, &mut bill).await;
            bill.outcome = "failed";
            result?
        } else {
            bill.outcome = "cancelled";
            let payload = self.read_json(body).await;
            bill.outcome = "failed";
            let mut payload = payload.map_err(|rejection| {
                rejection.warn(&bill, "JSON", None);
                broken()
            })?;
            if redacted {
                gateway_sanitize::redactor::NativeRedactor::restore_json_value(&mut payload, &map);
            }
            bill.usage = bill.quote.usage(&payload);
            let count = payload["data"].as_array().ok_or_else(broken)?.len();
            self.render(payload, count)?
        };
        bill.check_budget(boundaries.len() as u32)?;
        lease.commit_images(boundaries.len() as u32);
        lease.release_ok(None, None, None);
        let bytes = bill.track(&connection, data, boundaries, deadline);
        let mut response = Response::new(Body::from(bytes));
        let mime = if self.stream {
            "text/event-stream; charset=utf-8"
        } else {
            "application/json"
        };
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Ok(response)
    }

    async fn read_json(&self, mut body: CodexBodyStream) -> Result<Value, delivery::Rejection> {
        let bytes = body
            .collect_bounded(MAX_ACTION_RESPONSE_BYTES)
            .await
            .map_err(|_| "body_read_failed")?;
        let mut payload: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_json")?;
        delivery::validate_json(&mut payload, self.model.id, self.n)?;
        Ok(payload)
    }

    fn render(&self, payload: Value, count: usize) -> Result<(Vec<u8>, Vec<usize>), Response> {
        let answer = if self.bridge {
            render_image_model_answer(
                self.protocol,
                &payload,
                self.model.id,
                self.stream,
                self.include_usage,
            )
            .map_err(|_| broken())?
        } else if self.stream {
            return delivery::render_json_stream(payload, self.kind);
        } else {
            ImageBridgeRendered::Json(payload)
        };
        match answer {
            ImageBridgeRendered::Json(v) => {
                let bytes = serde_json::to_vec(&v).map_err(|_| broken())?;
                let end = bytes.len();
                Ok((bytes, vec![end; count]))
            }
            ImageBridgeRendered::Sse(sse) => {
                let mut end = 0;
                let mut boundaries = Vec::new();
                for event in sse.split_inclusive("\n\n") {
                    end += event.len();
                    if self.protocol == WireProtocol::OpenAiChat && boundaries.is_empty() {
                        boundaries.resize(count, end);
                    }
                    if event.starts_with("event: response.output_item.done\n") {
                        boundaries.push(end);
                    }
                }
                if boundaries.len() != count {
                    return Err(broken());
                }
                Ok((sse.into_bytes(), boundaries))
            }
        }
    }
}
