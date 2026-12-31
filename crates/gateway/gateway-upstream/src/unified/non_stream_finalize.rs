//! Non-streaming response collection and post-lease-release finalization helpers.
//!
//! Extracted verbatim from `execute_unified_inner` Step 5 non-streaming paths. Lease commit/release,
//! sanitizer prefix-cache confirmation, quota-read completion, and all retry/failover error branches
//! remain directly inside `execute_unified_inner`.

use super::{
    AnyUpstreamDecoder, Arc, AttemptDiagnostics, BTreeMap, Bytes, CanonicalStreamError, CcIdentity,
    ClientCancelDropState, ClientResponseRenderer, ClientWireOptions, CollectedFlatResponse,
    CompactString, DebugOutboundCapture, DebugResponseCapture, ExtraBillingUsage, FailoverRunner,
    FlatBlock, FlatStopReason, GatewayError, GeminiSessionAcp, GeminiToolContinuationEntry,
    GeminiTurnLogAction, HeaderMap, HeaderName, HeaderValue, InboundEndpointKind, Instant,
    MAX_UPSTREAM_JSON_BYTES, NormalizedFlatRequest, ParsedInbound, PersonaHideConfig,
    PersonaResponseMaskConfig, ProtoCacheTtl, RenderedClientResponse, ResolvedRequestLog,
    SlotContext, SseCollectionDeadline, SseEventData, StatusCode, TargetChannel,
    ToolContinuationRecord, UnifiedRawStream, UnifiedRequestContext, UnifiedUsageLogMeta, Value,
    WireProtocol, advisor_usage_from_iterations_json, append_collected_blocks_to_items,
    apply_persona_hide_to_flat_usage, assemble_native_anthropic_message_from_sse_with_id_map,
    build_client_response_renderer, collect_response_custom_call_ids,
    collect_response_namespaced_tools, finalize_gemini_tool_continuation,
    finalize_native_anthropic_json_with_id_map, flat_stop_reason_to_log,
    hide_persona_usage_in_place, is_valid_gemini_conversation_id, json,
    mask_persona_response_message_in_place, mask_persona_response_text, new_upstream_sse_framer,
    observe_sse_billing_frame, record_session_last_message_id, refusal_recovery_grace,
    response_history_directives, session_id_for_log, stop_reason_denies_tool_continuation,
    tool_continuation_session_scope,
};

pub(super) struct NativeAnthropicRestoreCtx<'a> {
    pub(super) account_id: &'a str,
    pub(super) effective_tool_id_seed: Option<&'a str>,
    pub(super) tool_id_restore: &'a BTreeMap<String, String>,
    pub(super) tool_name_restore: &'a BTreeMap<String, String>,
    pub(super) text_path_restore: Option<&'a gateway_ir::AttemptIdMap>,
}

