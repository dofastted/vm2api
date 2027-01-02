//! `unified.rs` — End-to-End 5-Step Unified Flat Normalization Coordinator (`execute_unified`).
//!
//! Connects all 4 client wire protocols (`Anthropic`, `OpenAiChat`, `OpenAiResponses` HTTP+WS,
//! `Gemini`) across all 4 target node types (`ClaudeVm`, `CodexVm`, `GeminiEnv`, `ApiEndpoint`):
//!
//! 1. **Step 1**: `InboundParser::extract_facts` (zero full-history allocation, bounded 8KB tail)
//!    -> Fail-Closed model/pool routing -> `PreDispatchGate` (with live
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

mod attempt_prep;
pub use attempt_prep::model_supports_priority_in_gpt_policy;
mod billing_and_logging;
mod codex_overload;
mod codex_ws_fallback;
mod dispatch;
mod failure_and_retry;
mod foreign_session;
mod gemini_compact;
mod lifecycle;
mod non_stream_finalize;
mod pre_dispatch;
pub(crate) mod quota_reads;
mod refusal;
mod request_prep;
mod response_stream;
mod session_stores;
mod stream_tasks;
// The in-process panel awaits the router in this scope. Keep upstream evidence
// separate from public error rewriting and from local gateway rejections.
tokio::task_local! {
    pub static GEMINI_MODEL_TEST: std::cell::RefCell<Option<serde_json::Value>>;
}

pub fn gemini_test_group(model: &str) -> Option<String> {
    quota_group_for_model(model).map(|s| s.to_string())
}

// Capture before public gateway error rewriting. HTTP errors and a decoded
// first SSE error frame carry the same Google error envelope.
fn gemini_test_error(
    status: StatusCode,
    text: &str,
    class: &crate::quota_headers::UpstreamHttpClassification,
    model_group: Option<&str>,
    now_ms: u64,
) -> serde_json::Value {
    let raw: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let err = raw.get("error").filter(|v| v.is_object()).unwrap_or(&raw);
    let code = err["code"].as_str().unwrap_or(class.reason.as_str());
    let details = err["details"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let reason = err["upstream_reason"]
        .as_str()
        .or_else(|| raw["upstream_reason"].as_str())
        .or_else(|| details.iter().find_map(|d| d["reason"].as_str()))
        .or_else(|| err["status"].as_str())
        .or(class.upstream_reason.as_deref());
    let upstream_status = err["upstream_status"]
        .as_u64()
        .or_else(|| raw["upstream_status"].as_u64())
        .filter(|v| (400..=599).contains(v));
    let status = upstream_status.unwrap_or(u64::from(status.as_u16()));
    let source = if upstream_status.is_some() {
        "upstream_status"
    } else if err["code"] == status {
        "error_code"
    } else if err["status"] == status {
        "status"
    } else {
        "worker_http"
    };
    if matches!(
        class.error_class,
        ErrorClass::KernelBusy | ErrorClass::Transport | ErrorClass::Timeout
    ) || class.reason == "crag_license_denied"
        || (code == "oauth_refresh_failed" && status == 502)
    {
        return serde_json::json!({"error_code":"transport_error", "message":class.reason});
    }
    let (retry_ms, reset_ms, _) =
        crate::quota_headers::parse_body_retry_and_reset_ms(Some(text), now_ms);
    let retry_at = reset_ms
        .filter(|&t| t > now_ms)
        .or_else(|| retry_ms.map(|delay| now_ms.saturating_add(delay)));
    let retry_at = if status == 429 {
        crate::quota_headers::gemini_test_quota_reset_ms(&raw, now_ms)
            .or(retry_at)
            .map(|at| at.min(now_ms.saturating_add(30 * 86_400_000)))
    } else {
        retry_at
    };
    let scoped = status == 429
        && (class.error_class == ErrorClass::QuotaExhausted
            || is_gemini_individual_quota_text(text)
            || details.iter().any(|d| {
                d["metadata"]["model"].is_string()
                    || d["metadata"]["quotaDimensions"]["model"].is_string()
            }));
    serde_json::json!({
        "http_status":status, "error_code":code,
        "upstream_status_source":source,
        "upstream_reason":reason,
        "action_url":class.action_url.as_deref().or_else(|| err["validation_url"].as_str()).or_else(|| err["appeal_url"].as_str()),
        "retry_at_ms":retry_at, "retry_after_sec":class.retry_after_sec,
        "group":if scoped {model_group} else {None}, "html_or_edge_403":class.html_or_edge_403,
    })
}

use codex_overload::{CodexOverload, CodexReceipt};
#[cfg(test)]
use gemini_compact::measure_flat_draft_text_bytes;
use gemini_compact::{is_gemini_compact_overflow_retryable, trim_compact_flat_draft};

use crate::anthropic_rate_limits::has_unified_quota_headers;
use crate::api_direct::{SelectedSubKey, is_api_content_policy_error_text, resolve_upstream_pool};
use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{
    CragDispatchRequest, CragPromptSpec, CragUdsClient, DEFAULT_CRAG_MESSAGES_PATH,
};
use crate::debug_log::{
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, ResolvedRequestLog,
    build_request_debug_row, resolve_request_log,
};
use crate::error::{GatewayError, SubmissionState, UpstreamStreamError};
use crate::failover::{
    CodexAccessRefreshOutcome, FailoverConfig, FailoverRunner, GatewayStreamResponse,
    acquired_with_session_pin, build_session_home_slot_busy_payload, emit_sideband_observability,
    extract_rejected_betas_from_error_body, fable_cooldown_scope, is_zero_execution_slot_busy,
};
use crate::google_ai_plan::{
    GOOGLE_AI_PLAN_UNCERTAIN, GOOGLE_AI_PLAN_UNCERTAIN_MESSAGE, GoogleAiPlanSubmission,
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
    IMAGE_GENERATION_BLOCKED, apply_upstream_attempt_response_telemetry,
    classify_gemini_canonical_error_with_raw, classify_gemini_provider_response,
    classify_gemini_upstream_response, classify_upstream_http_response, is_codex_token_expired_401,
    parse_retry_after_sec, should_failover_header_or_body, to_scheduler_quota_headers,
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
#[cfg(test)]
use gateway_proto::estimate_calibrated_flat_input_tokens;
use gateway_proto::health_probe::{
    HEALTH_VIA_CACHE, HealthProbeConfig, HealthProbeProtocol, PROBE_BLOCK_VIA,
    decide_health_probe_intercept, decide_probe_block_with_cfg, render_health_probe_http_response,
    render_health_probe_ws_frames,
};
use gateway_proto::sse::{SseEventData, Utf8SseFrameDecoder, parse_sse_frame_event};
#[cfg(test)]
use gateway_proto::wire::anthropic::assemble_native_anthropic_message_from_sse_with_id_map;
use gateway_proto::wire::anthropic::{
    assemble_native_anthropic_message_from_sse_with_cipher, detect_warmup_intercept,
    finalize_native_anthropic_json_with_cipher, format_warmup_sse,
    mark_advisor_encrypted_content_invalid, render_anthropic_count_tokens, warmup_mock_message,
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
    evaluate_inbound_gates_from_parts, evaluate_raw_sse_fast_path_parity,
    hide_persona_usage_in_place, is_codex_compaction_request,
    is_count_tokens_enabled as proto_is_count_tokens_enabled, is_official_auxiliary_request,
    is_session_side_call, is_valid_previous_response_id, mask_persona_response_message_in_place,
    mask_persona_response_text, materialize_cached_segment, outbound_session_mode_from_routing,
    resolve_outbound_session_id, resolve_scheduler_session_identity_with_model,
    session_context_discriminator, uuid_from_seed,
};
use gateway_risk::{
    ClaudeAdmissionCheck, ClaudeAdmissionOutcome, ClientClass, GEMINI_429_REFUSAL_REASON,
    GEMINI_429_SESSION_REASON, PreDispatchBodyContext, PreDispatchDecision, PreDispatchInput,
    RiskApplicability, UpstreamRefusalRememberInput, classify_upstream_400_error,
    derive_gemini_prefix_seed_from_json, derive_gemini_stateless_session_id,
    gemini_429_flavour_details, is_gemini_ban_eligible_429, is_gemini_ban_eligible_429_message,
    is_gemini_individual_quota_text, is_gemini_resource_exhausted_429, is_gemini_scope_model,
    is_session_block_refusal_message,
};
use gateway_sanitize::PlatformPreSanitizer;
use gateway_sanitize::anthropic::AnthropicSanitizerConfig;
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
use scheduler_core::health::CODEX_AUDIO_UNSUPPORTED_SIGNATURE;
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

fn siwc_request_has_current_candidate(
    snapshot: &scheduler_core::snapshot::IndexedSnapshot,
    req: &AcquireRequest,
    vms: &[Arc<VmRuntimeRecord>],
    endpoints: &[Arc<ApiEndpointRecord>],
    want_siwc: bool,
    now_ms: u64,
) -> bool {
    let mut pool_id = req.origin_pool_id.clone();
    let mut visited = Vec::with_capacity(3);
    for _ in 0..3 {
        if visited.iter().any(|id: &PoolId| id == pool_id) {
            return false;
        }
        visited.push(pool_id.clone());
        let Ok(pool) = snapshot.resolve_authorized_pool(&pool_id, &req.api_key_scope) else {
            return false;
        };
        for member in &pool.members {
            let Some(node) = snapshot.get_node(member.node_key.as_str()) else {
                continue;
            };
            if !req.api_key_scope.resource_routes.is_empty()
                && !req.api_key_scope.resource_routes.iter().any(|route| {
                    route.pool_id == pool.id && route.node_keys.contains(&member.node_key)
                })
            {
                continue;
            }
            if !scheduler_core::admission::request_matches_static_node(pool, member, node, req) {
                continue;
            }
            match node.node_type {
                NodeType::CodexVm => {
                    let Some(vm) = vms.iter().find(|vm| vm.node_key == node.node_key) else {
                        continue;
                    };
                    if !vm.schedulable {
                        continue;
                    }
                    let has_ordinary_credential = vm.codex_credential_present
                        || (!vm.siwc_present && vm.account_id.is_some());
                    let siwc_available = vm.siwc_present
                        && vm.siwc_enabled
                        && vm.siwc_global_enabled.unwrap_or(true)
                        && vm.siwc_available.unwrap_or(true);
                    if (want_siwc && siwc_available) || (!want_siwc && has_ordinary_credential) {
                        return true;
                    }
                }
                NodeType::ApiEndpoint if !want_siwc => {
                    if snapshot
                        .get_node_rt(node.node_key.as_str())
                        .is_some_and(|rt| !rt.inner.lock().effective_schedulable())
                    {
                        continue;
                    }
                    let Some(endpoint) = endpoints
                        .iter()
                        .find(|ep| ep.node_key == node.node_key || ep.id == member.node_id)
                    else {
                        continue;
                    };
                    let has_available_key = endpoint.api_key_entries.is_empty()
                        || endpoint.api_key_entries.iter().any(|key| {
                            !key.disabled
                                && key.proxy_unavailable.is_none()
                                && key.cooldown_until_ms.is_none_or(|until| until <= now_ms)
                        });
                    if endpoint.enabled && has_available_key {
                        return true;
                    }
                }
                _ => {}
            }
        }
        let Some(next_id) = pool.fallback_pool_id.clone() else {
            return false;
        };
        let Ok(next_pool) = snapshot.resolve_authorized_pool(&next_id, &req.api_key_scope) else {
            return false;
        };
        if !snapshot.fallback_prompt_allowed(pool, next_pool) {
            return false;
        }
        pool_id = next_id;
    }
    false
}

fn credential_lifecycle_provider(target_channel: TargetChannel) -> &'static str {
    match target_channel {
        TargetChannel::CodexOAuth
        | TargetChannel::Siwc
        | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => "openai",
        TargetChannel::GeminiCrag
        | TargetChannel::GoogleAiPlan
        | TargetChannel::ApiDirect(WireProtocol::Gemini) => "gemini",
        TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm
        | TargetChannel::ApiDirect(WireProtocol::Anthropic) => "anthropic",
    }
}

use billing_and_logging::{
    BoundedRefusalRecordOutcome, DispatchedAttemptMeta, ExtraBillingUsage,
    PreCommitRawSseCancelCtx, UnifiedUsageLogMeta, canonical_logged_usage_account_id,
    canonical_logged_vm_id, committed_stream_log_outcome, extract_image_tool_model_from_inbound,
    observe_stream_events_for_log, record_usage_and_billing_standalone, target_channel_auth_method,
    target_channel_via,
};
use failure_and_retry::{
    ATTEMPT_ERROR_DETAIL_MAX_BYTES, AttemptCooldownScope, AttemptDiagnostics,
    Gemini429StopLossLogCtx, LastAttemptLogSnapshot, MAX_ERROR_SNIPPET_BYTES,
    PendingAttemptFailure, RawAttemptTelemetry, UnifiedAttemptFailureAction, UnifiedAttemptLogCtx,
    apply_terminal_upstream_error_relay, classify_retryable_gemini_turn_blocked, correlation_id,
    extract_readable_upstream_error, flatten_headers_lowercase, gemini_429_flavour_details_json,
    has_untried_backup_candidate, insert_gemini_429_flavour_details,
    is_advisor_tool_result_unprocessable_400, is_codex_account_model_unsupported,
    is_gemini_model_capacity_exhausted, is_invalid_encrypted_content_400,
    is_unsatisfiable_schema_400, merge_gemini_lineage_telemetry_for_error,
    observe_sse_billing_frame, pending_from_pre_commit_sse_error,
    preserves_gemini_tool_continuations_on_blocked, push_pre_commit_auth_dead_telemetry_with_hook,
    quota_guard_rejection, release_active_lease_with_failure, render_pending_terminal_response,
    render_wire_error_response, resolve_unified_pre_commit_failure, scheduler_attempt_timings,
    scheduler_wait_ms, selection_notes, should_repair_thinking_signature, truncate_utf8,
    with_no_retry_header,
};
pub use failure_and_retry::{
    CLIENT_POOL_BUSY_MESSAGE, pool_busy_canonical, schedule_busy_retry_after,
    summarize_schedule_error,
};
#[cfg(test)]
use failure_and_retry::{
    emit_unified_pre_commit_attempt, is_invalid_thinking_signature_400,
    push_pre_commit_auth_dead_telemetry, resolve_unified_pre_commit_failure_inner,
};
pub(crate) use lifecycle::{
    ActiveLeaseHeartbeatGuard, KeepaliveTarget, StreamKeepalive, renew_lease,
};
use lifecycle::{
    CancelledUsageBilling, ClientCancelDropGuard, ClientCancelDropState, CommittedCancelAttempt,
    SseCollectionDeadline, UnifiedInflightGuard, enqueue_client_cancelled_usage_log,
};
pub use lifecycle::{
    IMAGE_QUEUE_WAIT_MAX_MS, PreCommitKeepalivePlan, UnifiedIngress, effective_image_deadline_ms,
    effective_image_timeout, effective_pre_commit_deadline_ms, encode_pre_commit_stream_error,
    keepalive_pre_commit_deadline_ms, keepalive_pre_commit_deadline_ms_for_family,
    plan_image_keepalive, plan_pre_commit_keepalive,
};
pub use pre_dispatch::{DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS, selected_scope_account};
pub use request_prep::{
    GeminiTransportOverride, UnifiedExecutionOutcome, UnifiedRequestContext,
    apply_persona_hide_to_flat_usage, build_gemini_waf_config_from_routing,
    build_redactor_from_routing, classify_model_family_and_virtual_pool,
    classify_model_family_for_request, extract_pinned_vm_id, is_count_tokens_enabled,
    is_panel_diagnostics_request, native_interactions_mask_enabled, request_vendor,
    resolve_gemini_transport_override,
};
use request_prep::{
    apply_pool_prompt_policy_to_draft, build_health_probe_target, draft_has_video,
    eager_tool_streaming_enabled, effective_api_direct_cache_ttl, effective_target_model_family,
    estimate_anthropic_large_cold, estimate_value_tokens, extract_inbound_parent_session_id,
    gemini_attempt_is_zero_mode, inbound_body_has_tools, is_verified_client_background,
    pool_chain_supports_model_family, populate_acp_extra_fields, proto_to_ir_cache_ttl,
    resolve_continuing_node_keys_for_family, resolve_effective_prompt_mask_enabled,
    resolve_gemini_target_channel_plan, resolve_pinned_node_key, resolve_proto_cache_ttl,
    resolve_risk_session_id, resolve_slot_prompt_flags, resolve_target_channel,
    resolve_unified_scheduler_identity, run_sanitizer_with_prefix_cache,
    third_party_request_has_zero_cache_signals,
};
pub(crate) use request_prep::{
    codex_kernel_options_from_routing, collect_model_gated_nodes_for_request,
    is_upstream_model_gate_error, keep_pin_on_model_gate_enabled, quota_group_for_model,
    resolve_codex_inbound_model_mapping, resolve_gemini_model_group,
    resolve_legacy_allowed_node_keys_for_request, session_affinity_first_enabled,
    vm_accepts_caller_cwd, vm_crag_body_caps, vm_supports_count_tokens_prompt_spec,
    vm_supports_request_cache_ttl_none,
};
use response_stream::{
    GEMINI_OPENING_GRACE, GenericStreamMaskState, MAX_UPSTREAM_JSON_BYTES, UPSTREAM_EMPTY_REPLY,
    UnifiedRawStream, collect_full_response_from_upstream, encode_stream_events, flush_stream_tail,
    hold_until_first_stream_commit_with_cancel, new_upstream_sse_framer,
    prepare_stream_terminal_frame, sse_frame_is_substantive_progress, valid_utf8_prefix_len,
};
#[cfg(test)]
use response_stream::{decode_upstream_json_events, hold_until_first_stream_commit};
#[cfg(test)]
pub(crate) use session_stores::compute_gemini_items_lineage_digest;
#[cfg(test)]
pub(crate) use session_stores::derive_branched_gemini_conversation_id;
pub(crate) use session_stores::restore_gemini_idless_continuation_call_ids;
pub use session_stores::{
    CodexResponseOwner, GeminiConversationLineageStore, GeminiSessionAcp, GeminiSessionPresetStore,
    GeminiSystemPrefixAffinityStore, GeminiToolContinuationEntry, GeminiToolContinuationStore,
    NonResumableToolContinuationStore, PreviousResponseStore, ResponseMetadata, SessionBrandStore,
    SessionHomePathStore, ToolContinuationBlockReason,
};
pub(crate) use session_stores::{
    DraftToolHistoryValidation, GeminiLineageInflightGuard,
    is_unauthorized_tool_continuation_error, isolate_trailing_branch_tool_call_ids,
    refusal_recovery_grace, stop_reason_denies_tool_continuation, tool_continuation_session_scope,
    validate_gemini_tool_history_strictly_paired,
};
use session_stores::{
    GeminiTurnLogAction, append_collected_blocks_to_items, build_unified_outbound_epoch,
    clear_gemini_continuation_ids, collect_response_custom_call_ids,
    collect_response_namespaced_tools, commit_gemini_tool_continuation,
    continuation_binding_matches_inbound, evaluate_gemini_tool_continuation,
    extract_trailing_tool_result_call_ids, finalize_gemini_tool_continuation,
    lookup_session_last_message_id, normalize_frozen_gemini_preset, record_session_last_message_id,
    resolve_stable_outbound_epoch_generation, response_history_directives, short_hash_12,
    trailing_turn_has_new_user_content,
};

fn siwc_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    value
        .pointer("/error/code")
        .and_then(Value::as_str)
        .or_else(|| value.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
}

fn classify_craggemini_stateful_tool_mismatch_400(
    status: u16,
    code: Option<&str>,
    message: &str,
    raw_error_json: Option<&str>,
) -> Option<&'static str> {
    if status != 400 {
        return None;
    }
    let classify_str = |raw: &str| -> Option<&'static str> {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("tool results do not belong to the requested conversation") {
            Some("tool_results_wrong_conversation")
        } else if lower.contains("unmatched_tool_result") {
            Some("unmatched_tool_result")
        } else if lower.contains("no matching call in this conversation") {
            Some("no_matching_call_in_conversation")
        } else if lower.contains("no matching pending tool") {
            Some("no_matching_pending_tool")
        } else if lower.contains("a tool batch requires exactly one result for each tool_use id") {
            Some("tool_batch_count_mismatch")
        } else {
            None
        }
    };
    classify_str(message)
        .or_else(|| code.and_then(classify_str))
        .or_else(|| raw_error_json.and_then(classify_str))
}

pub use gateway_proto::convert::InboundEndpointKind;

use gateway_proto::convert::{
    ClientWireOptions, ParsedInbound, build_client_response_renderer, build_client_stream_encoder,
    extract_inbound_facts,
};

pub use crate::craggemini_client::GEMINI_FIRST_BYTE_TIMEOUT_CODE;

fn google_plan_uncertain_error(status: u16) -> CanonicalStreamError {
    CanonicalStreamError {
        code: CompactString::const_new(GOOGLE_AI_PLAN_UNCERTAIN),
        message: GOOGLE_AI_PLAN_UNCERTAIN_MESSAGE.to_owned(),
        status: if status == 504 { 504 } else { 502 },
        retryable: false,
        is_context_length_exceeded: false,
    }
}

/// Honors the documented `x-kin-queue: off` header (PROTOCOL.md) by skipping the
/// pool-wide wait queue and home busy-wait. Same-session FIFO serialization is
/// enforced independently in `SchedulerEngine::acquire` and is unaffected.
pub(super) fn header_disables_pool_queue(headers: &HeaderMap) -> bool {
    headers
        .get("x-kin-queue")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|raw| {
            raw.eq_ignore_ascii_case("off")
                || raw == "0"
                || raw.eq_ignore_ascii_case("false")
                || raw.eq_ignore_ascii_case("none")
        })
}

#[cfg(test)]
mod kin_queue_header_tests {
    use super::header_disables_pool_queue;
    use http::{HeaderMap, HeaderValue};

    #[test]
    fn recognizes_x_kin_queue_disable_values() {
        for raw in ["off", "OFF", " Off ", "0", "false", "FALSE", "none"] {
            let mut h = HeaderMap::new();
            h.insert("x-kin-queue", HeaderValue::from_str(raw).unwrap());
            assert!(
                header_disables_pool_queue(&h),
                "expected disabled for {raw:?}"
            );
        }
        for raw in ["on", "1", "true", ""] {
            let mut h = HeaderMap::new();
            h.insert("x-kin-queue", HeaderValue::from_str(raw).unwrap());
            assert!(
                !header_disables_pool_queue(&h),
                "expected enabled for {raw:?}"
            );
        }
        assert!(!header_disables_pool_queue(&HeaderMap::new()));
    }
}

fn is_native_compaction_item(item: &FlatItem) -> bool {
    use gateway_proto::wire::openai_responses::{SELF_COMPACTION_PREFIX, is_compaction_block_type};

    let FlatBlock::Thinking {
        sealed:
            Some(SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload,
            }),
        ..
    } = &item.block
    else {
        return false;
    };
    match payload["type"].as_str() {
        Some("compaction_trigger") => payload.as_object().is_some_and(|fields| fields.len() == 1),
        Some(kind) if is_compaction_block_type(kind) => payload["encrypted_content"]
            .as_str()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.starts_with(SELF_COMPACTION_PREFIX)),
        _ => false,
    }
}

