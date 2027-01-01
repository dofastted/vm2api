//! Post-commit streaming background task runners (`run_raw_sse_stream_task` and `run_decoded_stream_task`).
//!
//! Extracted verbatim from `execute_unified_inner`'s two post-commit `tokio::spawn(async move { ... })`
//! closures. Preserves exact move/Drop ordering, lease heartbeats, client-disconnect cancellation,
//! refusal memory, continuation persistence, and usage/billing accounting.

use super::{
    AnyUpstreamDecoder, Arc, AttemptDiagnostics, AttemptIdMap, BTreeMap, BTreeSet, Bytes,
    CancelledUsageBilling, CanonicalStreamError, ClientOutputLimiter, ClientStreamEncoder,
    CodexReceipt, CommittedCancelAttempt, CompactString, CragUdsClient, DebugOutboundCapture,
    DebugResponseCapture, ErrorClass, ExtraBillingUsage, FailureReport, FlatItem,
    FlatResultCollector, FlatStreamEvent, FlatToolDef, FlatUsage, GeminiConversationLineageStore,
    GeminiLineageInflightGuard, GeminiSessionAcp, GeminiSessionPresetStore,
    GeminiToolContinuationEntry, GeminiToolContinuationStore, GeminiTurnLogAction,
    GenericStreamMaskState, HeaderMap, InboundEndpointKind, Instant, KeepaliveTarget, LeaseGuard,
    LogSink, NonResumableToolContinuationStore, PersonaHideConfig, PersonaResponseMaskConfig,
    PreviousResponseStore, PriceCatalog, ProtoCacheTtl, QuotaHeaders, RawAttemptTelemetry,
    ReleaseOutcome, ResolvedRequestLog, SchedulerEngine, SidebandObservabilitySink, SseMode,
    SseRedactionRestorer, SseStreamProcessor, StreamKeepalive, StreamOutcome, SystemDirective,
    TargetChannel, ToolContinuationRecord, UnifiedInflightGuard, UnifiedRawStream,
    UnifiedRequestContext, UnifiedUsageLogMeta, Utf8SseFrameDecoder, Value, VmRuntimeRecord,
    WireProtocol, advisor_usage_from_iterations_json, append_collected_blocks_to_items,
    apply_persona_hide_to_flat_usage, classify_upstream_400_error, clear_gemini_continuation_ids,
    collect_response_custom_call_ids, collect_response_namespaced_tools,
    commit_gemini_tool_continuation, committed_stream_log_outcome, encode_stream_events,
    enqueue_client_cancelled_usage_log, evaluate_gemini_tool_continuation, flush_stream_tail,
    is_valid_gemini_conversation_id, json, mpsc, observe_stream_events_for_log,
    prepare_stream_terminal_frame, quota_reads, record_session_last_message_id,
    record_usage_and_billing_standalone, refusal_recovery_grace, session_id_for_log,
    stop_reason_denies_tool_continuation, target_channel_via, tool_continuation_session_scope,
    valid_utf8_prefix_len,
};

fn restore_claude_client_tool_use_id(id_map: &AttemptIdMap, raw: &str) -> String {
    let from_table = id_map.to_client_tool_id(raw);
    if from_table != raw {
        return from_table.to_owned();
    }
    if id_map.to_upstream_tool_id(raw) != raw {
        return raw.to_owned();
    }
    if let Some(seed) = id_map.tool_id_seed() {
        let unmapped = gateway_proto::tool_id::unmap_tool_use_id_from_account(seed, raw);
        if unmapped != raw {
            return unmapped;
        }
    }
    raw.to_owned()
}

fn collect_claude_stream_tool_use_ids(
    target_channel: TargetChannel,
    events: &[FlatStreamEvent],
    id_map: &AttemptIdMap,
    out: &mut Vec<String>,
    open_tool_indices: &mut BTreeSet<u32>,
) {
    if !matches!(
        target_channel,
        TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(WireProtocol::Anthropic)
    ) {
        return;
    }
    for ev in events {
        match ev {
            FlatStreamEvent::ToolCallStart { index, call_id, .. } => {
                open_tool_indices.insert(*index);
                if out.len() >= 64 {
                    continue;
                }
                let restored = restore_claude_client_tool_use_id(id_map, call_id);
                let client_id = restored.trim();
                if !client_id.is_empty() && !out.iter().any(|seen| seen == client_id) {
                    out.push(client_id.to_owned());
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                open_tool_indices.remove(index);
            }
            _ => {}
        }
    }
}

fn mark_gemini_stream_conv_conflicted(
    record_gemini_lineage: bool,
    gemini_lineage_store: &GeminiConversationLineageStore,
    account_id: &str,
    base_conv_id: Option<&str>,
    active_conv_id: Option<&str>,
) {
    if !record_gemini_lineage {
        return;
    }
    if let (Some(base_cid), Some(active_cid)) = (
        base_conv_id,
        active_conv_id.filter(|s| is_valid_gemini_conversation_id(s)),
    ) {
        gemini_lineage_store.mark_conv_conflicted(account_id, base_cid, active_cid);
    }
}

/// The retryable error an OpenAI client gets when the upstream is cut off after the HTTP 200.
///
/// Codex CLI reconnects on `response.failed` with either code. Anthropic and Gemini clients get
/// `None`, a plain EOF: Claude Code retries a dropped stream by itself, but an `error` event makes
/// it fall back to a non-streaming request, or fail the turn when that fallback is off.
fn truncated_stream_error(
    endpoint: &InboundEndpointKind,
    transport: Option<crate::error::UpstreamTransportKind>,
) -> Option<CanonicalStreamError> {
    if !matches!(
        endpoint.wire_protocol(),
        WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
    ) {
        return None;
    }
    let timed_out = transport.is_some_and(|kind| kind.as_error_class() == ErrorClass::Timeout);
    let (code, status, message) = if timed_out {
        (
            "stream_timeout",
            504,
            "Upstream stream timed out mid-response; please retry",
        )
    } else {
        (
            "server_error",
            502,
            "Upstream stream was interrupted mid-response; please retry",
        )
    };
    Some(CanonicalStreamError {
        code: CompactString::const_new(code),
        message: message.to_owned(),
        status,
        retryable: true,
        is_context_length_exceeded: false,
    })
}

pub(super) struct RawSseStreamTaskArgs {
    pub(super) history: Option<crate::tool_history::Pending>,
    pub(super) stream_inflight: Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) inflight_guard: UnifiedInflightGuard,
    pub(super) log_engine: Arc<SchedulerEngine>,
    pub(super) log_sink: Arc<dyn LogSink>,
    pub(super) observability: Option<Arc<dyn SidebandObservabilitySink>>,
    pub(super) ctx_clone: UnifiedRequestContext,
    pub(super) req_model_str: String,
    pub(super) up_model_str: String,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) started_at: Instant,
    pub(super) raw_logged_vm_id: String,
    pub(super) acct_id_str: String,
    pub(super) raw_logged_usage_account_id: String,
    pub(super) target_channel: TargetChannel,
    pub(super) attempt_count_val: i32,
    pub(super) attempt_no_val: i32,
    pub(super) attempt_started_ms_val: u64,
    pub(super) queue_wait_ms_val: Option<i64>,
    pub(super) scheduling_ms_val: Option<i64>,
    pub(super) raw_first_byte_ms: i64,
    pub(super) raw_hop_first_byte_ms: i64,
    pub(super) client_session_clone: Option<String>,
    pub(super) scheduler_session_clone: Option<String>,
    pub(super) outbound_session_clone: Option<String>,
    pub(super) reasoning_effort_clone: Option<String>,
    pub(super) device_id_clone: Option<String>,
    pub(super) attempt_has_tools: bool,
    pub(super) pre_commit_verified_outcome: Option<StreamOutcome>,
    pub(super) processor_opt: Option<SseStreamProcessor>,
    pub(super) pre_commit_remainder: Option<Bytes>,
    pub(super) committed_first_byte: bool,
    pub(super) raw_keepalive_interval_ms: u64,
    pub(super) lease_heartbeat_guard: Option<super::ActiveLeaseHeartbeatGuard>,
    pub(super) up_stream: UnifiedRawStream,
    pub(super) tx_watch: mpsc::Sender<Bytes>,
    pub(super) lease_guard: LeaseGuard,
    pub(super) keepalive_protocol: &'static str,
    pub(super) keepalive_ua: String,
    pub(super) telemetry: RawAttemptTelemetry,
    pub(super) stream_diagnostics: AttemptDiagnostics,
    pub(super) delivery_mode: SseMode,
    pub(super) quota_hdrs: Option<QuotaHeaders>,
    pub(super) pending_read: Option<quota_reads::PendingRead>,
    pub(super) pending_context_baseline: Option<crate::context_limit::PendingContextBaseline>,
    pub(super) raw_persona_hide: Option<PersonaHideConfig>,
    pub(super) guard_400: Option<super::refusal::Upstream400Guard>,
    pub(super) pre_dispatch_gate: Arc<dyn gateway_risk::PreDispatchGate>,
    pub(super) inbound_proto: WireProtocol,
    pub(super) risk_platform: Option<&'static str>,
    pub(super) inbound_json: Option<Arc<Value>>,
    pub(super) resume_session_key_clone: Option<String>,
    pub(super) slot_id_str: String,
    pub(super) outbound_epoch_str: String,
    pub(super) req_service_tier_clone: Option<String>,
    pub(super) service_tier_policy: gateway_ir::PoolServiceTierPolicy,
    pub(super) outbound_service_tier: Option<String>,
    pub(super) service_tier_trace: Option<super::billing_and_logging::ServiceTierTrace>,
    pub(super) raw_outbound_capture: Option<DebugOutboundCapture>,
    pub(super) resp_headers_for_debug: HeaderMap,
    pub(super) auth_store: Arc<dyn gateway_store::AuthStore>,
    pub(super) price_catalog: Arc<PriceCatalog>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) effective_fast_mode: bool,
    pub(super) jev_state_clone: Option<String>,
    pub(super) intercept_clone: Option<String>,
    pub(super) codex_degraded_cell: Option<Arc<crate::codex_degraded::CodexDegradedCell>>,
    pub(super) non_resumable_tool_continuations: Arc<NonResumableToolContinuationStore>,
    pub(super) raw_id_map: AttemptIdMap,
}

// Construct both stream futures inside synchronous spawn helpers. In debug builds
// their temporaries otherwise occupy the dispatcher's poll frame even before commit.
pub(super) fn spawn_raw_sse_stream_task(args: RawSseStreamTaskArgs) {
    tokio::spawn(run_raw_sse_stream_task(args));
}