pub(super) async fn collect_native_anthropic_non_stream(
    up_stream: &mut UnifiedRawStream,
    upstream_is_sse: bool,
    collection: &mut SseCollectionDeadline,
    diagnostics: &mut AttemptDiagnostics,
    cancel_state: &mut ClientCancelDropState,
    restore: NativeAnthropicRestoreCtx<'_>,
) -> Result<gateway_proto::wire::anthropic::NativeAnthropicMessageResult, CanonicalStreamError> {
    let NativeAnthropicRestoreCtx {
        account_id,
        effective_tool_id_seed,
        tool_id_restore,
        tool_name_restore,
        text_path_restore,
    } = restore;
    if !upstream_is_sse {
        match tokio::time::timeout_at(
            collection.at,
            up_stream.collect_bounded(MAX_UPSTREAM_JSON_BYTES),
        )
        .await
        {
            Ok(Ok(bytes)) => {
                if let Ok(body) = serde_json::from_slice::<Value>(&bytes) {
                    diagnostics.observe_body(&body);
                }
                finalize_native_anthropic_json_with_id_map(
                    &bytes,
                    Some(account_id),
                    effective_tool_id_seed,
                    (!tool_id_restore.is_empty()).then_some(tool_id_restore),
                    (!tool_name_restore.is_empty()).then_some(tool_name_restore),
                    text_path_restore,
                )
            }
            Ok(Err(e)) => Err(CanonicalStreamError {
                code: CompactString::const_new("upstream_stream_error"),
                message: e.to_string(),
                status: 502,
                retryable: true,
                is_context_length_exceeded: false,
            }),
            Err(_) => Err(collection.timeout()),
        }
    } else {
        let mut framer = new_upstream_sse_framer();
        let mut frames: Vec<SseEventData> = Vec::new();
        let mut total_sse_bytes: usize = 0;
        let mut stream_err: Option<CanonicalStreamError> = None;
        loop {
            match tokio::time::timeout_at(collection.at, up_stream.next_chunk()).await {
                Ok(Some(Ok(chunk))) => {
                    total_sse_bytes = total_sse_bytes.saturating_add(chunk.len());
                    if total_sse_bytes > MAX_UPSTREAM_JSON_BYTES {
                        stream_err = Some(CanonicalStreamError {
                            code: CompactString::const_new("upstream_response_too_large"),
                            message: format!(
                                "upstream non-streaming SSE response exceeded {MAX_UPSTREAM_JSON_BYTES} bytes"
                            ),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        });
                        break;
                    }
                    let batch = match framer.push_events(&chunk) {
                        Ok(batch) => batch,
                        Err(e) => {
                            stream_err = Some(CanonicalStreamError {
                                code: CompactString::const_new("upstream_response_too_large"),
                                message: e.to_string(),
                                status: 502,
                                retryable: false,
                                is_context_length_exceeded: false,
                            });
                            break;
                        }
                    };
                    collection.observe_sse(&batch);
                    for (name, data) in &batch {
                        diagnostics.observe_frame(name.as_deref(), data);
                        observe_sse_billing_frame(
                            name.as_deref(),
                            data,
                            &mut cancel_state.observed_usage,
                            &mut cancel_state.extra_billing,
                            &mut cancel_state.observed_service_tier,
                            &mut None,
                        );
                    }
                    frames.extend(batch);
                }
                Ok(Some(Err(e))) => {
                    stream_err = Some(CanonicalStreamError {
                        code: CompactString::const_new("upstream_truncated"),
                        message: e.to_string(),
                        status: 502,
                        retryable: false,
                        is_context_length_exceeded: false,
                    });
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    stream_err = Some(collection.timeout());
                    break;
                }
            }
        }
        if let Some(err) = stream_err {
            Err(err)
        } else {
            if let Some((name, data)) = framer.finish_events() {
                diagnostics.observe_frame(name.as_deref(), &data);
                frames.push((name, data));
            }
            assemble_native_anthropic_message_from_sse_with_id_map(
                &frames,
                Some(account_id),
                effective_tool_id_seed,
                (!tool_id_restore.is_empty()).then_some(tool_id_restore),
                (!tool_name_restore.is_empty()).then_some(tool_name_restore),
                text_path_restore,
            )
        }
    }
}

pub(super) struct NativeAnthropicFinalizeArgs<'a> {
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) inbound_body_json: &'a Value,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) slot_ctx: &'a SlotContext,
    pub(super) node_id: &'a str,
    pub(super) upstream_model: &'a str,
    pub(super) target_channel: TargetChannel,
    pub(super) is_official_aux: bool,
    /// Platform of the serving account when a refusal may be written back, else `None`.
    pub(super) risk_platform: Option<&'static str>,
    pub(super) attempt_outbound_epoch: &'a str,
    pub(super) effective_pre_session_id: &'a Option<CompactString>,
    pub(super) effective_client_session_id: &'a Option<String>,
    pub(super) attempt_outbound_session_id: &'a Option<String>,
    pub(super) effective_device_id: &'a Option<CompactString>,
    pub(super) attempt_reasoning_effort: &'a Option<String>,
    pub(super) attempt_has_tools: bool,
    pub(super) attempt_idx: usize,
    pub(super) total_hops: usize,
    pub(super) hop_started_ms: u64,
    pub(super) attempt_queue_wait_ms: Option<i64>,
    pub(super) attempt_scheduling_ms: Option<i64>,
    pub(super) diagnostics: &'a AttemptDiagnostics,
    pub(super) cc_identity: Option<&'a Arc<CcIdentity>>,
    pub(super) up_headers: &'a HeaderMap,
    pub(super) attempt_persona_mask: &'a Option<PersonaResponseMaskConfig>,
    pub(super) attempt_persona_hide: &'a Option<PersonaHideConfig>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) effective_fast_mode: bool,
    pub(super) jev_state: &'a Option<String>,
    pub(super) intercept: &'a Option<String>,
    pub(super) started_at: Instant,
    pub(super) deadline: Instant,
    pub(super) inflight_token: &'a Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) attempt_outbound_capture: Option<DebugOutboundCapture>,
}

