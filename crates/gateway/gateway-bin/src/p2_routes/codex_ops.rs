//! Codex account-op retry chains (unary JSON and SSE stream, kept independent) and `POST /v1/alpha/search`.

use super::{
    ActionAcquireSpec, ActionBillingLogSpec, ActionRisk, MAX_ACTION_RESPONSE_BYTES, QueueBudget,
    acquire_action_conc_and_recheck_quota, action_failure_report, action_timeouts_for_codex,
    build_action_acquire_request, build_sanitized_codex_op_headers, classify_action_failed_node,
    codex_account_ref, codex_billing_account_id, codex_workspace_privacy_enabled,
    desensitize_action_terminal_outcome, forward_codex_image_quota_headers, header_trimmed,
    is_failoverable_action_status, parse_json_object_or_400, parse_retry_after_header,
    payload_image_count, prepare_redacted_action_body, read_decompressed_request_parts,
    record_action_billing_and_log, resolve_codex_env_generation, schedule_error_to_response,
};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, authenticate_and_gate_quota_bounded,
    is_model_allowed_by_key, localized_error_response, rendered_to_axum_response,
    rollback_rpm_bounded,
};
use axum::Json;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_sanitize::redactor::NativeRedactor;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord};
use gateway_upstream::{CodexFileOwnership, GatewayError, LeaseGuard, extract_referenced_file_ids};
use scheduler_proto::{ErrorClass, ModelFamily, NodeKey};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CODEX_SEARCH_DROP_FIELDS: &[&str] = &["prompt_cache_key", "prompt_cache_retention", "store"];

pub(super) struct CodexAccountOpSpec<'a> {
    pub(super) request_id: &'a CompactString,
    pub(super) op: &'static str,
    pub(super) protocol: &'static str,
    pub(super) model: &'a str,
    pub(super) outbound_body: &'a Value,
    pub(super) exclude_nodes: Vec<NodeKey>,
    pub(super) action_deadline: tokio::time::Instant,
}

/// Finds the account holding the files `body` references and narrows `exclude` to it.
async fn pin_referenced_files(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    body: &Value,
    exclude: &mut Vec<NodeKey>,
) -> Result<Option<CodexFileOwnership>, Response> {
    let owner = dp
        .failover
        .codex_file_registry()
        .resolve_owner(
            &extract_referenced_file_ids(body),
            api_key.id.as_str(),
            false,
        )
        .await
        .map_err(blocked_response)?;
    if let Some(owner) = &owner {
        let nodes = dp.engine.config_snapshot();
        exclude.extend(
            nodes
                .raw
                .nodes
                .iter()
                .filter(|node| node.node_key != owner.node_key)
                .map(|node| node.node_key.clone()),
        );
    }
    Ok(owner)
}

fn blocked_response(err: GatewayError) -> Response {
    let status = err.http_status();
    let (code, message) = match err {
        GatewayError::Blocked { code, message, .. } => (code, message),
        other => ("upstream_transport".into(), other.to_string()),
    };
    rendered_to_axum_response(write_error_as(
        WireProtocol::OpenAiResponses,
        &CanonicalStreamError {
            code,
            message,
            status,
            retryable: status == 503,
            is_context_length_exceeded: false,
        },
    ))
}