async fn run_raw_sse_stream_task(args: RawSseStreamTaskArgs) {
    let RawSseStreamTaskArgs {
        history,
        stream_inflight,
        inflight_guard,
        log_engine,
        log_sink,
        observability,
        ctx_clone,
        req_model_str,
        up_model_str,
        log_cfg,
        started_at,
        raw_logged_vm_id,
        acct_id_str,
        raw_logged_usage_account_id,
        target_channel,
        attempt_count_val,
        attempt_no_val,
        attempt_started_ms_val,
        queue_wait_ms_val,
        scheduling_ms_val,
        raw_first_byte_ms,
        raw_hop_first_byte_ms,
        client_session_clone,
        scheduler_session_clone,
        outbound_session_clone,
        reasoning_effort_clone,
        device_id_clone,
        attempt_has_tools,
        pre_commit_verified_outcome,
        mut processor_opt,
        pre_commit_remainder,
        committed_first_byte,
        raw_keepalive_interval_ms,
        lease_heartbeat_guard: _lease_heartbeat_guard,
        mut up_stream,
        tx_watch,
        lease_guard,
        keepalive_protocol,
        keepalive_ua,
        mut telemetry,
        mut stream_diagnostics,
        delivery_mode,
        quota_hdrs,
        pending_read,
        pending_context_baseline,
        raw_persona_hide,
        guard_400,
        pre_dispatch_gate,
        inbound_proto,
        risk_platform,
        inbound_json,
        resume_session_key_clone,
        slot_id_str,
        outbound_epoch_str,
        req_service_tier_clone,
        service_tier_policy,
        outbound_service_tier,
        service_tier_trace,
        mut raw_outbound_capture,
        resp_headers_for_debug,
        auth_store,
        price_catalog,
        effective_cache_ttl,
        effective_fast_mode,
        jev_state_clone,
        intercept_clone,
        codex_degraded_cell,
        non_resumable_tool_continuations,
        raw_id_map,
    } = args;
    let _stream_inflight = stream_inflight;
    let mut inflight_guard = inflight_guard;
    let emit_raw_cancelled =
        |stream_diagnostics: &AttemptDiagnostics, billing: Option<CancelledUsageBilling<'_>>| {
            enqueue_client_cancelled_usage_log(
                Some(log_engine.as_ref()),
                &log_sink,
                observability.as_ref(),
                &ctx_clone,
                &req_model_str,
                Some(up_model_str.as_str()),
                true,
                log_cfg,
                started_at,
                Some(raw_logged_vm_id.as_str()),
                Some(acct_id_str.as_str()),
                Some(raw_logged_usage_account_id.as_str()),
                Some(target_channel_via(target_channel)),
                attempt_count_val,
                Some(CommittedCancelAttempt {
                    attempt_no: attempt_no_val,
                    started_ms: attempt_started_ms_val,
                    diagnostics: stream_diagnostics,
                    queue_wait_ms: queue_wait_ms_val,
                    scheduling_ms: scheduling_ms_val,
                }),
                Some(raw_first_byte_ms),
                None,
                session_id_for_log(client_session_clone.as_deref()),
                session_id_for_log(scheduler_session_clone.as_deref()),
                session_id_for_log(outbound_session_clone.as_deref()),
                reasoning_effort_clone.clone(),
                session_id_for_log(device_id_clone.as_deref()),
                attempt_has_tools,
                billing,
            )
        };
    let guard_result = Arc::new(std::sync::OnceLock::new());
    if let (Some(processor), Some(guard)) = (&mut processor_opt, guard_400) {
        let result = Arc::clone(&guard_result);
        let ctx = ctx_clone.clone();
        processor.set_bad_request_mapper(move |error| async move {
            let block = guard.evaluate(&ctx, &error, None, None).await?;
            let client = block.client.clone();
            result.get_or_init(|| block);
            Some(client)
        });
    }
    let mut raw_finish_error_message: Option<String> = None;
    let mut transport_timed_out = false;
    let (outcome, truncated_resp_cap) = if let Some(done_outcome) = pre_commit_verified_outcome {
        (Some(done_outcome), None)
    } else {
        let mut processor = processor_opt
            .take()
            .expect("processor active for post_commit pump");
        let mut truncated = false;
        let mut protocol_error = match pre_commit_remainder {
            Some(chunk) => processor.push_chunk(&chunk).await.err(),
            None => None,
        };
        if committed_first_byte && protocol_error.is_none() {
            let mut keepalive = StreamKeepalive::new(raw_keepalive_interval_ms);
            loop {
                let chunk = keepalive
                    .wait_for_chunk(
                        up_stream.next_chunk(),
                        &tx_watch,
                        KeepaliveTarget::Raw(&mut processor, keepalive_protocol, &keepalive_ua),
                    )
                    .await;
                match chunk {
                    Err(()) => {
                        drop(up_stream);
                        telemetry.finish(&mut stream_diagnostics);
                        let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                        let cancel_eff_tier = telemetry
                            .observed_service_tier
                            .as_deref()
                            .or(req_service_tier_clone.as_deref());
                        if let Some((delta, staged)) = emit_raw_cancelled(
                            &stream_diagnostics,
                            Some(CancelledUsageBilling {
                                auth_store: &auth_store,
                                price_catalog: &price_catalog,
                                inbound_json: inbound_json.as_deref(),
                                target_channel,
                                observed_usage: Some(&telemetry.observed_usage),
                                extra_billing: Some(&telemetry.observed_extra_billing),
                                persona_hide: raw_persona_hide.as_ref(),
                                cache_ttl: effective_cache_ttl,
                                fast_mode: effective_fast_mode,
                                service_tier: cancel_eff_tier,
                                upstream_service_tier: telemetry.observed_service_tier.as_deref(),
                                service_tier_policy,
                                outbound_service_tier: outbound_service_tier.as_deref(),
                                service_tier_trace: service_tier_trace.as_ref(),
                            }),
                        ) {
                            let _ = auth_store
                                .record_billing_delta_with_stage(delta, staged)
                                .await;
                        }
                        return;
                    }
                    Ok(Some(Ok(chunk))) => {
                        telemetry.observe(&chunk, &mut stream_diagnostics);
                        if let Err(error) = keepalive.push_raw(&mut processor, &chunk).await {
                            protocol_error = Some(error);
                            break;
                        }
                    }
                    Ok(Some(Err(err))) => {
                        transport_timed_out = err.kind.as_error_class() == ErrorClass::Timeout;
                        // Keep truncated settlement on delivery. A closed downstream
                        // follows the existing protocol_error cancellation path.
                        match processor.flush_truncated_public_prefix().await {
                            Ok(()) => truncated = true,
                            Err(error) => protocol_error = Some(error),
                        }
                        break;
                    }
                    Ok(None) => break,
                }
            }
        }

        if truncated {
            telemetry.finish(&mut stream_diagnostics);
            (None, processor.take_captured_response())
        } else if let Some(error) = protocol_error {
            telemetry.finish(&mut stream_diagnostics);
            if matches!(error, gateway_proto::ProtoError::DownstreamClosed) {
                let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                let cancel_eff_tier = telemetry
                    .observed_service_tier
                    .as_deref()
                    .or(req_service_tier_clone.as_deref());
                if let Some((delta, staged)) = emit_raw_cancelled(
                    &stream_diagnostics,
                    Some(CancelledUsageBilling {
                        auth_store: &auth_store,
                        price_catalog: &price_catalog,
                        inbound_json: inbound_json.as_deref(),
                        target_channel,
                        observed_usage: Some(&telemetry.observed_usage),
                        extra_billing: Some(&telemetry.observed_extra_billing),
                        persona_hide: raw_persona_hide.as_ref(),
                        cache_ttl: effective_cache_ttl,
                        fast_mode: effective_fast_mode,
                        service_tier: cancel_eff_tier,
                        upstream_service_tier: telemetry.observed_service_tier.as_deref(),
                        service_tier_policy,
                        outbound_service_tier: outbound_service_tier.as_deref(),
                        service_tier_trace: service_tier_trace.as_ref(),
                    }),
                ) {
                    let _ = auth_store
                        .record_billing_delta_with_stage(delta, staged)
                        .await;
                }
                return;
            }
            raw_finish_error_message = Some(error.to_string());
            (None, processor.take_captured_response())
        } else {
            match processor.finish().await {
                Ok(outcome)
                    if delivery_mode == SseMode::Verified
                        && (!outcome.terminal_verified || outcome.error_class.is_some()) =>
                {
                    // Verified mode discarded its buffered frames. The
                    // HTTP response is already committed, so surface the
                    // failed verification as SSE and never bill that buffer.
                    if tx_watch.send(Bytes::from_static(
                        b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Upstream stream ended without verified completion\"}}\n\n",
                    )).await.is_err() {
                        let _ = lease_guard.release_aborted(Some(
                            "client_disconnected".into(),
                        ));
                        let _ = emit_raw_cancelled(&stream_diagnostics, None);
                        return;
                    }
                    let exit_id = lease_guard.exit_id().map(str::to_owned);
                    let _ = lease_guard.release_failure(
                        ReleaseOutcome::Error,
                        FailureReport {
                            http_status: 502,
                            error_class: outcome.error_class.unwrap_or(ErrorClass::Server5xx),
                            error_message: Some(
                                "Upstream stream ended without verified completion".to_owned(),
                            ),
                            quota_headers: quota_hdrs,
                            exit_id,
                            ..FailureReport::default()
                        },
                        None,
                    );
                    return;
                }
                Ok(outcome) => (Some(outcome), None),
                Err(gateway_proto::ProtoError::DownstreamClosed) => {
                    telemetry.finish(&mut stream_diagnostics);
                    let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                    let cancel_eff_tier = telemetry
                        .observed_service_tier
                        .as_deref()
                        .or(req_service_tier_clone.as_deref());
                    if let Some((delta, staged)) = emit_raw_cancelled(
                        &stream_diagnostics,
                        Some(CancelledUsageBilling {
                            auth_store: &auth_store,
                            price_catalog: &price_catalog,
                            inbound_json: inbound_json.as_deref(),
                            target_channel,
                            observed_usage: Some(&telemetry.observed_usage),
                            extra_billing: Some(&telemetry.observed_extra_billing),
                            persona_hide: raw_persona_hide.as_ref(),
                            cache_ttl: effective_cache_ttl,
                            fast_mode: effective_fast_mode,
                            service_tier: cancel_eff_tier,
                            upstream_service_tier: telemetry.observed_service_tier.as_deref(),
                            service_tier_policy,
                            outbound_service_tier: outbound_service_tier.as_deref(),
                            service_tier_trace: service_tier_trace.as_ref(),
                        }),
                    ) {
                        let _ = auth_store
                            .record_billing_delta_with_stage(delta, staged)
                            .await;
                    }
                    return;
                }
                Err(error) => {
                    telemetry.finish(&mut stream_diagnostics);
                    raw_finish_error_message = Some(error.to_string());
                    (None, None)
                }
            }
        }
    };
    let truncated = outcome.is_none();

    let (
        mut usage,
        saw_refusal,
        stream_err_class,
        stream_err_type,
        stream_err_message,
        observed_service_tier,
    ) = if let Some(ref out) = outcome {
        (
            FlatUsage {
                input_tokens: Some(out.usage.input_tokens),
                output_tokens: Some(out.usage.output_tokens),
                cache_read_input_tokens: Some(out.usage.cache_read_input_tokens),
                cache_creation_input_tokens: Some(out.usage.cache_creation_input_tokens),
                cache_creation_5m_tokens: out.cache_creation_5m_tokens,
                cache_creation_1h_tokens: out.cache_creation_1h_tokens,
                ..FlatUsage::default()
            },
            out.stop_reason
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("refusal")),
            out.error_class,
            out.error_type.as_deref().map(str::to_owned),
            out.error_message.clone(),
            out.service_tier.as_deref().map(str::to_owned),
        )
    } else {
        (
            telemetry.observed_usage,
            telemetry
                .observed_stop_reason
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("refusal")),
            None,
            None,
            None,
            telemetry.observed_service_tier.clone(),
        )
    };
    let frame_status = outcome.as_ref().and_then(|out| out.error_status);
    let mid_stream_refusal = frame_status == Some(400)
        && (stream_err_class == Some(ErrorClass::Refusal)
            || guard_result
                .get()
                .is_some_and(|b| b.client.code == "refusal_guard"));
    // A refused stream cut off without an error frame is still a refusal, not an account fault.
    let ended_as_refusal = mid_stream_refusal || (truncated && saw_refusal && !transport_timed_out);
    if !truncated
        && stream_err_class.is_none()
        && let Some(read) = pending_read
    {
        read.finish(usage);
    }
    let raw_history_usage = usage;
    if let Some(ref hide_cfg) = raw_persona_hide {
        apply_persona_hide_to_flat_usage(&mut usage, hide_cfg);
    }

    if truncated || stream_err_class.is_some() {
        let exit_id = lease_guard.exit_id().map(str::to_owned);
        let release_err_class = if ended_as_refusal {
            ErrorClass::Refusal
        } else {
            stream_err_class.unwrap_or(ErrorClass::Server5xx)
        };
        let _ = lease_guard.release_failure(
            if release_err_class == ErrorClass::Timeout {
                ReleaseOutcome::Timeout
            } else {
                ReleaseOutcome::Error
            },
            FailureReport {
                http_status: frame_status.unwrap_or(if ended_as_refusal { 400 } else { 502 }),
                error_class: release_err_class,
                error_message: stream_err_message
                    .clone()
                    .or(raw_finish_error_message.clone()),
                quota_headers: quota_hdrs,
                exit_id,
                ..FailureReport::default()
            },
            None,
        );
    } else {
        if let (Some(sk), Some(mid)) = (
            resume_session_key_clone.as_deref(),
            outcome.as_ref().and_then(|o| o.message_id.as_deref()),
        ) {
            record_session_last_message_id(
                sk,
                &acct_id_str,
                &slot_id_str,
                &outbound_epoch_str,
                mid,
            );
        }
        // Report per-hop TTFT to scheduler quality stats so queue wait and earlier retries do not
        // penalize the node that served the stream.
        let history_restored = history.as_ref().is_some_and(|ticket| ticket.restored);
        if outcome.as_ref().is_some_and(|o| o.terminal_verified)
            && let Some(ticket) = history
        {
            ticket.commit(raw_history_usage);
        }
        if outcome.as_ref().is_some_and(|o| o.terminal_verified)
            && let Some(ctx_base) = pending_context_baseline
        {
            let has_multi_iter = outcome.as_ref().is_some_and(|o| {
                o.web_search_requests > 0
                    || o.usage_iterations.as_ref().is_some_and(|i| !i.is_empty())
            }) || telemetry.observed_extra_billing.web_search_requests > 0
                || !telemetry.observed_extra_billing.advisor_usage.is_empty();
            if let Some(obs) = ctx_base.commit(
                raw_history_usage,
                outcome.as_ref().and_then(|o| o.message_id.as_deref()),
                has_multi_iter,
                history_restored,
            ) {
                stream_diagnostics
                    .error_details
                    .insert("context_limit_observe".into(), obs);
            }
        }
        let _ = lease_guard.release_ok(Some(raw_hop_first_byte_ms.max(0) as u64), None, quota_hdrs);
    }

    let extra_billing = if let Some(ref out) = outcome {
        let mut eb = ExtraBillingUsage {
            image: telemetry.observed_extra_billing.image.clone(),
            image_usage_json: telemetry.observed_extra_billing.image_usage_json.clone(),
            stop_details_category: telemetry
                .observed_extra_billing
                .stop_details_category
                .clone(),
            ..ExtraBillingUsage::default()
        };
        if out.web_search_requests > 0 {
            eb.web_search_requests = out.web_search_requests;
        }
        if let Some(ref iters) = out.usage_iterations {
            let synth_usage = json!({ "iterations": iters });
            let adv = advisor_usage_from_iterations_json(&synth_usage);
            if !adv.is_empty() {
                eb.advisor_usage_json = serde_json::to_string(&adv).ok();
                eb.advisor_usage = adv;
            }
        }
        eb
    } else {
        telemetry.observed_extra_billing.clone()
    };
    let raw_upstream_service_tier = observed_service_tier.clone();
    let eff_service_tier = observed_service_tier.or(req_service_tier_clone);
    let total_ms = started_at.elapsed().as_millis() as i64;
    let stop_reason = outcome
        .as_ref()
        .and_then(|o| o.stop_reason.as_deref())
        .map(str::to_owned)
        .or(telemetry.observed_stop_reason)
        .or_else(|| mid_stream_refusal.then(|| "refusal".to_owned()));
    if !mid_stream_refusal {
        super::refusal::maybe_report_safe_jev_200_policy_stop(
            pre_dispatch_gate.as_ref(),
            &ctx_clone,
            inbound_proto,
            risk_platform,
            target_channel,
            inbound_json.as_ref(),
            None,
            stop_reason.as_deref(),
            None,
            extra_billing.stop_details_category.as_deref(),
        );
    }
    if matches!(
        target_channel,
        TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(WireProtocol::Anthropic)
    ) && !telemetry.observed_tool_use_ids.is_empty()
        && stop_reason_denies_tool_continuation(stop_reason.as_deref(), ended_as_refusal)
    {
        let mut blocked_ids = Vec::with_capacity(telemetry.observed_tool_use_ids.len());
        for raw_id in &telemetry.observed_tool_use_ids {
            let client_id = restore_claude_client_tool_use_id(&raw_id_map, raw_id);
            if client_id != *raw_id {
                blocked_ids.push(raw_id.clone());
            }
            blocked_ids.push(client_id);
        }
        let cont_scope = tool_continuation_session_scope(
            ctx_clone.api_key.id.as_str(),
            scheduler_session_clone.as_deref(),
            resume_session_key_clone.as_deref(),
        );
        non_resumable_tool_continuations.record_non_resumable_tool_ids(
            ctx_clone.api_key.id.as_str(),
            cont_scope.as_deref(),
            refusal_recovery_grace(
                outcome
                    .as_ref()
                    .and_then(|o| o.stop_details_category.as_deref())
                    .or(extra_billing.stop_details_category.as_deref()),
                outcome.as_ref().is_some_and(|o| o.has_incomplete_tool_use),
            ),
            blocked_ids,
        );
    }
    let final_state = if ended_as_refusal {
        "refusal"
    } else if truncated || stream_err_class.is_some() {
        "incomplete"
    } else {
        "verified"
    };
    let error_code = if let Some(block) = guard_result.get() {
        stream_diagnostics.refusal_details = Some(block.details.clone());
        Some(block.client.code.to_string())
    } else if ended_as_refusal {
        stream_err_type.or_else(|| Some("refusal".to_owned()))
    } else if truncated || stream_err_class.is_some() {
        Some(
            if stream_err_class == Some(ErrorClass::Timeout) {
                "stream_timeout"
            } else {
                "upstream_stream_error"
            }
            .to_owned(),
        )
    } else {
        None
    };
    let error_message = if mid_stream_refusal || truncated || stream_err_class.is_some() {
        stream_err_message.or(raw_finish_error_message)
    } else {
        None
    };
    let (cli_final_hdrs, sse_resp_cap) = match outcome {
        Some(out) => (out.outbound_headers, out.captured_response),
        None => (None, truncated_resp_cap),
    };
    if log_cfg.capture_outbound {
        if let Some(cli_hdrs) = cli_final_hdrs {
            raw_outbound_capture
                .get_or_insert_with(DebugOutboundCapture::default)
                .cli_final_headers = Some(cli_hdrs);
        }
    }
    let codex_degradation = if error_code.is_none() {
        codex_degraded_cell
            .as_ref()
            .and_then(|cell| cell.finalize_once())
    } else {
        None
    };
    let response_capture = sse_resp_cap.map(|cap| {
        DebugResponseCapture::from_captured_sse(
            200,
            &resp_headers_for_debug,
            cap,
            log_cfg.max_debug_body_chars,
        )
    });
    record_usage_and_billing_standalone(
        Some(log_engine.as_ref()),
        &auth_store,
        &log_sink,
        &price_catalog,
        observability.as_ref(),
        &ctx_clone,
        inbound_json.as_deref(),
        &req_model_str,
        &up_model_str,
        &slot_id_str,
        &acct_id_str,
        target_channel,
        &usage,
        &extra_billing,
        true,
        effective_cache_ttl,
        effective_fast_mode,
        eff_service_tier.as_deref(),
        total_ms,
        jev_state_clone.as_deref(),
        UnifiedUsageLogMeta {
            overload: None,
            client_session_id: client_session_clone,
            scheduler_session_id: scheduler_session_clone,
            outbound_session_id: outbound_session_clone,
            inbound_device_id: device_id_clone,
            actual_reasoning_effort: reasoning_effort_clone,
            has_tools: attempt_has_tools,
            attempt_count: attempt_count_val,
            attempt_no: attempt_no_val,
            diagnostics: stream_diagnostics,
            attempt_started_ms: Some(attempt_started_ms_val),
            queue_wait_ms: queue_wait_ms_val,
            scheduling_ms: scheduling_ms_val,
            stop_reason,
            first_byte_ms: Some(raw_first_byte_ms),
            first_token_ms: Some(raw_first_byte_ms),
            generation_ms: Some(total_ms.saturating_sub(raw_first_byte_ms)),
            final_state,
            error_code,
            error_message,
            upstream_service_tier: raw_upstream_service_tier,
            service_tier_policy,
            outbound_service_tier,
            service_tier_trace,
            log_cfg,
            outbound_capture: raw_outbound_capture,
            response_capture,
            intercept: intercept_clone,
            codex_degradation,
        },
    )
    .await;
    inflight_guard.clear_now();
}

