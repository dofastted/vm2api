//! `unified.rs` — End-to-End 5-Step Unified Flat Normalization Coordinator (`execute_unified`).
//!
//! Connects all 4 client wire protocols (`Anthropic`, `OpenAiChat`, `OpenAiResponses` HTTP+WS,
//! `Gemini`) across all 4 target node types (`ClaudeVm`, `CodexVm`, `GeminiEnv`, `ApiEndpoint`):
//!
//! 1. **Step 1**: `InboundParser::extract_facts` (zero full-history allocation, bounded 8KB tail)
//!    -> Fail-Closed model/pool routing -> Platform cutover check (`FallbackToNode` when target
//!    platform is not enabled in `KIN_RUST_DATAPLANE_PLATFORMS`) -> `PreDispatchGate` (with live
//!    `RemoteHttpJevClassifier`, zero slot hold) -> Token-counting endpoints short-circuit.
//! 2. **Step 2 & Failover Loop**: `SchedulerEngine::acquire` / `switch` with RAII `LeaseGuard` ->
//!    post-acquire `SlotContext` assembly (C1 `slot_switched` / `fixed_official` / `redaction` /
//!    `slot_rewrite` guards) -> `parse_normalized` once into `Arc<NormalizedFlatRequest>`
//!    (+ `previous_response_id` expansion + **C4 async remote image materialization** with SSRF guard).
//! 3. **Step 3**: Per-attempt O(1) COW `AttemptDraft` + `PlatformPreSanitizer` (honoring API-Direct
//!    & official CC passthrough hard exemptions) + Fail-Closed `NativeRedactor`.
//! 4. **Step 4**: Strongly-typed `PlatformBuilder::fill` (`CcNativeBuilder` 2.1.337 /
//!    `CodexOAuthBuilder` / `GeminiNativeBuilder` / 3 `ApiDirectBuilder`s) + upstream dispatch
//!    (including `UnfitFeatureCache` 30m TTL `strict:false` self-healing retry on Codex 400).
//! 5. **Step 5**: Symmetric `UpstreamEventDecoder` -> 16 `FlatStreamEvent`s -> `holdWriter`
//!    pre-first-event retry -> shared restoration chain (`SseRedactionRestorer` + `AttemptIdMap`)
//!    -> `ClientStreamEncoder` (SSE / JSON Array / WS bare JSON, never fabricating terminal frames
//!    on truncated streams) or `FlatResultCollector` + `ClientResponseRenderer` + `write_error_as`.

mod billing_and_logging;
mod codex_overload;
mod dispatch;
mod failure_and_retry;
mod gemini_compact;
mod lifecycle;
pub(crate) mod quota_reads;
mod request_prep;
mod response_stream;
mod session_stores;
use codex_overload::{CodexOverload, CodexReceipt};
#[cfg(test)]
use gemini_compact::measure_flat_draft_text_bytes;
use gemini_compact::{is_gemini_compact_overflow_retryable, trim_compact_flat_draft};

use crate::api_direct::{SelectedSubKey, is_api_content_policy_error_text, resolve_upstream_pool};
use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{
    CragDispatchRequest, CragPromptSpec, CragUdsClient, DEFAULT_CRAG_MESSAGES_PATH,
};
use crate::debug_log::{
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, ResolvedRequestLog,
    build_request_debug_row, resolve_request_log,
};
use crate::error::{GatewayError, UpstreamStreamError};
use crate::failover::{
    CodexAccessRefreshOutcome, FailoverConfig, FailoverRunner, GatewayStreamResponse,
    acquired_with_session_pin, build_session_home_slot_busy_payload, emit_sideband_observability,
    extract_rejected_betas_from_error_body, fable_cooldown_scope, is_zero_execution_slot_busy,
};
use crate::lease_guard::LeaseGuard;
use crate::log_fields::{
    api_key_kind_for_log, compute_model_mismatch, extract_device_id_from_body,
    extract_session_id_from_anthropic_body, extract_session_id_from_metadata,
    extract_upstream_error_type, flat_stop_reason_to_log, group_id_for_log,
    normalize_reasoning_effort, reasoning_effort_of_inbound,
    resolve_anthropic_logged_reasoning_effort, resolve_codex_logged_reasoning_effort,
    resolve_gemini_logged_reasoning_effort, session_id_for_log,
};
use crate::media_materialize::{RemoteImageMaterializeOptions, materialize_remote_image_sources};
use crate::output_limiter::ClientOutputLimiter;
use crate::pricing::{
    AdvisorIterationUsage, ImageUsageInput, PriceCatalog, PricingChannelContext,
    UnifiedPricingInput, advisor_usage_from_iterations_json, should_force_sync_flush_for_request,
};
use crate::quota_headers::{
    apply_upstream_response_telemetry, classify_gemini_canonical_error,
    classify_gemini_upstream_response, classify_upstream_http_response, is_codex_token_expired_401,
    should_failover_header_or_body, to_scheduler_quota_headers,
    to_scheduler_quota_headers_with_context,
};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, AttemptIdMap, CanonicalStreamError, ClientOrigin, CollectedFlatResponse,
    DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock, FlatItem, FlatResultCollector,
    FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef, FlatUsage, NormalizedFlatRequest,
    OfficialCcOriginTier, ReminderWrapper, SealedBlob, SlotContext, SystemDirective, TargetChannel,
    ThinkingMode, VendorProto, WireProtocol,
};
use gateway_platform::api_direct::{
    AnthropicApiDirectBuilder, GeminiApiDirectBuilder, OpenAiApiDirectBuilder,
    OpenAiApiDirectPayload, OpenAiChatUpstreamEventDecoder, OpenAiDirectWireMode,
};
use gateway_platform::cc_native::{
    CcNativeBuildOptions, CcNativeBuilder, CcPromptSectionsConfig, CcZeroBillingConfig,
    ClaudeUpstreamEventDecoder, build_cc_persona_mask_audit,
};
use gateway_platform::codex_oauth::{
    CodexKernelEnvelopeConfig, CodexKernelOptions, CodexOAuthBuilder,
    ResponsesUpstreamEventDecoder, ensure_uuid_v4_installation_id,
};
use gateway_platform::gemini_native::{
    GeminiNativeBuilder, GeminiObservedToolCall, GeminiProviderResultMeta,
    GeminiUpstreamEventDecoder, derive_scoped_gemini_conversation_id,
    derive_scoped_gemini_conversation_id_with_reset, is_valid_gemini_conversation_id,
    resolve_gemini_default_google_search,
};
use gateway_platform::google_interactions::{
    GoogleAiPlanConfig, GoogleAiPlanDefaultTransport, GoogleAiPlanTransportMode,
    GoogleInteractionsBuilder, GoogleInteractionsErrorKind, GoogleInteractionsUpstreamEventDecoder,
    classify_google_interactions_error, is_google_ai_plan_model, resolve_google_ai_plan_model,
};
use gateway_platform::{AnyUpstreamDecoder, DecodeError, PlatformBuilder};
use gateway_proto::cc_identity::{CcEchoHeaders, CcIdentity};
use gateway_proto::health_probe::{
    HEALTH_VIA_CACHE, HealthProbeConfig, HealthProbeProtocol, decide_health_probe_intercept,
    render_health_probe_http_response, render_health_probe_ws_frames,
};
use gateway_proto::sse::{SseEventData, Utf8SseFrameDecoder, parse_sse_frame_event};
use gateway_proto::wire::anthropic::{
    assemble_native_anthropic_message_from_sse, detect_warmup_intercept,
    finalize_native_anthropic_json, format_warmup_sse, mark_advisor_encrypted_content_invalid,
    render_anthropic_count_tokens, warmup_mock_message,
};
use gateway_proto::wire::error_localize::{is_context_length_exceeded_message, write_error_as};
use gateway_proto::wire::gemini::{parse_gemini_endpoint_path, render_gemini_count_tokens};
use gateway_proto::wire::openai_chat::render_openai_chat_count_tokens;
use gateway_proto::wire::openai_responses::{
    has_compact_header, is_compact_flat_request, mark_codex_encrypted_content_invalid,
    render_responses_input_tokens,
};
use gateway_proto::wire::{
    ClientResponseRenderer, ClientStreamEncoder, RenderedClientResponse, WireError,
};
use gateway_proto::{
    BuildSegmentRecordInput, CacheTtl as ProtoCacheTtl, InboundGateOutcome, OfficialCcTier,
    OutboundSessionInput, PersonaHideConfig, PersonaResponseMaskConfig, PersonaTextStreamMasker,
    PreCommitSseError, PreparePrefixRequest, PreparedSanitizerPrefix, RawSseGateInput,
    SanitizerChannel, SanitizerPrefixCommit, SessionIdentityInput, SseMode, SseProcessorConfig,
    SseStreamProcessor, SseTransformOptions, SseTransformPlan, StreamOutcome, blocked_client_for,
    claude_code_only_from_routing, compute_policy_digest, compute_segment_digest,
    estimate_calibrated_flat_input_tokens, evaluate_inbound_gates_from_parts,
    evaluate_raw_sse_fast_path_parity, hide_persona_usage_in_place, is_codex_compaction_request,
    is_count_tokens_enabled as proto_is_count_tokens_enabled, is_official_auxiliary_request,
    is_session_side_call, is_valid_previous_response_id, mask_persona_response_message_in_place,
    mask_persona_response_text, materialize_cached_segment, outbound_session_mode_from_routing,
    resolve_outbound_session_id, resolve_scheduler_session_identity_with_model,
    session_context_discriminator, uuid_from_seed,
};
use gateway_risk::{
    ClaudeAdmissionCheck, ClaudeAdmissionOutcome, ClientClass, GEMINI_429_REFUSAL_REASON,
    GEMINI_429_SESSION_REASON, PreDispatchBodyContext, PreDispatchDecision, PreDispatchInput,
    UpstreamRefusalRememberInput, classify_upstream_400_error, derive_gemini_prefix_seed_from_json,
    derive_gemini_stateless_session_id, gemini_429_flavour_details, is_gemini_ban_eligible_429,
    is_gemini_ban_eligible_429_message, is_gemini_individual_quota_text,
    is_gemini_resource_exhausted_429, is_gemini_scope_model, is_session_block_refusal_message,
};
use gateway_sanitize::PlatformPreSanitizer;
use gateway_sanitize::anthropic::{AnthropicSanitizerConfig, ConfiguredAnthropicPreSanitizer};
use gateway_sanitize::codex::CodexPreSanitizer;
use gateway_sanitize::gemini_waf::{GeminiWafConfig, GeminiWafPreSanitizer};
use gateway_sanitize::redactor::{NativeRedactor, RedactorConfig, SseRedactionRestorer};
use gateway_store::{
    ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, FleetSnapshotStore, InflightMeta, LogSink,
    NO_ELIGIBLE_NODE_SENTINEL, RequestAttemptRow, RiskPrincipal, SidebandObservabilitySink,
    ToolContinuationRecord, UsageLogRow, VmRuntimeRecord,
};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, ClientSystemPolicy, ErrorClass, FailureReport, HeartbeatRequest,
    ModelFamily, NodeKey, NodeTelemetryUpdate, NodeType, PoolBindingMode, PoolId, PromptMaskMode,
    PromptPolicySource, ProviderScope, QuotaHeaders, ReleaseOutcome, ResolvedPromptPolicy,
    SystemPromptMode, TelemetryBatchRequest, TelemetrySource,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use billing_and_logging::{
    DispatchedAttemptMeta, ExtraBillingUsage, UnifiedUsageLogMeta,
    canonical_logged_usage_account_id, canonical_logged_vm_id, committed_stream_log_outcome,
    observe_stream_events_for_log, record_usage_and_billing_standalone, target_channel_via,
};
#[cfg(test)]
pub(crate) use failure_and_retry::CLIENT_POOL_RATE_LIMITED_MESSAGE;
pub use failure_and_retry::summarize_schedule_error;
use failure_and_retry::{
    ATTEMPT_ERROR_DETAIL_MAX_BYTES, AttemptDiagnostics, Gemini429StopLossLogCtx,
    LastAttemptLogSnapshot, MAX_ERROR_SNIPPET_BYTES, PendingAttemptFailure, RawAttemptTelemetry,
    UnifiedAttemptFailureAction, UnifiedAttemptLogCtx, apply_terminal_upstream_error_relay,
    classify_retryable_gemini_turn_blocked, correlation_id, extract_readable_upstream_error,
    flatten_headers_lowercase, gemini_429_flavour_details_json, insert_gemini_429_flavour_details,
    is_advisor_tool_result_unprocessable_400, is_codex_account_model_unsupported,
    is_gemini_model_capacity_exhausted, is_invalid_encrypted_content_400,
    is_unsatisfiable_schema_400, pending_from_pre_commit_sse_error,
    push_pre_commit_auth_dead_telemetry, release_active_lease_with_failure,
    render_pending_terminal_response, render_wire_error_response,
    resolve_unified_pre_commit_failure, selection_notes, should_repair_thinking_signature,
    truncate_utf8, with_no_retry_header,
};
#[cfg(test)]
use failure_and_retry::{
    CLIENT_POOL_UNAVAILABLE_MESSAGE, emit_unified_pre_commit_attempt,
    is_invalid_thinking_signature_400, resolve_unified_pre_commit_failure_inner,
};
use lifecycle::{
    ActiveLeaseHeartbeatGuard, ClientCancelDropGuard, ClientCancelDropState,
    CommittedCancelAttempt, SseCollectionDeadline, UnifiedInflightGuard,
    enqueue_client_cancelled_usage_log,
};
pub(crate) use lifecycle::{KeepaliveTarget, StreamKeepalive, stream_lease_heartbeat_interval};
pub use lifecycle::{
    PreCommitKeepalivePlan, effective_pre_commit_deadline_ms, encode_pre_commit_stream_error,
    gemini_first_byte_budget_ms, keepalive_pre_commit_deadline_ms, plan_pre_commit_keepalive,
};
pub use request_prep::{
    EnabledTargetPlatforms, GeminiTransportOverride, UnifiedExecutionOutcome,
    UnifiedRequestContext, build_gemini_waf_config_from_routing, build_redactor_from_routing,
    classify_model_family_and_virtual_pool, classify_model_family_for_request,
    extract_pinned_vm_id, is_count_tokens_enabled, is_panel_diagnostics_request,
    resolve_gemini_transport_override,
};
use request_prep::{
    apply_persona_hide_to_flat_usage, apply_pool_prompt_policy_to_draft, build_health_probe_target,
    draft_has_video, eager_tool_streaming_enabled, effective_api_direct_cache_ttl,
    estimate_anthropic_large_cold, estimate_value_tokens, extract_inbound_parent_session_id,
    gemini_attempt_is_zero_mode, inbound_body_has_tools, populate_acp_extra_fields,
    proto_to_ir_cache_ttl, resolve_continuing_node_keys_for_family,
    resolve_effective_prompt_mask_enabled, resolve_gemini_target_channel_plan,
    resolve_pinned_node_key, resolve_proto_cache_ttl, resolve_risk_session_id,
    resolve_slot_prompt_flags, resolve_target_channel, resolve_unified_scheduler_identity,
    run_sanitizer_with_prefix_cache, third_party_request_has_zero_cache_signals,
};
pub(crate) use request_prep::{
    codex_kernel_options_from_routing, collect_model_gated_nodes_for_request,
    is_upstream_model_gate_error, keep_pin_on_model_gate_enabled, quota_group_for_model,
    resolve_codex_inbound_model_mapping, resolve_gemini_model_group,
    resolve_legacy_allowed_node_keys_for_request, session_affinity_first_enabled,
    vm_accepts_caller_cwd, vm_crag_body_caps, vm_supports_count_tokens_prompt_spec,
    vm_supports_request_cache_ttl_none,
};
#[cfg(test)]
use response_stream::decode_upstream_json_events;
use response_stream::{
    GenericStreamMaskState, MAX_UPSTREAM_JSON_BYTES, UnifiedRawStream,
    collect_full_response_from_upstream, encode_stream_events, flush_stream_tail,
    hold_until_first_stream_commit, new_upstream_sse_framer, sse_frame_is_substantive_progress,
    valid_utf8_prefix_len,
};
pub(crate) use session_stores::restore_gemini_idless_continuation_call_ids;
pub use session_stores::{
    GeminiSessionAcp, GeminiSessionPresetStore, GeminiToolContinuationEntry,
    GeminiToolContinuationStore, PreviousResponseStore,
};
use session_stores::{
    GeminiTurnLogAction, append_collected_blocks_to_items, build_unified_outbound_epoch,
    clear_gemini_continuation_ids, collect_response_custom_call_ids,
    collect_response_namespaced_tools, extract_trailing_tool_result_call_ids,
    finalize_gemini_tool_continuation, lookup_session_last_message_id,
    normalize_frozen_gemini_preset, record_session_last_message_id,
    resolve_stable_outbound_epoch_generation, response_history_directives,
};

pub use gateway_proto::convert::InboundEndpointKind;

use gateway_proto::convert::{
    ClientWireOptions, ParsedInbound, build_client_response_renderer, build_client_stream_encoder,
    extract_inbound_facts,
};

pub use crate::craggemini_client::GEMINI_FIRST_BYTE_TIMEOUT_CODE;

impl FailoverRunner {
    pub async fn execute_unified(
        &self,
        ctx: UnifiedRequestContext,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        self.execute_unified_with_deadline(ctx, None, None, None)
            .await
    }

    pub async fn execute_unified_with_deadline(
        &self,
        ctx: UnifiedRequestContext,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        self.execute_unified_with_options(
            ctx,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            false,
        )
        .await
    }

    /// Same as [`Self::execute_unified_with_deadline`]; `pre_commit_keepalive` tells the runner
    /// that the ingress keeps the client connection alive with protocol heartbeats before the
    /// first upstream byte, so streaming requests are not held to the 55s silent pre-commit cap
    /// (see [`keepalive_pre_commit_deadline_ms`]).
    pub async fn execute_unified_with_options(
        &self,
        ctx: UnifiedRequestContext,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: bool,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let started_at = Instant::now();
        let mut cancel_guard = ClientCancelDropGuard::new(
            Arc::clone(self.engine()),
            Arc::clone(self.log_sink()),
            self.observability().cloned(),
            &ctx,
            started_at,
        );
        // Box the large unified state machine off caller async frames so deep
        // multi-turn callers and Axum handlers stay well within default thread stacks.
        let res = Box::pin(self.execute_unified_inner(
            ctx,
            started_at,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            pre_commit_keepalive,
            cancel_guard.state_mut(),
        ))
        .await;
        cancel_guard.disarm();
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_unified_inner(
        &self,
        ctx: UnifiedRequestContext,
        started_at: Instant,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: bool,
        cancel_state: &mut ClientCancelDropState,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let inbound_proto = ctx.endpoint_kind.wire_protocol();

        // Step 1a: Lightweight zero-full-history `RoutingFacts` extraction. The `ParsedInbound`
        // envelope also owns the per-request JSON DOM / normalized-IR caches so every later
        // consumer (gates, logging, refusal memory, billing) shares a single parse.
        let parsed_inbound = match ParsedInbound::from_raw(
            ctx.endpoint_kind.clone(),
            ctx.raw_body.clone(),
            &ctx.headers,
        ) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                return Ok(UnifiedExecutionOutcome::Immediate(
                    render_wire_error_response(inbound_proto, &e),
                ));
            }
        };
        let get_raw_body_json = || -> Option<Arc<Value>> { parsed_inbound.raw_json_arc() };
        let mut facts = parsed_inbound.facts.clone();

        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesWs {
            facts.stream = true;
        }

        let routing_snap = self.fleet_store().routing();
        let hp_cfg = HealthProbeConfig::from_routing_json(&routing_snap.raw);
        let log_cfg = resolve_request_log(&routing_snap, &ctx.headers);
        cancel_state.log_cfg = log_cfg;
        cancel_state.requested_model = facts.requested_model.clone();
        cancel_state.stream = facts.stream;
        cancel_state.session_key = facts.session_key.clone();
        let panel_diagnostics = is_panel_diagnostics_request(&ctx.api_key, &ctx.headers);

        // Step 1b: Resolve target model family & origin pool (Fail-Closed on unknown model without bound pool).
        let requested_pool_hdr = ctx
            .headers
            .get("x-vm2api-pool")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let explicit_pool = ctx.api_key.resolve_requested_pool_id(requested_pool_hdr);
        let has_virtual_api_pool = self.engine().has_pool("__virtual_api__");
        let key_cat = ctx.api_key.effective_category();

        let can_probe_unrecognized_model = || -> bool {
            if panel_diagnostics
                || !hp_cfg.cache_default.enabled
                || !hp_cfg.intercept_unofficial
                || !ctx.api_key.allows_model(&facts.requested_model)
            {
                return false;
            }
            let Some((hp_proto, model_hint, _, _, _)) =
                build_health_probe_target(&ctx.endpoint_kind, &ctx.path, facts.stream)
            else {
                return false;
            };
            let Some(raw_json) = get_raw_body_json() else {
                return false;
            };
            let official_traffic =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            decide_health_probe_intercept(
                &ctx.headers,
                &raw_json,
                &routing_snap.raw,
                hp_proto,
                model_hint.as_deref(),
                official_traffic,
            )
            .is_some()
        };

