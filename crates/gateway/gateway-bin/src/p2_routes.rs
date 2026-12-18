//! P2 Native Public Routes & Parity Helpers:
//! - RFC-4648 Base64URL cursor & IANA TZif v1/v2/v3 midnight math (`GET /v1/me/usage`)
//! - Self-service `GET /v1/me/quota` & `GET /v1/me/usage`
//! - Model catalog `GET /v1/models`, `GET /models`, `GET /v1beta/models`, and single-model `GET`
//! - Account quota peek `GET /v1/usage`
//! - RFC-2046 `multipart/form-data` normalizer for `POST /v1/images/edits`

use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, GatewayRateLimiter, authenticate_and_gate_quota_bounded,
    authenticate_and_peek_quota, current_time_ms, extract_api_key_token_with_uri,
    extract_client_ip, extract_device_id, flatten_headers_lowercase, is_model_allowed_by_key,
    localized_error_response, proxy_http_streaming, rollback_rpm_bounded,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{AttemptIdMap, WireProtocol};
use gateway_risk::{PreDispatchDecision, PreDispatchInput};
use gateway_sanitize::redactor::NativeRedactor;
use gateway_store::{
    ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, FleetSnapshotStore, KeyRecentCursor,
    KeyUsagePeriodSpec, MASTER_API_KEY_ID, NO_ELIGIBLE_NODE_SENTINEL, PANEL_SESSION_KEY_PREFIX,
    QuotaCheckVerdict, StoreError, UsageLogRow, VmRuntimeRecord, WINDOW_1D_MS, WINDOW_5H_MS,
    WINDOW_7D_MS, check_api_key_quota,
};
use gateway_upstream::{
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, ImageUsageInput,
    InboundEndpointKind, LeaseGuard, PricingChannelContext, UnifiedPricingInput,
    build_redactor_from_routing, build_request_debug_row, classify_model_family_and_virtual_pool,
    compute_model_mismatch, emit_sideband_observability, extract_upstream_error_type,
    format_utc_rfc3339_ms, group_id_for_log, resolve_request_log,
    should_force_sync_flush_for_request, summarize_schedule_error,
};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, ErrorClass, FailureReport, ModelFamily,
    NodeKey, NodeType, PoolBindingMode, PoolConfig, Provider, ScheduleError, SelectedNodeInfo,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod user_usage;
pub use user_usage::handle_user_usage;
#[cfg(test)]
use user_usage::{
    UsagePlatformParam, resolve_api_endpoint_usage_platform, resolve_usage_allowed_node_keys,
    resolve_usage_explain_pool_id, usage_candidate_families,
};
mod models_catalog;
use models_catalog::resolve_pool_for_models_or_usage;
pub use models_catalog::{ModelsEndpointRoute, handle_models_route, parse_models_route};
#[cfg(test)]
use models_catalog::{
    build_api_endpoints_catalog, build_gpt_public_and_image_models, default_gpt_seed_models,
    model_ids_for_api_endpoint,
};
mod self_service;
pub use self_service::{
    InvalidCursorError, decode_base64url, decode_cursor, encode_base64_std, encode_base64_with,
    encode_base64url_nopad, encode_cursor, handle_me_quota, handle_me_usage, report_timezone,
    zoned_day_start_ms,
};
use self_service::{parse_iso_timestamp, parse_query_params};
mod action_common;
pub(crate) use action_common::{
    ActionAcquireSpec, action_timeouts_for_codex, build_action_acquire_request, codex_account_ref,
    read_decompressed_request_parts, resolve_codex_env_generation, schedule_error_to_response,
};
use action_common::{
    ActionBillingLogSpec, MAX_ACTION_RESPONSE_BYTES, acquire_action_conc_and_recheck_quota,
    action_failure_report, build_sanitized_codex_op_headers, classify_action_failed_node,
    codex_vm_is_free_plan, desensitize_action_terminal_outcome, header_trimmed,
    is_failoverable_action_status, is_failoverable_gemini_image_response, parse_json_object_or_400,
    parse_retry_after_header, prepare_redacted_action_body, record_action_billing_and_log,
    run_action_pre_dispatch_with_deadline,
};
#[cfg(test)]
use action_common::{
    clamp_utf8_tail_8kb, extract_action_pre_dispatch_text, resolve_action_session_identity,
};
mod image_bridge;
use image_bridge::map_remote_image_materialize_error;
pub(crate) use image_bridge::{
    ImageBridgeError, ImageBridgeRendered, ImageBridgeTurn, images_request_from_turn,
    materialize_images_request_body, render_image_model_answer, render_image_model_stream_error,
};
mod image_params;
#[cfg(test)]
use image_params::parse_aspect_or_size_to_agy_ratio;
pub(crate) use image_params::{
    MultipartField, extract_codex_image_stream_usage, forward_codex_image_quota_headers,
    split_multipart_form,
};
use image_params::{
    body_has_gif_data_url, canonicalize_gemini_image_model, is_gemini_routed_image_model,
    normalize_gemini_image_outbound_body,
};
pub use image_params::{is_multipart_form_data, normalize_image_edit_body};