pub(super) struct DecodedStreamTaskArgs {
    pub(super) history: Option<crate::tool_history::Pending>,
    /// The response side of `claude-translation`, when the request promised a bilingual
    /// transcript: each text block's Chinese segment rides a final delta before the block
    /// ends. `None` keeps the stream untouched.
    pub(super) reply_injection:
        Option<std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>>,
    pub(super) stream_inflight: Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) up_stream: UnifiedRawStream,
    pub(super) inflight_guard: UnifiedInflightGuard,
    pub(super) log_engine: Arc<SchedulerEngine>,
    pub(super) log_sink: Arc<dyn LogSink>,
    pub(super) observability: Option<Arc<dyn SidebandObservabilitySink>>,
    pub(super) ctx_clone: UnifiedRequestContext,
    pub(super) req_model_str: String,
    pub(super) up_model_str: String,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) started_at: Instant,
    pub(super) hop_started_at: Instant,
    pub(super) conv_logged_vm_id: String,
    pub(super) acct_id_str: String,
    pub(super) conv_logged_usage_account_id: String,
    pub(super) target_channel: TargetChannel,
    pub(super) attempt_count_val: i32,
    pub(super) attempt_no_val: i32,
    pub(super) attempt_started_ms_val: u64,
    pub(super) queue_wait_ms_val: Option<i64>,
    pub(super) scheduling_ms_val: Option<i64>,
    pub(super) generic_first_byte_ms: i64,
    pub(super) client_session_clone: Option<String>,
    pub(super) scheduler_session_clone: Option<String>,
    pub(super) outbound_session_clone: Option<String>,
    pub(super) reasoning_effort_clone: Option<String>,
    pub(super) device_id_clone: Option<String>,
    pub(super) attempt_has_tools: bool,
    pub(super) resp_headers_for_debug: HeaderMap,
    pub(super) generic_persona_mask: Option<PersonaResponseMaskConfig>,
    pub(super) generic_persona_hide: Option<PersonaHideConfig>,
    pub(super) record_prev: bool,
    pub(super) record_gemini_lineage: bool,
    pub(super) initial_events: Vec<FlatStreamEvent>,
    pub(super) initial_extra_billing: ExtraBillingUsage,
    pub(super) decoder: AnyUpstreamDecoder,
    pub(super) encoder: Box<dyn ClientStreamEncoder>,
    pub(super) client_output_limiter: Option<ClientOutputLimiter>,
    pub(super) id_map: AttemptIdMap,
    pub(super) crag_output_limit_cancel: Option<(Arc<CragUdsClient>, Arc<VmRuntimeRecord>)>,
    pub(super) tx: mpsc::Sender<Bytes>,
    pub(super) is_gemini_compact: bool,
    pub(super) gemini_cont_store: Arc<GeminiToolContinuationStore>,
    pub(super) gemini_lineage_store: Arc<GeminiConversationLineageStore>,
    pub(super) stream_base_gemini_conv_id: Option<String>,
    pub(super) stream_gemini_lineage_lease: Option<GeminiLineageInflightGuard>,
    pub(super) stream_continuation_call_ids: Vec<String>,
    pub(super) stream_trailing_tool_result_count: usize,
    pub(super) lease_guard: LeaseGuard,
    pub(super) stream_diagnostics: AttemptDiagnostics,
    pub(super) stream_already_eof: bool,
    pub(super) conv_keepalive_interval_ms: u64,
    pub(super) lease_heartbeat_guard: Option<super::ActiveLeaseHeartbeatGuard>,
    pub(super) upstream_is_sse: bool,
    pub(super) framer: Utf8SseFrameDecoder,
    pub(super) utf8_rem: Vec<u8>,
    pub(super) pending_read: Option<quota_reads::PendingRead>,
    pub(super) pending_context_baseline: Option<crate::context_limit::PendingContextBaseline>,
    pub(super) base_items: Vec<FlatItem>,
    pub(super) base_custom_call_ids: BTreeSet<String>,
    pub(super) stream_custom_tool_names: BTreeSet<String>,
    pub(super) stream_namespaced_tools: BTreeMap<String, (CompactString, String)>,
    pub(super) prev_store: Arc<PreviousResponseStore>,
    pub(super) response_metadata: super::session_stores::ResponseMetadata,
    pub(super) history_complete: bool,
    pub(super) base_dirs: Vec<SystemDirective>,
    pub(super) base_tools: Vec<FlatToolDef>,
    pub(super) guard_400: Option<super::refusal::Upstream400Guard>,
    pub(super) pre_dispatch_gate: Arc<dyn gateway_risk::PreDispatchGate>,
    pub(super) inbound_proto: WireProtocol,
    pub(super) risk_platform: Option<&'static str>,
    pub(super) inbound_json: Option<Arc<Value>>,
    pub(super) quota_hdrs: Option<QuotaHeaders>,
    pub(super) resume_session_key_clone: Option<String>,
    pub(super) slot_id_str: String,
    pub(super) outbound_epoch_str: String,
    pub(super) initial_upstream_service_tier: Option<String>,
    pub(super) req_service_tier_conv: Option<String>,
    pub(super) service_tier_policy: gateway_ir::PoolServiceTierPolicy,
    pub(super) outbound_service_tier: Option<String>,
    pub(super) service_tier_trace: Option<super::billing_and_logging::ServiceTierTrace>,
    pub(super) stream_session_id_for_cont: String,
    pub(super) stream_continuation_binding: Option<GeminiToolContinuationEntry>,
    pub(super) stream_has_trailing_tool_results: bool,
    pub(super) stream_is_ephemeral_probe: bool,
    pub(super) gemini_preset_store: Arc<GeminiSessionPresetStore>,
    pub(super) stream_frozen_preset: Option<CompactString>,
    pub(super) stream_session_acp: Option<GeminiSessionAcp>,
    pub(super) auth_store: Arc<dyn gateway_store::AuthStore>,
    pub(super) price_catalog: Arc<PriceCatalog>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) effective_fast_mode: bool,
    pub(super) jev_state_clone: Option<String>,
    pub(super) intercept_clone: Option<String>,
    pub(super) codex_receipt: Option<CodexReceipt>,
    pub(super) stream_outbound_capture: Option<DebugOutboundCapture>,
    pub(super) client_cancel: Option<crate::codex_ws::CancelToken>,
    pub(super) codex_graceful_interrupt: Option<CodexGracefulInterrupt>,
    /// Set when this turn ran over the upstream WebSocket: where to cool the slot if it breaks.
    pub(super) codex_ws_recovery: Option<crate::codex_ws::CodexSessionTransportRecovery>,
    /// Knows the stalls this request already counted before the commit.
    pub(super) codex_http_fallback: super::codex_ws_fallback::CodexHttpFallback,
    pub(super) codex_degraded_cell: Option<Arc<crate::codex_degraded::CodexDegradedCell>>,
    pub(super) non_resumable_tool_continuations: Arc<NonResumableToolContinuationStore>,
    pub(super) session_home_paths: Arc<super::SessionHomePathStore>,
    pub(super) committed_home_path: Option<super::attempt_prep::PendingHomePathCommit>,
}

pub(super) enum CodexInterruptTransport {
    /// `kin-codex-kernel` UDS / cluster-direct: call `POST /internal/v1/interrupt`
    /// with `{request_id, response_id}`, falling back to best-effort `/internal/v1/cancel` on timeout.
    KernelUds {
        client: Arc<crate::codex_uds::CodexUdsClient>,
        vm: Arc<VmRuntimeRecord>,
        /// False when kernel explicitly advertised `x-tap-interrupt: unavailable`.
        interrupt_advertised: bool,
    },
    /// Direct WS (`CodexDirectWsHttpTransport` over WS): trigger `CancelToken` so `codex_ws.rs`
    /// sends `{"type":"response.cancel"}` and drains until terminal frame or timeout.
    DirectWs {
        upstream_cancel: crate::codex_ws::CancelToken,
    },
}

pub(super) struct CodexGracefulInterrupt {
    pub(super) transport: CodexInterruptTransport,
    pub(super) drain_timeout: std::time::Duration,
}

struct CodexCancelDrainCtx<'a> {
    up_stream: &'a mut Option<UnifiedRawStream>,
    codex_interrupt: &'a mut Option<CodexGracefulInterrupt>,
    reply_stream: &'a mut Option<crate::reply_injection::ReplyStream>,
    request_id: &'a str,
    upstream_is_sse: bool,
    framer: &'a mut Utf8SseFrameDecoder,
    decoder: &'a mut AnyUpstreamDecoder,
    encoder: &'a mut dyn ClientStreamEncoder,
    restorer: &'a mut SseRedactionRestorer,
    client_output_limiter: &'a mut Option<ClientOutputLimiter>,
    usage: &'a mut FlatUsage,
    collector: &'a mut Option<FlatResultCollector>,
    saw_error_event: &'a mut bool,
    saw_refusal: &'a mut bool,
    observed_stop_reason: &'a mut Option<String>,
    stream_error: &'a mut Option<gateway_ir::CanonicalStreamError>,
    first_token_ms: &'a mut Option<i64>,
    started_at: Instant,
    id_map: &'a AttemptIdMap,
    mask_state: &'a mut GenericStreamMaskState,
    extra_billing: &'a mut ExtraBillingUsage,
    stream_diagnostics: &'a mut AttemptDiagnostics,
    debug_resp_tap: &'a mut Option<DebugResponseCapture>,
    tx: &'a mpsc::Sender<Bytes>,
}

