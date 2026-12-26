use super::agent_sessions_billing::{
    AgentSessionBillingCtx, AgentSessionExtraBilling, agent_stream_initial_first_chunk_ms,
    build_agent_session_body_stream,
};
use super::pool_busy_response;
use super::{
    GatewayHttpState, IngressIdentity, acquire_key_and_user_conc_or_429,
    authenticate_and_check_quota, body_read_error_response, current_time_ms, extract_client_ip,
    extract_device_id, is_model_allowed_by_key, localized_error_response,
    rendered_to_axum_response, resolve_origin_pool_id,
};
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::error_localize::write_error_as;
use gateway_store::UsageLogRow;
use gateway_upstream::{
    AGENT_SESSION_DEFAULT_TIMEOUT_MS, AgentSessionDispatchRequest, AgentSessionDispatchResult,
    AgentSessionStreamEvent, DebugRecordInput, DebugResponseCapture, GatewayError, LeaseGuard,
    api_key_kind_for_log, build_request_debug_row, derive_scoped_kernel_session_id,
    emit_sideband_observability, format_utc_rfc3339_ms, group_id_for_log, has_valid_agent_prompt,
    resolve_agent_tenant_principal, resolve_request_log, sanitize_agent_session_outbound_map,
    summarize_schedule_error,
};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, ErrorClass, FailureReport, ModelFamily, NodeKey, ReleaseOutcome,
};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::warn;

pub(super) async fn handle_agent_sessions_http(
    state: &GatewayHttpState,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let ingress = IngressIdentity::new(req.headers_mut());
    let resp = handle_agent_sessions_http_inner(state, ingress.id.clone(), req, inflight).await;
    ingress.finish(resp, WireProtocol::Anthropic).await
}