pub(super) async fn execute_codex_account_op_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
    risk: &mut ActionRisk<'_>,
) -> Result<(StatusCode, HeaderMap, Value, String, String, u32), Response> {
    if !crate::proxy::authorize_key_operation(api_key, crate::proxy::KeyOperation::Other) {
        return Err(crate::proxy::image_forbidden());
    }
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (mut fb_timeout, mut idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    if protocol == "openai.images" {
        fb_timeout = gateway_upstream::effective_image_timeout(fb_timeout);
        idle_timeout = gateway_upstream::effective_image_timeout(idle_timeout);
    }
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let file = pin_referenced_files(dp, api_key, outbound_body, &mut hard_exclude_nodes).await?;
    // Only the account holding the files can serve them.
    let max_attempts = if file.is_some() { 1 } else { max_attempts };
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut queue = QueueBudget::new(protocol);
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

    let mut attempt_idx = 0;
    while attempt_idx < max_attempts {
        attempt_idx += 1;
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                image_route: None,
                request_id: risk.scheduler_request_id(),
                codex_body: Some(outbound_body),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: risk.downgrade_pool_id(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered || queue.spent(),
                session_id_override: session_override.clone(),
                max_wait_ms: Some(queue.wait_ms(attempt_rem_ms)),
            },
        )
        .map_err(IntoResponse::into_response)?;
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
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };
        queue.charge(queued);

        if !risk
            .review(dp, &acquired, &mut active_lease, action_deadline)
            .await?
        {
            // The reviewed account was never used: the reselection is this attempt.
            attempt_idx -= 1;
            continue;
        }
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
            codex_workspace_privacy_enabled(dp),
            &vm_id,
            CodexKeyScope::from_routing(&dp.fleet_store.routing().raw, api_key.id.as_str()),
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let billing_acct = codex_billing_account_id(&vm);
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
                file.as_ref(),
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
                    let quota = dp.failover.apply_codex_response(
                        node.node_key.clone(),
                        &vm_id,
                        &node.codex_grant,
                        resp.status,
                        &resp.headers,
                        body_opt,
                    );
                    let qh = if !resp.status.is_success() {
                        quota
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
                            dp.failover
                                .refresh_codex_per_slot_if_eligible(&vm, &node.codex_grant),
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
                                grant,
                                observed_at_ms,
                            }) => {
                                tracing::warn!(
                                    request_id = %request_id,
                                    vm_id = %vm_id,
                                    op = %op,
                                    reason = %reason,
                                    "codex ops per-slot 401 refresh grant dead; marking slot unschedulable"
                                );
                                if gateway_upstream::FailoverRunner::report_codex_revocation(
                                    &dp.engine,
                                    node.node_key.clone(),
                                    &grant,
                                    observed_at_ms,
                                    reason.clone(),
                                ) {
                                    codex_refresh_grant_dead_reason = Some(reason);
                                }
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
                            if protocol == "openai.images" {
                                if resp.status.is_success() {
                                    guard.commit_images(payload_image_count(&parsed));
                                } else {
                                    // Non-failoverable 4xx (e.g. prompt policy 400) proves the
                                    // slot is healthy without generating any images.
                                    guard.commit_images(0);
                                }
                            } else {
                                guard.commit();
                            }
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
                        billing_acct,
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
                last_outcome = Some((resp.status, resp.headers, parsed, vm_id, billing_acct, qh));
            }
            Err(e) if e.is_blocked() => {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("file_unavailable".into()));
                }
                return Err(blocked_response(e));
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
                    billing_acct,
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

/// Both image stream outcomes share the grant captured by acquisition. A success
/// hands the body to the caller immediately, so only its opening headers are sampled.
pub(crate) fn observe_image_response(
    engine: &scheduler_core::SchedulerEngine,
    hook: Option<&gateway_upstream::CodexRuntimePersistHook>,
    key: scheduler_proto::NodeKey,
    selected: (&str, &scheduler_proto::CodexGrant),
    status: http::StatusCode,
    headers: &http::HeaderMap,
    body: Option<&str>,
) -> Option<scheduler_proto::QuotaHeaders> {
    gateway_upstream::FailoverRunner::apply_codex_response_on(
        engine, hook, key, selected, status, headers, body,
    )
}

pub(super) struct CodexImageStreamStart {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: gateway_upstream::CodexBodyStream,
    pub(super) lease: Option<LeaseGuard>,
    pub(super) vm_id: String,
    pub(super) account_id: String,
    pub(super) attempts: u32,
}