async fn drain_codex_on_cancel(ctx: CodexCancelDrainCtx<'_>, mut forward_to_downstream: bool) {
    let Some(codex_int) = ctx.codex_interrupt.take() else {
        ctx.up_stream.take();
        return;
    };
    if !ctx.upstream_is_sse
        || ctx.up_stream.is_none()
        || ctx.decoder.responses_has_emitted_stop()
        || *ctx.saw_error_event
        || codex_int.drain_timeout.is_zero()
    {
        ctx.up_stream.take();
        return;
    }

    let mut interrupt_fut: Option<
        std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::codex_uds::CodexInterruptOutcome> + Send>,
        >,
    > = None;
    let mut fallback_cancel: Option<(Arc<crate::codex_uds::CodexUdsClient>, Arc<VmRuntimeRecord>)> =
        None;

    match codex_int.transport {
        CodexInterruptTransport::KernelUds {
            client,
            vm,
            interrupt_advertised,
        } => {
            if !interrupt_advertised {
                ctx.up_stream.take();
                return;
            }
            let Some(resp_id) = ctx.decoder.responses_response_id().map(str::to_owned) else {
                ctx.up_stream.take();
                return;
            };
            let client_int = Arc::clone(&client);
            let vm_int = Arc::clone(&vm);
            let req_id_owned = ctx.request_id.to_owned();
            let int_timeout = codex_int.drain_timeout;
            // Drive `/internal/v1/interrupt` concurrently with draining `up_stream` below:
            // `kin-codex-kernel`'s `Turn::next_controlled()` is polled by the UDS response body,
            // so concurrent draining prevents backpressure deadlock while forwarding the interrupt.
            interrupt_fut = Some(Box::pin(async move {
                client_int
                    .interrupt_request(&vm_int, &req_id_owned, &resp_id, int_timeout)
                    .await
            }));
            fallback_cancel = Some((client, vm));
        }
        CodexInterruptTransport::DirectWs { upstream_cancel } => {
            upstream_cancel.cancel();
        }
    }

    let mut drain_deadline = tokio::time::Instant::now() + codex_int.drain_timeout;
    let mut got_terminal = false;
    let mut truncated = false;

    loop {
        enum DrainEvent {
            InterruptResult(crate::codex_uds::CodexInterruptOutcome),
            Chunk(Option<Result<Bytes, crate::error::UpstreamStreamError>>),
            Timeout,
        }

        let ev = tokio::select! {
            biased;
            res = async {
                match interrupt_fut.as_mut() {
                    Some(fut) => fut.await,
                    None => std::future::pending().await,
                }
            }, if interrupt_fut.is_some() => DrainEvent::InterruptResult(res),
            res = tokio::time::timeout_at(drain_deadline, async {
                match ctx.up_stream.as_mut() {
                    Some(s) => s.next_chunk().await,
                    None => None,
                }
            }) => match res {
                Ok(c) => DrainEvent::Chunk(c),
                Err(_) => DrainEvent::Timeout,
            },
        };

        match ev {
            DrainEvent::InterruptResult(outcome) => {
                interrupt_fut = None;
                match outcome {
                    crate::codex_uds::CodexInterruptOutcome::Accepted => {}
                    crate::codex_uds::CodexInterruptOutcome::Conflict => {
                        let short =
                            tokio::time::Instant::now() + std::time::Duration::from_millis(150);
                        if short < drain_deadline {
                            drain_deadline = short;
                        }
                    }
                    crate::codex_uds::CodexInterruptOutcome::Unsupported
                    | crate::codex_uds::CodexInterruptOutcome::Failed => {
                        break;
                    }
                }
            }
            DrainEvent::Timeout => break,
            DrainEvent::Chunk(Some(Ok(chunk))) => {
                let mut raw_evs = Vec::new();
                let batch = ctx.framer.push_events(&chunk).unwrap_or_else(|_| {
                    truncated = true;
                    Vec::new()
                });
                for (ev_name, data) in batch {
                    ctx.stream_diagnostics
                        .observe_frame(ev_name.as_deref(), &data);
                    ctx.extra_billing.maybe_merge_raw_str(&data);
                    if ctx
                        .decoder
                        .decode_chunk(ev_name.as_deref(), &data, &mut raw_evs)
                        .is_err()
                    {
                        truncated = true;
                        break;
                    }
                }
                if let Some(st) = ctx
                    .decoder
                    .responses_tier()
                    .or_else(|| ctx.decoder.upstream_service_tier())
                {
                    ctx.encoder.set_service_tier(Some(st));
                }
                observe_stream_events_for_log(
                    &raw_evs,
                    ctx.started_at,
                    ctx.first_token_ms,
                    ctx.observed_stop_reason,
                    ctx.stream_error,
                );
                let out_bytes = encode_stream_events(
                    raw_evs,
                    ctx.reply_stream.as_mut(),
                    ctx.restorer,
                    ctx.client_output_limiter,
                    ctx.encoder,
                    ctx.usage,
                    ctx.collector,
                    ctx.saw_error_event,
                    ctx.saw_refusal,
                    ctx.observed_stop_reason,
                    ctx.id_map,
                    ctx.mask_state,
                    None,
                )
                .await;
                if forward_to_downstream && !out_bytes.is_empty() {
                    let frozen = out_bytes.freeze();
                    if let Some(tap) = ctx.debug_resp_tap.as_mut() {
                        tap.push_bytes(&frozen);
                    }
                    if ctx.tx.send(frozen).await.is_err() {
                        forward_to_downstream = false;
                    }
                }
                if ctx.decoder.responses_has_emitted_stop() || *ctx.saw_error_event {
                    got_terminal = true;
                    break;
                }
                if truncated {
                    break;
                }
            }
            DrainEvent::Chunk(Some(Err(_))) => break,
            DrainEvent::Chunk(None) => {
                if !truncated && let Some((ev_name, data)) = ctx.framer.finish_events() {
                    let mut tail_evs = Vec::new();
                    ctx.stream_diagnostics
                        .observe_frame(ev_name.as_deref(), &data);
                    ctx.extra_billing.maybe_merge_raw_str(&data);
                    if ctx
                        .decoder
                        .decode_chunk(ev_name.as_deref(), &data, &mut tail_evs)
                        .is_ok()
                    {
                        if let Some(st) = ctx
                            .decoder
                            .responses_tier()
                            .or_else(|| ctx.decoder.upstream_service_tier())
                        {
                            ctx.encoder.set_service_tier(Some(st));
                        }
                        observe_stream_events_for_log(
                            &tail_evs,
                            ctx.started_at,
                            ctx.first_token_ms,
                            ctx.observed_stop_reason,
                            ctx.stream_error,
                        );
                        let out_bytes = encode_stream_events(
                            tail_evs,
                            ctx.reply_stream.as_mut(),
                            ctx.restorer,
                            ctx.client_output_limiter,
                            ctx.encoder,
                            ctx.usage,
                            ctx.collector,
                            ctx.saw_error_event,
                            ctx.saw_refusal,
                            ctx.observed_stop_reason,
                            ctx.id_map,
                            ctx.mask_state,
                            None,
                        )
                        .await;
                        if forward_to_downstream && !out_bytes.is_empty() {
                            let frozen = out_bytes.freeze();
                            if let Some(tap) = ctx.debug_resp_tap.as_mut() {
                                tap.push_bytes(&frozen);
                            }
                            let _ = ctx.tx.send(frozen).await;
                        }
                        if ctx.decoder.responses_has_emitted_stop() || *ctx.saw_error_event {
                            got_terminal = true;
                        }
                    }
                }
                break;
            }
        }
    }

    ctx.up_stream.take();
    if !got_terminal && let Some((client, vm)) = fallback_cancel {
        let req_id_owned = ctx.request_id.to_owned();
        tokio::spawn(async move {
            client.cancel_request(&vm, &req_id_owned).await;
        });
    }
}

pub(super) fn spawn_decoded_response_stream_task(args: DecodedStreamTaskArgs) {
    tokio::spawn(run_decoded_stream_task(args));
}