        let codex_mapped_model = if key_cat == "api" && has_virtual_api_pool {
            None
        } else {
            match resolve_codex_inbound_model_mapping(&facts.requested_model, &routing_snap.raw) {
                Ok(mapped) => mapped,
                Err(err) => {
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
            }
        };
        let effective_routing_model = codex_mapped_model
            .as_deref()
            .unwrap_or(facts.requested_model.as_str());

        let (model_family, default_virtual_pool) = match classify_model_family_for_request(
            &ctx.endpoint_kind,
            effective_routing_model,
            &ctx.api_key,
            explicit_pool.as_deref(),
            &routing_snap.raw,
        ) {
            Some(pair) => pair,
            None => {
                if explicit_pool.is_some() {
                    (ModelFamily::Other, "__virtual_claude__")
                } else if key_cat == "api" && has_virtual_api_pool {
                    (ModelFamily::Other, "__virtual_api__")
                } else if can_probe_unrecognized_model() {
                    (ModelFamily::Other, "__virtual_claude__")
                } else {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("model_not_supported"),
                        message: format!(
                            "Unsupported or unrecognized model `{}`",
                            facts.requested_model
                        ),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
            }
        };

        let prefer_virtual_api_pool = has_virtual_api_pool
            && (key_cat == "api"
                || (key_cat == "all"
                    && ctx.api_key.is_resource_tier()
                    && ctx
                        .api_key
                        .constrained_endpoint_pins()
                        .as_ref()
                        .is_some_and(|eps| !eps.is_empty())
                    && if model_family == ModelFamily::Gemini {
                        ctx.api_key
                            .constrained_gemini_env_pins()
                            .as_ref()
                            .is_some_and(Vec::is_empty)
                    } else {
                        ctx.api_key
                            .constrained_vm_pins()
                            .as_ref()
                            .is_some_and(Vec::is_empty)
                    }));
        let gemini_transport_override = resolve_gemini_transport_override(&ctx.path, &ctx.headers);
        let gap_client = self.google_ai_plan_client().cloned();
        let gap_config = gap_client
            .as_ref()
            .map(|c| c.current_config())
            .unwrap_or_else(|| GoogleAiPlanConfig::from_routing_json(&routing_snap.raw));

        // Standalone Google AI Plan access point (`/v1/google-ai-plan/*` or
        // `x-vm2api-gemini-transport: google_ai_plan`) validates authz, model & client upfront and
        // NEVER falls back to Node `.mjs` or CRAGGemini.
        if gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly) {
            if !panel_diagnostics && !ctx.api_key.is_master_session() {
                if key_cat == "api" {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("gemini_key_required"),
                        message:
                            "API-only key is not authorized for Google AI Plan OAuth access point"
                                .to_owned(),
                        status: 403,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
                let default_virtual = CompactString::const_new("__virtual_gemini__");
                let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
                    ctx.api_key.resolve_scheduler_pool_scope(&default_virtual);
                let is_pool_bound = matches!(pool_binding_mode, PoolBindingMode::StrictPool)
                    || !allowed_pool_ids.is_empty()
                    || ctx.api_key.has_pool_binding();
                if let Some(req_pid) = requested_pool_hdr {
                    if is_pool_bound
                        && !allowed_pool_ids.iter().any(|p| p.as_str() == req_pid)
                        && default_pool_id.as_deref() != Some(req_pid)
                    {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("pool_forbidden"),
                            message: format!("API key cannot access pool '{req_pid}'"),
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                }
                if is_pool_bound || explicit_pool.is_some() {
                    let snap = self.engine().config_snapshot();
                    let resolved_pid = explicit_pool.clone().or(default_pool_id);
                    let pool_err: Option<(&'static str, String)> = match resolved_pid.as_deref() {
                        None => Some((
                            "pool_unavailable",
                            "API key has strict pool binding with no allowed Gemini pool"
                                .to_owned(),
                        )),
                        Some(pid) => match snap.get_pool(pid) {
                            None => Some((
                                "pool_unavailable",
                                format!("Pool '{pid}' is not configured"),
                            )),
                            Some(pool) if !pool.enabled => {
                                Some(("pool_disabled", format!("Pool '{pid}' is disabled")))
                            }
                            Some(pool)
                                if !matches!(
                                    pool.provider_scope,
                                    ProviderScope::Google | ProviderScope::Mixed
                                ) && !pool
                                    .members
                                    .iter()
                                    .any(|m| m.enabled && m.node_type == NodeType::GeminiEnv) =>
                            {
                                Some((
                                    "gemini_key_required",
                                    format!(
                                        "Pool '{pid}' does not provide Gemini / Google AI Plan access"
                                    ),
                                ))
                            }
                            Some(_) => None,
                        },
                    };
                    if let Some((code, message)) = pool_err {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new(code),
                            message,
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                }
            }
            if !is_google_ai_plan_model(&facts.requested_model) {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("model_not_available_on_google_ai_plan"),
                    message: format!(
                        "{} is not available on the Google AI Ultra plan. Choose another model.",
                        facts.requested_model
                    ),
                    status: 400,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }
            if gap_client.is_none() {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("google_ai_plan_unavailable"),
                    message: "Google AI Plan client is not initialized on this gateway".to_owned(),
                    status: 503,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }
        }

        let origin_pool_id: PoolId = explicit_pool.clone().unwrap_or_else(|| {
            if gemini_transport_override == Some(GeminiTransportOverride::GoogleAiPlanOnly) {
                CompactString::const_new("__virtual_gemini__")
            } else if prefer_virtual_api_pool {
                CompactString::const_new("__virtual_api__")
            } else {
                CompactString::from(default_virtual_pool)
            }
        });

        // Step 1c: Platform cutover gate — smoothly fall back to hosted Node `:8788` if target
        // platform is not enabled in `KIN_RUST_DATAPLANE_PLATFORMS` (evaluated BEFORE inbound
        // policy gates so disabled platforms transparently delegate to Node).
        // Standalone Google AI Plan access point is strictly Rust-native and never falls back to Node.
        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly)
            && !ctx
                .enabled_platforms
                .allows_family_or_api(model_family, ctx.enabled_platforms.api)
        {
            return Ok(UnifiedExecutionOutcome::FallbackToNode);
        }

        // Step 1c0: `/v1/responses/compact` & `/responses/compact` are strictly Gemini-only.
        // Reject non-Gemini models (`claude-*`, `gpt-*`, etc.) even on `group_type == "gemini"` keys.
        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesCompact
            && !matches!(
                classify_model_family_and_virtual_pool(&ctx.endpoint_kind, &facts.requested_model),
                Some((ModelFamily::Gemini, _))
            )
        {
            let err = CanonicalStreamError {
                code: CompactString::const_new("unsupported_endpoint"),
                message: format!("{} is only supported for Gemini models", ctx.path),
                status: 404,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                inbound_proto,
                &err,
            )));
        }

        // Step 1c1: Anthropic `/v1/messages/count_tokens` feature gate (`src/server.mjs:2946`).
        // Open by default; disabled only when `routing.compatibility.count_tokens === false`.
        if ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens
            && !is_count_tokens_enabled(&routing_snap.raw)
        {
            let err = CanonicalStreamError {
                code: CompactString::const_new("not_found"),
                message: format!("not found: {}", ctx.path),
                status: 404,
                retryable: false,
                is_context_length_exceeded: false,
            };
            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                inbound_proto,
                &err,
            )));
        }

        // Step 1c1b: Unbound key `group_type` platform isolation (`handle-protocol.mjs:2273` &
        // `src/lib/gemini/routes.mjs:6881`). Pool-bound keys authorize via pool membership.
        if !panel_diagnostics
            && !ctx.api_key.is_master_session()
            && explicit_pool.is_none()
            && !ctx.api_key.has_pool_binding()
        {
            let key_group = ctx.api_key.effective_group_type();
            let group_allows_family = match key_group {
                "all" => true,
                "anthropic" => matches!(model_family, ModelFamily::Claude | ModelFamily::Other),
                "openai" => matches!(model_family, ModelFamily::Openai | ModelFamily::Other),
                "gemini" => matches!(model_family, ModelFamily::Gemini | ModelFamily::Other),
                _ => true,
            };
            if !group_allows_family {
                let (code, message) = if model_family == ModelFamily::Gemini
                    && key_cat != "api"
                    && (gemini_transport_override
                        == Some(GeminiTransportOverride::GoogleAiPlanOnly)
                        || matches!(
                            ctx.endpoint_kind,
                            InboundEndpointKind::Gemini { .. }
                                | InboundEndpointKind::OpenAiResponsesCompact
                        )) {
                    (
                        CompactString::const_new("gemini_key_required"),
                        "This endpoint requires a Gemini or all-access API key.".to_owned(),
                    )
                } else {
                    (
                        CompactString::const_new("key_group_mismatch"),
                        format!("此密钥仅可调用 {key_group}"),
                    )
                };
                let err = CanonicalStreamError {
                    code,
                    message,
                    status: 403,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }
        }

        let mut effective_device_id = ctx.device_id.clone();
        if effective_device_id.is_none() {
            if let Some(raw_json) = get_raw_body_json() {
                if let Some(dev) = extract_device_id_from_body(Some(raw_json.as_ref())) {
                    effective_device_id = Some(CompactString::from(dev));
                }
            }
        }

        // Step 1c1d: When global `health_probe.cache_default` is enabled, short-circuit probes
        // BEFORE client/protocol routing gates (`codex`, `gemini`, `blocked_client`, `claude_code_only`)
        // while preserving API key authz (`group_type`, `allowed_models`) and official-CC exclusions.
        if !panel_diagnostics
            && hp_cfg.cache_default.enabled
            && hp_cfg.intercept_unofficial
            && ctx.api_key.allows_model(&facts.requested_model)
        {
            let mut official_for_probe =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            let mut device_for_probe = effective_device_id.clone();
            if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages {
                if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                    if let InboundGateOutcome::Allowed { verdict, .. } =
                        evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            false,
                            None,
                        )
                    {
                        if device_for_probe.is_none() {
                            if let Some(ref uid) = verdict.user_id {
                                if !uid.device_id.is_empty() {
                                    device_for_probe =
                                        Some(CompactString::from(uid.device_id.as_str()));
                                }
                            }
                        }
                        if verdict.official {
                            official_for_probe = Some(true);
                        }
                    }
                }
            }
            if let Some(outcome) = self.try_short_circuit_health_probe(
                &ctx,
                &parsed_inbound,
                &facts,
                log_cfg,
                device_for_probe.as_deref(),
                &routing_snap.raw,
                official_for_probe,
                started_at,
            ) {
                return Ok(outcome);
            }
        }

        // Step 1c1c: Enforce live `routing.codex.{enabled, protocols, convert, clients}` and
        // `routing.gemini.{enabled, protocols}` policy gates (`handle-codex.mjs:860-904`,
        // `codex-restriction.mjs:11-44`, `gemini/routes.mjs:7054`).
        // Standalone Google AI Plan access point works even when CRAGGemini (`routing.gemini.enabled`) is off.
        if gemini_transport_override != Some(GeminiTransportOverride::GoogleAiPlanOnly) {
            if let Err(err) = crate::routing_gates::evaluate_platform_routing_gates(
                model_family,
                &ctx.endpoint_kind,
                origin_pool_id.as_str(),
                panel_diagnostics,
                &ctx.headers,
                &ctx.raw_body,
                &routing_snap.raw,
            ) {
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }
        }

        // Step 1c2: Inbound dual-gates (`vm2-admission`: Sub2 HMAC+nonce relay, per-pool
        // `claude_client_policy`, `ClaudeDesktopProbe`, `BlockedClient`, `claude_code_only`)
        // across BOTH `/v1/messages` AND `/v1/messages/count_tokens` (+ cross-protocol checks),
        // honoring `#3141` `panelDiagnostics` master-pin bypass and Gemini-scoped key delegation!
        let is_master_admission_key = ctx.api_key.is_master_session()
            || ctx.api_key.role.eq_ignore_ascii_case("master")
            || ctx.api_key.id == "__master__";
        if matches!(
            ctx.endpoint_kind,
            InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens
        ) && !panel_diagnostics
        {
            let is_count = ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens;
            if let Some(raw_json) = parsed_inbound.raw_json().filter(|v| v.is_object()) {
                let raw_model = raw_json.get("model").and_then(Value::as_str).unwrap_or("");
                let vm2_admission =
                    self.pre_dispatch()
                        .evaluate_claude_admission(&ClaudeAdmissionCheck {
                            headers: &ctx.headers,
                            body: raw_json,
                            raw_body: ctx.raw_body.as_ref(),
                            method: ctx.method.as_str(),
                            path: ctx.path.as_str(),
                            routing_raw: &routing_snap.raw,
                            is_master_key: is_master_admission_key,
                            resolved_pool_id: Some(origin_pool_id.as_str()),
                            is_anthropic_model: model_family == ModelFamily::Claude,
                            is_count_tokens: is_count,
                            panel_diagnostics,
                            request_id: ctx.request_id.as_str(),
                        });
                match vm2_admission {
                    ClaudeAdmissionOutcome::DesktopProbeAck { body } => {
                        let rendered = RenderedClientResponse::json(
                            StatusCode::OK,
                            Bytes::from(serde_json::to_vec(&body).unwrap_or_default()),
                        );
                        self.record_inbound_gate_log(
                            &ctx,
                            &facts,
                            log_cfg,
                            effective_device_id.as_deref(),
                            started_at,
                            raw_json,
                            &rendered,
                            UsageLogRow {
                                final_state: Some("verified".to_owned()),
                                via: Some("desktop-connection-probe".to_owned()),
                                attempt_count: Some(0),
                                stop_reason: Some("end_turn".to_owned()),
                                ..UsageLogRow::default()
                            },
                        );
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                    ClaudeAdmissionOutcome::Rejected {
                        http_status,
                        code,
                        message,
                        body,
                        final_state,
                        relay_reject,
                    } => {
                        let status =
                            StatusCode::from_u16(http_status).unwrap_or(StatusCode::FORBIDDEN);
                        let rendered = RenderedClientResponse::json(
                            status,
                            Bytes::from(serde_json::to_vec(&body).unwrap_or_default()),
                        );
                        self.record_inbound_gate_log(
                            &ctx,
                            &facts,
                            log_cfg,
                            effective_device_id.as_deref(),
                            started_at,
                            raw_json,
                            &rendered,
                            UsageLogRow {
                                final_state: Some(final_state.to_owned()),
                                error_code: Some(code.to_string()),
                                error_message: Some(message),
                                error_details: relay_reject
                                    .map(|r| json!({ "relay_reject": r }).to_string()),
                                ..UsageLogRow::default()
                            },
                        );
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                    ClaudeAdmissionOutcome::Allowed { client_class, .. } => {
                        if matches!(
                            client_class,
                            Some(ClientClass::ClaudeCode | ClientClass::ClaudeDesktop)
                        ) {
                            facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                tier: OfficialCcOriginTier::OfficialDirect,
                                version: None,
                            };
                        }
                        // Authoritative admission already passed (including per-pool overrides,
                        // Sub2 HMAC relay, and OMP). Inspect legacy classifier only for Desktop
                        // probe ack (when policy is off) and OfficialCC tier / device metadata.
                        match evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            is_count,
                            None,
                        ) {
                            InboundGateOutcome::ClaudeDesktopProbe
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "id": format!("msg_probe_{}", ctx.request_id),
                                        "type": "message",
                                        "role": "assistant",
                                        "model": raw_model,
                                        "content": [{ "type": "text", "text": "OK" }],
                                        "stop_reason": "end_turn",
                                        "stop_sequence": null,
                                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered = RenderedClientResponse::json(StatusCode::OK, body);
                                self.record_inbound_gate_log(
                                    &ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("verified".to_owned()),
                                        via: Some("desktop-connection-probe".to_owned()),
                                        attempt_count: Some(0),
                                        stop_reason: Some("end_turn".to_owned()),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            InboundGateOutcome::Allowed { verdict, .. }
                            | InboundGateOutcome::ClaudeCodeOnlyRejected { verdict } => {
                                if effective_device_id.is_none() {
                                    if let Some(ref uid) = verdict.user_id {
                                        if !uid.device_id.is_empty() {
                                            effective_device_id =
                                                Some(CompactString::from(uid.device_id.as_str()));
                                        }
                                    }
                                }
                                if verdict.official {
                                    let ir_tier = match verdict.tier {
                                        OfficialCcTier::OfficialAuxiliary => {
                                            OfficialCcOriginTier::OfficialAuxiliary
                                        }
                                        OfficialCcTier::OfficialProxied => {
                                            OfficialCcOriginTier::OfficialProxied
                                        }
                                        _ => OfficialCcOriginTier::OfficialDirect,
                                    };
                                    facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                        tier: ir_tier,
                                        version: None,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                    ClaudeAdmissionOutcome::NotApplicable => {
                        match evaluate_inbound_gates_from_parts(
                            &ctx.headers,
                            ctx.raw_body.as_ref(),
                            raw_json,
                            &routing_snap.raw,
                            is_count,
                            None,
                        ) {
                            InboundGateOutcome::BlockedClient(blocked) => {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "type": "error",
                                        "error": {
                                            "type": "permission_error",
                                            "code": "blocked_client",
                                            "message": format!("Client {} is not allowed", blocked.label),
                                        }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered =
                                    RenderedClientResponse::json(StatusCode::FORBIDDEN, body);
                                self.record_inbound_gate_log(
                                    &ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("client_blocked".to_owned()),
                                        error_code: Some("client_blocked".to_owned()),
                                        error_message: Some(format!(
                                            "当前不支持 {} 客户端调用 Claude 模型。",
                                            blocked.label
                                        )),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            InboundGateOutcome::ClaudeDesktopProbe
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "id": format!("msg_probe_{}", ctx.request_id),
                                        "type": "message",
                                        "role": "assistant",
                                        "model": raw_model,
                                        "content": [{ "type": "text", "text": "OK" }],
                                        "stop_reason": "end_turn",
                                        "stop_sequence": null,
                                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered = RenderedClientResponse::json(StatusCode::OK, body);
                                self.record_inbound_gate_log(
                                    &ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("verified".to_owned()),
                                        via: Some("desktop-connection-probe".to_owned()),
                                        attempt_count: Some(0),
                                        stop_reason: Some("end_turn".to_owned()),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            InboundGateOutcome::ClaudeCodeOnlyRejected { verdict }
                                if model_family == ModelFamily::Claude =>
                            {
                                let body = Bytes::from(
                                    serde_json::to_vec(&json!({
                                        "type": "error",
                                        "error": {
                                            "type": "permission_error",
                                            "code": "claude_code_only",
                                            "message": "Only official Claude Code clients are allowed",
                                        }
                                    }))
                                    .unwrap_or_default(),
                                );
                                let rendered =
                                    RenderedClientResponse::json(StatusCode::FORBIDDEN, body);
                                self.record_inbound_gate_log(
                                    &ctx,
                                    &facts,
                                    log_cfg,
                                    effective_device_id.as_deref(),
                                    started_at,
                                    raw_json,
                                    &rendered,
                                    UsageLogRow {
                                        final_state: Some("claude_code_only".to_owned()),
                                        error_code: Some("claude_code_only".to_owned()),
                                        error_message: Some(
                                            "当前仅允许官方 Claude Code 客户端调用 Claude 模型。请使用 Claude 官方客户端。"
                                                .to_owned(),
                                        ),
                                        error_details: Some(
                                            json!({ "fail_reasons": verdict.fail_reasons })
                                                .to_string(),
                                        ),
                                        ..UsageLogRow::default()
                                    },
                                );
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            InboundGateOutcome::Allowed { verdict, .. } => {
                                if effective_device_id.is_none() {
                                    if let Some(ref uid) = verdict.user_id {
                                        if !uid.device_id.is_empty() {
                                            effective_device_id =
                                                Some(CompactString::from(uid.device_id.as_str()));
                                        }
                                    }
                                }
                                if verdict.official {
                                    let ir_tier = match verdict.tier {
                                        OfficialCcTier::OfficialAuxiliary => {
                                            OfficialCcOriginTier::OfficialAuxiliary
                                        }
                                        OfficialCcTier::OfficialProxied => {
                                            OfficialCcOriginTier::OfficialProxied
                                        }
                                        _ => OfficialCcOriginTier::OfficialDirect,
                                    };
                                    facts.client_origin = ClientOrigin::OfficialClaudeCode {
                                        tier: ir_tier,
                                        version: None,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else if !panel_diagnostics {
            let raw_json_opt = get_raw_body_json();
            let vm2_cross = self
                .pre_dispatch()
                .evaluate_claude_admission(&ClaudeAdmissionCheck {
                    headers: &ctx.headers,
                    body: raw_json_opt.as_deref().unwrap_or(&Value::Null),
                    raw_body: ctx.raw_body.as_ref(),
                    method: ctx.method.as_str(),
                    path: ctx.path.as_str(),
                    routing_raw: &routing_snap.raw,
                    is_master_key: is_master_admission_key,
                    resolved_pool_id: Some(origin_pool_id.as_str()),
                    is_anthropic_model: model_family == ModelFamily::Claude,
                    is_count_tokens: false,
                    panel_diagnostics,
                    request_id: ctx.request_id.as_str(),
                });
            match vm2_cross {
                ClaudeAdmissionOutcome::Rejected {
                    http_status,
                    code,
                    message,
                    ..
                } => {
                    let err = CanonicalStreamError {
                        code,
                        message,
                        status: http_status,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
                ClaudeAdmissionOutcome::Allowed { .. }
                | ClaudeAdmissionOutcome::DesktopProbeAck { .. } => {}
                ClaudeAdmissionOutcome::NotApplicable => {
                    if let Some(ref raw_json) = raw_json_opt {
                        if let Some(blocked) = blocked_client_for(raw_json, &routing_snap.raw) {
                            let err = CanonicalStreamError {
                                code: CompactString::const_new("blocked_client"),
                                message: format!("Client {} is not allowed", blocked.label),
                                status: 403,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                    }
                    if model_family == ModelFamily::Claude
                        && claude_code_only_from_routing(&routing_snap.raw)
                    {
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("claude_code_only"),
                            message: "Only official Claude Code clients are allowed".to_owned(),
                            status: 403,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                }
            }
        }

        // Step 1c2b: Fallback health-probe short-circuit for non-default paths.
        if !panel_diagnostics {
            let official_traffic =
                matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. })
                    .then_some(true);
            if let Some(outcome) = self.try_short_circuit_health_probe(
                &ctx,
                &parsed_inbound,
                &facts,
                log_cfg,
                effective_device_id.as_deref(),
                &routing_snap.raw,
                official_traffic,
                started_at,
            ) {
                return Ok(outcome);
            }
        }

        // Step 1c3: Anthropic `warmup-intercept` short-circuit (`src/lib/protocol/warmup-intercept.mjs`).
        // Answers warmup / title / haiku-ping probes before account selection without consuming a slot or quota.
        if ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages
            && model_family != ModelFamily::Openai
            && !prefer_virtual_api_pool
            && key_cat != "api"
            && routing_snap
                .raw
                .get("health_probe")
                .and_then(|hp| hp.get("intercept_warmup"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            if let Some(raw_json) = get_raw_body_json() {
                let verified_official =
                    matches!(facts.client_origin, ClientOrigin::OfficialClaudeCode { .. });
                if let Some(warmup_kind) = detect_warmup_intercept(&raw_json, verified_official) {
                    let rendered = if facts.stream {
                        let sse = format_warmup_sse(warmup_kind, &facts.requested_model);
                        let mut headers = http::HeaderMap::new();
                        headers.insert(
                            http::header::CONTENT_TYPE,
                            http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
                        );
                        headers.insert(
                            http::header::CACHE_CONTROL,
                            http::HeaderValue::from_static("no-cache"),
                        );
                        headers.insert(
                            http::header::CONNECTION,
                            http::HeaderValue::from_static("keep-alive"),
                        );
                        RenderedClientResponse {
                            status: StatusCode::OK,
                            headers,
                            body: Bytes::from(sse.into_bytes()),
                        }
                    } else {
                        let mock = warmup_mock_message(warmup_kind, &facts.requested_model);
                        let body = Bytes::from(serde_json::to_vec(&mock).unwrap_or_default());
                        RenderedClientResponse::json(StatusCode::OK, body)
                    };
                    self.record_short_circuit_usage_log(
                        &ctx,
                        &facts,
                        log_cfg,
                        effective_device_id.as_deref(),
                        "warmup-intercept",
                        10,
                        warmup_kind.mock_output_tokens() as i64,
                        started_at,
                        &raw_json,
                        Some(&rendered),
                    );
                    return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                }
            }
        }

        // Step 1d: Unified `resolveSchedulerIdentity` across ALL protocols (Anthropic, OpenAI, Gemini)
        // + `#3111` stateless `gemfp_<24hex>` strictly for Gemini refusal-guard ban keys +
        // live `UnifiedInflightGuard` (`routing` phase) + zero-slot-hold `PreDispatchGate`!
        let inbound_body_json_arc = get_raw_body_json();
        let inbound_body_json: &Value = inbound_body_json_arc.as_deref().unwrap_or(&Value::Null);
        let caller_identity = (ctx.endpoint_kind == InboundEndpointKind::AnthropicMessages)
            .then(|| Arc::new(CcIdentity::capture(inbound_body_json, &ctx.headers)));
        let inbound_parent_session_id =
            extract_inbound_parent_session_id(&ctx.headers, inbound_body_json);
        let is_anthropic_count_tokens =
            ctx.endpoint_kind == InboundEndpointKind::AnthropicCountTokens;
        let sched_identity = resolve_unified_scheduler_identity(
            &ctx,
            &facts,
            &origin_pool_id,
            effective_device_id.as_ref(),
            inbound_body_json,
            inbound_parent_session_id.as_ref(),
            is_anthropic_count_tokens,
        );
        let mut effective_pre_session_id = sched_identity.effective_pre_session_id;
        let effective_legacy_session_id = sched_identity.legacy_session_id;
        let effective_client_session_id: Option<String> = sched_identity
            .audit_session_id
            .as_ref()
            .map(|s| s.to_string())
            .or_else(|| facts.session_key.clone());
        let effective_session_id_source = sched_identity.session_id_source;
        let effective_parent_session_id = sched_identity.parent_session_id;
        let mut is_ephemeral_probe = sched_identity.is_ephemeral_probe;
        let mut has_stable_scheduler_session = sched_identity.has_stable_session;
        // Collapse `resp_1 -> resp_2 -> resp_3` `previous_response_id` chains back to the root session.
        if effective_session_id_source.as_deref() == Some("explicit") {
            if let Some(prev_id) = effective_pre_session_id
                .as_deref()
                .filter(|s| is_valid_previous_response_id(s))
            {
                if let Some(root_sid) = self.previous_responses().lookup_session_root(prev_id) {
                    effective_pre_session_id = Some(root_sid);
                }
            }
        }
        // Resolve Gemini tool-continuation binding BEFORE `AcquireRequest` so tool-result
        // turns reuse the bound sticky `session_id` and stay on the same CRAGGemini account.
        let is_pre_gemini_compact = ctx.endpoint_kind
            == InboundEndpointKind::OpenAiResponsesCompact
            || has_compact_header(&ctx.headers);
        let (continuation_call_ids, trailing_tool_result_count) =
            if model_family == ModelFamily::Gemini && !is_pre_gemini_compact {
                extract_trailing_tool_result_call_ids(inbound_proto, inbound_body_json)
            } else {
                (Vec::new(), 0)
            };
        let has_trailing_tool_results = trailing_tool_result_count > 0;
        let direct_continuation_binding = if !continuation_call_ids.is_empty() {
            self.gemini_tool_continuations()
                .resolve_by_call_ids(&continuation_call_ids)
        } else {
            None
        };
        if let Some(ref binding) = direct_continuation_binding {
            if let Some(ref sid) = binding.session_id {
                if !sid.is_empty() {
                    effective_pre_session_id = Some(sid.clone());
                    has_stable_scheduler_session = true;
                }
            }
            is_ephemeral_probe = false;
        }

        let gemini_prefix_seed = if model_family == ModelFamily::Gemini {
            derive_gemini_prefix_seed_from_json(&ctx.raw_body)
                .unwrap_or_else(|| facts.tail_text_8kb.clone())
        } else {
            String::new()
        };
        let gemini_owner_scope_str = ctx
            .api_key
            .owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|o| format!("user:{o}"))
            .or_else(|| {
                ctx.client_ip
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let gemini_ban_model = if model_family == ModelFamily::Gemini
            && !is_gemini_scope_model(&facts.requested_model)
        {
            let trimmed = facts.requested_model.trim();
            if trimmed.to_ascii_lowercase().starts_with("claude-") {
                format!("anti-{trimmed}")
            } else {
                format!("ag-{trimmed}")
            }
        } else {
            facts.requested_model.clone()
        };
        // Keep `gemfp_<24hex>` strictly for Gemini refusal-guard ban keys (NOT `scheduler_session_id`).
        let gemini_ban_session_id: Option<CompactString> = facts
            .session_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .or_else(|| {
                if model_family == ModelFamily::Gemini {
                    derive_gemini_stateless_session_id(
                        (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                        gemini_owner_scope_str.as_deref(),
                        &gemini_ban_model,
                        Some(ctx.raw_body.as_ref()),
                        &facts.tail_text_8kb,
                    )
                    .map(CompactString::from)
                } else {
                    None
                }
            });

        let inflight_user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut inflight_guard = UnifiedInflightGuard::start(
            Arc::clone(self.log_sink()),
            InflightMeta {
                request_id: ctx.request_id.clone(),
                api_key_id: (!ctx.api_key.id.is_empty()).then(|| ctx.api_key.id.clone()),
                owner_id: ctx.api_key.owner_id.clone(),
                group_id: group_id_for_log(&ctx.api_key),
                protocol: CompactString::from(ctx.endpoint_kind.log_protocol()),
                model: CompactString::from(facts.requested_model.as_str()),
                session_id: facts
                    .session_key
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(CompactString::from)
                    .or_else(|| effective_pre_session_id.clone()),
                vm_id: None,
                started_at_ms: self.engine().now_ms(),
                phase: CompactString::const_new("routing"),
                attempt_count: 0,
                ttft_ms: None,
                account_id: None,
                outbound_session_id: None,
                vm_owner_user_id: None,
                stream: Some(facts.stream),
                has_tools: Some(inbound_body_has_tools(inbound_body_json)),
                method: Some(CompactString::from(ctx.method.as_str())),
                path: Some(CompactString::from(ctx.path.as_str())),
                user_agent: inflight_user_agent,
                client_ip: ctx.client_ip.clone(),
                log_mode: Some(CompactString::const_new(log_cfg.as_str())),
            },
        );

        let flat_hdrs = flatten_headers_lowercase(&ctx.headers);
        let pool_jev_profile = self
            .engine()
            .config_snapshot()
            .get_pool(origin_pool_id.as_str())
            .map(|p| p.jev_profile);
        let is_auto_mode_classifier = gateway_proto::inbound::is_verified_auto_mode_classifier(
            inbound_body_json,
            facts.client_origin.is_verified_official_cc(),
        );
        let pre_input = PreDispatchInput {
            request_id: ctx.request_id.clone(),
            protocol: CompactString::from(inbound_proto.as_str()),
            model: CompactString::from(facts.requested_model.as_str()),
            api_key: &ctx.api_key,
            resolved_pool_id: Some(origin_pool_id.clone()),
            pool_jev_profile,
            session_id: if model_family == ModelFamily::Gemini {
                gemini_ban_session_id.clone()
            } else {
                effective_pre_session_id.clone()
            },
            device_id: effective_device_id.clone(),
            client_ip: ctx.client_ip.clone(),
            headers: flat_hdrs,
            messages_tail_text: facts.tail_text_8kb.clone(),
            refusal_text: gateway_risk::refusal_user_text(inbound_body_json),
            is_auto_mode_classifier,
        };
        let zero_inject = routing_snap
            .raw
            .pointer("/gemini/prompt_policy/preset")
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("zero"))
            || routing_snap
                .raw
                .pointer("/crag_gemini/prompt_policy/preset")
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case("zero"));
        let openai_flat_ir = if self.pre_dispatch().has_vm2_engine()
            && matches!(
                inbound_proto,
                WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses
            ) {
            parsed_inbound.normalized(&ctx.headers).ok()
        } else {
            None
        };
        let pre_body_ctx = PreDispatchBodyContext {
            inbound_json: Some(inbound_body_json),
            raw_body: Some(ctx.raw_body.as_ref()),
            method: ctx.method.as_str(),
            path: ctx.path.as_str(),
            official_client: facts.client_origin.is_verified_official_cc(),
            zero_inject,
            panel_diagnostics,
            routing_raw: Some(&routing_snap.raw),
            normalized_flat: openai_flat_ir.as_deref(),
        };

        let eff_cfg = self.config().resolve_with_routing(&routing_snap.raw);
        let account_cap = eff_cfg.effective_account_cap();
        let max_switches = if model_family == ModelFamily::Gemini {
            eff_cfg.resolve_gemini_max_switches(&routing_snap.raw)
        } else {
            eff_cfg.max_account_switches
        };
        let eff_deadline_ms = if pre_commit_keepalive && facts.stream && !panel_diagnostics {
            keepalive_pre_commit_deadline_ms(
                &eff_cfg,
                &routing_snap.raw,
                model_family == ModelFamily::Gemini,
                &ctx.raw_body,
            )
        } else {
            effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, panel_diagnostics)
        };
        let local_deadline =
            ingress_started_at.unwrap_or(started_at) + Duration::from_millis(eff_deadline_ms);
        let deadline = match ingress_deadline {
            Some(d) => d.min(local_deadline),
            None => local_deadline,
        };
        let pre_dispatch_res = if Instant::now() >= deadline {
            None
        } else {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                self.pre_dispatch()
                    .evaluate_for_selection(&pre_input, &pre_body_ctx),
            )
            .await
            .ok()
        };
        let Some(pre_dispatch_outcome) = pre_dispatch_res else {
            let err = CanonicalStreamError {
                code: CompactString::const_new("gateway_timeout"),
                message: format!("upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
                status: 504,
                retryable: true,
                is_context_length_exceeded: false,
            };
            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                inbound_proto,
                &err,
            )));
        };

        let (decision, account_review) = pre_dispatch_outcome?;
        let (jev_downgrade_pool_id, jev_state) = match decision {
            PreDispatchDecision::Allow => (None, None),
            PreDispatchDecision::Downgrade { pool_id, reason } => {
                (Some(pool_id.as_pool_id().clone()), Some(reason.to_string()))
            }
            PreDispatchDecision::Block {
                http_status,
                code,
                message,
            } => {
                let is_refusal_guard = code == "refusal_guard";
                let err = CanonicalStreamError {
                    code: code.clone(),
                    message: message.clone(),
                    status: http_status,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                let mut rendered = write_error_as(inbound_proto, &err);
                if is_refusal_guard {
                    rendered = with_no_retry_header(rendered);
                }
                self.record_pre_dispatch_block_log(
                    &ctx,
                    &facts,
                    log_cfg,
                    effective_pre_session_id.as_deref(),
                    effective_device_id.as_deref(),
                    gemini_ban_session_id.as_deref(),
                    started_at,
                    inbound_body_json,
                    &code,
                    &message,
                    &rendered,
                    None,
                );
                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
            }
        };

        // Step 1e: All token-counting endpoints (`/v1/messages/count_tokens`,
        // `/messages/count_tokens`, `/v1/responses/input_tokens`, Gemini `:countTokens`)
        // unconditionally short-circuit locally via the CJK-aware calibrated estimator with exact
        // per-protocol response schemas (#22 Rule 6) — never entering scheduling, slot selection,
        // sticky binding, RPM accounting, billing, or upstream requests.
        let render_local_count = || {
            let mut parsed = match parsed_inbound.parse_owned(&ctx.headers) {
                Ok(r) => r,
                Err(e) => {
                    return Ok(UnifiedExecutionOutcome::Immediate(
                        render_wire_error_response(inbound_proto, &e),
                    ));
                }
            };
            self.previous_responses().expand_and_finalize(&mut parsed);
            let is_gemini_ct = model_family == ModelFamily::Gemini
                || matches!(ctx.endpoint_kind, InboundEndpointKind::Gemini { .. });
            let tokens = estimate_calibrated_flat_input_tokens(&parsed, is_gemini_ct);
            let rendered = match ctx.endpoint_kind {
                InboundEndpointKind::AnthropicCountTokens => render_anthropic_count_tokens(tokens),
                InboundEndpointKind::OpenAiResponsesInputTokens => {
                    render_responses_input_tokens(tokens)
                }
                InboundEndpointKind::Gemini { .. } => render_gemini_count_tokens(tokens),
                _ => render_openai_chat_count_tokens(tokens),
            };
            Ok(UnifiedExecutionOutcome::Immediate(rendered))
        };
        if ctx.endpoint_kind.is_count_tokens() {
            return render_local_count();
        }

        // Prepare shared lazy `Arc<NormalizedFlatRequest>` holder (parsed at most ONCE across all attempts).
        let (redaction_enabled, native_redactor) = build_redactor_from_routing(&routing_snap.raw);
        let mut anthropic_sanitizer_cfg =
            AnthropicSanitizerConfig::from_routing_json(&routing_snap.raw);
        let preserve_thinking_signatures = anthropic_sanitizer_cfg.preserve_thinking_signatures;
        let gemini_waf_cfg = GeminiWafConfig::from_routing_json(&routing_snap.raw);
        let official_cc_passthrough_enabled = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| c.get("official_cc_passthrough"))
            .and_then(Value::as_bool)
            == Some(true);
        let global_persona_preset = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| {
                c.get("persona_preset")
                    .or_else(|| c.get("crag_persona_preset"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let materialize_images_cfg = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| c.get("materialize_remote_images"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let mut shared_flat_opt: Option<Arc<NormalizedFlatRequest>> = None;
        let session_id = effective_pre_session_id
            .clone()
            .unwrap_or_else(|| CompactString::from(uuid::Uuid::new_v4().to_string()));

        // Codex uploaded `file_id` ownership & account stickiness:
        // 1) Reject cross-tenant references to tracked `file_id`s with 403 before any scheduling.
        // 2) Pin same-tenant Codex requests back to the uploading account so OpenAI `file_id`
        //    resolves on the same account without bypassing pool/tenant/model policies.
        let mut file_pinned_node_key: Option<NodeKey> = None;
        for fid in crate::codex_uds::extract_referenced_file_ids(inbound_body_json) {
            match self
                .codex_file_registry()
                .lookup_checked(&fid, ctx.api_key.id.as_str())
            {
                crate::codex_uds::CodexFileLookupResult::NotTracked => {}
                crate::codex_uds::CodexFileLookupResult::ForbiddenOwner => {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("file_access_denied"),
                        message: format!(
                            "Referenced file_id '{fid}' does not belong to this API key"
                        ),
                        status: 403,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
                crate::codex_uds::CodexFileLookupResult::Owned(rec) => {
                    if let Some(ref existing) = file_pinned_node_key {
                        if *existing != rec.node_key {
                            let err = CanonicalStreamError {
                                code: CompactString::const_new("conflicting_file_accounts"),
                                message: "Referenced file_ids belong to different Codex accounts and cannot be combined in one request".to_owned(),
                                status: 400,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                    } else {
                        file_pinned_node_key = Some(rec.node_key);
                    }
                }
            }
        }
        let active_file_pin = if model_family == ModelFamily::Openai {
            file_pinned_node_key
        } else {
            None
        };

        let pinned_node_key = if panel_diagnostics {
            resolve_pinned_node_key(&ctx.headers, model_family, self.fleet_store().as_ref())
        } else {
            None
        };
        let effective_node_cap = if pinned_node_key.is_some() || active_file_pin.is_some() {
            1
        } else {
            account_cap.min(max_switches.saturating_add(1))
        };
        let max_attempts = if pinned_node_key.is_some() || active_file_pin.is_some() {
            1
        } else {
            eff_cfg.max_total_attempts.max(1)
        };
        let can_switch_next = |distinct_count: usize| -> bool {
            pinned_node_key.is_none()
                && active_file_pin.is_none()
                && distinct_count < effective_node_cap
                && Instant::now() < deadline
        };
        let (eff_body, outer_body) =
            gateway_proto::session_identity::unwrap_ws_response_envelope(inbound_body_json);
        let has_previous_response_id = eff_body
            .get("previous_response_id")
            .or_else(|| outer_body.and_then(|o| o.get("previous_response_id")))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let codex_skip_session_gate = model_family == ModelFamily::Openai
            && routing_snap
                .raw
                .get("codex")
                .and_then(|c| c.get("skip_session_gate"))
                .and_then(Value::as_bool)
                == Some(true)
            && !has_previous_response_id;
        let is_derived_session = matches!(
            effective_session_id_source.as_deref(),
            Some("derived_first_turn" | "derived_multi_turn" | "derived_digest")
        );
        // Decouple derived stateless cache affinity from strict concurrency-1 FIFO serialization
        // across Gemini, OpenAI-Codex, and Claude (unless `routing.<platform>.gate_derived_sessions`
        // opts back in or the turn carries a stateful `previous_response_id`).
        let gate_derived_sessions = match model_family {
            ModelFamily::Gemini => {
                routing_snap
                    .raw
                    .get("gemini")
                    .and_then(|g| g.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Openai => {
                routing_snap
                    .raw
                    .get("codex")
                    .and_then(|c| c.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Claude => {
                routing_snap
                    .raw
                    .get("claude")
                    .and_then(|c| c.get("gate_derived_sessions"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            ModelFamily::Other => false,
        };
        let derived_skip_session_gate =
            is_derived_session && !gate_derived_sessions && !has_previous_response_id;
        let mut distinct_nodes: HashSet<NodeKey> = HashSet::new();
        let mut gemini_429_nodes_hit: HashSet<NodeKey> = HashSet::new();
        let mut node_attempt_counts: HashMap<NodeKey, usize> = HashMap::new();
        let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
        let mut queue_recovered = false;
        let mut gemini_model_capacity_nodes: HashSet<NodeKey> = HashSet::new();
        let mut active_lease: Option<(LeaseGuard, scheduler_proto::AcquireResponse)> = None;
        let mut last_attempt_failure: Option<PendingAttemptFailure> = None;
        let mut last_attempt_log_snap: Option<LastAttemptLogSnapshot> = None;
        let mut home_node_key: Option<NodeKey> = None;
        let mut allow_queue = true;
        let mut home_same_account_retries: usize = 0;
        let mut total_hops: usize = 0;
        let mut pinned_anthropic_cache_ttl: Option<ProtoCacheTtl> = None;

        let keep_pin_on_model_gate = keep_pin_on_model_gate_enabled(&routing_snap.raw);
        let session_affinity_first = session_affinity_first_enabled(&routing_snap.raw);
        let anthropic_prompt_risk = (model_family == ModelFamily::Claude).then(|| {
            estimate_anthropic_large_cold(
                ctx.raw_body.len(),
                parsed_inbound.raw_json(),
                &routing_snap.raw,
            )
        });
        let quota_turn = anthropic_prompt_risk.and_then(|risk| {
            if ctx.endpoint_kind != InboundEndpointKind::AnthropicMessages
                || !has_stable_scheduler_session
                || is_ephemeral_probe
                || panel_diagnostics
                || ctx.api_key.id.is_empty()
                || session_id.is_empty()
                || risk.threshold == 0
                || risk.full < risk.threshold
                || routing_snap.raw.pointer("/quota/guard_large_cold") == Some(&Value::Bool(false))
            {
                return None;
            }
            quota_reads::QuotaTurn::prepare(
                &self.quota_reads,
                &(
                    &ctx.api_key.owner_id,
                    &ctx.api_key.id,
                    &origin_pool_id,
                    routing_snap.version,
                    self.engine().config_snapshot().config_version(),
                    &session_id,
                    &facts.requested_model,
                ),
                inbound_body_json,
                risk.threshold,
                self.engine().now_ms(),
            )
        });
        let gemini_quota_group = if model_family == ModelFamily::Gemini {
            quota_group_for_model(facts.requested_model.as_str())
        } else {
            None
        };
        let gemini_model_group = if model_family == ModelFamily::Gemini {
            resolve_gemini_model_group(
                self.fleet_store().as_ref(),
                facts.requested_model.as_str(),
                None,
            )
        } else {
            None
        };
        let mut attempt_model_gated_nodes: Vec<NodeKey> = Vec::new();
        let gap_canonical_model =
            resolve_google_ai_plan_model(facts.requested_model.as_str()).map(|(spec, _)| spec.id);
        let is_model_only_from_overlay =
            |snap: &scheduler_core::snapshot::IndexedSnapshot, node_key: &str| -> bool {
                snap.is_model_only_from_overlay(node_key, facts.requested_model.as_str())
                    || gap_canonical_model
                        .is_some_and(|canon| snap.is_model_only_from_overlay(node_key, canon))
            };
        let sched_model = if model_family == ModelFamily::Openai {
            effective_routing_model
        } else if gemini_transport_override != Some(GeminiTransportOverride::CragGeminiOnly) {
            gap_canonical_model.unwrap_or(facts.requested_model.as_str())
        } else {
            facts.requested_model.as_str()
        };

        let scheduler_request_id = if model_family == ModelFamily::Gemini {
            CompactString::new(uuid::Uuid::new_v4().to_string())
        } else {
            ctx.request_id.clone()
        };
        let turn_session = (model_family == ModelFamily::Gemini
            && has_stable_scheduler_session
            && !is_ephemeral_probe
            && (!derived_skip_session_gate || direct_continuation_binding.is_some()))
        .then(|| {
            let owner = ctx
                .api_key
                .owner_id
                .as_deref()
                .filter(|id| !id.is_empty() && *id != gateway_store::PLATFORM_OWNER_SENTINEL)
                .map(|id| format!("user:{id}"));
            derive_scoped_gemini_conversation_id(
                owner.as_deref(),
                Some(origin_pool_id.as_str()),
                Some(if ctx.api_key.id.is_empty() {
                    "anon"
                } else {
                    ctx.api_key.id.as_str()
                }),
                "",
                session_id.as_str(),
            )
        });
        let build_acq_req = |attempt_no: u32,
                             mut excluded: Vec<NodeKey>,
                             transient_tried: Vec<NodeKey>,
                             runtime_model_gated: &[NodeKey],
                             disable_queue: bool|
         -> AcquireRequest {
            let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
                ctx.api_key.resolve_scheduler_pool_scope(&origin_pool_id);
            let mut allowed_node_keys: Vec<NodeKey> = if panel_diagnostics
                || pool_binding_mode == PoolBindingMode::StrictPool
                || !allowed_pool_ids.is_empty()
            {
                // Pool-bound keys authorize membership via the resolved pool; never intersect stale allowed_vms.
                Vec::new()
            } else {
                resolve_legacy_allowed_node_keys_for_request(
                    &ctx.api_key,
                    model_family,
                    Some(inbound_proto),
                    Some(facts.requested_model.as_str()),
                    self.fleet_store().as_ref(),
                )
            };
            if pinned_node_key.is_none() {
                if let Some(ref file_nk) = active_file_pin {
                    if allowed_node_keys.is_empty() {
                        allowed_node_keys.push(file_nk.clone());
                    } else if allowed_node_keys.contains(file_nk) {
                        allowed_node_keys.retain(|nk| nk == file_nk);
                    } else {
                        allowed_node_keys = vec![CompactString::const_new(
                            gateway_store::NO_ELIGIBLE_NODE_SENTINEL,
                        )];
                    }
                }
            }
            let (sched_owner_id, strict_tenant_only) =
                ctx.api_key.resolve_scheduler_owner_scope(panel_diagnostics);
            let mut allowed_models = ctx.api_key.effective_scheduler_allowed_models(sched_model);
            if sched_model != facts.requested_model.as_str()
                && ctx.api_key.allows_model(&facts.requested_model)
                && !allowed_models.is_empty()
                && !allowed_models
                    .iter()
                    .any(|m| m.as_str() == "*" || m.eq_ignore_ascii_case(sched_model))
            {
                allowed_models.push(CompactString::from(sched_model));
            }
            let lower_model = facts.requested_model.to_ascii_lowercase();
            let now_ms = self.engine().now_ms();
            let mut model_gated_node_keys = collect_model_gated_nodes_for_request(
                self.fleet_store().as_ref(),
                facts.requested_model.as_str(),
                pinned_node_key.as_ref(),
                model_family,
                now_ms,
            );
            for nk in runtime_model_gated {
                if !model_gated_node_keys.contains(nk) {
                    model_gated_node_keys.push(nk.clone());
                }
            }
            for nk in &model_gated_node_keys {
                if pinned_node_key.as_ref() != Some(nk) && !excluded.contains(nk) {
                    excluded.push(nk.clone());
                }
            }
            // Google AI Plan / dual-transport candidate filtering:
            // - Standalone `GoogleAiPlanOnly`: only GeminiEnv accounts with ready Google AI Plan OAuth credentials.
            // - Explicit `CragGeminiOnly`: exclude standalone-only Google AI Plan accounts.
            // - Normal routes: exclude standalone-only or strict `google_ai_plan` accounts when the
            //   requested model is outside the 4-model catalog or Google AI Plan OAuth is not ready.
            if let Some(ref gap) = gap_client {
                let gap_store = gap.store();
                let model_in_gap_catalog = is_google_ai_plan_model(facts.requested_model.as_str());
                let snap = self.engine().config_snapshot();
                let snap_nodes = &snap.raw.nodes;
                for n in snap_nodes {
                    if pinned_node_key.as_ref() == Some(&n.node_key) {
                        continue;
                    }
                    let should_exclude = match gemini_transport_override {
                        Some(GeminiTransportOverride::GoogleAiPlanOnly) => {
                            n.node_type != NodeType::GeminiEnv
                                || !gap_store.is_account_ready(n.node_id.as_str())
                        }
                        Some(GeminiTransportOverride::CragGeminiOnly) => {
                            n.node_type == NodeType::GeminiEnv
                                && (gap_store.is_standalone_env(n.node_id.as_str())
                                    || self.engine().is_node_crag_unavailable(n.node_key.as_str())
                                    || is_model_only_from_overlay(&snap, n.node_key.as_str()))
                        }
                        None => {
                            if n.node_type == NodeType::GeminiEnv {
                                let eid = n.node_id.as_str();
                                let is_standalone = gap_store.is_standalone_env(eid);
                                let strict_gap = gap_store.get_transport_mode(eid)
                                    == GoogleAiPlanTransportMode::GoogleAiPlan;
                                if is_standalone || strict_gap {
                                    !model_in_gap_catalog || !gap_store.is_account_ready(eid)
                                } else {
                                    let (planned_ch, _) = resolve_gemini_target_channel_plan(
                                        eid,
                                        facts.requested_model.as_str(),
                                        None,
                                        Some(gap.as_ref()),
                                        &gap_config,
                                    );
                                    planned_ch == TargetChannel::GeminiCrag
                                        && (self
                                            .engine()
                                            .is_node_crag_unavailable(n.node_key.as_str())
                                            || is_model_only_from_overlay(
                                                &snap,
                                                n.node_key.as_str(),
                                            ))
                                }
                            } else {
                                false
                            }
                        }
                    };
                    if should_exclude && !excluded.contains(&n.node_key) {
                        excluded.push(n.node_key.clone());
                    }
                }
            }
            // Codex compaction snapshots (foreground or async V2 background) have no state
            // dependency on the in-flight main turn; FIFO-serializing them stalls the whole
            // conversation for the compaction duration (#4181).
            let is_codex_compaction = model_family == ModelFamily::Openai
                && !has_previous_response_id
                && is_codex_compaction_request(&ctx.headers, inbound_body_json);
            let skip_session_gate = panel_diagnostics
                || is_ephemeral_probe
                || !has_stable_scheduler_session
                || codex_skip_session_gate
                || derived_skip_session_gate
                || is_codex_compaction;
            let continuing_node_keys = resolve_continuing_node_keys_for_family(
                self.engine(),
                has_stable_scheduler_session,
                model_family,
                &ctx.api_key.id,
                session_id.as_str(),
            );
            let (anthropic_is_large_cold, anthropic_uncached_tokens) = anthropic_prompt_risk
                .map(|risk| risk.for_attempt(attempt_no))
                .unwrap_or((false, None));
            AcquireRequest {
                request_id: scheduler_request_id.clone(),
                attempt_no,
                controller_epoch: self.config().controller_epoch.clone(),
                min_config_version: self.config().min_config_version,
                origin_pool_id: origin_pool_id.clone(),
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                api_key_scope: ApiKeyScope {
                    api_key_id: ctx.api_key.id.clone(),
                    pool_binding_mode,
                    default_pool_id,
                    allowed_pool_ids,
                    allowed_models,
                    owner_id: sched_owner_id,
                    strict_tenant_only,
                    allowed_node_keys,
                },
                model: CompactString::from(sched_model),
                model_family,
                protocol: CompactString::from(inbound_proto.as_str()),
                // On failover `switch_to` (`attempt_no > 1`), clear sticky `machine_id` so a bad/full
                // machine affinity never pins retries onto the failing node!
                machine_id: if attempt_no > 1 {
                    None
                } else {
                    effective_device_id.clone()
                },
                session_id: session_id.clone(),
                legacy_session_id: effective_legacy_session_id.clone(),
                session_id_source: effective_session_id_source.clone(),
                parent_session_id: effective_parent_session_id.clone(),
                is_ephemeral_probe,
                no_queue: disable_queue,
                is_admin_diagnostic: panel_diagnostics,
                pin_node_key: pinned_node_key.clone(),
                exclude_nodes: excluded,
                transient_tried_nodes: transient_tried,
                keep_pin_on_model_gate,
                model_gated_node_keys,
                skip_session_gate,
                session_affinity_first,
                continuing_node_keys,
                quota_group: gemini_quota_group.clone(),
                is_large_cold: anthropic_is_large_cold,
                estimated_uncached_tokens: anthropic_uncached_tokens,
                verified_quota_read: quota_turn.as_ref().and_then(|turn| turn.read.clone()),
                is_tool_continuation: has_trailing_tool_results || has_previous_response_id,
                // Matches `isFableModel` in `src/lib/pool/upstream-error-policy.mjs:208` (`cc_native.rs:939`):
                // never misclassify `claude-opus-*` as Max-only Fable!
                is_fable_model: lower_model.contains("fable") || lower_model.contains("mythos"),
                model_group: gemini_model_group.as_ref().map(|s| s.to_string()),
                bypass_model_group_quota: panel_diagnostics && pinned_node_key.is_some(),
                max_wait_ms: Some(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(u64::MAX as u128) as u64,
                ),
            }
        };

        for attempt_idx in 1..=max_attempts {
            if active_lease.is_none() && Instant::now() >= deadline {
                let err = CanonicalStreamError {
                    code: CompactString::const_new("gateway_timeout"),
                    message: format!("upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"),
                    status: 504,
                    retryable: true,
                    is_context_length_exceeded: false,
                };
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }
            // Acquire on attempt 1, or switch on subsequent failover attempts.
            let acquired = if let Some((prev_guard, prev_acq)) = active_lease.take() {
                let exit_id = self.resolve_exit_id(&prev_acq.selected_node);
                let fail_report = last_attempt_failure
                    .as_ref()
                    .map(|f| f.to_failure_report(exit_id.clone()))
                    .unwrap_or_else(|| FailureReport {
                        http_status: 502,
                        error_class: ErrorClass::Server5xx,
                        exit_id,
                        ..FailureReport::default()
                    });
                let switch_rem_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                if switch_rem_ms == 0 {
                    let _ = prev_guard.release_failure(ReleaseOutcome::Error, fail_report, None);
                    if let Some(fail) = last_attempt_failure.take() {
                        let resp = render_pending_terminal_response(
                            inbound_proto,
                            &fail,
                            panel_diagnostics,
                            pinned_node_key.is_some(),
                        );
                        if let Some(snap) = last_attempt_log_snap.take() {
                            self.record_terminal_attempt_failure(
                                &ctx,
                                &parsed_inbound,
                                &facts,
                                log_cfg,
                                started_at,
                                &fail,
                                &resp,
                                snap,
                            );
                        }
                        return Ok(UnifiedExecutionOutcome::Immediate(resp));
                    }
                    let sched_err = scheduler_proto::ScheduleError::PoolExhausted {
                        retry_after_sec: None,
                        explain: Box::new(scheduler_proto::DecisionExplain::default()),
                    };
                    self.record_schedule_rejection(
                        &ctx,
                        &parsed_inbound,
                        &facts,
                        &origin_pool_id,
                        effective_pre_session_id.as_ref(),
                        effective_device_id.as_ref(),
                        started_at,
                        &sched_err,
                    );
                    return Err(GatewayError::Schedule(sched_err));
                }
                let next_acq = build_acq_req(
                    attempt_idx as u32,
                    hard_exclude_nodes.clone(),
                    transient_tried_nodes.clone(),
                    &attempt_model_gated_nodes,
                    queue_recovered,
                );
                match prev_guard
                    .switch_to_before(
                        fail_report,
                        next_acq,
                        tokio::time::Instant::from_std(deadline),
                    )
                    .await
                {
                    Ok((next, next_guard)) => {
                        active_lease = Some((next_guard, next.clone()));
                        next
                    }
                    Err(sched_err) => {
                        if let Some(fail) = last_attempt_failure.take() {
                            let resp = render_pending_terminal_response(
                                inbound_proto,
                                &fail,
                                panel_diagnostics,
                                pinned_node_key.is_some(),
                            );
                            if let Some(snap) = last_attempt_log_snap.take() {
                                self.record_terminal_attempt_failure(
                                    &ctx,
                                    &parsed_inbound,
                                    &facts,
                                    log_cfg,
                                    started_at,
                                    &fail,
                                    &resp,
                                    snap,
                                );
                            }
                            return Ok(UnifiedExecutionOutcome::Immediate(resp));
                        }
                        self.record_schedule_rejection(
                            &ctx,
                            &parsed_inbound,
                            &facts,
                            &origin_pool_id,
                            effective_pre_session_id.as_ref(),
                            effective_device_id.as_ref(),
                            started_at,
                            &sched_err,
                        );
                        return Err(GatewayError::Schedule(sched_err));
                    }
                }
            } else {
                let acq_req = build_acq_req(
                    1,
                    hard_exclude_nodes.clone(),
                    transient_tried_nodes.clone(),
                    &attempt_model_gated_nodes,
                    false,
                );
                let keep_home_eligible = eff_cfg.keep_session_home
                    && model_family != ModelFamily::Gemini
                    && !acq_req.is_admin_diagnostic
                    && !acq_req.is_ephemeral_probe
                    && !acq_req.session_id.is_empty()
                    && acq_req.parent_session_id.is_none()
                    && !codex_skip_session_gate;
                allow_queue = !acq_req.no_queue;
                match self
                    .engine()
                    .acquire_with_deadline(acq_req, Some(tokio::time::Instant::from_std(deadline)))
                    .await
                {
                    Ok(acq) => {
                        if keep_home_eligible && acquired_with_session_pin(&acq) {
                            home_node_key = Some(acq.selected_node.node_key.clone());
                        }
                        let guard = LeaseGuard::with_node(
                            Arc::clone(self.engine()),
                            acq.lease_id.clone(),
                            acq.selected_node.node_key.clone(),
                        );
                        active_lease = Some((guard, acq.clone()));
                        acq
                    }
                    Err(sched_err) => {
                        self.record_schedule_rejection(
                            &ctx,
                            &parsed_inbound,
                            &facts,
                            &origin_pool_id,
                            effective_pre_session_id.as_ref(),
                            effective_device_id.as_ref(),
                            started_at,
                            &sched_err,
                        );
                        return Err(GatewayError::Schedule(sched_err));
                    }
                }
            };

            let node = &acquired.selected_node;
            let turn_snapshot =
                (node.node_type == NodeType::GeminiEnv).then(|| self.engine().config_snapshot());
            let turn_binding = turn_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.raw.gemini_turn_bindings.get(&node.node_key));
            // Build `TargetChannel` and `SlotContext` for this attempt before cutover check so
            // `ApiDirect` channels inherit their paired platform switch (`anthropic` / `codex` / `gemini`).
            let vm_rec = self.fleet_store().get_vm(node.node_id.as_str());
            let ep_rec = if node.node_type == NodeType::ApiEndpoint {
                self.fleet_store().get_api_endpoint(node.node_id.as_str())
            } else {
                None
            };
            let attempt_exit_id = ep_rec
                .as_deref()
                .and_then(|ep| ep.exit_id())
                .or_else(|| vm_rec.as_deref().and_then(|vm| vm.exit_id()));
            if let Some((ref mut active_guard, _)) = active_lease {
                active_guard.set_exit_id(attempt_exit_id.clone());
            }

            let (initial_target_channel, allow_fallback_to_crag) =
                if node.node_type == NodeType::GeminiEnv {
                    let (ch, raw_fallback) = resolve_gemini_target_channel_plan(
                        node.node_id.as_str(),
                        facts.requested_model.as_str(),
                        gemini_transport_override,
                        gap_client.as_deref(),
                        &gap_config,
                    );
                    let can_fallback_to_crag = raw_fallback
                        && !self
                            .engine()
                            .is_node_crag_unavailable(node.node_key.as_str())
                        && !is_model_only_from_overlay(
                            &self.engine().config_snapshot(),
                            node.node_key.as_str(),
                        );
                    (ch, can_fallback_to_crag)
                } else {
                    (
                        resolve_target_channel(
                            node.node_type,
                            inbound_proto,
                            vm_rec.as_deref(),
                            ep_rec.as_deref(),
                        ),
                        false,
                    )
                };
            let mut target_channel = initial_target_channel;
            // If the selected target channel belongs to a platform not enabled in
            // `KIN_RUST_DATAPLANE_PLATFORMS` on the initial attempt, release lease and fall back to Node!
            if attempt_idx == 1 && !ctx.enabled_platforms.allows_target_channel(target_channel) {
                drop(active_lease);
                return Ok(UnifiedExecutionOutcome::FallbackToNode);
            }
            if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesCompact
                && target_channel != TargetChannel::GeminiCrag
            {
                drop(active_lease);
                let err = CanonicalStreamError {
                    code: CompactString::const_new("unsupported_endpoint"),
                    message: format!(
                        "{} is only supported for Gemini models routed to craggemini",
                        ctx.path
                    ),
                    status: 404,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                    inbound_proto,
                    &err,
                )));
            }

            distinct_nodes.insert(node.node_key.clone());
            *node_attempt_counts
                .entry(node.node_key.clone())
                .or_insert(0) += 1;
            if acquired.explain.affinity.why
                == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake)
            {
                queue_recovered = true;
            }

            let account_id = vm_rec
                .as_ref()
                .and_then(|v| v.account_id.clone())
                .unwrap_or_else(|| node.node_id.clone());
            let selection = AttemptDiagnostics {
                selection_reason: acquired
                    .explain
                    .affinity
                    .why
                    .as_ref()
                    .and_then(|w| serde_json::to_value(w).ok())
                    .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                    .unwrap_or_else(|| "rust-scheduler".to_owned()),
                selection_notes_json: selection_notes(&acquired, is_ephemeral_probe),
                ..Default::default()
            };
            let attempt_queue_wait_ms = Some(acquired.session_gate_wait_ms as i64);
            let attempt_scheduling_ms =
                Some((acquired.explain.decide_us.saturating_add(500) / 1000) as i64);
            let logged_vm_id = canonical_logged_vm_id(target_channel, node.node_id.as_str());
            let logged_usage_account_id = canonical_logged_usage_account_id(
                target_channel,
                node.node_id.as_str(),
                account_id.as_str(),
            );
            if let (Some(review), Some(vm)) = (&account_review, &vm_rec) {
                let result = tokio::time::timeout_at(
                    deadline.into(),
                    review.blocked(
                        &vm.vm_id,
                        node.node_type == NodeType::CodexVm,
                        vm.plan_tier.as_deref(),
                    ),
                )
                .await;
                if !matches!(result, Ok(None)) {
                    if let Some((guard, _)) = active_lease.take() {
                        guard.release_aborted(Some("account_review".into()));
                    }
                    let block = result.ok().flatten();
                    let err = match &block {
                        Some(b) => CanonicalStreamError {
                            code: b.code.clone(),
                            message: b.message.clone(),
                            status: b.status,
                            retryable: false,
                            is_context_length_exceeded: false,
                        },
                        None => CanonicalStreamError {
                            code: CompactString::const_new("gateway_timeout"),
                            message: "account review exceeded pre-commit deadline".to_owned(),
                            status: 504,
                            retryable: true,
                            is_context_length_exceeded: false,
                        },
                    };
                    let mut rendered = write_error_as(inbound_proto, &err);
                    if err.code == "refusal_guard" {
                        rendered = with_no_retry_header(rendered);
                    }
                    self.record_pre_dispatch_block_log(
                        &ctx,
                        &facts,
                        log_cfg,
                        effective_pre_session_id.as_deref(),
                        effective_device_id.as_deref(),
                        gemini_ban_session_id.as_deref(),
                        started_at,
                        inbound_body_json,
                        &err.code,
                        &err.message,
                        &rendered,
                        Some((
                            &logged_vm_id,
                            &account_id,
                            total_hops as i32,
                            block.as_ref(),
                        )),
                    );
                    return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                }
            }
            inflight_guard.update_phase(|m| {
                m.phase = if attempt_idx > 1 {
                    CompactString::const_new("retrying")
                } else {
                    CompactString::const_new("upstream")
                };
                m.vm_id = Some(CompactString::from(logged_vm_id.as_str()));
                m.account_id = Some(account_id.clone());
                m.vm_owner_user_id = self
                    .engine()
                    .resolve_vm_owner_user_id(Some(logged_vm_id.as_str()))
                    .map(CompactString::from)
                    .or_else(|| {
                        vm_rec
                            .as_ref()
                            .and_then(|v| v.owner_id.as_deref())
                            .filter(|id| {
                                !id.is_empty() && *id != gateway_store::PLATFORM_OWNER_SENTINEL
                            })
                            .map(CompactString::from)
                    });
                m.attempt_count = attempt_idx as u32;
            });
            // Keep scheduler lease + Redis `live:req:{id}` alive across long pre-TTFB waits
            // (up to 600s) and non-streaming upstream body reads; automatically aborts on drop
            // or before handing off to a streaming pump.
            let mut lease_heartbeat_guard = active_lease.as_ref().map(|(guard, _)| {
                ActiveLeaseHeartbeatGuard::spawn(
                    Arc::clone(self.engine()),
                    guard.lease_id().clone(),
                    inflight_guard.snapshot_meta(),
                )
            });
            let continuation_account_changed = target_channel == TargetChannel::GeminiCrag
                && direct_continuation_binding
                    .as_ref()
                    .is_some_and(|b| b.account_id != account_id);
            let sticky_switched = acquired
                .prior_node_key
                .as_ref()
                .is_some_and(|pk| pk != node.node_key)
                || acquired.stood_in
                || attempt_idx > 1
                || continuation_account_changed;
            let session_purified =
                sticky_switched || acquired.sticky_generation > 1 || acquired.reset_generation > 0;
            let stable_epoch_generation = resolve_stable_outbound_epoch_generation(
                acquired.sticky_generation,
                acquired.reset_generation,
            );
            let attempt_outbound_epoch = build_unified_outbound_epoch(
                acquired.stood_in,
                node.node_id.as_str(),
                account_id.as_str(),
                stable_epoch_generation,
            );

            let is_official_cc = facts.client_origin.is_verified_official_cc();
            let is_official_agy = facts.client_origin.is_agy_cli();
            let is_official_aux = matches!(
                facts.client_origin,
                ClientOrigin::OfficialClaudeCode {
                    tier: OfficialCcOriginTier::OfficialAuxiliary,
                    ..
                }
            );
            let (resolved_persona_preset, effective_official_passthrough, effective_fixed_official) =
                resolve_slot_prompt_flags(
                    target_channel,
                    is_official_cc,
                    is_official_aux,
                    is_official_agy,
                    official_cc_passthrough_enabled,
                    gemini_waf_cfg.official_passthrough,
                    vm_rec.as_ref().and_then(|v| v.persona_preset.as_deref()),
                    global_persona_preset.as_deref(),
                    gemini_waf_cfg.persona_preset.as_deref(),
                    &acquired.prompt_policy,
                );

            let virtual_cwd = vm_rec.as_ref().and_then(|v| v.virtual_cwd.clone());
            let slot_os_family = vm_rec.as_ref().and_then(|v| {
                v.slot_os_family
                    .clone()
                    .or_else(|| v.is_kvm.then_some(CompactString::const_new("linux")))
            });
            let effective_work_root = vm_rec.as_ref().and_then(|v| v.slot_work_root.clone());
            let api_model_override = if matches!(target_channel, TargetChannel::ApiDirect(_)) {
                ep_rec.as_ref().map(|ep| {
                    CompactString::from(
                        self.api_direct_client()
                            .select_upstream_model(ep, facts.requested_model.as_str()),
                    )
                })
            } else {
                None
            };
            let mut slot_ctx = SlotContext {
                channel: target_channel,
                slot_id: node.node_id.clone(),
                account_id: account_id.clone(),
                attempt: attempt_idx as u32,
                slot_switched: sticky_switched,
                session_purified,
                reset_generation: stable_epoch_generation,
                official_passthrough: if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ) {
                    false
                } else {
                    effective_official_passthrough
                },
                fixed_official: effective_fixed_official,
                redaction_enabled,
                slot_rewrite_required: vm_rec
                    .as_ref()
                    .is_some_and(|v| v.fingerprint_machine_id.is_some() || v.virtual_cwd.is_some()),
                needs_signature_strip: session_purified,
                needs_advisor_strip: false,
                sticky_rejected_betas: self.sticky_rejected_betas_for(account_id.as_str()),
                tool_id_seed: vm_rec
                    .as_ref()
                    .and_then(|v| v.fingerprint_machine_id.clone()),
                virtual_cwd,
                slot_os_family,
                effective_work_root,
                persona_preset: resolved_persona_preset,
                model_override: api_model_override.map(|s| s.to_string()).or_else(|| {
                    (target_channel == TargetChannel::CodexOAuth)
                        .then(|| codex_mapped_model.clone())
                        .flatten()
                }),
                previous_message_id: if !is_official_aux
                    && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
                    && !sticky_switched
                {
                    facts.session_key.as_deref().and_then(|sk| {
                        lookup_session_last_message_id(
                            sk,
                            account_id.as_str(),
                            node.node_id.as_str(),
                            attempt_outbound_epoch.as_str(),
                        )
                    })
                } else {
                    None
                },
            };

            // Step 2: Parse & normalize once into `Arc<NormalizedFlatRequest>` (+ C4 async image materialization).
            if shared_flat_opt.is_none() {
                let mut parsed = match parsed_inbound.parse_owned(&ctx.headers) {
                    Ok(r) => r,
                    Err(e) => {
                        return Ok(UnifiedExecutionOutcome::Immediate(
                            render_wire_error_response(inbound_proto, &e),
                        ));
                    }
                };
                self.previous_responses().expand_and_finalize(&mut parsed);
                if parsed.facts.has_remote_images && materialize_images_cfg {
                    let mat_rem = deadline.saturating_duration_since(Instant::now());
                    if mat_rem.is_zero() {
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard
                                .release_aborted(Some("pre_dispatch_deadline_exceeded".into()));
                        }
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("upstream_timeout"),
                            message: format!(
                                "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded before remote image materialization"
                            ),
                            status: 504,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                    let http_client = self
                        .api_direct_client()
                        .client_for_proxy_with_tls(None, self.config().tls_mode)?;
                    let mat_opts = RemoteImageMaterializeOptions {
                        fetch_timeout: crate::DEFAULT_REMOTE_IMAGE_TIMEOUT.min(mat_rem),
                        ..Default::default()
                    };
                    match tokio::time::timeout_at(
                        tokio::time::Instant::from_std(deadline),
                        materialize_remote_image_sources(&mut parsed, &http_client, &mat_opts),
                    )
                    .await
                    {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                hb.stop();
                            }
                            let hit_deadline = Instant::now() >= deadline || e.is_timeout();
                            if hit_deadline {
                                if let Some((guard, _)) = active_lease.take() {
                                    let _ = guard
                                        .release_aborted(Some("media_materialize_timeout".into()));
                                }
                                let err = CanonicalStreamError {
                                    code: CompactString::const_new("upstream_timeout"),
                                    message: format!(
                                        "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded during remote image materialization"
                                    ),
                                    status: 504,
                                    retryable: false,
                                    is_context_length_exceeded: false,
                                };
                                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                    inbound_proto,
                                    &err,
                                )));
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ =
                                    guard.release_aborted(Some("media_materialize_error".into()));
                            }
                            return Err(e);
                        }
                        Err(_) => {
                            if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                hb.stop();
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ =
                                    guard.release_aborted(Some("media_materialize_timeout".into()));
                            }
                            let err = CanonicalStreamError {
                                code: CompactString::const_new("upstream_timeout"),
                                message: format!(
                                    "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded during remote image materialization"
                                ),
                                status: 504,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                    }
                }
                shared_flat_opt = Some(Arc::new(parsed));
            }
            let shared_flat = Arc::clone(shared_flat_opt.as_ref().unwrap());

            // Inner same-slot loop supporting Codex `Unsatisfiable schema` -> `strict: false`
            // self-heal, Anthropic Sticky Rejected Betas 400 strip-and-retry, AND intra-endpoint
            // `ApiEndpoint` multi-subkey rotation on retryable errors!
            let mut codex_schema_retried = false;
            let mut codex_enc_retried = false;
            let mut codex_401_refreshed = false;
            let mut gemini_compact_trim_pass = 0u8;
            let mut auto_fallback_to_crag_used = false;
            let mut beta_strip_retries = 0u8;
            let mut thinking_sig_retried = false;
            let mut advisor_result_retried = false;
            let mut excluded_sub_keys: HashSet<String> = HashSet::new();
            let max_sub_key_retries = ep_rec
                .as_ref()
                .map_or(0, |ep| ep.api_key_entries.len().min(8));
            let mut sub_key_retries = 0usize;
            let is_home_node = home_node_key
                .as_ref()
                .is_some_and(|hk| *hk == node.node_key);
            let mut hop_in_slot = 0usize;
            loop {
                slot_ctx.channel = target_channel;
                total_hops += 1;
                hop_in_slot += 1;
                let hop_started_at = Instant::now();
                let hop_started_ms = self.engine().now_ms();
                if hop_in_slot > 1 {
                    inflight_guard.update_phase(|m| {
                        m.phase = CompactString::const_new("retrying");
                        m.attempt_count = total_hops as u32;
                    });
                }
                let mut diagnostics = selection.clone();
                let make_attempt_log = |diagnostics: &AttemptDiagnostics,
                                        upstream_status: Option<i32>,
                                        upstream_type: Option<String>,
                                        error_scope: &'static str,
                                        upstream_body: Option<String>|
                 -> UnifiedAttemptLogCtx<'_> {
                    UnifiedAttemptLogCtx {
                        log_sink: self.log_sink(),
                        log_enabled: !log_cfg.is_off(),
                        request_id: ctx.request_id.as_str(),
                        vm_id: node.node_id.as_str(),
                        account_id: account_id.as_str(),
                        model: facts.requested_model.as_str(),
                        diagnostics: diagnostics.clone(),
                        hop_started_ms,
                        now_ms: self.engine().now_ms(),
                        queue_wait_ms: attempt_queue_wait_ms,
                        scheduling_ms: attempt_scheduling_ms,
                        upstream_status,
                        upstream_type,
                        error_scope,
                        overload: None,
                        upstream_body,
                    }
                };
                slot_ctx.sticky_rejected_betas =
                    self.sticky_rejected_betas_for(account_id.as_str());
                slot_ctx.needs_signature_strip = session_purified || thinking_sig_retried;
                slot_ctx.needs_advisor_strip = advisor_result_retried;
                anthropic_sanitizer_cfg.preserve_thinking_signatures =
                    preserve_thinking_signatures && !thinking_sig_retried;
                let make_pre_dispatch_log_snap =
                    |upstream_status: Option<i32>| LastAttemptLogSnapshot {
                        upstream_error_message: None,
                        upstream_model: slot_ctx
                            .model_override
                            .clone()
                            .unwrap_or_else(|| facts.requested_model.clone()),
                        attempt_has_tools: !shared_flat.tools.is_empty(),
                        logged_vm_id: logged_vm_id.clone(),
                        account_id: slot_ctx.account_id.to_string(),
                        logged_usage_account_id: logged_usage_account_id.clone(),
                        via_str: target_channel_via(target_channel),
                        upstream_type: None,
                        upstream_status,
                        attempt_count: attempt_idx as i32,
                        outbound_session_id: session_id_for_log(
                            effective_pre_session_id.as_deref(),
                        ),
                        scheduler_session_id: session_id_for_log(
                            effective_pre_session_id.as_deref(),
                        ),
                        inbound_device_id: session_id_for_log(effective_device_id.as_deref()),
                        reasoning_effort: None,
                        outbound_capture: None,
                        error_details: None,
                        refusal: false,
                    };
                let chosen_sub_key = if matches!(target_channel, TargetChannel::ApiDirect(_)) {
                    if let Some(ref ep) = ep_rec {
                        let picked = self.api_direct_client().select_sub_key(
                            ep,
                            &excluded_sub_keys,
                            self.engine().now_ms(),
                        );
                        if picked.is_none() {
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical: CanonicalStreamError {
                                    code: CompactString::const_new(
                                        "api_endpoint_no_ready_sub_keys",
                                    ),
                                    message: format!(
                                        "api endpoint '{}' has no ready sub-keys",
                                        ep.id
                                    ),
                                    status: 503,
                                    retryable: true,
                                    is_context_length_exceeded: false,
                                },
                                error_class: ErrorClass::Server5xx,
                                retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                retry_same_account: false,
                                wording_only_ban: false,
                                upstream_reason: None,
                                action_url: None,
                                html_or_edge_403: false,
                                quota_exhausted_confirmed: None,
                                auth_dead: false,
                                auth_dead_reason: None,
                            };
                            let attempt_log =
                                make_attempt_log(&diagnostics, Some(503), None, "upstream", None);
                            match resolve_unified_pre_commit_failure(
                                &pending,
                                is_home_node,
                                pinned_node_key.is_some(),
                                allow_queue,
                                panel_diagnostics,
                                hop_started_at.elapsed().as_millis() as u64,
                                total_hops as u32,
                                total_hops,
                                max_attempts,
                                distinct_nodes.len(),
                                effective_node_cap,
                                started_at,
                                deadline,
                                &eff_cfg,
                                &mut home_same_account_retries,
                                &mut active_lease,
                                attempt_exit_id.clone(),
                                inbound_proto,
                                Some(&attempt_log),
                            )
                            .await
                            {
                                UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                UnifiedAttemptFailureAction::SwitchToNextNode => {
                                    last_attempt_log_snap =
                                        Some(make_pre_dispatch_log_snap(Some(503)));
                                    last_attempt_failure = Some(pending);
                                    break;
                                }
                                UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        make_pre_dispatch_log_snap(Some(503)),
                                    );
                                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                }
                            }
                        }
                        picked
                    } else {
                        None
                    }
                } else {
                    None
                };

                // Step 3: Fresh Copy-on-Write `AttemptDraft` + Pool Prompt Policy +
                // `#3106` `SanitizerPrefixCache` + Platform Pre-Sanitizer + Fail-Closed Redactor.
                let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_flat));
                if let Some(ref ep) = ep_rec {
                    if !ep.model_map.is_empty() {
                        draft.passthrough_mut().extra_fields.insert(
                            "model_map".to_owned(),
                            serde_json::to_value(&ep.model_map).unwrap_or(Value::Null),
                        );
                    }
                }
                {
                    let extra = &mut draft.passthrough_mut().extra_fields;
                    extra.insert(
                        "request_id".to_owned(),
                        Value::String(ctx.request_id.to_string()),
                    );
                    extra.insert(
                        "pool_id".to_owned(),
                        Value::String(origin_pool_id.to_string()),
                    );
                    if !ctx.api_key.id.is_empty() {
                        extra.insert(
                            "api_key_id".to_owned(),
                            Value::String(ctx.api_key.id.to_string()),
                        );
                    }
                    if let Some(ref oscope) = gemini_owner_scope_str {
                        extra.insert("owner_scope".to_owned(), Value::String(oscope.clone()));
                    }
                    if let Some(ref sched_sid) = effective_pre_session_id {
                        if !sched_sid.is_empty() {
                            extra.insert(
                                "scheduler_session_id".to_owned(),
                                Value::String(sched_sid.to_string()),
                            );
                        }
                    }
                    if is_ephemeral_probe {
                        extra.insert("is_ephemeral_probe".to_owned(), Value::Bool(true));
                    } else {
                        extra.remove("is_ephemeral_probe");
                    }
                    populate_acp_extra_fields(&routing_snap.raw, target_channel, None, extra);
                }

                let is_api_non_anthropic = matches!(
                    target_channel,
                    TargetChannel::ApiDirect(
                        WireProtocol::OpenAiChat
                            | WireProtocol::OpenAiResponses
                            | WireProtocol::Gemini
                    )
                );
                if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag
                        | TargetChannel::CcNativeShm
                        | TargetChannel::GeminiCrag
                        | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                ) {
                    apply_pool_prompt_policy_to_draft(
                        &mut draft,
                        &acquired.prompt_policy,
                        is_official_aux,
                        is_api_non_anthropic,
                    );
                }

                let is_responses_compact_route =
                    ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesCompact;
                let body_is_compact = if target_channel == TargetChannel::GeminiCrag {
                    is_compact_flat_request(&shared_flat.directives, &shared_flat.items)
                } else {
                    false
                };
                let is_gemini_compact = target_channel == TargetChannel::GeminiCrag
                    && (is_responses_compact_route
                        || has_compact_header(&ctx.headers)
                        || body_is_compact);
                if is_gemini_compact {
                    let extra = &mut draft.passthrough_mut().extra_fields;
                    extra.insert("is_compact".to_owned(), Value::Bool(true));
                    extra.insert(
                        "is_responses_compact_route".to_owned(),
                        Value::Bool(is_responses_compact_route),
                    );
                    extra.insert("body_is_compact".to_owned(), Value::Bool(body_is_compact));
                    if gemini_compact_trim_pass > 0 {
                        extra.insert(
                            "request_id".to_owned(),
                            Value::String(format!(
                                "{}-compact-gw{}",
                                ctx.request_id, gemini_compact_trim_pass
                            )),
                        );
                        trim_compact_flat_draft(&mut draft, gemini_compact_trim_pass);
                    }
                }

                // Resolve account-scoped CRAGGemini tool-continuation binding and pin exact `conversation_id`.
                // Never bind to a prior continuation on an active account switch (`sticky_switched`).
                let attempt_continuation_binding = if target_channel == TargetChannel::GeminiCrag
                    && !is_gemini_compact
                    && !sticky_switched
                {
                    direct_continuation_binding
                        .as_ref()
                        .filter(|b| b.account_id == slot_ctx.account_id)
                        .cloned()
                        .or_else(|| {
                            if !has_trailing_tool_results {
                                return None;
                            }
                            let seed = facts
                                .session_key
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    effective_pre_session_id
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                })?;
                            let scoped_conv_id = derive_scoped_gemini_conversation_id_with_reset(
                                gemini_owner_scope_str.as_deref(),
                                Some(origin_pool_id.as_str()),
                                (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                                slot_ctx.account_id.as_str(),
                                seed,
                                slot_ctx.reset_generation,
                            );
                            self.gemini_tool_continuations()
                                .resolve_by_conv_id(&scoped_conv_id)
                                .filter(|b| b.account_id == slot_ctx.account_id)
                        })
                } else {
                    None
                };
                if let Some(ref binding) = attempt_continuation_binding {
                    let extra = &mut draft.passthrough_mut().extra_fields;
                    extra.insert(
                        "gemini_continuation_conversation_id".to_owned(),
                        Value::String(binding.conversation_id.clone()),
                    );
                    extra.remove("is_ephemeral_probe");
                } else if target_channel == TargetChannel::GeminiCrag {
                    draft
                        .passthrough_mut()
                        .extra_fields
                        .remove("gemini_continuation_conversation_id");
                }

                let prefix_session_seed = if is_gemini_compact {
                    None
                } else {
                    facts
                        .session_key
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(effective_pre_session_id.as_deref())
                };
                let freeze_session_key = (target_channel == TargetChannel::GeminiCrag
                    && !is_ephemeral_probe)
                    .then(|| {
                        prefix_session_seed.map(|seed| {
                            format!(
                                "{}:{}:{}:{}",
                                ctx.api_key.id,
                                origin_pool_id,
                                slot_ctx.reset_generation,
                                seed.trim()
                            )
                        })
                    })
                    .flatten();
                let freeze_conv_id = (target_channel == TargetChannel::GeminiCrag
                    && !is_ephemeral_probe)
                    .then(|| {
                        attempt_continuation_binding
                            .as_ref()
                            .map(|b| b.conversation_id.clone())
                    })
                    .flatten();
                // ACP decision this attempt runs under, mirrored onto the upstream
                // `conversation_id` with the frozen preset.
                let mut session_acp: Option<GeminiSessionAcp> = None;
                if target_channel == TargetChannel::GeminiCrag && !is_ephemeral_probe {
                    let freeze_conv_id = freeze_conv_id.as_deref();
                    if freeze_session_key.is_some() || freeze_conv_id.is_some() {
                        let frozen = self.gemini_session_presets().resolve_or_freeze(
                            freeze_session_key.as_deref(),
                            freeze_conv_id,
                            slot_ctx.persona_preset.as_deref(),
                        );
                        slot_ctx.persona_preset = Some(frozen);
                    }
                }
                // Automatic ACP capability negotiation for zero-mode attempts: ask the target
                // CRAGGemini worker (`/infer-target` capabilities or TTL-cached worker
                // `/internal/health`) BEFORE the WAF classifies `custom_agent_profile` and the
                // builder emits the envelope. Explicit `routing.json` flags keep precedence.
                if target_channel == TargetChannel::GeminiCrag
                    && gemini_attempt_is_zero_mode(&slot_ctx, &draft, &gemini_waf_cfg)
                {
                    let caps_path = if slot_ctx.account_id.is_empty() {
                        "/internal/v1/messages".to_owned()
                    } else {
                        format!("/internal/v1/accounts/{}/messages", slot_ctx.account_id)
                    };
                    let session_keyed = freeze_session_key.is_some() || freeze_conv_id.is_some();
                    let presets = self.gemini_session_presets();
                    // Per-session freeze: a session keeps the ACP decision of its first zero-mode
                    // turn on this account; only unfrozen (new) sessions negotiate with the worker.
                    let frozen = session_keyed
                        .then(|| {
                            presets.frozen_acp(
                                freeze_session_key.as_deref(),
                                freeze_conv_id.as_deref(),
                                slot_ctx.account_id.as_str(),
                            )
                        })
                        .flatten();
                    let worker_caps = match frozen {
                        Some(caps) => caps,
                        None => {
                            let live = self
                                .gemini_client()
                                .resolve_target_capabilities(
                                    vm_rec.as_deref(),
                                    &caps_path,
                                    facts.requested_model.as_str(),
                                )
                                .await;
                            if session_keyed {
                                presets.freeze_acp(
                                    freeze_session_key.as_deref(),
                                    freeze_conv_id.as_deref(),
                                    slot_ctx.account_id.as_str(),
                                    live,
                                )
                            } else {
                                live
                            }
                        }
                    };
                    session_acp = Some(GeminiSessionAcp {
                        account_id: slot_ctx.account_id.clone(),
                        caps: worker_caps,
                    });
                    if worker_caps.is_some() {
                        populate_acp_extra_fields(
                            &routing_snap.raw,
                            target_channel,
                            worker_caps,
                            &mut draft.passthrough_mut().extra_fields,
                        );
                    }
                }
                if target_channel == TargetChannel::GeminiCrag
                    && !turn_binding.is_some_and(|entry| entry.api_key)
                    && !gemini_waf_cfg.waf_enabled
                {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("gemini_waf_required".into()));
                    }
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &CanonicalStreamError {
                            code: "gemini_waf_required".into(),
                            message: "Gemini WAF is required".to_owned(),
                            status: 503,
                            retryable: false,
                            is_context_length_exceeded: false,
                        },
                    )));
                }
                let mut pending_sanitizer_commit = match run_sanitizer_with_prefix_cache(
                    self.sanitizer_prefix_cache(),
                    target_channel,
                    &mut draft,
                    &slot_ctx,
                    &anthropic_sanitizer_cfg,
                    &gemini_waf_cfg,
                    ctx.api_key.id.as_str(),
                    prefix_session_seed,
                    self.engine().now_ms(),
                ) {
                    Ok(pending) => pending,
                    Err(san_err) => {
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard.release_aborted(Some("sanitize_rejected".into()));
                        }
                        let err = CanonicalStreamError {
                            code: CompactString::const_new("sanitize_rejected"),
                            message: san_err.to_string(),
                            status: 400,
                            retryable: false,
                            is_context_length_exceeded: false,
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                };

                // Universal Fail-Closed Native Redactor
                if let Err(red_err) = native_redactor.sanitize(&mut draft, &slot_ctx) {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("redaction_failed_closed".into()));
                    }
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("redaction_failed_closed"),
                        message: red_err.to_string(),
                        status: 503,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }

                // Restore exact upstream CRAGGemini tool `call_id`s when a client (e.g. New API
                // Go / Google GenAI SDK) strips `functionCall.id` & `functionResponse.id` on
                // continuation turns, running after `gemini_waf` so restored IDs are not remapped.
                let mut attempt_continuation_call_ids = continuation_call_ids.clone();
                if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                    if let Some(ref binding) = attempt_continuation_binding {
                        let restored = restore_gemini_idless_continuation_call_ids(
                            &mut draft,
                            binding,
                            &continuation_call_ids,
                            trailing_tool_result_count,
                        );
                        for id in restored {
                            if !attempt_continuation_call_ids.contains(&id) {
                                attempt_continuation_call_ids.push(id);
                            }
                        }
                    }
                }

                // Step 3b: Resolve & pin per-conversation Anthropic prompt cache TTL once per request
                // (`x-kin-cache-ttl` -> body explicit TTL -> `routing.compatibility.cache_ttl` -> `1h`,
                // pinned via `ConversationCacheTtlPin` on sticky/session key so conversations never thrash).
                let resolved_cache_ttl = if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag
                        | TargetChannel::CcNativeShm
                        | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                ) {
                    Some(*pinned_anthropic_cache_ttl.get_or_insert_with(|| {
                        let ttl_pin_key = effective_pre_session_id
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| facts.session_key.as_deref().filter(|s| !s.is_empty()))
                            .unwrap_or("");
                        let inbound_body_for_ttl = if inbound_proto == WireProtocol::Anthropic {
                            get_raw_body_json()
                        } else {
                            None
                        };
                        self.resolve_and_pin_cache_ttl(
                            &ctx.headers,
                            inbound_body_for_ttl.as_deref(),
                            &routing_snap.raw,
                            ttl_pin_key,
                        )
                    }))
                } else {
                    None
                };

                // Step 4: Strongly-typed PlatformBuilder::fill & Upstream Dispatch.
                let dispatched = match tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    self.dispatch_built_attempt_with_sub_key(
                        &mut diagnostics.hop_request_id,
                        &ctx,
                        &parsed_inbound,
                        &draft,
                        &slot_ctx,
                        vm_rec.as_deref(),
                        ep_rec.as_deref(),
                        chosen_sub_key.as_ref(),
                        &eff_cfg,
                        &routing_snap.raw,
                        effective_pre_session_id.as_deref(),
                        acquired.stood_in,
                        stable_epoch_generation,
                        log_cfg.capture_outbound,
                        resolved_cache_ttl,
                        &acquired.prompt_policy,
                        turn_binding,
                        turn_session.as_deref(),
                        Some(deadline),
                    ),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(UpstreamStreamError::new(
                        crate::error::UpstreamTransportKind::Timeout,
                        format!(
                            "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded during dispatch"
                        ),
                    )
                    .into()),
                };

                let (up_status, up_headers, mut up_stream, mut decoder, attempt_meta) =
                    match dispatched {
                        Ok(tuple) => tuple,
                        Err(GatewayError::Proto(proto_err)) => {
                            // Client 4xx request/payload contract error (e.g. >190KB ACP prompt or
                            // unrepresentable field): release lease WITHOUT cooling down healthy slot!
                            if let Some((guard, _)) = active_lease.take() {
                                let _ =
                                    guard.release_aborted(Some("client_invalid_request".into()));
                            }
                            let msg = proto_err.to_string();
                            let err = CanonicalStreamError {
                                is_context_length_exceeded: is_context_length_exceeded_message(
                                    &msg,
                                ),
                                code: CompactString::const_new("invalid_request_error"),
                                message: msg,
                                status: 400,
                                retryable: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                        Err(GatewayError::Blocked {
                            http_status,
                            code,
                            message,
                        }) => {
                            if let Some((error_class, hard_exclude_this_node)) =
                                classify_retryable_gemini_turn_blocked(
                                    target_channel,
                                    http_status,
                                    code.as_str(),
                                )
                            {
                                let pending = PendingAttemptFailure {
                                    scheduler_signature: None,
                                    canonical: CanonicalStreamError {
                                        code: code.clone(),
                                        message: message.clone(),
                                        status: http_status,
                                        retryable: true,
                                        is_context_length_exceeded: false,
                                    },
                                    error_class,
                                    retry_after_sec: None,
                                    quota_headers: None,
                                    cooldown_scope: None,
                                    retry_same_account: false,
                                    wording_only_ban: false,
                                    upstream_reason: None,
                                    action_url: None,
                                    html_or_edge_403: false,
                                    quota_exhausted_confirmed: None,
                                    auth_dead: false,
                                    auth_dead_reason: None,
                                };
                                let attempt_log = make_attempt_log(
                                    &diagnostics,
                                    Some(http_status as i32),
                                    None,
                                    "upstream",
                                    None,
                                );
                                match resolve_unified_pre_commit_failure(
                                    &pending,
                                    is_home_node,
                                    pinned_node_key.is_some(),
                                    allow_queue,
                                    panel_diagnostics,
                                    hop_started_at.elapsed().as_millis() as u64,
                                    total_hops as u32,
                                    total_hops,
                                    max_attempts,
                                    distinct_nodes.len(),
                                    effective_node_cap,
                                    started_at,
                                    deadline,
                                    &eff_cfg,
                                    &mut home_same_account_retries,
                                    &mut active_lease,
                                    attempt_exit_id.clone(),
                                    inbound_proto,
                                    Some(&attempt_log),
                                )
                                .await
                                {
                                    UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                    UnifiedAttemptFailureAction::SwitchToNextNode => {
                                        if hard_exclude_this_node
                                            && !hard_exclude_nodes.contains(&node.node_key)
                                        {
                                            hard_exclude_nodes.push(node.node_key.clone());
                                        }
                                        last_attempt_log_snap = Some(make_pre_dispatch_log_snap(
                                            Some(http_status as i32),
                                        ));
                                        last_attempt_failure = Some(pending);
                                        break;
                                    }
                                    UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                        if !is_gemini_compact {
                                            clear_gemini_continuation_ids(
                                                self.gemini_tool_continuations(),
                                                None,
                                                attempt_continuation_binding
                                                    .as_ref()
                                                    .map(|b| b.conversation_id.as_str()),
                                                &attempt_continuation_call_ids,
                                            );
                                        }
                                        self.record_terminal_attempt_failure(
                                            &ctx,
                                            &parsed_inbound,
                                            &facts,
                                            log_cfg,
                                            started_at,
                                            &pending,
                                            &resp,
                                            make_pre_dispatch_log_snap(Some(http_status as i32)),
                                        );
                                        return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                    }
                                }
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.release_aborted(Some("blocked".into()));
                            }
                            let err = CanonicalStreamError {
                                code: code.clone(),
                                message: message.clone(),
                                status: http_status,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            let rendered_err = write_error_as(inbound_proto, &err);
                            if !log_cfg.is_off() {
                                let now_ms = self.engine().now_ms();
                                let via_str = target_channel_via(target_channel);
                                let user_agent = ctx
                                    .headers
                                    .get(http::header::USER_AGENT)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                let inbound_val = get_raw_body_json();
                                let reasoning_effort = inbound_val
                                    .as_deref()
                                    .and_then(reasoning_effort_of_inbound)
                                    .map(str::to_owned);
                                let blocked_row = UsageLogRow {
                                    id: uuid::Uuid::new_v4().to_string(),
                                    request_id: ctx.request_id.to_string(),
                                    created_at: crate::error::format_utc_rfc3339_ms(now_ms),
                                    log_mode: Some(log_cfg.as_str().to_owned()),
                                    method: Some(ctx.method.clone()),
                                    path: Some(ctx.path.clone()),
                                    protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
                                    model: (!facts.requested_model.is_empty())
                                        .then(|| facts.requested_model.clone()),
                                    requested_model: (!facts.requested_model.is_empty())
                                        .then(|| facts.requested_model.clone()),
                                    stream: Some(i32::from(facts.stream)),
                                    has_tools: Some(i32::from(!shared_flat.tools.is_empty())),
                                    status: Some(http_status as i32),
                                    duration_ms: Some(started_at.elapsed().as_millis() as i64),
                                    api_key_kind: Some(
                                        api_key_kind_for_log(&ctx.api_key).to_owned(),
                                    ),
                                    api_key_id: Some(ctx.api_key.id.to_string()),
                                    user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
                                    vm_owner_user_id: self
                                        .engine()
                                        .resolve_vm_owner_user_id(Some(node.node_id.as_str())),
                                    group_id: group_id_for_log(&ctx.api_key),
                                    rate_multiplier: Some(ctx.api_key.rate_multiplier),
                                    vm_id: Some(logged_vm_id.clone()),
                                    account_id: Some(slot_ctx.account_id.to_string()),
                                    final_account_id: Some(slot_ctx.account_id.to_string()),
                                    usage_account_id: Some(logged_usage_account_id.clone()),
                                    attempt_count: Some(attempt_idx as i32),
                                    via: Some(via_str.to_owned()),
                                    upstream_type: None,
                                    final_state: Some("blocked".to_owned()),
                                    error_code: Some(code.to_string()),
                                    error_message: Some(message),
                                    session_id: session_id_for_log(facts.session_key.as_deref()),
                                    scheduler_session_id: session_id_for_log(
                                        effective_pre_session_id.as_deref(),
                                    ),
                                    reasoning_effort,
                                    inbound_device_id: session_id_for_log(
                                        effective_device_id.as_deref(),
                                    ),
                                    ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
                                    user_agent,
                                    ..UsageLogRow::default()
                                };
                                if log_cfg.is_debug() {
                                    let resp_cap = DebugResponseCapture::from_bytes(
                                        rendered_err.status.as_u16(),
                                        &rendered_err.headers,
                                        &rendered_err.body,
                                        log_cfg.max_debug_body_chars,
                                    );
                                    self.log_sink().enqueue_debug(build_request_debug_row(
                                        &blocked_row,
                                        DebugRecordInput {
                                            log_cfg,
                                            inbound_headers: &ctx.headers,
                                            inbound_body: inbound_val.as_deref(),
                                            outbound: None,
                                            response: Some(resp_cap),
                                            hop_meta: None,
                                        },
                                    ));
                                }
                                if let Some(obs) = self.observability() {
                                    emit_sideband_observability(
                                        obs,
                                        &blocked_row,
                                        now_ms,
                                        inbound_val.as_deref(),
                                    );
                                }
                                self.log_sink().enqueue_attempt(RequestAttemptRow {
                                    request_id: ctx.request_id.to_string(),
                                    attempt_no: total_hops as i32,
                                    vm_id: Some(node.node_id.to_string()),
                                    account_id: Some(slot_ctx.account_id.to_string()),
                                    model: Some(facts.requested_model.clone()),
                                    started_at: Some(crate::error::format_utc_rfc3339_ms(
                                        hop_started_ms,
                                    )),
                                    completed_at: Some(crate::error::format_utc_rfc3339_ms(now_ms)),
                                    upstream_status: Some(rendered_err.status.as_u16() as i32),
                                    error_scope: Some("request".to_owned()),
                                    action: Some("stop".to_owned()),
                                    downstream_committed: Some(0),
                                    terminal_state: Some("blocked".to_owned()),
                                    latency_ms: Some(hop_started_at.elapsed().as_millis() as i64),
                                    queue_wait_ms: attempt_queue_wait_ms,
                                    scheduling_ms: attempt_scheduling_ms,
                                    error_code: Some(code.to_string()),
                                    upstream_type: Some(code.to_string()),
                                    error_details_json: Some(diagnostics.failure_details(
                                        rendered_err.status.as_u16(),
                                        code.as_str(),
                                        None,
                                    )),
                                    ..diagnostics.row()
                                });
                                self.log_sink().enqueue_usage(blocked_row);
                            }
                            return Ok(UnifiedExecutionOutcome::Immediate(rendered_err));
                        }
                        Err(e) => {
                            let before_deadline = Instant::now() < deadline;
                            if before_deadline
                                && target_channel == TargetChannel::GoogleAiPlan
                                && allow_fallback_to_crag
                                && !auto_fallback_to_crag_used
                            {
                                tracing::warn!(
                                    request_id = %ctx.request_id,
                                    env_id = %node.node_id,
                                    error = %e,
                                    "google_ai_plan dispatch failed; auto-falling back to craggemini on same account"
                                );
                                auto_fallback_to_crag_used = true;
                                target_channel = TargetChannel::GeminiCrag;
                                continue;
                            }
                            if before_deadline
                                && matches!(target_channel, TargetChannel::ApiDirect(_))
                            {
                                if let (Some(ep), Some(kid)) = (
                                    ep_rec.as_ref(),
                                    chosen_sub_key.as_ref().and_then(|k| k.key_id.as_ref()),
                                ) {
                                    excluded_sub_keys.insert(kid.clone());
                                    if sub_key_retries < max_sub_key_retries
                                        && self.api_direct_client().has_ready_sub_key(
                                            ep,
                                            &excluded_sub_keys,
                                            self.engine().now_ms(),
                                        )
                                    {
                                        sub_key_retries += 1;
                                        continue;
                                    }
                                }
                            }
                            let err_msg = e.to_string();
                            let err_lower = err_msg.to_ascii_lowercase();
                            let (code, error_class) = if err_lower.contains("runtime_queue_full")
                                || err_lower.contains("slot_busy")
                                || err_lower.contains("runtime_queue_timeout")
                            {
                                (
                                    CompactString::const_new("runtime_queue_full"),
                                    ErrorClass::KernelBusy,
                                )
                            } else if err_lower.contains("timed out")
                                || err_lower.contains("timeout")
                            {
                                (
                                    CompactString::const_new("upstream_timeout"),
                                    ErrorClass::Timeout,
                                )
                            } else {
                                (
                                    CompactString::const_new("upstream_transport_error"),
                                    ErrorClass::Transport,
                                )
                            };
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical: CanonicalStreamError {
                                    code,
                                    message: err_msg,
                                    status: 502,
                                    retryable: true,
                                    is_context_length_exceeded: false,
                                },
                                error_class,
                                retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                retry_same_account: true,
                                wording_only_ban: false,
                                upstream_reason: None,
                                action_url: None,
                                html_or_edge_403: false,
                                quota_exhausted_confirmed: None,
                                auth_dead: false,
                                auth_dead_reason: None,
                            };
                            let attempt_log =
                                make_attempt_log(&diagnostics, None, None, "transport", None);
                            match resolve_unified_pre_commit_failure(
                                &pending,
                                is_home_node,
                                pinned_node_key.is_some(),
                                allow_queue,
                                panel_diagnostics,
                                hop_started_at.elapsed().as_millis() as u64,
                                total_hops as u32,
                                total_hops,
                                max_attempts,
                                distinct_nodes.len(),
                                effective_node_cap,
                                started_at,
                                deadline,
                                &eff_cfg,
                                &mut home_same_account_retries,
                                &mut active_lease,
                                attempt_exit_id.clone(),
                                inbound_proto,
                                Some(&attempt_log),
                            )
                            .await
                            {
                                UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                UnifiedAttemptFailureAction::SwitchToNextNode => {
                                    last_attempt_log_snap = Some(make_pre_dispatch_log_snap(None));
                                    last_attempt_failure = Some(pending);
                                    break;
                                }
                                UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                    if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                        hb.stop();
                                    }
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                    {
                                        clear_gemini_continuation_ids(
                                            self.gemini_tool_continuations(),
                                            None,
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.as_str()),
                                            &attempt_continuation_call_ids,
                                        );
                                    }
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        make_pre_dispatch_log_snap(None),
                                    );
                                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                }
                            }
                        }
                    };
                let pending_read = quota_turn
                    .as_ref()
                    .filter(|_| {
                        node.node_type == NodeType::ClaudeVm
                            && acquired.resolved_pool_id == origin_pool_id
                            && !is_official_aux
                            && vm_rec
                                .as_ref()
                                .and_then(|v| v.account_id.as_ref())
                                .is_some_and(|id| !id.is_empty() && id == slot_ctx.account_id)
                    })
                    .map(|turn| {
                        turn.dispatch(
                            &self.quota_reads,
                            &node.node_key,
                            &slot_ctx.account_id,
                            hop_started_ms,
                        )
                    });
                let cc_identity = caller_identity.as_ref().filter(|_| {
                    matches!(
                        target_channel,
                        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                    )
                });
                if let (Some(identity), AnyUpstreamDecoder::Anthropic(dec)) =
                    (cc_identity, &mut decoder)
                {
                    dec.set_cc_identity(Arc::clone(identity));
                }
                let upstream_model = attempt_meta.upstream_model;
                let attempt_outbound_session_id = attempt_meta.outbound_session_id;
                diagnostics.observe_headers(&up_headers);
                let attempt_reasoning_effort = attempt_meta.actual_reasoning_effort;
                let attempt_has_tools = attempt_meta.has_tools;
                let attempt_outbound_capture = attempt_meta.outbound_capture;
                let attempt_persona_hide = attempt_meta.persona_hide;
                let attempt_persona_mask = attempt_meta.persona_mask;
                macro_rules! gemini_429_stop_loss_ctx {
                    ($outbound_cap:expr) => {
                        Gemini429StopLossLogCtx {
                            inbound: &parsed_inbound,
                            facts: &facts,
                            log_cfg,
                            started_at,
                            target_channel,
                            vm_id: node.node_id.as_str(),
                            logged_vm_id: logged_vm_id.as_str(),
                            account_id: slot_ctx.account_id.as_str(),
                            logged_usage_account_id: logged_usage_account_id.as_str(),
                            upstream_model: upstream_model.as_str(),
                            attempt_idx,
                            total_hops,
                            hop_started_ms,
                            hop_started_at,
                            queue_wait_ms: attempt_queue_wait_ms,
                            scheduling_ms: attempt_scheduling_ms,
                            diagnostics: &diagnostics,
                            has_tools: attempt_has_tools,
                            reasoning_effort: attempt_reasoning_effort.as_deref(),
                            outbound_session_id: attempt_outbound_session_id.as_deref(),
                            scheduler_session_id: effective_pre_session_id.as_deref(),
                            outbound_capture: $outbound_cap,
                        }
                    };
                }
                let err_outbound_capture = attempt_outbound_capture.clone();
                let make_post_dispatch_log_snap =
                    |upstream_status: Option<i32>, upstream_type: Option<String>, refusal: bool| {
                        LastAttemptLogSnapshot {
                            upstream_error_message: None,
                            upstream_model: upstream_model.clone(),
                            attempt_has_tools,
                            logged_vm_id: logged_vm_id.clone(),
                            account_id: slot_ctx.account_id.to_string(),
                            logged_usage_account_id: logged_usage_account_id.clone(),
                            via_str: target_channel_via(target_channel),
                            upstream_type,
                            upstream_status,
                            attempt_count: attempt_idx as i32,
                            outbound_session_id: session_id_for_log(
                                attempt_outbound_session_id.as_deref(),
                            ),
                            scheduler_session_id: session_id_for_log(
                                effective_pre_session_id.as_deref(),
                            ),
                            inbound_device_id: session_id_for_log(effective_device_id.as_deref()),
                            reasoning_effort: attempt_reasoning_effort.clone(),
                            outbound_capture: err_outbound_capture.clone(),
                            error_details: None,
                            refusal,
                        }
                    };

                inflight_guard.update_phase(|m| {
                    m.outbound_session_id = attempt_outbound_session_id
                        .as_deref()
                        .map(CompactString::from);
                    m.has_tools = Some(attempt_has_tools);
                });
                cancel_state.dispatched = true;
                cancel_state.logged_vm_id = Some(logged_vm_id.clone());
                cancel_state.account_id = Some(slot_ctx.account_id.to_string());
                cancel_state.logged_usage_account_id = Some(logged_usage_account_id.clone());
                cancel_state.upstream_model = Some(upstream_model.clone());
                cancel_state.via_str = Some(target_channel_via(target_channel));
                cancel_state.attempt_count = attempt_idx as i32;
                cancel_state.attempt_has_tools = attempt_has_tools;
                cancel_state.outbound_session_id =
                    session_id_for_log(attempt_outbound_session_id.as_deref());
                cancel_state.scheduler_session_id =
                    session_id_for_log(effective_pre_session_id.as_deref());
                cancel_state.inbound_device_id = session_id_for_log(effective_device_id.as_deref());
                cancel_state.reasoning_effort = attempt_reasoning_effort.clone();

                let codex_receipt = CodexReceipt::new(
                    &routing_snap.raw,
                    target_channel,
                    &up_headers,
                    up_status,
                    vm_rec.as_deref(),
                    &ctx.api_key,
                    panel_diagnostics,
                );

                // Handle non-2xx upstream HTTP status.
                if !up_status.is_success() {
                    let tokio_deadline = tokio::time::Instant::from_std(deadline);
                    let err_bytes = match tokio::time::timeout_at(
                        tokio_deadline,
                        up_stream.collect_bounded(MAX_ERROR_SNIPPET_BYTES),
                    )
                    .await
                    {
                        Ok(res) => res.unwrap_or_default(),
                        Err(_) => {
                            let msg = format!(
                                "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded while reading error body (status {})",
                                up_status.as_u16()
                            );
                            let canonical = CanonicalStreamError {
                                code: CompactString::const_new("upstream_timeout"),
                                message: msg,
                                status: 504,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            let mut pending = PendingAttemptFailure::from_canonical(
                                canonical,
                                to_scheduler_quota_headers(&up_headers),
                                false,
                            );
                            pending.error_class = ErrorClass::Timeout;
                            pending.upstream_reason =
                                Some(CompactString::const_new("upstream_timeout"));
                            if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                hb.stop();
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: 504,
                                        error_class: ErrorClass::Timeout,
                                        error_signature: Some("upstream_timeout".to_owned()),
                                        error_message: Some(pending.canonical.message.clone()),
                                        quota_headers: pending.quota_headers.clone(),
                                        exit_id: attempt_exit_id.clone(),
                                        ..FailureReport::default()
                                    },
                                    None,
                                );
                            }
                            let resp = write_error_as(inbound_proto, &pending.canonical);
                            self.record_terminal_attempt_failure(
                                &ctx,
                                &parsed_inbound,
                                &facts,
                                log_cfg,
                                started_at,
                                &pending,
                                &resp,
                                make_post_dispatch_log_snap(
                                    Some(up_status.as_u16() as i32),
                                    Some("upstream_timeout".to_owned()),
                                    false,
                                ),
                            );
                            return Ok(UnifiedExecutionOutcome::Immediate(resp));
                        }
                    };
                    let mut cc_error = None;
                    if let Ok(body) = serde_json::from_slice::<Value>(&err_bytes) {
                        diagnostics.observe_body(&body);
                        if let Some(identity) = cc_identity {
                            let root = body.as_object().and_then(|obj| identity.project(obj));
                            let nested = body
                                .get("error")
                                .and_then(Value::as_object)
                                .and_then(|obj| identity.project(obj));
                            if root.is_some() || nested.is_some() {
                                cc_error = Some((root, nested));
                            }
                        }
                    }
                    let err_text = String::from_utf8_lossy(&err_bytes).into_owned();
                    let _ = apply_upstream_response_telemetry(
                        self.engine(),
                        node.node_key.clone(),
                        up_status,
                        &up_headers,
                        Some(&err_text),
                    );
                    if target_channel == TargetChannel::CodexOAuth {
                        self.record_codex_runtime_response(
                            node.node_id.as_str(),
                            up_status,
                            &up_headers,
                            Some(&err_text),
                        );
                    }
                    if matches!(
                        target_channel,
                        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                    ) {
                        self.record_anthropic_quota_response(
                            node.node_key.as_str(),
                            node.node_id.as_str(),
                            up_status,
                            &up_headers,
                            hop_started_ms,
                        );
                    }

                    // ABI 1 (`per-slot`) Codex 401 `token_expired` in-request OAuth refresh + single same-slot replay (`P0-15`).
                    // ABI 2 shared kernel targets are strictly excluded (shared kernel is the sole credential writer).
                    let mut codex_refresh_grant_dead_reason: Option<CompactString> = None;
                    if target_channel == TargetChannel::CodexOAuth
                        && !codex_401_refreshed
                        && is_codex_token_expired_401(up_status, Some(&err_text))
                        && Instant::now() < deadline
                    {
                        if let Some(vm) = vm_rec.as_deref() {
                            if !self.codex_client().is_shared_target(vm) {
                                codex_401_refreshed = true;
                                match tokio::time::timeout_at(
                                    tokio::time::Instant::from_std(deadline),
                                    self.refresh_codex_per_slot_if_eligible(vm),
                                )
                                .await
                                {
                                    Ok(CodexAccessRefreshOutcome::Rotated) => {
                                        tracing::info!(
                                            request_id = %ctx.request_id,
                                            vm_id = %node.node_id,
                                            "codex per-slot 401 token_expired refreshed; replaying once on same slot"
                                        );
                                        continue;
                                    }
                                    Ok(CodexAccessRefreshOutcome::GrantDead { reason }) => {
                                        tracing::warn!(
                                            request_id = %ctx.request_id,
                                            vm_id = %node.node_id,
                                            reason = %reason,
                                            "codex per-slot 401 refresh grant dead; marking slot unschedulable"
                                        );
                                        let _ = self.engine().update_telemetry(
                                            scheduler_proto::TelemetryBatchRequest {
                                                source: scheduler_proto::TelemetrySource::DataPlane,
                                                nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                                                    node_key: node.node_key.clone(),
                                                    schedulable: Some(false),
                                                    unschedulable_reason: Some(Some(
                                                        reason.clone(),
                                                    )),
                                                    ..Default::default()
                                                }],
                                            },
                                        );
                                        codex_refresh_grant_dead_reason = Some(reason);
                                    }
                                    Ok(CodexAccessRefreshOutcome::Skipped { reason }) => {
                                        tracing::debug!(
                                            request_id = %ctx.request_id,
                                            vm_id = %node.node_id,
                                            reason = %reason,
                                            "codex per-slot 401 refresh skipped; continuing failover"
                                        );
                                    }
                                    Err(_) => {
                                        tracing::warn!(
                                            request_id = %ctx.request_id,
                                            vm_id = %node.node_id,
                                            "codex per-slot 401 refresh hit request deadline; continuing failover"
                                        );
                                    }
                                }
                            }
                        }
                    }

                    // Anthropic Sticky Rejected Betas 400 learning + bounded same-slot retry!
                    if matches!(
                        target_channel,
                        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                    ) && up_status == StatusCode::BAD_REQUEST
                    {
                        let active_spec = self.spec_registry().spec();
                        let newly_rejected =
                            extract_rejected_betas_from_error_body(&err_text, &active_spec);
                        let mut learned_any = false;
                        for beta in newly_rejected {
                            let already = slot_ctx
                                .sticky_rejected_betas
                                .iter()
                                .any(|b| b.eq_ignore_ascii_case(&beta));
                            self.record_sticky_rejected_beta(account_id.clone(), beta);
                            if !already {
                                learned_any = true;
                            }
                        }
                        if learned_any && beta_strip_retries < 2 {
                            beta_strip_retries += 1;
                            continue;
                        }
                    }

                    if should_repair_thinking_signature(
                        eff_cfg.signature_repair,
                        draft.preserve_thinking_signatures,
                        target_channel,
                        up_status,
                        &err_text,
                    ) {
                        thinking_sig_retried = true;
                        continue;
                    }

                    // Anthropic `Advisor tool result content could not be processed` 400 (foreign /
                    // corrupted / replayed advisor `encrypted_content`): mark every replayed advisor
                    // blob invalid and retry once on the same slot with advisor history stripped.
                    if matches!(
                        target_channel,
                        TargetChannel::CcNativeCrag
                            | TargetChannel::CcNativeShm
                            | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                    ) && !advisor_result_retried
                        && is_advisor_tool_result_unprocessable_400(up_status, &err_text)
                    {
                        advisor_result_retried = true;
                        let mut marked = 0usize;
                        for item in &shared_flat.items {
                            if let FlatBlock::Thinking {
                                sealed:
                                    Some(SealedBlob::Opaque {
                                        proto: VendorProto::Anthropic,
                                        payload,
                                    }),
                                ..
                            } = &item.block
                            {
                                if let Some(enc) = gateway_proto::wire::anthropic::advisor_redacted_encrypted_content(payload) {
                                    mark_advisor_encrypted_content_invalid(enc);
                                    marked += 1;
                                }
                            }
                        }
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            env_id = %node.node_id,
                            account_id = %account_id,
                            marked_invalid = marked,
                            "anthropic advisor tool result unprocessable; retrying once on same slot with advisor history stripped"
                        );
                        continue;
                    }

                    // Codex `Unsatisfiable schema` -> 30m TTL `UnfitFeatureCache` + immediate `strict: false` retry!
                    if target_channel == TargetChannel::CodexOAuth
                        && !codex_schema_retried
                        && is_unsatisfiable_schema_400(up_status, &err_text)
                    {
                        codex_schema_retried = true;
                        let scope = if !slot_ctx.slot_id.is_empty() {
                            slot_ctx.slot_id.as_str()
                        } else {
                            "codex_vm"
                        };
                        gateway_platform::codex_oauth::mark_unsatisfiable_tools_for_draft(
                            self.unfit_cache(),
                            scope,
                            &draft,
                            &err_text,
                        );
                        continue;
                    }

                    // Codex `invalid_encrypted_content` 400 -> mark offending encrypted_content invalid & retry once
                    // with encrypted_content stripped (preserving summary/messages/tool calls).
                    if matches!(
                        target_channel,
                        TargetChannel::CodexOAuth
                            | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
                    ) && !codex_enc_retried
                        && is_invalid_encrypted_content_400(up_status, &err_text)
                    {
                        codex_enc_retried = true;
                        for item in &shared_flat.items {
                            if let FlatBlock::Thinking {
                                sealed: Some(sealed_blob),
                                ..
                            } = &item.block
                            {
                                match sealed_blob {
                                    SealedBlob::ResponsesEncryptedContent {
                                        encrypted_content,
                                        ..
                                    } => {
                                        mark_codex_encrypted_content_invalid(encrypted_content);
                                    }
                                    SealedBlob::Opaque {
                                        proto: VendorProto::OpenAiResponses,
                                        payload,
                                    } => {
                                        if let Some(enc) =
                                            payload.get("encrypted_content").and_then(Value::as_str)
                                        {
                                            mark_codex_encrypted_content_invalid(enc);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        continue;
                    }

                    // Gemini CRAG `/compact` reactive 400/413 overflow retry (also protects older
                    // deployed CRAGGemini binaries without kernel-level retry): progressively trim
                    // middle history + oversized texts and retry on the same slot up to 2 times.
                    if target_channel == TargetChannel::GeminiCrag
                        && is_gemini_compact
                        && gemini_compact_trim_pass < 2
                        && matches!(
                            up_status,
                            StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE
                        )
                        && is_gemini_compact_overflow_retryable(&err_text)
                    {
                        gemini_compact_trim_pass += 1;
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            env_id = %node.node_id,
                            status = up_status.as_u16(),
                            trim_pass = gemini_compact_trim_pass,
                            "gemini compact hit upstream overflow; retrying on same slot with progressively trimmed draft"
                        );
                        continue;
                    }

                    let is_ctx_overflow_precheck = is_context_length_exceeded_message(&err_text);
                    if target_channel == TargetChannel::GoogleAiPlan
                        && allow_fallback_to_crag
                        && !auto_fallback_to_crag_used
                        && !is_ctx_overflow_precheck
                    {
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            env_id = %node.node_id,
                            status = up_status.as_u16(),
                            "google_ai_plan returned non-2xx; auto-falling back to craggemini on same account"
                        );
                        auto_fallback_to_crag_used = true;
                        target_channel = TargetChannel::GeminiCrag;
                        continue;
                    }

                    let is_gemini_channel = matches!(
                        target_channel,
                        TargetChannel::GeminiCrag
                            | TargetChannel::GoogleAiPlan
                            | TargetChannel::ApiDirect(WireProtocol::Gemini)
                    );
                    let mut gap_cooldown_scope: Option<CompactString> = None;
                    let mut gap_classified_message: Option<String> = None;
                    let mut class = if target_channel == TargetChannel::GoogleAiPlan {
                        let classified = classify_google_interactions_error(
                            up_status.as_u16(),
                            &up_headers,
                            &err_text,
                            &upstream_model,
                        );
                        gap_classified_message = Some(classified.message.clone());
                        let (err_class, retryable, retry_same, reason_code) = match classified.kind
                        {
                            GoogleInteractionsErrorKind::RateLimitPerMinute => (
                                ErrorClass::RateLimit429,
                                true,
                                false,
                                "google_ai_plan_rate_limit",
                            ),
                            GoogleInteractionsErrorKind::DailyLimitReached => {
                                gap_cooldown_scope =
                                    Some(CompactString::from(upstream_model.as_str()));
                                (
                                    ErrorClass::QuotaExhausted,
                                    true,
                                    false,
                                    "google_ai_plan_daily_limit",
                                )
                            }
                            GoogleInteractionsErrorKind::ModelNotOnPlan => (
                                ErrorClass::RequestProtocol,
                                false,
                                false,
                                "google_ai_plan_model_not_on_plan",
                            ),
                            GoogleInteractionsErrorKind::ReauthRequired => (
                                ErrorClass::AuthError,
                                true,
                                false,
                                "google_ai_plan_reauth_required",
                            ),
                            GoogleInteractionsErrorKind::ServiceDisabled => (
                                ErrorClass::RequestProtocol,
                                false,
                                false,
                                "google_ai_plan_service_disabled",
                            ),
                            GoogleInteractionsErrorKind::PlanIneligible => (
                                ErrorClass::AuthError,
                                true,
                                false,
                                "google_ai_plan_ineligible",
                            ),
                            GoogleInteractionsErrorKind::Other => {
                                let base = classify_gemini_upstream_response(
                                    up_status,
                                    &up_headers,
                                    Some(&err_text),
                                    self.engine().now_ms(),
                                );
                                (
                                    base.error_class,
                                    base.retryable,
                                    base.retry_same_account,
                                    "google_ai_plan_upstream_error",
                                )
                            }
                        };
                        crate::quota_headers::UpstreamHttpClassification {
                            error_class: err_class,
                            reason: CompactString::const_new(reason_code),
                            retryable,
                            retry_same_account: retry_same,
                            retry_after_sec: classified.retry_after_secs,
                            auth_dead: matches!(
                                classified.kind,
                                GoogleInteractionsErrorKind::ReauthRequired
                                    | GoogleInteractionsErrorKind::PlanIneligible
                            ),
                            refusal: false,
                            ..Default::default()
                        }
                    } else if is_gemini_channel {
                        classify_gemini_upstream_response(
                            up_status,
                            &up_headers,
                            Some(&err_text),
                            self.engine().now_ms(),
                        )
                    } else {
                        classify_upstream_http_response(
                            up_status,
                            &up_headers,
                            Some(&err_text),
                            self.engine().now_ms(),
                        )
                    };
                    if let Some(reason) = codex_refresh_grant_dead_reason {
                        class.error_class = ErrorClass::PermanentBan;
                        class.auth_dead = true;
                        class.retryable = true;
                        class.retry_same_account = false;
                        class.reason = reason;
                    }
                    if should_failover_header_or_body(&up_headers, Some(&err_text)) == Some(false) {
                        class.retryable = false;
                        class.retry_same_account = false;
                    }
                    if target_channel == TargetChannel::GeminiCrag
                        && matches!(
                            up_status,
                            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                        )
                        && is_gemini_model_capacity_exhausted(class.reason.as_str(), &err_text)
                    {
                        gemini_model_capacity_nodes.insert(node.node_key.clone());
                        let has_fallback_pool =
                            self.engine().config_snapshot().raw.pools.iter().any(|p| {
                                (p.id == origin_pool_id || p.slug == origin_pool_id)
                                    && p.fallback_pool_id.is_some()
                            });
                        if gemini_model_capacity_nodes.len() >= 2 && !has_fallback_pool {
                            class.retryable = false;
                            class.retry_same_account = false;
                        }
                    }
                    let gemini_ban_eligible_429 = target_channel == TargetChannel::GeminiCrag
                        && is_gemini_ban_eligible_429(
                            up_status.as_u16(),
                            Some(class.reason.as_str()),
                            &err_text,
                        );
                    let exempt_gemini_429_attempt_err = target_channel == TargetChannel::GeminiCrag
                        && up_status == StatusCode::TOO_MANY_REQUESTS
                        && !gemini_ban_eligible_429;
                    if !exempt_gemini_429_attempt_err {
                        if let Some(obs) = self.observability() {
                            let prov = match target_channel {
                                TargetChannel::CodexOAuth
                                | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                                | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => {
                                    "openai"
                                }
                                TargetChannel::GeminiCrag
                                | TargetChannel::GoogleAiPlan
                                | TargetChannel::ApiDirect(WireProtocol::Gemini) => "gemini",
                                _ => "anthropic",
                            };
                            if let Some(delta) =
                                gateway_store::CredentialLifecycleDelta::attempt_error(
                                    node.node_id.as_str(),
                                    prov,
                                    up_status.as_u16(),
                                    None,
                                )
                            {
                                obs.record_lifecycle_delta(delta);
                            }
                        }
                    }

                    // Google 429 failover + optional poison stop-loss (default off):
                    // Cool the failing account and switch to another healthy account first;
                    // only trigger session stop-loss when `refusal_gemini_429_block_enabled` is
                    // explicitly enabled and multiple distinct accounts hit the same 429 or no
                    // switch budget remains.
                    if !panel_diagnostics
                        && gemini_ban_eligible_429
                        && self.pre_dispatch().gemini_429_block_enabled()
                    {
                        gemini_429_nodes_hit.insert(node.node_key.clone());
                        if gemini_429_nodes_hit.len() >= 2 || !can_switch_next(distinct_nodes.len())
                        {
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: up_status.as_u16(),
                                        error_class: ErrorClass::RateLimit429,
                                        error_signature: Some("gemini_429_stop_loss".to_owned()),
                                        error_message: Some(
                                            self.pre_dispatch().gemini_429_client_message(),
                                        ),
                                        retry_after_sec: class.retry_after_sec,
                                        quota_headers: to_scheduler_quota_headers(&up_headers),
                                        cooldown_scope: None,
                                        exit_id: attempt_exit_id.clone(),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                            return Ok(UnifiedExecutionOutcome::Immediate(
                                self.record_and_render_gemini_429_stop_loss(
                                    inbound_proto,
                                    &ctx,
                                    gemini_ban_session_id.clone(),
                                    effective_device_id.clone(),
                                    &gemini_ban_model,
                                    &gemini_prefix_seed,
                                    up_status.as_u16(),
                                    Some(class.reason.as_str()),
                                    &err_text,
                                    deadline,
                                    inflight_token.clone(),
                                    gemini_429_stop_loss_ctx!(attempt_outbound_capture),
                                )
                                .await,
                            ));
                        }
                    }
                    let is_ctx_overflow = is_context_length_exceeded_message(&err_text);
                    let sub_key_retryable = !is_ctx_overflow
                        && (class.retryable
                            || up_status == StatusCode::UNAUTHORIZED
                            || (up_status == StatusCode::FORBIDDEN
                                && !is_api_content_policy_error_text(&err_text)));
                    if matches!(target_channel, TargetChannel::ApiDirect(_)) {
                        if let Some(ref ep) = ep_rec {
                            let now_ms = self.engine().now_ms();
                            if Instant::now() < deadline {
                                let _ = tokio::time::timeout_at(
                                    tokio::time::Instant::from_std(deadline),
                                    self.api_direct_client().mark_sub_key_cooldown_and_sync(
                                        self.engine().as_ref(),
                                        ep,
                                        chosen_sub_key.as_ref().and_then(|k| k.key_id.as_deref()),
                                        up_status,
                                        class.retry_after_sec,
                                        Some(&err_text),
                                        now_ms,
                                    ),
                                )
                                .await;
                            }
                            if sub_key_retryable {
                                if let Some(kid) =
                                    chosen_sub_key.as_ref().and_then(|k| k.key_id.as_ref())
                                {
                                    excluded_sub_keys.insert(kid.clone());
                                    if sub_key_retries < max_sub_key_retries
                                        && self.api_direct_client().has_ready_sub_key(
                                            ep,
                                            &excluded_sub_keys,
                                            now_ms,
                                        )
                                    {
                                        sub_key_retries += 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    let mut canonical = CanonicalStreamError {
                        code: class.reason.clone(),
                        message: gap_classified_message.unwrap_or_else(|| {
                            extract_readable_upstream_error(
                                &err_text,
                                up_status,
                                cc_identity.is_some(),
                            )
                        }),
                        status: up_status.as_u16(),
                        retryable: class.retryable && !is_ctx_overflow,
                        is_context_length_exceeded: is_ctx_overflow,
                    };
                    // A Codex account that cannot serve the requested model answers an
                    // account-level 400: make it retryable here so the refusal/replay recording
                    // below (gated on `!canonical.retryable`) skips it and the request switches
                    // to another node.
                    let account_model_unsupported =
                        is_codex_account_model_unsupported(target_channel, &canonical);
                    if account_model_unsupported {
                        canonical.retryable = true;
                    }
                    let raw_upstream_error_message = canonical.message.clone();
                    let gem_error_details = (is_gemini_channel
                        && !log_cfg.is_off()
                        && up_status == StatusCode::TOO_MANY_REQUESTS)
                        .then(|| {
                            gemini_429_flavour_details_json(
                                &mut diagnostics.error_details,
                                up_status.as_u16(),
                                Some(class.reason.as_str()),
                                &err_text,
                            )
                        })
                        .flatten();
                    let failure_snapshot = || LastAttemptLogSnapshot {
                        upstream_error_message: Some(raw_upstream_error_message),
                        error_details: gem_error_details.clone(),
                        ..make_post_dispatch_log_snap(
                            Some(up_status.as_u16() as i32),
                            extract_upstream_error_type(&err_text),
                            class.refusal,
                        )
                    };

                    // Persist upstream 400/403/422 policy refusals & blockable 400 session cooldowns
                    // back into the Risk DB (`refusal_device_blocks` / `refusal_session_blocks`),
                    // and replace client-facing copy with the localized 400/refusal explanation.
                    let skip_gap_refusal = target_channel == TargetChannel::GoogleAiPlan
                        && matches!(
                            canonical.code.as_str(),
                            "google_ai_plan_service_disabled" | "google_ai_plan_model_not_on_plan"
                        );
                    let mut replaced_with_400_copy = false;
                    if matches!(up_status.as_u16(), 400 | 403 | 422)
                        && !is_ctx_overflow
                        && !canonical.retryable
                        && !skip_gap_refusal
                        && !is_auto_mode_classifier
                    {
                        let risk_principal = RiskPrincipal::for_api_key(
                            &ctx.api_key,
                            resolve_risk_session_id(
                                &ctx.headers,
                                effective_pre_session_id.as_ref(),
                                facts.session_key.as_deref(),
                            ),
                            effective_device_id.clone(),
                            ctx.client_ip.clone(),
                        );
                        self.pre_dispatch().remember_upstream_400_replay(
                            Some(ctx.api_key.id.as_str()),
                            inbound_proto.as_str(),
                            ctx.path.as_str(),
                            ctx.raw_body.as_ref(),
                            up_status.as_u16(),
                            Some(canonical.code.as_str()),
                            &err_text,
                            None,
                            ctx.request_id.as_str(),
                        );
                        let recorded_ban = self
                            .record_upstream_refusal_bounded(
                                risk_principal,
                                ctx.request_id.to_string(),
                                up_status.as_u16(),
                                Some(canonical.code.to_string()),
                                err_text.clone(),
                                None,
                                is_auto_mode_classifier,
                                deadline,
                                inflight_token.clone(),
                            )
                            .await;
                        if let Some(verdict) = classify_upstream_400_error(
                            up_status.as_u16(),
                            Some(canonical.code.as_str()),
                            &err_text,
                            None,
                        ) {
                            if verdict.is_policy_refusal && self.pre_dispatch().has_vm2_engine() {
                                let allow_device_ban = verdict.reason
                                    != "upstream:reasoning_extraction"
                                    || recorded_ban.as_ref().is_some_and(|b| b.scope == "device");
                                self.remember_vm2_upstream_refusal_bounded(
                                    inbound_body_json.clone(),
                                    flatten_headers_lowercase(&ctx.headers),
                                    ctx.request_id.to_string(),
                                    up_status.as_u16(),
                                    Some(canonical.code.to_string()),
                                    err_text.clone(),
                                    None,
                                    ctx.api_key.trusts_inbound_device_id() && allow_device_ban,
                                    is_auto_mode_classifier,
                                    deadline,
                                    inflight_token.clone(),
                                )
                                .await;
                            }
                            if verdict.block_session {
                                let client_msg =
                                    self.pre_dispatch().resolve_upstream_400_client_message(
                                        &verdict.reason,
                                        recorded_ban.as_ref().and_then(|b| b.expires_at_ms),
                                        recorded_ban.as_ref().is_some_and(|b| b.scope == "session"),
                                        recorded_ban.as_ref().is_some_and(|b| b.scope == "device"),
                                    );
                                canonical.code = CompactString::const_new("refusal_guard");
                                canonical.message = gateway_risk::refusal_copy_for_protocol(
                                    client_msg,
                                    inbound_proto.as_str(),
                                    &facts.requested_model,
                                );
                                canonical.status = 400;
                                replaced_with_400_copy = true;
                            }
                        }
                    }

                    let non_2xx_quota_headers = to_scheduler_quota_headers_with_context(
                        &up_headers,
                        Some(&err_text),
                        self.engine().now_ms(),
                    );
                    let is_individual_quota = is_gemini_individual_quota_text(&err_text)
                        || is_gemini_individual_quota_text(&canonical.message)
                        || (is_gemini_channel && class.error_class == ErrorClass::QuotaExhausted);
                    let failure_error_class =
                        if up_status == StatusCode::TOO_MANY_REQUESTS && is_individual_quota {
                            ErrorClass::QuotaExhausted
                        } else {
                            class.error_class
                        };
                    let pending = PendingAttemptFailure {
                        scheduler_signature: account_model_unsupported
                            .then_some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE),
                        canonical: canonical.clone(),
                        error_class: failure_error_class,
                        retry_after_sec: class.retry_after_sec,
                        quota_headers: non_2xx_quota_headers,
                        cooldown_scope: gap_cooldown_scope
                            .or_else(|| fable_cooldown_scope(class.reason.as_str())),
                        retry_same_account: class.retry_same_account,
                        wording_only_ban: class.wording_only_ban,
                        upstream_reason: class.upstream_reason.clone(),
                        action_url: class.action_url.clone(),
                        html_or_edge_403: class.html_or_edge_403,
                        quota_exhausted_confirmed: class.quota_exhausted_confirmed,
                        auth_dead: false,
                        auth_dead_reason: None,
                    };
                    let upstream_body = (!err_text.is_empty())
                        .then(|| truncate_utf8(&err_text, ATTEMPT_ERROR_DETAIL_MAX_BYTES));
                    let mut attempt_log = make_attempt_log(
                        &diagnostics,
                        Some(up_status.as_u16() as i32),
                        extract_upstream_error_type(&err_text),
                        // `canonical.retryable`, not `class.retryable`: an account-side 400 that
                        // switches to another node is an upstream failure, not a request one.
                        if canonical.retryable {
                            "upstream"
                        } else {
                            "request"
                        },
                        upstream_body,
                    );
                    attempt_log.overload =
                        codex_receipt.and_then(|receipt| receipt.http_error(&err_bytes));
                    let mut resp = match resolve_unified_pre_commit_failure(
                        &pending,
                        is_home_node,
                        pinned_node_key.is_some(),
                        allow_queue,
                        panel_diagnostics,
                        hop_started_at.elapsed().as_millis() as u64,
                        total_hops as u32,
                        total_hops,
                        max_attempts,
                        distinct_nodes.len(),
                        effective_node_cap,
                        started_at,
                        deadline,
                        &eff_cfg,
                        &mut home_same_account_retries,
                        &mut active_lease,
                        attempt_exit_id.clone(),
                        inbound_proto,
                        Some(&attempt_log),
                    )
                    .await
                    {
                        UnifiedAttemptFailureAction::RetrySameSlot => continue,
                        UnifiedAttemptFailureAction::SwitchToNextNode => {
                            if (is_upstream_model_gate_error(
                                up_status.as_u16(),
                                class.reason.as_str(),
                                &err_text,
                            ) || class.reason.as_str() == "gemini_model_unavailable")
                                && !attempt_model_gated_nodes.contains(&node.node_key)
                            {
                                attempt_model_gated_nodes.push(node.node_key.clone());
                            }
                            last_attempt_log_snap = Some(failure_snapshot());
                            last_attempt_failure = Some(pending);
                            break;
                        }
                        UnifiedAttemptFailureAction::ReturnImmediate(r) => {
                            if replaced_with_400_copy {
                                with_no_retry_header(r)
                            } else {
                                apply_terminal_upstream_error_relay(
                                    r,
                                    up_status,
                                    &up_headers,
                                    &err_text,
                                )
                            }
                        }
                    };
                    self.record_terminal_attempt_failure(
                        &ctx,
                        &parsed_inbound,
                        &facts,
                        log_cfg,
                        started_at,
                        &pending,
                        &resp,
                        failure_snapshot(),
                    );
                    // Even when the refusal guard replaces the wording, these
                    // projections contain only caller values, never upstream text.
                    if let Some(identity) = cc_identity {
                        identity.restore_headers(
                            &up_headers,
                            diagnostics.cc_echo_headers,
                            &mut resp.headers,
                        );
                        if let Some((root, nested)) = cc_error
                            && let Ok(mut json) = serde_json::from_slice::<Value>(&resp.body)
                        {
                            if let Some(echo) = root {
                                echo.apply(&mut json);
                            }
                            if let (Some(echo), Some(error)) = (nested, json.get_mut("error")) {
                                echo.apply(error);
                            }
                            resp.body = Bytes::from(json.to_string());
                        }
                    }
                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                }

                let _ = apply_upstream_response_telemetry(
                    self.engine(),
                    node.node_key.clone(),
                    up_status,
                    &up_headers,
                    None,
                );
                if target_channel == TargetChannel::CodexOAuth {
                    self.record_codex_runtime_response(
                        node.node_id.as_str(),
                        up_status,
                        &up_headers,
                        None,
                    );
                }
                if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ) {
                    self.record_anthropic_quota_response(
                        node.node_key.as_str(),
                        node.node_id.as_str(),
                        up_status,
                        &up_headers,
                        hop_started_ms,
                    );
                }
                let quota_hdrs = to_scheduler_quota_headers(&up_headers);

                let content_type_lower = up_headers
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let upstream_is_sse = content_type_lower.contains("text/event-stream");

                let effective_cache_ttl = attempt_meta
                    .effective_cache_ttl
                    .or_else(|| Some(resolve_proto_cache_ttl(&draft, &routing_snap.raw)));
                let effective_fast_mode =
                    draft.params().service_tier.as_deref().is_some_and(|st| {
                        let lower = st.trim().to_ascii_lowercase();
                        lower == "priority" || lower == "fast"
                    });

                // Client-facing `stop_sequences` & smaller `max_tokens` guard for CC native channels
                // whose outbound payload intentionally strips `stop_sequences` and normalizes
                // `max_tokens` to the official 2.1.337 CLI baseline.
                let mut client_output_limiter = if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ) {
                    ClientOutputLimiter::new(
                        &draft.params().stop_sequences,
                        draft.params().max_tokens,
                        attempt_meta.outbound_max_tokens,
                        !matches!(
                            draft.params().thinking,
                            ThinkingMode::Unspecified | ThinkingMode::Disabled
                        ),
                    )
                } else {
                    None
                };

                // Step 5: Symmetric Response Anti-Rectification (`holdWriter` + Shared Event Chain).
                if !facts.stream {
                    let mut collection = SseCollectionDeadline {
                        at: tokio::time::Instant::from_std(deadline),
                        pre_commit_ms: eff_deadline_ms,
                        idle: Duration::from_millis(eff_cfg.stream_idle_timeout_ms.max(1)),
                        silent_cap_applied: deadline == local_deadline
                            && eff_deadline_ms < eff_cfg.total_retry_deadline_ms,
                        started: false,
                    };
                    // --- Non-Streaming Client (`stream = false`) ---
                    // Same-protocol Anthropic non-streaming passthrough/native SSE assembly:
                    // preserves ALL official Anthropic response fields (`container`, `stop_details`,
                    // `context_management`, `usage.*`, `citations` + `citations_delta`, `caller`, etc.)
                    // without lossy round-tripping through `FlatResultCollector`.
                    let native_anthropic_nonstream_eligible = inbound_proto
                        == WireProtocol::Anthropic
                        && matches!(
                            target_channel,
                            TargetChannel::CcNativeCrag
                                | TargetChannel::CcNativeShm
                                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                        )
                        && client_output_limiter.is_none()
                        && !draft.id_map.has_redactions()
                        && !draft.id_map.has_tool_param_rewrites()
                        && !draft.id_map.has_text_path_rewrites();

                    if native_anthropic_nonstream_eligible {
                        let tool_name_restore = draft.id_map.tool_name_restore_map();
                        let tool_id_restore = draft.id_map.tool_id_restore_map();
                        let effective_tool_id_seed = draft
                            .id_map
                            .tool_id_seed()
                            .map(str::to_owned)
                            .or_else(|| slot_ctx.tool_id_seed.as_deref().map(str::to_owned));
                        let native_res = if !upstream_is_sse {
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
                                    finalize_native_anthropic_json(
                                        &bytes,
                                        Some(slot_ctx.account_id.as_str()),
                                        effective_tool_id_seed.as_deref(),
                                        (!tool_id_restore.is_empty()).then_some(&tool_id_restore),
                                        (!tool_name_restore.is_empty())
                                            .then_some(&tool_name_restore),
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
                                match tokio::time::timeout_at(collection.at, up_stream.next_chunk())
                                    .await
                                {
                                    Ok(Some(Ok(chunk))) => {
                                        total_sse_bytes =
                                            total_sse_bytes.saturating_add(chunk.len());
                                        if total_sse_bytes > MAX_UPSTREAM_JSON_BYTES {
                                            stream_err = Some(CanonicalStreamError {
                                                code: CompactString::const_new(
                                                    "upstream_response_too_large",
                                                ),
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
                                                    code: CompactString::const_new(
                                                        "upstream_response_too_large",
                                                    ),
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
                                frames.extend(framer.finish_events());
                                assemble_native_anthropic_message_from_sse(
                                    &frames,
                                    Some(slot_ctx.account_id.as_str()),
                                    effective_tool_id_seed.as_deref(),
                                    (!tool_id_restore.is_empty()).then_some(&tool_id_restore),
                                    (!tool_name_restore.is_empty()).then_some(&tool_name_restore),
                                )
                            }
                        };

                        match native_res {
                            Ok(mut native) => {
                                if let Some(read) = pending_read {
                                    read.finish(native.usage);
                                }
                                if let Some((ch, mut commit)) = pending_sanitizer_commit.take() {
                                    self.sanitizer_prefix_cache()
                                        .lock()
                                        .unwrap()
                                        .confirm_for_channel(
                                            ch,
                                            &mut commit,
                                            self.engine().now_ms(),
                                            None,
                                        );
                                }
                                if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                    hb.stop();
                                }
                                if let Some((guard, _)) = active_lease.take() {
                                    let _ = guard.commit();
                                    // 12-17 A2：原生（非流式）尝试结束时上游已产出完整响应用时=本次尝试首字节，交给质量档
                                    let first_byte = Some(started_at.elapsed().as_millis() as u64);
                                    let _ = guard.release_ok(first_byte, None, quota_hdrs);
                                }
                                if !is_official_aux
                                    && ctx.endpoint_kind
                                        != InboundEndpointKind::AnthropicCountTokens
                                {
                                    if let (Some(sk), Some(mid)) =
                                        (facts.session_key.as_deref(), native.message_id.as_deref())
                                    {
                                        record_session_last_message_id(
                                            sk,
                                            slot_ctx.account_id.as_str(),
                                            slot_ctx.slot_id.as_str(),
                                            attempt_outbound_epoch.as_str(),
                                            mid,
                                        );
                                    }
                                }
                                if native.stop_reason == FlatStopReason::Refusal
                                    && !is_auto_mode_classifier
                                {
                                    let risk_principal = RiskPrincipal::for_api_key(
                                        &ctx.api_key,
                                        resolve_risk_session_id(
                                            &ctx.headers,
                                            effective_pre_session_id.as_ref(),
                                            facts.session_key.as_deref(),
                                        ),
                                        effective_device_id.clone(),
                                        ctx.client_ip.clone(),
                                    );
                                    let refusal_marker =
                                        if native.stop_details_category.as_deref().is_some_and(
                                            |c| c.eq_ignore_ascii_case("reasoning_extraction"),
                                        ) {
                                            "refusal:reasoning_extraction"
                                        } else {
                                            "refusal"
                                        };
                                    let recorded_ban = self
                                        .record_upstream_refusal_bounded(
                                            risk_principal,
                                            ctx.request_id.to_string(),
                                            200,
                                            None,
                                            String::new(),
                                            Some(refusal_marker),
                                            is_auto_mode_classifier,
                                            deadline,
                                            inflight_token.clone(),
                                        )
                                        .await;
                                    if self.pre_dispatch().has_vm2_engine() {
                                        let allow_device_ban = refusal_marker
                                            != "refusal:reasoning_extraction"
                                            || recorded_ban
                                                .as_ref()
                                                .is_some_and(|b| b.scope == "device");
                                        self.remember_vm2_upstream_refusal_bounded(
                                            inbound_body_json.clone(),
                                            flatten_headers_lowercase(&ctx.headers),
                                            ctx.request_id.to_string(),
                                            200,
                                            None,
                                            String::new(),
                                            Some(refusal_marker),
                                            ctx.api_key.trusts_inbound_device_id()
                                                && allow_device_ban,
                                            is_auto_mode_classifier,
                                            deadline,
                                            inflight_token.clone(),
                                        )
                                        .await;
                                    }
                                }
                                let mut extra_billing = ExtraBillingUsage::default();
                                if native.web_search_requests > 0 {
                                    extra_billing.web_search_requests = native.web_search_requests;
                                }
                                if let Some(ref iters) = native.usage_iterations {
                                    let synth_usage = json!({ "iterations": iters });
                                    let adv = advisor_usage_from_iterations_json(&synth_usage);
                                    if !adv.is_empty() {
                                        extra_billing.advisor_usage_json =
                                            serde_json::to_string(&adv).ok();
                                        extra_billing.advisor_usage = adv;
                                    }
                                }
                                let req_service_tier = get_raw_body_json().and_then(|v| {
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
                                    if let Ok(mut msg_val) =
                                        serde_json::from_slice::<Value>(&native.body_bytes)
                                    {
                                        let mut modified = cc_identity.is_some_and(|identity| {
                                            identity.restore_message(&mut msg_val)
                                        });
                                        if let Some(mask_cfg) = &attempt_persona_mask {
                                            modified |= mask_persona_response_message_in_place(
                                                &mut msg_val,
                                                mask_cfg,
                                            );
                                        }
                                        if let Some(ref hide_cfg) = attempt_persona_hide {
                                            if hide_cfg.is_active() {
                                                if let Some(u) = msg_val.get_mut("usage") {
                                                    modified |=
                                                        hide_persona_usage_in_place(u, hide_cfg);
                                                }
                                            }
                                        }
                                        if modified {
                                            if let Ok(bytes) = serde_json::to_vec(&msg_val) {
                                                native.body_bytes = Bytes::from(bytes);
                                            }
                                        }
                                    }
                                    if let Some(ref hide_cfg) = attempt_persona_hide {
                                        apply_persona_hide_to_flat_usage(
                                            &mut native.usage,
                                            hide_cfg,
                                        );
                                    }
                                }
                                let total_ms = started_at.elapsed().as_millis() as i64;
                                let mut rendered =
                                    RenderedClientResponse::json(StatusCode::OK, native.body_bytes);
                                if let Some(identity) = cc_identity {
                                    identity.restore_headers(
                                        &up_headers,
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
                                self.record_unified_usage_and_billing(
                                    &ctx,
                                    parsed_inbound.raw_json(),
                                    &facts.requested_model,
                                    &upstream_model,
                                    &node.node_id,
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
                                        scheduler_session_id: effective_pre_session_id
                                            .as_ref()
                                            .map(|s| s.to_string()),
                                        outbound_session_id: attempt_outbound_session_id.clone(),
                                        inbound_device_id: effective_device_id
                                            .as_ref()
                                            .map(|s| s.to_string()),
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
                                        log_cfg,
                                        outbound_capture: attempt_outbound_capture,
                                        response_capture,
                                    },
                                )
                                .await;
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            Err(err) => {
                                let pending = PendingAttemptFailure::from_canonical(
                                    err,
                                    quota_hdrs.clone(),
                                    true,
                                )
                                .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                .with_codex_account_model_unsupported(target_channel);
                                push_pre_commit_auth_dead_telemetry(
                                    self.engine(),
                                    &node.node_key,
                                    &pending,
                                );
                                let attempt_log = make_attempt_log(
                                    &diagnostics,
                                    Some(up_status.as_u16() as i32),
                                    None,
                                    "stream",
                                    None,
                                );
                                match resolve_unified_pre_commit_failure(
                                    &pending,
                                    is_home_node,
                                    pinned_node_key.is_some(),
                                    allow_queue,
                                    panel_diagnostics,
                                    hop_started_at.elapsed().as_millis() as u64,
                                    total_hops as u32,
                                    total_hops,
                                    max_attempts,
                                    distinct_nodes.len(),
                                    effective_node_cap,
                                    started_at,
                                    deadline,
                                    &eff_cfg,
                                    &mut home_same_account_retries,
                                    &mut active_lease,
                                    attempt_exit_id.clone(),
                                    inbound_proto,
                                    Some(&attempt_log),
                                )
                                .await
                                {
                                    UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                    UnifiedAttemptFailureAction::SwitchToNextNode => {
                                        last_attempt_log_snap = Some(make_post_dispatch_log_snap(
                                            Some(up_status.as_u16() as i32),
                                            None,
                                            false,
                                        ));
                                        last_attempt_failure = Some(pending);
                                        break;
                                    }
                                    UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                        self.record_terminal_attempt_failure(
                                            &ctx,
                                            &parsed_inbound,
                                            &facts,
                                            log_cfg,
                                            started_at,
                                            &pending,
                                            &resp,
                                            make_post_dispatch_log_snap(
                                                Some(up_status.as_u16() as i32),
                                                None,
                                                false,
                                            ),
                                        );
                                        return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                    }
                                }
                            }
                        }
                    }

                    let collected_res = collect_full_response_from_upstream(
                        &mut diagnostics,
                        &mut up_stream,
                        &mut decoder,
                        upstream_is_sse,
                        &upstream_model,
                        &draft.id_map,
                        &mut client_output_limiter,
                        collection,
                    )
                    .await;

                    if target_channel == TargetChannel::CcNativeCrag
                        && client_output_limiter
                            .as_ref()
                            .is_some_and(ClientOutputLimiter::is_triggered)
                    {
                        if let Some(vm_ref) = vm_rec.as_ref() {
                            let _ = self
                                .crag_client()
                                .cancel_request_with_reason(
                                    vm_ref,
                                    ctx.request_id.as_str(),
                                    None,
                                    Some("output_limit"),
                                )
                                .await;
                        }
                    }

                    match collected_res {
                        Ok((mut collected, up_service_tier, extra_billing)) => {
                            if let Some(read) = pending_read {
                                read.finish(collected.usage);
                            }
                            if let Some((ch, mut commit)) = pending_sanitizer_commit.take() {
                                self.sanitizer_prefix_cache()
                                    .lock()
                                    .unwrap()
                                    .confirm_for_channel(
                                        ch,
                                        &mut commit,
                                        self.engine().now_ms(),
                                        None,
                                    );
                            }
                            if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                hb.stop();
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.commit();
                                // 12-17 A2：原生（非流式）尝试结束时上游已产出完整响应用时=本次尝试首字节，交给质量档
                                let first_byte = Some(started_at.elapsed().as_millis() as u64);
                                let _ = guard.release_ok(first_byte, None, quota_hdrs);
                            }
                            if !is_official_aux
                                && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens
                                && !collected.message_id.is_empty()
                            {
                                if let Some(sk) = facts.session_key.as_deref() {
                                    record_session_last_message_id(
                                        sk,
                                        slot_ctx.account_id.as_str(),
                                        slot_ctx.slot_id.as_str(),
                                        attempt_outbound_epoch.as_str(),
                                        collected.message_id.as_str(),
                                    );
                                }
                            }

                            let custom_tool_names = shared_flat.effective_custom_tool_names();
                            let namespaced_tools = shared_flat.effective_namespaced_tools();
                            if inbound_proto == WireProtocol::OpenAiResponses
                                && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesCompact
                            {
                                let mut full_items = shared_flat.items.clone();
                                append_collected_blocks_to_items(
                                    &mut full_items,
                                    &collected.blocks,
                                );
                                let full_custom_ids = collect_response_custom_call_ids(
                                    &shared_flat.passthrough.custom_tool_call_ids,
                                    &custom_tool_names,
                                    &collected,
                                );
                                let full_namespaced_tools = collect_response_namespaced_tools(
                                    &namespaced_tools,
                                    &collected,
                                );
                                self.previous_responses().record_turn(
                                    collected.message_id.clone(),
                                    response_history_directives(&shared_flat),
                                    full_items,
                                    shared_flat.tools.clone(),
                                    full_custom_ids,
                                    custom_tool_names.clone(),
                                    full_namespaced_tools,
                                    effective_pre_session_id.clone(),
                                );
                            }

                            if collected.stop_reason == FlatStopReason::Refusal
                                && !is_auto_mode_classifier
                            {
                                let risk_principal = RiskPrincipal::for_api_key(
                                    &ctx.api_key,
                                    resolve_risk_session_id(
                                        &ctx.headers,
                                        effective_pre_session_id.as_ref(),
                                        facts.session_key.as_deref(),
                                    ),
                                    effective_device_id.clone(),
                                    ctx.client_ip.clone(),
                                );
                                let refusal_marker =
                                    if extra_billing.stop_details_category.as_deref().is_some_and(
                                        |c| c.eq_ignore_ascii_case("reasoning_extraction"),
                                    ) || decoder.stop_details_category().as_deref().is_some_and(
                                        |c| c.eq_ignore_ascii_case("reasoning_extraction"),
                                    ) {
                                        "refusal:reasoning_extraction"
                                    } else {
                                        "refusal"
                                    };
                                let recorded_ban = self
                                    .record_upstream_refusal_bounded(
                                        risk_principal,
                                        ctx.request_id.to_string(),
                                        200,
                                        None,
                                        String::new(),
                                        Some(refusal_marker),
                                        is_auto_mode_classifier,
                                        deadline,
                                        inflight_token.clone(),
                                    )
                                    .await;
                                if self.pre_dispatch().has_vm2_engine() {
                                    let allow_device_ban = refusal_marker
                                        != "refusal:reasoning_extraction"
                                        || recorded_ban
                                            .as_ref()
                                            .is_some_and(|b| b.scope == "device");
                                    self.remember_vm2_upstream_refusal_bounded(
                                        inbound_body_json.clone(),
                                        flatten_headers_lowercase(&ctx.headers),
                                        ctx.request_id.to_string(),
                                        200,
                                        None,
                                        String::new(),
                                        Some(refusal_marker),
                                        ctx.api_key.trusts_inbound_device_id() && allow_device_ban,
                                        is_auto_mode_classifier,
                                        deadline,
                                        inflight_token.clone(),
                                    )
                                    .await;
                                }
                            }

                            let req_service_tier = get_raw_body_json().and_then(|v| {
                                v.get("service_tier")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            });
                            let eff_service_tier = up_service_tier
                                .as_deref()
                                .map(str::to_owned)
                                .or(req_service_tier);
                            let total_ms = started_at.elapsed().as_millis() as i64;
                            if let Some(ref mask_cfg) = attempt_persona_mask {
                                for block in &mut collected.blocks {
                                    match block {
                                        FlatBlock::Text { text, .. } => {
                                            let (masked, changed) =
                                                mask_persona_response_text(text, mask_cfg);
                                            if changed {
                                                *text = masked;
                                            }
                                        }
                                        FlatBlock::Thinking { text: Some(t), .. } => {
                                            let (masked, changed) =
                                                mask_persona_response_text(t, mask_cfg);
                                            if changed {
                                                *t = masked;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            if let Some(ref hide_cfg) = attempt_persona_hide {
                                apply_persona_hide_to_flat_usage(&mut collected.usage, hide_cfg);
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
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                            if let Some(identity) = cc_identity {
                                identity.restore_headers(
                                    &up_headers,
                                    diagnostics.cc_echo_headers,
                                    &mut rendered.headers,
                                );
                                if let AnyUpstreamDecoder::Anthropic(dec) = &mut decoder
                                    && let Some(echo) = dec.take_cc_echo()
                                    && let Ok(mut msg) =
                                        serde_json::from_slice::<Value>(&rendered.body)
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
                            if target_channel == TargetChannel::GeminiCrag
                                && !is_ephemeral_probe
                                && !is_gemini_compact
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
                                &attempt_continuation_call_ids,
                                has_trailing_tool_results,
                                decoder.gemini_provider_result_meta(),
                                decoder.gemini_observed_tool_calls(),
                                &collected.usage,
                            );
                            match gemini_log_action {
                                GeminiTurnLogAction::Normal => {
                                    let response_capture = log_cfg.is_debug().then(|| {
                                        DebugResponseCapture::from_bytes(
                                            rendered.status.as_u16(),
                                            &rendered.headers,
                                            &rendered.body,
                                            log_cfg.max_debug_body_chars,
                                        )
                                    });
                                    self.record_unified_usage_and_billing(
                                        &ctx,
                                        parsed_inbound.raw_json(),
                                        &facts.requested_model,
                                        &upstream_model,
                                        &node.node_id,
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
                                            inbound_device_id: effective_device_id
                                                .as_ref()
                                                .map(|s| s.to_string()),
                                            actual_reasoning_effort: attempt_reasoning_effort
                                                .clone(),
                                            has_tools: attempt_has_tools,
                                            attempt_count: attempt_idx as i32,
                                            attempt_no: total_hops as i32,
                                            diagnostics: diagnostics.clone(),
                                            attempt_started_ms: Some(hop_started_ms),
                                            queue_wait_ms: attempt_queue_wait_ms,
                                            scheduling_ms: attempt_scheduling_ms,
                                            stop_reason: flat_stop_reason_to_log(
                                                &collected.stop_reason,
                                            ),
                                            first_byte_ms: Some(total_ms),
                                            first_token_ms: Some(total_ms),
                                            generation_ms: None,
                                            final_state: "verified",
                                            error_code: None,
                                            log_cfg,
                                            outbound_capture: attempt_outbound_capture,
                                            response_capture,
                                        },
                                    )
                                    .await;
                                }
                                GeminiTurnLogAction::MergeIntoParent {
                                    parent_request_id,
                                    conversation_id,
                                    tools,
                                } => {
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
                                    rendered.headers.insert(
                                        HeaderName::from_static("x-vm2api-local-tool-drain"),
                                        HeaderValue::from_static("1"),
                                    );
                                }
                            }
                            return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                        }
                        Err(err) => {
                            if target_channel == TargetChannel::GoogleAiPlan
                                && allow_fallback_to_crag
                                && !auto_fallback_to_crag_used
                                && !err.is_context_length_exceeded
                            {
                                tracing::warn!(
                                    request_id = %ctx.request_id,
                                    env_id = %node.node_id,
                                    error = %err.message,
                                    "google_ai_plan non-stream failed; auto-falling back to craggemini on same account"
                                );
                                auto_fallback_to_crag_used = true;
                                target_channel = TargetChannel::GeminiCrag;
                                continue;
                            }
                            if !panel_diagnostics
                                && target_channel == TargetChannel::GeminiCrag
                                && self.pre_dispatch().gemini_429_block_enabled()
                                && is_gemini_ban_eligible_429_message(
                                    err.status,
                                    Some(err.code.as_str()),
                                    &err.message,
                                )
                            {
                                gemini_429_nodes_hit.insert(node.node_key.clone());
                                if gemini_429_nodes_hit.len() >= 2
                                    || !can_switch_next(distinct_nodes.len())
                                {
                                    if let Some((guard, _)) = active_lease.take() {
                                        let _ = guard.release_failure(
                                            ReleaseOutcome::Error,
                                            FailureReport {
                                                http_status: 429,
                                                error_class: ErrorClass::RateLimit429,
                                                error_signature: Some(
                                                    "gemini_429_stop_loss".to_owned(),
                                                ),
                                                error_message: Some(
                                                    self.pre_dispatch().gemini_429_client_message(),
                                                ),
                                                quota_headers: quota_hdrs,
                                                exit_id: attempt_exit_id.clone(),
                                                ..FailureReport::default()
                                            },
                                            None,
                                        );
                                    }
                                    let gem_stop_loss_err_text = decoder
                                        .gemini_last_error_json()
                                        .unwrap_or(err.message.as_str());
                                    return Ok(UnifiedExecutionOutcome::Immediate(
                                        self.record_and_render_gemini_429_stop_loss(
                                            inbound_proto,
                                            &ctx,
                                            gemini_ban_session_id.clone(),
                                            effective_device_id.clone(),
                                            &gemini_ban_model,
                                            &gemini_prefix_seed,
                                            err.status,
                                            Some(err.code.as_str()),
                                            gem_stop_loss_err_text,
                                            deadline,
                                            inflight_token.clone(),
                                            gemini_429_stop_loss_ctx!(attempt_outbound_capture),
                                        )
                                        .await,
                                    ));
                                }
                            }
                            let mut force_non_retryable = false;
                            if target_channel == TargetChannel::GeminiCrag
                                && matches!(err.status, 429 | 503)
                                && is_gemini_model_capacity_exhausted(
                                    err.code.as_str(),
                                    &err.message,
                                )
                            {
                                gemini_model_capacity_nodes.insert(node.node_key.clone());
                                let has_fallback_pool =
                                    self.engine().config_snapshot().raw.pools.iter().any(|p| {
                                        (p.id == origin_pool_id || p.slug == origin_pool_id)
                                            && p.fallback_pool_id.is_some()
                                    });
                                if gemini_model_capacity_nodes.len() >= 2 && !has_fallback_pool {
                                    force_non_retryable = true;
                                }
                            }
                            let uncertain_gemini_turn = up_stream.submission_uncertain(&err);
                            if uncertain_gemini_turn {
                                up_stream.abort_gemini_turn_for_failover().await;
                            }
                            let gem_nonstream_details = (matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::GoogleAiPlan
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) && !log_cfg.is_off()
                                && err.status == 429)
                                .then(|| {
                                    gemini_429_flavour_details_json(
                                        &mut diagnostics.error_details,
                                        err.status,
                                        Some(err.code.as_str()),
                                        decoder
                                            .gemini_last_error_json()
                                            .unwrap_or(err.message.as_str()),
                                    )
                                })
                                .flatten();
                            let mut pending = if matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) {
                                PendingAttemptFailure::from_gemini_canonical(
                                    err,
                                    quota_hdrs.clone(),
                                )
                            } else {
                                PendingAttemptFailure::from_canonical(err, quota_hdrs.clone(), true)
                                    .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                    .with_codex_account_model_unsupported(target_channel)
                            };
                            if uncertain_gemini_turn {
                                pending.retry_same_account = false;
                            }
                            if force_non_retryable {
                                pending.canonical.retryable = false;
                                pending.retry_same_account = false;
                            }
                            push_pre_commit_auth_dead_telemetry(
                                self.engine(),
                                &node.node_key,
                                &pending,
                            );
                            let mut attempt_log = make_attempt_log(
                                &diagnostics,
                                Some(up_status.as_u16() as i32),
                                None,
                                "stream",
                                None,
                            );
                            attempt_log.overload = codex_receipt
                                .and_then(|receipt| receipt.error(&pending.canonical.code));
                            match resolve_unified_pre_commit_failure(
                                &pending,
                                is_home_node,
                                pinned_node_key.is_some(),
                                allow_queue,
                                panel_diagnostics,
                                hop_started_at.elapsed().as_millis() as u64,
                                total_hops as u32,
                                total_hops,
                                max_attempts,
                                distinct_nodes.len(),
                                effective_node_cap,
                                started_at,
                                deadline,
                                &eff_cfg,
                                &mut home_same_account_retries,
                                &mut active_lease,
                                attempt_exit_id.clone(),
                                inbound_proto,
                                Some(&attempt_log),
                            )
                            .await
                            {
                                UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                UnifiedAttemptFailureAction::SwitchToNextNode => {
                                    if uncertain_gemini_turn
                                        && !hard_exclude_nodes.contains(&node.node_key)
                                    {
                                        hard_exclude_nodes.push(node.node_key.clone());
                                    }
                                    let mut snap = make_post_dispatch_log_snap(
                                        Some(up_status.as_u16() as i32),
                                        None,
                                        false,
                                    );
                                    snap.error_details = gem_nonstream_details;
                                    last_attempt_log_snap = Some(snap);
                                    last_attempt_failure = Some(pending);
                                    break;
                                }
                                UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                    if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                        hb.stop();
                                    }
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                    {
                                        clear_gemini_continuation_ids(
                                            self.gemini_tool_continuations(),
                                            None,
                                            attempt_outbound_session_id.as_deref(),
                                            &attempt_continuation_call_ids,
                                        );
                                    }
                                    let mut snap = make_post_dispatch_log_snap(
                                        Some(up_status.as_u16() as i32),
                                        None,
                                        false,
                                    );
                                    snap.error_details = gem_nonstream_details;
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        snap,
                                    );
                                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                }
                            }
                        }
                    }
                } else {
                    // --- Streaming Client (`stream = true`) ---
                    // Native Anthropic SSE bridge (`SseStreamProcessor` + `RawFastPath` /
                    // `StatefulTransform` + `native_handoff_v1`): preserves official Anthropic
                    // SSE frames verbatim byte-for-byte without lossy `FlatStreamEvent` re-encoding.
                    let effective_strict_passthrough =
                        slot_ctx.official_passthrough && !slot_ctx.fixed_official;
                    let mut rust_sse_caps = BTreeSet::new();
                    rust_sse_caps.insert(CompactString::const_new("error_remapper"));
                    rust_sse_caps.insert(CompactString::const_new("tool_id_restore"));
                    rust_sse_caps.insert(CompactString::const_new("tool_name_restore"));
                    rust_sse_caps.insert(CompactString::const_new("slot_rewrite"));
                    rust_sse_caps.insert(CompactString::const_new("persona_mask"));
                    rust_sse_caps.insert(CompactString::const_new("persona_token_hide"));
                    let persona_mask_active = attempt_persona_mask.is_some();
                    let persona_hide_tokens = attempt_persona_hide
                        .as_ref()
                        .filter(|h| h.is_active())
                        .map(|h| h.input_hide.saturating_add(h.cache_hide).max(1))
                        .unwrap_or(0);
                    let raw_sse_eligible = inbound_proto == WireProtocol::Anthropic
                        && upstream_is_sse
                        && matches!(
                            target_channel,
                            TargetChannel::CcNativeCrag
                                | TargetChannel::CcNativeShm
                                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                        )
                        && client_output_limiter.is_none()
                        && !draft.id_map.has_tool_param_rewrites()
                        && !draft.id_map.has_text_path_rewrites()
                        && evaluate_raw_sse_fast_path_parity(&RawSseGateInput {
                            stream: facts.stream,
                            protocol: CompactString::const_new("anthropic.messages"),
                            api_non_anthropic: false,
                            replay_tracking_active: false,
                            slot_rewrite_active: slot_ctx.slot_rewrite_required
                                || !draft.id_map.is_empty(),
                            tool_id_restore_active: slot_ctx.tool_id_seed.is_some()
                                || !draft.id_map.is_empty(),
                            tool_name_restore_active: !draft.id_map.is_empty(),
                            persona_mask_active,
                            persona_hide_tokens,
                            error_remapper_active: !effective_strict_passthrough,
                            strict_passthrough: effective_strict_passthrough,
                            panel_diagnostics,
                            redaction_enabled: draft.id_map.has_redactions(),
                            rust_capabilities: rust_sse_caps,
                        })
                        .eligible;

                    if raw_sse_eligible {
                        let delivery_mode = eff_cfg.delivery_mode;
                        let channel_cap = self.config().stream_channel_capacity.max(8);
                        let (body_tx, body_rx) = mpsc::channel::<Bytes>(channel_cap);
                        let tx_watch = body_tx.clone();
                        let tool_name_restore = draft.id_map.tool_name_restore_map();
                        let tool_id_restore = draft.id_map.tool_id_restore_map();
                        let effective_tool_id_seed = draft
                            .id_map
                            .tool_id_seed()
                            .map(str::to_owned)
                            .or_else(|| slot_ctx.tool_id_seed.as_deref().map(str::to_owned));
                        let remap_errors = !effective_strict_passthrough;
                        let transform_plan = if tool_name_restore.is_empty()
                            && tool_id_restore.is_empty()
                            && !remap_errors
                        {
                            SseTransformPlan::RawFastPath
                        } else {
                            SseTransformPlan::StatefulTransform(SseTransformOptions {
                                tool_name_restore,
                                tool_id_restore,
                                strip_slot_markers: false,
                                remap_errors,
                            })
                        };
                        let sse_cfg = SseProcessorConfig {
                            native_handoff: self.config().native_handoff_v1,
                            strict_passthrough: effective_strict_passthrough,
                            panel_diagnostics,
                            tool_id_seed: effective_tool_id_seed,
                            origin_account_id: Some(slot_ctx.account_id.clone()),
                            persona_hide: attempt_persona_hide.clone(),
                            persona_mask: attempt_persona_mask.clone(),
                            max_response_capture_bytes: if log_cfg.is_debug() {
                                log_cfg.max_debug_body_chars
                            } else {
                                0
                            },
                            defer_pre_commit_frames: true,
                            ..Default::default()
                        };
                        let processor = SseStreamProcessor::with_config(
                            delivery_mode,
                            transform_plan,
                            sse_cfg,
                            body_tx,
                        )
                        .with_cc_identity(cc_identity.cloned());
                        let mut processor_opt = Some(processor);
                        let mut telemetry = RawAttemptTelemetry::default();

                        let mut pre_commit_err: Option<UpstreamStreamError> = None;
                        let mut pre_commit_sse_err: Option<PreCommitSseError> = None;
                        let mut pre_commit_verified_outcome: Option<StreamOutcome> = None;
                        let mut committed_first_byte = false;
                        let mut pre_commit_remainder = None;
                        let tokio_deadline = tokio::time::Instant::from_std(deadline);
                        'pre_commit: loop {
                            let chunk_res = match tokio::time::timeout_at(
                                tokio_deadline,
                                up_stream.next_chunk(),
                            )
                            .await
                            {
                                Ok(Some(res)) => res,
                                Ok(None) => break 'pre_commit,
                                Err(_) => {
                                    pre_commit_err = Some(UpstreamStreamError::new(
                                        crate::error::UpstreamTransportKind::Timeout,
                                        format!(
                                            "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                                        ),
                                    ));
                                    break 'pre_commit;
                                }
                            };
                            match chunk_res {
                                Ok(chunk) => {
                                    // Each line can complete at most one raw SSE frame. Return
                                    // as soon as one is queued: the receiver cannot drain this
                                    // bounded channel until the response has been returned.
                                    telemetry.observe(&chunk, &mut diagnostics);
                                    let mut consumed = 0;
                                    for line in chunk.split_inclusive(|byte| *byte == b'\n') {
                                        let proc_ref = processor_opt
                                            .as_mut()
                                            .expect("processor active during pre_commit");
                                        let push_res = match tokio::time::timeout_at(
                                            tokio_deadline,
                                            proc_ref.push_chunk(line),
                                        )
                                        .await
                                        {
                                            Ok(r) => r,
                                            Err(_) => {
                                                pre_commit_err = Some(UpstreamStreamError::new(
                                                    crate::error::UpstreamTransportKind::Timeout,
                                                    format!(
                                                        "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                                                    ),
                                                ));
                                                break 'pre_commit;
                                            }
                                        };
                                        if let Err(proto_err) = push_res {
                                            if matches!(
                                                &proto_err,
                                                gateway_proto::ProtoError::DownstreamClosed
                                            ) {
                                                if let Some((guard, _)) = active_lease.take() {
                                                    let _ = guard.release_aborted(Some(
                                                        "client_disconnected".into(),
                                                    ));
                                                }
                                                enqueue_client_cancelled_usage_log(
                                                    Some(self.engine().as_ref()),
                                                    self.log_sink(),
                                                    self.observability(),
                                                    &ctx,
                                                    &facts.requested_model,
                                                    Some(upstream_model.as_str()),
                                                    facts.stream,
                                                    log_cfg,
                                                    started_at,
                                                    Some(logged_vm_id.as_str()),
                                                    Some(slot_ctx.account_id.as_str()),
                                                    Some(logged_usage_account_id.as_str()),
                                                    Some(target_channel_via(target_channel)),
                                                    attempt_idx as i32,
                                                    None,
                                                    None,
                                                    None,
                                                    session_id_for_log(
                                                        facts.session_key.as_deref(),
                                                    ),
                                                    session_id_for_log(
                                                        effective_pre_session_id.as_deref(),
                                                    ),
                                                    session_id_for_log(
                                                        attempt_outbound_session_id.as_deref(),
                                                    ),
                                                    attempt_reasoning_effort.clone(),
                                                    session_id_for_log(
                                                        effective_device_id.as_deref(),
                                                    ),
                                                    attempt_has_tools,
                                                );
                                                return Err(GatewayError::Proto(proto_err));
                                            }
                                            let message = proto_err.to_string();
                                            if let Some((guard, _)) = active_lease.take() {
                                                let _ = guard.release_failure(
                                                    ReleaseOutcome::Error,
                                                    FailureReport {
                                                        http_status: 502,
                                                        error_class: ErrorClass::Server5xx,
                                                        error_message: Some(message.clone()),
                                                        quota_headers: quota_hdrs,
                                                        exit_id: attempt_exit_id.clone(),
                                                        ..FailureReport::default()
                                                    },
                                                    None,
                                                );
                                            }
                                            return Err(GatewayError::Upstream(message));
                                        }
                                        consumed += line.len();
                                        if let Some(sse_err) = proc_ref.take_pre_commit_error() {
                                            pre_commit_sse_err = Some(sse_err);
                                            break 'pre_commit;
                                        }
                                        if delivery_mode == SseMode::Realtime
                                            && (proc_ref.is_committed()
                                                || tx_watch.capacity() < channel_cap)
                                        {
                                            committed_first_byte = true;
                                            if consumed < chunk.len() {
                                                pre_commit_remainder =
                                                    Some(chunk.slice(consumed..));
                                            }
                                            break 'pre_commit;
                                        }
                                    }
                                }
                                Err(stream_err) => {
                                    pre_commit_err = Some(stream_err);
                                    break;
                                }
                            }
                        }

                        if delivery_mode == SseMode::Realtime
                            && pre_commit_err.is_none()
                            && pre_commit_sse_err.is_none()
                            && !committed_first_byte
                        {
                            let finish_fut = processor_opt
                                .take()
                                .expect("processor active before EOF finish")
                                .finish();
                            match tokio::time::timeout_at(tokio_deadline, finish_fut).await {
                                Ok(Ok(mut outcome)) => {
                                    if let Some(sse_err) = outcome.pre_commit_error.take() {
                                        pre_commit_sse_err = Some(sse_err);
                                    } else if outcome.error_class.is_some()
                                        || (delivery_mode == SseMode::Verified
                                            && !outcome.terminal_verified)
                                    {
                                        let ec =
                                            outcome.error_class.unwrap_or(ErrorClass::Server5xx);
                                        pre_commit_sse_err = Some(PreCommitSseError {
                                            error_class: ec,
                                            error_type: CompactString::const_new(
                                                "upstream_stream_error",
                                            ),
                                            message: "Upstream stream failed before first substantive event".to_owned(),
                                            status: match ec {
                                                ErrorClass::RateLimit429
                                                | ErrorClass::QuotaExhausted => 429,
                                                ErrorClass::Overloaded529 => 529,
                                                _ => 502,
                                            },
                                        });
                                    } else {
                                        pre_commit_verified_outcome = Some(outcome);
                                    }
                                }
                                Ok(Err(gateway_proto::ProtoError::DownstreamClosed)) => {
                                    if let Some((guard, _)) = active_lease.take() {
                                        let _ = guard
                                            .release_aborted(Some("client_disconnected".into()));
                                    }
                                    enqueue_client_cancelled_usage_log(
                                        Some(self.engine().as_ref()),
                                        self.log_sink(),
                                        self.observability(),
                                        &ctx,
                                        &facts.requested_model,
                                        Some(upstream_model.as_str()),
                                        facts.stream,
                                        log_cfg,
                                        started_at,
                                        Some(logged_vm_id.as_str()),
                                        Some(slot_ctx.account_id.as_str()),
                                        Some(logged_usage_account_id.as_str()),
                                        Some(target_channel_via(target_channel)),
                                        attempt_idx as i32,
                                        None,
                                        None,
                                        None,
                                        session_id_for_log(facts.session_key.as_deref()),
                                        session_id_for_log(effective_pre_session_id.as_deref()),
                                        session_id_for_log(attempt_outbound_session_id.as_deref()),
                                        attempt_reasoning_effort.clone(),
                                        session_id_for_log(effective_device_id.as_deref()),
                                        attempt_has_tools,
                                    );
                                    return Err(GatewayError::Proto(
                                        gateway_proto::ProtoError::DownstreamClosed,
                                    ));
                                }
                                Ok(Err(proto_err)) => {
                                    pre_commit_err = Some(UpstreamStreamError::new(
                                        crate::error::UpstreamTransportKind::Protocol,
                                        proto_err.to_string(),
                                    ));
                                }
                                Err(_) => {
                                    pre_commit_err = Some(UpstreamStreamError::new(
                                        crate::error::UpstreamTransportKind::Timeout,
                                        format!(
                                            "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                                        ),
                                    ));
                                }
                            }
                        }

                        if let Some(sse_err) = pre_commit_sse_err {
                            let pending =
                                pending_from_pre_commit_sse_error(sse_err, quota_hdrs.clone())
                                    .with_sse_timeout_signature(target_channel, true)
                                    .with_codex_account_model_unsupported(target_channel);
                            push_pre_commit_auth_dead_telemetry(
                                self.engine(),
                                &node.node_key,
                                &pending,
                            );
                            let attempt_log = make_attempt_log(
                                &diagnostics,
                                Some(pending.canonical.status as i32),
                                None,
                                "stream",
                                None,
                            );
                            match resolve_unified_pre_commit_failure(
                                &pending,
                                is_home_node,
                                pinned_node_key.is_some(),
                                allow_queue,
                                panel_diagnostics,
                                hop_started_at.elapsed().as_millis() as u64,
                                total_hops as u32,
                                total_hops,
                                max_attempts,
                                distinct_nodes.len(),
                                effective_node_cap,
                                started_at,
                                deadline,
                                &eff_cfg,
                                &mut home_same_account_retries,
                                &mut active_lease,
                                attempt_exit_id.clone(),
                                inbound_proto,
                                Some(&attempt_log),
                            )
                            .await
                            {
                                UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                UnifiedAttemptFailureAction::SwitchToNextNode => {
                                    last_attempt_log_snap = Some(make_post_dispatch_log_snap(
                                        (pending.canonical.status > 0)
                                            .then_some(pending.canonical.status as i32),
                                        None,
                                        false,
                                    ));
                                    last_attempt_failure = Some(pending);
                                    break;
                                }
                                UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        make_post_dispatch_log_snap(
                                            (pending.canonical.status > 0)
                                                .then_some(pending.canonical.status as i32),
                                            None,
                                            false,
                                        ),
                                    );
                                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                }
                            }
                        }

                        if let Some(stream_err) = pre_commit_err {
                            let canonical = CanonicalStreamError {
                                code: CompactString::from(stream_err.kind.code()),
                                message: stream_err.message,
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            };
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical,
                                error_class: stream_err.kind.as_error_class(),
                                retry_after_sec: None,
                                quota_headers: quota_hdrs.clone(),
                                cooldown_scope: None,
                                retry_same_account: true,
                                wording_only_ban: false,
                                upstream_reason: None,
                                action_url: None,
                                html_or_edge_403: false,
                                quota_exhausted_confirmed: None,
                                auth_dead: false,
                                auth_dead_reason: None,
                            };
                            let attempt_log = make_attempt_log(
                                &diagnostics,
                                Some(up_status.as_u16() as i32),
                                None,
                                "stream",
                                None,
                            );
                            match resolve_unified_pre_commit_failure(
                                &pending,
                                is_home_node,
                                pinned_node_key.is_some(),
                                allow_queue,
                                panel_diagnostics,
                                hop_started_at.elapsed().as_millis() as u64,
                                total_hops as u32,
                                total_hops,
                                max_attempts,
                                distinct_nodes.len(),
                                effective_node_cap,
                                started_at,
                                deadline,
                                &eff_cfg,
                                &mut home_same_account_retries,
                                &mut active_lease,
                                attempt_exit_id.clone(),
                                inbound_proto,
                                Some(&attempt_log),
                            )
                            .await
                            {
                                UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                UnifiedAttemptFailureAction::SwitchToNextNode => {
                                    last_attempt_log_snap = Some(make_post_dispatch_log_snap(
                                        Some(up_status.as_u16() as i32),
                                        None,
                                        false,
                                    ));
                                    last_attempt_failure = Some(pending);
                                    break;
                                }
                                UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                    if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                        hb.stop();
                                    }
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                    {
                                        clear_gemini_continuation_ids(
                                            self.gemini_tool_continuations(),
                                            None,
                                            attempt_outbound_session_id.as_deref(),
                                            &attempt_continuation_call_ids,
                                        );
                                    }
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        make_post_dispatch_log_snap(
                                            Some(up_status.as_u16() as i32),
                                            None,
                                            false,
                                        ),
                                    );
                                    return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                }
                            }
                        }

                        if let Some((ch, mut commit)) = pending_sanitizer_commit.take() {
                            self.sanitizer_prefix_cache()
                                .lock()
                                .unwrap()
                                .confirm_for_channel(ch, &mut commit, self.engine().now_ms(), None);
                        }
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        let (lease_guard, _) = active_lease.take().expect("active lease present");
                        let _ = lease_guard.commit();
                        let raw_first_byte_ms = started_at.elapsed().as_millis() as i64;
                        inflight_guard.update_phase(|m| {
                            m.phase = CompactString::const_new("streaming");
                            m.ttft_ms = Some(raw_first_byte_ms);
                        });

                        let mut resp_headers = HeaderMap::new();
                        resp_headers.insert(
                            CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream; charset=utf-8"),
                        );
                        resp_headers.insert(
                            HeaderName::from_static("cache-control"),
                            HeaderValue::from_static("no-cache"),
                        );

                        let auth_store = Arc::clone(self.auth_store());
                        let log_sink = Arc::clone(self.log_sink());
                        let pre_dispatch = Arc::clone(self.pre_dispatch());
                        let price_catalog = Arc::clone(self.price_catalog());
                        let observability = self.observability().cloned();
                        let log_engine = Arc::clone(self.engine());
                        let ctx_clone = ctx.clone();
                        let inbound_clone = Arc::clone(&parsed_inbound);
                        let req_model_str = facts.requested_model.clone();
                        let up_model_str = upstream_model.clone();
                        let slot_id_str = node.node_id.to_string();
                        let acct_id_str = slot_ctx.account_id.to_string();
                        let outbound_epoch_str = attempt_outbound_epoch.clone();
                        let jev_state_clone = jev_state.clone();
                        let client_session_clone = effective_client_session_id.clone();
                        let resume_session_key_clone = (!is_official_aux
                            && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens)
                            .then(|| facts.session_key.clone())
                            .flatten();
                        let scheduler_session_clone =
                            effective_pre_session_id.as_ref().map(|s| s.to_string());
                        let outbound_session_clone = attempt_outbound_session_id.clone();
                        let device_id_clone = effective_device_id.as_ref().map(|s| s.to_string());
                        let reasoning_effort_clone = attempt_reasoning_effort.clone();
                        let attempt_count_val = attempt_idx as i32;
                        let attempt_no_val = total_hops as i32;
                        if let Some(identity) = cc_identity {
                            identity.restore_headers(
                                &up_headers,
                                diagnostics.cc_echo_headers,
                                &mut resp_headers,
                            );
                        }
                        let mut stream_diagnostics = diagnostics;
                        let attempt_started_ms_val = hop_started_ms;
                        let queue_wait_ms_val = attempt_queue_wait_ms;
                        let scheduling_ms_val = attempt_scheduling_ms;
                        let req_service_tier_clone = get_raw_body_json().and_then(|v| {
                            v.get("service_tier")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                        let selected_node_key = node.node_key.clone();
                        let resp_headers_for_debug = resp_headers.clone();
                        let mut raw_outbound_capture = attempt_outbound_capture;
                        let raw_persona_hide = attempt_persona_hide;
                        let risk_principal = RiskPrincipal::for_api_key(
                            &ctx.api_key,
                            resolve_risk_session_id(
                                &ctx.headers,
                                effective_pre_session_id.as_ref(),
                                facts.session_key.as_deref(),
                            ),
                            effective_device_id.clone(),
                            ctx.client_ip.clone(),
                        );

                        let raw_keepalive_interval_ms = gateway_proto::stream_keepalive_ms(
                            Some(&routing_snap.raw),
                            Some(15_000),
                        );
                        let keepalive_protocol = ctx.endpoint_kind.log_protocol();
                        let keepalive_ua = ctx
                            .headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        let hb_engine = Arc::clone(self.engine());
                        let stream_inflight = inflight_token.clone();
                        let raw_logged_vm_id = logged_vm_id.clone();
                        let raw_logged_usage_account_id = logged_usage_account_id.clone();
                        tokio::spawn(async move {
                            let _stream_inflight = stream_inflight;
                            let mut inflight_guard = inflight_guard;
                            let emit_raw_cancelled = |stream_diagnostics: &AttemptDiagnostics| {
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
                                );
                            };
                            let (outcome, truncated_resp_cap) = if let Some(done_outcome) =
                                pre_commit_verified_outcome
                            {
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
                                    let mut keepalive =
                                        StreamKeepalive::new(raw_keepalive_interval_ms);
                                    let mut lease_heartbeat = tokio::time::interval(
                                        stream_lease_heartbeat_interval(hb_engine.lease_ttl_ms()),
                                    );
                                    lease_heartbeat.set_missed_tick_behavior(
                                        tokio::time::MissedTickBehavior::Delay,
                                    );
                                    let _ = lease_heartbeat.tick().await;

                                    loop {
                                        let chunk = keepalive
                                            .wait_for_chunk(
                                                up_stream.next_chunk(),
                                                &tx_watch,
                                                &mut lease_heartbeat,
                                                || {
                                                    let _ = hb_engine.heartbeat(HeartbeatRequest {
                                                        controller_epoch: CompactString::default(),
                                                        lease_ids: vec![
                                                            lease_guard.lease_id().clone(),
                                                        ],
                                                    });
                                                },
                                                KeepaliveTarget::Raw(
                                                    &mut processor,
                                                    keepalive_protocol,
                                                    &keepalive_ua,
                                                ),
                                            )
                                            .await;
                                        match chunk {
                                            Err(()) => {
                                                drop(up_stream);
                                                let _ = lease_guard.release_aborted(Some(
                                                    "client_disconnected".into(),
                                                ));
                                                emit_raw_cancelled(&stream_diagnostics);
                                                return;
                                            }
                                            Ok(Some(Ok(chunk))) => {
                                                telemetry.observe(&chunk, &mut stream_diagnostics);
                                                if let Err(error) =
                                                    keepalive.push_raw(&mut processor, &chunk).await
                                                {
                                                    protocol_error = Some(error);
                                                    break;
                                                }
                                            }
                                            Ok(Some(Err(_))) => {
                                                truncated = true;
                                                break;
                                            }
                                            Ok(None) => break,
                                        }
                                    }
                                }

                                if truncated {
                                    (None, processor.take_captured_response())
                                } else {
                                    let finish_result = match protocol_error {
                                        Some(error) => Err(error),
                                        None => processor.finish().await,
                                    };
                                    match finish_result {
                                        Ok(outcome)
                                            if delivery_mode == SseMode::Verified
                                                && (!outcome.terminal_verified
                                                    || outcome.error_class.is_some()) =>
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
                                                emit_raw_cancelled(&stream_diagnostics);
                                                return;
                                            }
                                            let exit_id = lease_guard.exit_id().map(str::to_owned);
                                            let _ = lease_guard.release_failure(
                                                ReleaseOutcome::Error,
                                                FailureReport {
                                                    http_status: 502,
                                                    error_class: outcome.error_class
                                                        .unwrap_or(ErrorClass::Server5xx),
                                                    error_message: Some(
                                                        "Upstream stream ended without verified completion"
                                                            .to_owned(),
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
                                            let _ = lease_guard.release_aborted(Some(
                                                "client_disconnected".into(),
                                            ));
                                            emit_raw_cancelled(&stream_diagnostics);
                                            return;
                                        }
                                        Err(error) => {
                                            let exit_id = lease_guard.exit_id().map(str::to_owned);
                                            let _ = lease_guard.release_failure(
                                                ReleaseOutcome::Error,
                                                FailureReport {
                                                    http_status: 502,
                                                    error_class: ErrorClass::Server5xx,
                                                    error_message: Some(error.to_string()),
                                                    quota_headers: quota_hdrs,
                                                    exit_id,
                                                    ..FailureReport::default()
                                                },
                                                None,
                                            );
                                            return;
                                        }
                                    }
                                }
                            };
                            let truncated = outcome.is_none();

                            let mut usage = FlatUsage::default();
                            let mut saw_refusal = false;
                            let mut raw_stop_details_category: Option<CompactString> = None;
                            let mut stream_err_class = None;
                            let mut observed_service_tier: Option<String> = None;
                            if let Some(ref out) = outcome {
                                usage.input_tokens = Some(out.usage.input_tokens);
                                usage.output_tokens = Some(out.usage.output_tokens);
                                usage.cache_read_input_tokens =
                                    Some(out.usage.cache_read_input_tokens);
                                usage.cache_creation_input_tokens =
                                    Some(out.usage.cache_creation_input_tokens);
                                usage.cache_creation_5m_tokens = out.cache_creation_5m_tokens;
                                usage.cache_creation_1h_tokens = out.cache_creation_1h_tokens;
                                observed_service_tier =
                                    out.service_tier.as_deref().map(str::to_owned);
                                saw_refusal = out
                                    .stop_reason
                                    .as_deref()
                                    .is_some_and(|s| s.eq_ignore_ascii_case("refusal"));
                                raw_stop_details_category = out.stop_details_category.clone();
                                stream_err_class = out.error_class;
                            }
                            if !truncated
                                && stream_err_class.is_none()
                                && let Some(read) = pending_read
                            {
                                read.finish(usage);
                            }
                            if let Some(ref hide_cfg) = raw_persona_hide {
                                apply_persona_hide_to_flat_usage(&mut usage, hide_cfg);
                            }

                            if saw_refusal && !is_auto_mode_classifier {
                                let refusal_marker = if raw_stop_details_category
                                    .as_deref()
                                    .is_some_and(|c| c.eq_ignore_ascii_case("reasoning_extraction"))
                                {
                                    "refusal:reasoning_extraction"
                                } else {
                                    "refusal"
                                };
                                let recorded_ban = pre_dispatch
                                    .record_upstream_400_refusal_or_session_ban(
                                        &risk_principal,
                                        ctx_clone.request_id.as_str(),
                                        200,
                                        None,
                                        "",
                                        Some(refusal_marker),
                                    )
                                    .await
                                    .ok()
                                    .flatten();
                                if pre_dispatch.has_vm2_engine() {
                                    let allow_device_ban = refusal_marker
                                        != "refusal:reasoning_extraction"
                                        || recorded_ban
                                            .as_ref()
                                            .is_some_and(|b| b.scope == "device");
                                    let refusal_body =
                                        inbound_clone.raw_json().unwrap_or(&Value::Null);
                                    let refusal_hdrs =
                                        flatten_headers_lowercase(&ctx_clone.headers);
                                    let _ = pre_dispatch
                                        .remember_upstream_refusal_body(
                                            &UpstreamRefusalRememberInput {
                                                inbound_json: refusal_body,
                                                headers: &refusal_hdrs,
                                                request_id: ctx_clone.request_id.as_str(),
                                                http_status: 200,
                                                error_code: None,
                                                error_message: "",
                                                stop_reason: Some(refusal_marker),
                                                device_trusted: ctx_clone
                                                    .api_key
                                                    .trusts_inbound_device_id()
                                                    && allow_device_ban,
                                                is_auto_mode_classifier,
                                            },
                                        )
                                        .await;
                                }
                            }

                            if truncated || stream_err_class.is_some() {
                                let exit_id = lease_guard.exit_id().map(str::to_owned);
                                let _ = lease_guard.release_failure(
                                    ReleaseOutcome::Error,
                                    FailureReport {
                                        http_status: 502,
                                        error_class: stream_err_class
                                            .unwrap_or(ErrorClass::Server5xx),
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
                                // 12-17 A2：成功流把原生泵实测首字节（非流式=整段时长）交给质量档
                                let _ = lease_guard.release_ok(
                                    Some(raw_first_byte_ms.max(0) as u64),
                                    None,
                                    quota_hdrs,
                                );
                            }

                            let mut extra_billing = ExtraBillingUsage::default();
                            if let Some(ref out) = outcome {
                                if out.web_search_requests > 0 {
                                    extra_billing.web_search_requests = out.web_search_requests;
                                }
                                if let Some(ref iters) = out.usage_iterations {
                                    let synth_usage = json!({ "iterations": iters });
                                    let adv = advisor_usage_from_iterations_json(&synth_usage);
                                    if !adv.is_empty() {
                                        extra_billing.advisor_usage_json =
                                            serde_json::to_string(&adv).ok();
                                        extra_billing.advisor_usage = adv;
                                    }
                                }
                            }
                            let eff_service_tier = observed_service_tier.or(req_service_tier_clone);
                            let total_ms = started_at.elapsed().as_millis() as i64;
                            let stop_reason = outcome
                                .as_ref()
                                .and_then(|o| o.stop_reason.as_deref())
                                .map(str::to_owned);
                            let final_state = if truncated || stream_err_class.is_some() {
                                "incomplete"
                            } else {
                                "verified"
                            };
                            let error_code = if truncated || stream_err_class.is_some() {
                                Some("upstream_stream_error".to_owned())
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
                            let response_capture = sse_resp_cap.map(|cap| {
                                DebugResponseCapture::from_captured_sse(
                                    200,
                                    &resp_headers_for_debug,
                                    cap,
                                )
                            });
                            record_usage_and_billing_standalone(
                                Some(log_engine.as_ref()),
                                &auth_store,
                                &log_sink,
                                &price_catalog,
                                observability.as_ref(),
                                &ctx_clone,
                                inbound_clone.raw_json(),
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
                                    log_cfg,
                                    outbound_capture: raw_outbound_capture,
                                    response_capture,
                                },
                            )
                            .await;
                            inflight_guard.clear_now();
                        });

                        return Ok(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                            status: StatusCode::OK,
                            headers: resp_headers,
                            body_rx,
                            selected_node: Some(selected_node_key),
                        }));
                    }

                    // --- Streaming Client (`stream = true`) with `holdWriter` pre-commit guard ---
                    let hold_res = hold_until_first_stream_commit(
                        &mut diagnostics,
                        &mut up_stream,
                        &mut decoder,
                        upstream_is_sse,
                        &upstream_model,
                        deadline,
                    )
                    .await;

                    let (initial_events, stream_already_eof, mut framer, mut utf8_rem) =
                        match hold_res {
                            Ok(v) => v,
                            Err(err) => {
                                if target_channel == TargetChannel::GoogleAiPlan
                                    && allow_fallback_to_crag
                                    && !auto_fallback_to_crag_used
                                    && !err.is_context_length_exceeded
                                {
                                    tracing::warn!(
                                        request_id = %ctx.request_id,
                                        env_id = %node.node_id,
                                        error = %err.message,
                                        "google_ai_plan pre-commit stream failed; auto-falling back to craggemini on same account"
                                    );
                                    auto_fallback_to_crag_used = true;
                                    target_channel = TargetChannel::GeminiCrag;
                                    continue;
                                }
                                if !panel_diagnostics
                                    && target_channel == TargetChannel::GeminiCrag
                                    && self.pre_dispatch().gemini_429_block_enabled()
                                    && is_gemini_ban_eligible_429_message(
                                        err.status,
                                        Some(err.code.as_str()),
                                        &err.message,
                                    )
                                {
                                    gemini_429_nodes_hit.insert(node.node_key.clone());
                                    if gemini_429_nodes_hit.len() >= 2
                                        || !can_switch_next(distinct_nodes.len())
                                    {
                                        if let Some((guard, _)) = active_lease.take() {
                                            let _ = guard.release_failure(
                                                ReleaseOutcome::Error,
                                                FailureReport {
                                                    http_status: 429,
                                                    error_class: ErrorClass::RateLimit429,
                                                    error_signature: Some(
                                                        "gemini_429_stop_loss".to_owned(),
                                                    ),
                                                    error_message: Some(
                                                        self.pre_dispatch()
                                                            .gemini_429_client_message(),
                                                    ),
                                                    quota_headers: quota_hdrs,
                                                    exit_id: attempt_exit_id.clone(),
                                                    ..FailureReport::default()
                                                },
                                                None,
                                            );
                                        }
                                        let gem_stop_loss_err_text = decoder
                                            .gemini_last_error_json()
                                            .unwrap_or(err.message.as_str());
                                        return Ok(UnifiedExecutionOutcome::Immediate(
                                            self.record_and_render_gemini_429_stop_loss(
                                                inbound_proto,
                                                &ctx,
                                                gemini_ban_session_id.clone(),
                                                effective_device_id.clone(),
                                                &gemini_ban_model,
                                                &gemini_prefix_seed,
                                                err.status,
                                                Some(err.code.as_str()),
                                                gem_stop_loss_err_text,
                                                deadline,
                                                inflight_token.clone(),
                                                gemini_429_stop_loss_ctx!(attempt_outbound_capture),
                                            )
                                            .await,
                                        ));
                                    }
                                }
                                let mut force_non_retryable = false;
                                if target_channel == TargetChannel::GeminiCrag
                                    && matches!(err.status, 429 | 503)
                                    && is_gemini_model_capacity_exhausted(
                                        err.code.as_str(),
                                        &err.message,
                                    )
                                {
                                    gemini_model_capacity_nodes.insert(node.node_key.clone());
                                    let has_fallback_pool =
                                        self.engine().config_snapshot().raw.pools.iter().any(|p| {
                                            (p.id == origin_pool_id || p.slug == origin_pool_id)
                                                && p.fallback_pool_id.is_some()
                                        });
                                    if gemini_model_capacity_nodes.len() >= 2 && !has_fallback_pool
                                    {
                                        force_non_retryable = true;
                                    }
                                }
                                let uncertain_gemini_turn = up_stream.submission_uncertain(&err);
                                if uncertain_gemini_turn {
                                    up_stream.abort_gemini_turn_for_failover().await;
                                }
                                let gem_stream_details = (matches!(
                                    target_channel,
                                    TargetChannel::GeminiCrag
                                        | TargetChannel::GoogleAiPlan
                                        | TargetChannel::ApiDirect(WireProtocol::Gemini)
                                ) && !log_cfg.is_off()
                                    && err.status == 429)
                                    .then(|| {
                                        gemini_429_flavour_details_json(
                                            &mut diagnostics.error_details,
                                            err.status,
                                            Some(err.code.as_str()),
                                            decoder
                                                .gemini_last_error_json()
                                                .unwrap_or(err.message.as_str()),
                                        )
                                    })
                                    .flatten();
                                let mut pending = if matches!(
                                    target_channel,
                                    TargetChannel::GeminiCrag
                                        | TargetChannel::ApiDirect(WireProtocol::Gemini)
                                ) {
                                    PendingAttemptFailure::from_gemini_canonical(
                                        err,
                                        quota_hdrs.clone(),
                                    )
                                } else {
                                    PendingAttemptFailure::from_canonical(
                                        err,
                                        quota_hdrs.clone(),
                                        true,
                                    )
                                    .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                    .with_codex_account_model_unsupported(target_channel)
                                };
                                if uncertain_gemini_turn {
                                    pending.retry_same_account = false;
                                }
                                if force_non_retryable {
                                    pending.canonical.retryable = false;
                                    pending.retry_same_account = false;
                                }
                                push_pre_commit_auth_dead_telemetry(
                                    self.engine(),
                                    &node.node_key,
                                    &pending,
                                );
                                let mut attempt_log = make_attempt_log(
                                    &diagnostics,
                                    Some(up_status.as_u16() as i32),
                                    None,
                                    "stream",
                                    None,
                                );
                                attempt_log.overload = codex_receipt
                                    .and_then(|receipt| receipt.error(&pending.canonical.code));
                                match resolve_unified_pre_commit_failure(
                                    &pending,
                                    is_home_node,
                                    pinned_node_key.is_some(),
                                    allow_queue,
                                    panel_diagnostics,
                                    hop_started_at.elapsed().as_millis() as u64,
                                    total_hops as u32,
                                    total_hops,
                                    max_attempts,
                                    distinct_nodes.len(),
                                    effective_node_cap,
                                    started_at,
                                    deadline,
                                    &eff_cfg,
                                    &mut home_same_account_retries,
                                    &mut active_lease,
                                    attempt_exit_id.clone(),
                                    inbound_proto,
                                    Some(&attempt_log),
                                )
                                .await
                                {
                                    UnifiedAttemptFailureAction::RetrySameSlot => continue,
                                    UnifiedAttemptFailureAction::SwitchToNextNode => {
                                        if uncertain_gemini_turn
                                            && !hard_exclude_nodes.contains(&node.node_key)
                                        {
                                            hard_exclude_nodes.push(node.node_key.clone());
                                        }
                                        let mut snap = make_post_dispatch_log_snap(
                                            Some(up_status.as_u16() as i32),
                                            None,
                                            false,
                                        );
                                        snap.error_details = gem_stream_details;
                                        last_attempt_log_snap = Some(snap);
                                        last_attempt_failure = Some(pending);
                                        break;
                                    }
                                    UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                        let mut snap = make_post_dispatch_log_snap(
                                            Some(up_status.as_u16() as i32),
                                            None,
                                            false,
                                        );
                                        snap.error_details = gem_stream_details;
                                        self.record_terminal_attempt_failure(
                                            &ctx,
                                            &parsed_inbound,
                                            &facts,
                                            log_cfg,
                                            started_at,
                                            &pending,
                                            &resp,
                                            snap,
                                        );
                                        return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                    }
                                }
                            }
                        };

                    // Commit `#3106` sanitizer prefix cache & lease now that upstream yielded valid initial stream frame(s)!
                    if let Some((ch, mut commit)) = pending_sanitizer_commit.take() {
                        self.sanitizer_prefix_cache()
                            .lock()
                            .unwrap()
                            .confirm_for_channel(ch, &mut commit, self.engine().now_ms(), None);
                    }
                    if let Some(hb) = lease_heartbeat_guard.as_mut() {
                        hb.stop();
                    }
                    let (lease_guard, _) = active_lease.take().expect("active lease present");
                    let _ = lease_guard.commit();
                    let generic_first_byte_ms = started_at.elapsed().as_millis() as i64;
                    inflight_guard.update_phase(|m| {
                        m.phase = CompactString::const_new("streaming");
                        m.ttft_ms = Some(generic_first_byte_ms);
                    });

                    let stream_custom_tool_names = shared_flat.effective_custom_tool_names();
                    let stream_namespaced_tools = shared_flat.effective_namespaced_tools();
                    let upstream_service_tier = decoder.upstream_service_tier();
                    let opts = ClientWireOptions {
                        user_agent: ctx
                            .headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(""),
                        service_tier: upstream_service_tier.as_deref(),
                        custom_tool_names: &stream_custom_tool_names,
                        namespaced_tools: &stream_namespaced_tools,
                    };
                    let mut encoder: Box<dyn ClientStreamEncoder> =
                        if let AnyUpstreamDecoder::Anthropic(dec) = &mut decoder
                            && let Some(echo) = dec.take_cc_echo()
                        {
                            let mut enc =
                                gateway_proto::wire::anthropic::AnthropicStreamEncoder::new()
                                    .with_user_agent(opts.user_agent)
                                    .with_cc_echo(echo);
                            enc.set_service_tier(upstream_service_tier);
                            Box::new(enc)
                        } else {
                            build_client_stream_encoder(&ctx.endpoint_kind, opts)
                        };
                    let resp_content_type = encoder.content_type();
                    let mut resp_headers = HeaderMap::new();
                    if let Ok(hv) = HeaderValue::from_str(resp_content_type) {
                        resp_headers.insert(CONTENT_TYPE, hv);
                    }
                    resp_headers.insert(
                        HeaderName::from_static("cache-control"),
                        HeaderValue::from_static("no-cache"),
                    );
                    if target_channel == TargetChannel::GeminiCrag
                        && !is_gemini_compact
                        && decoder
                            .gemini_provider_result_meta()
                            .is_some_and(|m| m.local_tool_drain)
                        && (attempt_continuation_binding.is_some() || has_trailing_tool_results)
                    {
                        resp_headers.insert(
                            HeaderName::from_static("x-vm2api-local-tool-drain"),
                            HeaderValue::from_static("1"),
                        );
                    }

                    let (tx, rx) = mpsc::channel::<Bytes>(self.config().stream_channel_capacity);
                    let id_map = draft.id_map.clone();
                    let prev_store = Arc::clone(self.previous_responses());
                    let gemini_cont_store = Arc::clone(self.gemini_tool_continuations());
                    let gemini_preset_store = Arc::clone(self.gemini_session_presets());
                    let stream_frozen_preset = slot_ctx.persona_preset.clone();
                    let stream_session_acp = session_acp.clone();
                    let stream_is_ephemeral_probe = is_ephemeral_probe;
                    let stream_continuation_binding = attempt_continuation_binding;
                    let stream_continuation_call_ids = attempt_continuation_call_ids.clone();
                    let stream_has_trailing_tool_results = has_trailing_tool_results;
                    let stream_session_id_for_cont = session_id.to_string();
                    let record_prev = inbound_proto == WireProtocol::OpenAiResponses
                        && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesCompact;
                    let base_dirs = response_history_directives(&shared_flat);
                    let base_items = shared_flat.items.clone();
                    let base_tools = shared_flat.tools.clone();
                    let base_custom_call_ids = shared_flat.passthrough.custom_tool_call_ids.clone();
                    let auth_store = Arc::clone(self.auth_store());
                    let log_sink = Arc::clone(self.log_sink());
                    let pre_dispatch = Arc::clone(self.pre_dispatch());
                    let price_catalog = Arc::clone(self.price_catalog());
                    let observability = self.observability().cloned();
                    let log_engine = Arc::clone(self.engine());
                    let ctx_clone = ctx.clone();
                    let inbound_clone = Arc::clone(&parsed_inbound);
                    let req_model_str = facts.requested_model.clone();
                    let up_model_str = upstream_model.clone();
                    let slot_id_str = node.node_id.to_string();
                    let acct_id_str = slot_ctx.account_id.to_string();
                    let outbound_epoch_str = attempt_outbound_epoch.clone();
                    let jev_state_clone = jev_state.clone();
                    let client_session_clone = facts.session_key.clone();
                    let resume_session_key_clone = (!is_official_aux
                        && ctx.endpoint_kind != InboundEndpointKind::AnthropicCountTokens)
                        .then(|| facts.session_key.clone())
                        .flatten();
                    let scheduler_session_clone =
                        effective_pre_session_id.as_ref().map(|s| s.to_string());
                    let outbound_session_clone = attempt_outbound_session_id.clone();
                    let device_id_clone = effective_device_id.as_ref().map(|s| s.to_string());
                    let reasoning_effort_clone = attempt_reasoning_effort.clone();
                    let attempt_count_val = attempt_idx as i32;
                    let attempt_no_val = total_hops as i32;
                    if let Some(identity) = cc_identity {
                        identity.restore_headers(
                            &up_headers,
                            diagnostics.cc_echo_headers,
                            &mut resp_headers,
                        );
                    }
                    let mut stream_diagnostics = diagnostics;
                    let attempt_started_ms_val = hop_started_ms;
                    let queue_wait_ms_val = attempt_queue_wait_ms;
                    let scheduling_ms_val = attempt_scheduling_ms;
                    let initial_service_tier = decoder
                        .upstream_service_tier()
                        .map(|s| s.to_string())
                        .or_else(|| {
                            get_raw_body_json().and_then(|v| {
                                v.get("service_tier")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                        });
                    let selected_node_key = node.node_key.clone();
                    let resp_headers_for_debug = resp_headers.clone();
                    let stream_outbound_capture = attempt_outbound_capture;
                    let generic_persona_mask = attempt_persona_mask;
                    let generic_persona_hide = attempt_persona_hide;
                    let risk_principal = RiskPrincipal::for_api_key(
                        &ctx.api_key,
                        effective_pre_session_id
                            .clone()
                            .or_else(|| facts.session_key.as_deref().map(CompactString::from)),
                        effective_device_id.clone(),
                        ctx.client_ip.clone(),
                    );

                    let conv_keepalive_interval_ms =
                        gateway_proto::stream_keepalive_ms(Some(&routing_snap.raw), Some(15_000));
                    let hb_engine = Arc::clone(self.engine());
                    let stream_inflight = inflight_token.clone();
                    let conv_logged_vm_id = logged_vm_id.clone();
                    let conv_logged_usage_account_id = logged_usage_account_id.clone();
                    let crag_output_limit_cancel: Option<(
                        Arc<CragUdsClient>,
                        Arc<VmRuntimeRecord>,
                    )> = (target_channel == TargetChannel::CcNativeCrag)
                        .then(|| {
                            vm_rec
                                .as_ref()
                                .map(|v| (Arc::clone(self.crag_client()), Arc::clone(v)))
                        })
                        .flatten();
                    tokio::spawn(async move {
                        let _stream_inflight = stream_inflight;
                        let mut up_stream = Some(up_stream);
                        let mut inflight_guard = inflight_guard;
                        let emit_conv_cancelled =
                            |stream_diagnostics: &AttemptDiagnostics, ft_ms: Option<i64>| {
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
                                );
                            };
                        let mut debug_resp_tap = log_cfg.is_debug().then(|| {
                            DebugResponseCapture::new(
                                200,
                                &resp_headers_for_debug,
                                log_cfg.max_debug_body_chars,
                            )
                        });
                        let mut restorer = SseRedactionRestorer::new();
                        let mut mask_state =
                            GenericStreamMaskState::new(generic_persona_mask, generic_persona_hide);
                        let mut usage = FlatUsage::default();
                        let mut extra_billing = ExtraBillingUsage::default();
                        let mut collector = record_prev.then(FlatResultCollector::new);
                        let mut truncated = false;
                        let mut saw_error_event = false;
                        let mut stream_error_code = None;
                        let mut transport_error = None;
                        let mut saw_refusal = false;
                        let mut first_token_ms: Option<i64> = None;
                        let mut observed_stop_reason: Option<String> = None;

                        observe_stream_events_for_log(
                            &initial_events,
                            started_at,
                            &mut first_token_ms,
                            &mut observed_stop_reason,
                            &mut stream_error_code,
                        );
                        // Quality stats need the TTFT of *successful* streams (12-17 A2). The
                        // node's release is consumed further down, so capture first-byte here;
                        // `first_token_ms` stays None for error/truncated streams -> fall back to
                        // the end-of-stream elapsed time so the sample is never silently dropped.
                        let first_byte_ms_early = first_token_ms.map(|ms| ms.max(0) as u64);
                        let release_ttft_ms = || {
                            first_byte_ms_early.or(Some(started_at.elapsed().as_millis() as u64))
                        };

                        if let Some(iters) = decoder.usage_iterations() {
                            let owned = iters.to_vec();
                            encoder.set_usage_iterations(Some(owned.clone()));
                            if let Some(col) = collector.as_mut() {
                                col.set_usage_iterations(Some(owned));
                            }
                        }
                        let first_bytes = encode_stream_events(
                            initial_events,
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
                        );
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
                                if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact
                                {
                                    clear_gemini_continuation_ids(
                                        &gemini_cont_store,
                                        decoder
                                            .gemini_provider_result_meta()
                                            .and_then(|m| m.conversation_id.as_deref()),
                                        outbound_session_clone.as_deref(),
                                        &stream_continuation_call_ids,
                                    );
                                }
                                let _ =
                                    lease_guard.release_aborted(Some("client_disconnected".into()));
                                emit_conv_cancelled(&stream_diagnostics, first_token_ms);
                                return;
                            }
                        }

                        if !stream_already_eof && !limiter_triggered {
                            let mut keepalive = StreamKeepalive::new(conv_keepalive_interval_ms);
                            let mut lease_heartbeat = tokio::time::interval(
                                stream_lease_heartbeat_interval(hb_engine.lease_ttl_ms()),
                            );
                            lease_heartbeat
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            let _ = lease_heartbeat.tick().await;

                            loop {
                                let chunk = keepalive
                                    .wait_for_chunk(
                                        async {
                                            match up_stream.as_mut() {
                                                Some(s) => s.next_chunk().await,
                                                None => None,
                                            }
                                        },
                                        &tx,
                                        &mut lease_heartbeat,
                                        || {
                                            let _ = hb_engine.heartbeat(HeartbeatRequest {
                                                controller_epoch: CompactString::default(),
                                                lease_ids: vec![lease_guard.lease_id().clone()],
                                            });
                                        },
                                        KeepaliveTarget::Converted(
                                            encoder.as_mut(),
                                            debug_resp_tap.as_mut(),
                                        ),
                                    )
                                    .await;
                                let Ok(chunk_opt) = chunk else {
                                    up_stream.take();
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                    {
                                        clear_gemini_continuation_ids(
                                            &gemini_cont_store,
                                            decoder
                                                .gemini_provider_result_meta()
                                                .and_then(|m| m.conversation_id.as_deref()),
                                            outbound_session_clone.as_deref(),
                                            &stream_continuation_call_ids,
                                        );
                                    }
                                    let _ = lease_guard
                                        .release_aborted(Some("client_disconnected".into()));
                                    emit_conv_cancelled(&stream_diagnostics, first_token_ms);
                                    return;
                                };
                                match chunk_opt {
                                    Some(Ok(chunk)) => {
                                        let mut raw_evs = Vec::new();
                                        if upstream_is_sse {
                                            let batch =
                                                framer.push_events(&chunk).unwrap_or_else(|_| {
                                                    truncated = true;
                                                    Vec::new()
                                                });
                                            for (ev_name, data) in batch {
                                                stream_diagnostics
                                                    .observe_frame(ev_name.as_deref(), &data);
                                                extra_billing.maybe_merge_raw_str(&data);
                                                if decoder
                                                    .decode_chunk(
                                                        ev_name.as_deref(),
                                                        &data,
                                                        &mut raw_evs,
                                                    )
                                                    .is_err()
                                                {
                                                    truncated = true;
                                                    break;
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
                                                if decoder
                                                    .decode_chunk(None, &s, &mut raw_evs)
                                                    .is_err()
                                                {
                                                    truncated = true;
                                                }
                                            }
                                        }
                                        if let Some(st) = decoder.upstream_service_tier() {
                                            encoder.set_service_tier(Some(st));
                                        }
                                        if let Some(iters) = decoder.usage_iterations() {
                                            let owned = iters.to_vec();
                                            encoder.set_usage_iterations(Some(owned.clone()));
                                            if let Some(col) = collector.as_mut() {
                                                col.set_usage_iterations(Some(owned));
                                            }
                                        }
                                        observe_stream_events_for_log(
                                            &raw_evs,
                                            started_at,
                                            &mut first_token_ms,
                                            &mut observed_stop_reason,
                                            &mut stream_error_code,
                                        );
                                        let out_bytes = encode_stream_events(
                                            raw_evs,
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
                                        );
                                        limiter_triggered = client_output_limiter
                                            .as_ref()
                                            .is_some_and(ClientOutputLimiter::is_triggered);
                                        if limiter_triggered {
                                            if let Some((ref crag_client, ref vm_rec)) =
                                                crag_output_limit_cancel
                                            {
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
                                                let _ = lease_guard.release_aborted(Some(
                                                    "client_disconnected".into(),
                                                ));
                                                emit_conv_cancelled(
                                                    &stream_diagnostics,
                                                    first_token_ms,
                                                );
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
                                        // Upstream TCP/UDS truncated mid-stream (#22 Rule 6):
                                        // NEVER fabricate terminal frame!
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
                            )
                            .await
                            .is_err()
                            {
                                let _ =
                                    lease_guard.release_aborted(Some("client_disconnected".into()));
                                emit_conv_cancelled(&stream_diagnostics, first_token_ms);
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
                                truncated = true;
                            }
                            if let Some(st) = decoder.upstream_service_tier() {
                                encoder.set_service_tier(Some(st));
                            }
                            if let Some(iters) = decoder.usage_iterations() {
                                let owned = iters.to_vec();
                                encoder.set_usage_iterations(Some(owned.clone()));
                                if let Some(col) = collector.as_mut() {
                                    col.set_usage_iterations(Some(owned));
                                }
                            }
                            observe_stream_events_for_log(
                                &tail_evs,
                                started_at,
                                &mut first_token_ms,
                                &mut observed_stop_reason,
                                &mut stream_error_code,
                            );
                            if flush_stream_tail(
                                &tx,
                                tail_evs,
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
                            )
                            .await
                            .is_err()
                            {
                                let _ =
                                    lease_guard.release_aborted(Some("client_disconnected".into()));
                                emit_conv_cancelled(&stream_diagnostics, first_token_ms);
                                return;
                            }
                        }

                        if !truncated
                            && !saw_error_event
                            && let Some(read) = pending_read
                        {
                            read.finish(mask_state.raw_usage);
                        }
                        let mut billed_usage = mask_state.into_billed_usage();
                        if limiter_triggered && usage.output_tokens.is_some() {
                            billed_usage.output_tokens = usage.output_tokens;
                        }
                        usage = billed_usage;

                        if let Some(col) = collector {
                            if let Ok(collected) = col.finish() {
                                let mut full_items = base_items;
                                append_collected_blocks_to_items(
                                    &mut full_items,
                                    &collected.blocks,
                                );
                                let full_custom_ids = collect_response_custom_call_ids(
                                    &base_custom_call_ids,
                                    &stream_custom_tool_names,
                                    &collected,
                                );
                                let full_namespaced_tools = collect_response_namespaced_tools(
                                    &stream_namespaced_tools,
                                    &collected,
                                );
                                prev_store.record_turn(
                                    collected.message_id,
                                    base_dirs,
                                    full_items,
                                    base_tools,
                                    full_custom_ids,
                                    stream_custom_tool_names,
                                    full_namespaced_tools,
                                    scheduler_session_clone.as_deref().map(CompactString::from),
                                );
                            }
                        }

                        if saw_refusal && !is_auto_mode_classifier {
                            let refusal_marker = if decoder
                                .stop_details_category()
                                .as_deref()
                                .is_some_and(|c| c.eq_ignore_ascii_case("reasoning_extraction"))
                                || extra_billing
                                    .stop_details_category
                                    .as_deref()
                                    .is_some_and(|c| c.eq_ignore_ascii_case("reasoning_extraction"))
                            {
                                "refusal:reasoning_extraction"
                            } else {
                                "refusal"
                            };
                            let recorded_ban = pre_dispatch
                                .record_upstream_400_refusal_or_session_ban(
                                    &risk_principal,
                                    ctx_clone.request_id.as_str(),
                                    200,
                                    None,
                                    "",
                                    Some(refusal_marker),
                                )
                                .await
                                .ok()
                                .flatten();
                            if pre_dispatch.has_vm2_engine() {
                                let allow_device_ban = refusal_marker
                                    != "refusal:reasoning_extraction"
                                    || recorded_ban.as_ref().is_some_and(|b| b.scope == "device");
                                let refusal_body = inbound_clone.raw_json().unwrap_or(&Value::Null);
                                let refusal_hdrs = flatten_headers_lowercase(&ctx_clone.headers);
                                let _ = pre_dispatch
                                    .remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
                                        inbound_json: refusal_body,
                                        headers: &refusal_hdrs,
                                        request_id: ctx_clone.request_id.as_str(),
                                        http_status: 200,
                                        error_code: None,
                                        error_message: "",
                                        stop_reason: Some(refusal_marker),
                                        device_trusted: ctx_clone
                                            .api_key
                                            .trusts_inbound_device_id()
                                            && allow_device_ban,
                                        is_auto_mode_classifier,
                                    })
                                    .await;
                            }
                        }

                        if truncated || saw_error_event {
                            let exit_id = lease_guard.exit_id().map(str::to_owned);
                            let _ = lease_guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Server5xx,
                                    quota_headers: quota_hdrs,
                                    exit_id,
                                    ..FailureReport::default()
                                },
                                None,
                            );
                        } else {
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
                            let _ = lease_guard.release_ok(release_ttft_ms(), None, quota_hdrs);
                        }

                        let final_service_tier = decoder
                            .upstream_service_tier()
                            .map(|s| s.to_string())
                            .or(initial_service_tier);
                        let total_ms = started_at.elapsed().as_millis() as i64;
                        let (final_state, error_code) = committed_stream_log_outcome(
                            truncated || saw_error_event,
                            transport_error,
                            stream_error_code.as_deref(),
                        );
                        let effective_outbound_session = decoder
                            .gemini_provider_result_meta()
                            .and_then(|m| m.conversation_id.as_deref())
                            .and_then(|s| session_id_for_log(Some(s)))
                            .or(outbound_session_clone);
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
                            }
                            GeminiTurnLogAction::Normal
                        } else {
                            finalize_gemini_tool_continuation(
                                &gemini_cont_store,
                                target_channel,
                                is_gemini_compact,
                                &acct_id_str,
                                ctx_clone.request_id.as_str(),
                                Some(stream_session_id_for_cont.as_str()),
                                effective_outbound_session.as_deref(),
                                stream_continuation_binding.as_ref(),
                                &stream_continuation_call_ids,
                                stream_has_trailing_tool_results,
                                decoder.gemini_provider_result_meta(),
                                decoder.gemini_observed_tool_calls(),
                                &usage,
                            )
                        };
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
                                record_usage_and_billing_standalone(
                                    Some(log_engine.as_ref()),
                                    &auth_store,
                                    &log_sink,
                                    &price_catalog,
                                    observability.as_ref(),
                                    &ctx_clone,
                                    inbound_clone.raw_json(),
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
                                        overload: codex_receipt.and_then(|receipt| {
                                            receipt.error(stream_error_code.as_deref()?)
                                        }),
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
                                        first_token_ms: first_token_ms
                                            .or(Some(generic_first_byte_ms)),
                                        generation_ms: Some(
                                            total_ms.saturating_sub(generic_first_byte_ms),
                                        ),
                                        final_state,
                                        error_code,
                                        log_cfg,
                                        outbound_capture: stream_outbound_capture,
                                        response_capture: debug_resp_tap,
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
                    });

                    return Ok(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                        status: StatusCode::OK,
                        headers: resp_headers,
                        body_rx: rx,
                        selected_node: Some(selected_node_key),
                    }));
                }
            }

            home_node_key = None;
            pinned_anthropic_cache_ttl = None;
            let hard_exclude_last = last_attempt_failure.as_ref().is_some_and(|f| {
                matches!(
                    f.error_class,
                    ErrorClass::PermanentBan | ErrorClass::AuthError | ErrorClass::Client4xx
                )
            });
            let repeat_exhausted = queue_recovered
                || node_attempt_counts
                    .get(&node.node_key)
                    .copied()
                    .unwrap_or(0)
                    >= 2;
            if hard_exclude_last || repeat_exhausted {
                if !hard_exclude_nodes.contains(&node.node_key) {
                    hard_exclude_nodes.push(node.node_key.clone());
                }
            } else if !transient_tried_nodes.contains(&node.node_key) {
                transient_tried_nodes.push(node.node_key.clone());
            }

            if !can_switch_next(distinct_nodes.len()) {
                break;
            }
        }

        let final_failure = last_attempt_failure.unwrap_or_else(|| {
            PendingAttemptFailure::from_canonical(
                CanonicalStreamError {
                    code: CompactString::const_new("upstream_unavailable"),
                    message: "All candidate upstream slots failed".to_owned(),
                    status: 502,
                    retryable: false,
                    is_context_length_exceeded: false,
                },
                None,
                false,
            )
        });
        let exit_id = active_lease
            .as_ref()
            .and_then(|(_, acq)| self.resolve_exit_id(&acq.selected_node));
        release_active_lease_with_failure(&mut active_lease, &final_failure, exit_id);
        let resp = render_pending_terminal_response(
            inbound_proto,
            &final_failure,
            panel_diagnostics,
            pinned_node_key.is_some(),
        );
        if let Some(snap) = last_attempt_log_snap.take() {
            self.record_terminal_attempt_failure(
                &ctx,
                &parsed_inbound,
                &facts,
                log_cfg,
                started_at,
                &final_failure,
                &resp,
                snap,
            );
        }
        Ok(UnifiedExecutionOutcome::Immediate(resp))
    }
}

#[cfg(test)]
mod tests;