async fn handle_agent_sessions_http_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let proto = WireProtocol::Anthropic;
    let Some(dp) = state.dataplane.clone() else {
        return localized_error_response(
            proto,
            503,
            "dataplane_unwired",
            "Rust agent sessions dataplane is not initialized",
        );
    };

    let started_at = Instant::now();
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "anthropic");
    let body_limit =
        crate::config::resolve_inbound_body_limit_bytes(&routing.raw, state.max_body_bytes);
    let (mut parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, body_limit).await {
        Ok(b) => b,
        Err(e) => {
            return body_read_error_response(proto, e, body_limit);
        }
    };
    let plain_bytes =
        match decompress_request_body_if_encoded(&mut parts.headers, raw_bytes, body_limit) {
            Ok(b) => b,
            Err(DecompressError::PayloadTooLarge(max_bytes)) => {
                return localized_error_response(
                    proto,
                    413,
                    "payload_too_large",
                    format!("decompressed request body exceeds {max_bytes} bytes"),
                );
            }
            Err(DecompressError::UnsupportedEncoding(enc)) => {
                return localized_error_response(
                    proto,
                    415,
                    "unsupported_content_encoding",
                    format!("unsupported Content-Encoding `{enc}`"),
                );
            }
            Err(e) => {
                return localized_error_response(
                    proto,
                    400,
                    "invalid_compressed_body",
                    e.to_string(),
                );
            }
        };

    // Routing opt-out check (`routing.agent_sessions.enabled === false`).
    if routing
        .raw
        .get("agent_sessions")
        .and_then(|v| v.get("enabled"))
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return localized_error_response(
            proto,
            403,
            "agent_sessions_disabled",
            "Agent sessions endpoint is disabled by routing policy",
        );
    }

    let api_key = match authenticate_and_check_quota(
        &dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        proto,
    )
    .await
    {
        Ok(rec) => rec,
        Err(resp) => return resp,
    };
    if !super::authorize_key_operation(&api_key, super::KeyOperation::Other) {
        return super::image_forbidden();
    }
    if let Err((err_code, err_msg)) = api_key.check_agent_sessions_access(&routing.raw) {
        return localized_error_response(proto, 403, err_code, err_msg);
    }

    let body_json: serde_json::Value =
        match serde_json::from_slice::<serde_json::Value>(&plain_bytes) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                return localized_error_response(
                    proto,
                    400,
                    "invalid_request_error",
                    "Request body must be a JSON object",
                );
            }
            Err(e) => {
                return localized_error_response(
                    proto,
                    400,
                    "invalid_request_error",
                    format!("Invalid JSON body: {e}"),
                );
            }
        };

    if !has_valid_agent_prompt(&body_json) {
        return localized_error_response(
            proto,
            400,
            "invalid_request_error",
            "Missing non-empty prompt, message.content, or user message in messages",
        );
    }

    let requested_model = body_json
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    if !is_model_allowed_by_key(&api_key.allowed_models, &requested_model) {
        return localized_error_response(
            proto,
            403,
            "model_not_allowed",
            format!("Model '{requested_model}' is not allowed for this API key"),
        );
    }

    let conc_permit = match acquire_key_and_user_conc_or_429(&dp, &api_key, proto).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // `req_id` is resolved once at `handle_agent_sessions_http` entry (RFC 4122 UUID v4 fallback).

    let public_session_id = body_json
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            parts
                .headers
                .get("x-claude-code-session-id")
                .or_else(|| parts.headers.get("x-session-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("sess_{now_ns:x}"));

    let tenant_principal = resolve_agent_tenant_principal(
        Some(api_key.id.as_str()),
        Some("managed"),
        None,
        api_key.owner_id.as_deref(),
    );
    let kernel_session_id = derive_scoped_kernel_session_id(&tenant_principal, &public_session_id);
    let stream_flag = body_json.get("stream").and_then(|v| v.as_bool()) != Some(false);
    let timeout_ms = body_json
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .filter(|&v| v > 0)
        .unwrap_or(AGENT_SESSION_DEFAULT_TIMEOUT_MS);
    let accept_header = parts
        .headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Filter eligible CRAG v2 slots (respecting api_key.allowed_vms when set).
    let overlay = dp
        .fleet_store
        .scope_overlay()
        .and_then(|ext| ext.resolve(&api_key, &dp.engine.config_snapshot().raw));
    let eligible_crag_nodes: Vec<NodeKey> = dp
        .fleet_store
        .list_vms()
        .into_iter()
        .filter(|vm| {
            let is_crag = vm.dataplane.eq_ignore_ascii_case("crag")
                || vm.crag_kernel_version.is_some()
                || vm.kernel_socket.is_some();
            if !is_crag
                || overlay
                    .as_ref()
                    .is_some_and(|o| !o.nodes.contains(&vm.node_key))
            {
                return false;
            }
            if api_key.has_pool_binding() {
                true
            } else {
                match api_key.constrained_vm_pins() {
                    None => true,
                    Some(pins) => pins.iter().any(|id| *id == vm.vm_id || *id == vm.node_key),
                }
            }
        })
        .map(|vm| vm.node_key.clone())
        .collect();

    if eligible_crag_nodes.is_empty() {
        return localized_error_response(
            proto,
            503,
            "no_crag_agent_slot",
            "No eligible CRAG agent session slot available",
        );
    }

    let origin_pool_id = resolve_origin_pool_id(&parts.headers, &api_key);
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&origin_pool_id);
    // The list above has already intersected the extension's positive node grants.
    let (sched_owner_id, strict_tenant_only) = if overlay.as_ref().is_some_and(|o| o.cross_owner) {
        (None, false)
    } else {
        api_key.resolve_scheduler_owner_scope(false)
    };
    let sched_model = if requested_model.is_empty() {
        CompactString::const_new("claude-sonnet-4-6")
    } else {
        CompactString::from(requested_model.as_str())
    };
    let lower_sched_model = sched_model.to_ascii_lowercase();
    let allowed_models = api_key.effective_scheduler_allowed_models(sched_model.as_str());
    let scope = ApiKeyScope {
        api_key_id: api_key.id.clone(),
        pool_binding_mode,
        default_pool_id,
        allowed_pool_ids,
        allowed_models,
        owner_id: sched_owner_id,
        strict_tenant_only,
        allowed_node_keys: eligible_crag_nodes,
        ..Default::default()
    };
    let (origin_pool_id, scope) = if api_key.has_resource_scope() {
        let routes = api_key.resource_routes(
            &dp.engine.config_snapshot().raw,
            parts
                .headers
                .get("x-vm2api-pool")
                .and_then(|v| v.to_str().ok()),
            Some(ModelFamily::Claude),
            true,
        );
        let (origin, scope) = api_key.resource_scheduler_scope(routes, scope);
        if origin.is_empty() {
            return localized_error_response(
                proto,
                403,
                "agent_sessions_forbidden",
                "No authorized Claude account",
            );
        }
        (origin, scope)
    } else {
        (origin_pool_id, scope)
    };
    let parent_session_id = body_json
        .get("parent_session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parts
                .headers
                .get("x-claude-code-parent-session-id")
                .or_else(|| parts.headers.get("x-parent-session-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|parent_pub| {
            CompactString::from(derive_scoped_kernel_session_id(
                &tenant_principal,
                parent_pub,
            ))
        });
    let eff_failover_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let max_attempts = eff_failover_cfg
        .max_account_switches
        .saturating_add(1)
        .min(eff_failover_cfg.max_total_attempts.max(1))
        .min(eff_failover_cfg.effective_account_cap())
        .clamp(1, 16);
    let client_ip = extract_client_ip(&parts.headers).map(|s| s.to_string());
    let user_agent = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let log_cfg = resolve_request_log(&routing, &parts.headers);
    let mut body_json = body_json;
    let redaction =
        match crate::native_redaction::NativeRedaction::prepare_agent(&routing.raw, &mut body_json)
        {
            Ok(redaction) => redaction,
            Err(()) => {
                return localized_error_response(
                    proto,
                    503,
                    "redaction_failed_closed",
                    "Agent Session redaction failed",
                );
            }
        };
    let mut outbound_body = body_json.clone();
    if let Some(obj) = outbound_body.as_object_mut() {
        sanitize_agent_session_outbound_map(obj);
        if let Some(scoped_parent) = parent_session_id.as_ref() {
            obj.insert(
                "parent_session_id".to_owned(),
                serde_json::Value::String(scoped_parent.to_string()),
            );
        }
    }

    let deadline = tokio::time::Instant::from_std(started_at)
        + std::time::Duration::from_millis(eff_failover_cfg.total_retry_deadline_ms.max(1));
    let dp = match dp
        .for_billable_dispatch(&api_key, &req_id, proto, deadline)
        .await
    {
        Ok(scoped) => scoped,
        Err(resp) => return resp,
    };
    let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut active_lease: Option<LeaseGuard> = None;
    let mut pending_switch_fail: Option<(
        scheduler_proto::FailureReport,
        Option<u64>,
        CompactString,
        String,
    )> = None;
    let mut conc_permit_opt = Some(conc_permit);
    let mut inflight_opt = Some(inflight);

    let agent_error_class_for_status = |st: u16| match st {
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        401 | 403 => ErrorClass::AuthError,
        402 => ErrorClass::QuotaExhausted,
        400..=499 => ErrorClass::Client4xx,
        0 => ErrorClass::Transport,
        _ => ErrorClass::Server5xx,
    };
    let agent_busy =
        |retry_sec: Option<u64>| pool_busy_response(proto, retry_sec.unwrap_or(5).clamp(1, 60));
    let agent_pool_unavailable_503 = || {
        localized_error_response(
            proto,
            503,
            "pool_unavailable",
            "Upstream account pool is temporarily unavailable; please retry shortly.",
        )
    };
    let record_failed_agent_node =
        |node_key: &NodeKey,
         err_status: u16,
         recovered: bool,
         counts: &std::collections::HashMap<NodeKey, usize>,
         hard: &mut Vec<NodeKey>,
         transient: &mut Vec<NodeKey>| {
            let is_hard = matches!(err_status, 401 | 403 | 404);
            let repeat_exhausted = recovered || counts.get(node_key).copied().unwrap_or(0) >= 2;
            if is_hard || repeat_exhausted {
                if !hard.contains(node_key) {
                    hard.push(node_key.clone());
                }
            } else if !transient.contains(node_key) {
                transient.push(node_key.clone());
            }
        };

    for attempt_idx in 1..=max_attempts {
        let acq_req = AcquireRequest {
            request_id: req_id.clone(),
            attempt_no: attempt_idx as u32,
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            origin_pool_id: origin_pool_id.clone(),
            jev_downgrade_pool_id: None,
            api_key_scope: scope.clone(),
            model: sched_model.clone(),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic.agent_sessions"),
            machine_id: extract_device_id(&parts.headers, None),
            session_id: CompactString::from(kernel_session_id.as_str()),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: Some(CompactString::const_new("agent_sessions")),
            parent_session_id: parent_session_id.clone(),
            is_ephemeral_probe: false,
            no_queue: queue_recovered,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: hard_exclude_nodes.clone(),
            transient_tried_nodes: transient_tried_nodes.clone(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: lower_sched_model.contains("fable")
                || lower_sched_model.contains("mythos"),
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        };

        let acquired = if let Some(prev_guard) = active_lease.take() {
            let (fail_report, retry_after_opt, fail_code, fail_msg) =
                pending_switch_fail.take().unwrap_or_else(|| {
                    (
                        FailureReport {
                            http_status: 502,
                            error_class: ErrorClass::Server5xx,
                            ..FailureReport::default()
                        },
                        None,
                        CompactString::const_new("upstream_error"),
                        "Agent session upstream error".to_owned(),
                    )
                });
            match prev_guard.switch_to(fail_report.clone(), acq_req).await {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => {
                    let is_cap = matches!(
                        fail_report.error_class,
                        ErrorClass::RateLimit429
                            | ErrorClass::QuotaExhausted
                            | ErrorClass::Overloaded529
                    ) || matches!(fail_report.http_status, 401 | 429 | 529)
                        || matches!(
                            sched_err,
                            scheduler_proto::ScheduleError::PoolQueueFull { .. }
                        );
                    if is_cap {
                        return agent_busy(retry_after_opt.or_else(|| sched_err.retry_after_sec()));
                    }
                    let term_status = if fail_report.http_status >= 400 {
                        fail_report.http_status
                    } else {
                        sched_err.http_status_code()
                    };
                    let canonical = CanonicalStreamError {
                        code: fail_code,
                        message: fail_msg,
                        status: term_status,
                        retryable: term_status == 429 || term_status >= 500,
                        is_context_length_exceeded: false,
                    };
                    return rendered_to_axum_response(write_error_as(proto, &canonical));
                }
            }
        } else {
            match dp.engine.acquire(acq_req).await {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => {
                    let is_model_unsupported = matches!(
                        &sched_err,
                        scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                            if !explain.excluded.is_empty()
                                && explain.order.is_empty()
                                && explain
                                    .excluded
                                    .iter()
                                    .all(|e| {
                                        e.reason == scheduler_proto::ExcludeReason::ModelUnsupported
                                    })
                    );
                    let is_queue_full = matches!(
                        &sched_err,
                        scheduler_proto::ScheduleError::PoolQueueFull { .. }
                    );
                    let (status, code_str) = if is_model_unsupported {
                        (404, "model_not_found")
                    } else if is_queue_full {
                        (503, "pool_capacity_exhausted")
                    } else {
                        (sched_err.http_status_code(), sched_err.code().as_str())
                    };
                    let (excluded_summary, details_json) = summarize_schedule_error(&sched_err);
                    warn!(
                        request_id = %req_id,
                        path = "/v1/agent/sessions",
                        model = %sched_model,
                        api_key_id = %api_key.id,
                        origin_pool_id = %origin_pool_id,
                        status = status,
                        error_code = code_str,
                        excluded_summary = %excluded_summary,
                        "scheduler rejected agent session request"
                    );
                    if !log_cfg.is_off() {
                        let now_ms = current_time_ms();
                        let row = UsageLogRow {
                            id: req_id.to_string(),
                            request_id: req_id.to_string(),
                            created_at: format_utc_rfc3339_ms(now_ms),
                            log_mode: Some(log_cfg.as_str().to_owned()),
                            method: Some("POST".to_owned()),
                            path: Some("/v1/agent/sessions".to_owned()),
                            protocol: Some("anthropic.agent_sessions".to_owned()),
                            model: Some(sched_model.to_string()),
                            requested_model: (!requested_model.is_empty())
                                .then(|| requested_model.clone()),
                            stream: Some(i32::from(stream_flag)),
                            status: Some(status as i32),
                            duration_ms: Some(started_at.elapsed().as_millis() as i64),
                            api_key_kind: Some(api_key_kind_for_log(&api_key).to_owned()),
                            api_key_id: Some(api_key.id.to_string()),
                            user_id: api_key.owner_id.as_ref().map(|s| s.to_string()),
                            rate_multiplier: Some(api_key.rate_multiplier),
                            group_id: group_id_for_log(&api_key),
                            via: Some("rust-scheduler".to_owned()),
                            upstream_type: None,
                            attempt_count: Some(0),
                            final_state: Some("rejected".to_owned()),
                            error_code: Some(code_str.to_owned()),
                            error_message: Some(sched_err.to_string()),
                            error_details: details_json,
                            session_id: Some(public_session_id.clone()),
                            scheduler_session_id: Some(kernel_session_id.clone()),
                            ip_address: client_ip.clone(),
                            user_agent: user_agent.clone(),
                            ..UsageLogRow::default()
                        };
                        if log_cfg.is_debug() {
                            let client_error = if gateway_upstream::schedule_busy_retry_after(
                                &sched_err,
                            )
                            .is_some()
                            {
                                gateway_upstream::pool_busy_canonical()
                            } else {
                                CanonicalStreamError {
                                    code: CompactString::from(code_str),
                                    message: sched_err.to_string(),
                                    status,
                                    retryable: matches!(status, 429 | 502 | 503 | 504),
                                    is_context_length_exceeded: false,
                                }
                            };
                            let rendered = write_error_as(proto, &client_error);
                            let resp_cap = DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                log_cfg.max_debug_body_chars,
                            );
                            dp.log_sink.enqueue_debug(build_request_debug_row(
                                &row,
                                DebugRecordInput {
                                    log_cfg,
                                    inbound_headers: &parts.headers,
                                    inbound_body: Some(&body_json),
                                    outbound: None,
                                    response: Some(resp_cap),
                                    hop_meta: None,
                                },
                            ));
                        }
                        if let Some(obs) = dp.observability.as_ref() {
                            emit_sideband_observability(obs, &row, now_ms, None);
                        }
                        dp.log_sink.enqueue_usage(row);
                    }

                    if let Some(sec) = gateway_upstream::schedule_busy_retry_after(&sched_err) {
                        return agent_busy(Some(sec));
                    }
                    let mut resp =
                        localized_error_response(proto, status, code_str, sched_err.to_string());
                    if let Some(sec) = sched_err.retry_after_sec() {
                        if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                            resp.headers_mut().insert(header::RETRY_AFTER, val);
                        }
                    }
                    return resp;
                }
            }
        };

        let sel_node_key = acquired.selected_node.node_key.clone();
        *node_attempt_counts.entry(sel_node_key.clone()).or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let attempt_kernel_session_id = if acquired.reset_generation > 0 {
            format!("{kernel_session_id}:rg{}", acquired.reset_generation)
        } else {
            kernel_session_id.clone()
        };

        let Some(vm) = dp
            .fleet_store
            .get_vm(acquired.selected_node.node_id.as_str())
        else {
            if attempt_idx < max_attempts {
                if !hard_exclude_nodes.contains(&sel_node_key) {
                    hard_exclude_nodes.push(sel_node_key);
                }
                pending_switch_fail = Some((
                    FailureReport {
                        http_status: 503,
                        error_class: ErrorClass::Server5xx,
                        error_signature: Some("slot_not_found".to_owned()),
                        error_message: Some(
                            "Selected CRAG slot runtime record not found".to_owned(),
                        ),
                        ..FailureReport::default()
                    },
                    None,
                    CompactString::const_new("slot_not_found"),
                    "Selected CRAG slot runtime record not found".to_owned(),
                ));
                continue;
            }
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("selected VM record missing".to_owned()));
            }
            return localized_error_response(
                proto,
                503,
                "slot_not_found",
                "Selected CRAG slot runtime record not found",
            );
        };

        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }

        let billing_ctx = AgentSessionBillingCtx {
            dp: dp.clone(),
            request_id: req_id.clone(),
            api_key: api_key.clone(),
            requested_model: requested_model.clone(),
            public_session_id: public_session_id.clone(),
            kernel_session_id: attempt_kernel_session_id.clone(),
            vm_id: vm.vm_id.to_string(),
            account_id: vm.account_id.as_ref().map(|a| a.to_string()),
            stream: stream_flag,
            client_ip: client_ip.clone(),
            user_agent: user_agent.clone(),
            inbound_body: body_json.clone(),
            inbound_headers: parts.headers.clone(),
            outbound_body: log_cfg.capture_outbound.then(|| outbound_body.clone()),
            log_cfg,
            started_at,
        };

        let dispatch_req = AgentSessionDispatchRequest {
            request_id: req_id.clone(),
            public_session_id: public_session_id.clone(),
            kernel_session_id: attempt_kernel_session_id,
            tenant_principal: tenant_principal.clone(),
            model: (!requested_model.is_empty()).then(|| requested_model.clone()),
            stream: stream_flag,
            accept_header: accept_header.clone(),
            body: outbound_body.clone(),
            timeout_ms,
            max_request_bytes: body_limit,
        };

        match dp
            .agent_sessions
            .dispatch_classified(&vm, dispatch_req)
            .await
        {
            Ok(AgentSessionDispatchResult::Json(non_stream)) => {
                let fail_status = non_stream.status;
                let err_code_opt = non_stream
                    .body
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                // Only responses carrying an explicit `x-crag-execution-phase: pre_execution`
                // kernel header AND a strict pre-execution error envelope on retryable statuses may
                // fail over across slots (or map 429/529 to 503 `pool_capacity_exhausted`);
                // generic non-2xx errors without that marker, responses carrying terminal usage,
                // execution artifacts, non-JSON bodies, `license_*` denials, or 500/502/504 must
                // never be replayed.
                let retryable_err = non_stream.pre_execution_rejection
                    && non_stream.terminal_usage.is_none()
                    && matches!(fail_status, 401 | 402 | 403 | 429 | 503 | 529);
                if retryable_err && attempt_idx < max_attempts {
                    let retry_after = non_stream
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    let err_msg = non_stream
                        .body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("Agent session upstream error")
                        .to_owned();
                    let err_code = err_code_opt.unwrap_or_else(|| "agent_session_error".to_owned());
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: fail_status,
                            error_class: agent_error_class_for_status(fail_status),
                            error_signature: Some(err_code.clone()),
                            error_message: Some(err_msg.clone()),
                            retry_after_sec: retry_after,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id.clone(),
                            ..Default::default()
                        },
                        retry_after,
                        CompactString::from(err_code.as_str()),
                        err_msg,
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        fail_status,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                let guard = active_lease.take().expect("agent lease present");
                let ok_2xx = (200..300).contains(&non_stream.status);
                if ok_2xx {
                    let _ = guard.commit();
                }
                let is_err = !ok_2xx
                    || non_stream
                        .terminal_usage
                        .as_ref()
                        .is_some_and(|u| u.is_error);
                let ttft_ms = started_at.elapsed().as_millis() as u64;
                if is_err {
                    let retry_after = non_stream
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    if let Some(lic_code) =
                        gateway_upstream::extract_crag_license_code(&non_stream.body)
                    {
                        let _ = guard.release_aborted(Some(lic_code.to_string()));
                    } else {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: non_stream.status,
                                error_class: agent_error_class_for_status(non_stream.status),
                                error_signature: Some(
                                    err_code_opt
                                        .clone()
                                        .unwrap_or_else(|| "agent_session_error".to_owned()),
                                ),
                                error_message: None,
                                retry_after_sec: retry_after,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            Some(ttft_ms),
                        );
                    }
                    if non_stream.status == 401 {
                        tracing::warn!(
                            request_id = %req_id,
                            upstream_status = 401,
                            "desensitizing exhausted upstream 401 to 503 pool_unavailable on agent session non-stream route"
                        );
                        billing_ctx
                            .record_outcome(
                                503,
                                non_stream.terminal_usage.as_ref(),
                                None,
                                Some("pool_unavailable"),
                                Some("Upstream account pool is temporarily unavailable; please retry shortly."),
                                None,
                            )
                            .await;
                        return agent_pool_unavailable_503();
                    }
                    if non_stream.pre_execution_rejection
                        && non_stream.terminal_usage.is_none()
                        && matches!(non_stream.status, 429 | 529)
                    {
                        billing_ctx
                            .record_outcome(
                                429,
                                non_stream.terminal_usage.as_ref(),
                                None,
                                Some("pool_capacity_exhausted"),
                                Some("All candidate upstream capacity is currently saturated; please retry shortly."),
                                None,
                            )
                            .await;
                        return agent_busy(retry_after);
                    }
                } else {
                    let total_tok = non_stream.terminal_usage.as_ref().map(|u| {
                        u.input_tokens
                            + u.output_tokens
                            + u.cache_read_tokens
                            + u.cache_creation_tokens
                    });
                    let _ = guard.release_ok(Some(ttft_ms), total_tok, None);
                }
                let body_bytes =
                    serde_json::to_vec(&non_stream.body).unwrap_or_else(|_| b"{}".to_vec());
                let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                    DebugResponseCapture::from_bytes(
                        non_stream.status,
                        &non_stream.headers,
                        &body_bytes,
                        billing_ctx.log_cfg.max_debug_body_chars,
                    )
                });
                let extra_billing = AgentSessionExtraBilling::from_response_json(&non_stream.body);
                billing_ctx
                    .record_outcome(
                        non_stream.status,
                        non_stream.terminal_usage.as_ref(),
                        Some(&extra_billing),
                        is_err.then_some("agent_session_error"),
                        None,
                        resp_cap,
                    )
                    .await;

                let body_bytes = if !is_err && redaction.has_redactions() {
                    let mut response = non_stream.body;
                    redaction.restore(&mut response);
                    serde_json::to_vec(&response).unwrap_or(body_bytes)
                } else {
                    body_bytes
                };
                let mut builder = Response::builder()
                    .status(non_stream.status)
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8");
                for (k, v) in &non_stream.headers {
                    if k == header::CONTENT_LENGTH
                        || k == header::TRANSFER_ENCODING
                        || k == header::CONTENT_TYPE
                    {
                        continue;
                    }
                    builder = builder.header(k, v);
                }
                if let Ok(hv) = HeaderValue::from_str(&public_session_id) {
                    builder = builder.header("x-claude-code-session-id", hv);
                }
                return builder
                    .body(Body::from(body_bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Ok(AgentSessionDispatchResult::Streaming(mut stream_resp)) => {
                let status = stream_resp.status;
                if matches!(status, 401 | 402 | 403 | 429 | 500..=599) && attempt_idx < max_attempts
                {
                    let retry_after = stream_resp
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: status,
                            error_class: agent_error_class_for_status(status),
                            error_signature: Some("agent_session_error".to_owned()),
                            error_message: Some(format!("Agent session upstream status {status}")),
                            retry_after_sec: retry_after,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id.clone(),
                            ..Default::default()
                        },
                        retry_after,
                        CompactString::const_new("agent_session_error"),
                        format!("Agent session upstream status {status}"),
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        status,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                let first_event = if (200..300).contains(&status) {
                    stream_resp.rx.recv().await
                } else {
                    None
                };
                if let Some(AgentSessionStreamEvent::Error {
                    status: err_status,
                    code,
                    message,
                }) = &first_event
                {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: *err_status,
                                error_class: agent_error_class_for_status(*err_status),
                                error_signature: Some(code.to_string()),
                                error_message: Some(message.clone()),
                                retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    if *err_status == 401 {
                        tracing::warn!(
                            request_id = %req_id,
                            upstream_status = 401,
                            "desensitizing exhausted upstream 401 stream event to 503 pool_unavailable on agent session route"
                        );
                        billing_ctx
                            .record_outcome(
                                503,
                                None,
                                None,
                                Some("pool_unavailable"),
                                Some(message.as_str()),
                                None,
                            )
                            .await;
                        return agent_pool_unavailable_503();
                    }
                    if matches!(*err_status, 429 | 529) {
                        billing_ctx
                            .record_outcome(
                                429,
                                None,
                                None,
                                Some("pool_capacity_exhausted"),
                                Some(message.as_str()),
                                None,
                            )
                            .await;
                        return agent_busy(None);
                    }
                    let canonical = CanonicalStreamError {
                        code: code.clone(),
                        message: message.clone(),
                        status: *err_status,
                        retryable: matches!(*err_status, 408 | 429 | 500..=599),
                        is_context_length_exceeded: false,
                    };
                    let rendered = write_error_as(proto, &canonical);
                    let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                        DebugResponseCapture::from_bytes(
                            rendered.status.as_u16(),
                            &rendered.headers,
                            &rendered.body,
                            billing_ctx.log_cfg.max_debug_body_chars,
                        )
                    });
                    billing_ctx
                        .record_outcome(
                            *err_status,
                            None,
                            None,
                            Some(code.as_str()),
                            Some(message.as_str()),
                            resp_cap,
                        )
                        .await;
                    return rendered_to_axum_response(rendered);
                }
                if status == 401 {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: status,
                                error_class: agent_error_class_for_status(status),
                                error_signature: Some("agent_session_error".to_owned()),
                                error_message: None,
                                retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    tracing::warn!(
                        request_id = %req_id,
                        upstream_status = 401,
                        "desensitizing exhausted upstream 401 to 503 pool_unavailable on agent session stream route"
                    );
                    billing_ctx
                        .record_outcome(
                            503,
                            None,
                            None,
                            Some("pool_unavailable"),
                            Some("Upstream account pool is temporarily unavailable; please retry shortly."),
                            None,
                        )
                        .await;
                    return agent_pool_unavailable_503();
                }
                if matches!(status, 429 | 529) {
                    let retry_after = stream_resp
                        .headers
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&n| n > 0);
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: status,
                                error_class: agent_error_class_for_status(status),
                                error_signature: Some("agent_session_error".to_owned()),
                                error_message: None,
                                retry_after_sec: retry_after,
                                quota_headers: None,
                                cooldown_scope: None,
                                exit_id: vm_exit_id.clone(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    billing_ctx
                        .record_outcome(
                            429,
                            None,
                            None,
                            Some("pool_capacity_exhausted"),
                            Some("All candidate upstream capacity is currently saturated; please retry shortly."),
                            None,
                        )
                        .await;
                    return agent_busy(retry_after);
                }

                let guard = active_lease.take().expect("agent lease present");
                if (200..300).contains(&status) {
                    let _ = guard.commit();
                }
                let content_type = stream_resp.content_type.clone();
                let resp_headers = stream_resp.headers.clone();

                let debug_resp_tap = billing_ctx.log_cfg.is_debug().then(|| {
                    DebugResponseCapture::new(
                        status,
                        &resp_headers,
                        billing_ctx.log_cfg.max_debug_body_chars,
                    )
                });
                let started_at = billing_ctx.started_at;
                let initial_first_chunk_ms =
                    agent_stream_initial_first_chunk_ms(first_event.as_ref(), started_at);
                let stream_body = build_agent_session_body_stream(
                    stream_resp.rx,
                    first_event,
                    initial_first_chunk_ms,
                    guard,
                    vm_exit_id.clone(),
                    inflight_opt.take().expect("inflight guard present"),
                    conc_permit_opt.take().expect("conc permit present"),
                    billing_ctx,
                    started_at,
                    debug_resp_tap,
                    status,
                );

                let mut builder = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-cache")
                    .header("x-accel-buffering", "no");
                for (k, v) in &resp_headers {
                    if k == header::CONTENT_LENGTH
                        || k == header::TRANSFER_ENCODING
                        || k == header::CONTENT_TYPE
                        || k == header::CACHE_CONTROL
                        || k.as_str().eq_ignore_ascii_case("x-accel-buffering")
                    {
                        continue;
                    }
                    builder = builder.header(k, v);
                }
                if let Ok(hv) = HeaderValue::from_str(&public_session_id) {
                    builder = builder.header("x-claude-code-session-id", hv);
                }
                return builder
                    .body(redaction.stream(stream_body))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Err(dispatch_err) => {
                if dispatch_err.pre_send_slot_failure && attempt_idx < max_attempts {
                    let msg = dispatch_err.error.to_string();
                    pending_switch_fail = Some((
                        FailureReport {
                            http_status: 502,
                            error_class: ErrorClass::Transport,
                            error_signature: Some("agent_session_dispatch_failed".to_owned()),
                            error_message: Some(msg.clone()),
                            retry_after_sec: None,
                            quota_headers: None,
                            cooldown_scope: None,
                            exit_id: vm_exit_id,
                            ..Default::default()
                        },
                        None,
                        CompactString::const_new("upstream_error"),
                        msg,
                    ));
                    record_failed_agent_node(
                        &sel_node_key,
                        502,
                        queue_recovered,
                        &node_attempt_counts,
                        &mut hard_exclude_nodes,
                        &mut transient_tried_nodes,
                    );
                    continue;
                }
                match dispatch_err.error {
                    GatewayError::Blocked {
                        http_status,
                        code,
                        message,
                    } => {
                        let is_non_slot_blocked = code.starts_with("license_")
                            || code == "body_too_large"
                            || http_status < 500;
                        if let Some(guard) = active_lease.take() {
                            if is_non_slot_blocked {
                                // Local validation (e.g. 413 body_too_large) and license/client 4xx
                                // must never penalize or cool down slot health.
                                let _ = guard.release_aborted(Some(code.to_string()));
                            } else {
                                let blocked_error_class = if http_status == 504 {
                                    ErrorClass::Timeout
                                } else {
                                    ErrorClass::Server5xx
                                };
                                let _ = guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status,
                                        error_class: blocked_error_class,
                                        error_signature: Some(code.to_string()),
                                        error_message: Some(message.clone()),
                                        retry_after_sec: None,
                                        quota_headers: None,
                                        cooldown_scope: None,
                                        exit_id: vm_exit_id.clone(),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                        }
                        let canonical = CanonicalStreamError {
                            code: code.clone(),
                            message: message.clone(),
                            status: http_status,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        let rendered = write_error_as(proto, &canonical);
                        let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                            DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                billing_ctx.log_cfg.max_debug_body_chars,
                            )
                        });
                        billing_ctx
                            .record_outcome(
                                http_status,
                                None,
                                None,
                                Some(code.as_str()),
                                Some(message.as_str()),
                                resp_cap,
                            )
                            .await;
                        return rendered_to_axum_response(rendered);
                    }
                    e => {
                        let msg = e.to_string();
                        if let Some(guard) = active_lease.take() {
                            let _ = guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Transport,
                                    error_signature: Some(
                                        "agent_session_dispatch_failed".to_owned(),
                                    ),
                                    error_message: Some(msg.clone()),
                                    retry_after_sec: None,
                                    quota_headers: None,
                                    cooldown_scope: None,
                                    exit_id: vm_exit_id,
                                    ..Default::default()
                                },
                                None,
                            );
                        }
                        let canonical = CanonicalStreamError {
                            code: CompactString::const_new("upstream_error"),
                            message: msg.clone(),
                            status: 502,
                            retryable: true,
                            is_context_length_exceeded: false,
                        };
                        let rendered = write_error_as(proto, &canonical);
                        let resp_cap = billing_ctx.log_cfg.is_debug().then(|| {
                            DebugResponseCapture::from_bytes(
                                rendered.status.as_u16(),
                                &rendered.headers,
                                &rendered.body,
                                billing_ctx.log_cfg.max_debug_body_chars,
                            )
                        });
                        billing_ctx
                            .record_outcome(
                                502,
                                None,
                                None,
                                Some("upstream_error"),
                                Some(msg.as_str()),
                                resp_cap,
                            )
                            .await;
                        warn!(error = %msg, "agent session dispatch error");
                        return rendered_to_axum_response(rendered);
                    }
                }
            }
        }
    }

    agent_busy(None)
}