async fn run_decoded_stream_task(args: DecodedStreamTaskArgs) {
    let DecodedStreamTaskArgs {
        history,
        reply_injection,
        stream_inflight,
        up_stream,
        inflight_guard,
        log_engine,
        log_sink,
        observability,
        ctx_clone,
        req_model_str,
        up_model_str,
        log_cfg,
        started_at,
        hop_started_at,
        conv_logged_vm_id,
        acct_id_str,
        conv_logged_usage_account_id,
        target_channel,
        attempt_count_val,
        attempt_no_val,
        attempt_started_ms_val,
        queue_wait_ms_val,
        scheduling_ms_val,
        generic_first_byte_ms,
        client_session_clone,
        scheduler_session_clone,
        outbound_session_clone,
        reasoning_effort_clone,
        device_id_clone,
        attempt_has_tools,
        resp_headers_for_debug,
        generic_persona_mask,
        generic_persona_hide,
        record_prev,
        record_gemini_lineage,
        mut initial_events,
        initial_extra_billing,
        mut decoder,
        mut encoder,
        mut client_output_limiter,
        id_map,
        crag_output_limit_cancel,
        tx,
        is_gemini_compact,
        gemini_cont_store,
        gemini_lineage_store,
        stream_base_gemini_conv_id,
        stream_gemini_lineage_lease,
        stream_continuation_call_ids,
        stream_trailing_tool_result_count,
        lease_guard,
        mut stream_diagnostics,
        stream_already_eof,
        conv_keepalive_interval_ms,
        lease_heartbeat_guard: _lease_heartbeat_guard,
        upstream_is_sse,
        mut framer,
        mut utf8_rem,
        pending_read,
        pending_context_baseline,
        base_items,
        base_custom_call_ids,
        stream_custom_tool_names,
        stream_namespaced_tools,
        prev_store,
        response_metadata,
        history_complete,
        base_dirs,
        base_tools,
        mut guard_400,
        pre_dispatch_gate,
        inbound_proto,
        risk_platform,
        inbound_json,
        quota_hdrs,
        resume_session_key_clone,
        slot_id_str,
        outbound_epoch_str,
        initial_upstream_service_tier,
        req_service_tier_conv,
        service_tier_policy,
        outbound_service_tier,
        service_tier_trace,
        stream_session_id_for_cont,
        stream_continuation_binding,
        stream_has_trailing_tool_results,
        stream_is_ephemeral_probe,
        gemini_preset_store,
        stream_frozen_preset,
        stream_session_acp,
        auth_store,
        price_catalog,
        effective_cache_ttl,
        effective_fast_mode,
        jev_state_clone,
        intercept_clone,
        codex_receipt,
        stream_outbound_capture,
        client_cancel,
        mut codex_graceful_interrupt,
        codex_ws_recovery,
        mut codex_http_fallback,
        codex_degraded_cell,
        non_resumable_tool_continuations,
        session_home_paths,
        committed_home_path,
    } = args;
    let _stream_inflight = stream_inflight;
    // The bilingual transcript's response side: created once per stream, so the per-request
    // attempt budget and the echo block live across the whole answer.
    let mut reply_stream = reply_injection.map(|reply| {
        crate::reply_injection::ReplyStream::new(reply, tx.clone(), client_cancel.clone())
    });
    let mut stream_gemini_lineage_lease = stream_gemini_lineage_lease;
    let mut up_stream = Some(up_stream);
    let mut inflight_guard = inflight_guard;
    let emit_conv_cancelled = |stream_diagnostics: &AttemptDiagnostics,
                               ft_ms: Option<i64>,
                               observed_usage: &FlatUsage,
                               observed_extra: &ExtraBillingUsage,
                               persona_hide: Option<&PersonaHideConfig>,
                               eff_tier: Option<&str>,
                               up_tier: Option<&str>| {
        enqueue_client_cancelled_usage_log(
            Some(log_engine.as_ref()),
            &log_sink,
            observability.as_ref(),
            &ctx_clone,
            &req_model_str,
            Some(up_model_str.as_str()),
            true,
            log_cfg,
            started_at,
            Some(conv_logged_vm_id.as_str()),
            Some(acct_id_str.as_str()),
            Some(conv_logged_usage_account_id.as_str()),
            Some(target_channel_via(target_channel)),
            attempt_count_val,
            Some(CommittedCancelAttempt {
                attempt_no: attempt_no_val,
                started_ms: attempt_started_ms_val,
                diagnostics: stream_diagnostics,
                queue_wait_ms: queue_wait_ms_val,
                scheduling_ms: scheduling_ms_val,
            }),
            Some(generic_first_byte_ms),
            ft_ms,
            session_id_for_log(client_session_clone.as_deref()),
            session_id_for_log(scheduler_session_clone.as_deref()),
            session_id_for_log(outbound_session_clone.as_deref()),
            reasoning_effort_clone.clone(),
            session_id_for_log(device_id_clone.as_deref()),
            attempt_has_tools,
            Some(CancelledUsageBilling {
                auth_store: &auth_store,
                price_catalog: &price_catalog,
                inbound_json: inbound_json.as_deref(),
                target_channel,
                observed_usage: Some(observed_usage),
                extra_billing: Some(observed_extra),
                persona_hide,
                cache_ttl: effective_cache_ttl,
                fast_mode: effective_fast_mode,
                service_tier: eff_tier,
                upstream_service_tier: up_tier,
                service_tier_policy,
                outbound_service_tier: outbound_service_tier.as_deref(),
                service_tier_trace: service_tier_trace.as_ref(),
            }),
        )
    };
    let mut debug_resp_tap = log_cfg.is_debug().then(|| {
        DebugResponseCapture::new(200, &resp_headers_for_debug, log_cfg.max_debug_body_chars)
    });
    let mut restorer = SseRedactionRestorer::new();
    let mut mask_state = GenericStreamMaskState::new(generic_persona_mask, generic_persona_hide);
    let mut usage = FlatUsage::default();
    let mut extra_billing = initial_extra_billing;
    let mut collector = (record_prev || record_gemini_lineage).then(FlatResultCollector::new);
    let mut truncated = false;
    let mut saw_error_event = false;
    let mut guard_result = None;
    let mut guard_events = async |events: &mut [FlatStreamEvent]| {
        if guard_400.is_none() {
            return;
        }
        for event in events {
            if let FlatStreamEvent::Error(err) = event
                && err.status == 400
                && let Some(guard) = guard_400.take()
            {
                guard_result = guard.evaluate(&ctx_clone, err, None, None).await;
                if let Some(block) = &guard_result {
                    *err = block.client.clone();
                }
                break;
            }
        }
    };
    let mut stream_error = None;
    let mut transport_error = None;
    let mut saw_refusal = false;
    let mut first_token_ms: Option<i64> = None;
    let mut hop_first_token_ms: Option<i64> = None;
    let mut observed_stop_reason: Option<String> = None;
    let mut observed_claude_tool_use_ids: Vec<String> = Vec::new();
    let mut open_claude_tool_indices: BTreeSet<u32> = BTreeSet::new();

    collect_claude_stream_tool_use_ids(
        target_channel,
        &initial_events,
        &id_map,
        &mut observed_claude_tool_use_ids,
        &mut open_claude_tool_indices,
    );
    observe_stream_events_for_log(
        &initial_events,
        started_at,
        &mut first_token_ms,
        &mut observed_stop_reason,
        &mut stream_error,
    );
    guard_events(&mut initial_events).await;
    if first_token_ms.is_some() {
        hop_first_token_ms = Some(hop_started_at.elapsed().as_millis() as i64);
    }

    if let Some(iters) = decoder.usage_iterations() {
        let owned = iters.to_vec();
        encoder.set_usage_iterations(Some(owned.clone()));
        if let Some(col) = collector.as_mut() {
            col.set_usage_iterations(Some(owned));
        }
    }
    let defer_gemini_terminal_stop =
        target_channel == TargetChannel::GeminiCrag && !is_gemini_compact;
    // final_only 的整轮译文在收尾时才有，编码器一旦收到 Stop 就不再接受正文。
    let defer_terminal_stop = defer_gemini_terminal_stop
        || reply_stream
            .as_ref()
            .is_some_and(crate::reply_injection::ReplyStream::final_only);
    let mut deferred_stop: Option<FlatStreamEvent> = None;
    let first_bytes = encode_stream_events(
        initial_events,
        reply_stream.as_mut(),
        &mut restorer,
        &mut client_output_limiter,
        encoder.as_mut(),
        &mut usage,
        &mut collector,
        &mut saw_error_event,
        &mut saw_refusal,
        &mut observed_stop_reason,
        &id_map,
        &mut mask_state,
        defer_terminal_stop.then_some(&mut deferred_stop),
    )
    .await;
    let mut limiter_triggered = client_output_limiter
        .as_ref()
        .is_some_and(ClientOutputLimiter::is_triggered);
    if limiter_triggered {
        if let Some((ref crag_client, ref vm_rec)) = crag_output_limit_cancel {
            let _ = crag_client
                .cancel_request_with_reason(
                    vm_rec,
                    ctx_clone.request_id.as_str(),
                    None,
                    Some("output_limit"),
                )
                .await;
        }
        up_stream.take();
    }
    if !first_bytes.is_empty() {
        let frozen = first_bytes.freeze();
        if let Some(tap) = debug_resp_tap.as_mut() {
            tap.push_bytes(&frozen);
        }
        if tx.send(frozen).await.is_err() {
            // The slot is free as soon as the client is gone. Only the final usage is still awaited.
            lease_guard.client_disconnected(
                !limiter_triggered && !decoder.responses_has_emitted_stop() && !saw_error_event,
            );
            if !stream_already_eof && !limiter_triggered {
                drain_codex_on_cancel(
                    CodexCancelDrainCtx {
                        up_stream: &mut up_stream,
                        codex_interrupt: &mut codex_graceful_interrupt,
                        reply_stream: &mut reply_stream,
                        request_id: ctx_clone.request_id.as_str(),
                        upstream_is_sse,
                        framer: &mut framer,
                        decoder: &mut decoder,
                        encoder: encoder.as_mut(),
                        restorer: &mut restorer,
                        client_output_limiter: &mut client_output_limiter,
                        usage: &mut usage,
                        collector: &mut collector,
                        saw_error_event: &mut saw_error_event,
                        saw_refusal: &mut saw_refusal,
                        observed_stop_reason: &mut observed_stop_reason,
                        stream_error: &mut stream_error,
                        first_token_ms: &mut first_token_ms,
                        started_at,
                        id_map: &id_map,
                        mask_state: &mut mask_state,
                        extra_billing: &mut extra_billing,
                        stream_diagnostics: &mut stream_diagnostics,
                        debug_resp_tap: &mut debug_resp_tap,
                        tx: &tx,
                    },
                    false,
                )
                .await;
            }
            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                let meta_cid = decoder
                    .gemini_provider_result_meta()
                    .and_then(|m| m.conversation_id.as_deref());
                clear_gemini_continuation_ids(
                    &gemini_cont_store,
                    meta_cid,
                    outbound_session_clone.as_deref(),
                    &stream_continuation_call_ids,
                );
                mark_gemini_stream_conv_conflicted(
                    record_gemini_lineage,
                    &gemini_lineage_store,
                    &acct_id_str,
                    stream_base_gemini_conv_id.as_deref(),
                    meta_cid.or(outbound_session_clone.as_deref()),
                );
            }
            let cancel_up_tier = decoder
                .responses_tier()
                .or_else(|| decoder.upstream_service_tier())
                .map(|s| s.to_string())
                .or_else(|| initial_upstream_service_tier.clone());
            let cancel_eff_tier = cancel_up_tier
                .as_deref()
                .or(req_service_tier_conv.as_deref());
            if let Some((delta, staged)) = emit_conv_cancelled(
                &stream_diagnostics,
                first_token_ms,
                &mask_state.raw_usage,
                &extra_billing,
                mask_state.hide_cfg.as_ref(),
                cancel_eff_tier,
                cancel_up_tier.as_deref(),
            ) {
                let _ = auth_store
                    .record_billing_delta_with_stage(delta, staged)
                    .await;
            }
            return;
        }
    }

    if !stream_already_eof && !limiter_triggered {
        let mut keepalive = StreamKeepalive::new(conv_keepalive_interval_ms);

        loop {
            // A Codex turn can end in the initial batch or a later chunk. Waiting for
            // transport EOF after its terminal event delays logging and lease release.
            if matches!(
                target_channel,
                TargetChannel::CodexOAuth | TargetChannel::Siwc
            ) && (decoder.responses_has_emitted_stop() || saw_error_event)
            {
                break;
            }
            enum DecodedReadSignal<T> {
                Chunk(T),
                DownstreamClosed,
                ClientCancelled,
            }

            let signal = tokio::select! {
                biased;
                () = async {
                    match client_cancel.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => DecodedReadSignal::ClientCancelled,
                res = keepalive.wait_for_chunk(
                    async {
                        match up_stream.as_mut() {
                            Some(s) => s.next_chunk().await,
                            None => None,
                        }
                    },
                    &tx,
                    KeepaliveTarget::Converted(encoder.as_mut(), debug_resp_tap.as_mut()),
                ) => match res {
                    Ok(chunk_opt) => DecodedReadSignal::Chunk(chunk_opt),
                    Err(()) => DecodedReadSignal::DownstreamClosed,
                },
            };

            let chunk_opt = match signal {
                DecodedReadSignal::Chunk(c) => c,
                DecodedReadSignal::ClientCancelled | DecodedReadSignal::DownstreamClosed => {
                    let forward_to_downstream =
                        matches!(signal, DecodedReadSignal::ClientCancelled);
                    // The slot is free as soon as the client is gone. Only the final usage is still awaited.
                    lease_guard.client_disconnected(true);
                    // The human is gone: no more reply translation work on this stream.
                    if let Some(stream) = reply_stream.as_ref() {
                        stream.cancel();
                    }
                    drain_codex_on_cancel(
                        CodexCancelDrainCtx {
                            up_stream: &mut up_stream,
                            codex_interrupt: &mut codex_graceful_interrupt,
                            reply_stream: &mut reply_stream,
                            request_id: ctx_clone.request_id.as_str(),
                            upstream_is_sse,
                            framer: &mut framer,
                            decoder: &mut decoder,
                            encoder: encoder.as_mut(),
                            restorer: &mut restorer,
                            client_output_limiter: &mut client_output_limiter,
                            usage: &mut usage,
                            collector: &mut collector,
                            saw_error_event: &mut saw_error_event,
                            saw_refusal: &mut saw_refusal,
                            observed_stop_reason: &mut observed_stop_reason,
                            stream_error: &mut stream_error,
                            first_token_ms: &mut first_token_ms,
                            started_at,
                            id_map: &id_map,
                            mask_state: &mut mask_state,
                            extra_billing: &mut extra_billing,
                            stream_diagnostics: &mut stream_diagnostics,
                            debug_resp_tap: &mut debug_resp_tap,
                            tx: &tx,
                        },
                        forward_to_downstream,
                    )
                    .await;
                    if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                        let meta_cid = decoder
                            .gemini_provider_result_meta()
                            .and_then(|m| m.conversation_id.as_deref());
                        clear_gemini_continuation_ids(
                            &gemini_cont_store,
                            meta_cid,
                            outbound_session_clone.as_deref(),
                            &stream_continuation_call_ids,
                        );
                        mark_gemini_stream_conv_conflicted(
                            record_gemini_lineage,
                            &gemini_lineage_store,
                            &acct_id_str,
                            stream_base_gemini_conv_id.as_deref(),
                            meta_cid.or(outbound_session_clone.as_deref()),
                        );
                    }
                    let cancel_up_tier = decoder
                        .responses_tier()
                        .or_else(|| decoder.upstream_service_tier())
                        .map(|s| s.to_string())
                        .or_else(|| initial_upstream_service_tier.clone());
                    let cancel_eff_tier = cancel_up_tier
                        .as_deref()
                        .or(req_service_tier_conv.as_deref());
                    if let Some((delta, staged)) = emit_conv_cancelled(
                        &stream_diagnostics,
                        first_token_ms,
                        &mask_state.raw_usage,
                        &extra_billing,
                        mask_state.hide_cfg.as_ref(),
                        cancel_eff_tier,
                        cancel_up_tier.as_deref(),
                    ) {
                        let _ = auth_store
                            .record_billing_delta_with_stage(delta, staged)
                            .await;
                    }
                    return;
                }
            };
            match chunk_opt {
                Some(Ok(chunk)) => {
                    let mut raw_evs = Vec::new();
                    if upstream_is_sse {
                        let batch = framer.push_events(&chunk).unwrap_or_else(|_| {
                            truncated = true;
                            Vec::new()
                        });
                        for (ev_name, data) in batch {
                            stream_diagnostics.observe_frame(ev_name.as_deref(), &data);
                            extra_billing.maybe_merge_raw_str(&data);
                            if decoder
                                .decode_chunk(ev_name.as_deref(), &data, &mut raw_evs)
                                .is_err()
                            {
                                truncated = true;
                                break;
                            }
                            // A search may publish its second billable step after thinking has
                            // started. Keep pending cross-frame matches and replace the estimate.
                            if ev_name.as_deref() == Some("kin_prompt_mask")
                                && let Some((hide, mask)) =
                                    super::response_stream::kernel_prompt_audit(&decoder)
                            {
                                mask_state.hide_cfg = hide.cloned();
                                mask_state.mask_cfg = mask.cloned();
                            }
                        }
                    } else if decoder.is_gemini() {
                        utf8_rem.extend_from_slice(&chunk);
                        let valid_len = valid_utf8_prefix_len(&utf8_rem);
                        if valid_len > 0 {
                            let s = std::str::from_utf8(&utf8_rem[..valid_len])
                                .unwrap()
                                .to_owned();
                            utf8_rem.drain(..valid_len);
                            if decoder.decode_chunk(None, &s, &mut raw_evs).is_err() {
                                truncated = true;
                            }
                        }
                    }
                    if let Some(st) = decoder
                        .responses_tier()
                        .or_else(|| decoder.upstream_service_tier())
                    {
                        encoder.set_service_tier(Some(st));
                    }
                    if let Some(iters) = decoder.usage_iterations() {
                        let owned = iters.to_vec();
                        encoder.set_usage_iterations(Some(owned.clone()));
                        if let Some(col) = collector.as_mut() {
                            col.set_usage_iterations(Some(owned));
                        }
                    }
                    let had_first_token = first_token_ms.is_some();
                    collect_claude_stream_tool_use_ids(
                        target_channel,
                        &raw_evs,
                        &id_map,
                        &mut observed_claude_tool_use_ids,
                        &mut open_claude_tool_indices,
                    );
                    observe_stream_events_for_log(
                        &raw_evs,
                        started_at,
                        &mut first_token_ms,
                        &mut observed_stop_reason,
                        &mut stream_error,
                    );
                    guard_events(&mut raw_evs).await;
                    if !had_first_token && first_token_ms.is_some() && hop_first_token_ms.is_none()
                    {
                        hop_first_token_ms = Some(hop_started_at.elapsed().as_millis() as i64);
                    }
                    let out_bytes = encode_stream_events(
                        raw_evs,
                        reply_stream.as_mut(),
                        &mut restorer,
                        &mut client_output_limiter,
                        encoder.as_mut(),
                        &mut usage,
                        &mut collector,
                        &mut saw_error_event,
                        &mut saw_refusal,
                        &mut observed_stop_reason,
                        &id_map,
                        &mut mask_state,
                        defer_terminal_stop.then_some(&mut deferred_stop),
                    )
                    .await;
                    limiter_triggered = client_output_limiter
                        .as_ref()
                        .is_some_and(ClientOutputLimiter::is_triggered);
                    if limiter_triggered {
                        if let Some((ref crag_client, ref vm_rec)) = crag_output_limit_cancel {
                            let _ = crag_client
                                .cancel_request_with_reason(
                                    vm_rec,
                                    ctx_clone.request_id.as_str(),
                                    None,
                                    Some("output_limit"),
                                )
                                .await;
                        }
                        up_stream.take();
                    }
                    if !out_bytes.is_empty() {
                        let frozen = out_bytes.freeze();
                        if let Some(tap) = debug_resp_tap.as_mut() {
                            tap.push_bytes(&frozen);
                        }
                        if tx.send(frozen).await.is_err() {
                            // The slot is free as soon as the client is gone. Only the final usage is still awaited.
                            lease_guard.client_disconnected(
                                !truncated
                                    && !limiter_triggered
                                    && !decoder.responses_has_emitted_stop()
                                    && !saw_error_event,
                            );
                            if !truncated && !limiter_triggered {
                                drain_codex_on_cancel(
                                    CodexCancelDrainCtx {
                                        up_stream: &mut up_stream,
                                        codex_interrupt: &mut codex_graceful_interrupt,
                                        reply_stream: &mut reply_stream,
                                        request_id: ctx_clone.request_id.as_str(),
                                        upstream_is_sse,
                                        framer: &mut framer,
                                        decoder: &mut decoder,
                                        encoder: encoder.as_mut(),
                                        restorer: &mut restorer,
                                        client_output_limiter: &mut client_output_limiter,
                                        usage: &mut usage,
                                        collector: &mut collector,
                                        saw_error_event: &mut saw_error_event,
                                        saw_refusal: &mut saw_refusal,
                                        observed_stop_reason: &mut observed_stop_reason,
                                        stream_error: &mut stream_error,
                                        first_token_ms: &mut first_token_ms,
                                        started_at,
                                        id_map: &id_map,
                                        mask_state: &mut mask_state,
                                        extra_billing: &mut extra_billing,
                                        stream_diagnostics: &mut stream_diagnostics,
                                        debug_resp_tap: &mut debug_resp_tap,
                                        tx: &tx,
                                    },
                                    false,
                                )
                                .await;
                            }
                            up_stream.take();
                            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                                let meta_cid = decoder
                                    .gemini_provider_result_meta()
                                    .and_then(|m| m.conversation_id.as_deref());
                                clear_gemini_continuation_ids(
                                    &gemini_cont_store,
                                    meta_cid,
                                    outbound_session_clone.as_deref(),
                                    &stream_continuation_call_ids,
                                );
                                mark_gemini_stream_conv_conflicted(
                                    record_gemini_lineage,
                                    &gemini_lineage_store,
                                    &acct_id_str,
                                    stream_base_gemini_conv_id.as_deref(),
                                    meta_cid.or(outbound_session_clone.as_deref()),
                                );
                            }
                            let mut cancel_usage = mask_state.raw_usage;
                            if limiter_triggered && usage.output_tokens.is_some() {
                                cancel_usage.output_tokens = usage.output_tokens;
                            }
                            let cancel_up_tier = decoder
                                .responses_tier()
                                .or_else(|| decoder.upstream_service_tier())
                                .map(|s| s.to_string())
                                .or_else(|| initial_upstream_service_tier.clone());
                            let cancel_eff_tier = cancel_up_tier
                                .as_deref()
                                .or(req_service_tier_conv.as_deref());
                            if let Some((delta, staged)) = emit_conv_cancelled(
                                &stream_diagnostics,
                                first_token_ms,
                                &cancel_usage,
                                &extra_billing,
                                mask_state.hide_cfg.as_ref(),
                                cancel_eff_tier,
                                cancel_up_tier.as_deref(),
                            ) {
                                let _ = auth_store
                                    .record_billing_delta_with_stage(delta, staged)
                                    .await;
                            }
                            return;
                        }
                        keepalive.reset();
                    }
                    if truncated || limiter_triggered {
                        break;
                    }
                }
                Some(Err(err)) => {
                    transport_error = Some(err.kind);
                    // Upstream TCP/UDS truncated mid-stream (#22 Rule 6): never fake a completed
                    // turn. `truncated_stream_error` decides who gets an explicit error instead.
                    truncated = true;
                    break;
                }
                None => break,
            }
        }
    }

    if limiter_triggered {
        if flush_stream_tail(
            &tx,
            Vec::new(),
            None,
            &mut restorer,
            &mut client_output_limiter,
            encoder.as_mut(),
            &mut usage,
            &mut collector,
            &mut saw_error_event,
            &mut saw_refusal,
            &mut observed_stop_reason,
            &id_map,
            false,
            debug_resp_tap.as_mut(),
            &mut mask_state,
            defer_terminal_stop.then_some(&mut deferred_stop),
        )
        .await
        .is_err()
        {
            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                let meta_cid = decoder
                    .gemini_provider_result_meta()
                    .and_then(|m| m.conversation_id.as_deref());
                clear_gemini_continuation_ids(
                    &gemini_cont_store,
                    meta_cid,
                    outbound_session_clone.as_deref(),
                    &stream_continuation_call_ids,
                );
                mark_gemini_stream_conv_conflicted(
                    record_gemini_lineage,
                    &gemini_lineage_store,
                    &acct_id_str,
                    stream_base_gemini_conv_id.as_deref(),
                    meta_cid.or(outbound_session_clone.as_deref()),
                );
            }
            let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
            let mut cancel_usage = mask_state.raw_usage;
            if usage.output_tokens.is_some() {
                cancel_usage.output_tokens = usage.output_tokens;
            }
            let cancel_up_tier = decoder
                .upstream_service_tier()
                .map(|s| s.to_string())
                .or_else(|| initial_upstream_service_tier.clone());
            let cancel_eff_tier = cancel_up_tier
                .as_deref()
                .or(req_service_tier_conv.as_deref());
            if let Some((delta, staged)) = emit_conv_cancelled(
                &stream_diagnostics,
                first_token_ms,
                &cancel_usage,
                &extra_billing,
                mask_state.hide_cfg.as_ref(),
                cancel_eff_tier,
                cancel_up_tier.as_deref(),
            ) {
                let _ = auth_store
                    .record_billing_delta_with_stage(delta, staged)
                    .await;
            }
            return;
        }
    } else if !truncated {
        let mut tail_evs = Vec::new();
        if upstream_is_sse {
            if let Some((ev_name, data)) = framer.finish_events() {
                stream_diagnostics.observe_frame(ev_name.as_deref(), &data);
                extra_billing.maybe_merge_raw_str(&data);
                if decoder
                    .decode_chunk(ev_name.as_deref(), &data, &mut tail_evs)
                    .is_err()
                {
                    truncated = true;
                }
            }
        } else if !utf8_rem.is_empty() {
            truncated = true;
        }
        if !truncated && decoder.finish(&mut tail_evs).is_err() {
            // The Codex decoder rejects EOF after activity without a terminal event.
            if is_codex_responses_stream(
                target_channel,
                &ctx_clone.endpoint_kind,
                &ctx_clone.headers,
            ) {
                transport_error = Some(crate::error::UpstreamTransportKind::StreamReset);
            }
            truncated = true;
        }
        if let Some(st) = decoder
            .responses_tier()
            .or_else(|| decoder.upstream_service_tier())
        {
            encoder.set_service_tier(Some(st));
        }
        if let Some(iters) = decoder.usage_iterations() {
            let owned = iters.to_vec();
            encoder.set_usage_iterations(Some(owned.clone()));
            if let Some(col) = collector.as_mut() {
                col.set_usage_iterations(Some(owned));
            }
        }
        // 末帧可能是唯一的正文或错误；在等待翻译前按上游原始事件记时、归因。
        collect_claude_stream_tool_use_ids(
            target_channel,
            &tail_evs,
            &id_map,
            &mut observed_claude_tool_use_ids,
            &mut open_claude_tool_indices,
        );
        observe_stream_events_for_log(
            &tail_evs,
            started_at,
            &mut first_token_ms,
            &mut observed_stop_reason,
            &mut stream_error,
        );
        guard_events(&mut tail_evs).await;
        if flush_stream_tail(
            &tx,
            tail_evs,
            reply_stream.as_mut(),
            &mut restorer,
            &mut client_output_limiter,
            encoder.as_mut(),
            &mut usage,
            &mut collector,
            &mut saw_error_event,
            &mut saw_refusal,
            &mut observed_stop_reason,
            &id_map,
            truncated,
            debug_resp_tap.as_mut(),
            &mut mask_state,
            defer_terminal_stop.then_some(&mut deferred_stop),
        )
        .await
        .is_err()
        {
            if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                let meta_cid = decoder
                    .gemini_provider_result_meta()
                    .and_then(|m| m.conversation_id.as_deref());
                clear_gemini_continuation_ids(
                    &gemini_cont_store,
                    meta_cid,
                    outbound_session_clone.as_deref(),
                    &stream_continuation_call_ids,
                );
                mark_gemini_stream_conv_conflicted(
                    record_gemini_lineage,
                    &gemini_lineage_store,
                    &acct_id_str,
                    stream_base_gemini_conv_id.as_deref(),
                    meta_cid.or(outbound_session_clone.as_deref()),
                );
            }
            let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
            let cancel_up_tier = decoder
                .upstream_service_tier()
                .map(|s| s.to_string())
                .or_else(|| initial_upstream_service_tier.clone());
            let cancel_eff_tier = cancel_up_tier
                .as_deref()
                .or(req_service_tier_conv.as_deref());
            if let Some((delta, staged)) = emit_conv_cancelled(
                &stream_diagnostics,
                first_token_ms,
                &mask_state.raw_usage,
                &extra_billing,
                mask_state.hide_cfg.as_ref(),
                cancel_eff_tier,
                cancel_up_tier.as_deref(),
            ) {
                let _ = auth_store
                    .record_billing_delta_with_stage(delta, staged)
                    .await;
            }
            return;
        }
    }

    if !truncated
        && !saw_error_event
        && let Some(read) = pending_read
    {
        read.finish(mask_state.raw_usage);
    }
    let raw_history_usage = mask_state.raw_usage;
    let cancel_persona_hide = mask_state.hide_cfg.clone();
    let mut billed_usage = mask_state.into_billed_usage();
    if limiter_triggered && usage.output_tokens.is_some() {
        billed_usage.output_tokens = usage.output_tokens;
    }
    usage = billed_usage;

    let effective_outbound_session = decoder
        .gemini_provider_result_meta()
        .and_then(|m| m.conversation_id.as_deref())
        .and_then(|s| session_id_for_log(Some(s)))
        .or_else(|| outbound_session_clone.clone());
    let collected_opt = if !truncated && !saw_error_event && !limiter_triggered {
        collector.take().and_then(|col| col.finish().ok())
    } else {
        None
    };
    let history_restored = history.as_ref().is_some_and(|ticket| ticket.restored);
    if !truncated
        && !saw_error_event
        && !limiter_triggered
        && let Some(ctx_base) = pending_context_baseline
    {
        let resp_id = collected_opt
            .as_ref()
            .map(|c| c.message_id.as_str())
            .filter(|s| !s.is_empty());
        if let Some(obs) = ctx_base.commit(
            raw_history_usage,
            resp_id,
            extra_billing.web_search_requests > 0 || !extra_billing.advisor_usage.is_empty(),
            history_restored,
        ) {
            stream_diagnostics
                .error_details
                .insert("context_limit_observe".into(), obs);
        }
    }
    // Recorded before the client sees the error event: its own retry can arrive right after.
    let mut codex_stall_cooldown_sec = None;
    if target_channel == TargetChannel::CodexOAuth
        && truncated
        && !saw_error_event
        && !saw_refusal
        && first_token_ms.is_none()
        && let Some(kind) = transport_error
    {
        if let Some(recovery) = codex_ws_recovery.as_ref() {
            super::codex_ws_fallback::cool_slot_ws_at(recovery, &slot_id_str, Instant::now());
        }
        if kind == crate::error::UpstreamTransportKind::IdleTimeout
            && let Some(nk) = lease_guard.node_key()
        {
            codex_stall_cooldown_sec =
                Some(codex_http_fallback.count_stall(nk, log_engine.now_ms()));
        }
    }
    let mut terminal_send = None;
    let gemini_log_action = if truncated || saw_error_event {
        if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
            clear_gemini_continuation_ids(
                &gemini_cont_store,
                decoder
                    .gemini_provider_result_meta()
                    .and_then(|m| m.conversation_id.as_deref()),
                effective_outbound_session.as_deref(),
                &stream_continuation_call_ids,
            );
            mark_gemini_stream_conv_conflicted(
                record_gemini_lineage,
                &gemini_lineage_store,
                &acct_id_str,
                stream_base_gemini_conv_id.as_deref(),
                effective_outbound_session.as_deref(),
            );
        }
        stream_gemini_lineage_lease.take();
        // The model did finish if its `Stop` arrived before the connection was lost.
        if !saw_error_event && let Some(stop) = deferred_stop.take() {
            let mut stop_bytes = bytes::BytesMut::new();
            let _ = encoder.encode(stop, &mut stop_bytes);
            if !stop_bytes.is_empty() {
                let frozen = stop_bytes.freeze();
                if let Some(tap) = debug_resp_tap.as_mut() {
                    tap.push_bytes(&frozen);
                }
                let _ = tx.send(frozen).await;
            }
        }
        // `saw_error_event` / `stream_error` stay untouched: they describe what the upstream sent.
        // The encoder drops this if a terminal event already went out.
        if truncated
            && !saw_error_event
            && !limiter_triggered
            && let Some(err) = truncated_stream_error(&ctx_clone.endpoint_kind, transport_error)
        {
            let mut error_bytes = bytes::BytesMut::new();
            let _ = encoder.encode(FlatStreamEvent::Error(err), &mut error_bytes);
            if !error_bytes.is_empty() {
                let frozen = error_bytes.freeze();
                if let Some(tap) = debug_resp_tap.as_mut() {
                    tap.push_bytes(&frozen);
                }
                let _ = tx.send(frozen).await;
            }
        }
        GeminiTurnLogAction::Normal
    } else {
        let plan = evaluate_gemini_tool_continuation(
            &gemini_cont_store,
            target_channel,
            is_gemini_compact,
            &acct_id_str,
            ctx_clone.request_id.as_str(),
            Some(stream_session_id_for_cont.as_str()),
            effective_outbound_session.as_deref(),
            stream_continuation_binding.as_ref(),
            &stream_continuation_call_ids,
            stream_trailing_tool_result_count,
            stream_has_trailing_tool_results,
            decoder.gemini_provider_result_meta(),
            decoder.gemini_observed_tool_calls(),
            &usage,
        );
        // Reserve downstream capacity BEFORE committing continuation or lineage state. While
        // waiting, `stream_gemini_lineage_lease` stays held and neither store exposes uncommitted
        // state; once reserved, commit + lease release + terminal send run without an `.await`.
        // Streams that did not defer `Stop` already sent their terminal frame while flushing the tail.
        let terminal_frame = if defer_terminal_stop {
            prepare_stream_terminal_frame(deferred_stop.take(), encoder.as_mut())
        } else {
            None
        };
        if let Some(frame) = terminal_frame {
            let Ok(permit) = tx.reserve().await else {
                let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                if defer_gemini_terminal_stop {
                    clear_gemini_continuation_ids(
                        &gemini_cont_store,
                        decoder
                            .gemini_provider_result_meta()
                            .and_then(|m| m.conversation_id.as_deref()),
                        effective_outbound_session.as_deref(),
                        &stream_continuation_call_ids,
                    );
                    mark_gemini_stream_conv_conflicted(
                        record_gemini_lineage,
                        &gemini_lineage_store,
                        &acct_id_str,
                        stream_base_gemini_conv_id.as_deref(),
                        effective_outbound_session.as_deref(),
                    );
                }
                stream_gemini_lineage_lease.take();
                let cancel_up_tier = decoder
                    .upstream_service_tier()
                    .map(|s| s.to_string())
                    .or_else(|| initial_upstream_service_tier.clone());
                let cancel_eff_tier = cancel_up_tier
                    .as_deref()
                    .or(req_service_tier_conv.as_deref());
                if let Some((delta, staged)) = emit_conv_cancelled(
                    &stream_diagnostics,
                    first_token_ms,
                    &raw_history_usage,
                    &extra_billing,
                    cancel_persona_hide.as_ref(),
                    cancel_eff_tier,
                    cancel_up_tier.as_deref(),
                ) {
                    let _ = auth_store
                        .record_billing_delta_with_stage(delta, staged)
                        .await;
                }
                return;
            };
            terminal_send = Some((permit, frame));
        }
        commit_gemini_tool_continuation(&gemini_cont_store, plan.store_update);
        if record_gemini_lineage {
            if let (Some(collected), Some(base_cid), Some(active_cid)) = (
                collected_opt.as_ref(),
                stream_base_gemini_conv_id.as_deref(),
                effective_outbound_session
                    .as_deref()
                    .filter(|s| is_valid_gemini_conversation_id(s)),
            ) {
                gemini_lineage_store.record_settled_turn(
                    &acct_id_str,
                    base_cid,
                    active_cid,
                    &base_items,
                    &collected.blocks,
                    decoder.gemini_observed_tool_calls(),
                    decoder
                        .gemini_provider_result_meta()
                        .is_some_and(|m| m.awaiting_tool_results),
                );
            }
        }
        stream_gemini_lineage_lease.take();
        plan.action
    };
    if record_prev {
        if let Some(collected) = collected_opt {
            let mut full_items = base_items;
            append_collected_blocks_to_items(&mut full_items, &collected.blocks);
            let full_custom_ids = collect_response_custom_call_ids(
                &base_custom_call_ids,
                &stream_custom_tool_names,
                &collected,
            );
            let full_namespaced_tools =
                collect_response_namespaced_tools(&stream_namespaced_tools, &collected);
            let wire_id =
                gateway_proto::wire::openai_responses::responses_wire_id(&collected.message_id);
            if let Some(ref hp) = committed_home_path
                && !wire_id.is_empty()
            {
                session_home_paths.record_shared(
                    format!("{}{wire_id}", hp.resp_key_prefix),
                    Arc::clone(&hp.state),
                );
            }
            prev_store.record_turn_with_metadata(
                wire_id,
                base_dirs,
                full_items,
                base_tools,
                full_custom_ids,
                stream_custom_tool_names,
                full_namespaced_tools,
                response_metadata,
                history_complete,
            );
        }
    }
    // `previous_response_id` must resolve too once the client sees the end of this turn.
    if let Some((permit, frame)) = terminal_send {
        if let Some(tap) = debug_resp_tap.as_mut() {
            tap.push_bytes(&frame);
        }
        permit.send(frame);
    }
    drop(stream_gemini_lineage_lease);

    let mid_stream_refusal = stream_error
        .as_ref()
        .and_then(|err| {
            classify_upstream_400_error(err.status, Some(&err.code), &err.message, None)
        })
        .is_some_and(|v| v.is_policy_refusal);
    // The Anthropic decoder holds `Stop` back until `message_stop`, which a truncated stream lacks.
    saw_refusal |= truncated && decoder.has_pending_refusal();
    if !mid_stream_refusal {
        super::refusal::maybe_report_safe_jev_200_policy_stop(
            pre_dispatch_gate.as_ref(),
            &ctx_clone,
            inbound_proto,
            risk_platform,
            target_channel,
            inbound_json.as_ref(),
            saw_refusal.then_some(&super::FlatStopReason::Refusal),
            observed_stop_reason.as_deref(),
            decoder.gemini_raw_finish_reason(),
            decoder.stop_details_category().as_deref(),
        );
    }
    // A refused stream cut off without an error frame is still a refusal, not an account fault.
    let ended_as_refusal = mid_stream_refusal
        || (truncated
            && saw_refusal
            && !saw_error_event
            && transport_error.is_none_or(|k| k.as_error_class() != ErrorClass::Timeout));
    let stream_error_code = stream_error.as_ref().map(|error| error.code.clone());
    let stream_error_message = stream_error
        .as_ref()
        .map(|error| error.message.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if truncated || saw_error_event {
        let exit_id = lease_guard.exit_id().map(str::to_owned);
        let failure = if ended_as_refusal {
            FailureReport {
                http_status: 400,
                error_class: ErrorClass::Refusal,
                error_message: stream_error_message.clone(),
                quota_headers: quota_hdrs,
                exit_id,
                ..FailureReport::default()
            }
        } else if is_committed_gemini_stream_channel(target_channel) {
            classify_committed_gemini_stream_failure(
                stream_error,
                decoder.gemini_last_error_json(),
                transport_error,
                quota_hdrs,
                exit_id,
            )
        } else if target_channel == TargetChannel::Siwc
            && let Some(error) = stream_error.as_ref()
            && matches!(
                error.code.as_str(),
                "subscription_sharing_usage_limit_exceeded"
                    | "subscription_sharing_usage_unavailable"
            )
        {
            let (http_status, error_class, retry_after_sec) =
                if error.code == "subscription_sharing_usage_limit_exceeded" {
                    (429, ErrorClass::QuotaExhausted, None)
                } else {
                    (503, ErrorClass::Server5xx, Some(1))
                };
            FailureReport {
                http_status,
                error_class,
                error_message: Some(error.message.clone()),
                retry_after_sec,
                quota_headers: quota_hdrs,
                exit_id,
                ..FailureReport::default()
            }
        } else if target_channel == TargetChannel::CodexOAuth
            && let Some(error) = stream_error
            && (matches!(error.status, 400 | 413 | 415 | 422)
                || (matches!(error.status, 429 | 502 | 503)
                    && crate::quota_headers::is_single_model_capacity_body(
                        &format!("{} {}", error.code, error.message).to_ascii_lowercase(),
                    )))
        {
            // Input validation belongs to the request regardless of the downstream UA, and
            // single-model capacity errors (`turn_rate_limit_exceeded` / `"Codex is at capacity"`)
            // must cool only the requested model instead of triggering a whole-node 502 ban.
            super::PendingAttemptFailure::from_canonical(error, quota_hdrs, false)
                .with_codex_account_model_unsupported(target_channel)
                .to_failure_report(exit_id)
        } else {
            let is_codex = is_codex_responses_stream(
                target_channel,
                &ctx_clone.endpoint_kind,
                &ctx_clone.headers,
            );
            let mut report = decoded_stream_failure_with_node_window(
                // One stall must not become a 502 ban for the clients without a Codex UA.
                is_codex || codex_stall_cooldown_sec.is_some(),
                lease_guard.node_key().map(|k| k.as_str()),
                transport_error,
                stream_error_code.as_deref(),
                log_engine.now_ms(),
            );
            // A committed `Timeout` is never penalised, so the isolation reports `Transport`.
            if let Some(sec) = codex_stall_cooldown_sec.filter(|&sec| sec > 0) {
                report.error_class = ErrorClass::Transport;
                report.retry_after_sec = Some(sec);
                report.error_signature = Some(CODEX_ZERO_OUTPUT_STALL_SIGNATURE.to_owned());
            }
            report.quota_headers = quota_hdrs;
            report.exit_id = exit_id;
            report
        };
        let outcome = if failure.error_class == ErrorClass::Timeout {
            ReleaseOutcome::Timeout
        } else {
            ReleaseOutcome::Error
        };
        let _ = lease_guard.release_failure(outcome, failure, None);
    } else {
        if let Some(nk) = lease_guard.node_key() {
            clear_codex_stream_drop_window(nk.as_str());
            clear_codex_zero_output_stalls(nk.as_str());
        }
        if let (Some(sk), Some(mid)) = (
            resume_session_key_clone.as_deref(),
            decoder.last_message_id(),
        ) {
            record_session_last_message_id(
                sk,
                &acct_id_str,
                &slot_id_str,
                &outbound_epoch_str,
                mid,
            );
        }
        if !limiter_triggered && let Some(ticket) = history {
            ticket.commit(raw_history_usage);
        }
        let _ = lease_guard.release_ok(
            release_ttft_from_first_token(hop_first_token_ms),
            None,
            quota_hdrs,
        );
    }

    let final_upstream_service_tier = decoder
        .upstream_service_tier()
        .map(|s| s.to_string())
        .or(initial_upstream_service_tier);
    let final_service_tier = final_upstream_service_tier
        .clone()
        .or(req_service_tier_conv);
    let total_ms = started_at.elapsed().as_millis() as i64;
    let (final_state, error_code) = if ended_as_refusal {
        (
            "refusal",
            stream_error_code
                .as_deref()
                .map(str::to_owned)
                .or_else(|| Some("refusal".to_owned())),
        )
    } else if target_channel == TargetChannel::Siwc
        && matches!(
            stream_error_code.as_deref(),
            Some(
                "subscription_sharing_usage_limit_exceeded"
                    | "subscription_sharing_usage_unavailable"
            )
        )
    {
        (
            "incomplete",
            stream_error_code.as_deref().map(str::to_owned),
        )
    } else {
        committed_stream_log_outcome(
            truncated || saw_error_event,
            transport_error,
            stream_error_code.as_deref(),
        )
    };
    let error_code = if let Some(block) = guard_result {
        stream_diagnostics.refusal_details = Some(block.details);
        Some(block.client.code.to_string())
    } else {
        error_code
    };
    let observed_stop_reason =
        observed_stop_reason.or_else(|| ended_as_refusal.then(|| "refusal".to_owned()));
    if matches!(
        target_channel,
        TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(WireProtocol::Anthropic)
    ) && !observed_claude_tool_use_ids.is_empty()
        && stop_reason_denies_tool_continuation(observed_stop_reason.as_deref(), ended_as_refusal)
    {
        let cont_scope = tool_continuation_session_scope(
            ctx_clone.api_key.id.as_str(),
            scheduler_session_clone.as_deref(),
            resume_session_key_clone.as_deref(),
        );
        non_resumable_tool_continuations.record_non_resumable_tool_ids(
            ctx_clone.api_key.id.as_str(),
            cont_scope.as_deref(),
            refusal_recovery_grace(
                decoder
                    .stop_details_category()
                    .as_deref()
                    .or(extra_billing.stop_details_category.as_deref()),
                !open_claude_tool_indices.is_empty(),
            ),
            observed_claude_tool_use_ids,
        );
    }
    if target_channel == TargetChannel::GeminiCrag
        && !stream_is_ephemeral_probe
        && !is_gemini_compact
    {
        if let Some(cid) = effective_outbound_session
            .as_deref()
            .filter(|s| is_valid_gemini_conversation_id(s))
        {
            gemini_preset_store.remember_conv_id_with_acp(
                cid,
                stream_frozen_preset.as_deref(),
                stream_session_acp.clone(),
            );
        }
    }
    match gemini_log_action {
        GeminiTurnLogAction::Normal => {
            let codex_degradation = if error_code.is_none() {
                codex_degraded_cell
                    .as_ref()
                    .and_then(|cell| cell.finalize_once())
            } else {
                None
            };
            record_usage_and_billing_standalone(
                Some(log_engine.as_ref()),
                &auth_store,
                &log_sink,
                &price_catalog,
                observability.as_ref(),
                &ctx_clone,
                inbound_json.as_deref(),
                &req_model_str,
                &up_model_str,
                &slot_id_str,
                &acct_id_str,
                target_channel,
                &usage,
                &extra_billing,
                true,
                effective_cache_ttl,
                effective_fast_mode,
                final_service_tier.as_deref(),
                total_ms,
                jev_state_clone.as_deref(),
                UnifiedUsageLogMeta {
                    overload: codex_receipt
                        .and_then(|receipt| receipt.error(stream_error_code.as_deref()?)),
                    client_session_id: client_session_clone,
                    scheduler_session_id: scheduler_session_clone,
                    outbound_session_id: effective_outbound_session,
                    inbound_device_id: device_id_clone,
                    actual_reasoning_effort: reasoning_effort_clone,
                    has_tools: attempt_has_tools,
                    attempt_count: attempt_count_val,
                    attempt_no: attempt_no_val,
                    diagnostics: stream_diagnostics,
                    attempt_started_ms: Some(attempt_started_ms_val),
                    queue_wait_ms: queue_wait_ms_val,
                    scheduling_ms: scheduling_ms_val,
                    stop_reason: observed_stop_reason,
                    first_byte_ms: Some(generic_first_byte_ms),
                    first_token_ms: first_token_ms.or(Some(generic_first_byte_ms)),
                    generation_ms: Some(total_ms.saturating_sub(generic_first_byte_ms)),
                    final_state,
                    error_code,
                    error_message: stream_error_message,
                    upstream_service_tier: decoder
                        .responses_tier()
                        .map(|s| s.to_string())
                        .or(final_upstream_service_tier),
                    service_tier_policy,
                    outbound_service_tier,
                    service_tier_trace,
                    log_cfg,
                    outbound_capture: stream_outbound_capture,
                    response_capture: debug_resp_tap,
                    intercept: intercept_clone,
                    codex_degradation,
                },
            )
            .await;
        }
        GeminiTurnLogAction::MergeIntoParent {
            parent_request_id,
            conversation_id,
            tools,
        } => {
            if !log_cfg.is_off() {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                log_sink.merge_tool_continuation(
                    &parent_request_id,
                    total_ms,
                    ToolContinuationRecord {
                        request_id: ctx_clone.request_id.to_string(),
                        ts: crate::error::format_utc_rfc3339_ms(now_ms),
                        duration_ms: total_ms,
                        conversation_id,
                        tools,
                    },
                );
            }
        }
        GeminiTurnLogAction::SkipLog => {}
    }
    inflight_guard.clear_now();
}