pub(super) struct CollectedNonStreamFinalizeArgs<'a> {
    pub(super) response_metadata: super::session_stores::ResponseMetadata,
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) inbound_body_json: &'a Value,
    pub(super) inbound_proto: WireProtocol,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) shared_flat: &'a Arc<NormalizedFlatRequest>,
    pub(super) slot_ctx: &'a SlotContext,
    pub(super) node_id: &'a str,
    pub(super) upstream_model: &'a str,
    pub(super) target_channel: TargetChannel,
    pub(super) is_official_aux: bool,
    pub(super) is_ephemeral_probe: bool,
    pub(super) is_gemini_compact: bool,
    /// Platform of the serving account when a refusal may be written back, else `None`.
    pub(super) risk_platform: Option<&'static str>,
    pub(super) session_id: &'a CompactString,
    pub(super) attempt_outbound_epoch: &'a str,
    pub(super) effective_pre_session_id: &'a Option<CompactString>,
    pub(super) attempt_outbound_session_id: &'a Option<String>,
    pub(super) effective_device_id: &'a Option<CompactString>,
    pub(super) attempt_reasoning_effort: &'a Option<String>,
    pub(super) attempt_has_tools: bool,
    pub(super) attempt_idx: usize,
    pub(super) total_hops: usize,
    pub(super) hop_started_ms: u64,
    pub(super) attempt_queue_wait_ms: Option<i64>,
    pub(super) attempt_scheduling_ms: Option<i64>,
    pub(super) diagnostics: &'a AttemptDiagnostics,
    pub(super) cc_identity: Option<&'a Arc<CcIdentity>>,
    pub(super) up_headers: &'a HeaderMap,
    pub(super) attempt_persona_mask: &'a Option<PersonaResponseMaskConfig>,
    pub(super) attempt_persona_hide: &'a Option<PersonaHideConfig>,
    pub(super) session_acp: &'a Option<GeminiSessionAcp>,
    pub(super) attempt_continuation_binding: &'a Option<GeminiToolContinuationEntry>,
    pub(super) attempt_continuation_call_ids: &'a [String],
    pub(super) trailing_tool_result_count: usize,
    pub(super) has_trailing_tool_results: bool,
    pub(super) attempt_base_gemini_conv_id: Option<&'a str>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) effective_fast_mode: bool,
    pub(super) jev_state: &'a Option<String>,
    pub(super) intercept: &'a Option<String>,
    pub(super) started_at: Instant,
    pub(super) deadline: Instant,
    pub(super) inflight_token: &'a Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) attempt_outbound_capture: Option<DebugOutboundCapture>,
    pub(super) codex_degraded_cell: Option<Arc<crate::codex_degraded::CodexDegradedCell>>,
    pub(super) committed_home_path: Option<&'a super::attempt_prep::PendingHomePathCommit>,
}