#[cfg(test)]
mod models_catalog_tests;

const CODEX_SEARCH_DROP_FIELDS: &[&str] = &["prompt_cache_key", "prompt_cache_retention", "store"];

struct CodexAccountOpSpec<'a> {
    request_id: &'a CompactString,
    op: &'static str,
    protocol: &'static str,
    model: &'a str,
    outbound_body: &'a Value,
    jev_downgrade_pool_id: Option<CompactString>,
    exclude_nodes: Vec<NodeKey>,
    action_deadline: tokio::time::Instant,
}

async fn execute_codex_account_op_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
) -> Result<(StatusCode, HeaderMap, Value, String, String, u32), Response> {
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        jev_downgrade_pool_id,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (fb_timeout, idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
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

    for attempt_idx in 1..=max_attempts {
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                request_id: request_id.clone(),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered,
                session_id_override: session_override.clone(),
                max_wait_ms: Some(attempt_rem_ms),
            },
        );
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let (st_code, fail_code, fail_msg, ra, prev_qh) = last_outcome
                .as_ref()
                .map(|(st, hdrs, val, _, _, qh)| {
                    (
                        st.as_u16(),
                        val.get("error")
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        val.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        parse_retry_after_header(hdrs),
                        qh.clone(),
                    )
                })
                .unwrap_or((502, Some("upstream_transport".to_owned()), None, None, None));
            let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
            let fail = action_failure_report(
                st_code,
                fail_code.as_deref(),
                fail_msg.as_deref(),
                ra,
                prev_exit_id,
                prev_qh,
            );
            if attempt_rem_ms == 0 {
                prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                    return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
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
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(schedule_error_to_response(sched_err));
                }
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(req_acq, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };

        attempts_done = attempt_idx as u32;
        let node = &acquired.selected_node;
        *node_attempt_counts
            .entry(node.node_key.clone())
            .or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        let vm_id = vm.vm_id.to_string();
        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }
        let op_headers = build_sanitized_codex_op_headers(
            headers,
            attempt_idx > 1 || acquired.stood_in || acquired.reset_generation > 0,
            &vm_id,
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let env_gen =
            match tokio::time::timeout_at(action_deadline, resolve_codex_env_generation(dp, &vm))
                .await
            {
                Ok(g) => g,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                    }
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
                    ));
                }
            };

        let mut replayed_401_refresh = false;
        let mut codex_refresh_grant_dead_reason: Option<CompactString> = None;
        let (resp, raw, raw_text, qh) = loop {
            let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
            if hop_rem.is_zero() {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                }
                if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                    return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                ));
            }
            let dispatch_fut = dp.failover.codex_client().dispatch_account_op(
                &vm,
                &acct_ref,
                op,
                env_gen,
                Some(request_id.as_str()),
                Some(outbound_body),
                &op_headers,
                fb_timeout.min(hop_rem),
                idle_timeout.min(hop_rem),
            );
            let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
                Ok(res) => res,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                504,
                                Some("worker_timeout"),
                                Some("Codex operation retry deadline exceeded"),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome.take() {
                        return Ok((st, hdrs, val, vm_id, acct_id, attempts_done));
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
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
                        Ok(Ok(bytes)) => bytes,
                        Ok(Err(e)) => {
                            let is_to = matches!(
                                e.kind,
                                gateway_upstream::UpstreamTransportKind::Timeout
                                    | gateway_upstream::UpstreamTransportKind::IdleTimeout
                            );
                            let st = if is_to { 504 } else { 502 };
                            let code = if is_to {
                                "worker_timeout"
                            } else {
                                "upstream_transport"
                            };
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        st,
                                        Some(code),
                                        Some(&e.to_string()),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return Err(localized_error_response(
                                WireProtocol::OpenAiResponses,
                                st,
                                code,
                                e.to_string(),
                            ));
                        }
                        Err(_) => {
                            if let Some(guard) = active_lease.take() {
                                guard.release_failure(
                                    scheduler_proto::ReleaseOutcome::Error,
                                    action_failure_report(
                                        504,
                                        Some("worker_timeout"),
                                        Some("Codex operation response body deadline exceeded"),
                                        None,
                                        vm_exit_id.clone(),
                                        None,
                                    ),
                                    None,
                                );
                            }
                            return Err(localized_error_response(
                                WireProtocol::OpenAiResponses,
                                504,
                                "worker_timeout",
                                "Codex operation response body deadline exceeded",
                            ));
                        }
                    };
                    let raw_text = String::from_utf8_lossy(&raw).into_owned();
                    let body_opt = if resp.status.is_success() {
                        None
                    } else {
                        Some(raw_text.as_str())
                    };
                    let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                        &dp.engine,
                        node.node_key.clone(),
                        resp.status,
                        &resp.headers,
                        body_opt,
                    );
                    dp.failover.record_codex_runtime_response(
                        &vm_id,
                        resp.status,
                        &resp.headers,
                        body_opt,
                    );
                    let qh = if !resp.status.is_success() {
                        gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                            &resp.headers,
                            Some(&raw_text),
                            dp.engine.now_ms(),
                        )
                    } else {
                        None
                    };

                    // ABI 1 (`per-slot`) Codex ops 401 `token_expired` refresh + single same-slot replay (`P0-15`).
                    if !replayed_401_refresh
                        && gateway_upstream::quota_headers::is_codex_token_expired_401(
                            resp.status,
                            Some(&raw_text),
                        )
                        && tokio::time::Instant::now() < action_deadline
                        && !dp.failover.codex_client().is_shared_target(&vm)
                    {
                        replayed_401_refresh = true;
                        match tokio::time::timeout_at(
                            action_deadline,
                            dp.failover.refresh_codex_per_slot_if_eligible(&vm),
                        )
                        .await
                        {
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::Rotated) => {
                                tracing::info!(
                                    request_id = %request_id,
                                    vm_id = %vm_id,
                                    op = %op,
                                    "codex ops per-slot 401 token_expired refreshed; replaying once on same slot"
                                );
                                continue;
                            }
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::GrantDead {
                                reason,
                            }) => {
                                tracing::warn!(
                                    request_id = %request_id,
                                    vm_id = %vm_id,
                                    op = %op,
                                    reason = %reason,
                                    "codex ops per-slot 401 refresh grant dead; marking slot unschedulable"
                                );
                                let _ = dp.engine.update_telemetry(
                                    scheduler_proto::TelemetryBatchRequest {
                                        source: scheduler_proto::TelemetrySource::DataPlane,
                                        nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                                            node_key: node.node_key.clone(),
                                            schedulable: Some(false),
                                            unschedulable_reason: Some(Some(reason.clone())),
                                            ..Default::default()
                                        }],
                                    },
                                );
                                codex_refresh_grant_dead_reason = Some(reason);
                            }
                            Ok(gateway_upstream::CodexAccessRefreshOutcome::Skipped { .. })
                            | Err(_) => {}
                        }
                    }

                    break (Ok(resp), raw, raw_text, qh);
                }
                Err(e) => {
                    break (Err(e), bytes::Bytes::new(), String::new(), None);
                }
            }
        };

        match resp {
            Ok(resp) => {
                let parsed: Value = match serde_json::from_slice(&raw) {
                    Ok(v) => v,
                    Err(_) if resp.status == StatusCode::SERVICE_UNAVAILABLE => json!({
                        "error": {
                            "type": "api_error",
                            "code": "upstream_503",
                            "message": raw_text.chars().take(300).collect::<String>(),
                        }
                    }),
                    Err(_) => {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                action_failure_report(
                                    502,
                                    Some("upstream_invalid_body"),
                                    None,
                                    None,
                                    vm_exit_id.clone(),
                                    qh,
                                ),
                                None,
                            );
                        }
                        return Err(localized_error_response(
                            WireProtocol::OpenAiResponses,
                            502,
                            "upstream_invalid_body",
                            format!(
                                "Codex {op} upstream answered {} without JSON",
                                resp.status.as_u16()
                            ),
                        ));
                    }
                };

                let can_failover = is_failoverable_action_status(resp.status)
                    && gateway_upstream::quota_headers::should_failover_header_or_body(
                        &resp.headers,
                        Some(&raw_text),
                    ) != Some(false);
                if !can_failover || attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        if resp.status.is_success() || !is_failoverable_action_status(resp.status) {
                            guard.commit();
                            guard.release_ok(None, None, None);
                        } else {
                            let ra = parse_retry_after_header(&resp.headers);
                            let code = parsed
                                .get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str);
                            let mut report = action_failure_report(
                                resp.status.as_u16(),
                                codex_refresh_grant_dead_reason.as_deref().or(code),
                                None,
                                ra,
                                vm_exit_id.clone(),
                                qh,
                            );
                            if codex_refresh_grant_dead_reason.is_some() {
                                report.error_class = ErrorClass::PermanentBan;
                            }
                            guard.release_failure(
                                scheduler_proto::ReleaseOutcome::Error,
                                report,
                                None,
                            );
                        }
                    }
                    return Ok((
                        resp.status,
                        resp.headers,
                        parsed,
                        vm_id,
                        acct_ref,
                        attempts_done,
                    ));
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    resp.status.as_u16(),
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_outcome = Some((resp.status, resp.headers, parsed, vm_id, acct_ref, qh));
            }
            Err(e) => {
                let is_to = e.is_timeout();
                let st = if is_to { 504 } else { 502 };
                let code = if is_to {
                    "worker_timeout"
                } else {
                    "upstream_transport"
                };
                if attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                st,
                                Some(code),
                                Some(&e.to_string()),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        st,
                        code,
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
                            "type": "api_error",
                            "code": code,
                            "message": e.to_string(),
                        }
                    }),
                    vm_id,
                    acct_ref,
                    None,
                ));
            }
        }
    }

    if let Some((st, hdrs, val, vm_id, acct_id, _)) = last_outcome {
        Ok((st, hdrs, val, vm_id, acct_id, attempts_done))
    } else {
        Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            502,
            "upstream_transport",
            "Codex upstream request failed",
        ))
    }
}