// The decoded runner is shared. A Codex slot alone does not identify the client.
fn is_codex_responses_stream(
    channel: TargetChannel,
    endpoint: &super::InboundEndpointKind,
    headers: &HeaderMap,
) -> bool {
    use super::InboundEndpointKind::{OpenAiResponsesHttp, OpenAiResponsesWs};
    matches!(channel, TargetChannel::CodexOAuth | TargetChannel::Siwc)
        && matches!(endpoint, OpenAiResponsesHttp | OpenAiResponsesWs)
        && headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(gateway_proto::should_use_codex_responses_keepalive)
}

fn is_committed_gemini_stream_channel(channel: TargetChannel) -> bool {
    matches!(
        channel,
        TargetChannel::GeminiCrag
            | TargetChannel::GoogleAiPlan
            | TargetChannel::ApiDirect(super::WireProtocol::Gemini)
    )
}

fn classify_committed_gemini_stream_failure(
    stream_error: Option<gateway_ir::CanonicalStreamError>,
    last_error_json: Option<&str>,
    transport: Option<crate::error::UpstreamTransportKind>,
    quota_headers: Option<QuotaHeaders>,
    exit_id: Option<String>,
) -> FailureReport {
    match stream_error {
        Some(error) if error.code.as_str() != "truncated_stream" => {
            super::PendingAttemptFailure::from_gemini_canonical(
                error,
                quota_headers,
                last_error_json,
            )
            .to_failure_report(exit_id)
        }
        _ => {
            let mut report = decoded_stream_failure(true, transport, None);
            report.quota_headers = quota_headers;
            report.exit_id = exit_id;
            report
        }
    }
}