fn previous_response_not_found(protocol: WireProtocol) -> UnifiedExecutionOutcome {
    UnifiedExecutionOutcome::Immediate(write_error_as(
        protocol,
        &CanonicalStreamError {
            code: "previous_response_not_found".into(),
            status: 400,
            message: "Cannot resume the previous response on this slot.".into(),
            retryable: false,
            is_context_length_exceeded: false,
        },
    ))
}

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
        self.execute_unified_with_keepalive(
            ctx,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            pre_commit_keepalive.then(Arc::default),
        )
        .await
    }

    pub async fn execute_unified_with_keepalive(
        &self,
        ctx: UnifiedRequestContext,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        self.execute_unified_with_replay(
            ctx,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            pre_commit_keepalive,
            None,
        )
        .await
    }

    pub async fn execute_unified_with_replay(
        &self,
        ingress: impl Into<UnifiedIngress>,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: Option<Arc<std::sync::atomic::AtomicBool>>,
        ws_replay: Option<ResponseMetadata>,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        self.execute_unified_admitted(
            ingress,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            pre_commit_keepalive,
            ws_replay,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_unified_admitted(
        &self,
        ingress: impl Into<UnifiedIngress>,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: Option<Arc<std::sync::atomic::AtomicBool>>,
        ws_replay: Option<ResponseMetadata>,
        quota_hint_clear: bool,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let ingress = ingress.into();
        let started_at = Instant::now();
        let mut cancel_guard = ClientCancelDropGuard::new(
            Arc::clone(self.engine()),
            Arc::clone(self.log_sink()),
            self.observability().cloned(),
            ingress.context(),
            started_at,
        )
        .with_billing(
            Arc::clone(self.auth_store()),
            Arc::clone(self.price_catalog()),
            inflight_token.clone(),
        );
        // Box the large unified state machine off caller async frames so deep
        // multi-turn callers and Axum handlers stay well within default thread stacks.
        let res = Box::pin(self.execute_unified_inner(
            ingress,
            started_at,
            ingress_started_at,
            ingress_deadline,
            inflight_token,
            pre_commit_keepalive,
            ws_replay,
            quota_hint_clear,
            cancel_guard.state_mut(),
        ))
        .await;
        cancel_guard.disarm();
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_unified_inner(
        &self,
        ingress: UnifiedIngress,
        started_at: Instant,
        ingress_started_at: Option<Instant>,
        ingress_deadline: Option<Instant>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pre_commit_keepalive: Option<Arc<std::sync::atomic::AtomicBool>>,
        ws_replay: Option<ResponseMetadata>,
        quota_hint_clear: bool,
        cancel_state: &mut ClientCancelDropState,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let inbound_proto = ingress.context().endpoint_kind.wire_protocol();
        let (ctx, parsed) = ingress.into_parts();
        tracing::debug!(target: "gateway_dispatch::unified", request_id = %ctx.request_id);

        let pre_dispatch::PreDispatchIngressState {
            parsed_inbound,
            facts,
            routing_snap,
            log_cfg,
            panel_diagnostics,
            codex_mapped_model,
            model_family,
            exclude_gemini_accounts,
            gemini_transport_override,
            gap_client,
            gap_config,
            origin_pool_id,
            effective_device_id,
            machine_id,
            inbound_body_json_arc,
            caller_identity,
            is_auxiliary_or_side_call,
            previous_metadata,
            has_raw_previous_id,
            effective_pre_session_id,
            effective_legacy_session_id,
            effective_client_session_id,
            effective_session_id_source,
            effective_parent_session_id,
            is_ephemeral_probe,
            has_stable_scheduler_session,
            continuation_call_ids,
            claude_trailing_tool_ids,
            trailing_tool_result_count,
            has_trailing_tool_results,
            direct_continuation_binding,
            conflicting_continuation_binding,
            gemini_prefix_seed,
            gemini_owner_scope_str,
            gemini_ban_model,
            gemini_ban_session_id,
            gemini_system_prefix_key,
            mut pending_context_baseline,
        } = match self
            .run_pre_dispatch_ingress(
                &ctx,
                inbound_proto,
                parsed,
                started_at,
                cancel_state,
                ws_replay,
            )
            .await?
        {
            pre_dispatch::PreDispatchIngressOutcome::ShortCircuit(outcome) => return Ok(outcome),
            pre_dispatch::PreDispatchIngressOutcome::Continue(state) => *state,
        };
        tracing::debug!(target: "gateway_dispatch::parsed", request_id = %ctx.request_id);
        let has_previous_response_id = has_raw_previous_id || previous_metadata.is_some();
        let get_raw_body_json = || -> Option<Arc<Value>> { parsed_inbound.raw_json_arc() };
        let inbound_body_json: &Value = inbound_body_json_arc.as_deref().unwrap_or(&Value::Null);
        let effective_routing_model = codex_mapped_model
            .as_deref()
            .unwrap_or(facts.requested_model.as_str());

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
                session_id: session_id_for_log(effective_client_session_id.as_deref())
                    .map(CompactString::from),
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

        let pre_dispatch::PreDispatchGateReady {
            is_auto_mode_classifier,
            eff_cfg,
            account_cap,
            max_switches,
            keepalive_stream,
            eff_deadline_ms,
            local_deadline,
            deadline,
            mut pre_input,
            zero_inject,
        } = match self.evaluate_unified_admission(pre_dispatch::PreDispatchGateInput {
            ctx: &ctx,
            facts: &facts,
            routing_snap: &routing_snap,
            inbound_proto,
            model_family,
            log_cfg,
            panel_diagnostics,
            origin_pool_id: &origin_pool_id,
            effective_pre_session_id: effective_pre_session_id.as_ref(),
            effective_device_id: effective_device_id.as_ref(),
            gemini_ban_session_id: gemini_ban_session_id.as_ref(),
            inbound_body_json,
            started_at,
            ingress_started_at,
            ingress_deadline,
            pre_commit_keepalive: pre_commit_keepalive.is_some(),
        }) {
            pre_dispatch::PreDispatchGateOutcome::ShortCircuit(outcome) => return Ok(outcome),
            pre_dispatch::PreDispatchGateOutcome::Continue(ready) => *ready,
        };
        let exempt_refusal_writeback = is_auto_mode_classifier
            || is_verified_client_background(
                inbound_body_json,
                facts.client_origin.is_verified_official_cc(),
            );
        tracing::debug!(target: "gateway_dispatch::gated", request_id = %ctx.request_id);

        // Lives until this function returns; streaming tasks keep it through `inflight_token`.
        let mut traffic_guard: Option<Arc<gateway_risk::PreflightConcurrencyGuard>> = None;
        // Set at most once, so a downgraded request is reselected once and never reviewed again.
        let jev_downgrade: std::sync::OnceLock<pre_dispatch::JevDowngrade> =
            std::sync::OnceLock::new();
        let mut jev_state: Option<String> = None;
        // Platform whose review this request already passed, with the audit it left.
        let mut reviewed: Option<(&'static str, Option<String>)> = None;

        // Step 1e: All token-counting endpoints short-circuit locally before scheduling.
        if ctx.endpoint_kind.is_count_tokens() {
            return self.render_local_count_tokens(
                &parsed_inbound,
                &ctx,
                inbound_proto,
                model_family,
            );
        }

        // Prepare shared lazy `Arc<NormalizedFlatRequest>` holder (parsed at most ONCE across all attempts).
        let pre_dispatch::UnifiedLoopPolicy {
            redaction_enabled,
            native_redactor,
            gemini_waf_cfg,
            official_cc_passthrough_enabled,
            global_persona_preset,
            materialize_images_cfg,
            session_id,
            ciphertext_scope,
            codex_slot_pin,
            pinned_node_key,
            effective_node_cap,
            max_attempts,
            codex_skip_session_gate,
            derived_skip_session_gate,
            keep_pin_on_model_gate,
            session_affinity_first,
            anthropic_prompt_risk,
            quota_turn,
            gemini_quota_group,
            gemini_model_group,
            gap_canonical_model,
            sched_model,
            scheduler_request_id,
            turn_sessions,
        } = match self
            .prepare_unified_loop_policy(pre_dispatch::UnifiedLoopPolicyInput {
                ctx: &ctx,
                previous_metadata: previous_metadata.as_ref(),
                has_previous_response_id,
                parsed_inbound: &parsed_inbound,
                facts: &facts,
                routing_snap: &routing_snap,
                inbound_proto,
                model_family,
                gemini_transport_override,
                origin_pool_id: &origin_pool_id,
                effective_routing_model,
                effective_pre_session_id: effective_pre_session_id.as_ref(),
                effective_session_id_source: effective_session_id_source.as_ref(),
                inbound_body_json,
                panel_diagnostics,
                is_ephemeral_probe,
                has_stable_scheduler_session,
                direct_continuation_conversation_id: direct_continuation_binding
                    .as_ref()
                    .map(|b| b.conversation_id.as_str()),
                account_cap,
                max_switches,
                eff_cfg: &eff_cfg,
            })
            .await
        {
            Ok(policy) => policy,
            Err(outcome) => return Ok(outcome),
        };
        // Reserve once per logical request, outside scheduler attempts and
        // transport retries. The stream task owns the last clone after handoff.
        if scheduler_request_id != ctx.request_id {
            tracing::debug!(target:"gateway_dispatch::identity",
                request_id = %ctx.request_id, scheduler_id = %scheduler_request_id);
        }
        if self.auth_store().requires_request_reservation(&ctx.api_key) {
            let reservation = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                self.auth_store().reserve_for_dispatch(
                    &ctx.api_key.id,
                    &ctx.request_id,
                    &scheduler_request_id,
                    quota_hint_clear,
                ),
            )
            .await;
            match reservation {
                Ok(Ok(Some(store))) => cancel_state.request_store = Some(store),
                denied => {
                    let exhausted = matches!(denied, Ok(Ok(None)));
                    let (status, code, message) = if exhausted {
                        (
                            429,
                            "api_key_quota_exhausted",
                            "API key request quota exhausted",
                        )
                    } else {
                        tracing::warn!("request quota reservation unavailable");
                        (
                            503,
                            "quota_unavailable",
                            "Request quota temporarily unavailable",
                        )
                    };
                    let rendered = write_error_as(
                        inbound_proto,
                        &CanonicalStreamError {
                            code: CompactString::const_new(code),
                            message: message.to_owned(),
                            status,
                            retryable: !exhausted,
                            is_context_length_exceeded: false,
                        },
                    );
                    self.record_inbound_gate_log(
                        &ctx,
                        &facts,
                        log_cfg,
                        effective_device_id.as_deref(),
                        started_at,
                        inbound_body_json,
                        &rendered,
                        UsageLogRow {
                            final_state: Some("blocked".to_owned()),
                            error_code: Some(code.to_owned()),
                            error_message: Some(message.to_owned()),
                            attempt_count: Some(0),
                            ..Default::default()
                        },
                    );
                    return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                }
            }
        }
        let sched_model_owned = sched_model;
        let mut sched_model = sched_model_owned.as_ref();
        let mut shared_flat_opt: Option<Arc<NormalizedFlatRequest>> = None;
        let mut shared_flat_direction: Option<&'static str> = None;
        let mut recorded_inbound_sig_stats = false;
        let mut cached_gpt_model_policy: Option<Option<Value>> = None;
        // The response side of `claude-translation`, set when the rewritten request promised
        // a bilingual transcript: the stream task and the non-streaming finaliser append each
        // block's Chinese segment through it.
        let mut reply_translation: Option<
            std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>,
        > = None;
        let mut distinct_nodes: HashSet<NodeKey> = HashSet::new();
        let mut gemini_429_nodes_hit: HashSet<NodeKey> = HashSet::new();
        // Distinct nodes that answered this request with the Codex account-level "model not
        // supported" wording; a second one stops the failover (see
        // `resolve_unified_pre_commit_failure`).
        let mut account_model_unsupported_nodes: usize = 0;
        let mut node_attempt_counts: HashMap<NodeKey, usize> = HashMap::new();
        let mut hard_exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut transient_tried_nodes: Vec<NodeKey> = Vec::new();
        let mut queue_recovered = false;
        let mut gemini_model_capacity_nodes: HashSet<NodeKey> = HashSet::new();
        let mut gemini_truncated_nodes_hit: HashSet<NodeKey> = HashSet::new();
        let mut gemini_empty_replies = 0usize;
        // Retry only needs the prior destination. Do not duplicate the entire
        // ranked candidate list and exclusion diagnostics on every grant.
        let mut active_lease: Option<(LeaseGuard, scheduler_proto::SelectedNodeInfo)> = None;
        let mut last_attempt_failure: Option<PendingAttemptFailure> = None;
        // Request-scoped monotonic record of the first Gemini tool continuation that reached a
        // potentially state-mutating or binding-invalidating failure, so a subsequent failover
        // hop hitting a pre-submission block cannot mask the need to clear it.
        let mut pending_gemini_continuation_clear: Option<(Option<String>, Vec<String>)> = None;
        // Lives across attempts: at most one WebSocket -> HTTP resend per request.
        let mut codex_http_fallback = codex_ws_fallback::CodexHttpFallback::default();
        let mut last_attempt_log_snap: Option<LastAttemptLogSnapshot> = None;
        let mut home_node_key: Option<NodeKey> = None;
        let mut allow_queue = true;
        let mut home_same_account_retries: usize = 0;
        let mut total_hops: usize = 0;
        let mut pinned_anthropic_cache_ttl: Option<ProtoCacheTtl> = None;
        let mut attempt_model_gated_nodes: Vec<NodeKey> = Vec::new();
        let (input_body, _) =
            gateway_proto::session_identity::unwrap_ws_response_envelope(inbound_body_json);
        let input_audio = model_family == ModelFamily::Openai
            && (previous_metadata
                .as_ref()
                .is_some_and(|meta| meta.input_audio)
                || attempt_prep::request_contains_input_audio(input_body, inbound_proto));
        let siwc_request_requires_ordinary_codex = model_family == ModelFamily::Openai
            && dispatch::siwc_request_requires_ordinary_codex(
                input_body,
                input_audio,
                previous_metadata.is_some(),
            );
        let bound_audio = input_audio
            && (has_previous_response_id
                || effective_parent_session_id.is_some()
                || !crate::codex_uds::extract_referenced_file_ids(input_body).is_empty()
                || extract_trailing_tool_result_call_ids(inbound_proto, input_body).1 > 0);
        let codex_response_owner = previous_metadata
            .as_ref()
            .and_then(|meta| meta.codex_owner.as_ref());
        let mut acq_req_ctx = attempt_prep::AcquireRequestBuildCtx {
            ctx: &ctx,
            facts: &facts,
            inbound_proto,
            model_family,
            origin_pool_id: &origin_pool_id,
            jev_downgrade_pool_id: None,
            panel_diagnostics,
            pinned_node_key: pinned_node_key.as_ref(),
            exclude_gemini_accounts,
            codex_slot_pin: codex_slot_pin.as_ref(),
            codex_response_node: codex_response_owner.map(|owner| &owner.node_key),
            sched_model,
            gap_canonical_model,
            gap_client: gap_client.as_ref(),
            gap_config: &gap_config,
            gemini_transport_override,
            inbound_body_json,
            has_previous_response_id,
            previous_response_expanded: previous_metadata.is_some(),
            input_audio,
            is_ephemeral_probe,
            has_stable_scheduler_session,
            codex_skip_session_gate,
            derived_skip_session_gate,
            scheduler_request_id: &scheduler_request_id,
            machine_id: machine_id.as_ref(),
            session_id: &session_id,
            effective_legacy_session_id: effective_legacy_session_id.as_ref(),
            effective_session_id_source: effective_session_id_source.as_ref(),
            effective_parent_session_id: effective_parent_session_id.as_ref(),
            raw_session_id: effective_client_session_id.as_deref().filter(|id| {
                facts.client_origin.is_verified_official_cc()
                    && effective_session_id_source.as_deref() == Some("subagent")
                    && effective_parent_session_id
                        .as_deref()
                        .is_some_and(|parent| parent != *id)
                    && *id != session_id.as_str()
            }),
            keep_pin_on_model_gate,
            session_affinity_first,
            gemini_quota_group: gemini_quota_group.as_ref(),
            gemini_model_group: gemini_model_group.as_ref(),
            anthropic_prompt_risk,
            quota_turn: quota_turn.as_ref(),
            is_tool_continuation: has_trailing_tool_results
                || has_previous_response_id
                || bound_audio,
            has_trailing_tool_results,
            deadline,
        };
        let no_pool_queue_header = header_disables_pool_queue(&ctx.headers)
            || (model_family == ModelFamily::Gemini
                && ctx
                    .headers
                    .get("x-no-queue")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")));
        let build_acq_req = |acq_req_ctx: &attempt_prep::AcquireRequestBuildCtx<'_>,
                             attempt_no: u32,
                             excluded: Vec<NodeKey>,
                             transient_tried: Vec<NodeKey>,
                             runtime_model_gated: &[NodeKey],
                             disable_queue: bool|
         -> AcquireRequest {
            self.build_unified_acquire_request(
                acq_req_ctx,
                attempt_no,
                excluded,
                transient_tried,
                runtime_model_gated,
                disable_queue,
            )
        };
        if model_family == ModelFamily::Openai
            && let Some(field) = dispatch::siwc_request_capability_error(
                input_body,
                input_audio,
                previous_metadata.is_some(),
            )
        {
            let preview_req = build_acq_req(
                &acq_req_ctx,
                1,
                hard_exclude_nodes.clone(),
                transient_tried_nodes.clone(),
                &attempt_model_gated_nodes,
                no_pool_queue_header,
            );
            let mut siwc_probe_req = preview_req.clone();
            let active_siwc_nodes: HashSet<NodeKey> = self
                .fleet_store()
                .list_vms()
                .into_iter()
                .filter(|vm| {
                    vm.siwc_present
                        && vm.siwc_enabled
                        && vm.siwc_global_enabled.unwrap_or(true)
                        && vm.siwc_available.unwrap_or(true)
                })
                .map(|vm| vm.node_key.clone())
                .collect();
            siwc_probe_req
                .exclude_nodes
                .retain(|node| !active_siwc_nodes.contains(node));
            let vms = self.fleet_store().list_vms();
            let endpoints = self.fleet_store().list_api_endpoints();
            let snapshot = self.engine().config_snapshot();
            let has_active_siwc = siwc_request_has_current_candidate(
                &snapshot,
                &siwc_probe_req,
                &vms,
                &endpoints,
                true,
                self.engine().now_ms(),
            );
            let has_ordinary_codex = siwc_request_has_current_candidate(
                &snapshot,
                &preview_req,
                &vms,
                &endpoints,
                false,
                self.engine().now_ms(),
            );
            if has_active_siwc && !has_ordinary_codex {
                let err = CanonicalStreamError {
                    code: CompactString::from(format!("siwc_unsupported_capability:{field}")),
                    message: format!(
                        "SIWC does not support {field} and no ordinary Codex slot is available"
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

        let heartbeat_sent = || {
            pre_commit_keepalive
                .as_ref()
                .is_some_and(|sent| sent.load(std::sync::atomic::Ordering::Acquire))
        };
        let mut host_wait = crate::craggemini_client::GeminiHostWait::default();
        let mut attempt_idx = 0;
        let mut quota_switch_error = None;
        'attempts: while attempt_idx < max_attempts {
            attempt_idx += 1;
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
            let mut codex_turn = None;
            let (acquired, attempt_allowed_node_keys) = if let Some((prev_guard, prev_acq)) =
                active_lease.take()
            {
                let exit_id = self.resolve_exit_id(&prev_acq);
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
                    if last_attempt_failure
                        .as_ref()
                        .is_some_and(PendingAttemptFailure::is_gemini_model_quota)
                    {
                        break 'attempts;
                    }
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
                        None,
                    );
                    return Err(GatewayError::Schedule(sched_err));
                }
                let next_acq = build_acq_req(
                    &acq_req_ctx,
                    host_wait.scheduler_attempt(attempt_idx as u32),
                    hard_exclude_nodes.clone(),
                    transient_tried_nodes.clone(),
                    &attempt_model_gated_nodes,
                    queue_recovered || no_pool_queue_header,
                );
                let allowed_keys = next_acq.api_key_scope.allowed_node_keys.clone();
                match prev_guard
                    .switch_to_before(
                        fail_report,
                        next_acq,
                        tokio::time::Instant::from_std(deadline),
                    )
                    .await
                {
                    Ok((next, next_guard)) => {
                        active_lease = Some((next_guard, next.selected_node.clone()));
                        (next, allowed_keys)
                    }
                    Err(sched_err) => {
                        if last_attempt_failure
                            .as_ref()
                            .is_some_and(PendingAttemptFailure::is_gemini_model_quota)
                        {
                            quota_switch_error = Some(sched_err);
                            break 'attempts;
                        }
                        if let Some((cid, cids)) = pending_gemini_continuation_clear.take() {
                            clear_gemini_continuation_ids(
                                self.gemini_tool_continuations(),
                                None,
                                cid.as_deref(),
                                &cids,
                            );
                        }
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
                        let guard = quota_guard_rejection(&sched_err);
                        self.record_schedule_rejection(
                            &ctx,
                            &parsed_inbound,
                            &facts,
                            &origin_pool_id,
                            effective_pre_session_id.as_ref(),
                            effective_device_id.as_ref(),
                            started_at,
                            &sched_err,
                            guard.as_ref(),
                        );
                        if let Some(canonical) = guard {
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &canonical,
                            )));
                        }
                        return Err(GatewayError::Schedule(sched_err));
                    }
                }
            } else {
                let acq_req = build_acq_req(
                    &acq_req_ctx,
                    host_wait.scheduler_attempt(attempt_idx as u32),
                    hard_exclude_nodes.clone(),
                    transient_tried_nodes.clone(),
                    &attempt_model_gated_nodes,
                    no_pool_queue_header,
                );
                let allowed_keys = acq_req.api_key_scope.allowed_node_keys.clone();
                let keep_home_eligible = eff_cfg.keep_session_home
                    && model_family != ModelFamily::Gemini
                    && !acq_req.is_admin_diagnostic
                    && !acq_req.is_ephemeral_probe
                    && !acq_req.session_id.is_empty()
                    && acq_req.parent_session_id.is_none()
                    && !codex_skip_session_gate;
                allow_queue = !acq_req.no_queue;
                codex_turn = acq_req_ctx.codex_turn(
                    &acq_req,
                    is_auxiliary_or_side_call || is_auto_mode_classifier,
                );
                tracing::debug!(target: "gateway_dispatch::scheduler_start", request_id = %ctx.request_id);
                match self
                    .engine()
                    .acquire_with_codex_turn(
                        acq_req,
                        tokio::time::Instant::from_std(deadline),
                        codex_turn,
                    )
                    .await
                {
                    Ok(acq) => {
                        tracing::debug!(target: "gateway_dispatch::scheduler_end",
                            node = %acq.selected_node.node_key, lease = %acq.lease_id,
                            request_id = %ctx.request_id, decide_us = acq.explain.decide_us,
                            queue_ms = acq.session_gate_wait_ms.saturating_add(acq.explain.pool_queue_wait_ms.unwrap_or_default()));
                        if keep_home_eligible && acquired_with_session_pin(&acq) {
                            home_node_key = Some(acq.selected_node.node_key.clone());
                        }
                        let guard = LeaseGuard::with_node(
                            Arc::clone(self.engine()),
                            acq.lease_id.clone(),
                            acq.selected_node.node_key.clone(),
                        );
                        active_lease = Some((guard, acq.selected_node.clone()));
                        (acq, allowed_keys)
                    }
                    Err(sched_err) => {
                        let withdrawn = model_family == ModelFamily::Gemini
                            && pinned_node_key.is_none()
                            && crate::craggemini_client::inventory_withdrawn(
                                self.engine(),
                                &sched_err,
                            );
                        let reset = crate::quota_headers::gemini_pool_reset_ms(
                            self.engine(),
                            sched_model,
                            &sched_err,
                        );
                        let quota = reset.map(|at| {
                            crate::gemini_pool_quota_error(Some(at), self.engine().now_ms())
                        });
                        let guard = if let Some((canonical, _)) = &quota {
                            Some(canonical.clone())
                        } else if withdrawn {
                            if host_wait
                                .recovered(
                                    self.gemini_client(),
                                    self.engine(),
                                    crate::craggemini_client::INVENTORY_UNAVAILABLE,
                                    None,
                                    deadline,
                                )
                                .await
                            {
                                attempt_idx -= 1;
                                continue 'attempts;
                            }
                            let code = crate::craggemini_client::INVENTORY_UNAVAILABLE;
                            Some(CanonicalStreamError {
                                code: code.into(),
                                message: format!("Gemini host inventory unavailable ({code})"),
                                status: 503,
                                retryable: true,
                                is_context_length_exceeded: false,
                            })
                        } else {
                            quota_guard_rejection(&sched_err)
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
                            guard.as_ref(),
                        );
                        if let Some(canonical) = guard {
                            if let Some((_, delay)) = quota {
                                return Ok(UnifiedExecutionOutcome::Immediate(
                                    failure_and_retry::render_gemini_pool_error(
                                        inbound_proto,
                                        &canonical,
                                        delay,
                                    ),
                                ));
                            }
                            let mut response = write_error_as(inbound_proto, &canonical);
                            if withdrawn {
                                response.headers.insert(
                                    http::header::RETRY_AFTER,
                                    HeaderValue::from_static("1"),
                                );
                            }
                            return Ok(UnifiedExecutionOutcome::Immediate(response));
                        }
                        if input_audio
                            && sched_err.explain().is_some_and(|e| {
                                e.order.is_empty()
                                    && e.excluded.iter().any(|entry| {
                                        entry.detail == CODEX_AUDIO_UNSUPPORTED_SIGNATURE
                                    })
                            })
                        {
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &CanonicalStreamError {
                                    code: "invalid_value".into(),
                                    status: 400,
                                    message:
                                        "No available slot supports audio input for this model."
                                            .into(),
                                    retryable: false,
                                    is_context_length_exceeded: false,
                                },
                            )));
                        }
                        return Err(GatewayError::Schedule(sched_err));
                    }
                }
            };

            let node = &acquired.selected_node;
            let cli_branch = matches!(
                codex_turn,
                Some(scheduler_core::engine::CodexTurn::Cli { .. })
            ) && self.engine().is_codex_branch(&acquired.lease_id);
            // This proof only authorizes a concurrent turn on the original grant.
            let effective_node_cap = if cli_branch { 1 } else { effective_node_cap };
            let max_attempts = if cli_branch { 1 } else { max_attempts };
            let can_switch_next = |distinct_count: usize| -> bool {
                pinned_node_key.is_none()
                    && codex_slot_pin.is_none()
                    && distinct_count < effective_node_cap
                    && Instant::now() < deadline
            };
            tracing::debug!(target:"gateway_dispatch::lease_ready", request_id = %ctx.request_id);
            let turn_binding = node.gemini_binding.as_deref();
            let host_model_test = panel_diagnostics
                && pinned_node_key.as_ref() == Some(&node.node_key)
                && self.engine().uses_gemini_model_test(&node.node_key);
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
                        && !attempt_prep::is_model_only_from_overlay(
                            &self.engine().config_snapshot(),
                            node.node_key.as_str(),
                            facts.requested_model.as_str(),
                            gap_canonical_model,
                        );
                    (ch, can_fallback_to_crag)
                } else {
                    (
                        resolve_target_channel(
                            node.node_type,
                            inbound_proto,
                            vm_rec.as_deref(),
                            ep_rec.as_deref(),
                            siwc_request_requires_ordinary_codex,
                        ),
                        false,
                    )
                };
            let mut target_channel = initial_target_channel;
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

            let account_id = vm_rec
                .as_ref()
                .and_then(|v| v.account_id.clone())
                .unwrap_or_else(|| node.node_id.clone());
            let logged_vm_id = canonical_logged_vm_id(target_channel, node.node_id.as_str());
            // Risk review of the account this attempt landed on, before anything reaches it.
            pre_input.account = Some(self.selected_scope_account(node, vm_rec.as_deref()));
            pre_input.pool_jev_profile = self
                .engine()
                .config_snapshot()
                .get_pool(acquired.resolved_pool_id.as_str())
                .map(|p| p.jev_profile);
            pre_input.resolved_pool_id = Some(acquired.resolved_pool_id.clone());
            // `Some` only when the tiers apply to this account; every refusal write-back needs it.
            let risk_platform = (self
                .pre_dispatch()
                .applicability(&pre_input, panel_diagnostics)
                == RiskApplicability::InScope)
                .then(|| gateway_risk::account_platform(pre_input.account.as_deref()));
            let already_reviewed = jev_downgrade.get().is_some()
                || reviewed
                    .as_ref()
                    .is_some_and(|(platform, _)| Some(*platform) == risk_platform);
            let mut attempt_intercept;
            // One lease timer spans review, materialization and streaming.
            // Inflight updates use the same synchronized metadata throughout.
            let mut lease_heartbeat_guard = active_lease.as_ref().map(|(guard, _)| {
                ActiveLeaseHeartbeatGuard::spawn(
                    Arc::clone(self.engine()),
                    guard.lease_id().clone(),
                    Some(&inflight_guard),
                )
            });
            tracing::debug!(target:"gateway_dispatch::review_ready", request_id = %ctx.request_id);
            if already_reviewed {
                attempt_intercept = reviewed.as_ref().and_then(|(_, audit)| audit.clone());
            } else {
                // A failover onto another platform is reviewed again without its own slot in the way.
                drop(traffic_guard.take());
                let verdict = self
                    .review_selected_account(pre_dispatch::SelectedAccountReview {
                        pre_input: &pre_input,
                        zero_inject,
                        ctx: &ctx,
                        parsed_inbound: &parsed_inbound,
                        facts: &facts,
                        routing_snap: &routing_snap,
                        inbound_proto,
                        inbound_body_json,
                        panel_diagnostics,
                        deadline,
                    })
                    .await;
                tracing::debug!(target:"gateway_dispatch::review_done", request_id = %ctx.request_id);
                if !matches!(
                    verdict,
                    Ok(pre_dispatch::SelectedAccountVerdict::Allow { .. })
                ) {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("risk_guard".into()));
                    }
                }
                match verdict? {
                    pre_dispatch::SelectedAccountVerdict::Allow { intercept, guard } => {
                        traffic_guard = guard.map(Arc::new);
                        if let Some(platform) = risk_platform {
                            reviewed = Some((platform, intercept.clone()));
                        }
                        attempt_intercept = intercept;
                    }
                    pre_dispatch::SelectedAccountVerdict::Downgrade {
                        target,
                        intercept,
                        guard,
                    } => {
                        traffic_guard = guard.map(Arc::new);
                        jev_state = Some(target.state.clone());
                        reviewed = Some((risk_platform.unwrap_or_default(), intercept));
                        let target = jev_downgrade.get_or_init(|| target);
                        acq_req_ctx.jev_downgrade_pool_id = target.pool_id.as_ref();
                        acq_req_ctx.scheduler_request_id = &target.request_id;
                        if let Some(model) = target.model.as_deref() {
                            sched_model = model;
                            acq_req_ctx.sched_model = model;
                        }
                        // The switch was asked about the original model and pool only.
                        acq_req_ctx.exclude_gemini_accounts =
                            matches!(model_family, ModelFamily::Gemini | ModelFamily::Other)
                                && self
                                    .gemini_model_disabled_error(
                                        target.model.as_deref().unwrap_or(effective_routing_model),
                                    )
                                    .is_some();
                        home_node_key = None;
                        // The reviewed account was never used: the reselection is this attempt.
                        attempt_idx -= 1;
                        continue 'attempts;
                    }
                    pre_dispatch::SelectedAccountVerdict::Block {
                        rendered,
                        code,
                        message,
                        intercept,
                        labels,
                        block_details,
                    } => {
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
                            intercept.as_deref(),
                            Some((
                                &logged_vm_id,
                                &account_id,
                                total_hops as i32,
                                labels.as_ref(),
                            )),
                            block_details.as_ref(),
                        );
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                    pre_dispatch::SelectedAccountVerdict::TimedOut => {
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &CanonicalStreamError {
                                code: CompactString::const_new("gateway_timeout"),
                                message: format!(
                                    "upstream pre-commit deadline ({eff_deadline_ms}ms) exceeded"
                                ),
                                status: 504,
                                retryable: true,
                                is_context_length_exceeded: false,
                            },
                        )));
                    }
                }
            }
            let inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>> =
                match (&inflight_token, &traffic_guard) {
                    (Some(token), Some(guard)) => {
                        Some(Arc::new((Arc::clone(token), Arc::clone(guard))))
                    }
                    (Some(token), None) => Some(Arc::clone(token)),
                    (None, Some(guard)) => Some(Arc::clone(guard) as _),
                    (None, None) => None,
                };

            let first_visit = distinct_nodes.insert(node.node_key.clone());
            let has_backup_candidate = has_untried_backup_candidate(
                self.engine().as_ref(),
                &acquired,
                &node.node_key,
                &distinct_nodes,
                &hard_exclude_nodes,
                &transient_tried_nodes,
                &attempt_model_gated_nodes,
                &attempt_allowed_node_keys,
                allow_queue,
                cli_branch || pinned_node_key.is_some() || codex_slot_pin.is_some(),
            );
            *node_attempt_counts
                .entry(node.node_key.clone())
                .or_insert(0) += 1;
            if acquired.explain.affinity.why
                == Some(scheduler_proto::AffinityWhy::PoolFullQueueWake)
            {
                queue_recovered = true;
            }

            let selection = AttemptDiagnostics {
                cooldown_scope: Some(AttemptCooldownScope {
                    node_key: node.node_key.clone(),
                    model: CompactString::from(sched_model),
                    model_group: gemini_model_group.clone(),
                    quota_group: gemini_quota_group.clone(),
                }),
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
            let mut lease_timings = Some(scheduler_attempt_timings(
                acquired.explain.decide_us,
                acquired
                    .session_gate_wait_ms
                    .saturating_add(acquired.explain.pool_queue_wait_ms.unwrap_or_default()),
            ));
            let logged_usage_account_id = canonical_logged_usage_account_id(
                target_channel,
                node.node_id.as_str(),
                account_id.as_str(),
            );
            // Mixed pools and failovers may select an API endpoint or a VM.
            // Check each real Claude VM before constructing its outbound payload.
            let session_confirmation = if node.node_type == NodeType::ClaudeVm && !panel_diagnostics
            {
                use foreign_session::{Decision, Mode};
                let mode = {
                    let snap = self.engine().config_snapshot();
                    let resolve = |id: &str| {
                        Mode::resolve(
                            &routing_snap.raw,
                            snap.get_pool(id)
                                .and_then(|p| p.reject_foreign_session.as_deref()),
                        )
                    };
                    resolve(&origin_pool_id).max(resolve(&acquired.resolved_pool_id))
                };
                let check = foreign_session::Check {
                    ctx: &ctx,
                    facts: &facts,
                    body: inbound_body_json,
                    routing: &routing_snap.raw,
                    caller: effective_client_session_id.as_deref(),
                    parent: effective_parent_session_id
                        .as_deref()
                        .filter(|_| effective_session_id_source.as_deref() == Some("subagent")),
                    is_auxiliary: is_auto_mode_classifier || is_auxiliary_or_side_call,
                };
                match check.evaluate(mode, self.auth_store().as_ref()).await {
                    Decision::Allow(ticket) => ticket,
                    Decision::Observe(reason) => {
                        tracing::info!(request_id = %ctx.request_id, pool = %acquired.resolved_pool_id, reason, "Claude foreign session observed");
                        let mut audit = attempt_intercept
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .filter(Value::is_object)
                            .unwrap_or_else(
                                || serde_json::json!({"kind":"pass","by":"foreign_session"}),
                            );
                        audit["foreign_session"] = Value::from(reason);
                        attempt_intercept = Some(audit.to_string());
                        None
                    }
                    blocked => {
                        if let Some((guard, _)) = active_lease.take() {
                            guard.release_aborted(Some("foreign_session".into()));
                        }
                        let err = if matches!(blocked, Decision::Reject) {
                            CanonicalStreamError {
                                code: "foreign_session_rejected".into(),
                                message: "当前会话包含未在本平台验证的历史消息，请使用 /clear 或新建会话后重试。".into(),
                                status: 400, retryable: false, is_context_length_exceeded: false,
                            }
                        } else {
                            CanonicalStreamError {
                                code: "session_verification_unavailable".into(),
                                message: "暂时无法验证会话，请稍后重试。".into(),
                                status: 503,
                                retryable: true,
                                is_context_length_exceeded: false,
                            }
                        };
                        let mut rendered = write_error_as(inbound_proto, &err);
                        if !err.retryable {
                            rendered = with_no_retry_header(rendered);
                        }
                        self.record_pre_dispatch_block_log(
                            &ctx,
                            &facts,
                            log_cfg,
                            effective_pre_session_id.as_deref(),
                            effective_device_id.as_deref(),
                            None,
                            started_at,
                            inbound_body_json,
                            &err.code,
                            &err.message,
                            &rendered,
                            Some(r#"{"kind":"block","by":"foreign_session"}"#),
                            Some((&logged_vm_id, &account_id, total_hops as i32, None)),
                            None,
                        );
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                }
            } else {
                None
            };
            inflight_guard.update_phase(|m| {
                m.phase = if attempt_idx > 1 {
                    CompactString::const_new("retrying")
                } else {
                    CompactString::const_new("upstream")
                };
                m.vm_id = Some(CompactString::from(logged_vm_id.as_str()));
                m.outbound_session_id = None;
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
            // A queued reservation can outlive the workspace that issued the response.
            let codex_account = vm_rec
                .as_ref()
                .and_then(|vm| vm.account_id.as_deref())
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if cli_branch
                && (target_channel != TargetChannel::CodexOAuth
                    || !codex_account.is_some_and(|id| {
                        use sha2::{Digest, Sha256};
                        node.codex_grant.account_key
                            == format!("openai:{:x}", Sha256::digest(id.as_bytes()))
                    }))
                || codex_response_owner.is_some_and(|owner| {
                    target_channel != TargetChannel::CodexOAuth
                        || owner.node_key != node.node_key
                        || owner.account_id.as_deref() != codex_account
                })
            {
                if let Some((guard, _)) = active_lease.take() {
                    let _ = guard.release_aborted(None);
                }
                return Ok(previous_response_not_found(inbound_proto));
            }
            let gpt_model_policy_ref = if acquired.prompt_policy.service_tier_policy
                == scheduler_proto::ServiceTierPolicy::ForceFast
                && self.gpt_priority_supported.get().is_none()
            {
                if cached_gpt_model_policy.is_none() {
                    cached_gpt_model_policy = Some(self.load_gpt_model_policy_fallback().await);
                }
                cached_gpt_model_policy.as_ref().and_then(Option::as_ref)
            } else {
                None
            };
            let attempt_prep::AssembledAttemptSlotContext {
                sticky_switched,
                session_purified,
                stable_epoch_generation,
                attempt_outbound_epoch,
                is_official_aux,
                mut slot_ctx,
            } = self.assemble_attempt_slot_context(attempt_prep::SlotContextAssemblyInput {
                ctx: &ctx,
                facts: &facts,
                acquired: &acquired,
                resumes_codex_owner: codex_response_owner.is_some(),
                node,
                account_id: &account_id,
                target_channel,
                attempt_idx,
                direct_continuation_binding: &direct_continuation_binding,
                official_cc_passthrough_enabled,
                gemini_waf_cfg: &gemini_waf_cfg,
                vm_rec: &vm_rec,
                ep_rec: &ep_rec,
                global_persona_preset: &global_persona_preset,
                redaction_enabled,
                home_path_unify: gateway_sanitize::home_path_unify::home_path_unify_from_routing(
                    &routing_snap.raw,
                ),
                codex_mapped_model: &codex_mapped_model,
                jev_downgrade_model: jev_downgrade.get().and_then(|d| d.model.as_deref()),
                ciphertext_scope: &ciphertext_scope,
                gpt_model_policy: gpt_model_policy_ref,
            });

            // Step 2: Parse & normalize once into `Arc<NormalizedFlatRequest>` (+ C4 async image materialization).
            tracing::debug!(target: "gateway_dispatch::slot_ready", request_id = %ctx.request_id);
            let translation_scope = crate::prompt_translation::PromptTranslationScope {
                claude_slot: matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ),
                anthropic_inbound: inbound_proto == WireProtocol::Anthropic,
                api_key_id: (!ctx.api_key.id.is_empty()).then_some(ctx.api_key.id.as_str()),
                account_id: Some(node.node_id.as_str()),
            };
            // A failover may land on an account with another translation direction: the text
            // written for the previous account must not reach it.
            let direction = crate::prompt_translation::prompt_direction(
                self.prompt_translator(),
                translation_scope,
            );
            if direction != shared_flat_direction {
                shared_flat_opt = None;
                shared_flat_direction = direction;
            }
            if shared_flat_opt.is_none() {
                let mut reply_injection: Option<
                    std::sync::Arc<dyn crate::prompt_translation::ReplyInjection>,
                > = None;
                // The reply side of the plugin outlives this call (the stream task holds
                // the handle), so the slot's data boundary crosses in an owned form: a
                // cloned redactor behind an `Arc`.
                let reply_filter = redaction_enabled.then(|| {
                    let redactor = native_redactor.clone();
                    std::sync::Arc::new(move |text: &str| redactor.would_redact(text))
                        as std::sync::Arc<dyn for<'a> Fn(&'a str) -> bool + Send + Sync>
                });
                match self
                    .normalize_and_materialize_request(
                        &parsed_inbound,
                        target_channel,
                        &ctx.headers,
                        previous_metadata.as_ref(),
                        materialize_images_cfg,
                        deadline,
                        eff_deadline_ms,
                        translation_scope,
                        &native_redactor,
                        redaction_enabled,
                        &mut reply_injection,
                        reply_filter,
                        !std::mem::replace(&mut recorded_inbound_sig_stats, true),
                    )
                    .await
                {
                    Ok(parsed) => {
                        // 标题、分类器等旁路请求和结构化输出由程序解析，插入展示段会破坏结果；
                        // 压缩摘要会作为用户消息回来，那里不剥展示段。
                        let program_read = is_auto_mode_classifier
                            || is_auxiliary_or_side_call
                            || ctx
                                .headers
                                .get("x-claude-code-request-class")
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|class| {
                                    ["compaction", "auxiliary", "classifier"]
                                        .iter()
                                        .any(|c| class.trim().eq_ignore_ascii_case(c))
                                })
                            || parsed
                                .params
                                .response_format
                                .as_ref()
                                .is_some_and(|format| {
                                    format.get("type").and_then(Value::as_str) != Some("text")
                                });
                        reply_translation = reply_injection.filter(|_| !program_read);
                        shared_flat_opt = Some(parsed);
                    }
                    Err(attempt_prep::Step2NormalizeAbort::ParseError(e)) => {
                        return Ok(UnifiedExecutionOutcome::Immediate(
                            render_wire_error_response(inbound_proto, &e),
                        ));
                    }
                    Err(attempt_prep::Step2NormalizeAbort::Translation(err)) => {
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        if let Some((guard, _)) = active_lease.take() {
                            let _ =
                                guard.release_aborted(Some("prompt_translation_rejected".into()));
                        }
                        let rendered = write_error_as(inbound_proto, &err);
                        let rendered = if err.status == 400 && !err.retryable {
                            with_no_retry_header(rendered)
                        } else {
                            rendered
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                    Err(attempt_prep::Step2NormalizeAbort::PreDeadline(err)) => {
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard
                                .release_aborted(Some("pre_dispatch_deadline_exceeded".into()));
                        }
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                    Err(attempt_prep::Step2NormalizeAbort::MaterializeTimeout(err)) => {
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard.release_aborted(Some("media_materialize_timeout".into()));
                        }
                        return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                            inbound_proto,
                            &err,
                        )));
                    }
                    Err(attempt_prep::Step2NormalizeAbort::MaterializeError(e)) => {
                        if let Some(hb) = lease_heartbeat_guard.as_mut() {
                            hb.stop();
                        }
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard.release_aborted(Some("media_materialize_error".into()));
                        }
                        return Err(e);
                    }
                }
            }
            let shared_flat = Arc::clone(shared_flat_opt.as_ref().unwrap());
            tracing::debug!(target:"gateway_dispatch::materialized", request_id = %ctx.request_id);
            // Chat can't request or replay a native checkpoint. Check the expanded history
            // here so a previous_response_id continuation also keeps the Responses wire.
            if inbound_proto == WireProtocol::OpenAiResponses
                && target_channel == TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                && ep_rec
                    .as_ref()
                    .is_some_and(|ep| ep.protocol.eq_ignore_ascii_case("openai"))
                && shared_flat
                    .items
                    .iter()
                    .rev()
                    .any(is_native_compaction_item)
            {
                target_channel = TargetChannel::ApiDirect(WireProtocol::OpenAiResponses);
            }
            let raw_previous = shared_flat.passthrough.previous_response_id.as_deref();
            // A text session may have borrowed another slot for this response.
            // Only an explicit pin or a single configured VM permits a cold raw ID.
            let single_slot = pinned_node_key.as_ref() == Some(&node.node_key)
                || (ctx.api_key.allowed_vms.as_slice() == std::slice::from_ref(&node.node_id)
                    && attempt_allowed_node_keys.as_slice()
                        == std::slice::from_ref(&node.node_key));
            // Admission can wait in a queue. A later fill must not authorize
            // passthrough under a different owner or modality.
            let changed = raw_previous
                .and_then(|id| self.previous_responses().metadata(id))
                .is_some_and(|current| {
                    current.codex_owner.is_none() || Some(&current) != previous_metadata.as_ref()
                });
            let unsafe_raw = matches!(
                target_channel,
                TargetChannel::CodexOAuth | TargetChannel::Siwc
            ) && has_raw_previous_id
                && !shared_flat.passthrough.responses_prev_expanded
                && (session_purified
                    || (codex_response_owner.is_none() && !single_slot)
                    || raw_previous.is_none()
                    || changed);
            // Redaction placeholders are scoped to one attempt. Only expanded history
            // can share the current turn's restoration map, even on the same account.
            let missing_redaction_history = redaction_enabled
                && raw_previous.is_some()
                && matches!(
                    target_channel,
                    TargetChannel::CodexOAuth
                        | TargetChannel::Siwc
                        | TargetChannel::ApiDirect(
                            WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
                        )
                );
            // Warmup IDs exist only in this process. History can expire during admission.
            if unsafe_raw
                || missing_redaction_history
                || raw_previous.is_some_and(|id| {
                    id.trim()
                        .starts_with(PreviousResponseStore::WS_WARMUP_PREFIX)
                })
            {
                if let Some(hb) = lease_heartbeat_guard.as_mut() {
                    hb.stop();
                }
                if let Some((guard, _)) = active_lease.take() {
                    let _ = guard.release_aborted(None);
                }
                return Ok(previous_response_not_found(inbound_proto));
            }

            // Inner same-slot loop supporting Codex `Unsatisfiable schema` -> `strict: false`
            // self-heal, Anthropic Sticky Rejected Betas 400 strip-and-retry, AND intra-endpoint
            // `ApiEndpoint` multi-subkey rotation on retryable errors!
            let mut codex_schema_retried = false;
            let mut codex_enc_retried = false;
            let mut service_tier_fallback_retried = false;
            let mut codex_401_refreshed = false;
            let mut siwc_401_refreshed = false;
            let mut siwc_refresh_rejected = false;
            let mut siwc_refresh_unavailable = false;
            let mut siwc_transient_retries = 0u8;
            let mut gemini_compact_trim_pass = 0u8;
            let mut gemini_state_mismatch_retry_salt: Option<u8> = None;
            let mut hop1_account_hash: Option<String> = None;
            let mut hop1_routed_conv_hash: Option<String> = None;
            let mut hop1_state_mismatch_error: Option<&'static str> = None;
            let mut auto_fallback_to_crag_used = false;
            let mut beta_strip_retries = 0u8;
            let mut thinking_sig_pool_retried = false;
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
                // An acquire happens once per lease, not once per retry. Silent repairs and
                // transport fallbacks reuse the lease unlogged; only a logged pre-commit
                // failure consumes the lease's timings before the final row, after which
                // same-lease retries record measured zero (`Some(0)`) rather than `None`.
                let (attempt_queue_wait_ms, attempt_scheduling_ms) =
                    lease_timings.unwrap_or((Some(0), Some(0)));
                let hop_started_at = Instant::now();
                let hop_started_ms = self.engine().now_ms();
                if hop_in_slot > 1 {
                    inflight_guard.update_phase(|m| {
                        m.phase = CompactString::const_new("retrying");
                        m.outbound_session_id = None;
                        m.attempt_count = total_hops as u32;
                    });
                }
                let mut diagnostics = selection.clone();
                let mut make_attempt_log = |diagnostics: &AttemptDiagnostics,
                                            upstream_status: Option<i32>,
                                            upstream_type: Option<String>,
                                            error_scope: &'static str,
                                            upstream_body: Option<String>|
                 -> UnifiedAttemptLogCtx<'_> {
                    let engine = Arc::clone(self.engine());
                    let scope = diagnostics.cooldown_scope.clone();
                    let (queue_wait_ms, scheduling_ms) =
                        lease_timings.take().unwrap_or((Some(0), Some(0)));
                    UnifiedAttemptLogCtx {
                        cooldown_until: Arc::new(move || scope.as_ref()?.lookup(&engine)),
                        log_sink: self.log_sink(),
                        log_enabled: !log_cfg.is_off(),
                        request_id: ctx.request_id.as_str(),
                        vm_id: node.node_id.as_str(),
                        account_id: account_id.as_str(),
                        model: facts.requested_model.as_str(),
                        diagnostics: diagnostics.clone(),
                        hop_started_ms,
                        now_ms: self.engine().now_ms(),
                        queue_wait_ms,
                        scheduling_ms,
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
                let is_anthropic_target = matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag
                        | TargetChannel::CcNativeShm
                        | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                );
                let cached_anthropic_sanitizer_cfg =
                    is_anthropic_target.then(|| self.anthropic_sanitizer_config(&routing_snap));
                static DEFAULT_ANTHROPIC_SANITIZER_CFG: std::sync::LazyLock<
                    AnthropicSanitizerConfig,
                > = std::sync::LazyLock::new(AnthropicSanitizerConfig::default);
                let attempt_anthropic_sanitizer_cfg: std::borrow::Cow<
                    '_,
                    AnthropicSanitizerConfig,
                > = match cached_anthropic_sanitizer_cfg.as_deref() {
                    Some(cfg) if thinking_sig_retried => {
                        let mut stripped = cfg.clone();
                        stripped.preserve_thinking_signatures = false;
                        stripped.preserve_thinking_signatures_on_switch = false;
                        stripped.thinking_signature_pool =
                            gateway_sanitize::anthropic::AnthropicThinkingSignaturePool::default();
                        std::borrow::Cow::Owned(stripped)
                    }
                    Some(cfg) if thinking_sig_pool_retried => {
                        let mut forced = cfg.clone();
                        forced.thinking_signature_pool.mode =
                            gateway_sanitize::anthropic::ThinkingSignaturePoolMode::Always;
                        std::borrow::Cow::Owned(forced)
                    }
                    Some(cfg) => std::borrow::Cow::Borrowed(cfg),
                    None => std::borrow::Cow::Borrowed(&*DEFAULT_ANTHROPIC_SANITIZER_CFG),
                };
                let make_pre_dispatch_log_snap =
                    |slot_ctx: &SlotContext, upstream_status: Option<i32>| LastAttemptLogSnapshot {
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
                        intercept: attempt_intercept.clone(),
                    };
                let chosen_sub_key = if matches!(target_channel, TargetChannel::ApiDirect(_)) {
                    if let Some(ref ep) = ep_rec {
                        let picked = self.api_direct_client().select_sub_key(
                            ep,
                            &excluded_sub_keys,
                            self.engine().now_ms(),
                        );
                        if picked.is_none() {
                            // Not an upstream failure: no node or key penalty for it.
                            let proxy_error = crate::api_direct::unusable_proxies_message(ep);
                            let (code, error_class, upstream_status, error_scope) =
                                if proxy_error.is_some() {
                                    (
                                        failure_and_retry::KEY_PROXY_UNAVAILABLE,
                                        ErrorClass::RequestProtocol,
                                        None,
                                        "transport",
                                    )
                                } else {
                                    (
                                        "api_endpoint_no_ready_sub_keys",
                                        ErrorClass::Server5xx,
                                        Some(503),
                                        "upstream",
                                    )
                                };
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical: CanonicalStreamError {
                                    code: CompactString::const_new(code),
                                    message: proxy_error.unwrap_or_else(|| {
                                        format!("api endpoint '{}' has no ready sub-keys", ep.id)
                                    }),
                                    status: 503,
                                    retryable: true,
                                    is_context_length_exceeded: false,
                                },
                                error_class,
                                retry_after_sec: None,
                                client_retry_after_sec: None,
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
                                upstream_status,
                                None,
                                error_scope,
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    last_attempt_log_snap = Some(make_pre_dispatch_log_snap(
                                        &slot_ctx,
                                        upstream_status,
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
                                        make_pre_dispatch_log_snap(&slot_ctx, upstream_status),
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

                let attempt_prep::PreparedAttemptDraft {
                    mut history,
                    draft,
                    is_gemini_compact,
                    attempt_continuation_binding,
                    session_acp,
                    mut pending_sanitizer_commit,
                    mut pending_home_path_commit,
                    mut pending_brand_commit,
                    attempt_continuation_call_ids,
                    attempt_base_gemini_conv_id,
                    attempt_routed_gemini_conv_id,
                    attempt_gemini_lineage_lease,
                    attempt_draft_tool_validation,
                    gemini_continuation_source,
                    gemini_lineage_branched,
                    gemini_fresh_branch_cold_seed,
                    gemini_trailing_tool_ids_isolated,
                    gemini_conflicting_conv_id,
                    resolved_cache_ttl,
                } = match self
                    .prepare_attempt_draft(
                        attempt_prep::AttemptPrepInput {
                            explicit_history_session: effective_pre_session_id
                                .as_deref()
                                .filter(|_| {
                                    matches!(
                                        effective_session_id_source.as_deref(),
                                        Some("explicit" | "explicit_cache")
                                    )
                                })
                                .or_else(|| {
                                    if let Some(id) = ctx
                                        .headers
                                        .get("x-opencode-session")
                                        .and_then(|v| v.to_str().ok())
                                        .filter(|id| !id.trim().is_empty())
                                    {
                                        return Some(id);
                                    }
                                    let value =
                                        ctx.headers.get("x-client-request-id")?.to_str().ok()?;
                                    uuid::Uuid::parse_str(value.strip_prefix("session-")?)
                                        .ok()
                                        .map(|_| value)
                                }),
                            ctx: &ctx,
                            parsed_inbound: &parsed_inbound,
                            inbound_proto,
                            facts: &facts,
                            routing_snap: &routing_snap,
                            origin_pool_id: &origin_pool_id,
                            shared_flat: &shared_flat,
                            ep_rec: &ep_rec,
                            vm_rec: &vm_rec,
                            target_channel,
                            prompt_policy: &acquired.prompt_policy,
                            is_official_aux,
                            is_auxiliary_or_side_call,
                            is_ephemeral_probe,
                            has_stable_scheduler_session,
                            sticky_switched,
                            gemini_compact_trim_pass,
                            gemini_state_mismatch_retry_salt,
                            gemini_owner_scope_str: &gemini_owner_scope_str,
                            effective_pre_session_id: &effective_pre_session_id,
                            direct_continuation_binding: &direct_continuation_binding,
                            conflicting_continuation_binding: &conflicting_continuation_binding,
                            continuation_call_ids: &continuation_call_ids,
                            trailing_tool_result_count,
                            has_trailing_tool_results,
                            turn_binding_is_api_key: turn_binding
                                .is_some_and(|entry| entry.api_key),
                            anthropic_sanitizer_cfg: attempt_anthropic_sanitizer_cfg.as_ref(),
                            gemini_waf_cfg: &gemini_waf_cfg,
                            native_redactor: &native_redactor,
                        },
                        &mut slot_ctx,
                        &mut pinned_anthropic_cache_ttl,
                    )
                    .await
                {
                    Ok(prepared) => prepared,
                    Err((abort_reason, err)) => {
                        if let Some((guard, _)) = active_lease.take() {
                            let _ = guard.release_aborted(Some(abort_reason.into()));
                        }
                        let rendered = write_error_as(inbound_proto, &err);
                        let rendered = if err.status == 400 && !err.retryable {
                            with_no_retry_header(rendered)
                        } else {
                            rendered
                        };
                        return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                    }
                };

                // The HTTP heartbeat may have committed while switch_to waited for a slot.
                if hop_in_slot == 1
                    && heartbeat_sent()
                    && last_attempt_failure
                        .as_ref()
                        .and_then(|f| f.scheduler_signature.as_deref())
                        == Some(CODEX_AUDIO_UNSUPPORTED_SIGNATURE)
                {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(None);
                    }
                    break 'attempts;
                }
                // Too little time left for another Gemini turn: this account gets no request and no
                // failure, and the client gets the previous account's error.
                if hop_in_slot == 1
                    && last_attempt_failure.is_some()
                    && target_channel == TargetChannel::GeminiCrag
                    && crate::gemini_timeout_scope::gemini_retry_budget_insufficient(
                        ingress_started_at
                            .unwrap_or(started_at)
                            .elapsed()
                            .as_millis() as u64,
                        deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis() as u64,
                    )
                {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("gemini_retry_budget".into()));
                    }
                    break 'attempts;
                }
                if target_channel == TargetChannel::GeminiCrag && !is_gemini_compact {
                    let lineage_tel = serde_json::json!({
                        "base_conv_hash": attempt_base_gemini_conv_id.as_deref().map(short_hash_12),
                        "routed_conv_hash": attempt_routed_gemini_conv_id.as_deref().map(short_hash_12),
                        "conflicting_conv_hash": gemini_conflicting_conv_id.as_deref().map(short_hash_12),
                        "continuation_source": gemini_continuation_source,
                        "lineage_branched": gemini_lineage_branched,
                        "fresh_branch_cold_seed": gemini_fresh_branch_cold_seed,
                        "trailing_tool_ids_isolated": gemini_trailing_tool_ids_isolated,
                        "retry_salt": gemini_state_mismatch_retry_salt,
                        "slot_switched": sticky_switched,
                        "session_purified": session_purified,
                        "sticky_generation": acquired.sticky_generation,
                        "reset_generation": acquired.reset_generation,
                        "stable_epoch_generation": stable_epoch_generation,
                        "tool_validation": attempt_draft_tool_validation.as_str(),
                        "trailing_tool_result_count": trailing_tool_result_count,
                        "hop1_account_hash": hop1_account_hash.as_deref(),
                        "hop1_routed_conv_hash": hop1_routed_conv_hash.as_deref(),
                        "hop1_state_mismatch_error": hop1_state_mismatch_error,
                    });
                    diagnostics
                        .error_details
                        .insert("gemini_lineage_telemetry".to_owned(), lineage_tel);
                }
                // Step 4: Strongly-typed PlatformBuilder::fill & Upstream Dispatch.
                // Handoff is an attempt, before HTTP serialization, I/O and upstream headers.
                tracing::debug!(target: "gateway_dispatch::handoff", request_id = %ctx.request_id,
                    ingress_us = ingress_started_at.map(|start| start.elapsed().as_micros() as u64),
                    node = %node.node_key, lease = %acquired.lease_id);
                let turn_history = match (target_channel, codex_turn) {
                    (
                        TargetChannel::CodexOAuth,
                        Some(
                            scheduler_core::engine::CodexTurn::Text { current, .. }
                            | scheduler_core::engine::CodexTurn::Cli { current, .. },
                        ),
                    ) => Some(current),
                    _ => None,
                };
                if let Some((guard, _)) = &mut active_lease {
                    guard.codex_turn = turn_history;
                }
                // Keep the large dispatch future out of the timeout's inline storage and
                // the debug poll frame shared by all unified request paths.
                let mut gemini_turn_meta =
                    crate::craggemini_client::GeminiTurnDispatchMeta::default();
                let mut google_submission = GoogleAiPlanSubmission::default();
                let mut submission = SubmissionState::default();
                let dispatched = match tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    Box::pin(self.dispatch_built_attempt_with_sub_key(
                        &mut diagnostics.hop_request_id,
                        &mut codex_http_fallback,
                        &mut gemini_turn_meta,
                        &mut google_submission,
                        &mut submission,
                        &ctx,
                        &parsed_inbound,
                        &draft,
                        &slot_ctx,
                        vm_rec.as_deref(),
                        codex_response_owner,
                        ep_rec.as_deref(),
                        chosen_sub_key.as_ref(),
                        &eff_cfg,
                        &routing_snap.raw,
                        effective_pre_session_id.as_deref(),
                        acquired.stood_in,
                        stable_epoch_generation,
                        log_cfg.capture_outbound && !history.as_ref().is_some_and(|ticket|ticket.restored),
                        resolved_cache_ttl,
                        &acquired.prompt_policy,
                        turn_binding,
                        &turn_sessions,
                        Some(deadline),
                        Some(&mut inflight_guard),
                    )),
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

                if let Some((guard, _)) = &mut active_lease {
                    guard.codex_turn = None;
                }
                let stop_uncertain = |pending: PendingAttemptFailure| {
                    if !submission.in_flight() {
                        return pending;
                    }
                    if submission == SubmissionState::CragSubmitted
                        && let Some(vm) = vm_rec.clone()
                    {
                        self.crag_client()
                            .cancel_uncertain(vm, ctx.request_id.clone());
                    }
                    pending.with_uncertain_submission(target_channel)
                };
                let guard_stream_failure = |pending: PendingAttemptFailure| {
                    if matches!(
                        pending.error_class,
                        ErrorClass::RateLimit429
                            | ErrorClass::QuotaExhausted
                            | ErrorClass::Overloaded529
                            | ErrorClass::KernelBusy
                            | ErrorClass::AuthError
                            | ErrorClass::PermanentBan
                    ) {
                        return pending;
                    }
                    if matches!(
                        pending.canonical.code.as_str(),
                        "upstream_timeout"
                            | "upstream_precommit_disconnect"
                            | "upstream_truncated"
                            | "upstream_truncated_empty"
                            | "upstream_empty_stream"
                            | "upstream_stream_error"
                            | "upstream_decode_error"
                            | "truncated_response"
                            | UPSTREAM_EMPTY_REPLY
                    ) {
                        return stop_uncertain(pending);
                    }
                    pending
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
                            tracing::warn!(
                                request_id = %ctx.request_id,
                                node_key = %node.node_key,
                                account_id = %slot_ctx.account_id,
                                channel = ?target_channel,
                                slot_switched = sticky_switched,
                                session_purified,
                                stood_in = acquired.stood_in,
                                sticky_generation = acquired.sticky_generation,
                                error = %msg,
                                "pre-dispatch protocol/draft rejection (400)"
                            );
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
                            mut message,
                        }) => {
                            let host_block = target_channel == TargetChannel::GeminiCrag
                                && pinned_node_key.is_none()
                                && http_status == 503
                                && crate::craggemini_client::is_host_block(&code);
                            if host_block {
                                drop(lease_heartbeat_guard.take());
                                if let Some((guard, _)) = active_lease.take() {
                                    guard.release_aborted(Some(code.to_string()));
                                }
                                let generation =
                                    turn_binding.and_then(|b| b.credential_generation.as_deref());
                                if host_wait
                                    .recovered(
                                        self.gemini_client(),
                                        self.engine(),
                                        &code,
                                        Some((&account_id, generation)),
                                        deadline,
                                    )
                                    .await
                                {
                                    if first_visit {
                                        distinct_nodes.remove(&node.node_key);
                                    }
                                    if let Some(count) = node_attempt_counts.get_mut(&node.node_key)
                                    {
                                        *count -= 1;
                                    }
                                    total_hops -= 1;
                                    attempt_idx -= 1;
                                    continue 'attempts;
                                }
                                message = format!("Gemini host unavailable ({code})");
                            }
                            let preserves_continuations =
                                preserves_gemini_tool_continuations_on_blocked(code.as_str());
                            if target_channel == TargetChannel::GeminiCrag
                                && !is_gemini_compact
                                && !preserves_continuations
                                && pending_gemini_continuation_clear.is_none()
                                && (attempt_continuation_binding.is_some()
                                    || !attempt_continuation_call_ids.is_empty())
                            {
                                pending_gemini_continuation_clear = Some((
                                    attempt_continuation_binding
                                        .as_ref()
                                        .map(|b| b.conversation_id.clone()),
                                    attempt_continuation_call_ids.clone(),
                                ));
                            }
                            let gemini_session_busy_info = gemini_turn_meta.session_turn_busy;
                            let gemini_session_turn_busy = gemini_session_busy_info.is_some();
                            let gemini_abort_outcome = gemini_turn_meta.abort_outcome;
                            let gemini_abort_stops_failover =
                                gemini_abort_outcome.is_some_and(|o| o.must_stop_failover());
                            if target_channel == TargetChannel::GeminiCrag {
                                if let Some(busy) = gemini_session_busy_info {
                                    diagnostics.error_details.insert(
                                        "gemini_lock_reason".to_owned(),
                                        Value::from(busy.lock_reason()),
                                    );
                                    diagnostics.error_details.insert(
                                        "gemini_session_lock_quarantined".to_owned(),
                                        Value::Bool(busy.quarantined),
                                    );
                                    diagnostics.error_details.insert(
                                        "gemini_retry_after_sec".to_owned(),
                                        Value::from(busy.retry_after_sec()),
                                    );
                                } else if code.as_str() == "gemini_operation_busy" {
                                    diagnostics.error_details.insert(
                                        "gemini_lock_reason".to_owned(),
                                        Value::from("host_admission_busy"),
                                    );
                                }
                                if let Some(outcome) = gemini_abort_outcome {
                                    diagnostics.error_details.insert(
                                        "gemini_cancel_confirmed".to_owned(),
                                        Value::Bool(outcome.confirmed),
                                    );
                                    diagnostics.error_details.insert(
                                        "gemini_cancel_timed_out".to_owned(),
                                        Value::Bool(outcome.timed_out),
                                    );
                                    diagnostics.error_details.insert(
                                        "gemini_session_lock_retained".to_owned(),
                                        Value::Bool(outcome.lease_retained),
                                    );
                                    if outcome.lease_retained {
                                        if let Some(reason) = outcome.lock_reason() {
                                            diagnostics.error_details.insert(
                                                "gemini_lock_reason".to_owned(),
                                                Value::from(reason),
                                            );
                                        }
                                        if let Some(sec) = outcome.retry_after_sec() {
                                            diagnostics.error_details.insert(
                                                "gemini_retry_after_sec".to_owned(),
                                                Value::from(sec),
                                            );
                                        }
                                    }
                                }
                                if code.as_str() == "gemini_submission_uncertain" {
                                    diagnostics.error_details.insert(
                                        "gemini_submission_uncertain".to_owned(),
                                        Value::Bool(true),
                                    );
                                    diagnostics.upstream_type =
                                        Some("gemini_submission_uncertain".to_owned());
                                }
                            }
                            if let Some((base_error_class, hard_exclude_this_node)) =
                                classify_retryable_gemini_turn_blocked(
                                    target_channel,
                                    http_status,
                                    code.as_str(),
                                    pinned_node_key.is_some(),
                                    gemini_session_turn_busy,
                                )
                            {
                                let (canonical, error_class, scheduler_signature) = if code.as_str()
                                    == "gemini_submission_uncertain"
                                {
                                    if let Some(orig) = gemini_turn_meta.original_error.as_ref() {
                                        (
                                            CanonicalStreamError {
                                                code: orig.code.clone(),
                                                message: orig.message.clone(),
                                                status: orig.http_status,
                                                retryable: !gemini_abort_stops_failover,
                                                is_context_length_exceeded: false,
                                            },
                                            if orig.is_timeout {
                                                ErrorClass::Timeout
                                            } else {
                                                base_error_class
                                            },
                                            Some(CompactString::const_new(
                                                "gemini_submission_uncertain",
                                            )),
                                        )
                                    } else {
                                        (
                                            CanonicalStreamError {
                                                code: code.clone(),
                                                message: message.clone(),
                                                status: http_status,
                                                retryable: !gemini_abort_stops_failover,
                                                is_context_length_exceeded: false,
                                            },
                                            base_error_class,
                                            Some(CompactString::const_new(
                                                "gemini_submission_uncertain",
                                            )),
                                        )
                                    }
                                } else {
                                    let sig = (code.as_str() == GEMINI_FIRST_BYTE_TIMEOUT_CODE)
                                        .then(|| {
                                            CompactString::const_new(
                                                scheduler_core::health::FIRST_BYTE_TIMEOUT_SIGNATURE,
                                            )
                                        });
                                    (
                                        CanonicalStreamError {
                                            code: code.clone(),
                                            message: message.clone(),
                                            status: http_status,
                                            retryable: !gemini_abort_stops_failover,
                                            is_context_length_exceeded: false,
                                        },
                                        base_error_class,
                                        sig,
                                    )
                                };
                                let effective_http_status = canonical.status;
                                let pending = PendingAttemptFailure {
                                    scheduler_signature,
                                    canonical,
                                    error_class,
                                    retry_after_sec: None,
                                    client_retry_after_sec: gemini_abort_outcome
                                        .and_then(|o| o.retry_after_sec()),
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
                                    Some(effective_http_status as i32),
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
                                    has_backup_candidate,
                                    &mut account_model_unsupported_nodes,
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
                                        let mut snap = make_pre_dispatch_log_snap(
                                            &slot_ctx,
                                            Some(effective_http_status as i32),
                                        );
                                        if !diagnostics.error_details.is_empty() {
                                            snap.error_details = Some(
                                                Value::Object(diagnostics.error_details.clone())
                                                    .to_string(),
                                            );
                                        }
                                        last_attempt_log_snap = Some(snap);
                                        last_attempt_failure = Some(pending);
                                        break;
                                    }
                                    UnifiedAttemptFailureAction::ReturnImmediate(resp) => {
                                        if !is_gemini_compact {
                                            if !preserves_continuations {
                                                clear_gemini_continuation_ids(
                                                    self.gemini_tool_continuations(),
                                                    None,
                                                    attempt_continuation_binding
                                                        .as_ref()
                                                        .map(|b| b.conversation_id.as_str()),
                                                    &attempt_continuation_call_ids,
                                                );
                                            }
                                            if let Some((cid, cids)) =
                                                pending_gemini_continuation_clear.take()
                                            {
                                                clear_gemini_continuation_ids(
                                                    self.gemini_tool_continuations(),
                                                    None,
                                                    cid.as_deref(),
                                                    &cids,
                                                );
                                            }
                                        }
                                        let mut snap = make_pre_dispatch_log_snap(
                                            &slot_ctx,
                                            Some(effective_http_status as i32),
                                        );
                                        if !diagnostics.error_details.is_empty() {
                                            snap.error_details = Some(
                                                Value::Object(diagnostics.error_details.clone())
                                                    .to_string(),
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
                                            snap,
                                        );
                                        return Ok(UnifiedExecutionOutcome::Immediate(resp));
                                    }
                                }
                            }
                            if !is_gemini_compact
                                && let Some((cid, cids)) = pending_gemini_continuation_clear.take()
                            {
                                clear_gemini_continuation_ids(
                                    self.gemini_tool_continuations(),
                                    None,
                                    cid.as_deref(),
                                    &cids,
                                );
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.release_aborted(Some("blocked".into()));
                            }
                            let retryable_block = host_block || gemini_session_turn_busy;
                            let err = CanonicalStreamError {
                                code: code.clone(),
                                message: message.clone(),
                                status: http_status,
                                retryable: retryable_block,
                                is_context_length_exceeded: false,
                            };
                            let mut rendered_err = write_error_as(inbound_proto, &err);
                            if retryable_block {
                                let retry_after_sec = gemini_session_busy_info
                                    .map(|b| b.retry_after_sec())
                                    .unwrap_or(1);
                                if let Ok(val) = HeaderValue::from_str(&retry_after_sec.to_string())
                                {
                                    rendered_err.headers.insert(http::header::RETRY_AFTER, val);
                                }
                            }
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
                                    usage_account_id: (!logged_usage_account_id.is_empty())
                                        .then(|| logged_usage_account_id.clone()),
                                    attempt_count: Some(attempt_idx as i32),
                                    via: Some(via_str.to_owned()),
                                    upstream_type: None,
                                    final_state: Some("blocked".to_owned()),
                                    error_code: Some(code.to_string()),
                                    error_message: Some(message),
                                    error_details: (!diagnostics.error_details.is_empty()).then(
                                        || {
                                            Value::Object(diagnostics.error_details.clone())
                                                .to_string()
                                        },
                                    ),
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
                                    wait_ms: scheduler_wait_ms(
                                        attempt_queue_wait_ms,
                                        attempt_scheduling_ms,
                                    ),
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
                            let codex_cancel_unconfirmed = target_channel
                                == TargetChannel::CodexOAuth
                                && !self
                                    .release_codex_kernel_turn(
                                        &codex_http_fallback,
                                        vm_rec.as_deref(),
                                        ctx.request_id.as_str(),
                                        None,
                                    )
                                    .await;
                            if target_channel == TargetChannel::CodexOAuth
                                && codex_http_fallback.is_ws_dispatch_timeout(&e)
                            {
                                codex_ws_fallback::cool_slot_ws_at(
                                    self.codex_ws_recovery(),
                                    slot_ctx.slot_id.as_str(),
                                    Instant::now(),
                                );
                                if !codex_cancel_unconfirmed && codex_http_fallback.claim(deadline)
                                {
                                    tracing::warn!(
                                        request_id = %ctx.request_id,
                                        vm_id = %node.node_id,
                                        error = %e,
                                        "codex upstream websocket gave no first event; resending once over http"
                                    );
                                    continue;
                                }
                            }
                            let google_uncertain =
                                google_submission == GoogleAiPlanSubmission::InFlight;
                            let before_deadline = Instant::now() < deadline;
                            if before_deadline
                                && target_channel == TargetChannel::GoogleAiPlan
                                && !google_uncertain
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
                                && !submission.in_flight()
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
                            let (code, error_class, status) = if err_lower
                                .contains("runtime_queue_full")
                                || err_lower.contains("slot_busy")
                                || err_lower.contains("runtime_queue_timeout")
                            {
                                (
                                    CompactString::const_new("runtime_queue_full"),
                                    ErrorClass::KernelBusy,
                                    503,
                                )
                            } else if e.is_timeout()
                                || err_lower.contains("timed out")
                                || err_lower.contains("timeout")
                            {
                                (
                                    CompactString::const_new("upstream_timeout"),
                                    ErrorClass::Timeout,
                                    504,
                                )
                            } else {
                                (
                                    CompactString::const_new("upstream_transport_error"),
                                    ErrorClass::Transport,
                                    502,
                                )
                            };
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical: if google_uncertain {
                                    google_plan_uncertain_error(status)
                                } else {
                                    CanonicalStreamError {
                                        code,
                                        message: err_msg,
                                        status,
                                        retryable: true,
                                        is_context_length_exceeded: false,
                                    }
                                },
                                error_class,
                                retry_after_sec: None,
                                client_retry_after_sec: None,
                                quota_headers: None,
                                cooldown_scope: None,
                                retry_same_account: !google_uncertain,
                                wording_only_ban: false,
                                upstream_reason: None,
                                action_url: None,
                                html_or_edge_403: false,
                                quota_exhausted_confirmed: None,
                                auth_dead: false,
                                auth_dead_reason: None,
                            };
                            let pending = if codex_cancel_unconfirmed {
                                pending.with_unconfirmed_codex_cancel()
                            } else {
                                stop_uncertain(pending)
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                        && pending_gemini_continuation_clear.is_none()
                                        && (attempt_continuation_binding.is_some()
                                            || !attempt_continuation_call_ids.is_empty())
                                    {
                                        pending_gemini_continuation_clear = Some((
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.clone()),
                                            attempt_continuation_call_ids.clone(),
                                        ));
                                    }
                                    last_attempt_log_snap =
                                        Some(make_pre_dispatch_log_snap(&slot_ctx, None));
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
                                        if let Some((cid, cids)) =
                                            pending_gemini_continuation_clear.take()
                                        {
                                            clear_gemini_continuation_ids(
                                                self.gemini_tool_continuations(),
                                                None,
                                                cid.as_deref(),
                                                &cids,
                                            );
                                        }
                                    }
                                    self.record_terminal_attempt_failure(
                                        &ctx,
                                        &parsed_inbound,
                                        &facts,
                                        log_cfg,
                                        started_at,
                                        &pending,
                                        &resp,
                                        make_pre_dispatch_log_snap(&slot_ctx, None),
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
                        // Admission verifies cache reads against the subscription, while
                        // slot_ctx keeps the real account UUID for upstream and billing.
                        let snapshot = self.engine().config_snapshot();
                        let account = snapshot
                            .get_node(&node.node_key)
                            .and_then(|n| n.account_session_key.as_ref())
                            .filter(|key| !key.is_empty())
                            .unwrap_or(&slot_ctx.account_id);
                        turn.dispatch(&self.quota_reads, &node.node_key, account, hop_started_ms)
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
                let response_metadata = |channel| ResponseMetadata {
                    api_key_id: ctx.api_key.id.clone(),
                    root_session_id: effective_pre_session_id.clone(),
                    subagent_parent: effective_parent_session_id
                        .clone()
                        .filter(|_| effective_session_id_source.as_deref() == Some("subagent")),
                    input_audio,
                    codex_owner: (channel == TargetChannel::CodexOAuth).then(|| {
                        CodexResponseOwner {
                            node_key: node.node_key.clone(),
                            account_id: codex_account.map(CompactString::from),
                            kernel_account: attempt_meta.codex_kernel_account.clone(),
                        }
                    }),
                };
                let upstream_model = attempt_meta.upstream_model;
                let attempt_outbound_session_id = attempt_meta.outbound_session_id;
                diagnostics.observe_headers(&up_headers);
                let attempt_reasoning_effort = attempt_meta.actual_reasoning_effort;
                let attempt_has_tools = attempt_meta.has_tools;
                let attempt_outbound_capture = attempt_meta.outbound_capture;
                let attempt_persona_hide = attempt_meta.persona_hide;
                let attempt_persona_mask = attempt_meta.persona_mask;
                let attempt_codex_interrupt_transport = attempt_meta.codex_interrupt_transport;
                let attempt_service_tier_policy = attempt_meta.service_tier_policy;
                let attempt_outbound_service_tier = attempt_meta.outbound_service_tier;
                let attempt_service_tier_trace = attempt_meta.service_tier_trace;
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
                            intercept: attempt_intercept.clone(),
                        }
                    };

                inflight_guard.update_phase(|m| {
                    m.outbound_session_id = attempt_outbound_session_id
                        .as_deref()
                        .map(CompactString::from);
                    m.has_tools = Some(attempt_has_tools);
                });
                cancel_state.reset_attempt_observed_billing();
                cancel_state.dispatched = true;
                cancel_state.logged_vm_id = Some(logged_vm_id.clone());
                cancel_state.account_id = Some(slot_ctx.account_id.to_string());
                cancel_state.logged_usage_account_id = Some(logged_usage_account_id.clone());
                cancel_state.upstream_model = Some(upstream_model.clone());
                cancel_state.via_str = Some(target_channel_via(target_channel));
                cancel_state.target_channel = Some(target_channel);
                cancel_state.attempt_count = attempt_idx as i32;
                cancel_state.attempt_has_tools = attempt_has_tools;
                cancel_state.outbound_session_id =
                    session_id_for_log(attempt_outbound_session_id.as_deref());
                cancel_state.scheduler_session_id =
                    session_id_for_log(effective_pre_session_id.as_deref());
                cancel_state.inbound_device_id = session_id_for_log(effective_device_id.as_deref());
                cancel_state.reasoning_effort = attempt_reasoning_effort.clone();
                cancel_state.persona_hide = attempt_persona_hide.clone();
                cancel_state.cache_ttl = attempt_meta.effective_cache_ttl;
                cancel_state.fast_mode = false;
                cancel_state.service_tier_policy = attempt_service_tier_policy;
                cancel_state.outbound_service_tier = attempt_outbound_service_tier.clone();
                cancel_state.service_tier_trace = attempt_service_tier_trace.clone();

                // #4496: WebSocket turns report the account windows in-stream
                // (`codex.rate_limits`), not in per-turn response headers. Observe the body for
                // every Codex attempt, whichever transport or response path consumes it.
                // Also attach passive Codex degradation detection (`x-codex-safety-buffering-*`
                // headers + `response.top_p`) BEFORE downstream sanitization strips them.
                let mut codex_degraded_cell: Option<Arc<crate::codex_degraded::CodexDegradedCell>> =
                    None;
                if target_channel == TargetChannel::CodexOAuth {
                    if up_status.is_success() {
                        let request_specified_top_p = shared_flat.params.top_p.is_some()
                            || inbound_body_json.get("top_p").is_some_and(|v| !v.is_null())
                            || inbound_body_json
                                .get("response")
                                .and_then(|r| r.get("top_p"))
                                .is_some_and(|v| !v.is_null());
                        let is_audio_probe = crate::codex_degraded::is_internal_probe(
                            &ctx.api_key,
                            &ctx.headers,
                            facts.session_key.as_deref(),
                        );
                        codex_degraded_cell = crate::codex_degraded::CodexDegradedCell::new(
                            node.node_id.as_str(),
                            slot_ctx.account_id.as_str(),
                            ctx.request_id.as_str(),
                            upstream_model.as_str(),
                            &up_headers,
                            request_specified_top_p,
                            is_audio_probe,
                            self.codex_degraded_passive_hook().cloned(),
                        );
                    }
                    let (tap, frame_quota) = self.codex_rate_limit_tap(
                        node.node_key.clone(),
                        node.node_id.as_str(),
                        node.codex_grant.clone(),
                    );
                    let tap = tap.with_degraded_observer(codex_degraded_cell.clone());
                    up_stream = up_stream.with_codex_rate_limit_tap(tap);
                    if let Some((guard, _)) = active_lease.as_mut() {
                        guard.set_frame_quota(Some(frame_quota));
                    }
                }
                let crag_messages_400 = up_status == StatusCode::BAD_REQUEST
                    && matches!(up_stream, UnifiedRawStream::Crag(_))
                    && !draft.semantics().is_count_tokens
                    && vm_rec
                        .as_ref()
                        .is_some_and(|v| v.dataplane.eq_ignore_ascii_case("crag"));
                // #4590: `wrap` slots (`kin-kernel` + `cli-node`) return the upstream
                // `anthropic-ratelimit-unified-*` headers only in-stream (`event: response_headers`,
                // after `message_stop`), never on the UDS response head. Observe the body of every
                // Claude dataplane attempt whose head lacks them, so both passive sinks see them on
                // every response path. A head that has them (`crag-v2`) stays the single reading.
                if matches!(
                    target_channel,
                    TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                ) && !has_unified_quota_headers(&up_headers)
                {
                    let (tap, frame_quota) = self.anthropic_response_headers_tap(
                        node.node_key.clone(),
                        node.node_id.as_str(),
                        up_status,
                        hop_started_ms,
                    );
                    up_stream = up_stream.with_anthropic_response_headers_tap(tap);
                    if let Some((guard, _)) = active_lease.as_mut() {
                        guard.set_frame_quota(Some(frame_quota));
                    }
                }

                let codex_receipt = CodexReceipt::new(
                    &routing_snap.raw,
                    target_channel,
                    &up_headers,
                    up_status,
                    vm_rec.as_deref(),
                    &ctx.api_key,
                    panel_diagnostics,
                );

                let codex_ws_hop = target_channel == TargetChannel::CodexOAuth
                    && codex_ws_fallback::sent_over_ws(&up_headers);

                let make_400_guard = || {
                    let platform = risk_platform.filter(|_| !exempt_refusal_writeback)?;
                    Some(refusal::Upstream400Guard {
                        gate: Arc::clone(self.pre_dispatch()),
                        engine: Arc::clone(self.engine()),
                        node_key: node.node_key.clone(),
                        cooldown: routing_snap
                            .raw
                            .pointer("/failover/refusal_account_cooldown")
                            == Some(&Value::Bool(true)),
                        principal: RiskPrincipal::for_api_key(
                            &ctx.api_key,
                            resolve_risk_session_id(
                                &ctx.headers,
                                effective_pre_session_id.as_ref(),
                                facts.session_key.as_deref(),
                            ),
                            effective_device_id.clone(),
                            ctx.client_ip.clone(),
                        ),
                        platform,
                        protocol: inbound_proto,
                        model: facts.requested_model.clone(),
                        target: target_channel,
                        check_state_mismatch: target_channel == TargetChannel::GeminiCrag
                            && !is_gemini_compact
                            && attempt_draft_tool_validation.is_self_consistent(),
                        raw_body: ctx.raw_body.clone(),
                        inbound_json: inbound_body_json_arc.clone(),
                        inflight: inflight_token.clone(),
                    })
                };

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
                    let mut audio_failover = None;
                    let mut crag_local_validation = false;
                    let mut local_cooldown_sec = None;
                    let mut anthropic_body_veto = false;
                    if let Ok(body) = serde_json::from_slice::<Value>(&err_bytes) {
                        diagnostics.observe_body(&body);
                        anthropic_body_veto =
                            is_anthropic_target && gateway_proto::anthropic_retry_veto(&body);
                        if matches!(
                            target_channel,
                            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                        ) && up_status == StatusCode::TOO_MANY_REQUESTS
                        {
                            local_cooldown_sec = failure_and_retry::crag_local_cooldown_sec(&body);
                        }
                        crag_local_validation = crag_messages_400
                            && failure_and_retry::is_crag_local_validation(&up_headers, &body);
                        if input_audio
                            && target_channel == TargetChannel::CodexOAuth
                            && up_status == StatusCode::BAD_REQUEST
                            && up_headers
                                .get("x-kin-upstream-sent")
                                .is_some_and(|v| v == "1")
                        {
                            audio_failover = failure_and_retry::codex_audio_failover(&body);
                        }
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
                    let siwc_code = (target_channel == TargetChannel::Siwc)
                        .then(|| siwc_error_code(&err_text))
                        .flatten();
                    if target_channel == TargetChannel::Siwc
                        && up_status == StatusCode::UNAUTHORIZED
                        && !siwc_401_refreshed
                    {
                        siwc_401_refreshed = true;
                        if let Some(provider) = self.siwc_provider() {
                            match tokio::time::timeout_at(
                                tokio::time::Instant::from_std(deadline),
                                provider.force_refresh(slot_ctx.slot_id.as_str()),
                            )
                            .await
                            {
                                Ok(Ok(_)) => {
                                    tracing::info!(
                                        request_id = %ctx.request_id,
                                        vm_id = %slot_ctx.slot_id,
                                        "SIWC 401 refresh succeeded; replaying on the same slot"
                                    );
                                    continue;
                                }
                                Ok(Err(error)) => {
                                    siwc_refresh_rejected = matches!(
                                        error,
                                        crate::siwc::SiwcCredentialError::ReauthRequired
                                    );
                                    siwc_refresh_unavailable = !siwc_refresh_rejected;
                                }
                                Err(_) => siwc_refresh_unavailable = true,
                            }
                        } else {
                            siwc_refresh_unavailable = true;
                        }
                    }
                    let failover_veto = anthropic_body_veto
                        || should_failover_header_or_body(&up_headers, Some(&err_text))
                            == Some(false);
                    // Passive telemetry can lock an account before failover classification.
                    // Keep model text out of both that path and the reactive 400 retries.
                    let crag_class = (target_channel == TargetChannel::GeminiCrag).then(|| {
                        classify_gemini_upstream_response(
                            up_status,
                            &up_headers,
                            Some(&err_text),
                            self.engine().now_ms(),
                        )
                    });
                    let image_blocked = crag_class
                        .as_ref()
                        .is_some_and(|class| class.reason == IMAGE_GENERATION_BLOCKED);
                    let diagnostic_body = (!image_blocked).then_some(err_text.as_str());
                    let codex_quota = if target_channel == TargetChannel::CodexOAuth {
                        self.apply_codex_response(
                            node.node_key.clone(),
                            node.node_id.as_str(),
                            &node.codex_grant,
                            up_status,
                            &up_headers,
                            Some(&err_text),
                        )
                    } else {
                        let _ = apply_upstream_attempt_response_telemetry(
                            self.engine(),
                            node.node_key.clone(),
                            up_status,
                            &up_headers,
                            diagnostic_body,
                            hop_started_ms,
                        );
                        None
                    };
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

                    // The upstream WebSocket broke or went idle before its first event. Resend the
                    // whole request once over HTTP on this slot; its later requests skip WebSocket
                    // for a while. The slot itself is not reported as failed.
                    if codex_ws_hop
                        && codex_ws_fallback::is_ws_transport_failure(
                            up_status,
                            &up_headers,
                            &err_text,
                        )
                    {
                        codex_ws_fallback::cool_slot_ws_at(
                            self.codex_ws_recovery(),
                            slot_ctx.slot_id.as_str(),
                            Instant::now(),
                        );
                        if codex_http_fallback.claim(deadline) {
                            tracing::warn!(
                                request_id = %ctx.request_id,
                                vm_id = %node.node_id,
                                "codex upstream websocket failed before the first event; resending once over http"
                            );
                            continue;
                        }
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
                                    self.refresh_codex_per_slot_if_eligible(vm, &node.codex_grant),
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
                                    Ok(CodexAccessRefreshOutcome::GrantDead {
                                        reason,
                                        grant,
                                        observed_at_ms,
                                    }) => {
                                        tracing::warn!(
                                            request_id = %ctx.request_id,
                                            vm_id = %node.node_id,
                                            reason = %reason,
                                            "codex per-slot 401 refresh grant dead; marking slot unschedulable"
                                        );
                                        if crate::FailoverRunner::report_codex_revocation(
                                            self.engine(),
                                            node.node_key.clone(),
                                            &grant,
                                            observed_at_ms,
                                            reason.clone(),
                                        ) {
                                            codex_refresh_grant_dead_reason = Some(reason);
                                        }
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
                        if !failover_veto && learned_any && beta_strip_retries < 2 {
                            beta_strip_retries += 1;
                            continue;
                        }
                    }

                    if !failover_veto
                        && should_repair_thinking_signature(
                            eff_cfg.signature_repair,
                            draft.preserve_thinking_signatures,
                            target_channel,
                            up_status,
                            &err_text,
                        )
                    {
                        if !thinking_sig_pool_retried
                            && !thinking_sig_retried
                            && attempt_anthropic_sanitizer_cfg.thinking_signature_pool.mode
                                == gateway_sanitize::anthropic::ThinkingSignaturePoolMode::Compat
                            && attempt_anthropic_sanitizer_cfg
                                .should_replace_thinking_signatures(&slot_ctx)
                            && draft.items().iter().any(|it| {
                                matches!(
                                    &it.block,
                                    FlatBlock::Thinking {
                                        signature: Some(sig),
                                        ..
                                    } if sig.proto == gateway_ir::VendorProto::Anthropic
                                        && !sig.raw_signature.is_empty()
                                )
                            })
                        {
                            for it in draft.items() {
                                if let FlatBlock::Thinking {
                                    signature: Some(sig),
                                    ..
                                } = &it.block
                                    && sig.proto == gateway_ir::VendorProto::Anthropic
                                    && !sig.raw_signature.is_empty()
                                {
                                    gateway_proto::wire::anthropic::record_foreign_anthropic_signature_if_unknown(
                                        &sig.raw_signature,
                                    );
                                }
                            }
                            thinking_sig_pool_retried = true;
                            continue;
                        }
                        if !thinking_sig_retried {
                            thinking_sig_retried = true;
                            continue;
                        }
                    }

                    // Anthropic `Advisor tool result content could not be processed` 400 (foreign /
                    // corrupted / replayed advisor `encrypted_content`): mark every replayed advisor
                    // blob invalid and retry once on the same slot with advisor history stripped.
                    if is_anthropic_target
                        && !failover_veto
                        && !advisor_result_retried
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

                    if matches!(
                        target_channel,
                        TargetChannel::CodexOAuth
                            | TargetChannel::Siwc
                            | TargetChannel::ApiDirect(
                                WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
                            )
                    ) && attempt_service_tier_policy
                        == gateway_ir::PoolServiceTierPolicy::ForceFast
                        && attempt_outbound_service_tier.as_deref() == Some("priority")
                        && !service_tier_fallback_retried
                        && attempt_prep::is_unsupported_service_tier_400(up_status, &err_text)
                    {
                        service_tier_fallback_retried = true;
                        let scope = if !slot_ctx.slot_id.is_empty() {
                            slot_ctx.slot_id.as_str()
                        } else if target_channel.is_api_direct() {
                            "openai_api_direct"
                        } else {
                            "codex_vm"
                        };
                        let base_model = gateway_platform::codex_oauth::resolve_codex_fast_alias(
                            &upstream_model,
                        )
                        .0;
                        self.unfit_cache().mark_unfit(
                            gateway_platform::UnfitFeatureKey::UnsupportedField {
                                target_scope: CompactString::new(scope),
                                model: CompactString::new(base_model),
                                field_name: CompactString::const_new("service_tier:priority"),
                            },
                        );
                        slot_ctx.service_tier_priority_supported = Some(false);
                        slot_ctx.service_tier_fallback_reason = Some(CompactString::const_new(
                            if target_channel.is_api_direct() {
                                "endpoint_unsupported"
                            } else {
                                "account_unsupported"
                            },
                        ));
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
                        && !image_blocked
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

                    // Cold-start reactive 400 self-heal for CRAGGemini stateful tool/conversation
                    // mismatch (e.g. `vm2api` restarted or TTL expired while CRAGGemini still holds
                    // stale session state on `base_conv_id`). Never sends `x-craggemini-session-reset`
                    // and never clears sibling continuation bindings — isolates onto `cs_<branch>`.
                    if target_channel == TargetChannel::GeminiCrag
                        && !image_blocked
                        && !is_gemini_compact
                        && !is_ephemeral_probe
                        && gemini_state_mismatch_retry_salt.is_none()
                        && attempt_base_gemini_conv_id.is_some()
                        && attempt_draft_tool_validation.is_self_consistent()
                        && let Some(mismatch_tag) = classify_craggemini_stateful_tool_mismatch_400(
                            up_status.as_u16(),
                            None,
                            &err_text,
                            None,
                        )
                    {
                        if let Some(base_cid) = attempt_base_gemini_conv_id.as_deref() {
                            let conflicted_cid =
                                attempt_routed_gemini_conv_id.as_deref().unwrap_or(base_cid);
                            hop1_routed_conv_hash = Some(short_hash_12(conflicted_cid));
                            self.gemini_conversation_lineage().mark_conv_conflicted(
                                slot_ctx.account_id.as_str(),
                                base_cid,
                                conflicted_cid,
                            );
                        }
                        hop1_account_hash = Some(short_hash_12(slot_ctx.account_id.as_str()));
                        hop1_state_mismatch_error = Some(mismatch_tag);
                        gemini_state_mismatch_retry_salt = Some(1);
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            env_id = %node.node_id,
                            status = up_status.as_u16(),
                            hop1_mismatch = mismatch_tag,
                            continuation_source = gemini_continuation_source,
                            lineage_branched = gemini_lineage_branched,
                            trailing_tool_ids_isolated = gemini_trailing_tool_ids_isolated,
                            slot_switched = sticky_switched,
                            session_purified = session_purified,
                            sticky_generation = acquired.sticky_generation,
                            reset_generation = acquired.reset_generation,
                            routed_conv_hash = hop1_routed_conv_hash.as_deref().unwrap_or(""),
                            "craggemini returned stateful tool mismatch 400 for self-consistent draft; retrying once on same slot with isolated branch conversation_id"
                        );
                        continue;
                    }

                    let is_ctx_overflow =
                        diagnostic_body.is_some_and(is_context_length_exceeded_message);
                    if target_channel == TargetChannel::GoogleAiPlan
                        && allow_fallback_to_crag
                        && !auto_fallback_to_crag_used
                        && !is_ctx_overflow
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
                    let mut class = if let Some(class) = crag_class {
                        class
                    } else if target_channel == TargetChannel::GoogleAiPlan {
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
                                let base = classify_gemini_provider_response(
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
                        classify_gemini_provider_response(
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
                    if target_channel == TargetChannel::Siwc {
                        if let Some(code) = siwc_code.as_deref() {
                            class.reason = CompactString::from(code);
                        }
                        match siwc_code.as_deref() {
                            Some("subscription_sharing_invalid_user") => {
                                class.retryable = false;
                                class.retry_same_account = false;
                                class.auth_dead = siwc_refresh_rejected
                                    || (siwc_401_refreshed && !siwc_refresh_unavailable);
                            }
                            Some("subscription_sharing_user_not_eligible") => {
                                class.error_class = ErrorClass::Client4xx;
                                class.retryable = false;
                                class.retry_same_account = false;
                                class.auth_dead = false;
                            }
                            Some(
                                "subscription_sharing_route_not_supported"
                                | "chatpass_v2_scope_not_authorized"
                                | "chatpass_v2_invalid_authorization_context",
                            ) => {
                                class.error_class = ErrorClass::Client4xx;
                                class.retryable = false;
                                class.retry_same_account = false;
                                class.auth_dead = false;
                            }
                            Some("subscription_sharing_usage_limit_exceeded") => {
                                class.error_class = ErrorClass::QuotaExhausted;
                                class.retryable = true;
                                class.retry_same_account = false;
                                class.retry_after_sec = None;
                                class.quota_exhausted_confirmed = None;
                            }
                            Some(
                                "subscription_sharing_usage_unavailable"
                                | "subscription_sharing_user_unavailable",
                            ) => {
                                class.error_class = ErrorClass::Server5xx;
                                class.retryable = true;
                                class.retry_same_account = true;
                            }
                            _ if matches!(
                                up_status,
                                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                            ) =>
                            {
                                class.error_class = ErrorClass::Client4xx;
                                class.retryable = false;
                                class.retry_same_account = false;
                                class.auth_dead = false;
                            }
                            _ => {}
                        }
                        if up_status == StatusCode::UNAUTHORIZED && siwc_refresh_rejected {
                            class.error_class = ErrorClass::AuthError;
                            class.retryable = false;
                            class.retry_same_account = false;
                            class.auth_dead = true;
                        }
                    }
                    if target_channel == TargetChannel::Siwc
                        && up_status == StatusCode::SERVICE_UNAVAILABLE
                        && matches!(
                            siwc_code.as_deref(),
                            Some(
                                "subscription_sharing_usage_unavailable"
                                    | "subscription_sharing_user_unavailable"
                            )
                        )
                    {
                        if siwc_transient_retries < 2 && Instant::now() < deadline {
                            let delay_ms = 100u64 << siwc_transient_retries;
                            siwc_transient_retries += 1;
                            tokio::time::sleep(Duration::from_millis(
                                delay_ms.min(
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .as_millis() as u64,
                                ),
                            ))
                            .await;
                            continue;
                        }
                        class.retryable = false;
                        class.retry_same_account = false;
                    }
                    if target_channel == TargetChannel::Siwc
                        && (class.auth_dead
                            || siwc_code.as_deref()
                                == Some("subscription_sharing_user_not_eligible"))
                        && let Some(provider) = self.siwc_provider()
                    {
                        let detail =
                            serde_json::from_str::<Value>(&err_text)
                                .ok()
                                .and_then(|body| {
                                    body.pointer("/error/message")
                                        .and_then(Value::as_str)
                                        .or_else(|| body.get("message").and_then(Value::as_str))
                                        .map(str::to_owned)
                                });
                        let report_code = if siwc_refresh_rejected {
                            Some("subscription_sharing_invalid_user")
                        } else {
                            siwc_code.as_deref()
                        };
                        provider.report_error(
                            slot_ctx.slot_id.as_str(),
                            up_status,
                            report_code,
                            detail.as_deref(),
                        );
                    }
                    if host_model_test {
                        let _ = GEMINI_MODEL_TEST.try_with(|result| {
                            result.replace(Some(gemini_test_error(
                                up_status,
                                &err_text,
                                &class,
                                gemini_quota_group.as_deref(),
                                self.engine().now_ms(),
                            )));
                        });
                    }
                    if let Some(reason) = codex_refresh_grant_dead_reason {
                        class.error_class = ErrorClass::PermanentBan;
                        class.auth_dead = true;
                        class.retryable = true;
                        class.retry_same_account = false;
                        class.reason = reason;
                    }
                    if failover_veto {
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
                    if !exempt_gemini_429_attempt_err && !image_blocked {
                        if let Some(obs) = self.observability() {
                            let prov = credential_lifecycle_provider(target_channel);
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
                        && risk_platform.is_some()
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
                    let sub_key_retryable = !is_ctx_overflow
                        && !(is_anthropic_target && failover_veto)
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
                    let audio_unsupported = audio_failover.is_some();
                    if let Some(allow_retry) = audio_failover {
                        canonical.retryable = allow_retry
                            && !failover_veto
                            && !bound_audio
                            && active_lease
                                .as_ref()
                                .is_some_and(|(guard, _)| !guard.is_committed())
                            && !heartbeat_sent()
                            && can_switch_next(distinct_nodes.len())
                            && total_hops < max_attempts;
                        canonical.message = "Audio input is not supported by this model.".into();
                        canonical.code = "invalid_value".into();
                        class.error_class = ErrorClass::Client4xx;
                        class.retry_same_account = false;
                    } else if account_model_unsupported {
                        canonical.retryable = true;
                    }
                    let raw_upstream_error_message = canonical.message.clone();
                    let gem_error_details = if is_gemini_channel && !log_cfg.is_off() {
                        let flavour = (up_status == StatusCode::TOO_MANY_REQUESTS)
                            .then(|| {
                                gemini_429_flavour_details_json(
                                    &mut diagnostics.error_details,
                                    up_status.as_u16(),
                                    Some(class.reason.as_str()),
                                    &err_text,
                                )
                            })
                            .flatten();
                        merge_gemini_lineage_telemetry_for_error(
                            &diagnostics.error_details,
                            flavour,
                        )
                    } else {
                        None
                    };
                    let mut refusal_block_details: Option<String> = None;

                    // Reactively trip the local tool-continuation circuit breaker when CRAG /
                    // Anthropic rejects an unauthorized tool continuation (`provider stop did not
                    // authorize tool continuation`), preventing client retry storms from spamming
                    // upstream accounts.
                    let unauthorized_tool_continuation = model_family == ModelFamily::Claude
                        && is_unauthorized_tool_continuation_error(
                            up_status.as_u16(),
                            Some(canonical.code.as_str()),
                            &err_text,
                        );
                    if unauthorized_tool_continuation {
                        let cont_scope = tool_continuation_session_scope(
                            ctx.api_key.id.as_str(),
                            effective_pre_session_id.as_deref(),
                            facts.session_key.as_deref(),
                        );
                        self.non_resumable_tool_continuations()
                            .record_unauthorized_continuation_400(
                                ctx.api_key.id.as_str(),
                                cont_scope.as_deref(),
                                &claude_trailing_tool_ids,
                            );
                        canonical.retryable = false;
                        class.retryable = false;
                        class.retry_same_account = false;
                    }

                    if !canonical.retryable
                        && !image_blocked
                        && !audio_unsupported
                        && !crag_local_validation
                        && refusal::is_safe_jev_non_2xx_policy_rejection(
                            risk_platform,
                            target_channel,
                            up_status.as_u16(),
                            Some(canonical.code.as_str()),
                            &err_text,
                            canonical.is_context_length_exceeded,
                        )
                    {
                        refusal::report_safe_jev_policy_rejection(
                            self.pre_dispatch().as_ref(),
                            &ctx,
                            inbound_proto,
                            risk_platform,
                            target_channel,
                            up_status.as_u16(),
                            inbound_body_json_arc.as_ref(),
                            &ctx.raw_body,
                            gateway_risk::FeedbackJsonInput::RawErrorText {
                                code: canonical.code.to_string(),
                                text: err_text.clone(),
                            },
                            err_text.len(),
                        );
                    }

                    if up_status == StatusCode::BAD_REQUEST
                        && !image_blocked
                        && !audio_unsupported
                        && !crag_local_validation
                        && let Some(guard) = make_400_guard()
                        && let Some(block) = guard
                            .evaluate(&ctx, &canonical, Some(&err_text), Some(deadline))
                            .await
                    {
                        canonical = block.client;
                        refusal_block_details = Some(block.details.to_string());
                    }
                    let replaced_with_400_copy = refusal_block_details.is_some();

                    let crag_cooldown_details = diagnostics
                        .error_details
                        .get("cooldown_source")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|source| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("cooldown_source".into(), Value::String(source.to_owned()));
                            if let Some(scope) = diagnostics
                                .error_details
                                .get("error_scope")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                obj.insert("error_scope".into(), Value::String(scope.to_owned()));
                            }
                            if let Some(sec) = diagnostics
                                .error_details
                                .get("cooldown_remaining_sec")
                                .and_then(Value::as_u64)
                                .filter(|&s| s > 0)
                            {
                                obj.insert("cooldown_remaining_sec".into(), Value::from(sec));
                                let until_ms = self
                                    .engine()
                                    .now_ms()
                                    .saturating_add(sec.saturating_mul(1000));
                                obj.insert(
                                    "cooldown_until".into(),
                                    Value::String(crate::error::format_utc_rfc3339_ms(until_ms)),
                                );
                            }
                            Value::Object(obj).to_string()
                        });

                    let context_overflow_observe_details = if is_ctx_overflow
                        && let Some(ctx_base) = pending_context_baseline.take()
                    {
                        ctx_base
                            .commit_upstream_overflow(&canonical.message)
                            .and_then(|v| {
                                serde_json::to_string(&json!({ "context_limit_observe": v })).ok()
                            })
                    } else {
                        None
                    };
                    let failure_snapshot = || LastAttemptLogSnapshot {
                        upstream_error_message: Some(raw_upstream_error_message),
                        error_details: refusal_block_details
                            .clone()
                            .or_else(|| gem_error_details.clone())
                            .or_else(|| crag_cooldown_details.clone())
                            .or_else(|| context_overflow_observe_details.clone()),
                        ..make_post_dispatch_log_snap(
                            Some(up_status.as_u16() as i32),
                            extract_upstream_error_type(&err_text),
                            class.refusal,
                        )
                    };

                    let non_2xx_quota_headers = if target_channel == TargetChannel::CodexOAuth {
                        codex_quota
                    } else {
                        to_scheduler_quota_headers_with_context(
                            &up_headers,
                            diagnostic_body,
                            self.engine().now_ms(),
                        )
                    };
                    let is_individual_quota = is_gemini_individual_quota_text(&err_text)
                        || is_gemini_individual_quota_text(&canonical.message)
                        || (is_gemini_channel && class.error_class == ErrorClass::QuotaExhausted);
                    let failure_error_class =
                        if up_status == StatusCode::TOO_MANY_REQUESTS && is_individual_quota {
                            ErrorClass::QuotaExhausted
                        } else {
                            class.error_class
                        };
                    let siwc_auth_dead = target_channel == TargetChannel::Siwc && class.auth_dead;
                    let pending = PendingAttemptFailure {
                        scheduler_signature: if image_blocked {
                            Some(class.reason.clone())
                        } else if audio_unsupported {
                            Some(CODEX_AUDIO_UNSUPPORTED_SIGNATURE.into())
                        } else if local_cooldown_sec.is_some() {
                            Some(scheduler_core::health::KERNEL_LOCAL_COOLDOWN_SIGNATURE.into())
                        } else if class.reason.as_str()
                            == scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE
                        {
                            Some(scheduler_core::health::MODEL_CAPACITY_RATE_LIMIT_SIGNATURE.into())
                        } else {
                            account_model_unsupported.then(|| {
                                scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE.into()
                            })
                        },
                        canonical: canonical.clone(),
                        error_class: failure_error_class,
                        retry_after_sec: local_cooldown_sec.or(class.retry_after_sec),
                        client_retry_after_sec: None,
                        quota_headers: non_2xx_quota_headers,
                        cooldown_scope: gap_cooldown_scope
                            .or_else(|| fable_cooldown_scope(class.reason.as_str())),
                        retry_same_account: class.retry_same_account,
                        wording_only_ban: class.wording_only_ban,
                        upstream_reason: class.upstream_reason.clone(),
                        action_url: class.action_url.clone(),
                        html_or_edge_403: class.html_or_edge_403,
                        quota_exhausted_confirmed: class.quota_exhausted_confirmed,
                        auth_dead: siwc_auth_dead,
                        auth_dead_reason: siwc_auth_dead
                            .then(|| CompactString::const_new("siwc_auth_failed")),
                    }
                    .with_frame_observation(
                        active_lease
                            .as_ref()
                            .and_then(|(g, _)| g.frame_observation())
                            .as_ref(),
                        None,
                    );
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
                        has_backup_candidate,
                        &mut account_model_unsupported_nodes,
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
                            if (audio_unsupported
                                || is_upstream_model_gate_error(
                                    up_status.as_u16(),
                                    class.reason.as_str(),
                                    &err_text,
                                )
                                || class.reason.as_str() == "gemini_model_unavailable")
                                && !attempt_model_gated_nodes.contains(&node.node_key)
                            {
                                attempt_model_gated_nodes.push(node.node_key.clone());
                            }
                            last_attempt_log_snap = Some(failure_snapshot());
                            last_attempt_failure = Some(pending);
                            break;
                        }
                        UnifiedAttemptFailureAction::ReturnImmediate(_)
                            if pending.is_gemini_model_quota() =>
                        {
                            last_attempt_log_snap = Some(failure_snapshot());
                            last_attempt_failure = Some(pending);
                            break 'attempts;
                        }
                        UnifiedAttemptFailureAction::ReturnImmediate(r) => {
                            if replaced_with_400_copy || unauthorized_tool_continuation {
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

                let codex_quota = if target_channel == TargetChannel::CodexOAuth {
                    self.apply_codex_response(
                        node.node_key.clone(),
                        node.node_id.as_str(),
                        &node.codex_grant,
                        up_status,
                        &up_headers,
                        None,
                    )
                } else {
                    let _ = apply_upstream_attempt_response_telemetry(
                        self.engine(),
                        node.node_key.clone(),
                        up_status,
                        &up_headers,
                        None,
                        hop_started_ms,
                    );
                    None
                };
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
                let quota_hdrs = if target_channel == TargetChannel::CodexOAuth {
                    codex_quota
                } else {
                    to_scheduler_quota_headers(&up_headers)
                };

                let content_type_lower = up_headers
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let upstream_is_sse = content_type_lower.contains("text/event-stream");
                diagnostics.anthropic_retry_veto = (is_anthropic_target && upstream_is_sse)
                    .then(|| should_failover_header_or_body(&up_headers, None) == Some(false));

                // Only terminal errors from an SSE upstream qualify. Retry/repair decisions
                // have already run, and the log must retain the original provider message.
                let finish_sse_failure =
                    async |mut pending: PendingAttemptFailure,
                           mut resp: RenderedClientResponse,
                           mut snap: LastAttemptLogSnapshot| {
                        if upstream_is_sse
                            && pending.canonical.status == 400
                            && pending.error_class != ErrorClass::ContextTooLong
                            && let Some(guard) = make_400_guard()
                            && let Some(block) = guard
                                .evaluate(&ctx, &pending.canonical, None, Some(deadline))
                                .await
                        {
                            snap.upstream_status = Some(i32::from(pending.canonical.status));
                            snap.upstream_error_message = Some(pending.canonical.message);
                            snap.upstream_type = Some(pending.canonical.code.to_string());
                            snap.refusal = block.client.code == "refusal_guard";
                            snap.error_details = Some(block.details.to_string());
                            pending.canonical = block.client;
                            resp = with_no_retry_header(write_error_as(
                                inbound_proto,
                                &pending.canonical,
                            ));
                        }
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
                        Ok(UnifiedExecutionOutcome::Immediate(resp))
                    };

                let effective_cache_ttl = attempt_meta
                    .effective_cache_ttl
                    .or_else(|| Some(resolve_proto_cache_ttl(&draft, &routing_snap.raw)));
                let effective_fast_mode = if matches!(
                    target_channel,
                    TargetChannel::CodexOAuth
                        | TargetChannel::Siwc
                        | TargetChannel::ApiDirect(
                            WireProtocol::OpenAiResponses | WireProtocol::OpenAiChat
                        )
                ) && attempt_service_tier_policy
                    != gateway_ir::PoolServiceTierPolicy::FollowClient
                {
                    attempt_outbound_service_tier.as_deref().is_some_and(|st| {
                        let lower = st.trim().to_ascii_lowercase();
                        lower == "priority" || lower == "fast"
                    })
                } else {
                    draft.params().service_tier.as_deref().is_some_and(|st| {
                        let lower = st.trim().to_ascii_lowercase();
                        lower == "priority" || lower == "fast"
                    })
                };
                cancel_state.cache_ttl = effective_cache_ttl;
                cancel_state.fast_mode = effective_fast_mode;
                cancel_state.persona_hide = attempt_persona_hide.clone();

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
                        && reply_translation.is_none()
                        && matches!(
                            target_channel,
                            TargetChannel::CcNativeCrag
                                | TargetChannel::CcNativeShm
                                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
                        )
                        && client_output_limiter.is_none()
                        && !draft.id_map.has_redactions()
                        && !draft.id_map.has_tool_param_rewrites();

                    if native_anthropic_nonstream_eligible {
                        let tool_name_restore = draft.id_map.tool_name_restore_map();
                        let tool_id_restore = draft.id_map.tool_id_restore_map();
                        let effective_tool_id_seed = draft
                            .id_map
                            .tool_id_seed()
                            .map(str::to_owned)
                            .or_else(|| slot_ctx.tool_id_seed.as_deref().map(str::to_owned));
                        let native_res = non_stream_finalize::collect_native_anthropic_non_stream(
                            &mut up_stream,
                            upstream_is_sse,
                            &mut collection,
                            &mut diagnostics,
                            cancel_state,
                            non_stream_finalize::NativeAnthropicRestoreCtx {
                                account_id: slot_ctx.account_id.as_str(),
                                effective_tool_id_seed: effective_tool_id_seed.as_deref(),
                                tool_id_restore: &tool_id_restore,
                                tool_name_restore: &tool_name_restore,
                                text_path_restore: draft
                                    .id_map
                                    .has_text_path_rewrites()
                                    .then_some(&draft.id_map),
                                thinking_sig_cipher: self.thinking_sig_cipher().map(Arc::as_ref),
                            },
                        )
                        .await;

                        match native_res {
                            Ok(native) => {
                                cancel_state.observe_usage(&native.usage);
                                cancel_state.observe_service_tier(native.service_tier.as_deref());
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
                                if let Some(hp) = pending_home_path_commit.take()
                                    && let Some(ref sk) = hp.session_key
                                {
                                    self.session_home_paths()
                                        .record_shared(sk.clone(), Arc::clone(&hp.state));
                                }
                                if let Some(br) = pending_brand_commit.take()
                                    && let Some(ref sk) = br.session_key
                                {
                                    self.session_brands()
                                        .record_shared(sk.clone(), Arc::clone(&br.state));
                                }
                                if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                    hb.stop();
                                }
                                if let Some((guard, _)) = active_lease.take() {
                                    if let Some(ticket) = &session_confirmation {
                                        ticket.commit(self.auth_store().as_ref()).await;
                                    }
                                    let _ = guard.commit();
                                    // A non-streaming attempt has no first token, and `started_at` is the
                                    // request clock (queue wait + earlier attempts + the whole response).
                                    // Report no TTFT, so a long non-streaming job cannot look like a slow
                                    // node in the quality EWMA and trip the sticky escape.
                                    let history_restored =
                                        history.as_ref().is_some_and(|ticket| ticket.restored);
                                    if let Some(ticket) = history.take() {
                                        ticket.commit(native.usage);
                                    }
                                    if let Some(ctx_base) = pending_context_baseline.take() {
                                        if let Some(obs) = ctx_base.commit(
                                            native.usage,
                                            native.message_id.as_deref(),
                                            native.web_search_requests > 0
                                                || native.usage_iterations.is_some(),
                                            history_restored,
                                        ) {
                                            diagnostics
                                                .error_details
                                                .insert("context_limit_observe".into(), obs);
                                        }
                                    }
                                    let _ = guard.release_ok(None, None, quota_hdrs);
                                }
                                let rendered = self
                                    .finalize_native_anthropic_non_stream_response(
                                        native,
                                        cancel_state,
                                        reply_translation.as_ref(),
                                        non_stream_finalize::NativeAnthropicFinalizeArgs {
                                            ctx: &ctx,
                                            parsed_inbound: &parsed_inbound,
                                            inbound_body_json,
                                            facts: &facts,
                                            slot_ctx: &slot_ctx,
                                            node_id: &node.node_id,
                                            upstream_model: &upstream_model,
                                            target_channel,
                                            is_official_aux,
                                            risk_platform: risk_platform
                                                .filter(|_| !exempt_refusal_writeback),
                                            attempt_outbound_epoch: attempt_outbound_epoch.as_str(),
                                            effective_pre_session_id: &effective_pre_session_id,
                                            effective_client_session_id:
                                                &effective_client_session_id,
                                            attempt_outbound_session_id:
                                                &attempt_outbound_session_id,
                                            effective_device_id: &effective_device_id,
                                            attempt_reasoning_effort: &attempt_reasoning_effort,
                                            attempt_has_tools,
                                            attempt_idx,
                                            total_hops,
                                            hop_started_ms,
                                            attempt_queue_wait_ms,
                                            attempt_scheduling_ms,
                                            diagnostics: &diagnostics,
                                            cc_identity,
                                            up_headers: &up_headers,
                                            attempt_persona_mask: &attempt_persona_mask,
                                            attempt_persona_hide: &attempt_persona_hide,
                                            effective_cache_ttl,
                                            effective_fast_mode,
                                            jev_state: &jev_state,
                                            intercept: &attempt_intercept,
                                            started_at,
                                            deadline,
                                            inflight_token: &inflight_token,
                                            log_cfg,
                                            attempt_outbound_capture,
                                        },
                                    )
                                    .await;
                                return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                            }
                            Err(err) => {
                                cancel_state.reset_attempt_observed_billing();
                                let retry_veto = diagnostics.anthropic_retry_veto == Some(true);
                                if !retry_veto
                                    && let Ok(st) = StatusCode::from_u16(err.status)
                                    && should_repair_thinking_signature(
                                        eff_cfg.signature_repair,
                                        draft.preserve_thinking_signatures,
                                        target_channel,
                                        st,
                                        &err.message,
                                    )
                                {
                                    if !thinking_sig_pool_retried
                                        && !thinking_sig_retried
                                        && attempt_anthropic_sanitizer_cfg
                                            .thinking_signature_pool
                                            .mode
                                            == gateway_sanitize::anthropic::ThinkingSignaturePoolMode::Compat
                                        && attempt_anthropic_sanitizer_cfg
                                            .should_replace_thinking_signatures(&slot_ctx)
                                        && draft.items().iter().any(|it| {
                                            matches!(
                                                &it.block,
                                                FlatBlock::Thinking {
                                                    signature: Some(sig),
                                                    ..
                                                } if sig.proto
                                                    == gateway_ir::VendorProto::Anthropic
                                                    && !sig.raw_signature.is_empty()
                                            )
                                        })
                                    {
                                        for it in draft.items() {
                                            if let FlatBlock::Thinking {
                                                signature: Some(sig),
                                                ..
                                            } = &it.block
                                                && sig.proto == gateway_ir::VendorProto::Anthropic
                                                && !sig.raw_signature.is_empty()
                                            {
                                                gateway_proto::wire::anthropic::record_foreign_anthropic_signature_if_unknown(
                                                    &sig.raw_signature,
                                                );
                                            }
                                        }
                                        thinking_sig_pool_retried = true;
                                        continue;
                                    }
                                    if !thinking_sig_retried {
                                        thinking_sig_retried = true;
                                        continue;
                                    }
                                }
                                let pending = PendingAttemptFailure::from_canonical(
                                    err,
                                    quota_hdrs.clone(),
                                    true,
                                )
                                .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                .with_codex_account_model_unsupported(target_channel)
                                .with_frame_observation(
                                    active_lease
                                        .as_ref()
                                        .and_then(|(g, _)| g.frame_observation())
                                        .as_ref(),
                                    parse_retry_after_sec(&up_headers, self.engine().now_ms()),
                                )
                                .with_retry_veto(retry_veto);
                                let pending = guard_stream_failure(pending);
                                push_pre_commit_auth_dead_telemetry_with_hook(
                                    self.engine(),
                                    &node.node_key,
                                    &pending,
                                    Some(hop_started_ms),
                                    self.claude_auth_dead_hook.get(),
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
                                    has_backup_candidate,
                                    &mut account_model_unsupported_nodes,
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
                                        return finish_sse_failure(
                                            pending,
                                            resp,
                                            make_post_dispatch_log_snap(
                                                Some(up_status.as_u16() as i32),
                                                None,
                                                false,
                                            ),
                                        )
                                        .await;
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
                        cancel_state,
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
                        Ok((collected, up_service_tier, extra_billing)) => {
                            let (attempt_persona_hide, attempt_persona_mask) =
                                response_stream::kernel_prompt_audit(&decoder)
                                    .map(|(hide, mask)| (hide.cloned(), mask.cloned()))
                                    .unwrap_or((attempt_persona_hide, attempt_persona_mask));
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
                            let committed_home_path = pending_home_path_commit.take();
                            if let Some(ref hp) = committed_home_path
                                && let Some(ref sk) = hp.session_key
                            {
                                self.session_home_paths()
                                    .record_shared(sk.clone(), Arc::clone(&hp.state));
                            }
                            if let Some(br) = pending_brand_commit.take()
                                && let Some(ref sk) = br.session_key
                            {
                                self.session_brands()
                                    .record_shared(sk.clone(), Arc::clone(&br.state));
                            }
                            if let Some(hb) = lease_heartbeat_guard.as_mut() {
                                hb.stop();
                            }
                            if let Some((guard, _)) = active_lease.take() {
                                if let Some(ticket) = &session_confirmation {
                                    ticket.commit(self.auth_store().as_ref()).await;
                                }
                                let _ = guard.commit();
                                // A non-streaming attempt has no first token, and `started_at` is the
                                // request clock (queue wait + earlier attempts + the whole response).
                                // Report no TTFT, so a long non-streaming job cannot look like a slow
                                // node in the quality EWMA and trip the sticky escape.
                                let history_restored =
                                    history.as_ref().is_some_and(|ticket| ticket.restored);
                                if let Some(ticket) = history.take() {
                                    ticket.commit(collected.usage);
                                }
                                if let Some(ctx_base) = pending_context_baseline.take() {
                                    if let Some(obs) = ctx_base.commit(
                                        collected.usage,
                                        Some(collected.message_id.as_str())
                                            .filter(|s| !s.is_empty()),
                                        extra_billing.web_search_requests > 0
                                            || !extra_billing.advisor_usage.is_empty(),
                                        history_restored,
                                    ) {
                                        diagnostics
                                            .error_details
                                            .insert("context_limit_observe".into(), obs);
                                    }
                                }
                                if target_channel == TargetChannel::CodexOAuth {
                                    stream_tasks::clear_codex_zero_output_stalls(
                                        node.node_key.as_str(),
                                    );
                                }
                                let _ = guard.release_ok(None, None, quota_hdrs);
                            }
                            if let Some((ref canon_model, ref sys_fp)) = gemini_system_prefix_key {
                                self.gemini_system_prefix_affinity().record(
                                    ctx.api_key.id.as_str(),
                                    canon_model.as_str(),
                                    sys_fp.as_str(),
                                    session_id.as_str(),
                                );
                            }
                            let rendered = self
                                .finalize_collected_non_stream_response(
                                    collected,
                                    up_service_tier,
                                    extra_billing,
                                    &mut decoder,
                                    cancel_state,
                                    reply_translation.as_ref(),
                                    non_stream_finalize::CollectedNonStreamFinalizeArgs {
                                        ctx: &ctx,
                                        response_metadata: response_metadata(target_channel),
                                        parsed_inbound: &parsed_inbound,
                                        inbound_body_json,
                                        inbound_proto,
                                        facts: &facts,
                                        shared_flat: &shared_flat,
                                        slot_ctx: &slot_ctx,
                                        node_id: &node.node_id,
                                        upstream_model: &upstream_model,
                                        target_channel,
                                        is_official_aux,
                                        is_ephemeral_probe,
                                        is_gemini_compact,
                                        risk_platform: risk_platform
                                            .filter(|_| !exempt_refusal_writeback),
                                        session_id: &session_id,
                                        attempt_outbound_epoch: attempt_outbound_epoch.as_str(),
                                        effective_pre_session_id: &effective_pre_session_id,
                                        attempt_outbound_session_id: &attempt_outbound_session_id,
                                        effective_device_id: &effective_device_id,
                                        attempt_reasoning_effort: &attempt_reasoning_effort,
                                        attempt_has_tools,
                                        attempt_idx,
                                        total_hops,
                                        hop_started_ms,
                                        attempt_queue_wait_ms,
                                        attempt_scheduling_ms,
                                        diagnostics: &diagnostics,
                                        cc_identity,
                                        up_headers: &up_headers,
                                        attempt_persona_mask: &attempt_persona_mask,
                                        attempt_persona_hide: &attempt_persona_hide,
                                        session_acp: &session_acp,
                                        attempt_continuation_binding: &attempt_continuation_binding,
                                        attempt_continuation_call_ids:
                                            &attempt_continuation_call_ids,
                                        trailing_tool_result_count,
                                        has_trailing_tool_results,
                                        attempt_base_gemini_conv_id: attempt_base_gemini_conv_id
                                            .as_deref(),
                                        effective_cache_ttl,
                                        effective_fast_mode,
                                        service_tier_policy: attempt_service_tier_policy,
                                        outbound_service_tier: attempt_outbound_service_tier
                                            .clone(),
                                        service_tier_trace: attempt_service_tier_trace.clone(),
                                        jev_state: &jev_state,
                                        intercept: &attempt_intercept,
                                        started_at,
                                        deadline,
                                        inflight_token: &inflight_token,
                                        log_cfg,
                                        attempt_outbound_capture,
                                        codex_degraded_cell: codex_degraded_cell.clone(),
                                        committed_home_path: committed_home_path.as_ref(),
                                    },
                                )
                                .await?;
                            drop(attempt_gemini_lineage_lease);
                            return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                        }
                        Err(err) => {
                            cancel_state.reset_attempt_observed_billing();
                            let codex_zero_output = (target_channel == TargetChannel::CodexOAuth)
                                .then(|| {
                                    self.note_codex_zero_output_failure(
                                        &mut codex_http_fallback,
                                        &diagnostics,
                                        &decoder,
                                        &node.node_key,
                                        slot_ctx.slot_id.as_str(),
                                        codex_ws_hop,
                                    )
                                })
                                .flatten();
                            let codex_stall_cooldown_sec =
                                codex_zero_output.and_then(|f| f.stall_cooldown_sec);
                            let codex_cancel_unconfirmed = target_channel
                                == TargetChannel::CodexOAuth
                                && !self
                                    .release_codex_kernel_turn(
                                        &codex_http_fallback,
                                        vm_rec.as_deref(),
                                        ctx.request_id.as_str(),
                                        Some((&decoder, &mut up_stream)),
                                    )
                                    .await;
                            if !codex_cancel_unconfirmed
                                && codex_zero_output.is_some()
                                && codex_ws_hop
                                && codex_http_fallback.claim(deadline)
                            {
                                tracing::warn!(
                                    request_id = %ctx.request_id,
                                    vm_id = %node.node_id,
                                    error = %err.message,
                                    "codex upstream websocket failed before any output; resending once over http"
                                );
                                continue;
                            }
                            let image_failure = PendingAttemptFailure::from_craggemini_image_error(
                                target_channel,
                                &err,
                                decoder.gemini_last_error_json(),
                                quota_hdrs.clone(),
                            );
                            if target_channel == TargetChannel::GeminiCrag
                                && image_failure.is_none()
                                && !is_gemini_compact
                                && !is_ephemeral_probe
                                && gemini_state_mismatch_retry_salt.is_none()
                                && attempt_base_gemini_conv_id.is_some()
                                && attempt_draft_tool_validation.is_self_consistent()
                                && let Some(mismatch_tag) =
                                    classify_craggemini_stateful_tool_mismatch_400(
                                        err.status,
                                        Some(err.code.as_str()),
                                        &err.message,
                                        decoder.gemini_last_error_json(),
                                    )
                            {
                                if let Some(base_cid) = attempt_base_gemini_conv_id.as_deref() {
                                    let conflicted_cid = attempt_routed_gemini_conv_id
                                        .as_deref()
                                        .unwrap_or(base_cid);
                                    hop1_routed_conv_hash = Some(short_hash_12(conflicted_cid));
                                    self.gemini_conversation_lineage().mark_conv_conflicted(
                                        slot_ctx.account_id.as_str(),
                                        base_cid,
                                        conflicted_cid,
                                    );
                                }
                                hop1_account_hash =
                                    Some(short_hash_12(slot_ctx.account_id.as_str()));
                                hop1_state_mismatch_error = Some(mismatch_tag);
                                gemini_state_mismatch_retry_salt = Some(1);
                                tracing::warn!(
                                    request_id = %ctx.request_id,
                                    env_id = %node.node_id,
                                    status = err.status,
                                    hop1_mismatch = mismatch_tag,
                                    continuation_source = gemini_continuation_source,
                                    lineage_branched = gemini_lineage_branched,
                                    trailing_tool_ids_isolated = gemini_trailing_tool_ids_isolated,
                                    slot_switched = sticky_switched,
                                    session_purified = session_purified,
                                    sticky_generation = acquired.sticky_generation,
                                    reset_generation = acquired.reset_generation,
                                    routed_conv_hash = hop1_routed_conv_hash.as_deref().unwrap_or(""),
                                    "craggemini non-stream returned stateful tool mismatch 400; retrying once on same slot with isolated branch conversation_id"
                                );
                                continue;
                            }
                            let err = if target_channel == TargetChannel::GoogleAiPlan
                                && !matches!(&decoder, AnyUpstreamDecoder::GoogleInteractions(d) if d.received_terminal_error())
                            {
                                google_plan_uncertain_error(err.status)
                            } else if target_channel == TargetChannel::GoogleAiPlan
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
                            } else {
                                err
                            };
                            if !panel_diagnostics
                                && target_channel == TargetChannel::GeminiCrag
                                && risk_platform.is_some()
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
                                && err.code.as_str() == "upstream_truncated"
                            {
                                gemini_truncated_nodes_hit.insert(node.node_key.clone());
                                diagnostics.error_details.insert(
                                    "truncated_message".to_owned(),
                                    Value::String(truncate_utf8(&err.message, 512)),
                                );
                                diagnostics.error_details.insert(
                                    "truncated_nodes_hit".to_owned(),
                                    Value::from(gemini_truncated_nodes_hit.len() as u64),
                                );
                                if gemini_truncated_nodes_hit.len() >= 2 {
                                    force_non_retryable = true;
                                }
                            }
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
                            let gemini_abort_outcome = if uncertain_gemini_turn {
                                up_stream.abort_gemini_turn_for_failover().await
                            } else {
                                None
                            };
                            let gemini_abort_stops_failover =
                                gemini_abort_outcome.is_some_and(|o| o.must_stop_failover());
                            if let Some(outcome) = gemini_abort_outcome {
                                diagnostics.error_details.insert(
                                    "gemini_cancel_confirmed".to_owned(),
                                    Value::Bool(outcome.confirmed),
                                );
                                diagnostics.error_details.insert(
                                    "gemini_cancel_timed_out".to_owned(),
                                    Value::Bool(outcome.timed_out),
                                );
                                diagnostics.error_details.insert(
                                    "gemini_session_lock_retained".to_owned(),
                                    Value::Bool(outcome.lease_retained),
                                );
                                if outcome.lease_retained {
                                    if let Some(reason) = outcome.lock_reason() {
                                        diagnostics.error_details.insert(
                                            "gemini_lock_reason".to_owned(),
                                            Value::from(reason),
                                        );
                                    }
                                    if let Some(sec) = outcome.retry_after_sec() {
                                        diagnostics.error_details.insert(
                                            "gemini_retry_after_sec".to_owned(),
                                            Value::from(sec),
                                        );
                                    }
                                }
                                if outcome.must_stop_failover() {
                                    diagnostics.error_details.insert(
                                        "gemini_submission_uncertain".to_owned(),
                                        Value::Bool(true),
                                    );
                                    force_non_retryable = true;
                                }
                            }
                            let gem_nonstream_details = if matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::GoogleAiPlan
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) && !log_cfg.is_off()
                            {
                                let flavour = (err.status == 429)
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
                                merge_gemini_lineage_telemetry_for_error(
                                    &diagnostics.error_details,
                                    flavour,
                                )
                            } else {
                                None
                            };
                            let mut pending = if let Some(failure) = image_failure {
                                failure
                            } else if matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) || (target_channel == TargetChannel::GoogleAiPlan
                                && err.status == 503)
                            {
                                PendingAttemptFailure::from_gemini_canonical(
                                    err,
                                    quota_hdrs.clone(),
                                    decoder.gemini_last_error_json(),
                                )
                            } else {
                                PendingAttemptFailure::from_canonical(err, quota_hdrs.clone(), true)
                                    .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                    .with_codex_account_model_unsupported(target_channel)
                                    .with_gemini_raw_action_url(decoder.gemini_last_error_json())
                                    .with_frame_observation(
                                        active_lease
                                            .as_ref()
                                            .and_then(|(g, _)| g.frame_observation())
                                            .as_ref(),
                                        parse_retry_after_sec(&up_headers, self.engine().now_ms()),
                                    )
                            };
                            if uncertain_gemini_turn {
                                pending.retry_same_account = false;
                            }
                            if gemini_abort_stops_failover {
                                pending.client_retry_after_sec =
                                    gemini_abort_outcome.and_then(|o| o.retry_after_sec());
                                pending.scheduler_signature =
                                    Some(CompactString::const_new("gemini_submission_uncertain"));
                            }
                            pending = pending.with_retry_veto(
                                force_non_retryable
                                    || diagnostics.anthropic_retry_veto == Some(true),
                            );
                            if let Some(sec) = codex_stall_cooldown_sec {
                                pending = pending.with_codex_zero_output_stall(sec);
                            }
                            if codex_cancel_unconfirmed {
                                pending = pending.with_unconfirmed_codex_cancel();
                            }
                            let pending = guard_stream_failure(pending);
                            push_pre_commit_auth_dead_telemetry_with_hook(
                                self.engine(),
                                &node.node_key,
                                &pending,
                                Some(hop_started_ms),
                                self.claude_auth_dead_hook.get(),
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                        && pending_gemini_continuation_clear.is_none()
                                        && (attempt_continuation_binding.is_some()
                                            || !attempt_continuation_call_ids.is_empty())
                                    {
                                        pending_gemini_continuation_clear = Some((
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.clone()),
                                            attempt_continuation_call_ids.clone(),
                                        ));
                                    }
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
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.as_str()),
                                            &attempt_continuation_call_ids,
                                        );
                                        if let Some((cid, cids)) =
                                            pending_gemini_continuation_clear.take()
                                        {
                                            clear_gemini_continuation_ids(
                                                self.gemini_tool_continuations(),
                                                None,
                                                cid.as_deref(),
                                                &cids,
                                            );
                                        }
                                    }
                                    let mut snap = make_post_dispatch_log_snap(
                                        Some(up_status.as_u16() as i32),
                                        None,
                                        false,
                                    );
                                    snap.error_details = gem_nonstream_details;
                                    return finish_sse_failure(pending, resp, snap).await;
                                }
                            }
                        }
                    }
                } else {
                    // --- Streaming Client (`stream = true`) ---
                    // Native Anthropic SSE bridge (`SseStreamProcessor` + `RawFastPath` /
                    // `StatefulTransform` + `native_handoff_v1`): preserves official Anthropic
                    // SSE frames verbatim byte-for-byte without lossy `FlatStreamEvent` re-encoding.
                    let native_caller_sse = target_channel
                        == TargetChannel::ApiDirect(WireProtocol::Anthropic)
                        && ep_rec.as_deref().is_some_and(dispatch::uses_caller_body);
                    if let Some(response_stream::BuiltRawSseProcessor {
                        delivery_mode,
                        channel_cap,
                        body_rx,
                        tx_watch,
                        processor,
                    }) = response_stream::try_build_raw_sse_processor(
                        response_stream::RawSseFastPathInput {
                            native_caller_sse,
                            reply_translation: reply_translation.is_some(),
                            inbound_proto,
                            upstream_is_sse,
                            target_channel,
                            stream: facts.stream,
                            has_client_output_limiter: client_output_limiter.is_some(),
                            slot_ctx: &slot_ctx,
                            draft: &draft,
                            attempt_persona_mask: attempt_persona_mask.as_ref(),
                            attempt_persona_hide: attempt_persona_hide.as_ref(),
                            panel_diagnostics,
                            delivery_mode: eff_cfg.delivery_mode,
                            stream_channel_capacity: self.config().stream_channel_capacity,
                            native_handoff_v1: self.config().native_handoff_v1,
                            log_cfg,
                            cc_identity,
                            thinking_sig_cipher: self.thinking_sig_cipher(),
                        },
                    ) {
                        #[cfg(test)]
                        let mut body_rx = body_rx;
                        #[cfg(test)]
                        if CLOSE_RAW_RECEIVER.try_with(|_| ()).is_ok() {
                            body_rx.close();
                        }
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
                                    cancel_state.sync_from_raw_telemetry(&telemetry);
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
                                                cancel_state.mark_finalized();
                                                self.record_pre_commit_raw_sse_client_cancel(
                                                    PreCommitRawSseCancelCtx {
                                                        inflight_token,
                                                        auth_store: cancel_state
                                                            .billing_store(self.auth_store()),
                                                        ctx: &ctx,
                                                        parsed_inbound: &parsed_inbound,
                                                        facts: &facts,
                                                        upstream_model: &upstream_model,
                                                        log_cfg,
                                                        started_at,
                                                        logged_vm_id: &logged_vm_id,
                                                        account_id: &slot_ctx.account_id,
                                                        logged_usage_account_id:
                                                            &logged_usage_account_id,
                                                        target_channel,
                                                        attempt_idx,
                                                        effective_pre_session_id:
                                                            effective_pre_session_id.as_deref(),
                                                        attempt_outbound_session_id:
                                                            attempt_outbound_session_id.as_deref(),
                                                        attempt_reasoning_effort:
                                                            attempt_reasoning_effort.clone(),
                                                        effective_device_id: effective_device_id
                                                            .as_deref(),
                                                        attempt_has_tools,
                                                        attempt_persona_hide: attempt_persona_hide
                                                            .as_ref(),
                                                        effective_cache_ttl,
                                                        effective_fast_mode,
                                                        service_tier_policy:
                                                            attempt_service_tier_policy,
                                                        outbound_service_tier:
                                                            attempt_outbound_service_tier
                                                                .as_deref(),
                                                        service_tier_trace:
                                                            attempt_service_tier_trace.as_ref(),
                                                    },
                                                    &mut telemetry,
                                                    &mut diagnostics,
                                                )
                                                .await;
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

                        // Raw telemetry is size-limited. The processor sees complete control
                        // frames even if the transport later fails before an error frame.
                        if processor_opt
                            .as_ref()
                            .is_some_and(SseStreamProcessor::retry_veto)
                        {
                            diagnostics.anthropic_retry_veto = Some(true);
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
                                        || (submission.in_flight()
                                            && !outcome.committed
                                            && !outcome.terminal_verified)
                                        || (delivery_mode == SseMode::Verified
                                            && !outcome.terminal_verified)
                                    {
                                        telemetry.finish(&mut diagnostics);
                                        let ec =
                                            outcome.error_class.unwrap_or(ErrorClass::Server5xx);
                                        pre_commit_sse_err = Some(PreCommitSseError {
                                            error_class: ec,
                                            retryable: false,
                                            retry_veto: submission.in_flight()
                                                && self.config().native_handoff_v1
                                                && diagnostics.handoff_retry_veto != Some(false),
                                            error_type: CompactString::const_new(if outcome.error_class.is_some() {
                                                "upstream_stream_error"
                                            } else {
                                                "upstream_empty_stream"
                                            }),
                                            message: "Upstream stream failed before first substantive event".to_owned(),
                                            status: match ec {
                                                ErrorClass::RateLimit429
                                                | ErrorClass::QuotaExhausted => 429,
                                                ErrorClass::Overloaded529 => 529,
                                                ErrorClass::Timeout => 504,
                                                ErrorClass::KernelBusy => 503,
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
                                    cancel_state.mark_finalized();
                                    self.record_pre_commit_raw_sse_client_cancel(
                                        PreCommitRawSseCancelCtx {
                                            inflight_token,
                                            auth_store: cancel_state
                                                .billing_store(self.auth_store()),
                                            ctx: &ctx,
                                            parsed_inbound: &parsed_inbound,
                                            facts: &facts,
                                            upstream_model: &upstream_model,
                                            log_cfg,
                                            started_at,
                                            logged_vm_id: &logged_vm_id,
                                            account_id: &slot_ctx.account_id,
                                            logged_usage_account_id: &logged_usage_account_id,
                                            target_channel,
                                            attempt_idx,
                                            effective_pre_session_id: effective_pre_session_id
                                                .as_deref(),
                                            attempt_outbound_session_id:
                                                attempt_outbound_session_id.as_deref(),
                                            attempt_reasoning_effort: attempt_reasoning_effort
                                                .clone(),
                                            effective_device_id: effective_device_id.as_deref(),
                                            attempt_has_tools,
                                            attempt_persona_hide: attempt_persona_hide.as_ref(),
                                            effective_cache_ttl,
                                            effective_fast_mode,
                                            service_tier_policy: attempt_service_tier_policy,
                                            outbound_service_tier: attempt_outbound_service_tier
                                                .as_deref(),
                                            service_tier_trace: attempt_service_tier_trace.as_ref(),
                                        },
                                        &mut telemetry,
                                        &mut diagnostics,
                                    )
                                    .await;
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

                        if let Some(mut sse_err) = pre_commit_sse_err {
                            cancel_state.reset_attempt_observed_billing();
                            sse_err.retry_veto |= diagnostics.anthropic_retry_veto == Some(true);
                            let retry_veto = sse_err.retry_veto;
                            let pending =
                                pending_from_pre_commit_sse_error(sse_err, quota_hdrs.clone())
                                    .with_sse_timeout_signature(target_channel, true)
                                    .with_codex_account_model_unsupported(target_channel)
                                    .with_frame_observation(
                                        active_lease
                                            .as_ref()
                                            .and_then(|(g, _)| g.frame_observation())
                                            .as_ref(),
                                        parse_retry_after_sec(&up_headers, self.engine().now_ms()),
                                    );
                            let pending = guard_stream_failure(pending);
                            if !retry_veto
                                && let Ok(st) = StatusCode::from_u16(pending.canonical.status)
                                && should_repair_thinking_signature(
                                    eff_cfg.signature_repair,
                                    draft.preserve_thinking_signatures,
                                    target_channel,
                                    st,
                                    &pending.canonical.message,
                                )
                            {
                                if !thinking_sig_pool_retried
                                    && !thinking_sig_retried
                                    && attempt_anthropic_sanitizer_cfg
                                        .thinking_signature_pool
                                        .mode
                                        == gateway_sanitize::anthropic::ThinkingSignaturePoolMode::Compat
                                    && attempt_anthropic_sanitizer_cfg
                                        .should_replace_thinking_signatures(&slot_ctx)
                                    && draft.items().iter().any(|it| {
                                        matches!(
                                            &it.block,
                                            FlatBlock::Thinking {
                                                signature: Some(sig),
                                                ..
                                            } if sig.proto == gateway_ir::VendorProto::Anthropic
                                                && !sig.raw_signature.is_empty()
                                        )
                                    })
                                {
                                    for it in draft.items() {
                                        if let FlatBlock::Thinking {
                                            signature: Some(sig),
                                            ..
                                        } = &it.block
                                            && sig.proto == gateway_ir::VendorProto::Anthropic
                                            && !sig.raw_signature.is_empty()
                                        {
                                            gateway_proto::wire::anthropic::record_foreign_anthropic_signature_if_unknown(
                                                &sig.raw_signature,
                                            );
                                        }
                                    }
                                    thinking_sig_pool_retried = true;
                                    continue;
                                }
                                if !thinking_sig_retried {
                                    thinking_sig_retried = true;
                                    continue;
                                }
                            }
                            push_pre_commit_auth_dead_telemetry_with_hook(
                                self.engine(),
                                &node.node_key,
                                &pending,
                                Some(hop_started_ms),
                                self.claude_auth_dead_hook.get(),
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    let snap = make_post_dispatch_log_snap(
                                        (pending.canonical.status > 0)
                                            .then_some(pending.canonical.status as i32),
                                        None,
                                        false,
                                    );
                                    return finish_sse_failure(pending, resp, snap).await;
                                }
                            }
                        }

                        if let Some(stream_err) = pre_commit_err {
                            cancel_state.reset_attempt_observed_billing();
                            let error_class = stream_err.kind.as_error_class();
                            let status = match error_class {
                                ErrorClass::Timeout => 504,
                                ErrorClass::KernelBusy => 503,
                                _ => 502,
                            };
                            let canonical = CanonicalStreamError {
                                code: CompactString::from(stream_err.kind.code()),
                                message: stream_err.message,
                                status,
                                retryable: diagnostics.anthropic_retry_veto != Some(true),
                                is_context_length_exceeded: false,
                            };
                            let pending = PendingAttemptFailure {
                                scheduler_signature: None,
                                canonical,
                                error_class,
                                retry_after_sec: None,
                                client_retry_after_sec: None,
                                quota_headers: quota_hdrs.clone(),
                                cooldown_scope: None,
                                retry_same_account: diagnostics.anthropic_retry_veto != Some(true),
                                wording_only_ban: false,
                                upstream_reason: None,
                                action_url: None,
                                html_or_edge_403: false,
                                quota_exhausted_confirmed: None,
                                auth_dead: false,
                                auth_dead_reason: None,
                            };
                            let pending = stop_uncertain(pending);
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                        && pending_gemini_continuation_clear.is_none()
                                        && (attempt_continuation_binding.is_some()
                                            || !attempt_continuation_call_ids.is_empty())
                                    {
                                        pending_gemini_continuation_clear = Some((
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.clone()),
                                            attempt_continuation_call_ids.clone(),
                                        ));
                                    }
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
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.as_str()),
                                            &attempt_continuation_call_ids,
                                        );
                                        if let Some((cid, cids)) =
                                            pending_gemini_continuation_clear.take()
                                        {
                                            clear_gemini_continuation_ids(
                                                self.gemini_tool_continuations(),
                                                None,
                                                cid.as_deref(),
                                                &cids,
                                            );
                                        }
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
                        if let Some(hp) = pending_home_path_commit.take()
                            && let Some(ref sk) = hp.session_key
                        {
                            self.session_home_paths()
                                .record_shared(sk.clone(), Arc::clone(&hp.state));
                        }
                        if let Some(br) = pending_brand_commit.take()
                            && let Some(ref sk) = br.session_key
                        {
                            self.session_brands()
                                .record_shared(sk.clone(), Arc::clone(&br.state));
                        }
                        let (lease_guard, _) = active_lease.take().expect("active lease present");
                        if let Some(ticket) = &session_confirmation {
                            ticket.commit(self.auth_store().as_ref()).await;
                        }
                        let _ = lease_guard.commit();
                        if let Some((ref canon_model, ref sys_fp)) = gemini_system_prefix_key {
                            self.gemini_system_prefix_affinity().record(
                                ctx.api_key.id.as_str(),
                                canon_model.as_str(),
                                sys_fp.as_str(),
                                session_id.as_str(),
                            );
                        }
                        let raw_first_byte_ms = started_at.elapsed().as_millis() as i64;
                        let raw_hop_first_byte_ms = hop_started_at.elapsed().as_millis() as i64;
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

                        let auth_store = Arc::clone(cancel_state.billing_store(self.auth_store()));
                        let log_sink = Arc::clone(self.log_sink());
                        let guard_400 = upstream_is_sse.then(make_400_guard).flatten();
                        let price_catalog = Arc::clone(self.price_catalog());
                        let observability = self.observability().cloned();
                        let log_engine = Arc::clone(self.engine());
                        let ctx_clone = ctx.committed_stream_context();
                        let inbound_json = parsed_inbound.raw_json_arc();
                        let req_model_str = facts.requested_model.clone();
                        let up_model_str = upstream_model.clone();
                        let slot_id_str = node.node_id.to_string();
                        let acct_id_str = slot_ctx.account_id.to_string();
                        let outbound_epoch_str = attempt_outbound_epoch.clone();
                        let jev_state_clone = jev_state.clone();
                        let intercept_clone = attempt_intercept.clone();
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
                        let stream_diagnostics = diagnostics;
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
                        let raw_outbound_capture = attempt_outbound_capture;
                        let raw_persona_hide = attempt_persona_hide;
                        let raw_keepalive_interval_ms = if native_caller_sse {
                            0
                        } else {
                            gateway_proto::stream_keepalive_ms(
                                Some(&routing_snap.raw),
                                Some(15_000),
                            )
                        };
                        let keepalive_protocol = ctx.endpoint_kind.log_protocol();
                        let keepalive_ua = ctx
                            .headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        let stream_inflight = inflight_token.clone();
                        let raw_logged_vm_id = logged_vm_id.clone();
                        let raw_logged_usage_account_id = logged_usage_account_id.clone();
                        stream_tasks::spawn_raw_sse_stream_task(
                            stream_tasks::RawSseStreamTaskArgs {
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
                                processor_opt,
                                pre_commit_remainder,
                                committed_first_byte,
                                raw_keepalive_interval_ms,
                                lease_heartbeat_guard,
                                up_stream,
                                tx_watch,
                                lease_guard,
                                keepalive_protocol,
                                keepalive_ua,
                                telemetry,
                                stream_diagnostics,
                                delivery_mode,
                                quota_hdrs,
                                pending_read,
                                pending_context_baseline: pending_context_baseline.take(),
                                raw_persona_hide,
                                guard_400,
                                pre_dispatch_gate: Arc::clone(self.pre_dispatch()),
                                inbound_proto,
                                risk_platform,
                                inbound_json,
                                resume_session_key_clone,
                                slot_id_str,
                                outbound_epoch_str,
                                req_service_tier_clone,
                                service_tier_policy: attempt_service_tier_policy,
                                outbound_service_tier: attempt_outbound_service_tier.clone(),
                                service_tier_trace: attempt_service_tier_trace.clone(),
                                raw_outbound_capture,
                                resp_headers_for_debug,
                                auth_store,
                                price_catalog,
                                effective_cache_ttl,
                                effective_fast_mode,
                                jev_state_clone,
                                intercept_clone,
                                codex_degraded_cell: codex_degraded_cell.clone(),
                                non_resumable_tool_continuations: Arc::clone(
                                    self.non_resumable_tool_continuations(),
                                ),
                                raw_id_map: draft.id_map.clone(),
                            },
                        );

                        return Ok(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                            status: StatusCode::OK,
                            headers: resp_headers,
                            body_rx,
                            selected_node: Some(selected_node_key),
                            response_metadata: response_metadata(target_channel),
                            cancel_token: None,
                        }));
                    }

                    // --- Streaming Client (`stream = true`) with `holdWriter` pre-commit guard ---
                    if let Some((guard, _)) = &mut active_lease {
                        guard.codex_turn = turn_history;
                    }
                    let hold_res = hold_until_first_stream_commit_with_cancel(
                        &mut diagnostics,
                        &mut up_stream,
                        &mut decoder,
                        upstream_is_sse,
                        &upstream_model,
                        deadline,
                        // The deadline covers the whole request. Half of it in silence rules out a
                        // late attempt that only just started.
                        (keepalive_stream && target_channel == TargetChannel::CodexOAuth)
                            .then(|| deadline.saturating_duration_since(started_at) / 2),
                        (target_channel == TargetChannel::GeminiCrag)
                            .then_some(GEMINI_OPENING_GRACE),
                        Some(cancel_state),
                    )
                    .await;

                    let (
                        initial_events,
                        stream_already_eof,
                        framer,
                        utf8_rem,
                        initial_extra_billing,
                    ) = match hold_res {
                        Ok(v) => v,
                        Err(err) => {
                            if let Some((guard, _)) = &mut active_lease {
                                guard.codex_turn = None;
                            }
                            cancel_state.reset_attempt_observed_billing();
                            let codex_zero_output = (target_channel == TargetChannel::CodexOAuth)
                                .then(|| {
                                    self.note_codex_zero_output_failure(
                                        &mut codex_http_fallback,
                                        &diagnostics,
                                        &decoder,
                                        &node.node_key,
                                        slot_ctx.slot_id.as_str(),
                                        codex_ws_hop,
                                    )
                                })
                                .flatten();
                            let codex_stall_cooldown_sec =
                                codex_zero_output.and_then(|f| f.stall_cooldown_sec);
                            let codex_cancel_unconfirmed = target_channel
                                == TargetChannel::CodexOAuth
                                && !self
                                    .release_codex_kernel_turn(
                                        &codex_http_fallback,
                                        vm_rec.as_deref(),
                                        ctx.request_id.as_str(),
                                        Some((&decoder, &mut up_stream)),
                                    )
                                    .await;
                            if !codex_cancel_unconfirmed && codex_zero_output.is_some() {
                                // A stall follows the account: leave the slot when another one is free.
                                let leave_slot = codex_stall_cooldown_sec.is_some()
                                    && has_backup_candidate
                                    && !is_home_node
                                    && can_switch_next(distinct_nodes.len());
                                let resend = codex_ws_hop && codex_http_fallback.claim(deadline);
                                if resend && !leave_slot {
                                    tracing::warn!(
                                        request_id = %ctx.request_id,
                                        vm_id = %node.node_id,
                                        error = %err.message,
                                        "codex upstream websocket failed before any output; resending once over http"
                                    );
                                    continue;
                                }
                            }
                            let image_failure = PendingAttemptFailure::from_craggemini_image_error(
                                target_channel,
                                &err,
                                decoder.gemini_last_error_json(),
                                quota_hdrs.clone(),
                            );
                            if target_channel == TargetChannel::GeminiCrag
                                && image_failure.is_none()
                                && !is_gemini_compact
                                && !is_ephemeral_probe
                                && gemini_state_mismatch_retry_salt.is_none()
                                && attempt_base_gemini_conv_id.is_some()
                                && attempt_draft_tool_validation.is_self_consistent()
                                && let Some(mismatch_tag) =
                                    classify_craggemini_stateful_tool_mismatch_400(
                                        err.status,
                                        Some(err.code.as_str()),
                                        &err.message,
                                        decoder.gemini_last_error_json(),
                                    )
                            {
                                if let Some(base_cid) = attempt_base_gemini_conv_id.as_deref() {
                                    let conflicted_cid = attempt_routed_gemini_conv_id
                                        .as_deref()
                                        .unwrap_or(base_cid);
                                    hop1_routed_conv_hash = Some(short_hash_12(conflicted_cid));
                                    self.gemini_conversation_lineage().mark_conv_conflicted(
                                        slot_ctx.account_id.as_str(),
                                        base_cid,
                                        conflicted_cid,
                                    );
                                }
                                hop1_account_hash =
                                    Some(short_hash_12(slot_ctx.account_id.as_str()));
                                hop1_state_mismatch_error = Some(mismatch_tag);
                                gemini_state_mismatch_retry_salt = Some(1);
                                tracing::warn!(
                                    request_id = %ctx.request_id,
                                    env_id = %node.node_id,
                                    status = err.status,
                                    hop1_mismatch = mismatch_tag,
                                    continuation_source = gemini_continuation_source,
                                    lineage_branched = gemini_lineage_branched,
                                    trailing_tool_ids_isolated = gemini_trailing_tool_ids_isolated,
                                    slot_switched = sticky_switched,
                                    session_purified = session_purified,
                                    sticky_generation = acquired.sticky_generation,
                                    reset_generation = acquired.reset_generation,
                                    routed_conv_hash = hop1_routed_conv_hash.as_deref().unwrap_or(""),
                                    "craggemini pre-commit stream returned stateful tool mismatch 400; retrying once on same slot with isolated branch conversation_id"
                                );
                                continue;
                            }
                            let err = if target_channel == TargetChannel::GoogleAiPlan
                                && !matches!(&decoder, AnyUpstreamDecoder::GoogleInteractions(d) if d.received_terminal_error())
                            {
                                google_plan_uncertain_error(err.status)
                            } else if target_channel == TargetChannel::GoogleAiPlan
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
                            } else {
                                err
                            };
                            if !panel_diagnostics
                                && target_channel == TargetChannel::GeminiCrag
                                && risk_platform.is_some()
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
                                && err.code.as_str() == "upstream_truncated"
                            {
                                gemini_truncated_nodes_hit.insert(node.node_key.clone());
                                diagnostics.error_details.insert(
                                    "truncated_message".to_owned(),
                                    Value::String(truncate_utf8(&err.message, 512)),
                                );
                                diagnostics.error_details.insert(
                                    "truncated_nodes_hit".to_owned(),
                                    Value::from(gemini_truncated_nodes_hit.len() as u64),
                                );
                                if gemini_truncated_nodes_hit.len() >= 2 {
                                    force_non_retryable = true;
                                }
                            }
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
                            let gemini_abort_outcome = if uncertain_gemini_turn {
                                up_stream.abort_gemini_turn_for_failover().await
                            } else {
                                None
                            };
                            let gemini_abort_stops_failover =
                                gemini_abort_outcome.is_some_and(|o| o.must_stop_failover());
                            if let Some(outcome) = gemini_abort_outcome {
                                diagnostics.error_details.insert(
                                    "gemini_cancel_confirmed".to_owned(),
                                    Value::Bool(outcome.confirmed),
                                );
                                diagnostics.error_details.insert(
                                    "gemini_cancel_timed_out".to_owned(),
                                    Value::Bool(outcome.timed_out),
                                );
                                diagnostics.error_details.insert(
                                    "gemini_session_lock_retained".to_owned(),
                                    Value::Bool(outcome.lease_retained),
                                );
                                if outcome.lease_retained {
                                    if let Some(reason) = outcome.lock_reason() {
                                        diagnostics.error_details.insert(
                                            "gemini_lock_reason".to_owned(),
                                            Value::from(reason),
                                        );
                                    }
                                    if let Some(sec) = outcome.retry_after_sec() {
                                        diagnostics.error_details.insert(
                                            "gemini_retry_after_sec".to_owned(),
                                            Value::from(sec),
                                        );
                                    }
                                }
                                if outcome.must_stop_failover() {
                                    diagnostics.error_details.insert(
                                        "gemini_submission_uncertain".to_owned(),
                                        Value::Bool(true),
                                    );
                                    force_non_retryable = true;
                                }
                            }
                            let gem_stream_details = if matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::GoogleAiPlan
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) && !log_cfg.is_off()
                            {
                                let flavour = (err.status == 429)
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
                                merge_gemini_lineage_telemetry_for_error(
                                    &diagnostics.error_details,
                                    flavour,
                                )
                            } else {
                                None
                            };
                            // Only a decoded error frame is upstream evidence. A disconnect
                            // or an incomplete stream has no HTTP verdict for the account.
                            if host_model_test
                                && let Some(raw) = decoder.gemini_last_error_json()
                                && let Ok(status) = StatusCode::from_u16(err.status)
                            {
                                let _ = GEMINI_MODEL_TEST.try_with(|result| {
                                    let now = self.engine().now_ms();
                                    let class = classify_gemini_upstream_response(
                                        status,
                                        &up_headers,
                                        Some(raw),
                                        now,
                                    );
                                    result.replace(Some(gemini_test_error(
                                        status,
                                        raw,
                                        &class,
                                        gemini_quota_group.as_deref(),
                                        now,
                                    )));
                                });
                            }
                            let mut pending = if let Some(failure) = image_failure {
                                failure
                            } else if matches!(
                                target_channel,
                                TargetChannel::GeminiCrag
                                    | TargetChannel::ApiDirect(WireProtocol::Gemini)
                            ) || (target_channel == TargetChannel::GoogleAiPlan
                                && err.status == 503)
                            {
                                PendingAttemptFailure::from_gemini_canonical(
                                    err,
                                    quota_hdrs.clone(),
                                    decoder.gemini_last_error_json(),
                                )
                            } else {
                                PendingAttemptFailure::from_canonical(err, quota_hdrs.clone(), true)
                                    .with_sse_timeout_signature(target_channel, upstream_is_sse)
                                    .with_codex_account_model_unsupported(target_channel)
                                    .with_gemini_raw_action_url(decoder.gemini_last_error_json())
                                    .with_frame_observation(
                                        active_lease
                                            .as_ref()
                                            .and_then(|(g, _)| g.frame_observation())
                                            .as_ref(),
                                        parse_retry_after_sec(&up_headers, self.engine().now_ms()),
                                    )
                            };
                            if uncertain_gemini_turn {
                                pending.retry_same_account = false;
                            }
                            if gemini_abort_stops_failover {
                                pending.client_retry_after_sec =
                                    gemini_abort_outcome.and_then(|o| o.retry_after_sec());
                                pending.scheduler_signature =
                                    Some(CompactString::const_new("gemini_submission_uncertain"));
                            }
                            if pending.canonical.code.as_str() == UPSTREAM_EMPTY_REPLY {
                                // The input, not the account, draws an empty reply: keep account
                                // health untouched and try one other account at most.
                                pending.error_class = ErrorClass::RequestProtocol;
                                gemini_empty_replies += 1;
                                force_non_retryable |= gemini_empty_replies >= 2;
                            }
                            pending = pending.with_retry_veto(
                                force_non_retryable
                                    || diagnostics.anthropic_retry_veto == Some(true),
                            );
                            if let Some(sec) = codex_stall_cooldown_sec {
                                pending = pending.with_codex_zero_output_stall(sec);
                            }
                            if codex_cancel_unconfirmed {
                                pending = pending.with_unconfirmed_codex_cancel();
                            }
                            let pending = guard_stream_failure(pending);
                            push_pre_commit_auth_dead_telemetry_with_hook(
                                self.engine(),
                                &node.node_key,
                                &pending,
                                Some(hop_started_ms),
                                self.claude_auth_dead_hook.get(),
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
                                has_backup_candidate,
                                &mut account_model_unsupported_nodes,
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
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                        && pending_gemini_continuation_clear.is_none()
                                        && (attempt_continuation_binding.is_some()
                                            || !attempt_continuation_call_ids.is_empty())
                                    {
                                        pending_gemini_continuation_clear = Some((
                                            attempt_continuation_binding
                                                .as_ref()
                                                .map(|b| b.conversation_id.clone()),
                                            attempt_continuation_call_ids.clone(),
                                        ));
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
                                    if target_channel == TargetChannel::GeminiCrag
                                        && !is_gemini_compact
                                        && let Some((cid, cids)) =
                                            pending_gemini_continuation_clear.take()
                                    {
                                        clear_gemini_continuation_ids(
                                            self.gemini_tool_continuations(),
                                            None,
                                            cid.as_deref(),
                                            &cids,
                                        );
                                    }
                                    let mut snap = make_post_dispatch_log_snap(
                                        Some(up_status.as_u16() as i32),
                                        None,
                                        false,
                                    );
                                    snap.error_details = gem_stream_details;
                                    return finish_sse_failure(pending, resp, snap).await;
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
                    let committed_home_path = pending_home_path_commit.take();
                    if let Some(ref hp) = committed_home_path
                        && let Some(ref sk) = hp.session_key
                    {
                        self.session_home_paths()
                            .record_shared(sk.clone(), Arc::clone(&hp.state));
                    }
                    if let Some(br) = pending_brand_commit.take()
                        && let Some(ref sk) = br.session_key
                    {
                        self.session_brands()
                            .record_shared(sk.clone(), Arc::clone(&br.state));
                    }
                    let (lease_guard, _) = active_lease.take().expect("active lease present");
                    if let Some(ticket) = &session_confirmation {
                        ticket.commit(self.auth_store().as_ref()).await;
                    }
                    let _ = lease_guard.commit();
                    if let Some((ref canon_model, ref sys_fp)) = gemini_system_prefix_key {
                        self.gemini_system_prefix_affinity().record(
                            ctx.api_key.id.as_str(),
                            canon_model.as_str(),
                            sys_fp.as_str(),
                            session_id.as_str(),
                        );
                    }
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
                        thinking_sig_cipher: self.thinking_sig_cipher(),
                    };
                    let mut encoder: Box<dyn ClientStreamEncoder> =
                        if let AnyUpstreamDecoder::Anthropic(dec) = &mut decoder
                            && let Some(echo) = dec.take_cc_echo()
                        {
                            let mut enc =
                                gateway_proto::wire::anthropic::AnthropicStreamEncoder::new()
                                    .with_user_agent(opts.user_agent)
                                    .with_cc_echo(echo)
                                    .with_thinking_sig_cipher(self.thinking_sig_cipher().cloned());
                            enc.set_service_tier(upstream_service_tier);
                            Box::new(enc)
                        } else {
                            build_client_stream_encoder(&ctx.endpoint_kind, opts)
                        };
                    if let Some(tier) = decoder.responses_tier() {
                        encoder.set_service_tier(Some(tier));
                    }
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
                    let gemini_lineage_store = Arc::clone(self.gemini_conversation_lineage());
                    let gemini_preset_store = Arc::clone(self.gemini_session_presets());
                    let stream_frozen_preset = slot_ctx.persona_preset.clone();
                    let stream_session_acp = session_acp.clone();
                    let stream_is_ephemeral_probe = is_ephemeral_probe;
                    let stream_base_gemini_conv_id = attempt_base_gemini_conv_id;
                    let stream_gemini_lineage_lease = attempt_gemini_lineage_lease;
                    let stream_continuation_binding = attempt_continuation_binding;
                    let stream_continuation_call_ids = attempt_continuation_call_ids.clone();
                    let stream_trailing_tool_result_count = trailing_tool_result_count;
                    let stream_has_trailing_tool_results = has_trailing_tool_results;
                    let stream_session_id_for_cont = session_id.to_string();
                    let record_prev = inbound_proto == WireProtocol::OpenAiResponses
                        && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesCompact;
                    let record_gemini_lineage = target_channel == TargetChannel::GeminiCrag
                        && !is_gemini_compact
                        && !is_ephemeral_probe
                        && stream_base_gemini_conv_id.is_some();
                    let (base_dirs, base_items, base_tools, base_custom_call_ids) = if record_prev {
                        (
                            response_history_directives(&shared_flat),
                            shared_flat.items.clone(),
                            shared_flat.tools.clone(),
                            shared_flat.passthrough.custom_tool_call_ids.clone(),
                        )
                    } else if record_gemini_lineage {
                        (
                            Vec::new(),
                            shared_flat.items.clone(),
                            Vec::new(),
                            BTreeSet::new(),
                        )
                    } else {
                        (Vec::new(), Vec::new(), Vec::new(), BTreeSet::new())
                    };
                    let auth_store = Arc::clone(cancel_state.billing_store(self.auth_store()));
                    let log_sink = Arc::clone(self.log_sink());
                    let guard_400 = upstream_is_sse.then(make_400_guard).flatten();
                    let price_catalog = Arc::clone(self.price_catalog());
                    let observability = self.observability().cloned();
                    let log_engine = Arc::clone(self.engine());
                    let ctx_clone = ctx.committed_stream_context();
                    let inbound_json = parsed_inbound.raw_json_arc();
                    let req_model_str = facts.requested_model.clone();
                    let up_model_str = upstream_model.clone();
                    let slot_id_str = node.node_id.to_string();
                    let acct_id_str = slot_ctx.account_id.to_string();
                    let outbound_epoch_str = attempt_outbound_epoch.clone();
                    let jev_state_clone = jev_state.clone();
                    let intercept_clone = attempt_intercept.clone();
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
                    let stream_diagnostics = diagnostics;
                    let attempt_started_ms_val = hop_started_ms;
                    let queue_wait_ms_val = attempt_queue_wait_ms;
                    let scheduling_ms_val = attempt_scheduling_ms;
                    let initial_upstream_service_tier =
                        decoder.upstream_service_tier().map(|s| s.to_string());
                    let req_service_tier_conv = get_raw_body_json().and_then(|v| {
                        v.get("service_tier")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    });
                    let selected_node_key = node.node_key.clone();
                    let resp_headers_for_debug = resp_headers.clone();
                    let stream_outbound_capture = attempt_outbound_capture;
                    let (generic_persona_hide, generic_persona_mask) =
                        response_stream::kernel_prompt_audit(&decoder)
                            .map(|(hide, mask)| (hide.cloned(), mask.cloned()))
                            .unwrap_or((attempt_persona_hide, attempt_persona_mask));
                    let conv_keepalive_interval_ms =
                        gateway_proto::stream_keepalive_ms(Some(&routing_snap.raw), Some(15_000));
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
                    let client_cancel = crate::codex_ws::CancelToken::new();
                    let codex_graceful_interrupt =
                        attempt_codex_interrupt_transport.map(|transport| {
                            stream_tasks::CodexGracefulInterrupt {
                                transport,
                                drain_timeout: Duration::from_millis(
                                    eff_cfg.cancel_drain_timeout_ms,
                                ),
                            }
                        });
                    stream_tasks::spawn_decoded_response_stream_task(
                        stream_tasks::DecodedStreamTaskArgs {
                            history,
                            reply_injection: reply_translation.take(),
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
                            initial_events,
                            initial_extra_billing,
                            decoder,
                            encoder,
                            client_output_limiter,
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
                            stream_diagnostics,
                            stream_already_eof,
                            conv_keepalive_interval_ms,
                            lease_heartbeat_guard,
                            upstream_is_sse,
                            framer,
                            utf8_rem,
                            pending_read,
                            pending_context_baseline: pending_context_baseline.take(),
                            base_items,
                            base_custom_call_ids,
                            stream_custom_tool_names,
                            stream_namespaced_tools,
                            prev_store,
                            response_metadata: response_metadata(target_channel),
                            history_complete: raw_previous.is_none(),
                            base_dirs,
                            base_tools,
                            guard_400,
                            pre_dispatch_gate: Arc::clone(self.pre_dispatch()),
                            inbound_proto,
                            risk_platform,
                            inbound_json,
                            quota_hdrs,
                            resume_session_key_clone,
                            slot_id_str,
                            outbound_epoch_str,
                            initial_upstream_service_tier,
                            req_service_tier_conv,
                            service_tier_policy: attempt_service_tier_policy,
                            outbound_service_tier: attempt_outbound_service_tier.clone(),
                            service_tier_trace: attempt_service_tier_trace.clone(),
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
                            client_cancel: Some(client_cancel.clone()),
                            codex_graceful_interrupt,
                            codex_ws_recovery: codex_ws_hop
                                .then(|| self.codex_ws_recovery().clone()),
                            codex_http_fallback: std::mem::take(&mut codex_http_fallback),
                            codex_degraded_cell: codex_degraded_cell.clone(),
                            non_resumable_tool_continuations: Arc::clone(
                                self.non_resumable_tool_continuations(),
                            ),
                            session_home_paths: Arc::clone(self.session_home_paths()),
                            committed_home_path,
                        },
                    );

                    return Ok(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                        status: StatusCode::OK,
                        headers: resp_headers,
                        body_rx: rx,
                        selected_node: Some(selected_node_key),
                        response_metadata: response_metadata(target_channel),
                        cancel_token: Some(client_cancel),
                    }));
                }
            }

            home_node_key = None;
            pinned_anthropic_cache_ttl = None;
            let hard_exclude_last = last_attempt_failure.as_ref().is_some_and(|f| {
                f.is_gemini_model_quota()
                    || matches!(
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

        if let Some((cid, cids)) = pending_gemini_continuation_clear.take() {
            clear_gemini_continuation_ids(
                self.gemini_tool_continuations(),
                None,
                cid.as_deref(),
                &cids,
            );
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
            .and_then(|(_, node)| self.resolve_exit_id(node));
        release_active_lease_with_failure(&mut active_lease, &final_failure, exit_id);
        let resp = if final_failure.is_gemini_model_quota() {
            let reset = if let Some(err) = quota_switch_error {
                crate::gemini_pool_reset_ms(self.engine(), sched_model, &err)
            } else {
                let req = build_acq_req(
                    &acq_req_ctx,
                    attempt_idx as u32,
                    Vec::new(),
                    Vec::new(),
                    &attempt_model_gated_nodes,
                    true,
                );
                crate::gemini_pool_reset_after_release(self.engine(), req).await
            };
            let (canonical, delay) = crate::gemini_pool_quota_error(reset, self.engine().now_ms());
            failure_and_retry::render_gemini_pool_error(inbound_proto, &canonical, delay)
        } else {
            render_pending_terminal_response(
                inbound_proto,
                &final_failure,
                panel_diagnostics,
                pinned_node_key.is_some(),
            )
        };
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
tokio::task_local! { static CLOSE_RAW_RECEIVER: (); }

#[cfg(test)]
mod tests;