struct CodexImageStreamStart {
    status: StatusCode,
    headers: HeaderMap,
    body: gateway_upstream::CodexBodyStream,
    lease: Option<LeaseGuard>,
    vm_id: String,
    account_id: String,
    attempts: u32,
}

async fn execute_codex_account_op_stream_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
) -> Result<CodexImageStreamStart, Response> {
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        jev_downgrade_pool_id,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (fb_timeout, idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut active_lease: Option<LeaseGuard> = None;
    let mut last_err_resp: Option<Response> = None;
    let mut attempts_done: u32;

    for attempt_idx in 1..=max_attempts {
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                request_id: request_id.clone(),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered,
                session_id_override: session_override.clone(),
                max_wait_ms: Some(attempt_rem_ms),
            },
        );
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let prev_exit_id = prev_guard.exit_id().map(str::to_owned);
            let fail = action_failure_report(
                502,
                Some("upstream_transport"),
                None,
                None,
                prev_exit_id,
                None,
            );
            if attempt_rem_ms == 0 {
                prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
                if let Some(resp) = last_err_resp.take() {
                    return Err(resp);
                }
                return Err(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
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
                    if let Some(resp) = last_err_resp.take() {
                        return Err(resp);
                    }
                    return Err(schedule_error_to_response(sched_err));
                }
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(req_acq, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };

        attempts_done = attempt_idx as u32;
        let node = &acquired.selected_node;
        *node_attempt_counts
            .entry(node.node_key.clone())
            .or_insert(0) += 1;
        if acquired.explain.affinity.why == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake) {
            queue_recovered = true;
        }
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        let vm_id = vm.vm_id.to_string();
        let vm_exit_id = vm.exit_id();
        if let Some(ref mut guard) = active_lease {
            guard.set_exit_id(vm_exit_id.clone());
        }
        let op_headers = build_sanitized_codex_op_headers(
            headers,
            attempt_idx > 1 || acquired.stood_in || acquired.reset_generation > 0,
            &vm_id,
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let env_gen =
            match tokio::time::timeout_at(action_deadline, resolve_codex_env_generation(dp, &vm))
                .await
            {
                Ok(g) => g,
                Err(_) => {
                    if let Some(guard) = active_lease.take() {
                        let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
                    }
                    return Err(last_err_resp.take().unwrap_or_else(|| {
                        localized_error_response(
                            WireProtocol::OpenAiResponses,
                            504,
                            "worker_timeout",
                            "Codex operation retry deadline exceeded",
                        )
                    }));
                }
            };
        let hop_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        if hop_rem.is_zero() {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("action_deadline_exceeded".into()));
            }
            return Err(last_err_resp.take().unwrap_or_else(|| {
                localized_error_response(
                    WireProtocol::OpenAiResponses,
                    504,
                    "worker_timeout",
                    "Codex operation retry deadline exceeded",
                )
            }));
        }

        let dispatch_fut = dp.failover.codex_client().dispatch_account_op(
            &vm,
            &acct_ref,
            op,
            env_gen,
            Some(request_id.as_str()),
            Some(outbound_body),
            &op_headers,
            fb_timeout.min(hop_rem),
            idle_timeout.min(hop_rem),
        );
        let dispatch_res = match tokio::time::timeout_at(action_deadline, dispatch_fut).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(guard) = active_lease.take() {
                    guard.release_failure(
                        scheduler_proto::ReleaseOutcome::Error,
                        action_failure_report(
                            504,
                            Some("worker_timeout"),
                            Some("Codex operation retry deadline exceeded"),
                            None,
                            vm_exit_id.clone(),
                            None,
                        ),
                        None,
                    );
                }
                return Err(last_err_resp.take().unwrap_or_else(|| {
                    localized_error_response(
                        WireProtocol::OpenAiResponses,
                        504,
                        "worker_timeout",
                        "Codex operation retry deadline exceeded",
                    )
                }));
            }
        };

        match dispatch_res {
            Ok(mut resp) => {
                if resp.status.is_success() {
                    return Ok(CodexImageStreamStart {
                        status: resp.status,
                        headers: resp.headers,
                        body: resp.body,
                        lease: active_lease.take(),
                        vm_id,
                        account_id: acct_ref,
                        attempts: attempts_done,
                    });
                }
                let raw = tokio::time::timeout_at(
                    action_deadline,
                    resp.body.collect_bounded(MAX_ACTION_RESPONSE_BYTES),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                let raw_text = String::from_utf8_lossy(&raw).into_owned();
                let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                    &dp.engine,
                    node.node_key.clone(),
                    resp.status,
                    &resp.headers,
                    Some(&raw_text),
                );
                let qh = gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                    &resp.headers,
                    Some(&raw_text),
                    dp.engine.now_ms(),
                );
                let can_failover = is_failoverable_action_status(resp.status)
                    && gateway_upstream::quota_headers::should_failover_header_or_body(
                        &resp.headers,
                        Some(&raw_text),
                    ) != Some(false);
                let mut payload: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
                    json!({
                        "error": {
                            "type": "api_error",
                            "code": "upstream_error",
                            "message": raw_text.chars().take(300).collect::<String>(),
                        }
                    })
                });
                let panel_diagnostics =
                    gateway_upstream::unified::is_panel_diagnostics_request(api_key, headers);
                let out_status = desensitize_action_terminal_outcome(
                    resp.status,
                    &mut resp.headers,
                    &mut payload,
                    panel_diagnostics,
                );
                let mut err_resp = (out_status, Json(payload.clone())).into_response();
                if let Some(ra) = parse_retry_after_header(&resp.headers) {
                    if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
                        err_resp.headers_mut().insert(header::RETRY_AFTER, hv);
                    }
                }
                forward_codex_image_quota_headers(&resp.headers, err_resp.headers_mut());
                if !can_failover || attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        let ra = parse_retry_after_header(&resp.headers);
                        let code = payload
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
                                qh,
                            ),
                            None,
                        );
                    }
                    return Err(err_resp);
                }
                classify_action_failed_node(
                    node.node_key.clone(),
                    resp.status.as_u16(),
                    queue_recovered,
                    &node_attempt_counts,
                    &mut hard_exclude_nodes,
                    &mut transient_tried_nodes,
                );
                last_err_resp = Some(err_resp);
            }
            Err(e) => {
                let is_to = e.is_timeout();
                let st = if is_to { 504 } else { 502 };
                let code = if is_to {
                    "worker_timeout"
                } else {
                    "upstream_transport"
                };
                if attempt_idx == max_attempts {
                    if let Some(guard) = active_lease.take() {
                        guard.release_failure(
                            scheduler_proto::ReleaseOutcome::Error,
                            action_failure_report(
                                st,
                                Some(code),
                                Some(&e.to_string()),
                                None,
                                vm_exit_id.clone(),
                                None,
                            ),
                            None,
                        );
                    }
                    return Err(localized_error_response(
                        WireProtocol::OpenAiResponses,
                        st,
                        code,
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
                last_err_resp = Some(localized_error_response(
                    WireProtocol::OpenAiResponses,
                    st,
                    code,
                    e.to_string(),
                ));
            }
        }
    }

    Err(last_err_resp.unwrap_or_else(|| {
        localized_error_response(
            WireProtocol::OpenAiResponses,
            502,
            "upstream_transport",
            "Codex upstream request failed",
        )
    }))
}