const CODEX_STREAM_DROP_WINDOW_MS: u64 = 5 * 60_000;
const CODEX_STREAM_DROP_THRESHOLD: usize = 3;
const CODEX_STREAM_DROP_COOLDOWN_SEC: u64 = 15;
const CODEX_STREAM_DROP_MAX_NODES: usize = 4_096;

#[derive(Default)]
struct CodexStreamDropTracker {
    hits: std::collections::HashMap<CompactString, std::collections::VecDeque<u64>>,
}

impl CodexStreamDropTracker {
    fn record_drop(&mut self, node_key: &str, now_ms: u64, window_ms: u64) -> usize {
        let key = node_key.trim();
        if key.is_empty() {
            return 1;
        }
        let cutoff = now_ms.saturating_sub(window_ms);
        if !self.hits.contains_key(key) && self.hits.len() >= CODEX_STREAM_DROP_MAX_NODES {
            self.hits.retain(|_, q| {
                while q.front().is_some_and(|&ts| ts <= cutoff) {
                    q.pop_front();
                }
                !q.is_empty()
            });
            if self.hits.len() >= CODEX_STREAM_DROP_MAX_NODES {
                if let Some(oldest) = self
                    .hits
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied().unwrap_or(0))
                    .map(|(k, _)| k.clone())
                {
                    self.hits.remove(&oldest);
                }
            }
        }
        let q = self.hits.entry(CompactString::from(key)).or_default();
        while q.front().is_some_and(|&ts| ts <= cutoff) {
            q.pop_front();
        }
        q.push_back(now_ms);
        q.len()
    }

    fn clear(&mut self, node_key: &str) {
        self.hits.remove(node_key.trim());
    }
}

static CODEX_STREAM_DROP_TRACKER: std::sync::LazyLock<parking_lot::Mutex<CodexStreamDropTracker>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(CodexStreamDropTracker::default()));

fn clear_codex_stream_drop_window(node_key: &str) {
    CODEX_STREAM_DROP_TRACKER.lock().clear(node_key);
}

/// `response.created` arrived, then nothing until the idle timeout. Unlike a dropped connection
/// this follows the account, so switching the transport does not help.
pub(super) const CODEX_ZERO_OUTPUT_STALL_SIGNATURE: &str = "codex_repeated_zero_output_stall";
/// Each hit already took a whole idle timeout, which can be set up to an hour. The window holds
/// three of the longest ones in a row.
const CODEX_ZERO_OUTPUT_STALL_WINDOW_MS: u64 = 3 * 60 * 60_000;
const CODEX_ZERO_OUTPUT_STALL_THRESHOLD: usize = 3;
/// Not above the scheduler's 60s persistence limit: the isolation stays in memory.
const CODEX_ZERO_OUTPUT_STALL_COOLDOWN_SEC: u64 = 60;

static CODEX_ZERO_OUTPUT_STALLS: std::sync::LazyLock<parking_lot::Mutex<CodexStreamDropTracker>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(CodexStreamDropTracker::default()));

/// Count one stall. Returns the node cooldown in seconds, 0 below the threshold.
pub(super) fn record_codex_zero_output_stall(node_key: &str, now_ms: u64) -> u64 {
    let hits = CODEX_ZERO_OUTPUT_STALLS.lock().record_drop(
        node_key,
        now_ms,
        CODEX_ZERO_OUTPUT_STALL_WINDOW_MS,
    );
    if hits >= CODEX_ZERO_OUTPUT_STALL_THRESHOLD {
        CODEX_ZERO_OUTPUT_STALL_COOLDOWN_SEC
    } else {
        0
    }
}

pub(super) fn clear_codex_zero_output_stalls(node_key: &str) {
    CODEX_ZERO_OUTPUT_STALLS.lock().clear(node_key);
}