pub(super) async fn execute_codex_account_op_stream_with_failover(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    headers: &HeaderMap,
    spec: CodexAccountOpSpec<'_>,
    risk: &mut ActionRisk<'_>,
) -> Result<CodexImageStreamStart, Response> {
    if !crate::proxy::authorize_key_operation(api_key, crate::proxy::KeyOperation::Other) {
        return Err(crate::proxy::image_forbidden());
    }
    let CodexAccountOpSpec {
        request_id,
        op,
        protocol,
        model,
        outbound_body,
        exclude_nodes,
        action_deadline,
    } = spec;
    let (mut fb_timeout, mut idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    if protocol == "openai.images" {
        fb_timeout = gateway_upstream::effective_image_timeout(fb_timeout);
        idle_timeout = gateway_upstream::effective_image_timeout(idle_timeout);
    }
    let session_override = header_trimmed(headers, "x-codex-image-turn-id")
        .map(|tid| gateway_proto::uuid_from_seed(&format!("codex-image-turn:{tid}")))
        .or_else(|| header_trimmed(headers, "x-session-id").map(CompactString::from));

    let mut hard_exclude_nodes = exclude_nodes;
    let file = pin_referenced_files(dp, api_key, outbound_body, &mut hard_exclude_nodes).await?;
    // Only the account holding the files can serve them.
    let max_attempts = if file.is_some() { 1 } else { max_attempts };
    let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
    let mut node_attempt_counts: std::collections::HashMap<NodeKey, usize> =
        std::collections::HashMap::new();
    let mut queue_recovered = false;
    let mut queue = QueueBudget::new(protocol);
    let mut active_lease: Option<LeaseGuard> = None;
    let mut last_err_resp: Option<Response> = None;
    let mut attempts_done: u32;

    let mut attempt_idx = 0;
    while attempt_idx < max_attempts {
        attempt_idx += 1;
        let attempt_rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_rem_ms = attempt_rem.as_millis().min(u64::MAX as u128) as u64;
        let req_acq = build_action_acquire_request(
            dp,
            api_key,
            headers,
            ActionAcquireSpec {
                image_route: None,
                request_id: risk.scheduler_request_id(),
                codex_body: Some(outbound_body),
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol,
                model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: risk.downgrade_pool_id(),
                exclude_nodes: hard_exclude_nodes.clone(),
                transient_tried_nodes: transient_tried_nodes.clone(),
                force_no_queue: queue_recovered || queue.spent(),
                session_id_override: session_override.clone(),
                max_wait_ms: Some(queue.wait_ms(attempt_rem_ms)),
            },
        )
        .map_err(IntoResponse::into_response)?;
        let queued = tokio::time::Instant::now();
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
                Err(sched_err) => return Err(schedule_error_to_response(sched_err)),
            }
        };
        queue.charge(queued);

        if !risk
            .review(dp, &acquired, &mut active_lease, action_deadline)
            .await?
        {
            // The reviewed account was never used: the reselection is this attempt.
            attempt_idx -= 1;
            continue;
        }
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
            codex_workspace_privacy_enabled(dp),
            &vm_id,
            CodexKeyScope::from_routing(&dp.fleet_store.routing().raw, api_key.id.as_str()),
        );
        let acct_ref = codex_account_ref(&vm).to_owned();
        let billing_acct = codex_billing_account_id(&vm);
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
            file.as_ref(),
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
                let observe = |body| {
                    observe_image_response(
                        &dp.engine,
                        dp.failover.codex_runtime_persist_hook(),
                        node.node_key.clone(),
                        (&vm_id, &node.codex_grant),
                        resp.status,
                        &resp.headers,
                        body,
                    )
                };
                if resp.status.is_success() {
                    observe(None);
                    return Ok(CodexImageStreamStart {
                        status: resp.status,
                        headers: resp.headers,
                        body: resp.body,
                        lease: active_lease.take(),
                        vm_id,
                        account_id: billing_acct,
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
                let qh = observe(Some(&raw_text));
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
            Err(e) if e.is_blocked() => {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_aborted(Some("file_unavailable".into()));
                }
                return Err(blocked_response(e));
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
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let ingress = crate::proxy::IngressIdentity::new(req.headers_mut());
    let resp = handle_alpha_search_inner(state, dp, ingress.id.clone(), req, inflight).await;
    ingress.finish(resp, WireProtocol::OpenAiResponses).await
}

async fn handle_alpha_search_inner(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = Instant::now();
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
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
                format!("Codex search pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
            );
        }
    };
    let mut conc = Some(conc_permit);

    let group_type = api_key.effective_group_type();
    let requested_pool_hdr = header_trimmed(&parts.headers, "x-vm2api-pool");
    let has_pool_binding = api_key
        .resolve_requested_pool_id(requested_pool_hdr.as_deref())
        .is_some()
        || api_key.has_pool_binding();
    if !api_key.is_master_session() && !has_pool_binding && !matches!(group_type, "all" | "openai")
    {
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

    let mut risk = match ActionRisk::admit(
        dp,
        &api_key,
        &parts.headers,
        &req_id,
        "openai.search",
        &model,
        "__virtual_codex__",
        ModelFamily::Openai,
        &body,
    ) {
        Ok(risk) => risk,
        Err(resp) => return resp,
    };

    let mut outbound = body.clone();
    if let Some(obj) = outbound.as_object_mut() {
        for field in CODEX_SEARCH_DROP_FIELDS {
            obj.remove(*field);
        }
    }
    if let Some(scope) = CodexKeyScope::from_routing(&routing.raw, api_key.id.as_str()) {
        scope.body(&mut outbound);
        // The search `id` is the conversation it belongs to.
        if let Some(Value::String(id)) = outbound.get_mut("id")
            && !id.trim().is_empty()
        {
            *id = scope.id(id);
        }
    }
    let (redaction_enabled, id_map) =
        match prepare_redacted_action_body(&routing.raw, &mut outbound) {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let dp = &match dp
        .for_billable_dispatch(
            &api_key,
            &req_id,
            WireProtocol::OpenAiResponses,
            action_deadline,
        )
        .await
    {
        Ok(scoped) => scoped,
        Err(resp) => {
            if let Some(reservation) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    &api_key.id,
                    reservation,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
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
                exclude_nodes: Vec::new(),
                action_deadline,
            },
            &mut risk,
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
            codex_images: None,
            media: None,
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