pub async fn handle_alpha_search(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = crate::proxy::resolve_request_id(req.headers());
    let resp = handle_alpha_search_inner(state, dp, req_id.clone(), req, inflight).await;
    crate::proxy::stamp_dataplane_response(
        resp,
        Some(WireProtocol::OpenAiResponses),
        req_id.as_str(),
    )
    .await
}

async fn handle_alpha_search_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let eff_deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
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
    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Codex search pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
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
                format!("Codex search pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };
    let mut conc = Some(conc_permit);

    let group_type = api_key.effective_group_type();
    if !matches!(group_type, "all" | "openai") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        );
    }

    let body = match parse_json_object_or_400(&plain_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if !api_key.is_master_session()
        && !api_key.allowed_models.is_empty()
        && (model.is_empty() || !is_model_allowed_by_key(&api_key.allowed_models, &model))
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "model_not_allowed",
            format!("此密钥不允许调用模型 {model}"),
        );
    }

    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        );
    }
    if model.is_empty() {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "model_required",
            "model is required",
        );
    }

    let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.search",
        &model,
        "__virtual_codex__",
        &body,
        action_deadline,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut outbound = body.clone();
    if let Some(obj) = outbound.as_object_mut() {
        for field in CODEX_SEARCH_DROP_FIELDS {
            obj.remove(*field);
        }
    }
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let (mut status, mut up_headers, mut payload, vm_id, account_id, attempts) =
        match execute_codex_account_op_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op: "search",
                protocol: "openai.search",
                model: &model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: Vec::new(),
                action_deadline,
            },
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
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
            protocol: "openai.search",
            via: "codex-search",
            req_model: &model,
            up_model: &model,
            vm_id: Some(&vm_id),
            account_id: Some(&account_id),
            status: status.as_u16(),
            attempt_count: attempts as i32,
            duration_ms: started_at.elapsed().as_millis() as i64,
            usage_json: None,
            is_images: false,
            inbound_val: Some(&body),
            outbound_val: Some(&outbound),
            response_val: Some(&payload),
            response_headers: Some(&up_headers),
            error_code: err_code,
            error_message: err_msg,
        },
    )
    .await;

    let mut resp = (status, Json(payload)).into_response();
    if let Some(ra) = parse_retry_after_header(&up_headers) {
        if let Ok(hv) = HeaderValue::from_str(&ra.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
    }
    resp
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

    let routing = dp.fleet_store.routing();
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);

    let outcome = execute_images_authorized(
        dp,
        &routing,
        &eff_cfg,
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
        false,
        proto,
    )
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
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = crate::proxy::resolve_request_id(req.headers());
    let resp = handle_images_inner(state, dp, kind, req_id.clone(), req, inflight).await;
    crate::proxy::stamp_dataplane_response(
        resp,
        Some(WireProtocol::OpenAiResponses),
        req_id.as_str(),
    )
    .await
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
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let eff_deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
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

    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let is_gemini_image_model = !raw_model.is_empty() && is_gemini_routed_image_model(&raw_model);

    // Preserve Node fallback when the target images backend platform is disabled (`KIN_RUST_DATAPLANE_PLATFORMS`),
    // BEFORE `authenticate_and_check_quota` / `check_and_incr_rpm` so falling back to Node never double-counts RPM.
    if !state.dataplane_platforms.gemini || !state.dataplane_platforms.codex {
        let mut is_gemini_image_key_peek = false;
        if !is_gemini_image_model {
            if let Some(raw_tok) = extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri))
            {
                match tokio::time::timeout_at(
                    action_deadline,
                    dp.auth_store.authenticate_api_key(&raw_tok),
                )
                .await
                {
                    Ok(Ok(Some(rec))) => {
                        is_gemini_image_key_peek =
                            !rec.is_master_session() && rec.effective_group_type() == "gemini";
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return localized_error_response(
                            WireProtocol::OpenAiResponses,
                            504,
                            "gateway_timeout",
                            format!("Images pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
                        );
                    }
                }
            }
        }
        let wants_gemini_images = is_gemini_image_key_peek || is_gemini_image_model;
        if (wants_gemini_images && !state.dataplane_platforms.gemini)
            || (!wants_gemini_images && !state.dataplane_platforms.codex)
        {
            let rebuilt = Request::from_parts(parts, Body::from(plain_bytes));
            return crate::proxy::mark_node_proxied(
                proxy_http_streaming(state, rebuilt, inflight).await,
            );
        }
    }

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
    match execute_images_authorized(
        dp,
        &routing,
        &eff_cfg,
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
        true,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        ImagesAuthorizedOutcome::DirectResponse(resp) => resp,
        ImagesAuthorizedOutcome::Json {
            status,
            headers: up_headers,
            payload,
        } => {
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

#[expect(
    clippy::too_many_arguments,
    reason = "Unified images execution shares auth, routing, failover, billing, and quota headers"
)]
async fn execute_images_authorized(
    dp: &GatewayDataPlane,
    routing: &gateway_store::RoutingSnapshot,
    eff_cfg: &gateway_upstream::FailoverConfig,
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
    allow_upstream_sse_passthrough: bool,
    error_proto: WireProtocol,
) -> ImagesAuthorizedOutcome {
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let is_gemini_image_model = !raw_model.is_empty() && is_gemini_routed_image_model(&raw_model);
    let group_type = api_key.effective_group_type();
    let is_gemini_image_key = !api_key.is_master_session() && group_type == "gemini";
    let wants_gemini_images = is_gemini_image_key || is_gemini_image_model;
    let mut conc = Some(conc_permit);

    if !api_key.is_master_session()
        && !api_key.allowed_models.is_empty()
        && (raw_model.is_empty() || !is_model_allowed_by_key(&api_key.allowed_models, &raw_model))
    {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("此密钥不允许调用模型 {raw_model}"),
        ));
    }

    if is_gemini_image_key && !raw_model.is_empty() && !is_gemini_image_model {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "model_not_allowed",
            format!("Gemini API key cannot access non-Gemini image model '{raw_model}'."),
        ));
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

    let snap = dp.engine.config_snapshot();

    if wants_gemini_images {
        let has_explicit_pool = !api_key.is_master_session()
            && (header_trimmed(&parts.headers, "x-vm2api-pool").is_some()
                || api_key.has_pool_binding());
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

        let effective_model = canonicalize_gemini_image_model(&raw_model);
        let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
            dp,
            &api_key,
            &parts.headers,
            &req_id,
            "openai.images",
            &effective_model,
            "__virtual_gemini__",
            &body,
            action_deadline,
        )
        .await
        {
            Ok(v) => v,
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
        let fb_timeout = Duration::from_millis(fb_ms.max(1));
        let idle_timeout = Duration::from_millis(idle_ms.max(1));
        let max_switches = eff_cfg.resolve_gemini_max_switches(&routing.raw);
        let max_attempts = max_switches
            .saturating_add(1)
            .min(eff_cfg.max_total_attempts.max(1))
            .min(eff_cfg.effective_account_cap())
            .clamp(1, 16);

        let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
        let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
            std::collections::HashMap::new();
        let mut queue_recovered = false;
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

        for attempt_idx in 1..=max_attempts {
            let attempt_rem =
                action_deadline.saturating_duration_since(tokio::time::Instant::now());
            let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
            let req_acq = build_action_acquire_request(
                dp,
                &api_key,
                &parts.headers,
                ActionAcquireSpec {
                    request_id: req_id.clone(),
                    attempt_no: attempt_idx as u32,
                    model_family: ModelFamily::Gemini,
                    protocol: "openai.images",
                    model: &effective_model,
                    default_pool: "__virtual_gemini__",
                    jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                    exclude_nodes: hard_exclude_nodes.clone(),
                    transient_tried_nodes: transient_tried_nodes.clone(),
                    force_no_queue: queue_recovered,
                    session_id_override: None,
                    max_wait_ms: Some(attempt_rem_ms),
                },
            );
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
                let fail = action_failure_report(
                    st_code,
                    fail_code.as_deref(),
                    fail_msg.as_deref(),
                    ra,
                    prev_exit_id,
                    prev_qh,
                );
                if attempt_rem_ms == 0 {
                    prev_guard.release_failure(scheduler_proto::ReleaseOutcome::Error, fail, None);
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
                        active_lease = Some(LeaseGuard::with_node(
                            Arc::clone(&dp.engine),
                            acq.lease_id.clone(),
                            acq.selected_node.node_key.clone(),
                        ));
                        acq
                    }
                    Err(sched_err) => {
                        return ImagesAuthorizedOutcome::DirectResponse(
                            schedule_error_to_response(sched_err),
                        );
                    }
                }
            };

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
                    let qh = if !resp.status.is_success() {
                        let _ = gateway_upstream::quota_headers::apply_upstream_response_telemetry(
                            &dp.engine,
                            node.node_key.clone(),
                            resp.status,
                            &resp.headers,
                            Some(&raw_text),
                        );
                        gateway_upstream::quota_headers::to_scheduler_quota_headers_with_context(
                            &resp.headers,
                            Some(&raw_text),
                            dp.engine.now_ms(),
                        )
                    } else {
                        None
                    };
                    let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
                        json!({
                            "error": {
                                "type": if resp.status.is_server_error() { "server_error" } else { "invalid_request_error" },
                                "code": "gemini_inference_failed",
                                "message": raw_text.chars().take(300).collect::<String>(),
                            }
                        })
                    });
                    let can_failover = is_failoverable_gemini_image_response(
                        resp.status,
                        &resp.headers,
                        &raw_text,
                    );
                    if !can_failover || attempt_idx == max_attempts {
                        if let Some(guard) = active_lease.take() {
                            if resp.status.is_success()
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
                Err(e) => {
                    let is_to = e.is_timeout();
                    let st = if is_to { 504 } else { 502 };
                    if attempt_idx == max_attempts {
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
        status = desensitize_action_terminal_outcome(
            status,
            &mut up_headers,
            &mut payload,
            panel_diagnostics,
        );
        let usage_val = payload.get("usage").filter(|v| v.is_object()).cloned();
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
                req_model: &effective_model,
                up_model: &effective_model,
                vm_id: Some(&vm_id),
                account_id: Some(&acct_id),
                status: status.as_u16(),
                attempt_count: attempts_done as i32,
                duration_ms: started_at.elapsed().as_millis() as i64,
                usage_json: usage_val.as_ref(),
                is_images: true,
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
    if !matches!(group_type, "all" | "openai") {
        return ImagesAuthorizedOutcome::DirectResponse(localized_error_response(
            error_proto,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        ));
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

    // Exclude Free-plan GPT slots globally (`handle-codex.mjs:2655-2672`).
    let mut free_excluded_nodes: Vec<NodeKey> = Vec::new();
    let mut free_excluded_count = 0usize;
    let mut usable_count = 0usize;
    let (owner_id_opt, owner_strict) = api_key.resolve_scheduler_owner_scope(false);
    let requested_pool_hdr = header_trimmed(&parts.headers, "x-vm2api-pool");
    let effective_pool_id = api_key
        .resolve_requested_pool_id(requested_pool_hdr.as_deref())
        .unwrap_or_else(|| CompactString::const_new("__virtual_codex__"));
    let pool_cfg = snap.raw.pools.iter().find(|p| p.id == effective_pool_id);
    let has_fallback_pool = pool_cfg.is_some_and(|p| p.fallback_pool_id.is_some());

    for node in snap
        .raw
        .nodes
        .iter()
        .filter(|n| n.enabled && n.node_type == NodeType::CodexVm)
    {
        if let Some(ref owner) = owner_id_opt {
            let mismatch = match node.owner_id.as_deref().filter(|s| !s.is_empty()) {
                Some(no) => no != owner.as_str(),
                None => owner.as_str() != "__platform__" && owner_strict,
            };
            if mismatch {
                continue;
            }
        }
        let in_scope = api_key.allowed_vms.is_empty()
            || api_key.allowed_vms.iter().any(|id| id == node.node_id);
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

    let (jev_downgrade_pool_id, _) = match run_action_pre_dispatch_with_deadline(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.images",
        &raw_model,
        "__virtual_codex__",
        &body,
        action_deadline,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
    };

    let mut outbound = body.clone();
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
        };
    let op = if kind == "edits" {
        "images_edit"
    } else {
        "images_generate"
    };
    let wants_stream = allow_upstream_sse_passthrough
        && outbound.get("stream").and_then(Value::as_bool) == Some(true);
    if wants_stream {
        let start = match execute_codex_account_op_stream_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op,
                protocol: "openai.images",
                model: &raw_model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: free_excluded_nodes,
                action_deadline,
            },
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
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

        let dp_bg = dp.clone();
        let api_key_bg = api_key.clone();
        let req_headers_bg = parts.headers.clone();
        let up_headers_bg = up_headers.clone();
        let req_path_bg = parts.uri.path().to_owned();
        let req_id_bg = req_id.clone();
        let raw_model_bg = raw_model.clone();
        let inbound_bg = body.clone();
        let outbound_bg = outbound.clone();
        let mut conc_bg = conc.take();

        tokio::spawn(async move {
            let mut line_buf: Vec<u8> = Vec::new();
            let mut captured_usage: Option<Value> = None;
            let mut stream_had_error = false;
            let mut transport_err: Option<String> = None;

            loop {
                match up_body.next_chunk().await {
                    Some(Ok(chunk)) => {
                        line_buf.extend_from_slice(&chunk);
                        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
                            if let Ok(line_str) = std::str::from_utf8(&line_bytes) {
                                let trimmed = line_str.trim();
                                if let Some(data) = trimmed
                                    .strip_prefix("data:")
                                    .or_else(|| trimmed.strip_prefix("data: "))
                                {
                                    if let Some((u, has_err)) =
                                        extract_codex_image_stream_usage(data)
                                    {
                                        if let Some(u) = u {
                                            captured_usage = Some(u);
                                        }
                                        if has_err {
                                            stream_had_error = true;
                                        }
                                    }
                                }
                            }
                        }
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        if !line_buf.is_empty() {
                            if let Ok(line_str) = std::str::from_utf8(&line_buf) {
                                let trimmed = line_str.trim();
                                if let Some(data) = trimmed
                                    .strip_prefix("data:")
                                    .or_else(|| trimmed.strip_prefix("data: "))
                                {
                                    if let Some((u, has_err)) =
                                        extract_codex_image_stream_usage(data)
                                    {
                                        if let Some(u) = u {
                                            captured_usage = Some(u);
                                        }
                                        if has_err {
                                            stream_had_error = true;
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        transport_err = Some(e.to_string());
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        break;
                    }
                }
            }
            drop(tx);

            if let Some(guard) = lease_opt {
                if transport_err.is_none() && !stream_had_error {
                    guard.commit();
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
                    req_model: &raw_model_bg,
                    up_model: &raw_model_bg,
                    vm_id: Some(&vm_id),
                    account_id: Some(&account_id),
                    status: status.as_u16(),
                    attempt_count: attempts as i32,
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    usage_json: captured_usage.as_ref(),
                    is_images: true,
                    inbound_val: Some(&inbound_bg),
                    outbound_val: Some(&outbound_bg),
                    response_val: None,
                    response_headers: Some(&up_headers_bg),
                    error_code: transport_err
                        .as_ref()
                        .map(|_| "upstream_transport".to_owned()),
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
    }

    let (mut status, mut up_headers, mut payload, vm_id, account_id, attempts) =
        match execute_codex_account_op_with_failover(
            dp,
            &api_key,
            &parts.headers,
            CodexAccountOpSpec {
                request_id: &req_id,
                op,
                protocol: "openai.images",
                model: &raw_model,
                outbound_body: &outbound,
                jev_downgrade_pool_id,
                exclude_nodes: free_excluded_nodes,
                action_deadline,
            },
        )
        .await
        {
            Ok(v) => v,
            Err(resp) => return ImagesAuthorizedOutcome::DirectResponse(resp),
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
    let usage_val = payload.get("usage").filter(|v| v.is_object()).cloned();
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
            via: "codex-images",
            req_model: &raw_model,
            up_model: &raw_model,
            vm_id: Some(&vm_id),
            account_id: Some(&account_id),
            status: status.as_u16(),
            attempt_count: attempts as i32,
            duration_ms: started_at.elapsed().as_millis() as i64,
            usage_json: usage_val.as_ref(),
            is_images: true,
            inbound_val: Some(&body),
            outbound_val: Some(&outbound),
            response_val: Some(&payload),
            response_headers: Some(&up_headers),
            error_code: err_code,
            error_message: err_msg,
        },
    )
    .await;

    ImagesAuthorizedOutcome::Json {
        status,
        headers: up_headers,
        payload,
    }
}

#[cfg(test)]
mod tests;