fn decoded_stream_failure_with_node_window(
    codex: bool,
    node_key: Option<&str>,
    transport: Option<crate::error::UpstreamTransportKind>,
    event_code: Option<&str>,
    now_ms: u64,
) -> FailureReport {
    let mut report = decoded_stream_failure(codex, transport, event_code);
    if codex
        && report.http_status == 200
        && matches!(
            report.error_class,
            ErrorClass::RequestProtocol | ErrorClass::Transport
        )
        && let Some(nk) = node_key.map(str::trim).filter(|s| !s.is_empty())
    {
        let drop_count =
            CODEX_STREAM_DROP_TRACKER
                .lock()
                .record_drop(nk, now_ms, CODEX_STREAM_DROP_WINDOW_MS);
        if drop_count >= CODEX_STREAM_DROP_THRESHOLD {
            report.error_class = ErrorClass::Transport;
            report.retry_after_sec = Some(CODEX_STREAM_DROP_COOLDOWN_SEC);
            report.error_signature = Some("codex_repeated_midstream_drop".to_owned());
        }
    }
    report
}

// A committed Codex stream can end without a terminal frame. A lost stream
// alone is not evidence that the entire account returned HTTP 502.
fn decoded_stream_failure(
    codex: bool,
    transport: Option<crate::error::UpstreamTransportKind>,
    event_code: Option<&str>,
) -> FailureReport {
    if codex {
        // Preserve explicit upstream errors even if the socket subsequently resets.
        let class = match event_code {
            Some("stream_timeout") => Some((200, ErrorClass::Timeout)),
            Some("server_is_overloaded" | "overloaded_error") => {
                Some((503, ErrorClass::Overloaded529))
            }
            Some("upstream_stream_error" | "stream_reset" | "stream_disconnected") => {
                Some((200, ErrorClass::Transport))
            }
            Some(_) => None,
            None => Some((
                200,
                transport.map_or(ErrorClass::RequestProtocol, |kind| kind.as_error_class()),
            )),
        };
        if let Some((http_status, error_class)) = class {
            return FailureReport {
                http_status,
                error_class,
                // Transient stream/overload faults sink within the tier without a node-wide 502 ban.
                retry_after_sec: Some(0),
                ..FailureReport::default()
            };
        }
    }
    FailureReport {
        http_status: 502,
        error_class: ErrorClass::Server5xx,
        ..FailureReport::default()
    }
}

#[cfg(test)]
mod decoded_failure_tests {
    use super::*;
    use crate::error::UpstreamTransportKind::{IdleTimeout, StreamReset};

    #[test]
    fn truncation_error_is_openai_only_and_names_the_timeout() {
        use super::super::InboundEndpointKind::*;
        for endpoint in [
            OpenAiResponsesHttp,
            OpenAiResponsesWs,
            OpenAiChatCompletions,
        ] {
            for (transport, code, status) in [
                (Some(IdleTimeout), "stream_timeout", 504),
                (Some(StreamReset), "server_error", 502),
                (None, "server_error", 502),
            ] {
                let err = truncated_stream_error(&endpoint, transport).unwrap();
                assert_eq!((err.code.as_str(), err.status), (code, status));
                assert!(err.retryable);
            }
        }
        let gemini = Gemini {
            path_and_query: String::new(),
        };
        for endpoint in [AnthropicMessages, gemini] {
            assert_eq!(truncated_stream_error(&endpoint, Some(IdleTimeout)), None);
            assert_eq!(truncated_stream_error(&endpoint, None), None);
        }
    }

    #[test]
    fn only_codex_clients_on_managed_responses_streams_opt_in() {
        use super::super::{InboundEndpointKind::*, WireProtocol};
        use TargetChannel::*;
        let mut h = HeaderMap::new();
        h.insert(
            http::header::USER_AGENT,
            "codex-tui/0.179.0".parse().unwrap(),
        );
        for endpoint in [OpenAiResponsesHttp, OpenAiResponsesWs] {
            assert!(is_codex_responses_stream(CodexOAuth, &endpoint, &h));
            for channel in [
                CcNativeCrag,
                CcNativeShm,
                GeminiCrag,
                GoogleAiPlan,
                ApiDirect(WireProtocol::Anthropic),
                ApiDirect(WireProtocol::OpenAiResponses),
            ] {
                assert!(!is_codex_responses_stream(channel, &endpoint, &h));
            }
        }
        assert!(!is_codex_responses_stream(
            CodexOAuth,
            &AnthropicMessages,
            &h
        ));
        assert!(!is_codex_responses_stream(
            CodexOAuth,
            &OpenAiChatCompletions,
            &h
        ));
        h.insert("session-id", "shared".parse().unwrap());
        for ua in ["claude-cli/2.1", "openai-python/1", "opencode/1", ""] {
            h.insert(http::header::USER_AGENT, ua.parse().unwrap());
            assert!(!is_codex_responses_stream(
                CodexOAuth,
                &OpenAiResponsesWs,
                &h
            ));
        }
    }

    #[test]
    fn codex_eof_or_reset_does_not_report_an_account_502() {
        for (kind, code) in [
            (Some(StreamReset), Some("stream_disconnected")),
            (Some(StreamReset), None),
            (None, Some("upstream_stream_error")),
        ] {
            let report = decoded_stream_failure(true, kind, code);
            assert_eq!(report.error_class, ErrorClass::Transport);
            assert_eq!(report.retry_after_sec, Some(0));
            assert_eq!(report.http_status, 200);
        }
        assert_eq!(
            decoded_stream_failure(true, None, None).error_class,
            ErrorClass::RequestProtocol
        );
        for (kind, code) in [(Some(IdleTimeout), None), (None, Some("stream_timeout"))] {
            assert_eq!(
                decoded_stream_failure(true, kind, code).error_class,
                ErrorClass::Timeout
            );
        }
        for code in ["server_is_overloaded", "overloaded_error"] {
            let report = decoded_stream_failure(true, None, Some(code));
            assert_eq!(report.error_class, ErrorClass::Overloaded529);
            assert_eq!(report.http_status, 503);
            assert_eq!(report.retry_after_sec, Some(0));
        }
    }
    #[test]
    fn explicit_errors_and_other_channels_retain_previous_policy() {
        for code in [
            "server_error",
            "rate_limit_exceeded",
            "authentication_error",
            "unknown",
        ] {
            let report = decoded_stream_failure(true, Some(StreamReset), Some(code));
            assert_eq!(report.error_class, ErrorClass::Server5xx);
            assert_eq!(report.retry_after_sec, None);
        }
        assert_eq!(decoded_stream_failure(false, None, None).http_status, 502);
    }

    #[test]
    fn codex_repeated_midstream_eof_escalates_to_short_cooldown_and_clears_on_ok() {
        let nk = "codex_vm:midstream_drop_test_1";
        clear_codex_stream_drop_window(nk);

        for i in 0..2u64 {
            let r = decoded_stream_failure_with_node_window(
                true,
                Some(nk),
                None,
                None,
                100_000 + i * 1_000,
            );
            assert_eq!(r.error_class, ErrorClass::RequestProtocol);
            assert_eq!(r.retry_after_sec, Some(0));
        }

        let r3 = decoded_stream_failure_with_node_window(true, Some(nk), None, None, 102_000);
        assert_eq!(r3.error_class, ErrorClass::Transport);
        assert_eq!(r3.retry_after_sec, Some(CODEX_STREAM_DROP_COOLDOWN_SEC));
        assert_eq!(
            r3.error_signature.as_deref(),
            Some("codex_repeated_midstream_drop")
        );

        clear_codex_stream_drop_window(nk);
        let r_after = decoded_stream_failure_with_node_window(true, Some(nk), None, None, 103_000);
        assert_eq!(r_after.error_class, ErrorClass::RequestProtocol);
        assert_eq!(r_after.retry_after_sec, Some(0));
        clear_codex_stream_drop_window(nk);
    }

    #[test]
    fn zero_output_stalls_isolate_only_when_repeated_within_the_window() {
        let nk = "codex_vm:zero_output_stall_test_1";
        let isolated = CODEX_ZERO_OUTPUT_STALL_COOLDOWN_SEC;
        const {
            assert!(
                CODEX_ZERO_OUTPUT_STALL_COOLDOWN_SEC * 1_000
                    <= scheduler_core::health::LONG_COOLDOWN_PERSIST_THRESHOLD_MS
            );
        }
        assert_eq!(record_codex_zero_output_stall(nk, 1_000_000), 0);
        assert_eq!(record_codex_zero_output_stall(nk, 1_180_000), 0);
        assert_eq!(record_codex_zero_output_stall(nk, 1_360_000), isolated);

        // A successful turn starts over.
        clear_codex_zero_output_stalls(nk);
        assert_eq!(record_codex_zero_output_stall(nk, 1_400_000), 0);
        assert_eq!(record_codex_zero_output_stall(nk, 1_500_000), 0);

        // Serial stalls of 1200s each still add up.
        clear_codex_zero_output_stalls(nk);
        assert_eq!(record_codex_zero_output_stall(nk, 2_000_000), 0);
        assert_eq!(record_codex_zero_output_stall(nk, 3_230_000), 0);
        assert_eq!(record_codex_zero_output_stall(nk, 4_460_000), isolated);

        // Stalls outside the window do not add up.
        let later = 4_460_000 + CODEX_ZERO_OUTPUT_STALL_WINDOW_MS;
        assert_eq!(record_codex_zero_output_stall(nk, later), 0);
        clear_codex_zero_output_stalls(nk);
    }

    #[test]
    fn committed_gemini_stream_errors_and_truncations_avoid_spurious_502_bans() {
        let late_503 = classify_committed_gemini_stream_failure(
            Some(gateway_ir::CanonicalStreamError {
                code: CompactString::const_new("UNAVAILABLE"),
                message: "The service is currently unavailable.".to_owned(),
                status: 503,
                retryable: true,
                is_context_length_exceeded: false,
            }),
            Some(
                r#"{"error":{"code":503,"status":"UNAVAILABLE","message":"The service is currently unavailable."}}"#,
            ),
            None,
            None,
            None,
        );
        assert_eq!(late_503.error_class, ErrorClass::Overloaded529);
        assert_eq!(late_503.http_status, 503);

        let late_403 = classify_committed_gemini_stream_failure(
            Some(gateway_ir::CanonicalStreamError {
                code: CompactString::const_new("PERMISSION_DENIED"),
                message: "Verify your account to continue.".to_owned(),
                status: 403,
                retryable: false,
                is_context_length_exceeded: false,
            }),
            Some(
                r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","metadata":{"validationUrl":"https://accounts.google.com/signin/continue?sarp=1"}}]}}"#,
            ),
            None,
            None,
            None,
        );
        assert_eq!(late_403.error_class, ErrorClass::AuthError);
        assert_eq!(
            late_403.error_signature.as_deref(),
            Some("gemini_account_verification_required")
        );
        assert_eq!(
            late_403.action_url.as_deref(),
            Some("https://accounts.google.com/signin/continue?sarp=1")
        );

        let late_401 = classify_committed_gemini_stream_failure(
            Some(gateway_ir::CanonicalStreamError {
                code: CompactString::const_new("UNAUTHENTICATED"),
                message: "Request had invalid authentication credentials.".to_owned(),
                status: 401,
                retryable: false,
                is_context_length_exceeded: false,
            }),
            Some(
                r#"{"error":{"code":401,"status":"UNAUTHENTICATED","message":"Request had invalid authentication credentials."}}"#,
            ),
            None,
            None,
            None,
        );
        assert_eq!(late_401.error_class, ErrorClass::AuthError);
        assert_eq!(
            late_401.error_signature.as_deref(),
            Some("gemini_auth_failed")
        );

        let idle_timeout =
            classify_committed_gemini_stream_failure(None, None, Some(IdleTimeout), None, None);
        assert_eq!(idle_timeout.error_class, ErrorClass::Timeout);

        let reset =
            classify_committed_gemini_stream_failure(None, None, Some(StreamReset), None, None);
        assert_eq!(reset.error_class, ErrorClass::Transport);
        assert_eq!(reset.retry_after_sec, Some(0));

        let clean_eof = classify_committed_gemini_stream_failure(None, None, None, None, None);
        assert_eq!(clean_eof.error_class, ErrorClass::RequestProtocol);

        for channel in [
            TargetChannel::GeminiCrag,
            TargetChannel::ApiDirect(super::super::WireProtocol::Gemini),
            TargetChannel::GoogleAiPlan,
        ] {
            assert!(is_committed_gemini_stream_channel(channel));
        }
        assert!(!is_committed_gemini_stream_channel(
            TargetChannel::CcNativeCrag
        ));

        let truncated_stream_err = gateway_ir::CanonicalStreamError {
            code: CompactString::const_new("truncated_stream"),
            message: "Google stream ended before interaction.completed".to_owned(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        };
        let trunc_clean = classify_committed_gemini_stream_failure(
            Some(truncated_stream_err.clone()),
            None,
            None,
            None,
            None,
        );
        assert_eq!(trunc_clean.error_class, ErrorClass::RequestProtocol);

        let trunc_idle = classify_committed_gemini_stream_failure(
            Some(truncated_stream_err.clone()),
            None,
            Some(IdleTimeout),
            None,
            None,
        );
        assert_eq!(trunc_idle.error_class, ErrorClass::Timeout);

        let trunc_reset = classify_committed_gemini_stream_failure(
            Some(truncated_stream_err),
            None,
            Some(StreamReset),
            None,
            None,
        );
        assert_eq!(trunc_reset.error_class, ErrorClass::Transport);
        assert_eq!(trunc_reset.retry_after_sec, Some(0));

        let late_502_generic = classify_committed_gemini_stream_failure(
            Some(gateway_ir::CanonicalStreamError {
                code: CompactString::const_new("internal_error"),
                message: "Unexpected backend failure".to_owned(),
                status: 502,
                retryable: true,
                is_context_length_exceeded: false,
            }),
            None,
            None,
            None,
            None,
        );
        assert_eq!(late_502_generic.error_class, ErrorClass::Server5xx);
    }
}

/// Only a measured first token is a TTFT sample for the quality stats. An unmeasured success
/// (non-streaming attempt, or a stream whose first token was not observed) reports no TTFT
/// rather than the request-clock elapsed time, which would charge queue wait, earlier failed
/// attempts and the whole generation to the node's EWMA (#4495 follow-up).
fn release_ttft_from_first_token(first_token_ms: Option<i64>) -> Option<u64> {
    first_token_ms.map(|ms| ms.max(0) as u64)
}

#[cfg(test)]
mod release_ttft_tests {
    use super::release_ttft_from_first_token;

    #[test]
    fn only_a_measured_first_token_is_a_ttft_sample() {
        assert_eq!(release_ttft_from_first_token(None), None);
        assert_eq!(release_ttft_from_first_token(Some(1234)), Some(1234));
        assert_eq!(release_ttft_from_first_token(Some(-5)), Some(0));
    }
}