impl FailoverRunner {
    pub(super) async fn finalize_native_anthropic_non_stream_response(
        &self,
        mut native: gateway_proto::wire::anthropic::NativeAnthropicMessageResult,
        cancel_state: &mut ClientCancelDropState,
        reply_injection: Option<&std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>>,
        args: NativeAnthropicFinalizeArgs<'_>,
    ) -> RenderedClientResponse {
        // The response side of `claude-translation`: the native passthrough keeps its raw
        // Anthropic body, so the segments are appended to the content blocks directly —
        // display copy only, never touching usage or the gateway's records.
        if let Some(reply) = reply_injection
            && let Ok(mut body) = serde_json::from_slice::<Value>(&native.body_bytes)
            && let Some(Value::Array(content)) = body.get_mut("content")
        {
            for block in content.iter_mut() {
                let Some(obj) = block.as_object_mut() else {
                    continue;
                };
                if obj.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let has_citations = obj
                    .get("citations")
                    .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()));
                let empty = Value::String(String::new());
                let text = obj.get("text").unwrap_or(&empty).as_str().unwrap_or("");
                if has_citations || text.is_empty() {
                    continue;
                }
                let tail = crate::reply_injection::suffix(reply.as_ref(), text, false).await;
                if !tail.is_empty() {
                    obj.insert("text".to_owned(), Value::String(format!("{text}{tail}")));
                }
            }
            native.body_bytes = Bytes::from(serde_json::to_vec(&body).unwrap_or_default());
        }
        let NativeAnthropicFinalizeArgs {
            ctx,
            parsed_inbound,
            inbound_body_json,
            facts,
            slot_ctx,
            node_id,
            upstream_model,
            target_channel,
            is_official_aux,
            risk_platform,
            attempt_outbound_epoch,
            effective_pre_session_id,
            effective_client_session_id,
            attempt_outbound_session_id,
            effective_device_id,
            attempt_reasoning_effort,
            attempt_has_tools,
            attempt_idx,
            total_hops,
            hop_started_ms,
            attempt_queue_wait_ms,
            attempt_scheduling_ms,
            diagnostics,
            cc_identity,
            up_headers,
            attempt_persona_mask,
            attempt_persona_hide,
            effective_cache_ttl,
            effective_fast_mode,
            jev_state,
            intercept,
            started_at,
            deadline,
            inflight_token,
            log_cfg,
            attempt_outbound_capture,
        } = args;
        if !is_official_aux && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens {
            if let (Some(sk), Some(mid)) =
                (facts.session_key.as_deref(), native.message_id.as_deref())
            {
                record_session_last_message_id(
                    sk,
                    slot_ctx.account_id.as_str(),
                    slot_ctx.slot_id.as_str(),
                    attempt_outbound_epoch,
                    mid,
                );
            }
        }
        // Proactively record any `tool_use` IDs emitted by a refused turn.
        let native_stop_str = flat_stop_reason_to_log(&native.stop_reason);
        if stop_reason_denies_tool_continuation(
            native_stop_str.as_deref(),
            matches!(native.stop_reason, FlatStopReason::Refusal),
        ) && native.body_bytes.windows(10).any(|w| w == b"\"tool_use\"")
            && let Ok(val) = serde_json::from_slice::<Value>(&native.body_bytes)
            && let Some(content) = val.get("content").and_then(Value::as_array)
        {
            let ids: Vec<&str> = content
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(|b| b.get("id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !ids.is_empty() {
                let cont_scope = tool_continuation_session_scope(
                    ctx.api_key.id.as_str(),
                    effective_pre_session_id.as_deref(),
                    facts.session_key.as_deref(),
                );
                self.non_resumable_tool_continuations()
                    .record_non_resumable_tool_ids(
                        ctx.api_key.id.as_str(),
                        cont_scope.as_deref(),
                        refusal_recovery_grace(native.stop_details_category.as_deref(), false),
                        ids,
                    );
            }
        }
        // HTTP 200 responses with `stop_reason == Refusal` must NOT ban sessions/devices or
        // poison `refusal_guards`; only genuine upstream HTTP 400 responses may trigger bans.
        // Structured upstream policy stops (`refusal` / `content_filter`) do feed Safe-JEV's
        // opt-in async telemetry when Safe-JEV previously passed the request.
        super::refusal::maybe_report_safe_jev_200_policy_stop(
            self.pre_dispatch().as_ref(),
            ctx,
            WireProtocol::Anthropic,
            risk_platform,
            target_channel,
            parsed_inbound.raw_json_arc().as_ref(),
            Some(&native.stop_reason),
            native_stop_str.as_deref(),
            None,
            None,
        );
        let _ = (inbound_body_json, &deadline, &inflight_token);
        let mut extra_billing = ExtraBillingUsage::default();
        if native.web_search_requests > 0 {
            extra_billing.web_search_requests = native.web_search_requests;
        }
        if let Some(ref iters) = native.usage_iterations {
            let synth_usage = json!({ "iterations": iters });
            let adv = advisor_usage_from_iterations_json(&synth_usage);
            if !adv.is_empty() {
                extra_billing.advisor_usage_json = serde_json::to_string(&adv).ok();
                extra_billing.advisor_usage = adv;
            }
        }
        let req_service_tier = parsed_inbound.raw_json_arc().and_then(|v| {
            v.get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let eff_service_tier = native
            .service_tier
            .as_deref()
            .map(str::to_owned)
            .or(req_service_tier);
        if cc_identity.is_some()
            || attempt_persona_mask.is_some()
            || attempt_persona_hide
                .as_ref()
                .is_some_and(PersonaHideConfig::is_active)
        {
            if let Ok(mut msg_val) = serde_json::from_slice::<Value>(&native.body_bytes) {
                let mut modified =
                    cc_identity.is_some_and(|identity| identity.restore_message(&mut msg_val));
                if let Some(mask_cfg) = attempt_persona_mask {
                    modified |= mask_persona_response_message_in_place(&mut msg_val, mask_cfg);
                }
                if let Some(hide_cfg) = attempt_persona_hide {
                    if hide_cfg.is_active() {
                        if let Some(u) = msg_val.get_mut("usage") {
                            modified |= hide_persona_usage_in_place(u, hide_cfg);
                        }
                    }
                }
                if modified {
                    if let Ok(bytes) = serde_json::to_vec(&msg_val) {
                        native.body_bytes = Bytes::from(bytes);
                    }
                }
            }
            if let Some(hide_cfg) = attempt_persona_hide {
                apply_persona_hide_to_flat_usage(&mut native.usage, hide_cfg);
            }
        }
        let total_ms = started_at.elapsed().as_millis() as i64;
        let mut rendered = RenderedClientResponse::json(StatusCode::OK, native.body_bytes);
        if let Some(identity) = cc_identity {
            identity.restore_headers(
                up_headers,
                diagnostics.cc_echo_headers,
                &mut rendered.headers,
            );
        }
        let response_capture = log_cfg.is_debug().then(|| {
            DebugResponseCapture::from_bytes(
                rendered.status.as_u16(),
                &rendered.headers,
                &rendered.body,
                log_cfg.max_debug_body_chars,
            )
        });
        cancel_state.mark_finalized();
        self.record_unified_usage_and_billing(
            cancel_state.billing_store(self.auth_store()),
            ctx,
            parsed_inbound.raw_json(),
            &facts.requested_model,
            upstream_model,
            node_id,
            &slot_ctx.account_id,
            target_channel,
            &native.usage,
            &extra_billing,
            false,
            effective_cache_ttl,
            effective_fast_mode,
            eff_service_tier.as_deref(),
            total_ms,
            jev_state.as_deref(),
            deadline,
            inflight_token.clone(),
            UnifiedUsageLogMeta {
                overload: None,
                client_session_id: effective_client_session_id.clone(),
                scheduler_session_id: effective_pre_session_id.as_ref().map(|s| s.to_string()),
                outbound_session_id: attempt_outbound_session_id.clone(),
                inbound_device_id: effective_device_id.as_ref().map(|s| s.to_string()),
                actual_reasoning_effort: attempt_reasoning_effort.clone(),
                has_tools: attempt_has_tools,
                attempt_count: attempt_idx as i32,
                attempt_no: total_hops as i32,
                diagnostics: diagnostics.clone(),
                attempt_started_ms: Some(hop_started_ms),
                queue_wait_ms: attempt_queue_wait_ms,
                scheduling_ms: attempt_scheduling_ms,
                stop_reason: flat_stop_reason_to_log(&native.stop_reason),
                first_byte_ms: Some(total_ms),
                first_token_ms: Some(total_ms),
                generation_ms: None,
                final_state: "verified",
                error_code: None,
                error_message: None,
                upstream_service_tier: native.service_tier.as_deref().map(str::to_owned),
                log_cfg,
                outbound_capture: attempt_outbound_capture,
                response_capture,
                intercept: intercept.clone(),
                codex_degradation: None,
            },
        )
        .await;
        rendered
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finalize_collected_non_stream_response(
        &self,
        mut collected: CollectedFlatResponse,
        up_service_tier: Option<CompactString>,
        extra_billing: ExtraBillingUsage,
        decoder: &mut AnyUpstreamDecoder,
        cancel_state: &mut ClientCancelDropState,
        reply_injection: Option<&std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>>,
        args: CollectedNonStreamFinalizeArgs<'_>,
    ) -> Result<RenderedClientResponse, GatewayError> {
        let CollectedNonStreamFinalizeArgs {
            response_metadata,
            ctx,
            parsed_inbound,
            inbound_body_json,
            inbound_proto,
            facts,
            shared_flat,
            slot_ctx,
            node_id,
            upstream_model,
            target_channel,
            is_official_aux,
            is_ephemeral_probe,
            is_gemini_compact,
            risk_platform,
            session_id,
            attempt_outbound_epoch,
            effective_pre_session_id,
            attempt_outbound_session_id,
            effective_device_id,
            attempt_reasoning_effort,
            attempt_has_tools,
            attempt_idx,
            total_hops,
            hop_started_ms,
            attempt_queue_wait_ms,
            attempt_scheduling_ms,
            diagnostics,
            cc_identity,
            up_headers,
            attempt_persona_mask,
            attempt_persona_hide,
            session_acp,
            attempt_continuation_binding,
            attempt_continuation_call_ids,
            trailing_tool_result_count,
            has_trailing_tool_results,
            attempt_base_gemini_conv_id,
            effective_cache_ttl,
            effective_fast_mode,
            jev_state,
            intercept,
            started_at,
            deadline,
            inflight_token,
            log_cfg,
            attempt_outbound_capture,
            codex_degraded_cell,
            committed_home_path,
        } = args;
        if !is_official_aux
            && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
            && let (Some(sk), Some(mid)) = (facts.session_key.as_deref(), decoder.last_message_id())
        {
            // Only an upstream Anthropic ID can be sent back as previous_message_id.
            record_session_last_message_id(
                sk,
                slot_ctx.account_id.as_str(),
                slot_ctx.slot_id.as_str(),
                attempt_outbound_epoch,
                mid,
            );
        }

        let custom_tool_names = shared_flat.effective_custom_tool_names();
        let namespaced_tools = shared_flat.effective_namespaced_tools();
        if inbound_proto == WireProtocol::OpenAiResponses
            && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesCompact
        {
            let mut full_items = shared_flat.items.clone();
            append_collected_blocks_to_items(&mut full_items, &collected.blocks);
            let full_custom_ids = collect_response_custom_call_ids(
                &shared_flat.passthrough.custom_tool_call_ids,
                &custom_tool_names,
                &collected,
            );
            let full_namespaced_tools =
                collect_response_namespaced_tools(&namespaced_tools, &collected);
            let wire_id =
                gateway_proto::wire::openai_responses::responses_wire_id(&collected.message_id);
            if let Some(hp) = committed_home_path
                && !wire_id.is_empty()
            {
                self.session_home_paths().record_shared(
                    format!("{}{wire_id}", hp.resp_key_prefix),
                    Arc::clone(&hp.state),
                );
            }
            self.previous_responses().record_turn_with_metadata(
                wire_id,
                response_history_directives(shared_flat),
                full_items,
                shared_flat.tools.clone(),
                full_custom_ids,
                custom_tool_names.clone(),
                full_namespaced_tools,
                response_metadata,
                shared_flat.passthrough.previous_response_id.is_none(),
            );
        }

        // Proactively record Claude `tool_use` IDs emitted by a refused turn.
        if matches!(
            target_channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        ) {
            let decoded_stop_str = flat_stop_reason_to_log(&collected.stop_reason);
            if stop_reason_denies_tool_continuation(
                decoded_stop_str.as_deref(),
                matches!(collected.stop_reason, FlatStopReason::Refusal),
            ) {
                let ids: Vec<&str> = collected
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        FlatBlock::ToolCall { call_id, .. } => {
                            let trimmed = call_id.trim();
                            (!trimmed.is_empty()).then_some(trimmed)
                        }
                        _ => None,
                    })
                    .collect();
                if !ids.is_empty() {
                    let cont_scope = tool_continuation_session_scope(
                        ctx.api_key.id.as_str(),
                        effective_pre_session_id.as_deref(),
                        facts.session_key.as_deref(),
                    );
                    self.non_resumable_tool_continuations()
                        .record_non_resumable_tool_ids(
                            ctx.api_key.id.as_str(),
                            cont_scope.as_deref(),
                            refusal_recovery_grace(
                                decoder
                                    .stop_details_category()
                                    .as_deref()
                                    .or(extra_billing.stop_details_category.as_deref()),
                                false,
                            ),
                            ids,
                        );
                }
            }
        }

        // HTTP 200 responses with `stop_reason == Refusal` must NOT ban sessions/devices or
        // poison `refusal_guards`; only genuine upstream HTTP 400 responses may trigger bans.
        // Structured upstream policy stops do feed Safe-JEV's opt-in async telemetry (Gemini
        // `RECITATION` / `LANGUAGE` are filtered out via `decoder.gemini_raw_finish_reason()`).
        let collected_stop_str = flat_stop_reason_to_log(&collected.stop_reason);
        super::refusal::maybe_report_safe_jev_200_policy_stop(
            self.pre_dispatch().as_ref(),
            ctx,
            inbound_proto,
            risk_platform,
            target_channel,
            parsed_inbound.raw_json_arc().as_ref(),
            Some(&collected.stop_reason),
            collected_stop_str.as_deref(),
            decoder.gemini_raw_finish_reason(),
            decoder.stop_details_category().as_deref(),
        );
        let _ = (inbound_body_json, &deadline, &inflight_token);

        let req_service_tier = parsed_inbound.raw_json_arc().and_then(|v| {
            v.get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let eff_service_tier = up_service_tier
            .as_deref()
            .map(str::to_owned)
            .or(req_service_tier);
        let total_ms = started_at.elapsed().as_millis() as i64;
        if let Some(mask_cfg) = attempt_persona_mask {
            for block in &mut collected.blocks {
                match block {
                    FlatBlock::Text { text, .. } => {
                        let (masked, changed) = mask_persona_response_text(text, mask_cfg);
                        if changed {
                            *text = masked;
                        }
                    }
                    FlatBlock::Thinking { text: Some(t), .. } => {
                        let (masked, changed) = mask_persona_response_text(t, mask_cfg);
                        if changed {
                            *t = masked;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(hide_cfg) = attempt_persona_hide {
            apply_persona_hide_to_flat_usage(&mut collected.usage, hide_cfg);
        }
        // The response side of `claude-translation`: the answer is committed; each text
        // block gets its Chinese segment appended before the renderer sees it.
        if let Some(reply) = reply_injection {
            // The non-streaming answer is already committed; the client's own cancellation
            // is the request's, and the reply translation bounds itself by its timeout.
            crate::reply_injection::translate_collected(&mut collected, reply.as_ref(), false)
                .await;
        }
        let mut rendered = build_client_response_renderer(
            &ctx.endpoint_kind,
            ClientWireOptions {
                service_tier: up_service_tier.as_deref(),
                custom_tool_names: &custom_tool_names,
                namespaced_tools: &namespaced_tools,
                ..ClientWireOptions::default()
            },
        )
        .render(&collected)
        .map_err(|e| {
            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(e.to_string()))
        })?;
        if let Some(identity) = cc_identity {
            identity.restore_headers(
                up_headers,
                diagnostics.cc_echo_headers,
                &mut rendered.headers,
            );
            if let AnyUpstreamDecoder::Anthropic(dec) = decoder
                && let Some(echo) = dec.take_cc_echo()
                && let Ok(mut msg) = serde_json::from_slice::<Value>(&rendered.body)
            {
                echo.apply(&mut msg);
                rendered.body = Bytes::from(msg.to_string());
            }
        }
        let effective_outbound_session_id = decoder
            .gemini_provider_result_meta()
            .and_then(|m| m.conversation_id.as_deref())
            .and_then(|s| session_id_for_log(Some(s)))
            .or_else(|| attempt_outbound_session_id.clone());
        if target_channel == TargetChannel::GeminiCrag && !is_ephemeral_probe && !is_gemini_compact
        {
            if let Some(cid) = effective_outbound_session_id
                .as_deref()
                .filter(|s| is_valid_gemini_conversation_id(s))
            {
                self.gemini_session_presets().remember_conv_id_with_acp(
                    cid,
                    slot_ctx.persona_preset.as_deref(),
                    session_acp.clone(),
                );
                if let Some(base_cid) = attempt_base_gemini_conv_id {
                    self.gemini_conversation_lineage().record_settled_turn(
                        slot_ctx.account_id.as_str(),
                        base_cid,
                        cid,
                        &shared_flat.items,
                        &collected.blocks,
                        decoder.gemini_observed_tool_calls(),
                        decoder
                            .gemini_provider_result_meta()
                            .is_some_and(|m| m.awaiting_tool_results),
                    );
                }
            }
        }
        let gemini_log_action = finalize_gemini_tool_continuation(
            self.gemini_tool_continuations(),
            target_channel,
            is_gemini_compact,
            slot_ctx.account_id.as_str(),
            ctx.request_id.as_str(),
            Some(session_id.as_str()),
            effective_outbound_session_id.as_deref(),
            attempt_continuation_binding.as_ref(),
            attempt_continuation_call_ids,
            trailing_tool_result_count,
            has_trailing_tool_results,
            decoder.gemini_provider_result_meta(),
            decoder.gemini_observed_tool_calls(),
            &collected.usage,
        );
        match gemini_log_action {
            GeminiTurnLogAction::Normal => {
                let codex_degradation = codex_degraded_cell
                    .as_ref()
                    .and_then(|cell| cell.finalize_once());
                let response_capture = log_cfg.is_debug().then(|| {
                    DebugResponseCapture::from_bytes(
                        rendered.status.as_u16(),
                        &rendered.headers,
                        &rendered.body,
                        log_cfg.max_debug_body_chars,
                    )
                });
                cancel_state.mark_finalized();
                self.record_unified_usage_and_billing(
                    cancel_state.billing_store(self.auth_store()),
                    ctx,
                    parsed_inbound.raw_json(),
                    &facts.requested_model,
                    upstream_model,
                    node_id,
                    &slot_ctx.account_id,
                    target_channel,
                    &collected.usage,
                    &extra_billing,
                    false,
                    effective_cache_ttl,
                    effective_fast_mode,
                    eff_service_tier.as_deref(),
                    total_ms,
                    jev_state.as_deref(),
                    deadline,
                    inflight_token.clone(),
                    UnifiedUsageLogMeta {
                        overload: None,
                        client_session_id: facts.session_key.clone(),
                        scheduler_session_id: effective_pre_session_id
                            .as_ref()
                            .map(|s| s.to_string()),
                        outbound_session_id: effective_outbound_session_id,
                        inbound_device_id: effective_device_id.as_ref().map(|s| s.to_string()),
                        actual_reasoning_effort: attempt_reasoning_effort.clone(),
                        has_tools: attempt_has_tools,
                        attempt_count: attempt_idx as i32,
                        attempt_no: total_hops as i32,
                        diagnostics: diagnostics.clone(),
                        attempt_started_ms: Some(hop_started_ms),
                        queue_wait_ms: attempt_queue_wait_ms,
                        scheduling_ms: attempt_scheduling_ms,
                        stop_reason: flat_stop_reason_to_log(&collected.stop_reason),
                        first_byte_ms: Some(total_ms),
                        first_token_ms: Some(total_ms),
                        generation_ms: None,
                        final_state: "verified",
                        error_code: None,
                        error_message: None,
                        upstream_service_tier: decoder
                            .responses_tier()
                            .or(up_service_tier)
                            .as_deref()
                            .map(str::to_owned),
                        log_cfg,
                        outbound_capture: attempt_outbound_capture,
                        response_capture,
                        intercept: intercept.clone(),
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
                cancel_state.mark_finalized();
                rendered.headers.insert(
                    HeaderName::from_static("x-vm2api-local-tool-drain"),
                    HeaderValue::from_static("1"),
                );
                if !log_cfg.is_off() {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    self.log_sink().merge_tool_continuation(
                        &parent_request_id,
                        total_ms,
                        ToolContinuationRecord {
                            request_id: ctx.request_id.to_string(),
                            ts: crate::error::format_utc_rfc3339_ms(now_ms),
                            duration_ms: total_ms,
                            conversation_id,
                            tools,
                        },
                    );
                }
            }
            GeminiTurnLogAction::SkipLog => {
                cancel_state.mark_finalized();
                rendered.headers.insert(
                    HeaderName::from_static("x-vm2api-local-tool-drain"),
                    HeaderValue::from_static("1"),
                );
            }
        }
        Ok(rendered)
    }
}
