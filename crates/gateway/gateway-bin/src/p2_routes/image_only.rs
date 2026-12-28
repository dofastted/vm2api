//! Dedicated credentials terminate here for all four HTTP dialects.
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
    render_image_model_answer, resolve_codex_env_generation, schedule_error_to_response,
};
use crate::handover::InflightGuard;
use crate::image_transport::GatewayConnection;
use crate::proxy::{GatewayDataPlane, current_time_ms, localized_error_response};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, header, request::Parts};
use axum::response::{IntoResponse, Response};
use gateway_ir::{ImageModelSpec, ImageOperation, ImageProvider, WireProtocol};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_store::{ApiKeyAuthRecord, IMAGE_ALL_RESOURCES, VmRuntimeRecord};
use gateway_upstream::{
    CodexBodyStream, LeaseGuard, PreCommitKeepalivePlan, effective_image_timeout,
};
use serde_json::{Value, json};
use settlement::Settlement;
use tokio::time::Instant;

/// Upstream identity of the selected image node. Host-managed Gemini environments have no VM
/// record, so the environment id doubles as the VM and account id, as in the standard path.
pub(super) struct ImageTarget {
    vm_id: String,
    account_id: String,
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
        let pool = acquire.origin_pool_id.clone();
        let selected = dp
            .engine
            .acquire_with_deadline(acquire, Some(deadline))
            .await
            .map_err(schedule_error_to_response)?;
        let mut lease = Some(
            LeaseGuard::with_node(
                dp.engine.clone(),
                selected.lease_id.clone(),
                selected.selected_node.node_key.clone(),
            )
            .renewing(),
        );
        // A conflicting downgrade is refused inside the review; an image key never reselects.
        let passed = risk.review(dp, &selected, &mut lease, deadline).await?;
        let (true, Some(mut lease)) = (passed, lease) else {
            return Err(ImageRouteError::PolicyConflict.into_response());
        };
        let node = selected.selected_node;
        let snapshot = ImageSnapshot::load(dp, &key, &parts.headers)
            .await
            .map_err(IntoResponse::into_response)?;
        let operation = if self.kind == "edits" {
            ImageOperation::Edits
        } else {
            ImageOperation::Generations
        };
        let routes = eligible_image_routes(&key, self.model, operation, &snapshot)
            .map_err(IntoResponse::into_response)?;
        if !routes
            .iter()
            .any(|r| r.chosen_pool_id == pool && r.eligible_node_keys.contains(&node.node_key))
        {
            return Err(ImageRouteError::Unavailable.into_response());
        }
        // `all_resources` only: host-managed Gemini environments have no VM record, so dispatch
        // by environment id like the standard Gemini images path. Codex slots and bound keys
        // always need their VM record.
        let vm = dp.fleet_store.get_vm(&node.node_id);
        if vm.is_none()
            && !(google && key.policy_str("pool_binding_mode") == Some(IMAGE_ALL_RESOURCES))
        {
            return Err(ImageRouteError::Unavailable.into_response());
        }
        let exit_id = vm.as_deref().and_then(VmRuntimeRecord::exit_id);
        lease.set_exit_id(exit_id.clone());
        let target = ImageTarget {
            vm_id: node.node_id.to_string(),
            account_id: vm
                .as_deref()
                .and_then(|v| v.account_id.as_deref())
                .unwrap_or(&node.node_id)
                .to_owned(),
        };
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
        let (first, idle, _) = action_timeouts_for_codex(dp);
        let (first, idle) = (
            effective_image_timeout(first),
            effective_image_timeout(idle),
        );
        let upstream = if google {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-request-id",
                HeaderValue::from_str(id).map_err(|_| invalid())?,
            );
            headers.insert(
                "x-account-id",
                HeaderValue::from_str(&target.account_id).map_err(|_| invalid())?,
            );
            bill.outcome = "cancelled";
            dp.failover
                .gemini_client()
                .dispatch_images(
                    vm.as_deref(),
                    self.kind,
                    &self.body,
                    &headers,
                    first,
                    idle,
                    node.gemini_binding.as_deref(),
                )
                .await
                .map(|r| (r.status, r.headers, r.body))
        } else {
            let op = if self.kind == "edits" {
                "images_edit"
            } else {
                "images_generate"
            };
            let vm = vm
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
            dp.failover
                .codex_client()
                .dispatch_account_op(
                    vm,
                    codex_account_ref(vm),
                    op,
                    generation,
                    Some(id),
                    Some(&self.body),
                    // `validate_references` only lets inline images through.
                    None,
                    &headers,
                    first,
                    idle,
                )
                .await
                .map(|r| (r.status, r.headers, r.body))
        };
        bill.outcome = "failed";
        let (status, headers, body) = upstream.map_err(|err| {
            bill.row.upstream_status = Some(i32::from(err.http_status()));
            // Dedicated image grants cannot reselect after releasing this lease.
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
                scheduler_proto::ReleaseOutcome::Error,
                action_failure_report(status.as_u16(), None, None, None, exit_id, None),
                None,
            );
            if status == axum::http::StatusCode::UNAUTHORIZED {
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
