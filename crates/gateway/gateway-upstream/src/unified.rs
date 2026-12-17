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

mod codex_overload;
pub(crate) mod quota_reads;
use codex_overload::{CodexOverload, CodexReceipt};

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

/// RAII guard for unified data-plane live inflight tracking (`vm2api:live:inflight` +
/// `vm2api:live:req:{id}`), mirroring Node `RequestLogger` + legacy `failover::InflightGuard`.
/// Tracks `routing` -> `acquiring` -> `streaming` phase transitions and guarantees
/// `LogSink::clear_inflight` on completion, error, abort, or task drop.
struct UnifiedInflightGuard {
    log_sink: Arc<dyn LogSink>,
    request_id: CompactString,
    meta: InflightMeta,
    cleared: bool,
}

impl UnifiedInflightGuard {
    fn start(log_sink: Arc<dyn LogSink>, meta: InflightMeta) -> Self {
        let request_id = meta.request_id.clone();
        let skipped = meta.log_mode.as_deref() == Some("off");
        if !skipped {
            log_sink.mark_inflight(request_id.as_str(), &meta);
        }
        Self {
            log_sink,
            request_id,
            meta,
            cleared: skipped,
        }
    }

    fn update_phase(&mut self, mutate: impl FnOnce(&mut InflightMeta)) {
        if self.cleared {
            return;
        }
        mutate(&mut self.meta);
        self.log_sink
            .mark_inflight(self.request_id.as_str(), &self.meta);
    }

    fn snapshot_meta(&self) -> Option<(Arc<dyn LogSink>, CompactString, InflightMeta)> {
        (!self.cleared).then(|| {
            (
                Arc::clone(&self.log_sink),
                self.request_id.clone(),
                self.meta.clone(),
            )
        })
    }

    fn clear_now(&mut self) {
        if !self.cleared {
            self.cleared = true;
            self.log_sink.clear_inflight(self.request_id.as_str());
        }
    }
}

impl Drop for UnifiedInflightGuard {
    fn drop(&mut self) {
        self.clear_now();
    }
}

/// RAII background heartbeat keeping an acquired scheduler lease AND Redis `live:req:{id}` TTL
/// alive across long pre-TTFB waits (up to 600s) and non-streaming upstream body reads.
struct ActiveLeaseHeartbeatGuard {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveLeaseHeartbeatGuard {
    fn spawn(
        engine: Arc<SchedulerEngine>,
        lease_id: scheduler_proto::LeaseId,
        inflight_refresh: Option<(Arc<dyn LogSink>, CompactString, InflightMeta)>,
    ) -> Self {
        let interval_dur = stream_lease_heartbeat_interval(engine.lease_ttl_ms());
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let _ = ticker.tick().await;
            loop {
                ticker.tick().await;
                let resp = engine.heartbeat(HeartbeatRequest {
                    controller_epoch: CompactString::default(),
                    lease_ids: vec![lease_id.clone()],
                });
                if resp.renewed == 0 {
                    break;
                }
                if let Some((ref sink, ref req_id, ref meta)) = inflight_refresh {
                    sink.mark_inflight(req_id.as_str(), meta);
                }
            }
        });
        Self {
            handle: Some(handle),
        }
    }

    fn stop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl Drop for ActiveLeaseHeartbeatGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Periodic in-process lease renewal interval for active streaming pumps.
/// Production `lease_ttl_ms` (120s) yields 30s; short-TTL tests clamp down to 25ms.
pub(crate) fn stream_lease_heartbeat_interval(lease_ttl_ms: u64) -> Duration {
    Duration::from_millis((lease_ttl_ms / 4).clamp(25, 30_000))
}

pub(crate) struct StreamKeepalive(Option<tokio::time::Interval>);

pub(crate) enum KeepaliveTarget<'a> {
    Raw(&'a mut SseStreamProcessor, &'a str, &'a str),
    Converted(
        &'a mut dyn ClientStreamEncoder,
        Option<&'a mut DebugResponseCapture>,
    ),
}

impl StreamKeepalive {
    pub(crate) fn new(ms: u64) -> Self {
        Self((ms > 0).then(|| {
            let period = Duration::from_millis(ms);
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        }))
    }

    async fn tick(&mut self) {
        match &mut self.0 {
            Some(interval) => {
                interval.tick().await;
            }
            None => std::future::pending().await,
        }
    }

    pub(crate) async fn wait_for_chunk<T>(
        &mut self,
        read: impl Future<Output = T>,
        tx: &mpsc::Sender<Bytes>,
        lease_heartbeat: &mut tokio::time::Interval,
        mut renew: impl FnMut(),
        mut target: KeepaliveTarget<'_>,
    ) -> Result<T, ()> {
        tokio::pin!(read);
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => return Err(()),
                _ = lease_heartbeat.tick() => renew(),
                _ = self.tick() => {
                    match &mut target {
                        KeepaliveTarget::Raw(processor, protocol, ua) => {
                            processor.emit_keepalive(protocol, ua).await.map_err(|_| ())?;
                        }
                        KeepaliveTarget::Converted(encoder, tap) => {
                            let mut hb = BytesMut::new();
                            encoder.keepalive(&mut hb);
                            if !hb.is_empty() {
                                let frozen = hb.freeze();
                                if let Some(tap) = tap {
                                    tap.push_bytes(&frozen);
                                }
                                tx.send(frozen).await.map_err(|_| ())?;
                            }
                        }
                    }
                }
                chunk = &mut read => return Ok(chunk),
            }
        }
    }

    fn reset(&mut self) {
        if let Some(interval) = &mut self.0 {
            interval.reset();
        }
    }

    pub(crate) async fn push_raw(
        &mut self,
        processor: &mut SseStreamProcessor,
        chunk: &[u8],
    ) -> Result<(), gateway_proto::ProtoError> {
        let before = processor.downstream_bytes_sent();
        processor.push_chunk(chunk).await?;
        if processor.downstream_bytes_sent() > before {
            self.reset();
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct UnifiedSchedulerIdentityResolution {
    effective_pre_session_id: Option<CompactString>,
    legacy_session_id: Option<CompactString>,
    audit_session_id: Option<CompactString>,
    session_id_source: Option<CompactString>,
    parent_session_id: Option<CompactString>,
    is_ephemeral_probe: bool,
    has_stable_session: bool,
}

fn resolve_unified_scheduler_identity(
    ctx: &UnifiedRequestContext,
    facts: &gateway_ir::RoutingFacts,
    origin_pool_id: &PoolId,
    effective_device_id: Option<&CompactString>,
    inbound_body_json: &Value,
    inbound_parent_session_id: Option<&CompactString>,
    is_anthropic_count_tokens: bool,
) -> UnifiedSchedulerIdentityResolution {
    let resolved = resolve_scheduler_session_identity_with_model(
        &SessionIdentityInput {
            request_id: ctx.request_id.as_str(),
            pool_id: origin_pool_id.as_str(),
            api_key_id: ctx.api_key.id.as_str(),
            machine_id: effective_device_id.map(CompactString::as_str),
            explicit_metadata_session_id: facts.session_key.as_deref().unwrap_or(""),
            explicit_parent_session_id: inbound_parent_session_id.map(CompactString::as_str),
            headers: &ctx.headers,
            body_json: inbound_body_json,
        },
        (!facts.requested_model.trim().is_empty()).then_some(facts.requested_model.as_str()),
    );
    // Exempt Claude Code `OfficialAuxiliary` / `summary_fork` / mid-turn side-calls from
    // `SessionGate` FIFO serialization (matching Node `handle-protocol.mjs` / `sticky-router.mjs`)
    // so concurrent title/compaction/WebFetch/summary calls never time out behind a long main turn.
    let is_explicit_cache = resolved.session_id_source.as_deref() == Some("explicit_cache");
    let has_auxiliary_class_header = facts.client_origin.is_verified_official_cc()
        && ctx
            .headers
            .get("x-claude-code-request-class")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("auxiliary"));
    let is_builtin_auxiliary_task = matches!(
        gateway_proto::wire::anthropic::classify_anthropic_builtin_task_kind(
            inbound_body_json,
            facts.client_origin.is_verified_official_cc(),
        ),
        Some("title" | "auto_mode_classifier")
    );
    let is_auxiliary_or_side_call = !is_explicit_cache
        && ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesWs
        && (matches!(
            facts.client_origin,
            ClientOrigin::OfficialClaudeCode {
                tier: OfficialCcOriginTier::OfficialAuxiliary,
                ..
            }
        ) || has_auxiliary_class_header
            || is_builtin_auxiliary_task
            || resolved.session_id_source.as_deref() == Some("summary_fork")
            || is_official_auxiliary_request(inbound_body_json, None)
            || is_session_side_call(inbound_body_json));
    let is_ephemeral_probe = is_anthropic_count_tokens
        || is_auxiliary_or_side_call
        || (ctx.endpoint_kind != InboundEndpointKind::OpenAiResponsesWs
            && resolved.is_ephemeral_probe);
    let has_stable_session = matches!(
        resolved.session_id_source.as_deref(),
        Some(
            "explicit_cache"
                | "explicit"
                | "subagent"
                | "derived_multi_turn"
                | "derived_first_turn"
        )
    );
    let effective_pre_session_id = if has_stable_session {
        Some(resolved.session_id)
    } else {
        Some(CompactString::from(uuid::Uuid::new_v4().to_string()))
    };
    let legacy_session_id = if has_stable_session {
        resolved.legacy_session_id
    } else {
        None
    };
    let session_id_source = resolved
        .session_id_source
        .or_else(|| Some(CompactString::const_new("generated_random")));
    let parent_session_id = resolved
        .parent_session_id
        .or_else(|| inbound_parent_session_id.cloned());
    UnifiedSchedulerIdentityResolution {
        effective_pre_session_id,
        legacy_session_id,
        audit_session_id: resolved.audit_session_id,
        session_id_source,
        parent_session_id,
        is_ephemeral_probe,
        has_stable_session,
    }
}

fn inbound_body_has_tools(val: &Value) -> bool {
    gateway_proto::session_identity::body_has_tools(val)
}

/// `true` when the attempt carries `video/*` media (top-level or inside a tool result); used to
/// weight the Gemini first-byte budget for slow video sampling.
fn draft_has_video(draft: &AttemptDraft) -> bool {
    draft.items().iter().any(|it| match &it.block {
        FlatBlock::Media(m) => m.kind == gateway_ir::MediaKind::Video,
        FlatBlock::ToolResult { attachments, .. } => attachments
            .iter()
            .any(|m| m.kind == gateway_ir::MediaKind::Video),
        _ => false,
    })
}

const MAX_PREV_RESPONSES: usize = 2_048;
const PREV_RESPONSE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_UPSTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_SNIPPET_BYTES: usize = 64 * 1024;

/// Enabled target platform mask passed from `gateway-bin` (`KIN_RUST_DATAPLANE_PLATFORMS`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EnabledTargetPlatforms {
    pub anthropic: bool,
    pub codex: bool,
    pub gemini: bool,
    pub api: bool,
}

impl EnabledTargetPlatforms {
    pub const fn all() -> Self {
        Self {
            anthropic: true,
            codex: true,
            gemini: true,
            api: true,
        }
    }

    pub fn allows_family_or_api(&self, family: ModelFamily, has_api_candidate: bool) -> bool {
        let oauth_ok = match family {
            ModelFamily::Claude => self.anthropic,
            ModelFamily::Openai => self.codex,
            ModelFamily::Gemini => self.gemini,
            ModelFamily::Other => self.anthropic || self.codex || self.gemini || self.api,
        };
        oauth_ok || (has_api_candidate && self.api)
    }

    pub fn allows_node_type(&self, nt: NodeType) -> bool {
        match nt {
            NodeType::ClaudeVm => self.anthropic,
            NodeType::CodexVm => self.codex,
            NodeType::GeminiEnv => self.gemini,
            NodeType::ApiEndpoint => self.api,
        }
    }

    /// Evaluates whether the concrete target channel is enabled in `KIN_RUST_DATAPLANE_PLATFORMS`.
    /// Enabling `anthropic` automatically covers `ApiDirect(Anthropic)`, `codex` covers
    /// `ApiDirect(OpenAiChat | OpenAiResponses)`, `gemini` covers `ApiDirect(Gemini)`, and
    /// `api` explicitly covers all three `ApiDirect` protocols.
    pub fn allows_target_channel(&self, channel: TargetChannel) -> bool {
        match channel {
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm => self.anthropic,
            TargetChannel::CodexOAuth => self.codex,
            TargetChannel::GeminiCrag => self.gemini,
            TargetChannel::GoogleAiPlan => true,
            TargetChannel::ApiDirect(WireProtocol::Anthropic) => self.api || self.anthropic,
            TargetChannel::ApiDirect(WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses) => {
                self.api || self.codex
            }
            TargetChannel::ApiDirect(WireProtocol::Gemini) => self.api || self.gemini,
        }
    }
}

pub use gateway_proto::convert::InboundEndpointKind;
use gateway_proto::convert::{
    ClientWireOptions, ParsedInbound, build_client_response_renderer, build_client_stream_encoder,
    extract_inbound_facts,
};

/// Explicit request-level override for Gemini transport selection (standalone access point
/// `/v1/google-ai-plan/*` or optional `x-vm2api-gemini-transport` header).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeminiTransportOverride {
    GoogleAiPlanOnly,
    CragGeminiOnly,
}

/// Resolves an explicit Gemini transport override from the request path (`/v1/google-ai-plan/*`)
/// or `x-vm2api-gemini-transport` header.
pub fn resolve_gemini_transport_override(
    path: &str,
    headers: &HeaderMap,
) -> Option<GeminiTransportOverride> {
    let lower_path = path.trim().to_ascii_lowercase();
    if lower_path == "/v1/google-ai-plan"
        || lower_path.starts_with("/v1/google-ai-plan/")
        || lower_path == "/google-ai-plan"
        || lower_path.starts_with("/google-ai-plan/")
    {
        return Some(GeminiTransportOverride::GoogleAiPlanOnly);
    }
    let raw_hdr = headers
        .get("x-vm2api-gemini-transport")
        .and_then(|v| v.to_str().ok())?
        .trim()
        .to_ascii_lowercase();
    match raw_hdr.as_str() {
        "google_ai_plan" | "google-ai-plan" | "official" | "official_forward" => {
            Some(GeminiTransportOverride::GoogleAiPlanOnly)
        }
        "craggemini" | "crag" | "native" => Some(GeminiTransportOverride::CragGeminiOnly),
        _ => None,
    }
}

/// Unified inbound context for `FailoverRunner::execute_unified`.
#[derive(Clone, Debug)]
pub struct UnifiedRequestContext {
    pub request_id: CompactString,
    pub endpoint_kind: InboundEndpointKind,
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub raw_body: Bytes,
    pub api_key: ApiKeyAuthRecord,
    pub client_ip: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub enabled_platforms: EnabledTargetPlatforms,
}

/// Outcome of `FailoverRunner::execute_unified`.
#[derive(Debug)]
pub enum UnifiedExecutionOutcome {
    /// Target platform is disabled in `KIN_RUST_DATAPLANE_PLATFORMS`; caller should proxy to Node.
    FallbackToNode,
    /// Immediate HTTP JSON response (e.g. non-streaming completion, count_tokens, or localized error).
    Immediate(RenderedClientResponse),
    /// Committed streaming HTTP response (SSE or Gemini JSON Array stream).
    Stream(GatewayStreamResponse),
}

// ============================================================================
// Bounded In-Memory `previous_response_id` Conversation Store
// ============================================================================

#[derive(Clone, Debug)]
struct StoredResponseTurn {
    directives: Vec<SystemDirective>,
    items: Vec<FlatItem>,
    tools: Vec<FlatToolDef>,
    custom_tool_call_ids: BTreeSet<String>,
    custom_tool_names: BTreeSet<String>,
    namespaced_tools: BTreeMap<String, (CompactString, String)>,
    root_session_id: Option<CompactString>,
    stored_at: Instant,
}

#[derive(Debug, Default)]
pub struct PreviousResponseStore {
    inner: Mutex<(HashMap<String, StoredResponseTurn>, VecDeque<String>)>,
}

impl PreviousResponseStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
    ) {
        self.record_with_session(response_id, directives, items, None);
    }

    pub fn record_with_session(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
        root_session_id: Option<CompactString>,
    ) {
        self.record_turn(
            response_id,
            directives,
            items,
            Vec::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            root_session_id,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Stores full lossless Responses continuation context across turns"
    )]
    pub fn record_turn(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
        tools: Vec<FlatToolDef>,
        custom_tool_call_ids: BTreeSet<String>,
        custom_tool_names: BTreeSet<String>,
        namespaced_tools: BTreeMap<String, (CompactString, String)>,
        root_session_id: Option<CompactString>,
    ) {
        let id = response_id.into();
        if id.trim().is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        let (ref mut map, ref mut order) = *guard;
        if !map.contains_key(&id) {
            while map.len() >= MAX_PREV_RESPONSES {
                let Some(oldest) = order.pop_front() else {
                    break;
                };
                map.remove(&oldest);
            }
            order.push_back(id.clone());
        }
        map.insert(
            id,
            StoredResponseTurn {
                directives,
                items,
                tools,
                custom_tool_call_ids,
                custom_tool_names,
                namespaced_tools,
                root_session_id: root_session_id.filter(|s| !s.trim().is_empty()),
                stored_at: now,
            },
        );
    }

    pub fn lookup_session_root(&self, response_id: &str) -> Option<CompactString> {
        let trimmed = response_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        if let Some(entry) = guard.0.get(trimmed) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return entry.root_session_id.clone();
            }
        }
        guard.0.remove(trimmed);
        None
    }

    pub fn lookup(&self, response_id: &str) -> Option<(Vec<SystemDirective>, Vec<FlatItem>)> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        if let Some(entry) = guard.0.get(response_id) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return Some((entry.directives.clone(), entry.items.clone()));
            }
        }
        guard.0.remove(response_id);
        None
    }

    /// Expands `req.passthrough.previous_response_id` in-place if cached in memory.
    pub fn expand_into_request(&self, req: &mut NormalizedFlatRequest) -> bool {
        let Some(prev_id) = req
            .passthrough
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return false;
        };
        let prev_turn = {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            let now = Instant::now();
            if let Some(entry) = guard.0.get(&prev_id) {
                if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                    Some(entry.clone())
                } else {
                    guard.0.remove(&prev_id);
                    None
                }
            } else {
                None
            }
        };
        let Some(mut prev_turn) = prev_turn else {
            return false;
        };
        // Only the current input uses indices relative to the new turn. Move its
        // leading messages behind history before after_parse classifies them.
        let offset = prev_turn.items.len();
        let instructions = req
            .passthrough
            .extra_fields
            .get("responses_has_instructions");
        let prefix = if instructions == Some(&Value::Bool(true)) {
            req.directives
                .iter()
                .take_while(|d| is_leading_system(d))
                .count()
        } else {
            0
        };
        for dir in &mut req.directives[prefix..] {
            match &mut dir.position {
                DirectivePos::AfterItem(idx) => *idx += offset,
                DirectivePos::Leading if offset > 0 => {
                    dir.position = DirectivePos::AfterItem(offset - 1)
                }
                DirectivePos::Leading => {}
            }
        }
        // Only generate=false warmups retain a pending system prompt. An explicit
        // empty string overrides it just like a replacement prompt.
        let inherited_top_level =
            prev_turn.directives.iter().any(is_leading_system) && instructions.is_none();
        if prev_turn.directives.iter().any(is_leading_system) {
            if instructions.is_some() {
                prev_turn.directives.retain(|d| !is_leading_system(d));
            } else {
                req.passthrough
                    .extra_fields
                    .insert("responses_has_instructions".into(), Value::Bool(true));
            }
        }
        if offset == 0 && inherited_top_level {
            for dir in &mut req.directives[prefix..] {
                if is_leading_system(dir) {
                    dir.role_hint = DirectiveRole::Developer;
                }
            }
        }
        req.directives.splice(prefix..prefix, prev_turn.directives);
        if !req.passthrough.responses_explicit_tools && !prev_turn.tools.is_empty() {
            let mut merged = prev_turn.tools;
            for tool in std::mem::take(&mut req.tools) {
                if let Some(existing) = merged
                    .iter_mut()
                    .find(|existing| existing.name == tool.name)
                {
                    *existing = tool;
                } else {
                    merged.push(tool);
                }
            }
            req.tools = merged;
            req.facts.has_tools = !req.tools.is_empty();
        }
        req.passthrough
            .custom_tool_call_ids
            .extend(prev_turn.custom_tool_call_ids);
        req.passthrough
            .custom_tool_names
            .extend(prev_turn.custom_tool_names);
        for (qname, entry) in prev_turn.namespaced_tools {
            req.passthrough
                .namespaced_tools
                .entry(qname)
                .or_insert(entry);
        }
        prev_turn.items.append(&mut req.items);
        req.items = prev_turn.items;
        // Clear `previous_response_id` once materialized into full flat items so cross-protocol
        // targets (Anthropic / Gemini / Chat) receive the complete conversation without error.
        req.passthrough.previous_response_id = None;
        req.passthrough.responses_prev_expanded = true;
        req.after_parse();
        true
    }

    /// Expands `req.passthrough.previous_response_id` in-place if cached in memory, then
    /// guarantees `req.after_parse()` invariants are enforced on the resulting request.
    pub fn expand_and_finalize(&self, req: &mut NormalizedFlatRequest) -> bool {
        if self.expand_into_request(req) {
            return true;
        }
        req.after_parse();
        false
    }
}

fn is_leading_system(dir: &SystemDirective) -> bool {
    dir.position == DirectivePos::Leading && dir.role_hint == DirectiveRole::System
}

// Completed turns carry input messages only. As in the Responses parser, mark
// input system messages as developer when sharing a prefix with instructions.
fn response_history_directives(req: &NormalizedFlatRequest) -> Vec<SystemDirective> {
    let has_top = req
        .passthrough
        .extra_fields
        .get("responses_has_instructions")
        == Some(&Value::Bool(true));
    req.directives
        .iter()
        .filter(|d| !(has_top && is_leading_system(d)))
        .cloned()
        .map(|mut d| {
            if is_leading_system(&d) {
                d.role_hint = DirectiveRole::Developer;
            }
            d
        })
        .collect()
}

fn collect_response_custom_call_ids(
    base_ids: &BTreeSet<String>,
    custom_tool_names: &BTreeSet<String>,
    collected: &CollectedFlatResponse,
) -> BTreeSet<String> {
    let mut out = base_ids.clone();
    for (idx, blk) in collected.blocks.iter().enumerate() {
        if let FlatBlock::ToolCall { call_id, name, .. } = blk {
            if !call_id.is_empty()
                && (collected.custom_tool_blocks.contains(&idx)
                    || custom_tool_names.contains(name.as_str()))
            {
                out.insert(call_id.clone());
            }
        }
    }
    out
}

fn collect_response_namespaced_tools(
    base_map: &BTreeMap<String, (CompactString, String)>,
    collected: &CollectedFlatResponse,
) -> BTreeMap<String, (CompactString, String)> {
    let mut out = base_map.clone();
    for (idx, blk) in collected.blocks.iter().enumerate() {
        if let FlatBlock::ToolCall { name, .. } = blk {
            if let Some(ns) = collected.tool_namespaces.get(&idx) {
                let prefix = format!("{ns}__");
                let raw = name.strip_prefix(&prefix).unwrap_or(name).to_owned();
                if !name.trim().is_empty() && !raw.is_empty() {
                    out.entry(name.clone()).or_insert((ns.clone(), raw));
                }
            }
        }
    }
    out
}

fn append_collected_blocks_to_items(items: &mut Vec<FlatItem>, blocks: &[FlatBlock]) {
    let next_turn = items.last().map(|i| i.turn_index + 1).unwrap_or(0);
    for b in blocks {
        items.push(FlatItem {
            turn_index: next_turn,
            role: FlatRole::Assistant,
            block: b.clone(),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: b.has_readonly_asset(),
        });
    }
}

// ============================================================================
// Gemini Tool-Continuation Binding Store (`tool_call_id` & `conversation_id`)
// ============================================================================

const GEMINI_TOOL_CONTINUATION_TTL: Duration = Duration::from_secs(30 * 60);
const GEMINI_TOOL_CONTINUATION_MAX: usize = 2048;
const GEMINI_SESSION_PRESET_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const GEMINI_SESSION_PRESET_MAX: usize = 4096;

fn normalize_frozen_gemini_preset(raw: Option<&str>) -> CompactString {
    match raw
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace('_', "-")
        .as_str()
    {
        "zero" | "0" | "replace" | "zero-inject" | "0-inject" | "0inject" | "override" => {
            CompactString::const_new("zero")
        }
        _ => CompactString::const_new("official_full"),
    }
}

/// ACP capabilities (`acp_admission_v1` / `acp_custom_agent_v1`) negotiated with the target
/// CRAGGemini worker on a session's first zero-mode turn, frozen per `account_id`.
/// `caps: None` is itself a frozen decision (probe failed / worker declared nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiSessionAcp {
    pub account_id: CompactString,
    pub caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
}

#[derive(Clone, Debug)]
struct StoredSessionPreset {
    preset: CompactString,
    acp: Option<GeminiSessionAcp>,
    updated_at: Instant,
    seq: u64,
}

#[derive(Default)]
struct GeminiSessionPresetInner {
    next_seq: u64,
    entries: HashMap<String, StoredSessionPreset>,
    order: VecDeque<(String, u64)>,
}

impl GeminiSessionPresetInner {
    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn prune(&mut self, now: Instant) {
        while let Some((key, seq)) = self.order.front() {
            match self.entries.get(key) {
                None => {
                    self.order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    self.order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.updated_at) > GEMINI_SESSION_PRESET_TTL
                        || self.entries.len() > GEMINI_SESSION_PRESET_MAX =>
                {
                    let (k, _) = self.order.pop_front().unwrap();
                    self.entries.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    fn get_fresh(
        &mut self,
        key: &str,
        now: Instant,
    ) -> Option<(CompactString, Option<GeminiSessionAcp>)> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|s| now.duration_since(s.updated_at) > GEMINI_SESSION_PRESET_TTL);
        if expired {
            self.entries.remove(key);
            return None;
        }
        let stored = self.entries.get(key)?;
        let (preset, acp) = (stored.preset.clone(), stored.acp.clone());
        let seq = self.bump_seq();
        self.entries.insert(
            key.to_owned(),
            StoredSessionPreset {
                preset: preset.clone(),
                acp: acp.clone(),
                updated_at: now,
                seq,
            },
        );
        self.order.push_back((key.to_owned(), seq));
        self.prune(now);
        Some((preset, acp))
    }

    /// Insert/refresh `key`. `acp: None` keeps any ACP decision already frozen on the entry.
    fn upsert(
        &mut self,
        key: String,
        preset: CompactString,
        acp: Option<GeminiSessionAcp>,
        now: Instant,
    ) {
        let acp = acp.or_else(|| self.entries.get(&key).and_then(|e| e.acp.clone()));
        let seq = self.bump_seq();
        self.entries.insert(
            key.clone(),
            StoredSessionPreset {
                preset,
                acp,
                updated_at: now,
                seq,
            },
        );
        self.order.push_back((key, seq));
        self.prune(now);
    }
}

/// Per-session frozen CRAGGemini prompt preset (`"official_full"` vs `"zero"`).
/// Turn 1 freezes the active global preset so in-flight sessions keep their original mode
/// across multi-turn chats & tool continuations when the operator toggles the global mode,
/// while brand-new sessions pick up the latest global mode. The worker ACP capabilities
/// negotiated on the first zero-mode turn are frozen alongside ([`GeminiSessionAcp`]), so a
/// session never switches onto / off the custom agent mid-conversation when a later probe
/// succeeds, fails or the worker's capabilities change.
#[derive(Default)]
pub struct GeminiSessionPresetStore {
    inner: Mutex<GeminiSessionPresetInner>,
}

impl GeminiSessionPresetStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve a previously frozen preset for `(session_key, conv_id)` or freeze `default_preset`.
    pub fn resolve_or_freeze(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        default_preset: Option<&str>,
    ) -> CompactString {
        let fallback = normalize_frozen_gemini_preset(default_preset);
        let sk = session_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("s:{s}"));
        let ck = conv_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("c:{s}"));
        if sk.is_none() && ck.is_none() {
            return fallback;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return fallback;
        };
        let now = Instant::now();
        let existing = ck
            .as_deref()
            .and_then(|k| guard.get_fresh(k, now))
            .or_else(|| sk.as_deref().and_then(|k| guard.get_fresh(k, now)));
        let (chosen, acp) = existing.unwrap_or((fallback, None));
        if let Some(k) = sk {
            guard.upsert(k, chosen.clone(), acp.clone(), now);
        }
        if let Some(k) = ck {
            guard.upsert(k, chosen.clone(), acp, now);
        }
        chosen
    }

    /// ACP decision frozen for `(session_key, conv_id)` on `account_id`, if any. The outer
    /// `None` means "not frozen yet" (negotiate with the worker); a session that moved to a
    /// different account/worker is treated as not frozen.
    pub fn frozen_acp(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        account_id: &str,
    ) -> Option<Option<crate::craggemini_client::WorkerAcpCapabilities>> {
        let guard = self.inner.lock().ok()?;
        let lookup = |prefix: &str, raw: Option<&str>| {
            let k = raw.map(str::trim).filter(|s| !s.is_empty())?;
            guard.entries.get(&format!("{prefix}{k}"))?.acp.clone()
        };
        lookup("c:", conv_id)
            .or_else(|| lookup("s:", session_key))
            .filter(|acp| acp.account_id == account_id)
            .map(|acp| acp.caps)
    }

    /// Freeze the first negotiated ACP decision for `(session_key, conv_id)` on `account_id`
    /// (first writer wins for the same account) and return the decision the session must use.
    pub fn freeze_acp(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        account_id: &str,
        caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
    ) -> Option<crate::craggemini_client::WorkerAcpCapabilities> {
        let keys: Vec<String> = [("s:", session_key), ("c:", conv_id)]
            .into_iter()
            .filter_map(|(prefix, raw)| {
                raw.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("{prefix}{s}"))
            })
            .collect();
        let Ok(mut guard) = self.inner.lock() else {
            return caps;
        };
        let now = Instant::now();
        let frozen = keys
            .iter()
            .find_map(|k| guard.entries.get(k).and_then(|e| e.acp.clone()))
            .filter(|acp| acp.account_id == account_id)
            .unwrap_or(GeminiSessionAcp {
                account_id: CompactString::new(account_id),
                caps,
            });
        for k in keys {
            let Some(preset) = guard.entries.get(&k).map(|e| e.preset.clone()) else {
                continue;
            };
            guard.upsert(k, preset, Some(frozen.clone()), now);
        }
        frozen.caps
    }

    /// Mirror a turn's frozen preset onto a newly reported upstream `conversation_id`.
    pub fn remember_conv_id(&self, conv_id: &str, preset: Option<&str>) {
        self.remember_conv_id_with_acp(conv_id, preset, None);
    }

    /// Mirror a turn's frozen preset and ACP decision onto an upstream `conversation_id`.
    pub fn remember_conv_id_with_acp(
        &self,
        conv_id: &str,
        preset: Option<&str>,
        acp: Option<GeminiSessionAcp>,
    ) {
        let trimmed = conv_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        guard.upsert(
            format!("c:{trimmed}"),
            normalize_frozen_gemini_preset(preset),
            acp,
            now,
        );
    }
}

/// Sticky tool-continuation binding recorded when CRAGGemini emits tool call(s)
/// with `awaiting_tool_results: true`. Lets subsequent zero-token local tool-drain
/// turns reuse the exact account/conversation and fold back into `parent_request_id`
/// (SSOT parity with `src/lib/gemini/scheduler.mjs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiToolContinuationEntry {
    pub account_id: CompactString,
    pub conversation_id: String,
    pub session_id: Option<CompactString>,
    pub parent_request_id: String,
    pub pending_tool_calls: Vec<GeminiObservedToolCall>,
    pub updated_at: Instant,
}

#[derive(Clone, Debug)]
struct StoredContinuation {
    entry: GeminiToolContinuationEntry,
    seq: u64,
}

#[derive(Default)]
struct GeminiToolContinuationInner {
    next_seq: u64,
    by_call_id: HashMap<String, StoredContinuation>,
    by_call_id_order: VecDeque<(String, u64)>,
    by_conv_id: HashMap<String, StoredContinuation>,
    by_conv_id_order: VecDeque<(String, u64)>,
}

impl GeminiToolContinuationInner {
    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn prune_map(
        map: &mut HashMap<String, StoredContinuation>,
        order: &mut VecDeque<(String, u64)>,
        now: Instant,
    ) {
        while let Some((key, seq)) = order.front() {
            match map.get(key) {
                None => {
                    order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.entry.updated_at)
                        > GEMINI_TOOL_CONTINUATION_TTL
                        || map.len() > GEMINI_TOOL_CONTINUATION_MAX =>
                {
                    let (k, _) = order.pop_front().unwrap();
                    map.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    fn upsert(
        map: &mut HashMap<String, StoredContinuation>,
        order: &mut VecDeque<(String, u64)>,
        key: String,
        entry: GeminiToolContinuationEntry,
        seq: u64,
        now: Instant,
    ) {
        map.insert(key.clone(), StoredContinuation { entry, seq });
        order.push_back((key, seq));
        Self::prune_map(map, order, now);
    }
}

#[derive(Default)]
pub struct GeminiToolContinuationStore {
    inner: Mutex<GeminiToolContinuationInner>,
}

impl GeminiToolContinuationStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve_by_call_ids(&self, call_ids: &[String]) -> Option<GeminiToolContinuationEntry> {
        if call_ids.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        for raw in call_ids {
            let key = raw.trim();
            if key.is_empty() {
                continue;
            }
            let expired = guard.by_call_id.get(key).is_some_and(|s| {
                now.duration_since(s.entry.updated_at) > GEMINI_TOOL_CONTINUATION_TTL
            });
            if expired {
                guard.by_call_id.remove(key);
                continue;
            }
            if guard.by_call_id.contains_key(key) {
                let seq = guard.bump_seq();
                let mut entry = guard.by_call_id.get(key).unwrap().entry.clone();
                entry.updated_at = now;
                let entry_ret = entry.clone();
                let g = &mut *guard;
                GeminiToolContinuationInner::upsert(
                    &mut g.by_call_id,
                    &mut g.by_call_id_order,
                    key.to_owned(),
                    entry,
                    seq,
                    now,
                );
                return Some(entry_ret);
            }
        }
        None
    }

    pub fn resolve_by_conv_id(&self, conv_id: &str) -> Option<GeminiToolContinuationEntry> {
        let key = conv_id.trim();
        if !is_valid_gemini_conversation_id(key) {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        let expired = guard
            .by_conv_id
            .get(key)
            .is_some_and(|s| now.duration_since(s.entry.updated_at) > GEMINI_TOOL_CONTINUATION_TTL);
        if expired {
            guard.by_conv_id.remove(key);
            return None;
        }
        if guard.by_conv_id.contains_key(key) {
            let seq = guard.bump_seq();
            let mut entry = guard.by_conv_id.get(key).unwrap().entry.clone();
            entry.updated_at = now;
            let entry_ret = entry.clone();
            let g = &mut *guard;
            GeminiToolContinuationInner::upsert(
                &mut g.by_conv_id,
                &mut g.by_conv_id_order,
                key.to_owned(),
                entry,
                seq,
                now,
            );
            return Some(entry_ret);
        }
        None
    }

    pub fn record(
        &self,
        account_id: &str,
        conversation_id: &str,
        session_id: Option<&str>,
        parent_request_id: &str,
        tool_calls: &[GeminiObservedToolCall],
        consumed_call_ids: &[String],
    ) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        for consumed in consumed_call_ids {
            let key = consumed.trim();
            if !key.is_empty() {
                guard.by_call_id.remove(key);
            }
        }
        let acct = account_id.trim();
        let conv = conversation_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(conv) {
            return;
        }
        let now = Instant::now();
        if let Some(prev) = guard.by_conv_id.get(conv).cloned() {
            for prev_tc in &prev.entry.pending_tool_calls {
                let cid = prev_tc.call_id.trim();
                if !cid.is_empty() {
                    guard.by_call_id.remove(cid);
                }
                if let Some(raw_id) = prev_tc.raw_call_id.as_deref().map(str::trim) {
                    if !raw_id.is_empty() {
                        guard.by_call_id.remove(raw_id);
                    }
                }
            }
        }
        let entry = GeminiToolContinuationEntry {
            account_id: CompactString::from(acct),
            conversation_id: conv.to_owned(),
            session_id: session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from),
            parent_request_id: parent_request_id.trim().to_owned(),
            pending_tool_calls: tool_calls.to_vec(),
            updated_at: now,
        };
        let conv_seq = guard.bump_seq();
        {
            let g = &mut *guard;
            GeminiToolContinuationInner::upsert(
                &mut g.by_conv_id,
                &mut g.by_conv_id_order,
                conv.to_owned(),
                entry.clone(),
                conv_seq,
                now,
            );
        }
        for tc in tool_calls {
            let client_id = tc.call_id.trim();
            if !client_id.is_empty() {
                let seq = guard.bump_seq();
                let g = &mut *guard;
                GeminiToolContinuationInner::upsert(
                    &mut g.by_call_id,
                    &mut g.by_call_id_order,
                    client_id.to_owned(),
                    entry.clone(),
                    seq,
                    now,
                );
            }
            if let Some(raw_id) = tc.raw_call_id.as_deref().map(str::trim) {
                if !raw_id.is_empty() && raw_id != client_id {
                    let seq = guard.bump_seq();
                    let g = &mut *guard;
                    GeminiToolContinuationInner::upsert(
                        &mut g.by_call_id,
                        &mut g.by_call_id_order,
                        raw_id.to_owned(),
                        entry.clone(),
                        seq,
                        now,
                    );
                }
            }
        }
    }

    pub fn clear(&self, conversation_ids: &[&str], call_ids: &[String]) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        for id in call_ids {
            let key = id.trim();
            if !key.is_empty() {
                guard.by_call_id.remove(key);
            }
        }
        for cid in conversation_ids {
            let key = cid.trim();
            if !key.is_empty() {
                if let Some(prev) = guard.by_conv_id.remove(key) {
                    for prev_tc in &prev.entry.pending_tool_calls {
                        let c = prev_tc.call_id.trim();
                        if !c.is_empty() {
                            guard.by_call_id.remove(c);
                        }
                        if let Some(raw_id) = prev_tc.raw_call_id.as_deref().map(str::trim) {
                            if !raw_id.is_empty() {
                                guard.by_call_id.remove(raw_id);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Extracts trailing tool-result call IDs (after the last assistant/model turn) across all
/// 4 client wire protocols, plus `trailing_result_count` (> 0 even when a Gemini
/// `functionResponse` omits an explicit `id` so `by_conv_id` fallback still activates and
/// gateway-side ID restoration can verify the raw inbound batch size).
fn extract_trailing_tool_result_call_ids(
    proto: WireProtocol,
    body: &Value,
) -> (Vec<String>, usize) {
    let mut rev_chunks: Vec<Vec<String>> = Vec::new();
    let mut trailing_result_count: usize = 0;

    match proto {
        WireProtocol::Anthropic => {
            if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                for msg in messages.iter().rev() {
                    if msg.get("role").and_then(Value::as_str) == Some("assistant") {
                        break;
                    }
                    let mut chunk = Vec::new();
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                                trailing_result_count += 1;
                                if let Some(id) = block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    chunk.push(id.to_owned());
                                }
                            }
                        }
                    }
                    if !chunk.is_empty() {
                        rev_chunks.push(chunk);
                    }
                }
            }
        }
        WireProtocol::OpenAiChat => {
            if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                for msg in messages.iter().rev() {
                    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                    if role == "assistant" {
                        break;
                    }
                    if role == "tool" {
                        trailing_result_count += 1;
                        if let Some(id) = msg
                            .get("tool_call_id")
                            .or_else(|| msg.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            rev_chunks.push(vec![id.to_owned()]);
                        }
                    }
                }
            }
        }
        WireProtocol::OpenAiResponses => {
            if let Some(input) = body.get("input").and_then(Value::as_array) {
                for item in input.iter().rev() {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let item_role = item.get("role").and_then(Value::as_str).unwrap_or("");
                    if item_role == "assistant"
                        || item_type.ends_with("_call")
                        || item_type == "reasoning"
                    {
                        break;
                    }
                    if item_type.ends_with("_call_output") {
                        trailing_result_count += 1;
                        if let Some(id) = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            rev_chunks.push(vec![id.to_owned()]);
                        }
                    }
                }
            }
        }
        WireProtocol::Gemini => {
            if let Some(contents) = body.get("contents").and_then(Value::as_array) {
                for turn in contents.iter().rev() {
                    if turn.get("role").and_then(Value::as_str) == Some("model") {
                        break;
                    }
                    let mut chunk = Vec::new();
                    if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(fr) = part
                                .get("functionResponse")
                                .or_else(|| part.get("function_response"))
                                .and_then(Value::as_object)
                            {
                                trailing_result_count += 1;
                                if let Some(id) = fr
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    chunk.push(id.to_owned());
                                }
                            }
                        }
                    }
                    if !chunk.is_empty() {
                        rev_chunks.push(chunk);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for chunk in rev_chunks.into_iter().rev() {
        for id in chunk {
            if seen.insert(id.clone()) {
                out.push(id);
            }
        }
    }
    (out, trailing_result_count)
}

fn is_idless_or_synthetic_gemini_call_id(call_id: &str) -> bool {
    let trimmed = call_id.trim();
    trimmed.is_empty() || gateway_proto::wire::gemini::is_synthetic_auto_call_id(trimmed)
}

fn gemini_tool_names_match(candidate: &str, pending: &str) -> bool {
    let c = candidate.trim();
    let p = pending.trim();
    if c.is_empty() || p.is_empty() {
        return false;
    }
    c == p
        || gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(c)
            == gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(p)
}

/// Restores exact upstream CRAGGemini `call_id`s onto id-less trailing Gemini tool calls
/// and tool results when a client (e.g. New API / Google GenAI Go SDK) strips `functionCall.id`
/// and `functionResponse.id` on continuation turns.
///
/// Strictly fail-open (leaves `draft` untouched) unless ALL invariants hold:
/// - `inbound_continuation_call_ids` is empty (never masks partial-ID malformed batches),
/// - `trailing_result_count == binding.pending_tool_calls.len()` (never masks missing/extra
///   results or `flush_unpaired_calls` synthetic error stubs),
/// - every `pending_tool_call` carries a unique, non-empty, non-synthetic `raw_call_id` whose
///   `draft.id_map.to_upstream_tool_id` mapping is identity,
/// - every trailing `ToolResult` in `draft` is id-less or carries a synthetic `call_auto_*` ID,
/// - trailing `ToolResult`s (and their paired preceding `Assistant` `ToolCall`s, when synthetic)
///   match `binding.pending_tool_calls` 1:1 by tool name (FIFO for duplicate names, preserving
///   exact `call_auto_*` pairing across reordered results).
pub(crate) fn restore_gemini_idless_continuation_call_ids(
    draft: &mut AttemptDraft,
    binding: &GeminiToolContinuationEntry,
    inbound_continuation_call_ids: &[String],
    trailing_result_count: usize,
) -> Vec<String> {
    if !inbound_continuation_call_ids.is_empty()
        || binding.pending_tool_calls.is_empty()
        || trailing_result_count != binding.pending_tool_calls.len()
    {
        return Vec::new();
    }

    let mut pending_targets: Vec<(&str, &str)> =
        Vec::with_capacity(binding.pending_tool_calls.len());
    let mut seen_raw_ids: HashSet<&str> = HashSet::with_capacity(binding.pending_tool_calls.len());
    for tc in &binding.pending_tool_calls {
        let Some(raw_id) = tc.raw_call_id.as_deref().map(str::trim).filter(|s| {
            !s.is_empty() && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(s)
        }) else {
            return Vec::new();
        };
        let name = tc.name.trim();
        if name.is_empty()
            || !seen_raw_ids.insert(raw_id)
            || draft.id_map.to_upstream_tool_id(raw_id) != raw_id
        {
            return Vec::new();
        }
        pending_targets.push((raw_id, name));
    }

    let items = draft.items();
    let Some(last_assistant_idx) = items
        .iter()
        .rposition(|item| item.role == FlatRole::Assistant)
    else {
        return Vec::new();
    };

    let mut trailing_result_indices: Vec<usize> = Vec::new();
    for (idx, item) in items.iter().enumerate().skip(last_assistant_idx + 1) {
        if let FlatBlock::ToolResult { call_id, .. } = &item.block {
            if !is_idless_or_synthetic_gemini_call_id(call_id) {
                return Vec::new();
            }
            trailing_result_indices.push(idx);
        }
    }
    if trailing_result_indices.len() != pending_targets.len() {
        return Vec::new();
    }

    let mut assistant_turn_start = last_assistant_idx;
    while assistant_turn_start > 0 && items[assistant_turn_start - 1].role == FlatRole::Assistant {
        assistant_turn_start -= 1;
    }
    let mut preceding_call_indices: Vec<usize> = Vec::new();
    for (idx, item) in items[assistant_turn_start..=last_assistant_idx]
        .iter()
        .enumerate()
    {
        if matches!(item.block, FlatBlock::ToolCall { .. }) {
            preceding_call_indices.push(assistant_turn_start + idx);
        }
    }

    let mut planned_edits: Vec<(usize, String)> =
        Vec::with_capacity(preceding_call_indices.len() + trailing_result_indices.len());
    let mut used_pending = vec![false; pending_targets.len()];

    let all_preceding_synthetic = !preceding_call_indices.is_empty()
        && preceding_call_indices.len() == pending_targets.len()
        && preceding_call_indices.iter().all(|&idx| {
            matches!(
                &items[idx].block,
                FlatBlock::ToolCall { call_id, .. }
                    if is_idless_or_synthetic_gemini_call_id(call_id)
            )
        });

    if all_preceding_synthetic {
        let mut synthetic_to_raw: HashMap<&str, (&str, &str)> =
            HashMap::with_capacity(preceding_call_indices.len());
        for &c_idx in &preceding_call_indices {
            let FlatBlock::ToolCall { call_id, name, .. } = &items[c_idx].block else {
                return Vec::new();
            };
            let Some(p_idx) = pending_targets
                .iter()
                .enumerate()
                .find(|&(i, (_, pname))| !used_pending[i] && name.trim() == *pname)
                .or_else(|| {
                    pending_targets.iter().enumerate().find(|&(i, (_, pname))| {
                        !used_pending[i] && gemini_tool_names_match(name, pname)
                    })
                })
                .map(|(i, _)| i)
            else {
                return Vec::new();
            };
            used_pending[p_idx] = true;
            let (raw_id, pname) = pending_targets[p_idx];
            let trimmed_cid = call_id.trim();
            if trimmed_cid.is_empty()
                || synthetic_to_raw
                    .insert(trimmed_cid, (raw_id, pname))
                    .is_some()
            {
                return Vec::new();
            }
            planned_edits.push((c_idx, raw_id.to_owned()));
        }

        let mut used_result_raw: HashSet<&str> =
            HashSet::with_capacity(trailing_result_indices.len());
        for &r_idx in &trailing_result_indices {
            let FlatBlock::ToolResult {
                call_id, tool_name, ..
            } = &items[r_idx].block
            else {
                return Vec::new();
            };
            let trimmed_cid = call_id.trim();
            let Some(&(raw_id, pname)) = synthetic_to_raw.get(trimmed_cid) else {
                return Vec::new();
            };
            if let Some(tname) = tool_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !gemini_tool_names_match(tname, pname) {
                    return Vec::new();
                }
            }
            if !used_result_raw.insert(raw_id) {
                return Vec::new();
            }
            planned_edits.push((r_idx, raw_id.to_owned()));
        }
    } else {
        if !preceding_call_indices.is_empty() {
            let preceding_real_ids_match = preceding_call_indices.len() == pending_targets.len()
                && preceding_call_indices
                    .iter()
                    .all(|&idx| match &items[idx].block {
                        FlatBlock::ToolCall { call_id, .. } => {
                            let c = call_id.trim();
                            seen_raw_ids.contains(c)
                                || seen_raw_ids.contains(draft.id_map.to_upstream_tool_id(c))
                        }
                        _ => false,
                    });
            if !preceding_real_ids_match {
                return Vec::new();
            }
        }
        for &r_idx in &trailing_result_indices {
            let FlatBlock::ToolResult { tool_name, .. } = &items[r_idx].block else {
                return Vec::new();
            };
            let Some(tname) = tool_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            let Some(p_idx) = pending_targets
                .iter()
                .enumerate()
                .find(|&(i, (_, pname))| !used_pending[i] && tname == *pname)
                .or_else(|| {
                    pending_targets.iter().enumerate().find(|&(i, (_, pname))| {
                        !used_pending[i] && gemini_tool_names_match(tname, pname)
                    })
                })
                .map(|(i, _)| i)
            else {
                return Vec::new();
            };
            used_pending[p_idx] = true;
            planned_edits.push((r_idx, pending_targets[p_idx].0.to_owned()));
        }
    }

    let restored_ids: Vec<String> = pending_targets
        .iter()
        .map(|(raw_id, _)| (*raw_id).to_owned())
        .collect();
    let items_mut = draft.items_mut();
    for (idx, raw_id) in planned_edits {
        match &mut items_mut[idx].block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                *call_id = raw_id;
            }
            _ => {}
        }
    }
    restored_ids
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GeminiTurnLogAction {
    Normal,
    MergeIntoParent {
        parent_request_id: String,
        conversation_id: Option<String>,
        tools: Vec<String>,
    },
    SkipLog,
}

fn clear_gemini_continuation_ids(
    store: &GeminiToolContinuationStore,
    reported_conv_id: Option<&str>,
    outbound_conv_id: Option<&str>,
    consumed_call_ids: &[String],
) {
    let mut conv_ids: Vec<&str> = Vec::with_capacity(2);
    if let Some(c) = reported_conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        conv_ids.push(c);
    }
    if let Some(c) = outbound_conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !conv_ids.contains(&c) {
            conv_ids.push(c);
        }
    }
    store.clear(&conv_ids, consumed_call_ids);
}

#[allow(clippy::too_many_arguments)]
fn finalize_gemini_tool_continuation(
    store: &GeminiToolContinuationStore,
    target_channel: TargetChannel,
    is_gemini_compact: bool,
    account_id: &str,
    request_id: &str,
    session_id: Option<&str>,
    outbound_conversation_id: Option<&str>,
    attempt_continuation_binding: Option<&GeminiToolContinuationEntry>,
    continuation_call_ids: &[String],
    has_trailing_tool_results: bool,
    provider_meta: Option<&GeminiProviderResultMeta>,
    observed_tool_calls: &[GeminiObservedToolCall],
    usage: &FlatUsage,
) -> GeminiTurnLogAction {
    if target_channel != TargetChannel::GeminiCrag || is_gemini_compact {
        return GeminiTurnLogAction::Normal;
    }

    let reported_conv_id = provider_meta
        .and_then(|m| m.conversation_id.as_deref())
        .map(str::trim)
        .filter(|s| is_valid_gemini_conversation_id(s))
        .or_else(|| {
            outbound_conversation_id
                .map(str::trim)
                .filter(|s| is_valid_gemini_conversation_id(s))
        });

    let effective_binding: Option<GeminiToolContinuationEntry> =
        attempt_continuation_binding.cloned().or_else(|| {
            if has_trailing_tool_results {
                reported_conv_id.and_then(|cid| store.resolve_by_conv_id(cid))
            } else {
                None
            }
        });

    let cache_creation = usage.cache_creation_input_tokens.unwrap_or(
        usage.cache_creation_5m_tokens.unwrap_or(0) + usage.cache_creation_1h_tokens.unwrap_or(0),
    );
    let total_used_tokens = usage.input_tokens.unwrap_or(0)
        + usage.output_tokens.unwrap_or(0)
        + usage.cache_read_input_tokens.unwrap_or(0)
        + cache_creation
        + usage.reasoning_tokens.unwrap_or(0);

    let awaiting_tool_results = provider_meta.is_some_and(|m| m.awaiting_tool_results);
    let explicit_local_tool_drain = provider_meta.is_some_and(|m| m.local_tool_drain);
    let has_provider_model_version = provider_meta
        .and_then(|m| m.provider_model_version.as_deref())
        .is_some_and(|s| !s.trim().is_empty());

    // Exact SSOT parity with `src/lib/gemini/scheduler.mjs:6562-6575` (#2435 included).
    let is_local_tool_drain = effective_binding
        .as_ref()
        .is_some_and(|b| b.account_id.as_str() == account_id)
        && awaiting_tool_results
        && !observed_tool_calls.is_empty()
        && total_used_tokens == 0
        && (explicit_local_tool_drain || !has_provider_model_version);

    let effective_parent_request_id = if is_local_tool_drain {
        effective_binding
            .as_ref()
            .map(|b| b.parent_request_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("")
    } else {
        request_id
    };

    if awaiting_tool_results && !observed_tool_calls.is_empty() {
        if let Some(conv_id) = reported_conv_id {
            let effective_sid = session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    effective_binding
                        .as_ref()
                        .and_then(|b| b.session_id.as_deref())
                });
            store.record(
                account_id,
                conv_id,
                effective_sid,
                effective_parent_request_id,
                observed_tool_calls,
                continuation_call_ids,
            );
        } else {
            clear_gemini_continuation_ids(
                store,
                reported_conv_id,
                outbound_conversation_id,
                continuation_call_ids,
            );
        }
    } else {
        clear_gemini_continuation_ids(
            store,
            reported_conv_id,
            outbound_conversation_id,
            continuation_call_ids,
        );
    }

    if !is_local_tool_drain {
        return GeminiTurnLogAction::Normal;
    }

    if effective_parent_request_id.is_empty() {
        return GeminiTurnLogAction::SkipLog;
    }

    let tools: Vec<String> = observed_tool_calls
        .iter()
        .filter_map(|tc| {
            let trimmed = tc.name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect();
    GeminiTurnLogAction::MergeIntoParent {
        parent_request_id: effective_parent_request_id.to_owned(),
        conversation_id: reported_conv_id.map(ToOwned::to_owned),
        tools,
    }
}

// ============================================================================
// Upstream Stream Abstraction & Non-Streaming JSON -> FlatStreamEvent Bridge
// ============================================================================

enum UnifiedRawStream {
    Crag(crate::crag_uds::CragBodyStream),
    CodexOrGemini(CodexBodyStream),
    Gemini(crate::gemini_turn::GeminiBody),
    ApiDirect(crate::api_direct::ApiDirectBodyStream),
}

impl UnifiedRawStream {
    async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Crag(s) => s.next_chunk().await,
            Self::CodexOrGemini(s) => s.next_chunk().await,
            Self::Gemini(body) => body.next_chunk().await,
            Self::ApiDirect(s) => s.next_chunk().await,
        }
    }

    async fn collect_bounded(&mut self, max_bytes: usize) -> Result<Bytes, UpstreamStreamError> {
        match self {
            Self::Crag(s) => s.collect_bounded(max_bytes).await,
            Self::CodexOrGemini(s) => s.collect_bounded(max_bytes).await,
            Self::Gemini(body) => body.collect_bounded(max_bytes).await,
            Self::ApiDirect(s) => s.collect_bounded(max_bytes).await,
        }
    }

    fn submission_uncertain(&self, error: &CanonicalStreamError) -> bool {
        matches!(self, Self::Gemini(body) if body.turn.is_some() || matches!(
            error.code.as_str(),
            "upstream_empty_stream" | "upstream_truncated_empty" | "truncated_response"
                | "upstream_truncated" | "upstream_decode_error"
        ))
    }

    async fn abort_gemini_turn_for_failover(&mut self) {
        if let Self::Gemini(body) = self {
            body.abort_for_failover().await;
        }
    }
}

/// Classify retryable Gemini turn-isolation 503 errors (`"Gemini turn unavailable"`) so they
/// enter `resolve_unified_pre_commit_failure` and activate account failover instead of returning
/// 503 immediately.
///
/// Returns `Some((error_class, hard_exclude_node))`:
/// - `gemini_operation_busy` / `gemini_turn_state_unavailable` / `gemini_admission_unavailable`:
///   `ErrorClass::KernelBusy` (zero node health penalty; excludes this node for the remainder of
///   the request and switches to another eligible account).
/// - `gemini_submission_uncertain` / `gemini_turn_binding_unavailable` /
///   `gemini_environment_required`: `ErrorClass::Server5xx` + hard-exclude this node so we never
///   replay onto an uncertain or misconfigured account, switching immediately to another account.
///
/// Non-retryable hard blocks (e.g. Claude `license_binding_mismatch` 403, `gemini_waf_required`,
/// `google_ai_plan_reauth_required`, `gemini_turn_envelope_required`, `gemini_cancel_target_invalid`)
/// return `None` and stay terminal `Blocked`.
pub use crate::craggemini_client::GEMINI_FIRST_BYTE_TIMEOUT_CODE;

fn classify_retryable_gemini_turn_blocked(
    target_channel: TargetChannel,
    http_status: u16,
    code: &str,
) -> Option<(ErrorClass, bool)> {
    if target_channel == TargetChannel::GeminiCrag
        && http_status == 504
        && code == GEMINI_FIRST_BYTE_TIMEOUT_CODE
    {
        // The kernel turn was cancelled; exclude this account for the rest of the request so the
        // still-running turn is never re-submitted, but it is a slow turn, not an account fault
        // (`scheduler_core::health` exempts first-byte timeouts from ban/cooldown).
        return Some((ErrorClass::Timeout, true));
    }
    if target_channel != TargetChannel::GeminiCrag || http_status != 503 {
        return None;
    }
    match code {
        "gemini_maintenance_draining" => Some((ErrorClass::KernelBusy, false)),
        "gemini_operation_busy"
        | "gemini_turn_state_unavailable"
        | "gemini_admission_unavailable" => Some((ErrorClass::KernelBusy, true)),
        "gemini_submission_uncertain"
        | "gemini_turn_binding_unavailable"
        | "gemini_environment_required" => Some((ErrorClass::Server5xx, true)),
        _ => None,
    }
}

/// Upstream SSE framer (SSOT `Utf8SseFrameDecoder`), bounded like the raw `SseStreamProcessor`.
fn new_upstream_sse_framer() -> Utf8SseFrameDecoder {
    Utf8SseFrameDecoder::new(gateway_proto::MAX_BUFFER_BYTES)
}

/// Decodes a complete non-streaming upstream JSON completion through the platform SSOT decoder
/// (`decode_json_events(&Value)`, no re-serialization) so it flows through the same
/// `SseRedactionRestorer` + `AttemptIdMap` + encoder / `FlatResultCollector` pipeline as SSE.
/// Fills an empty `MessageStart.model` with the dispatched upstream model.
fn decode_upstream_json_events(
    decoder: &mut AnyUpstreamDecoder,
    val: &Value,
    fallback_model: &str,
) -> Result<Vec<FlatStreamEvent>, DecodeError> {
    let mut out = Vec::new();
    decoder.decode_json_events(val, &mut out)?;
    if let Some(FlatStreamEvent::MessageStart { model, .. }) = out.first_mut()
        && model.is_empty()
    {
        fallback_model.clone_into(model);
    }
    Ok(out)
}

// ============================================================================
// Model Routing, Token Estimation & Redactor Config Helpers
// ============================================================================

pub fn classify_model_family_and_virtual_pool(
    endpoint_kind: &InboundEndpointKind,
    model: &str,
) -> Option<(ModelFamily, &'static str)> {
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    let bare = bare.strip_suffix("[1m]").unwrap_or(&bare);
    if bare.is_empty() {
        if matches!(endpoint_kind, InboundEndpointKind::Gemini { .. }) {
            return Some((ModelFamily::Gemini, "__virtual_gemini__"));
        }
        return None;
    }
    if bare.starts_with("ag-claude-") || bare.starts_with("antigravity-claude-") {
        return None;
    }
    if bare.starts_with("gemini-")
        || bare.starts_with("anti-claude-")
        || bare.starts_with("ag-")
        || bare.starts_with("antigravity-")
        || bare == "nano-banana-2"
        || bare.starts_with("nano-banana-")
    {
        return Some((ModelFamily::Gemini, "__virtual_gemini__"));
    }
    if bare.starts_with("claude-")
        || bare.starts_with("anthropic.claude-")
        || bare == "auto"
        || bare == "sonnet"
        || bare == "opus"
        || bare == "haiku"
        || bare == "fable"
        || bare.starts_with("sonnet-")
        || bare.starts_with("opus-")
        || bare.starts_with("haiku-")
        || bare.starts_with("fable-")
        || bare.starts_with("mythos-")
    {
        return Some((ModelFamily::Claude, "__virtual_claude__"));
    }
    if bare.starts_with("gpt-")
        || bare.starts_with("chatgpt-")
        || bare.starts_with("codex")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
    {
        return Some((ModelFamily::Openai, "__virtual_codex__"));
    }
    None
}

fn pool_is_gemini_oauth_scoped(routing_raw: &Value, pool_id: &str) -> bool {
    if pool_id.is_empty() {
        return false;
    }
    if pool_id == "__virtual_gemini__" {
        return true;
    }
    let check_entry = |entry: &Value| -> bool {
        if entry
            .get("group_type")
            .or_else(|| entry.get("platform"))
            .and_then(Value::as_str)
            .is_some_and(|g| g.trim().eq_ignore_ascii_case("gemini"))
        {
            return true;
        }
        let has_gemini_envs = entry
            .get("gemini_env_ids")
            .or_else(|| entry.get("allowed_gemini_envs"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_vms = entry
            .get("vm_ids")
            .or_else(|| entry.get("allowed_vms"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        has_gemini_envs && !has_vms
    };
    match routing_raw.get("pools") {
        Some(Value::Array(arr)) => arr.iter().any(|p| {
            p.get("id").and_then(Value::as_str).unwrap_or("") == pool_id && check_entry(p)
        }),
        Some(Value::Object(map)) => map.get(pool_id).is_some_and(check_entry),
        _ => false,
    }
}

fn is_gemini_oauth_scoped_request(
    api_key: &ApiKeyAuthRecord,
    explicit_pool_id: Option<&str>,
    routing_raw: &Value,
) -> bool {
    if api_key.effective_category() == "api" {
        return false;
    }
    if api_key.effective_group_type() == "gemini" {
        return true;
    }
    if let Some(pid) = explicit_pool_id {
        if pool_is_gemini_oauth_scoped(routing_raw, pid) {
            return true;
        }
    }
    if api_key.allowed_pool_ids.len() == 1
        && pool_is_gemini_oauth_scoped(routing_raw, api_key.allowed_pool_ids[0].as_str())
    {
        return true;
    }
    false
}

fn push_unique_node_key(keys: &mut Vec<NodeKey>, nk: NodeKey) {
    if !keys.contains(&nk) {
        keys.push(nk);
    }
}

fn format_endpoint_node_key(ep_id: &str, fleet_store: &dyn FleetSnapshotStore) -> NodeKey {
    if ep_id.contains(':') {
        return CompactString::from(ep_id);
    }
    if let Some(ep) = fleet_store.get_api_endpoint(ep_id) {
        if !ep.node_key.is_empty() {
            return ep.node_key.clone();
        }
    }
    CompactString::from(format!("api_endpoint:{ep_id}"))
}

fn api_endpoint_protocol_family(raw_protocol: &str) -> Option<ModelFamily> {
    let p = raw_protocol.trim().to_ascii_lowercase();
    if matches!(
        p.as_str(),
        "anthropic" | "claude" | "anthropic_messages" | "messages"
    ) || p.contains("anthropic")
        || p.contains("claude")
    {
        return Some(ModelFamily::Claude);
    }
    if matches!(
        p.as_str(),
        "openai"
            | "openai_auto"
            | "openai_chat"
            | "openai-chat"
            | "openai_responses"
            | "openai-responses"
            | "responses"
            | "chat"
            | "codex"
    ) || p.contains("openai")
        || p.contains("codex")
    {
        return Some(ModelFamily::Openai);
    }
    if matches!(p.as_str(), "google" | "gemini") || p.contains("google") || p.contains("gemini") {
        return Some(ModelFamily::Gemini);
    }
    None
}

fn effective_target_model_family(
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
) -> Option<ModelFamily> {
    if model_family != ModelFamily::Other {
        return Some(model_family);
    }
    inbound_proto.map(|proto| match proto {
        WireProtocol::Anthropic => ModelFamily::Claude,
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => ModelFamily::Openai,
        WireProtocol::Gemini => ModelFamily::Gemini,
    })
}

fn api_endpoint_matches_request(
    ep: &ApiEndpointRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
) -> bool {
    if !ep.enabled {
        return false;
    }
    if let Some(want_family) = effective_target_model_family(model_family, inbound_proto) {
        if api_endpoint_protocol_family(ep.protocol.as_str()) != Some(want_family) {
            return false;
        }
    }
    if let Some(model) = requested_model.map(str::trim).filter(|m| !m.is_empty()) {
        if (!ep.model_aliases.is_empty() || !ep.model_map.is_empty())
            && resolve_upstream_pool(ep, model).is_empty()
        {
            return false;
        }
    }
    true
}

fn push_matching_endpoint_node_keys(
    keys: &mut Vec<NodeKey>,
    api_key: &ApiKeyAuthRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
    fleet_store: &dyn FleetSnapshotStore,
) {
    match api_key.constrained_endpoint_pins() {
        Some(ep_ids) => {
            for ep_id in ep_ids {
                let lookup_id = ep_id
                    .strip_prefix("api_endpoint:")
                    .unwrap_or(ep_id.as_str());
                if let Some(ep) = fleet_store.get_api_endpoint(lookup_id) {
                    if !api_endpoint_matches_request(
                        &ep,
                        model_family,
                        inbound_proto,
                        requested_model,
                    ) {
                        continue;
                    }
                }
                push_unique_node_key(keys, format_endpoint_node_key(ep_id.as_str(), fleet_store));
            }
        }
        None => {
            for ep in fleet_store.list_api_endpoints() {
                if !api_endpoint_matches_request(&ep, model_family, inbound_proto, requested_model)
                {
                    continue;
                }
                let nk = if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                };
                push_unique_node_key(keys, nk);
            }
        }
    }
}

/// Request-aware `resolve_legacy_allowed_node_keys` filtering `api_endpoints` by upstream
/// protocol (`model_family` / `inbound_proto`) and `model_aliases`/`model_map`/`prefix`.
pub(crate) fn resolve_legacy_allowed_node_keys_for_request(
    api_key: &ApiKeyAuthRecord,
    model_family: ModelFamily,
    inbound_proto: Option<WireProtocol>,
    requested_model: Option<&str>,
    fleet_store: &dyn FleetSnapshotStore,
) -> Vec<NodeKey> {
    let cat = api_key.effective_category();
    if cat == "api" {
        let mut keys = Vec::new();
        push_matching_endpoint_node_keys(
            &mut keys,
            api_key,
            model_family,
            inbound_proto,
            requested_model,
            fleet_store,
        );
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    if model_family == ModelFamily::Gemini {
        let Some(gem_envs) = api_key.constrained_gemini_env_pins() else {
            return Vec::new();
        };
        let mut keys: Vec<NodeKey> = gem_envs
            .into_iter()
            .map(|env_id| {
                if env_id.contains(':') {
                    env_id
                } else {
                    CompactString::from(format!("gemini_env:{env_id}"))
                }
            })
            .collect();
        if cat == "all" {
            push_matching_endpoint_node_keys(
                &mut keys,
                api_key,
                model_family,
                inbound_proto,
                requested_model,
                fleet_store,
            );
        }
        if keys.is_empty() {
            keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
        }
        return keys;
    }

    let Some(vm_ids) = api_key.constrained_vm_pins() else {
        return Vec::new();
    };
    let mut keys: Vec<NodeKey> = vm_ids
        .into_iter()
        .filter_map(|vm| {
            if vm.contains(':') {
                if let Some(ep_id) = vm.strip_prefix("api_endpoint:") {
                    if let Some(ep) = fleet_store.get_api_endpoint(ep_id) {
                        if !api_endpoint_matches_request(
                            &ep,
                            model_family,
                            inbound_proto,
                            requested_model,
                        ) {
                            return None;
                        }
                    }
                }
                return Some(vm);
            }
            if let Some(rec) = fleet_store.get_vm(vm.as_str()) {
                if !rec.node_key.is_empty() {
                    return Some(rec.node_key.clone());
                }
            }
            if let Some(ep) = fleet_store.get_api_endpoint(vm.as_str()) {
                if !api_endpoint_matches_request(&ep, model_family, inbound_proto, requested_model)
                {
                    return None;
                }
                return Some(if !ep.node_key.is_empty() {
                    ep.node_key.clone()
                } else {
                    CompactString::from(format!("api_endpoint:{}", ep.id))
                });
            }
            let prefix = match model_family {
                ModelFamily::Openai => "codex_vm",
                ModelFamily::Gemini => "gemini_env",
                ModelFamily::Claude | ModelFamily::Other => "claude_vm",
            };
            Some(CompactString::from(format!("{prefix}:{vm}")))
        })
        .collect();
    if cat == "all" {
        push_matching_endpoint_node_keys(
            &mut keys,
            api_key,
            model_family,
            inbound_proto,
            requested_model,
            fleet_store,
        );
    }
    if keys.is_empty() {
        keys.push(CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL));
    }
    keys
}

#[inline]
fn is_fable_51_model_id(s: &str) -> bool {
    s.starts_with("claude-fable-5-1") || s.starts_with("claude-fable-5.1")
}

#[inline]
fn is_opus_55_model_id(s: &str) -> bool {
    s.starts_with("claude-opus-5-5") || s.starts_with("claude-opus-5.5")
}

/// Match `model` against a slot's `allowed_models` allowlist
/// (parity with `src/lib/pool/slot-model-gate.mjs:modelMatchesAllowlist`).
pub(crate) fn model_matches_allowlist_entry(model: &str, allowed: &[CompactString]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let a = model.trim().to_ascii_lowercase();
    if a.is_empty() {
        return false;
    }
    for entry in allowed {
        let b = entry.trim().to_ascii_lowercase();
        if b.is_empty() {
            continue;
        }
        if a == b {
            return true;
        }
        if is_fable_51_model_id(&a) != is_fable_51_model_id(&b) {
            continue;
        }
        if is_opus_55_model_id(&a) != is_opus_55_model_id(&b) {
            continue;
        }
        if a.strip_prefix(b.as_str())
            .is_some_and(|rest| rest.starts_with('-'))
            || b.strip_prefix(a.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        {
            return true;
        }
    }
    false
}

/// Collect `NodeKey`s currently denied/cooled for `model` on `VmRuntimeRecord`
/// (`model_denied_until`, `model_states`, `allowed_models`) so `keep_pin_on_model_gate`
/// borrows cleanly without breaking session sticky affinity.
pub(crate) fn collect_model_gated_nodes_for_request(
    fleet: &dyn FleetSnapshotStore,
    model: &str,
    explicit_pin_node_key: Option<&NodeKey>,
    model_family: ModelFamily,
    now_ms: u64,
) -> Vec<NodeKey> {
    let mut out = Vec::new();
    for vm in fleet.list_vms() {
        if explicit_pin_node_key == Some(&vm.node_key) {
            continue;
        }
        let matches_family = match model_family {
            ModelFamily::Claude => {
                !vm.node_key.starts_with("codex_vm:") && !vm.node_key.starts_with("gemini_env:")
            }
            ModelFamily::Openai => vm.node_key.starts_with("codex_vm:"),
            ModelFamily::Gemini => vm.node_key.starts_with("gemini_env:"),
            ModelFamily::Other => true,
        };
        if !matches_family {
            continue;
        }
        let gated = vm.is_model_denied_or_cooling(model, now_ms)
            || (!vm.allowed_models.is_empty()
                && !model_matches_allowlist_entry(model, &vm.allowed_models));
        if gated && !out.contains(&vm.node_key) {
            out.push(vm.node_key.clone());
        }
    }
    out
}

pub(crate) fn keep_pin_on_model_gate_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("pool")
        .and_then(|p| p.get("keep_pin_on_model_gate"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub(crate) fn session_affinity_first_enabled(routing_raw: &Value) -> bool {
    routing_raw
        .get("pool")
        .and_then(|p| p.get("session_affinity_first"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn eager_tool_streaming_enabled(routing_raw: &Value) -> bool {
    ["failover", "compatibility"]
        .into_iter()
        .find_map(|section| {
            routing_raw
                .get(section)?
                .get("eager_tool_streaming")?
                .as_bool()
        })
        .unwrap_or(true)
}

pub(crate) fn is_upstream_model_gate_error(status: u16, reason: &str, err_text: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    if matches!(
        r.as_str(),
        "model_not_found"
            | "model_not_allowed"
            | "model_cooldown"
            | "model_denied"
            | "fable_requires_max"
            | "unsupported_model"
    ) {
        return true;
    }
    if matches!(status, 400 | 403 | 404) {
        let lower = err_text.to_ascii_lowercase();
        return lower.contains("model")
            && (lower.contains("not_found")
                || lower.contains("not found")
                || lower.contains("unsupported")
                || lower.contains("not allowed")
                || lower.contains("does not exist")
                || lower.contains("denied"));
    }
    false
}

#[inline]
fn strip_gemini_or_anti_prefix(s: &str) -> &str {
    if let Some(rest) = s
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("anti-"))
        .and_then(|_| s.get(5..))
    {
        if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            return rest;
        }
    } else if let Some(rest) = s
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("ag-"))
        .and_then(|_| s.get(3..))
    {
        if !rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            return rest;
        }
    }
    s
}

/// Resolve Gemini quota bucket (`"3p"`, `"gemini-argon-wtu"`, or `"gemini"`)
/// matching `src/lib/gemini/model-catalog.mjs:quotaGroupForModel`.
pub(crate) fn quota_group_for_model(model: &str) -> Option<CompactString> {
    let mut s = model.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"models/") {
        s = &s[7..];
    }
    s = strip_gemini_or_anti_prefix(s);
    let lower = s.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.starts_with("claude-")
        || lower.starts_with("gpt-")
        || lower.starts_with("chatgpt-")
        || lower.starts_with("codex")
        || matches!(lower.as_str(), "o1" | "o3" | "o4")
        || lower.starts_with("o1-")
        || lower.starts_with("o3-")
        || lower.starts_with("o4-")
    {
        Some(CompactString::const_new("3p"))
    } else if lower.contains("argon") {
        Some(CompactString::const_new("gemini-argon-wtu"))
    } else {
        Some(CompactString::const_new("gemini"))
    }
}

/// Resolve Gemini per-model / effort `model_group` key with `quotaGroupForModel` fallback.
pub(crate) fn resolve_gemini_model_group(
    fleet: &dyn FleetSnapshotStore,
    model: &str,
    requested_effort: Option<&str>,
) -> Option<CompactString> {
    let mut s = model.trim();
    if s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"models/") {
        s = &s[7..];
    }
    s = strip_gemini_or_anti_prefix(s);
    let cleaned = s.trim().to_ascii_lowercase();
    if cleaned.is_empty() {
        return None;
    }
    let effort_key = requested_effort
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| {
            let e_lower = e.to_ascii_lowercase();
            if cleaned.ends_with(&format!("-{e_lower}")) {
                cleaned.clone()
            } else {
                format!("{cleaned}-{e_lower}")
            }
        });

    for env in fleet.list_gemini_envs() {
        if let Some(mg) = env
            .model_group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
        {
            let mg_lower = mg.to_ascii_lowercase();
            if mg_lower == cleaned || effort_key.as_deref() == Some(mg_lower.as_str()) {
                return Some(CompactString::from(mg_lower));
            }
        }
    }
    if let Some(ek) = effort_key {
        return Some(CompactString::from(ek));
    }
    quota_group_for_model(model)
}

fn estimate_str_tokens_cjk_aware(s: &str) -> u64 {
    let mut cjk = 0u64;
    let mut non_cjk_bytes = 0u64;
    for ch in s.chars() {
        let cp = ch as u32;
        if (0x4E00..=0x9FFF).contains(&cp)
            || (0x3400..=0x4DBF).contains(&cp)
            || (0x3040..=0x30FF).contains(&cp)
            || (0xAC00..=0xD7AF).contains(&cp)
        {
            cjk += 1;
        } else {
            non_cjk_bytes += ch.len_utf8() as u64;
        }
    }
    cjk + non_cjk_bytes.div_ceil(3)
}

fn estimate_value_tokens(v: &Value) -> u64 {
    match v {
        Value::String(s) => estimate_str_tokens_cjk_aware(s),
        Value::Array(arr) => arr.iter().map(estimate_value_tokens).sum(),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image") {
                return 1_600;
            }
            map.values().map(estimate_value_tokens).sum()
        }
        _ => 0,
    }
}

#[derive(Clone, Copy)]
struct AnthropicPromptRisk {
    full: u64,
    initial: u64,
    threshold: u64,
}

impl AnthropicPromptRisk {
    fn for_attempt(self, attempt_no: u32) -> (bool, Option<u64>) {
        // A switch may land on a different account. Do not carry over a cache discount.
        let tokens = if attempt_no > 1 {
            self.full
        } else {
            self.initial
        };
        (self.threshold > 0 && tokens >= self.threshold, Some(tokens))
    }
}

fn estimate_anthropic_large_cold(
    raw_len: usize,
    body_json: Option<&Value>,
    routing_raw: &Value,
) -> AnthropicPromptRisk {
    let threshold = routing_raw
        .get("quota")
        .and_then(|q| q.get("large_cold_uncached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(100_000);
    let fallback = AnthropicPromptRisk {
        full: raw_len as u64 / 4,
        initial: raw_len as u64 / 4,
        threshold,
    };
    if raw_len < 32_000 {
        return AnthropicPromptRisk {
            threshold: 0,
            ..fallback
        };
    }
    let Some(val) = body_json else {
        return fallback;
    };
    // Only an explicit block breakpoint in the historical prefix is a hint.
    // A tool schema/property named cache_control is data, not a cache hit.
    let messages = val.get("messages").and_then(Value::as_array);
    let last_assistant = messages.and_then(|msgs| {
        msgs.iter()
            .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("assistant"))
    });
    let mut full = 0;
    let mut prefix = 0;
    let mut push_segment = |item: &Value, historical: bool| {
        full += estimate_value_tokens(item);
        if historical
            && item
                .get("cache_control")
                .and_then(|cc| cc.get("type"))
                .and_then(Value::as_str)
                == Some("ephemeral")
        {
            prefix = full;
        }
    };
    if let Some(sys) = val.get("system") {
        if let Some(arr) = sys.as_array() {
            for item in arr {
                push_segment(item, last_assistant.is_some());
            }
        } else {
            push_segment(sys, last_assistant.is_some());
        }
    }
    if let Some(tools) = val.get("tools").and_then(Value::as_array) {
        for tool in tools {
            push_segment(tool, last_assistant.is_some());
        }
    }
    if let Some(msgs) = messages {
        for (i, msg) in msgs.iter().enumerate() {
            let historical = last_assistant.is_some_and(|last| i <= last);
            if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for block in arr {
                    push_segment(block, historical);
                }
            } else {
                push_segment(msg, historical);
            }
        }
    }
    if full == 0 {
        return fallback;
    }
    AnthropicPromptRisk {
        full,
        initial: full - prefix,
        threshold,
    }
}

/// Request-scoped model family classifier (#70 B2 fix):
/// Unprefixed 3P `claude-*` / `gpt-*` models ONLY route into `GeminiEnv` when the caller's
/// `api_key.group_type == "gemini"` or the request is explicitly bound to a Gemini OAuth pool;
/// otherwise model names strictly govern family selection regardless of inbound wire protocol!
pub fn classify_model_family_for_request(
    endpoint_kind: &InboundEndpointKind,
    model: &str,
    api_key: &ApiKeyAuthRecord,
    explicit_pool_id: Option<&str>,
    routing_raw: &Value,
) -> Option<(ModelFamily, &'static str)> {
    let base = classify_model_family_and_virtual_pool(endpoint_kind, model)?;
    if base.0 == ModelFamily::Openai
        && is_gemini_oauth_scoped_request(api_key, explicit_pool_id, routing_raw)
    {
        return Some((ModelFamily::Gemini, "__virtual_gemini__"));
    }
    Some(base)
}

const ATTEMPT_ERROR_DETAIL_MAX_BYTES: usize = 2048;

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Same wording as `CLIENT_POOL_*_MESSAGE` in `src/lib/core/errors.mjs`.
const CLIENT_POOL_UNAVAILABLE_MESSAGE: &str = "号池当前没有可用账号";
pub(crate) const CLIENT_POOL_RATE_LIMITED_MESSAGE: &str = "号池账号均被上游限流，稍后再试";

/// An explicit upstream content-policy refusal (usage policy, content filter, "unable to
/// respond") judges the prompt, not the account. It keeps its request-level handling even when
/// it arrives with a 403 that the status-only classifier files under `AuthError`.
fn is_explicit_policy_refusal(canonical: &CanonicalStreamError) -> bool {
    gateway_risk::pre_dispatch::classify_upstream_400_error(
        canonical.status,
        Some(canonical.code.as_str()),
        canonical.message.as_str(),
        None,
    )
    .is_some_and(|verdict| verdict.is_policy_refusal)
}

/// Failures that describe the selected account rather than the request: switch accounts, and
/// never show the upstream text to the client.
fn is_account_side_failure_class(class: ErrorClass) -> bool {
    matches!(
        class,
        ErrorClass::PermanentBan
            | ErrorClass::AuthError
            | ErrorClass::RateLimit429
            | ErrorClass::QuotaExhausted
    )
}

/// A Codex slot answered HTTP 400 `... is not supported when using Codex with a ChatGPT account`:
/// the account behind the slot cannot serve the requested model (seat revoked, plan downgraded,
/// account catalog without the model). It describes the account, so the request must switch to
/// another node. The wording is Codex-specific and only honoured on the Codex channel.
fn is_codex_account_model_unsupported(
    channel: TargetChannel,
    canonical: &CanonicalStreamError,
) -> bool {
    channel == TargetChannel::CodexOAuth
        && scheduler_core::health::is_account_model_unsupported_400(
            canonical.status,
            canonical.message.as_str(),
        )
}

#[derive(Clone, Debug)]
struct PendingAttemptFailure {
    canonical: CanonicalStreamError,
    error_class: ErrorClass,
    scheduler_signature: Option<&'static str>,
    retry_after_sec: Option<u64>,
    quota_headers: Option<QuotaHeaders>,
    cooldown_scope: Option<CompactString>,
    retry_same_account: bool,
    wording_only_ban: bool,
    upstream_reason: Option<CompactString>,
    action_url: Option<String>,
    html_or_edge_403: bool,
    quota_exhausted_confirmed: Option<bool>,
    auth_dead: bool,
    auth_dead_reason: Option<CompactString>,
}

impl PendingAttemptFailure {
    fn from_canonical(
        mut canonical: CanonicalStreamError,
        quota_headers: Option<QuotaHeaders>,
        retry_same_account: bool,
    ) -> Self {
        let is_individual_quota = is_gemini_individual_quota_text(&canonical.message);
        let combined = format!("{} {}", canonical.code, canonical.message).to_ascii_lowercase();
        let unauthorized_detail =
            crate::quota_headers::is_openai_unauthorized_detail(&canonical.message);
        let deactivated_ws = crate::quota_headers::is_deactivated_workspace(&combined);
        let is_perm_ban = crate::quota_headers::is_permanent_ban_text(&combined)
            || deactivated_ws
            || unauthorized_detail;
        let wording_only_ban = is_perm_ban
            && !unauthorized_detail
            && crate::quota_headers::is_wording_only_ban_text(&combined);
        let upstream_reason = crate::quota_headers::extract_structured_upstream_reason(&combined);
        let html_or_edge_403 =
            canonical.status == 403 && crate::quota_headers::is_proxy_edge_403(&combined);
        let action_url = crate::quota_headers::extract_google_action_url(&canonical.message);
        // Keep these in step with `classify_upstream_http_response`, which sorts the same upstream
        // failures when they arrive as a plain HTTP error instead of a pre-first-frame SSE error.
        let lower_msg = canonical.message.to_ascii_lowercase();
        let error_class = if canonical.is_context_length_exceeded
            || is_context_length_exceeded_message(&canonical.message)
        {
            ErrorClass::ContextTooLong
        } else if matches!(canonical.status, 408 | 504) {
            ErrorClass::Timeout
        } else if canonical.code.as_str() == "runtime_queue_full"
            || lower_msg.contains("runtime queue is full")
        {
            ErrorClass::KernelBusy
        } else if matches!(canonical.status, 500..=599)
            && crate::quota_headers::is_overloaded_text(&combined)
        {
            // An upstream overload that arrives as a pre-first-frame stream error (Codex
            // `server_is_overloaded`, Anthropic `overloaded_error`) is the same failure the HTTP
            // path already sorts as `Overloaded529`; without this it fell through to `Server5xx`
            // (30s transient ban plus the node cooldown ladder).
            ErrorClass::Overloaded529
        } else if html_or_edge_403 {
            ErrorClass::Transport
        } else if matches!(canonical.status, 400..=403) && is_perm_ban {
            ErrorClass::PermanentBan
        } else if canonical.status == 400
            && (crate::quota_headers::is_credit_balance_error(&combined)
                || crate::quota_headers::is_identity_verification_required(&combined))
        {
            ErrorClass::AuthError
        } else {
            match canonical.status {
                429 if is_individual_quota => ErrorClass::QuotaExhausted,
                429 => ErrorClass::RateLimit429,
                529 => ErrorClass::Overloaded529,
                401 | 403 => ErrorClass::AuthError,
                400..=499 => ErrorClass::Client4xx,
                _ => ErrorClass::Server5xx,
            }
        };
        let is_verify = crate::quota_headers::is_identity_verification_required(&combined);
        let is_loc = combined.contains("location_unsupported")
            || combined.contains("unsupported location")
            || combined.contains("unsupported_region");
        let auth_dead = is_verify
            || is_loc
            || (matches!(
                error_class,
                ErrorClass::AuthError | ErrorClass::PermanentBan
            ) && !wording_only_ban);
        let auth_dead_reason = if !auth_dead {
            None
        } else if is_verify {
            Some(CompactString::const_new("verification_required"))
        } else if is_loc {
            Some(CompactString::const_new("location_unsupported"))
        } else if error_class == ErrorClass::PermanentBan {
            Some(CompactString::const_new("permanent_ban"))
        } else {
            Some(CompactString::const_new("auth_dead"))
        };
        // A pre-first-frame SSE `authentication_error`/`permission_error` arrives non-retryable,
        // but it describes this account, not the request: another account can still serve it.
        if is_account_side_failure_class(error_class) && !is_explicit_policy_refusal(&canonical) {
            canonical.retryable = true;
        }
        let cooldown_scope = fable_cooldown_scope(canonical.code.as_str());
        Self {
            canonical,
            error_class,
            scheduler_signature: None,
            retry_after_sec: None,
            quota_headers,
            cooldown_scope,
            retry_same_account,
            wording_only_ban,
            upstream_reason,
            action_url,
            html_or_edge_403,
            quota_exhausted_confirmed: None,
            auth_dead,
            auth_dead_reason,
        }
    }

    fn from_gemini_canonical(
        mut canonical: CanonicalStreamError,
        quota_headers: Option<QuotaHeaders>,
    ) -> Self {
        let class = classify_gemini_canonical_error(
            canonical.status,
            canonical.code.as_str(),
            canonical.message.as_str(),
        );
        if class.error_class == ErrorClass::ContextTooLong {
            canonical.is_context_length_exceeded = true;
        }
        canonical.retryable = class.retryable && !canonical.is_context_length_exceeded;
        let msg_lower = canonical.message.to_ascii_lowercase();
        let auth_dead_reason = if class.auth_dead {
            if class.reason == "gemini_account_verification_required"
                || class.upstream_reason.as_deref() == Some("VALIDATION_REQUIRED")
                || crate::quota_headers::is_identity_verification_required(&msg_lower)
            {
                Some(CompactString::const_new("verification_required"))
            } else if class.reason == "gemini_location_unsupported"
                || class.upstream_reason.as_deref() == Some("UNSUPPORTED_REGION")
            {
                Some(CompactString::const_new("location_unsupported"))
            } else if class.error_class == ErrorClass::PermanentBan {
                Some(CompactString::const_new("permanent_ban"))
            } else {
                Some(CompactString::const_new("auth_dead"))
            }
        } else {
            None
        };
        Self {
            canonical,
            error_class: class.error_class,
            scheduler_signature: None,
            retry_after_sec: class.retry_after_sec,
            quota_headers,
            cooldown_scope: None,
            retry_same_account: class.retry_same_account,
            wording_only_ban: class.wording_only_ban,
            upstream_reason: class.upstream_reason,
            action_url: class.action_url,
            html_or_edge_403: class.html_or_edge_403,
            quota_exhausted_confirmed: class.quota_exhausted_confirmed,
            auth_dead: class.auth_dead,
            auth_dead_reason,
        }
    }

    /// What the client sees when this failure ends the request. Account-side failures (ban,
    /// revoked/unverified/unlicensed account, account quota or rate limit) describe the pool's
    /// accounts, not the request, so the client gets a generic pool error; the upstream text stays
    /// in usage logs and failure reports.
    fn client_canonical(&self) -> std::borrow::Cow<'_, CanonicalStreamError> {
        let c = &self.canonical;
        if is_explicit_policy_refusal(c) {
            return std::borrow::Cow::Borrowed(c);
        }
        // The Google AI Plan per-model limits carry the gateway's own wording (which model, when it
        // resets, switch models), not the account's upstream text, and it is actionable.
        if matches!(
            c.code.as_str(),
            "google_ai_plan_rate_limit" | "google_ai_plan_daily_limit"
        ) {
            return std::borrow::Cow::Borrowed(c);
        }
        let (status, code, message) = if matches!(
            self.error_class,
            ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted
        ) {
            (429, "pool_rate_limited", CLIENT_POOL_RATE_LIMITED_MESSAGE)
        } else if is_account_side_failure_class(self.error_class)
            || c.code.as_str() == "crag_license_denied"
        {
            (503, "pool_unavailable", CLIENT_POOL_UNAVAILABLE_MESSAGE)
        } else {
            return std::borrow::Cow::Borrowed(c);
        };
        std::borrow::Cow::Owned(CanonicalStreamError {
            code: CompactString::const_new(code),
            message: message.to_owned(),
            status,
            retryable: c.retryable,
            is_context_length_exceeded: false,
        })
    }

    fn with_sse_timeout_signature(mut self, channel: TargetChannel, upstream_is_sse: bool) -> Self {
        // CRAG emits this exact error when its first-output timer expires before any output.
        // Preserve the wire error and use the scheduler's existing no-cooldown signature.
        if upstream_is_sse
            && channel == TargetChannel::CcNativeCrag
            && self.error_class == ErrorClass::Timeout
            && self.canonical.code == "timeout_error"
            && self.canonical.message == "request timed out: first_output"
        {
            self.scheduler_signature = Some(scheduler_core::health::FIRST_BYTE_TIMEOUT_SIGNATURE);
        }
        self
    }

    /// Make a Codex account-level "model not supported" 400 retryable so the request switches to
    /// another node, and stamp the scheduler signature that cools this model on this node.
    /// `error_class` stays `Client4xx`: the account is alive, and a caller that runs out of nodes
    /// still gets the original 400 with the original message.
    fn with_codex_account_model_unsupported(mut self, channel: TargetChannel) -> Self {
        if is_codex_account_model_unsupported(channel, &self.canonical) {
            self.canonical.retryable = true;
            self.scheduler_signature =
                Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
        }
        self
    }

    fn to_failure_report(&self, exit_id: Option<String>) -> FailureReport {
        FailureReport {
            http_status: self.canonical.status,
            error_class: self.error_class,
            error_signature: Some(
                self.scheduler_signature
                    .unwrap_or(self.canonical.code.as_str())
                    .to_owned(),
            ),
            error_message: Some(self.canonical.message.clone()),
            retry_after_sec: self.retry_after_sec,
            quota_headers: self.quota_headers.clone(),
            cooldown_scope: self.cooldown_scope.clone(),
            exit_id,
            wording_only_ban: self.wording_only_ban,
            upstream_reason: self.upstream_reason.clone(),
            action_url: self.action_url.clone(),
            html_or_edge_403: self.html_or_edge_403,
            quota_exhausted_confirmed: self.quota_exhausted_confirmed,
        }
    }
}

fn push_pre_commit_auth_dead_telemetry(
    engine: &SchedulerEngine,
    node_key: &NodeKey,
    pending: &PendingAttemptFailure,
) {
    if !pending.auth_dead {
        return;
    }
    let reason = pending
        .auth_dead_reason
        .clone()
        .unwrap_or_else(|| CompactString::const_new("auth_dead"));
    engine.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: node_key.clone(),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(reason)),
                ..Default::default()
            }],
        },
    );
}

fn release_active_lease_with_failure(
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::AcquireResponse)>,
    pending: &PendingAttemptFailure,
    exit_id: Option<String>,
) {
    if let Some((guard, _)) = active_lease.take() {
        let outcome = if pending.error_class == ErrorClass::Timeout {
            ReleaseOutcome::Timeout
        } else {
            ReleaseOutcome::Error
        };
        let _ = guard.release_failure(outcome, pending.to_failure_report(exit_id), None);
    }
}

enum UnifiedAttemptFailureAction {
    RetrySameSlot,
    SwitchToNextNode,
    ReturnImmediate(RenderedClientResponse),
}

fn selection_notes(acquired: &scheduler_proto::AcquireResponse, probe: bool) -> Option<String> {
    let affinity = &acquired.explain.affinity;
    let mut notes: Vec<_> = affinity
        .notes
        .iter()
        .map(|n| serde_json::json!(n))
        .collect();
    if let Some(prior) = &acquired.prior_node_key
        && !prior.is_empty()
        && prior.as_str() != acquired.selected_node.node_key.as_str()
        && !affinity
            .notes
            .iter()
            .any(|n| n.node.as_str() == prior.as_str())
    {
        notes.push(serde_json::json!({"why": "session_moved", "node": prior}));
    }
    for note in &mut notes {
        if let Some(hit) = acquired
            .explain
            .excluded
            .iter()
            .find(|e| note["node"].as_str() == Some(e.node.as_str()))
        {
            note["reason"] = serde_json::json!(hit.reason);
            if !hit.detail.is_empty() {
                let mut remaining = 200usize;
                let detail: String = hit
                    .detail
                    .chars()
                    .take_while(|c| {
                        let Some(rest) = remaining.checked_sub(c.len_utf16()) else {
                            return false;
                        };
                        remaining = rest;
                        true
                    })
                    .collect();
                note["detail"] = Value::String(detail);
            }
        } else if probe && note["why"] == "session_moved" {
            note["reason"] = Value::from("ephemeral_probe");
        }
    }
    (!notes.is_empty()).then(|| Value::Array(notes).to_string())
}

#[derive(Clone, Debug, Default)]
struct AttemptDiagnostics {
    cc_echo_headers: CcEchoHeaders,
    selection_reason: String,
    selection_notes_json: Option<String>,
    hop_request_id: Option<String>,
    run_id: Option<String>,
    turn_id: Option<String>,
    attempt_id: Option<i64>,
    request_id: Option<String>,
    fallback_id: Option<String>,
    upstream_type: Option<String>,
    error_details: serde_json::Map<String, Value>,
}

fn correlation_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.encode_utf16().count() > 128
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
        || ["sk-ant-", "sk-kin-", "sk-vm-", "AIza", "eyJ"]
            .iter()
            .any(|prefix| {
                id.get(..prefix.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            })
    {
        return None;
    }
    Some(id.to_owned())
}

impl AttemptDiagnostics {
    fn row(&self) -> RequestAttemptRow {
        RequestAttemptRow {
            selection_reason: Some(if self.selection_reason.is_empty() {
                "rust-scheduler".to_owned()
            } else {
                self.selection_reason.clone()
            }),
            selection_notes_json: self.selection_notes_json.clone(),
            hop_request_id: self.hop_request_id.clone(),
            provider_run_id: self.run_id.clone(),
            provider_turn_id: self.turn_id.clone(),
            provider_attempt_id: self.attempt_id,
            provider_request_id: self.request_id.clone().or_else(|| self.fallback_id.clone()),
            ..Default::default()
        }
    }

    fn observe_provider(&mut self, provider: &Value) {
        let id = |key: &str| {
            provider
                .get(key)
                .and_then(Value::as_str)
                .and_then(correlation_id)
        };
        let number = |key: &str| {
            provider
                .get(key)
                .and_then(Value::as_i64)
                .filter(|n| (0..=9_007_199_254_740_991).contains(n))
        };
        if let Some(run) = id("run_id") {
            self.run_id = Some(run);
        }
        if let Some(turn) = id("turn_id").or_else(|| number("turn_id").map(|n| n.to_string())) {
            self.turn_id = Some(turn);
        }
        if let Some(attempt) = number("attempt_id") {
            self.attempt_id = Some(attempt);
        }
        if let Some(request) = id("request_id") {
            self.request_id = Some(request);
        }
    }

    fn observe_headers(&mut self, headers: &HeaderMap) {
        self.fallback_id = headers
            .get("request-id")
            .and_then(|v| v.to_str().ok())
            .and_then(correlation_id);
        if let Some(raw) = headers
            .get("x-kin-provider-result")
            .filter(|v| v.len() <= 16 * 1024)
            && let Ok(provider) = serde_json::from_slice::<Value>(raw.as_bytes())
        {
            self.observe_provider(&provider);
        }
    }

    fn observe_body(&mut self, body: &Value) {
        if let Some(error) = body.get("error") {
            self.upstream_type = error
                .get("type")
                .and_then(Value::as_str)
                .and_then(correlation_id);
            if let Some(code) = error
                .get("upstream_code")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .and_then(correlation_id)
            {
                self.error_details
                    .insert("upstream_code".into(), Value::String(code));
            }
            if let Some(details) = error.get("details").and_then(Value::as_object) {
                for &key in PARTIAL_CONTINUATION_DETAIL_KEYS.iter().chain(&[
                    "reason",
                    "retryable",
                    "source",
                    "root_cause",
                    "sub_category",
                ]) {
                    if let Some(v) = details.get(key) {
                        match v {
                            Value::Number(_) | Value::Bool(_) => {
                                self.error_details.insert(key.to_owned(), v.clone());
                            }
                            Value::String(s) if s.len() <= 256 => {
                                self.error_details.insert(key.to_owned(), v.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(provider) = body
            .get("provider_result")
            .or_else(|| body.get("providerResult"))
            .or_else(|| body.get("_kin_provider_result"))
        {
            self.observe_provider(provider);
        }
        if let Some(id) = [body.pointer("/error/request_id"), body.get("request_id")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(correlation_id)
        {
            self.fallback_id = Some(id);
        }
    }

    fn failure_details(&self, status: u16, code: &str, ty: Option<&str>) -> String {
        let mut details = self.error_details.clone();
        details.insert("upstream_status".into(), Value::from(status));
        if let Some(ty) = ty {
            details.insert("upstream_type".into(), Value::from(ty));
        }
        if status == 410
            || (status == 409
                && matches!(
                    ty,
                    Some(
                        "partial_provider_output_nonretryable"
                            | "refused_continuation_conflict"
                            | "tool_continuation_account_changed"
                    )
                ))
        {
            details.insert("retryable".into(), Value::Bool(false));
        }
        if status == 429 || status == 529 {
            details.remove("retryable");
        }
        if status == 503 {
            let category = ["sub_category", "upstream_code", "reason"]
                .iter()
                .filter_map(|k| details.get(*k).and_then(Value::as_str))
                .chain(ty)
                .chain([code])
                .find(|v| {
                    !matches!(
                        *v,
                        "upstream_503" | "overloaded_error" | "api_error" | "service_unavailable"
                    )
                })
                .unwrap_or("service_unavailable")
                .to_owned();
            let source = match category.as_str() {
                "runtime_queue_full" | "runtime_queue_timeout" => Some("local_kernel_queue"),
                "slot_busy" | "worker_process_exit" => Some("local_slot_worker"),
                "scheduler_unavailable" => Some("local_scheduler"),
                "kernel_unavailable"
                | "wrap_connection_error"
                | "slot_oauth_unavailable"
                | "cluster_slot_reconnecting" => Some("local_slot_transport"),
                _ => None,
            };
            if let Some(source) = source {
                details.entry("source").or_insert(Value::from(source));
            }
            details.insert("sub_category".into(), Value::String(category));
        }
        Value::Object(details).to_string()
    }

    fn observe_frame(&mut self, name: Option<&str>, data: &str) {
        if matches!(
            name,
            Some("kin_provider_result" | "error" | "response_headers")
        ) && let Ok(body) = serde_json::from_str::<Value>(data)
        {
            if name == Some("kin_provider_result") {
                self.observe_provider(&body);
            }
            if let Some(headers) = body.get("headers") {
                if name == Some("response_headers")
                    && let Some(map) = headers.as_object()
                {
                    for key in map.keys() {
                        self.cc_echo_headers.observe(key);
                    }
                }
                if let Some(id) = headers
                    .get("request-id")
                    .and_then(Value::as_str)
                    .and_then(correlation_id)
                {
                    self.fallback_id = Some(id);
                }
                if let Some(raw) = headers.get("x-kin-provider-result").and_then(Value::as_str)
                    && let Ok(provider) = serde_json::from_str::<Value>(raw)
                {
                    self.observe_provider(&provider);
                }
            }
            self.observe_body(&body);
        }
    }
}

// Raw passthrough owns its decoder. Bound the diagnostic copy and resume at the
// next frame separator even if a content block spans many transport chunks.
#[derive(Default)]
struct RawAttemptTelemetry {
    frame: Vec<u8>,
    oversized: bool,
    line_has_data: bool,
}

impl RawAttemptTelemetry {
    fn observe(&mut self, chunk: &[u8], diagnostics: &mut AttemptDiagnostics) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.oversized |= self.frame.len() + part.len() > 16 * 1024;
            if !self.oversized {
                self.frame.extend_from_slice(part);
            }
            self.line_has_data |= !matches!(part, b"\n" | b"\r" | b"\r\n");
            if !part.ends_with(b"\n") || std::mem::take(&mut self.line_has_data) {
                continue;
            }
            if !self.oversized
                && self.frame.starts_with(b"event:")
                && let Some((name, data)) = parse_sse_frame_event(&self.frame)
            {
                diagnostics.observe_frame(name.as_deref(), &data);
            }
            self.frame.clear();
            self.oversized = false;
        }
    }
}

struct UnifiedAttemptLogCtx<'a> {
    log_sink: &'a Arc<dyn LogSink>,
    log_enabled: bool,
    request_id: &'a str,
    vm_id: &'a str,
    account_id: &'a str,
    model: &'a str,
    diagnostics: AttemptDiagnostics,
    hop_started_ms: u64,
    now_ms: u64,
    queue_wait_ms: Option<i64>,
    scheduling_ms: Option<i64>,
    upstream_status: Option<i32>,
    upstream_type: Option<String>,
    error_scope: &'static str,
    overload: Option<CodexOverload>,
    upstream_body: Option<String>,
}

fn emit_unified_pre_commit_attempt(
    ctx: &UnifiedAttemptLogCtx<'_>,
    attempt_no: i32,
    hop_ms: u64,
    pending: &PendingAttemptFailure,
    action: &UnifiedAttemptFailureAction,
) {
    if !ctx.log_enabled && ctx.overload.is_none() {
        return;
    }
    let (action_str, terminal_state) = match action {
        UnifiedAttemptFailureAction::RetrySameSlot => ("retry_same_slot", "retry"),
        UnifiedAttemptFailureAction::SwitchToNextNode => ("switch", "switch"),
        UnifiedAttemptFailureAction::ReturnImmediate(_) => ("stop", "failed"),
    };
    let status = ctx
        .upstream_status
        .map(|s| s as u16)
        .unwrap_or(pending.canonical.status);
    let ty = ctx
        .diagnostics
        .upstream_type
        .as_deref()
        .or(ctx.upstream_type.as_deref())
        .unwrap_or(pending.canonical.code.as_str());
    let row = RequestAttemptRow {
        request_id: ctx.request_id.to_owned(),
        attempt_no: attempt_no.max(1),
        vm_id: Some(ctx.vm_id.to_owned()),
        account_id: Some(ctx.account_id.to_owned()),
        model: Some(ctx.model.to_owned()),
        started_at: Some(crate::error::format_utc_rfc3339_ms(ctx.hop_started_ms)),
        completed_at: Some(crate::error::format_utc_rfc3339_ms(ctx.now_ms)),
        upstream_status: ctx
            .upstream_status
            .or_else(|| (pending.canonical.status > 0).then_some(pending.canonical.status as i32)),
        error_scope: Some(ctx.error_scope.to_owned()),
        action: Some(action_str.to_owned()),
        downstream_committed: Some(0),
        terminal_state: Some(terminal_state.to_owned()),
        latency_ms: Some(hop_ms as i64),
        queue_wait_ms: ctx.queue_wait_ms,
        scheduling_ms: ctx.scheduling_ms,
        error_code: Some(pending.canonical.code.to_string()),
        upstream_type: Some(ty.to_owned()),
        error_details_json: Some(ctx.diagnostics.failure_details(
            status,
            &pending.canonical.code,
            Some(ty),
        )),
        ..ctx.diagnostics.row()
    };
    codex_overload::enqueue_attempt(
        ctx.log_sink.as_ref(),
        row,
        ctx.log_enabled,
        ctx.overload.as_ref(),
        ctx.upstream_body.as_deref(),
    );
}

#[allow(clippy::too_many_arguments)]
async fn resolve_unified_pre_commit_failure(
    pending: &PendingAttemptFailure,
    is_home_node: bool,
    is_pinned_diagnostic: bool,
    allow_queue: bool,
    panel_diagnostics: bool,
    hop_ms: u64,
    attempt_count: u32,
    total_hops: usize,
    max_attempts: usize,
    distinct_nodes_count: usize,
    effective_node_cap: usize,
    started_at: Instant,
    deadline: Instant,
    eff_cfg: &FailoverConfig,
    home_same_account_retries: &mut usize,
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::AcquireResponse)>,
    exit_id: Option<String>,
    inbound_proto: WireProtocol,
    attempt_log: Option<&UnifiedAttemptLogCtx<'_>>,
) -> UnifiedAttemptFailureAction {
    let action = resolve_unified_pre_commit_failure_inner(
        pending,
        is_home_node,
        is_pinned_diagnostic,
        allow_queue,
        panel_diagnostics,
        hop_ms,
        attempt_count,
        total_hops,
        max_attempts,
        distinct_nodes_count,
        effective_node_cap,
        started_at,
        deadline,
        eff_cfg,
        home_same_account_retries,
        active_lease,
        exit_id,
        inbound_proto,
    )
    .await;
    if let Some(log_ctx) = attempt_log {
        emit_unified_pre_commit_attempt(log_ctx, total_hops as i32, hop_ms, pending, &action);
    }
    action
}

const PRE_COMMIT_SILENT_DEADLINE_CAP_MS: u64 = 55_000;

struct SseCollectionDeadline {
    at: tokio::time::Instant,
    pre_commit_ms: u64,
    idle: Duration,
    silent_cap_applied: bool,
    started: bool,
}

impl SseCollectionDeadline {
    fn progress(&mut self) {
        self.started = true;
        self.at = tokio::time::Instant::now() + self.idle;
    }

    fn observe_sse(&mut self, frames: &[(Option<String>, String)]) {
        let accept_start = self.silent_cap_applied && !self.started;
        if frames.iter().any(|(name, data)| {
            sse_frame_is_substantive_progress(name.as_deref(), data, accept_start)
        }) {
            self.progress();
        }
    }

    fn timeout(&self) -> CanonicalStreamError {
        let message = if self.started {
            format!(
                "upstream non-streaming SSE idle timeout ({}ms) exceeded",
                self.idle.as_millis()
            )
        } else {
            format!(
                "upstream pre-commit deadline ({}ms) exceeded",
                self.pre_commit_ms
            )
        };
        CanonicalStreamError {
            code: CompactString::const_new("upstream_timeout"),
            message,
            status: 504,
            retryable: !self.started,
            is_context_length_exceeded: false,
        }
    }
}

pub fn effective_pre_commit_deadline_ms(configured_ms: u64, panel_diagnostics: bool) -> u64 {
    if !panel_diagnostics && configured_ms >= 60_000 {
        PRE_COMMIT_SILENT_DEADLINE_CAP_MS
    } else {
        configured_ms.max(1)
    }
}

/// Head-room on top of the first-byte budget for scheduling, sanitizing and the kernel grace.
const KEEPALIVE_PRE_COMMIT_MARGIN_MS: u64 = 10_000;

/// Gemini first-byte budget for this request: `routing.gemini.pool.first_byte_timeout_ms`
/// (Google AI Plan header timeout when larger), scaled up for long inputs.
pub fn gemini_first_byte_budget_ms(
    eff_cfg: &FailoverConfig,
    routing_raw: &Value,
    raw_body: &[u8],
) -> u64 {
    let (fb, _) = eff_cfg.resolve_gemini_timeouts_ms(routing_raw);
    let tokens = crate::gemini_timeout_scope::estimate_input_tokens_from_raw(raw_body);
    let fb = crate::gemini_timeout_scope::adaptive_first_byte_timeout_ms(fb, tokens);
    let gap_header =
        gateway_platform::google_interactions::GoogleAiPlanConfig::from_routing_json(routing_raw)
            .header_timeout_ms;
    fb.max(gap_header)
}

/// Pre-commit deadline for a streaming request whose ingress already keeps the client alive
/// before the first byte. The 55s silent cap does not apply (the client is not silent), and for
/// Gemini the first-byte budget is never cut short by `total_retry_deadline_ms`.
pub fn keepalive_pre_commit_deadline_ms(
    eff_cfg: &FailoverConfig,
    routing_raw: &Value,
    is_gemini: bool,
    raw_body: &[u8],
) -> u64 {
    let base = eff_cfg.total_retry_deadline_ms.max(1);
    if !is_gemini {
        return base;
    }
    let budget = gemini_first_byte_budget_ms(eff_cfg, routing_raw, raw_body)
        .saturating_add(crate::gemini_timeout_scope::KERNEL_FIRST_BYTE_GRACE_MS)
        .saturating_add(KEEPALIVE_PRE_COMMIT_MARGIN_MS);
    base.max(budget)
}

/// Pre-first-byte keepalive for a streaming request (Node `createDownstreamKeepalive().armAfter`):
/// the first heartbeat waits `delay` so a short failure still answers with a real HTTP status,
/// then commits `200 text/event-stream` and repeats `frame` every `interval`.
#[derive(Clone, Debug)]
pub struct PreCommitKeepalivePlan {
    pub delay: Duration,
    pub interval: Duration,
    pub frame: Bytes,
}

/// `None` when the client cannot be kept alive before the first byte: non-streaming,
/// count-tokens/compact/WebSocket endpoints, panel diagnostics (keeps its own deadline
/// contract), keepalive disabled (`stream_keepalive_ms = 0`), and Gemini JSON-array streams
/// (no `?alt=sse`), which have no legal heartbeat frame.
pub fn plan_pre_commit_keepalive(
    endpoint_kind: &InboundEndpointKind,
    headers: &HeaderMap,
    raw_body: &[u8],
    routing_raw: &Value,
    panel_diagnostics: bool,
) -> Option<PreCommitKeepalivePlan> {
    if panel_diagnostics
        || endpoint_kind.is_count_tokens()
        || matches!(
            endpoint_kind,
            InboundEndpointKind::OpenAiResponsesCompact | InboundEndpointKind::OpenAiResponsesWs
        )
    {
        return None;
    }
    let facts = extract_inbound_facts(endpoint_kind, raw_body, headers).ok()?;
    if !facts.stream {
        return None;
    }
    let interval_ms = gateway_proto::stream_keepalive_ms(Some(routing_raw), Some(15_000));
    if interval_ms == 0 {
        return None;
    }
    let user_agent = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let frame = gateway_proto::pre_commit_keepalive_frame(
        endpoint_kind.log_protocol(),
        user_agent,
        endpoint_kind.gemini_alt_sse(),
    )?;
    let env_delay = std::env::var("KIN_QUEUE_KEEPALIVE_DELAY").ok();
    let delay_ms =
        gateway_proto::queue_keepalive_delay_ms(Some(routing_raw), env_delay.as_deref(), None);
    Some(PreCommitKeepalivePlan {
        delay: Duration::from_millis(delay_ms),
        interval: Duration::from_millis(interval_ms),
        frame,
    })
}

/// Encodes a terminal error with the inbound protocol's own stream encoder, for a request whose
/// `200 text/event-stream` was already committed by pre-first-byte keepalive.
pub fn encode_pre_commit_stream_error(
    endpoint_kind: &InboundEndpointKind,
    user_agent: &str,
    err: CanonicalStreamError,
) -> Bytes {
    let mut encoder = build_client_stream_encoder(
        endpoint_kind,
        ClientWireOptions {
            user_agent,
            ..ClientWireOptions::default()
        },
    );
    let mut out = BytesMut::new();
    let _ = encoder.encode(FlatStreamEvent::Error(err), &mut out);
    let _ = encoder.finish(&mut out);
    out.freeze()
}

fn is_gemini_model_capacity_exhausted(err_code: &str, err_text: &str) -> bool {
    let lower_code = err_code.to_ascii_lowercase();
    let lower_text = err_text.to_ascii_lowercase();
    lower_code.contains("model_capacity_exhausted")
        || lower_text.contains("model_capacity_exhausted")
        || lower_text.contains("no capacity available for model")
}

fn is_capacity_exhaustion_failure(pending: &PendingAttemptFailure) -> bool {
    matches!(
        pending.error_class,
        ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted | ErrorClass::Overloaded529
    ) || matches!(pending.canonical.status, 429 | 529)
        || matches!(
            pending.canonical.code.as_str(),
            "pool_capacity_exhausted" | "kernel_no_capacity"
        )
}

fn desensitized_capacity_exhausted_response(
    inbound_proto: WireProtocol,
    retry_after_sec: Option<u64>,
    panel_diagnostics: bool,
    fallback_canonical: &CanonicalStreamError,
) -> RenderedClientResponse {
    if panel_diagnostics {
        return write_error_as(inbound_proto, fallback_canonical);
    }
    let retry_sec = retry_after_sec.unwrap_or(5).max(1);
    let canonical = CanonicalStreamError {
        code: CompactString::const_new("pool_capacity_exhausted"),
        message: "All candidate upstream capacity is currently saturated; please retry shortly."
            .to_owned(),
        status: 503,
        retryable: true,
        is_context_length_exceeded: false,
    };
    let mut rendered = write_error_as(inbound_proto, &canonical);
    if let Ok(val) = HeaderValue::from_str(&retry_sec.to_string()) {
        rendered.headers.insert(http::header::RETRY_AFTER, val);
    }
    rendered
}

fn render_pending_terminal_response(
    inbound_proto: WireProtocol,
    pending: &PendingAttemptFailure,
    panel_diagnostics: bool,
    is_pinned_diagnostic: bool,
) -> RenderedClientResponse {
    // Pinned admin diagnostics see the upstream error verbatim (dev `client_canonical_for`).
    if is_pinned_diagnostic {
        return write_error_as(inbound_proto, &pending.canonical);
    }
    // Account-side failures (429 / quota / auth / ban) use the generic pool wording from
    // `client_canonical` (dev #92204cfb2, kept in step with `errors.mjs`). Only what that mapping
    // leaves verbatim and is still capacity exhaustion (529 overload, an upstream
    // `pool_capacity_exhausted`) gets the #3755 desensitized 503 + Retry-After.
    let client = pending.client_canonical();
    let keeps_gateway_wording = is_explicit_policy_refusal(&pending.canonical)
        || matches!(
            pending.canonical.code.as_str(),
            "google_ai_plan_rate_limit" | "google_ai_plan_daily_limit"
        );
    if matches!(client, std::borrow::Cow::Borrowed(_))
        && !keeps_gateway_wording
        && is_capacity_exhaustion_failure(pending)
    {
        return desensitized_capacity_exhausted_response(
            inbound_proto,
            pending.retry_after_sec,
            panel_diagnostics,
            &pending.canonical,
        );
    }
    let pool_rate_limited = client.code.as_str() == "pool_rate_limited";
    let mut rendered = write_error_as(inbound_proto, &client);
    // #3755: exhausted 429 / quota answers carry Retry-After so clients back off instead of
    // hammering a cooling pool.
    if pool_rate_limited && !rendered.headers.contains_key(http::header::RETRY_AFTER) {
        let retry_sec = pending.retry_after_sec.unwrap_or(5).max(1);
        if let Ok(val) = HeaderValue::from_str(&retry_sec.to_string()) {
            rendered.headers.insert(http::header::RETRY_AFTER, val);
        }
    }
    rendered
}

#[derive(Clone, Debug)]
struct LastAttemptLogSnapshot {
    upstream_error_message: Option<String>,
    upstream_model: String,
    attempt_has_tools: bool,
    logged_vm_id: String,
    account_id: String,
    logged_usage_account_id: String,
    via_str: &'static str,
    upstream_type: Option<String>,
    upstream_status: Option<i32>,
    attempt_count: i32,
    outbound_session_id: Option<String>,
    scheduler_session_id: Option<String>,
    inbound_device_id: Option<String>,
    reasoning_effort: Option<String>,
    outbound_capture: Option<DebugOutboundCapture>,
    error_details: Option<String>,
    refusal: bool,
}

fn pending_from_pre_commit_sse_error(
    sse_err: PreCommitSseError,
    quota_headers: Option<QuotaHeaders>,
) -> PendingAttemptFailure {
    let status = if sse_err.status > 0 {
        sse_err.status
    } else {
        match sse_err.error_class {
            ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted => 429,
            ErrorClass::Overloaded529 => 529,
            ErrorClass::AuthError | ErrorClass::PermanentBan => 401,
            _ => 502,
        }
    };
    let retryable = matches!(
        sse_err.error_class,
        ErrorClass::RateLimit429
            | ErrorClass::QuotaExhausted
            | ErrorClass::Overloaded529
            | ErrorClass::KernelBusy
            | ErrorClass::Server5xx
            | ErrorClass::Timeout
            | ErrorClass::Transport
            | ErrorClass::AuthError
            | ErrorClass::PermanentBan
    );
    // Same account-side bookkeeping as `PendingAttemptFailure::from_canonical`, keyed on the
    // class the SSE processor already assigned.
    let combined = format!("{} {}", sse_err.error_type, sse_err.message).to_ascii_lowercase();
    let wording_only_ban = sse_err.error_class == ErrorClass::PermanentBan
        && !crate::quota_headers::is_openai_unauthorized_detail(&sse_err.message)
        && crate::quota_headers::is_wording_only_ban_text(&combined);
    let upstream_reason = crate::quota_headers::extract_structured_upstream_reason(&combined);
    let auth_dead = matches!(
        sse_err.error_class,
        ErrorClass::AuthError | ErrorClass::PermanentBan
    ) && !wording_only_ban;
    let auth_dead_reason = auth_dead.then(|| {
        if sse_err.error_class == ErrorClass::PermanentBan {
            CompactString::const_new("permanent_ban")
        } else {
            CompactString::const_new("auth_dead")
        }
    });
    let cooldown_scope = fable_cooldown_scope(sse_err.error_type.as_str());
    PendingAttemptFailure {
        canonical: CanonicalStreamError {
            code: if sse_err.error_type.is_empty() {
                CompactString::const_new("upstream_stream_error")
            } else {
                sse_err.error_type
            },
            message: if sse_err.message.is_empty() {
                "Upstream returned pre-commit SSE error".to_owned()
            } else {
                sse_err.message
            },
            status,
            retryable,
            is_context_length_exceeded: false,
        },
        error_class: sse_err.error_class,
        scheduler_signature: None,
        retry_after_sec: None,
        quota_headers,
        cooldown_scope,
        retry_same_account: matches!(
            sse_err.error_class,
            ErrorClass::Overloaded529 | ErrorClass::Server5xx | ErrorClass::Timeout
        ),
        wording_only_ban,
        upstream_reason,
        action_url: None,
        html_or_edge_403: false,
        quota_exhausted_confirmed: None,
        auth_dead,
        auth_dead_reason,
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_unified_pre_commit_failure_inner(
    pending: &PendingAttemptFailure,
    is_home_node: bool,
    is_pinned_diagnostic: bool,
    allow_queue: bool,
    panel_diagnostics: bool,
    hop_ms: u64,
    attempt_count: u32,
    total_hops: usize,
    max_attempts: usize,
    distinct_nodes_count: usize,
    effective_node_cap: usize,
    started_at: Instant,
    deadline: Instant,
    eff_cfg: &FailoverConfig,
    home_same_account_retries: &mut usize,
    active_lease: &mut Option<(LeaseGuard, scheduler_proto::AcquireResponse)>,
    exit_id: Option<String>,
    inbound_proto: WireProtocol,
) -> UnifiedAttemptFailureAction {
    let now = Instant::now();
    // Break `keep_session_home` lock immediately on account-side failures (429 / QuotaExhausted /
    // AuthError / PermanentBan) and `model_not_found`, while retaining home wait/retry on
    // `KernelBusy` (529) and transient `5xx`. A Codex account-level "model not supported" 400
    // breaks it too: the home node cannot serve this model, so the retry must leave it.
    let break_home_lock = is_account_side_failure_class(pending.error_class)
        || pending.canonical.code.as_str() == "model_not_found"
        || pending.scheduler_signature
            == Some(scheduler_core::health::ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
    if is_home_node && !break_home_lock {
        if !pending.canonical.retryable {
            release_active_lease_with_failure(active_lease, pending, exit_id);
            // Rendered like any other last failure: a capacity exhaustion the upstream marked
            // `x-should-failover: false` must not leak the kernel's own wording.
            return UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
                inbound_proto,
                pending,
                panel_diagnostics,
                is_pinned_diagnostic,
            ));
        }
        if is_zero_execution_slot_busy(pending.error_class, Some(pending.canonical.code.as_str())) {
            let max_wait = eff_cfg.home_slot_busy_max_wait_ms;
            let waited_out = max_wait > 0 && started_at.elapsed().as_millis() as u64 >= max_wait;
            if allow_queue && !waited_out && now < deadline {
                let mut sleep_ms = eff_cfg
                    .home_slot_busy_retry_ms
                    .min(deadline.saturating_duration_since(now).as_millis() as u64);
                if max_wait > 0 {
                    let left_wait =
                        max_wait.saturating_sub(started_at.elapsed().as_millis() as u64);
                    sleep_ms = sleep_ms.min(left_wait);
                }
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                // The wait may have used up the whole budget (the default
                // `home_slot_busy_max_wait_ms` is 0: wait until the deadline). Dispatching again
                // with under a millisecond left could only time out, which would charge the home
                // node a timeout failure for a slot that is merely busy.
                if deadline.saturating_duration_since(Instant::now()) >= Duration::from_millis(1) {
                    return UnifiedAttemptFailureAction::RetrySameSlot;
                }
            }
            release_active_lease_with_failure(active_lease, pending, exit_id);
            let (status, headers, body) = build_session_home_slot_busy_payload(attempt_count);
            return UnifiedAttemptFailureAction::ReturnImmediate(RenderedClientResponse {
                status,
                headers,
                body,
            });
        }
        let can_same_account = pending.retry_same_account
            && *home_same_account_retries < eff_cfg.max_same_account_retries
            && hop_ms <= eff_cfg.same_account_retry_max_hop_ms
            && total_hops < max_attempts
            && now < deadline;
        if can_same_account {
            *home_same_account_retries += 1;
            let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            );
            if sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
            return UnifiedAttemptFailureAction::RetrySameSlot;
        }
        release_active_lease_with_failure(active_lease, pending, exit_id);
        return UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
            inbound_proto,
            pending,
            panel_diagnostics,
            is_pinned_diagnostic,
        ));
    }

    if pending.canonical.retryable && distinct_nodes_count < effective_node_cap && now < deadline {
        return UnifiedAttemptFailureAction::SwitchToNextNode;
    }

    release_active_lease_with_failure(active_lease, pending, exit_id);
    UnifiedAttemptFailureAction::ReturnImmediate(render_pending_terminal_response(
        inbound_proto,
        pending,
        panel_diagnostics,
        is_pinned_diagnostic,
    ))
}

pub fn build_redactor_from_routing(routing: &Value) -> (bool, NativeRedactor) {
    let Some(red_obj) = routing.get("redaction").and_then(Value::as_object) else {
        return (false, NativeRedactor::default_configured());
    };
    let enabled = red_obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return (false, NativeRedactor::default_configured());
    }
    // Allow explicit fail-closed negative testing via `routing.redaction.unconfigured = true`.
    if red_obj
        .get("unconfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return (true, NativeRedactor::unconfigured());
    }
    match serde_json::from_value::<RedactorConfig>(Value::Object(red_obj.clone())) {
        Ok(cfg) => (true, NativeRedactor::new(cfg)),
        Err(_) => (true, NativeRedactor::unconfigured()),
    }
}

pub fn build_gemini_waf_config_from_routing(routing: &Value) -> GeminiWafConfig {
    GeminiWafConfig::from_routing_json(routing)
}

fn is_invalid_encrypted_content_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("invalid_encrypted_content")
        || (lower.contains("encrypted") && lower.contains("could not be verified"))
}

fn is_unsatisfiable_schema_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("unsatisfiable schema")
        || lower.contains("invalid_function_parameters")
        || lower.contains("invalid schema for function")
}

const DEFAULT_CODEX_MODEL_MAPPING_ALIAS: &str = "codex-auto-review";
const DEFAULT_CODEX_MODEL_MAPPING_TARGET: &str = "gpt-6-luna";
const DEFAULT_CODEX_MODEL_MAPPING_FALLBACK: &str = "gpt-6.1-sol";

fn is_known_gpt_catalog_model(bare_lower: &str) -> bool {
    matches!(
        bare_lower,
        "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.1-sol"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.4"
            | "gpt-5.4-mini"
            | "gpt-5.3-codex"
            | "gpt-5.3-codex-spark"
            | "gpt-5.2"
            | "gpt-5.2-codex"
            | "gpt-5.1"
            | "gpt-5.1-codex"
            | "gpt-5.1-codex-max"
            | "gpt-5.1-codex-mini"
            | "gpt-5"
            | "gpt-5-codex"
            | "gpt-5-codex-mini"
            | "gpt-5-mini"
            | "gpt-5-nano"
    )
}

fn is_valid_codex_mapping_target(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = bare.to_ascii_lowercase();
    let base = lower.strip_suffix("-fast").unwrap_or(&lower);
    !base.is_empty()
        && (base.starts_with("gpt-")
            || base.starts_with("chatgpt-")
            || base.starts_with("codex")
            || base.starts_with("o1")
            || base.starts_with("o3")
            || base.starts_with("o4"))
}

fn rewrite_model_preserving_prefix(original: &str, target: &str) -> String {
    let trimmed = original.trim();
    let mut parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 || target.contains('/') {
        return target.to_owned();
    }
    if let Some(last) = parts.last_mut() {
        *last = target;
    }
    parts.join("/")
}

/// Resolves inbound `routing.codex.model_mappings` (aligned with `codex-model-mapping.mjs:13-175`).
///
/// Returns:
/// - `Ok(Some(upstream_model))` when `requested_model` matches a configured/default alias
///   (preserving any leading provider prefix while keeping `facts.requested_model` untouched for
///   client echo semantics).
/// - `Ok(None)` when no alias applies (or when the bare id is an actual GPT catalog model).
/// - `Err(CanonicalStreamError)` with HTTP 400 `codex_model_mapping_invalid` when a matched
///   override points to a non-GPT target.
pub(crate) fn resolve_codex_inbound_model_mapping(
    requested_model: &str,
    routing_raw: &Value,
) -> Result<Option<String>, CanonicalStreamError> {
    let trimmed = requested_model.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let bare_lower = bare.to_ascii_lowercase();
    if is_known_gpt_catalog_model(&bare_lower) {
        return Ok(None);
    }

    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    let mut normalized: BTreeMap<String, String> = BTreeMap::new();
    normalized.insert(
        DEFAULT_CODEX_MODEL_MAPPING_ALIAS.to_owned(),
        DEFAULT_CODEX_MODEL_MAPPING_TARGET.to_owned(),
    );
    if let Some(raw_map) = root
        .get("codex")
        .and_then(|c| c.get("model_mappings"))
        .and_then(Value::as_object)
    {
        for (raw_key, raw_val) in raw_map {
            let alias = raw_key.trim();
            if alias.is_empty() {
                continue;
            }
            let alias_lower = alias.to_ascii_lowercase();
            let cleared =
                raw_val.is_null() || raw_val.as_str().is_some_and(|s| s.trim().is_empty());
            if cleared {
                if alias_lower == DEFAULT_CODEX_MODEL_MAPPING_ALIAS {
                    normalized.insert(alias_lower, DEFAULT_CODEX_MODEL_MAPPING_FALLBACK.to_owned());
                } else {
                    normalized.remove(&alias_lower);
                }
            } else if let Some(target) = raw_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                normalized.insert(alias_lower, target.to_owned());
            }
        }
    }

    let Some(target) = normalized.get(&bare_lower) else {
        return Ok(None);
    };
    if !is_valid_codex_mapping_target(target) {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("codex_model_mapping_invalid"),
            message: format!(
                "model mapping target '{target}' must be an enabled GPT chat model id"
            ),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }
    Ok(Some(rewrite_model_preserving_prefix(trimmed, target)))
}

/// Computes per-hop [`CodexKernelOptions`] policy fields from live `routing` config, aligned with
/// `codexKernelRequestOptions` (`codex-kernel-supervisor.mjs:339-360`, `handle-codex.mjs:1532-1536`).
pub(crate) fn codex_kernel_options_from_routing(routing_raw: &Value) -> CodexKernelOptions {
    let root = routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw);
    let codex = root.get("codex");
    let ws_off = root
        .get("websocket")
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let codex_ws_off = codex
        .and_then(|c| c.get("websocket"))
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false);
    let explicit_http = codex
        .and_then(|c| c.get("upstream_transport"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("http"));
    let upstream_transport = if ws_off || codex_ws_off || explicit_http {
        "http".to_owned()
    } else {
        "prefer_websocket".to_owned()
    };
    let user_agent = codex
        .and_then(|c| c.get("user_agent"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_owned();
    let client_features = codex
        .and_then(|c| c.get("client_features"))
        .and_then(|f| f.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let analytics = codex
        .and_then(|c| c.get("analytics"))
        .and_then(|a| a.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    CodexKernelOptions {
        upstream_transport: Some(upstream_transport),
        user_agent: Some(user_agent),
        client_features: Some(client_features),
        analytics: Some(analytics),
        ..Default::default()
    }
}

fn render_wire_error_response(proto: WireProtocol, err: &WireError) -> RenderedClientResponse {
    let canonical = CanonicalStreamError {
        code: CompactString::const_new("invalid_request"),
        message: err.to_string(),
        status: 400,
        retryable: false,
        is_context_length_exceeded: is_context_length_exceeded_message(&err.to_string()),
    };
    write_error_as(proto, &canonical)
}

fn flatten_headers_lowercase(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut flat = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            flat.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    flat
}

#[derive(Default)]
struct GenericStreamMaskState {
    mask_cfg: Option<PersonaResponseMaskConfig>,
    hide_cfg: Option<PersonaHideConfig>,
    text_maskers: BTreeMap<u32, PersonaTextStreamMasker>,
    text_phases: BTreeMap<u32, CompactString>,
    thinking_maskers: BTreeMap<u32, PersonaTextStreamMasker>,
    raw_usage: FlatUsage,
    client_usage_hide_applied: bool,
}

impl GenericStreamMaskState {
    fn new(
        mask_cfg: Option<PersonaResponseMaskConfig>,
        hide_cfg: Option<PersonaHideConfig>,
    ) -> Self {
        Self {
            mask_cfg,
            hide_cfg: hide_cfg.filter(PersonaHideConfig::is_active),
            ..Self::default()
        }
    }

    fn flush_thinking_index(&mut self, idx: u32, out: &mut Vec<FlatStreamEvent>) {
        if let Some(mut m) = self.thinking_maskers.remove(&idx) {
            let tail = m.flush();
            if !tail.is_empty() {
                out.push(FlatStreamEvent::ThinkingDelta {
                    index: idx,
                    text: tail,
                });
            }
        }
    }

    fn flush_text_index(&mut self, idx: u32, out: &mut Vec<FlatStreamEvent>) {
        if let Some(mut m) = self.text_maskers.remove(&idx) {
            let tail = m.flush();
            let phase = self.text_phases.remove(&idx);
            if !tail.is_empty() {
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: tail,
                    phase,
                });
            }
        }
    }

    fn flush_open_maskers(&mut self, out: &mut Vec<FlatStreamEvent>) {
        let thinking_indices: Vec<u32> = self.thinking_maskers.keys().copied().collect();
        for idx in thinking_indices {
            self.flush_thinking_index(idx, out);
        }
        let text_indices: Vec<u32> = self.text_maskers.keys().copied().collect();
        for idx in text_indices {
            self.flush_text_index(idx, out);
        }
    }

    fn process_event(&mut self, event: FlatStreamEvent, out: &mut Vec<FlatStreamEvent>) {
        match event {
            FlatStreamEvent::Usage(ev_u) => {
                self.raw_usage.merge_from(&ev_u);
                if let Some(ref hide) = self.hide_cfg {
                    let mut client_u = ev_u;
                    let has_in_or_cache = client_u.input_tokens.is_some()
                        || client_u.cache_read_input_tokens.is_some()
                        || client_u.cache_creation_input_tokens.is_some();
                    if has_in_or_cache {
                        if !self.client_usage_hide_applied {
                            apply_persona_hide_to_flat_usage(&mut client_u, hide);
                            self.client_usage_hide_applied = true;
                        } else {
                            let mut deducted = self.raw_usage;
                            apply_persona_hide_to_flat_usage(&mut deducted, hide);
                            if client_u.input_tokens.is_some() {
                                client_u.input_tokens = deducted.input_tokens;
                            }
                            if client_u.cache_read_input_tokens.is_some() {
                                client_u.cache_read_input_tokens = deducted.cache_read_input_tokens;
                            }
                            if client_u.cache_creation_input_tokens.is_some() {
                                client_u.cache_creation_input_tokens =
                                    deducted.cache_creation_input_tokens;
                            }
                            if client_u.cache_creation_5m_tokens.is_some() {
                                client_u.cache_creation_5m_tokens =
                                    deducted.cache_creation_5m_tokens;
                            }
                            if client_u.cache_creation_1h_tokens.is_some() {
                                client_u.cache_creation_1h_tokens =
                                    deducted.cache_creation_1h_tokens;
                            }
                        }
                    }
                    out.push(FlatStreamEvent::Usage(client_u));
                } else {
                    out.push(FlatStreamEvent::Usage(ev_u));
                }
            }
            FlatStreamEvent::TextDelta { index, text, phase } => {
                if let Some(ref p) = phase {
                    if !p.trim().is_empty() {
                        self.text_phases.entry(index).or_insert_with(|| p.clone());
                    }
                }
                let effective_phase = phase.or_else(|| self.text_phases.get(&index).cloned());
                if let Some(ref cfg) = self.mask_cfg {
                    if text.is_empty() {
                        if effective_phase.is_some() {
                            out.push(FlatStreamEvent::TextDelta {
                                index,
                                text,
                                phase: effective_phase,
                            });
                        }
                    } else {
                        let m = self
                            .text_maskers
                            .entry(index)
                            .or_insert_with(|| PersonaTextStreamMasker::new(cfg.clone()));
                        let next = m.push(&text);
                        if !next.is_empty() {
                            out.push(FlatStreamEvent::TextDelta {
                                index,
                                text: next,
                                phase: effective_phase,
                            });
                        }
                    }
                } else {
                    out.push(FlatStreamEvent::TextDelta {
                        index,
                        text,
                        phase: effective_phase,
                    });
                }
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                if let Some(ref cfg) = self.mask_cfg {
                    let m = self
                        .thinking_maskers
                        .entry(index)
                        .or_insert_with(|| PersonaTextStreamMasker::new(cfg.clone()));
                    let next = m.push(&text);
                    if !next.is_empty() {
                        out.push(FlatStreamEvent::ThinkingDelta { index, text: next });
                    }
                } else {
                    out.push(FlatStreamEvent::ThinkingDelta { index, text });
                }
            }
            FlatStreamEvent::ThinkingSignature { index, signature } => {
                self.flush_thinking_index(index, out);
                out.push(FlatStreamEvent::ThinkingSignature { index, signature });
            }
            FlatStreamEvent::SealedThinking { index, sealed } => {
                self.flush_thinking_index(index, out);
                out.push(FlatStreamEvent::SealedThinking { index, sealed });
            }
            FlatStreamEvent::TextSignature { index, signature } => {
                self.flush_text_index(index, out);
                out.push(FlatStreamEvent::TextSignature { index, signature });
            }
            other @ (FlatStreamEvent::ToolCallStart { .. }
            | FlatStreamEvent::SearchResult { .. }
            | FlatStreamEvent::MediaOutput { .. }
            | FlatStreamEvent::Stop { .. }
            | FlatStreamEvent::Error(_)) => {
                self.flush_open_maskers(out);
                out.push(other);
            }
            other => {
                out.push(other);
            }
        }
    }

    fn into_billed_usage(self) -> FlatUsage {
        let mut usage = self.raw_usage;
        if let Some(ref hide) = self.hide_cfg {
            apply_persona_hide_to_flat_usage(&mut usage, hide);
        }
        usage
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Events update the active stream's encoding, restoration, masking, limiter, and observation state"
)]
fn encode_stream_events(
    raw_events: Vec<FlatStreamEvent>,
    restorer: &mut SseRedactionRestorer,
    limiter: &mut Option<ClientOutputLimiter>,
    encoder: &mut dyn ClientStreamEncoder,
    usage: &mut FlatUsage,
    collector: &mut Option<FlatResultCollector>,
    saw_error_event: &mut bool,
    saw_refusal: &mut bool,
    observed_stop_reason: &mut Option<String>,
    id_map: &AttemptIdMap,
    mask_state: &mut GenericStreamMaskState,
) -> BytesMut {
    let mut out_bytes = BytesMut::new();
    let mut emit_one = |event: FlatStreamEvent| {
        if let FlatStreamEvent::Usage(ref event_usage) = event {
            usage.merge_from(event_usage);
        }
        if matches!(event, FlatStreamEvent::Error(_)) {
            *saw_error_event = true;
        }
        if let FlatStreamEvent::Stop { ref reason, .. } = event {
            if *reason == FlatStopReason::Refusal {
                *saw_refusal = true;
            }
            if let Some(sr) = flat_stop_reason_to_log(reason) {
                *observed_stop_reason = Some(sr);
            }
        }
        if let Some(collector) = collector.as_mut() {
            collector.push(event.clone());
        }
        let _ = encoder.encode(event, &mut out_bytes);
    };

    for mut event in raw_events {
        if limiter
            .as_ref()
            .is_some_and(ClientOutputLimiter::is_triggered)
        {
            break;
        }
        let mut pre_flushed = Vec::new();
        restorer.restore_stream_event(&mut event, id_map, &mut pre_flushed);
        let mut masked = Vec::new();
        for flushed in pre_flushed {
            mask_state.process_event(flushed, &mut masked);
        }
        mask_state.process_event(event, &mut masked);
        if let Some(lim) = limiter.as_mut() {
            let mut filtered = Vec::new();
            for ev in masked {
                lim.push_event(ev, &mut filtered);
            }
            for ev in filtered {
                emit_one(ev);
            }
            if lim.is_triggered() {
                break;
            }
        } else {
            for ev in masked {
                emit_one(ev);
            }
        }
    }
    out_bytes
}

#[expect(
    clippy::too_many_arguments,
    reason = "EOF output shares the active stream's encoding, restoration, masking, limiter, and collection state"
)]
async fn flush_stream_tail(
    tx: &mpsc::Sender<Bytes>,
    tail_events: Vec<FlatStreamEvent>,
    restorer: &mut SseRedactionRestorer,
    limiter: &mut Option<ClientOutputLimiter>,
    encoder: &mut dyn ClientStreamEncoder,
    usage: &mut FlatUsage,
    collector: &mut Option<FlatResultCollector>,
    saw_error_event: &mut bool,
    saw_refusal: &mut bool,
    observed_stop_reason: &mut Option<String>,
    id_map: &AttemptIdMap,
    truncated: bool,
    mut debug_resp_tap: Option<&mut DebugResponseCapture>,
    mask_state: &mut GenericStreamMaskState,
) -> Result<(), mpsc::error::SendError<Bytes>> {
    if !tail_events.is_empty()
        && !limiter
            .as_ref()
            .is_some_and(ClientOutputLimiter::is_triggered)
    {
        let tail_bytes = encode_stream_events(
            tail_events,
            restorer,
            limiter,
            encoder,
            usage,
            collector,
            saw_error_event,
            saw_refusal,
            observed_stop_reason,
            id_map,
            mask_state,
        );
        if !tail_bytes.is_empty() {
            let frozen = tail_bytes.freeze();
            if let Some(tap) = debug_resp_tap.as_deref_mut() {
                tap.push_bytes(&frozen);
            }
            tx.send(frozen).await?;
        }
    }

    // Defensive flush in case upstream closed cleanly without an explicit `Stop` event.
    if !limiter
        .as_ref()
        .is_some_and(ClientOutputLimiter::is_triggered)
    {
        let mut remaining_events = Vec::new();
        restorer.flush_remaining(id_map, &mut remaining_events);
        let mut final_masked = Vec::new();
        for event in remaining_events {
            mask_state.process_event(event, &mut final_masked);
        }
        mask_state.flush_open_maskers(&mut final_masked);
        let final_remaining = if let Some(lim) = limiter.as_mut() {
            let mut filtered = Vec::new();
            for ev in final_masked {
                lim.push_event(ev, &mut filtered);
            }
            lim.flush_eof(&mut filtered);
            filtered
        } else {
            final_masked
        };
        if !final_remaining.is_empty() {
            let mut remaining_bytes = BytesMut::new();
            for event in final_remaining {
                if let FlatStreamEvent::Usage(ref event_usage) = event {
                    usage.merge_from(event_usage);
                }
                if let FlatStreamEvent::Stop { ref reason, .. } = event {
                    if *reason == FlatStopReason::Refusal {
                        *saw_refusal = true;
                    }
                    if let Some(sr) = flat_stop_reason_to_log(reason) {
                        *observed_stop_reason = Some(sr);
                    }
                }
                if let Some(collector) = collector.as_mut() {
                    collector.push(event.clone());
                }
                let _ = encoder.encode(event, &mut remaining_bytes);
            }
            if !remaining_bytes.is_empty() {
                let frozen = remaining_bytes.freeze();
                if let Some(tap) = debug_resp_tap.as_deref_mut() {
                    tap.push_bytes(&frozen);
                }
                tx.send(frozen).await?;
            }
        }
    }

    // #22 Iron Law 6: Never synthesize a terminal frame on truncated or errored streams.
    if !truncated && !*saw_error_event {
        let mut finish_bytes = BytesMut::new();
        if encoder.finish(&mut finish_bytes).is_ok() && !finish_bytes.is_empty() {
            let frozen = finish_bytes.freeze();
            if let Some(tap) = debug_resp_tap {
                tap.push_bytes(&frozen);
            }
            tx.send(frozen).await?;
        }
    }
    Ok(())
}

/// Matches `countTokensEnabled(routing)` in `src/lib/protocol/user-count-tokens.mjs`.
/// Default is `true` (open) unless `routing.compatibility.count_tokens === false`.
pub fn is_count_tokens_enabled(routing_raw: &Value) -> bool {
    proto_is_count_tokens_enabled(routing_raw)
}

pub fn extract_pinned_vm_id(headers: &HeaderMap) -> Option<String> {
    ["x-kin-pin-vm", "x-kin-vm-id", "x-kin-vm", "x-vm2api-pin-vm"]
        .iter()
        .find_map(|hdr| {
            headers
                .get(*hdr)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

fn resolve_pinned_node_key(
    headers: &HeaderMap,
    model_family: ModelFamily,
    fleet_store: &dyn gateway_store::FleetSnapshotStore,
) -> Option<NodeKey> {
    let raw = extract_pinned_vm_id(headers)?;
    if let Some(rest) = raw.strip_prefix("gemini:") {
        let trimmed = rest.trim();
        if !trimmed.is_empty() {
            return Some(CompactString::from(format!("gemini_env:{trimmed}")));
        }
    }
    if raw.contains(':') {
        return Some(CompactString::from(raw));
    }
    if let Some(rec) = fleet_store.get_vm(&raw) {
        if !rec.node_key.is_empty() {
            return Some(rec.node_key.clone());
        }
    }
    if let Some(ep) = fleet_store.get_api_endpoint(&raw) {
        if !ep.node_key.is_empty() {
            return Some(ep.node_key.clone());
        }
    }
    let prefix = match model_family {
        ModelFamily::Openai => "codex_vm",
        ModelFamily::Gemini => "gemini_env",
        ModelFamily::Claude | ModelFamily::Other => "claude_vm",
    };
    Some(CompactString::from(format!("{prefix}:{raw}")))
}

fn resolve_risk_session_id(
    headers: &HeaderMap,
    pre_session: Option<&CompactString>,
    facts_session: Option<&str>,
) -> Option<CompactString> {
    if let Some(s) = pre_session.filter(|s| !s.trim().is_empty()) {
        return Some(s.clone());
    }
    if let Some(s) = facts_session.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(CompactString::from(s));
    }
    [
        "x-claude-code-session-id",
        "x-session-id",
        "x-conversation-id",
        "x-opencode-session",
        "x-opencode-session-id",
        "session-id",
        "session_id",
        "thread-id",
    ]
    .iter()
    .find_map(|hdr| {
        headers
            .get(*hdr)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
    })
}

pub fn is_panel_diagnostics_request(api_key: &ApiKeyAuthRecord, headers: &HeaderMap) -> bool {
    let is_master = api_key.role.eq_ignore_ascii_case("master") || api_key.id == "__master__";
    if !is_master {
        return false;
    }
    extract_pinned_vm_id(headers).is_some()
}

fn with_no_retry_header(mut rendered: RenderedClientResponse) -> RenderedClientResponse {
    rendered.headers.insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    rendered
}

const CONTINUATION_GONE_REASONS: &[&str] = &[
    "waiting_expired",
    "handoff_expired",
    "receipt_expired",
    "cancelled",
];

const PARTIAL_CONTINUATION_DETAIL_KEYS: &[&str] = &[
    "prior_reason",
    "interrupted_at",
    "retry_after_sec",
    "recovery_attempts",
    "max_recoveries",
    "recovery_exhausted",
];

/// Mirror Node's `terminalRelayDetails` (`src/lib/core/errors.mjs`) + `respond.mjs`
/// `x-should-retry: false` & `Retry-After` forwarding on terminal upstream errors
/// (CRAG 409 `partial_provider_output_nonretryable` / `refused_continuation_conflict` /
/// `tool_continuation_account_changed`, 410 `continuation_gone`, or explicit
/// `error.details.retryable === false` on non-capacity statuses).
fn apply_terminal_upstream_error_relay(
    mut rendered: RenderedClientResponse,
    up_status: StatusCode,
    up_headers: &HeaderMap,
    err_text: &str,
) -> RenderedClientResponse {
    let status_u16 = up_status.as_u16();
    // Capacity errors (429 / 529) are excluded on purpose: clients are meant to retry them.
    if matches!(status_u16, 429 | 529) {
        return rendered;
    }

    let parsed = serde_json::from_str::<Value>(err_text).ok();
    let up_err = parsed.as_ref().and_then(|v| v.get("error"));
    let up_type = up_err
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let up_details = up_err
        .and_then(|e| e.get("details"))
        .and_then(Value::as_object);

    let is_partial_409 =
        status_u16 == 409 && up_type == Some("partial_provider_output_nonretryable");
    let is_terminal_conflict_409 = status_u16 == 409
        && matches!(
            up_type,
            Some("refused_continuation_conflict" | "tool_continuation_account_changed")
        );
    let is_410 = status_u16 == 410;
    let explicit_non_retryable = up_details
        .and_then(|d| d.get("retryable"))
        .and_then(Value::as_bool)
        == Some(false);

    if !is_partial_409 && !is_terminal_conflict_409 && !is_410 && !explicit_non_retryable {
        return rendered;
    }

    let mut relayed_details = serde_json::Map::new();
    if let Some(ty) = up_type {
        relayed_details.insert("upstream_type".to_owned(), Value::String(ty.to_owned()));
    }
    relayed_details.insert("upstream_status".to_owned(), Value::from(status_u16));
    relayed_details.insert("retryable".to_owned(), Value::Bool(false));

    let mut body_retry_after_sec: Option<u64> = None;
    if is_partial_409 {
        if let Some(src) = up_details {
            for &key in PARTIAL_CONTINUATION_DETAIL_KEYS {
                if let Some(val) = src.get(key) {
                    let allowed = match val {
                        Value::String(_) | Value::Bool(_) => true,
                        Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
                        _ => false,
                    };
                    if allowed {
                        if key == "retry_after_sec" {
                            if let Some(sec) = val.as_u64() {
                                body_retry_after_sec = Some(sec);
                            } else if let Some(f) = val.as_f64() {
                                if f.is_finite() && f > 0.0 {
                                    body_retry_after_sec = Some(f.ceil() as u64);
                                }
                            }
                        }
                        relayed_details.insert(key.to_owned(), val.clone());
                    }
                }
            }
        }
    } else if is_410 {
        if let Some(reason) = up_details
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
        {
            if CONTINUATION_GONE_REASONS.contains(&reason) {
                relayed_details.insert("reason".to_owned(), Value::String(reason.to_owned()));
            }
        }
    }

    rendered = with_no_retry_header(rendered);

    if !rendered.headers.contains_key(http::header::RETRY_AFTER) {
        if let Some(hdr_val) = up_headers
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(hv) = HeaderValue::from_str(hdr_val) {
                rendered.headers.insert(http::header::RETRY_AFTER, hv);
            }
        } else if let Some(sec) = body_retry_after_sec.filter(|&s| s > 0) {
            if let Ok(hv) = HeaderValue::from_str(&sec.to_string()) {
                rendered.headers.insert(http::header::RETRY_AFTER, hv);
            }
        }
    }

    if let Ok(mut body_val) = serde_json::from_slice::<Value>(&rendered.body) {
        if let Some(err_obj) = body_val.get_mut("error").and_then(Value::as_object_mut) {
            if is_partial_409 || is_terminal_conflict_409 {
                if let Some(ty) = up_type {
                    err_obj.insert("type".to_owned(), Value::String(ty.to_owned()));
                }
            }
            err_obj.insert("details".to_owned(), Value::Object(relayed_details));
            if let Ok(bytes) = serde_json::to_vec(&body_val) {
                rendered.body = Bytes::from(bytes);
            }
        }
    }

    rendered
}

/// Extract optional subagent `parent_session_id` from inbound headers or JSON metadata/body
/// so `AcquireRequest.parent_session_id` preserves subagent-to-parent slot affinity and
/// `max_subagents_per_session` accounting in `scheduler-core`.
fn extract_inbound_parent_session_id(
    headers: &HeaderMap,
    inbound_body_json: &Value,
) -> Option<CompactString> {
    for hdr in [
        "x-claude-code-parent-session-id",
        "x-parent-session-id",
        "x-claude-code-root-session-id",
    ] {
        if let Some(val) = headers
            .get(hdr)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(CompactString::from(val));
        }
    }
    let from_body = inbound_body_json
        .get("parent_session_id")
        .or_else(|| {
            inbound_body_json
                .get("metadata")
                .and_then(|m| m.get("parent_session_id"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    from_body.map(CompactString::from)
}

fn normalize_cc_slot_preset(raw: Option<&str>) -> Option<&'static str> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("official") => Some("official"),
        Some("official_full" | "official_303") => Some("official_full"),
        Some("zero" | "0" | "replace" | "zero-inject" | "zero_inject") => Some("zero"),
        Some("custom") => Some("custom"),
        _ => None,
    }
}

/// Resolve whether response masking + injected-token billing deduction is enabled.
///
/// Precedence:
/// 1. Official Claude Code / passthrough exemption (`false`, preserves 1h KV cache)
/// 2. Member override (`scheduler_pool_members.prompt_mask_override`) > pool (`scheduler_pools.prompt_mask_mode`)
///    resolved onto `prompt_policy.prompt_mask_mode`
/// 3. VM slot override (`vms.prompt_mask_override`)
/// 4. Global `/system` `routing.compatibility.usage_passthrough_presets[preset]` (with `"official_303"` fallback for `"official_full"`)
fn resolve_effective_prompt_mask_enabled(
    is_official_cc: bool,
    is_official_aux: bool,
    effective_official_passthrough: bool,
    prompt_policy: &ResolvedPromptPolicy,
    vm_rec: Option<&gateway_store::VmRuntimeRecord>,
    resolved_persona_preset: Option<&str>,
    routing_raw: &Value,
) -> bool {
    if is_official_cc || is_official_aux || effective_official_passthrough {
        return false;
    }
    match prompt_policy.prompt_mask_mode {
        PromptMaskMode::On => return true,
        PromptMaskMode::Off => return false,
        PromptMaskMode::Inherit => {}
    }
    if let Some(vm_override) = vm_rec
        .and_then(|v| v.prompt_mask_override.as_deref())
        .map(str::trim)
    {
        if vm_override.eq_ignore_ascii_case("on") {
            return true;
        }
        if vm_override.eq_ignore_ascii_case("off") {
            return false;
        }
    }
    let preset_key = normalize_cc_slot_preset(resolved_persona_preset)
        .or_else(|| {
            resolved_persona_preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("official_full");
    let Some(presets) = routing_raw
        .get("compatibility")
        .and_then(|c| c.get("usage_passthrough_presets"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    presets
        .get(preset_key)
        .and_then(Value::as_bool)
        .or_else(|| {
            (preset_key == "official_full")
                .then(|| presets.get("official_303").and_then(Value::as_bool))
                .flatten()
        })
        .unwrap_or(false)
}

/// Apply `PersonaHideConfig` deductions in-place on `FlatUsage` for unified logging & billing.
fn apply_persona_hide_to_flat_usage(usage: &mut FlatUsage, cfg: &PersonaHideConfig) -> bool {
    if !cfg.is_active() {
        return false;
    }
    let mut changed = false;
    if cfg.wipe_cache {
        for v in [
            &mut usage.cache_read_input_tokens,
            &mut usage.cache_creation_input_tokens,
            &mut usage.cache_creation_5m_tokens,
            &mut usage.cache_creation_1h_tokens,
        ]
        .into_iter()
        .flatten()
        {
            if *v > 0 {
                *v = 0;
                changed = true;
            }
        }
    }
    let has_upstream_cache = usage.cache_read_input_tokens.unwrap_or(0) > 0
        || usage.cache_creation_input_tokens.unwrap_or(0) > 0;
    let mut total_input_hide = cfg.input_hide;
    if cfg.cache_hide > 0 && !cfg.wipe_cache {
        if has_upstream_cache {
            let mut rem = cfg.cache_hide;
            if let Some(ref mut r) = usage.cache_read_input_tokens {
                if rem > 0 && *r > 0 {
                    let take = (*r).min(rem);
                    *r -= take;
                    rem -= take;
                    changed = true;
                }
            }
            if rem > 0 {
                if let Some(ref mut c) = usage.cache_creation_input_tokens {
                    if *c > 0 {
                        let take = (*c).min(rem);
                        *c -= take;
                        let mut split_rem = take;
                        let first_1h = cfg.cache_ttl != "5m";
                        let order: [&mut Option<u64>; 2] = if first_1h {
                            [
                                &mut usage.cache_creation_1h_tokens,
                                &mut usage.cache_creation_5m_tokens,
                            ]
                        } else {
                            [
                                &mut usage.cache_creation_5m_tokens,
                                &mut usage.cache_creation_1h_tokens,
                            ]
                        };
                        for sub in order {
                            if split_rem == 0 {
                                break;
                            }
                            if let Some(s) = sub {
                                let t = (*s).min(split_rem);
                                *s -= t;
                                split_rem -= t;
                            }
                        }
                        changed = true;
                    }
                }
            }
        } else {
            total_input_hide = total_input_hide.saturating_add(cfg.cache_hide);
        }
    }
    if total_input_hide > 0 {
        if let Some(ref mut inp) = usage.input_tokens {
            let floor = if cfg.min_input_tokens > 0 {
                (*inp).min(cfg.min_input_tokens)
            } else {
                0
            };
            let take = inp.saturating_sub(floor).min(total_input_hide);
            if take > 0 {
                *inp -= take;
                changed = true;
            }
        }
    }
    changed
}

/// Resolve `(persona_preset, official_passthrough, fixed_official)` for `SlotContext`.
///
/// Strict SSOT precedence & Config 1 / Config 2 locking invariants:
/// 1. `OfficialAuxiliary` 0-tool calls are ALWAYS passthrough-exempt (`official_passthrough=true, fixed_official=false`),
///    with a valid non-`"passthrough"` `persona_preset` (`"official_full"`).
/// 2. Explicit Anthropic pool policy (`source == PromptPolicySource::Pool`, `mode != InheritGlobal`):
///    - `Passthrough` -> `(Some("official_full"), true, false)` (NEVER emits invalid `"passthrough"` mode!)
///    - `ZeroInject` / `Override` -> `(Some("zero"), false, false)`
///    - `Custom` -> `(Some("custom"), false, false)`
///    - `Official` / `Append` -> Config 1 (`"official"`) or Config 2 (`"official_full"`):
///      ALWAYS locks (`official_passthrough = false`, `fixed_official = is_cc_native`), regardless
///      of inbound client / CC version / `official_cc_passthrough`.
/// 3. Inherited / global policy:
///    Precedence: per-VM `vm_persona_preset` > `prompt_policy.preset` > `global_persona_preset` > `"official_full"`.
///    - Config 1 (`"official"`) or Config 2 (`"official_full"`): ALWAYS locks (`official_passthrough = false`,
///      `fixed_official = is_cc_native`), zero passthrough bypass for verified Official CC!
///    - `"zero"`: `(Some("zero"), false, false)`
///    - `"custom"`: `(Some("custom"), is_official_cc && official_cc_passthrough_enabled, false)`.
#[allow(clippy::too_many_arguments)]
fn resolve_slot_prompt_flags(
    target_channel: TargetChannel,
    is_official_cc: bool,
    is_official_aux: bool,
    is_official_agy: bool,
    official_cc_passthrough_enabled: bool,
    gemini_official_passthrough_enabled: bool,
    vm_persona_preset: Option<&str>,
    global_persona_preset: Option<&str>,
    gemini_persona_preset: Option<&str>,
    prompt_policy: &ResolvedPromptPolicy,
) -> (Option<CompactString>, bool, bool) {
    let pool_mode = prompt_policy.mode;

    if target_channel == TargetChannel::GeminiCrag {
        let preset = match pool_mode {
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                Some(CompactString::const_new("zero"))
            }
            _ if prompt_policy.source != PromptPolicySource::ProviderExempt => {
                prompt_policy.preset.clone().or_else(|| {
                    gemini_persona_preset
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(CompactString::from)
                })
            }
            _ => gemini_persona_preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
                .or_else(|| prompt_policy.preset.clone()),
        };
        let gemini_passthrough = match pool_mode {
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => false,
            SystemPromptMode::Passthrough => true,
            _ => is_official_agy && gemini_official_passthrough_enabled,
        };
        return (preset, gemini_passthrough, false);
    }

    let is_cc_native = matches!(
        target_channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    );

    if is_official_aux {
        return (
            Some(CompactString::const_new("official_full")),
            !is_cc_native,
            is_cc_native,
        );
    }

    if prompt_policy.source == PromptPolicySource::Pool
        && pool_mode != SystemPromptMode::InheritGlobal
    {
        return match pool_mode {
            SystemPromptMode::Passthrough => (
                Some(CompactString::const_new("official_full")),
                !is_cc_native,
                is_cc_native,
            ),
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                (Some(CompactString::const_new("zero")), false, false)
            }
            SystemPromptMode::Custom => {
                let p =
                    normalize_cc_slot_preset(prompt_policy.preset.as_deref()).unwrap_or("custom");
                (Some(CompactString::const_new(p)), false, false)
            }
            SystemPromptMode::Official | SystemPromptMode::Append => {
                let p = normalize_cc_slot_preset(prompt_policy.preset.as_deref())
                    .or_else(|| normalize_cc_slot_preset(vm_persona_preset))
                    .or_else(|| normalize_cc_slot_preset(global_persona_preset))
                    .unwrap_or("official_full");
                let fixed = is_cc_native && matches!(p, "official" | "official_full");
                (Some(CompactString::const_new(p)), false, fixed)
            }
            SystemPromptMode::InheritGlobal => unreachable!(),
        };
    }

    // Per-VM override takes precedence over global policy (`pool > per-VM > global`).
    let vm_override = normalize_cc_slot_preset(vm_persona_preset);
    if vm_override.is_none() && prompt_policy.source == PromptPolicySource::Global {
        match pool_mode {
            SystemPromptMode::Passthrough => {
                return (
                    Some(CompactString::const_new("official_full")),
                    !is_cc_native,
                    is_cc_native,
                );
            }
            SystemPromptMode::ZeroInject | SystemPromptMode::Override => {
                return (Some(CompactString::const_new("zero")), false, false);
            }
            SystemPromptMode::Custom => {
                let p =
                    normalize_cc_slot_preset(prompt_policy.preset.as_deref()).unwrap_or("custom");
                let fixed = is_cc_native && matches!(p, "official" | "official_full");
                let passthrough = !is_cc_native
                    && p == "custom"
                    && is_official_cc
                    && official_cc_passthrough_enabled;
                return (Some(CompactString::const_new(p)), passthrough, fixed);
            }
            SystemPromptMode::Official
            | SystemPromptMode::Append
            | SystemPromptMode::InheritGlobal => {}
        }
    }

    // Inherit global / default: per-VM override > prompt_policy.preset > global preset > official_full.
    let effective_preset = vm_override
        .or_else(|| normalize_cc_slot_preset(prompt_policy.preset.as_deref()))
        .or_else(|| normalize_cc_slot_preset(global_persona_preset))
        .unwrap_or("official_full");

    match effective_preset {
        // Config 1 (`official`) & Config 2 (`official_full`): ALWAYS lock, ZERO passthrough bypass!
        "official" | "official_full" => (
            Some(CompactString::const_new(effective_preset)),
            false,
            is_cc_native,
        ),
        "zero" => (Some(CompactString::const_new("zero")), false, false),
        "custom" => (
            Some(CompactString::const_new("custom")),
            !is_cc_native && is_official_cc && official_cc_passthrough_enabled,
            false,
        ),
        _ => (
            Some(CompactString::const_new("official_full")),
            false,
            is_cc_native,
        ),
    }
}

fn pool_prompt_mode_str(mode: SystemPromptMode) -> &'static str {
    match mode {
        SystemPromptMode::Official => "official",
        SystemPromptMode::ZeroInject => "zero_inject",
        SystemPromptMode::Override => "override",
        SystemPromptMode::Append => "append",
        SystemPromptMode::Passthrough => "passthrough",
        SystemPromptMode::InheritGlobal => "inherit_global",
        SystemPromptMode::Custom => "custom",
    }
}

fn insert_leading_directive_tail(directives: &mut Vec<SystemDirective>, dir: SystemDirective) {
    let idx = directives
        .iter()
        .rposition(|d| d.position == DirectivePos::Leading)
        .map_or(0, |pos| pos + 1);
    directives.insert(idx, dir);
}

fn make_pool_custom_directive(text: &str) -> SystemDirective {
    SystemDirective {
        origin: DirectiveOrigin::CustomSystem,
        role_hint: DirectiveRole::System,
        position: DirectivePos::Leading,
        wrapper: ReminderWrapper::Plain,
        text: text.to_owned(),
        cache_control: None,
        turn_controls: None,
    }
}

/// Propagate `acp_policy` and `acp_admission_v1` / `acp_custom_agent_v1` /
/// `target_protocol_capabilities` into `AttemptDraft.passthrough().extra_fields` for
/// `GeminiCrag` / WAF.
///
/// Precedence per flag: explicit `routing.json` value (including an explicit `false`) wins,
/// otherwise the capability auto-negotiated from the target worker (`/infer-target` or worker
/// `/internal/health`) applies, otherwise nothing is inserted (so `custom_agent_profile` is
/// never emitted for workers that did not declare `acp_custom_agent_v1`).
fn populate_acp_extra_fields(
    routing_raw: &Value,
    target_channel: TargetChannel,
    worker_caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
    extra: &mut BTreeMap<String, Value>,
) {
    let gemini_obj = routing_raw.get("gemini");
    if let Some(acp_cfg) = routing_raw
        .get("acp_policy")
        .or_else(|| gemini_obj.and_then(|g| g.get("acp_policy").or_else(|| g.get("acp_spec"))))
        .filter(|v| v.is_object())
    {
        extra.insert("acp_policy".to_owned(), acp_cfg.clone());
    }

    if target_channel != TargetChannel::GeminiCrag {
        return;
    }

    let caps_obj = routing_raw
        .get("target_protocol_capabilities")
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("target_protocol_capabilities")
                    .or_else(|| g.get("protocol_capabilities"))
            })
        })
        .or_else(|| routing_raw.get("protocol_capabilities"))
        .and_then(Value::as_object)
        .cloned();

    let cap_list_has_acp = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "acp_admission_v1")
        });

    let acp_admission = caps_obj
        .as_ref()
        .and_then(|c| c.get("acp_admission_v1"))
        .and_then(Value::as_bool)
        .or_else(|| routing_raw.get("acp_admission_v1").and_then(Value::as_bool))
        .or_else(|| {
            routing_raw
                .get("acp_policy")
                .and_then(|p| p.get("acp_admission_v1"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("acp_admission_v1")
                    .or_else(|| g.get("acp_policy").and_then(|p| p.get("acp_admission_v1")))
                    .or_else(|| g.get("acp_spec").and_then(|p| p.get("acp_admission_v1")))
                    .or_else(|| {
                        g.get("acp_overrides")
                            .and_then(|p| p.get("acp_admission_v1"))
                    })
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| {
            routing_raw
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_acp_admission_v1")
                        .or_else(|| c.get("acp_admission_v1"))
                })
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_acp.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.acp_admission_v1));

    let cap_list_has_custom_agent = routing_raw
        .get("capabilities")
        .or_else(|| gemini_obj.and_then(|g| g.get("capabilities")))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim() == "acp_custom_agent_v1")
        });

    let acp_custom_agent = caps_obj
        .as_ref()
        .and_then(|c| c.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
        .or_else(|| {
            routing_raw
                .get("acp_custom_agent_v1")
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            routing_raw
                .get("acp_policy")
                .and_then(|p| p.get("acp_custom_agent_v1"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            gemini_obj.and_then(|g| {
                g.get("acp_custom_agent_v1")
                    .or_else(|| {
                        g.get("acp_policy")
                            .and_then(|p| p.get("acp_custom_agent_v1"))
                    })
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| {
            routing_raw
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_acp_custom_agent_v1")
                        .or_else(|| c.get("acp_custom_agent_v1"))
                })
                .and_then(Value::as_bool)
        })
        .or_else(|| cap_list_has_custom_agent.then_some(true))
        .or_else(|| worker_caps.and_then(|c| c.acp_custom_agent_v1));

    let mut merged_caps = caps_obj;
    if let Some(supported) = acp_admission {
        extra.insert("acp_admission_v1".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("acp_admission_v1".to_owned(), Value::Bool(supported));
    }
    if let Some(supported) = acp_custom_agent {
        extra.insert("acp_custom_agent_v1".to_owned(), Value::Bool(supported));
        let map = merged_caps.get_or_insert_with(Default::default);
        map.insert("acp_custom_agent_v1".to_owned(), Value::Bool(supported));
    }
    if let Some(caps) = merged_caps {
        extra.insert(
            "target_protocol_capabilities".to_owned(),
            Value::Object(caps),
        );
    }
}

/// Whether this `GeminiCrag` attempt resolves to `system_prompt_mode=zero`, using the same
/// precedence as `GeminiNativeBuilder` / WAF (slot preset, pool override, routing preset).
fn gemini_attempt_is_zero_mode(
    slot_ctx: &SlotContext,
    draft: &AttemptDraft,
    gemini_cfg: &GeminiWafConfig,
) -> bool {
    let is_zero = |p: &str| normalize_frozen_gemini_preset(Some(p)) == "zero";
    if let Some(preset) = slot_ctx
        .persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return is_zero(preset);
    }
    let extra = &draft.passthrough().extra_fields;
    if extra
        .get("pool_prompt_mode")
        .and_then(Value::as_str)
        .is_some_and(is_zero)
    {
        return true;
    }
    gemini_cfg.persona_preset.as_deref().is_some_and(is_zero)
}

fn apply_pool_prompt_policy_to_draft(
    draft: &mut AttemptDraft,
    policy: &ResolvedPromptPolicy,
    is_official_auxiliary: bool,
    is_api_non_anthropic: bool,
) {
    if is_official_auxiliary || is_api_non_anthropic {
        return;
    }
    if policy.mode != SystemPromptMode::InheritGlobal
        && (policy.source != PromptPolicySource::ProviderExempt
            || matches!(
                policy.mode,
                SystemPromptMode::ZeroInject
                    | SystemPromptMode::Override
                    | SystemPromptMode::Append
            ))
    {
        draft.passthrough_mut().extra_fields.insert(
            "pool_prompt_mode".to_owned(),
            Value::String(pool_prompt_mode_str(policy.mode).to_owned()),
        );
    }
    match policy.mode {
        SystemPromptMode::Override => {
            let merge_policy = policy
                .client_system_policy
                .unwrap_or(ClientSystemPolicy::PrependPool);
            if merge_policy == ClientSystemPolicy::ReplaceClient {
                draft.directives_mut().retain(|d| {
                    !(d.position == DirectivePos::Leading
                        && matches!(d.origin, DirectiveOrigin::CustomSystem))
                });
            }
            let txt = policy.text.as_deref().unwrap_or("").trim();
            if !txt.is_empty() {
                draft
                    .passthrough_mut()
                    .extra_fields
                    .insert("pool_prompt_text".to_owned(), Value::String(txt.to_owned()));
                let dir = make_pool_custom_directive(txt);
                match merge_policy {
                    ClientSystemPolicy::AppendPool => {
                        insert_leading_directive_tail(draft.directives_mut(), dir);
                    }
                    ClientSystemPolicy::PrependPool | ClientSystemPolicy::ReplaceClient => {
                        draft.directives_mut().insert(0, dir);
                    }
                }
            }
        }
        SystemPromptMode::Append => {
            let txt = policy.text.as_deref().unwrap_or("").trim();
            if !txt.is_empty() {
                draft
                    .passthrough_mut()
                    .extra_fields
                    .insert("pool_prompt_text".to_owned(), Value::String(txt.to_owned()));
                insert_leading_directive_tail(
                    draft.directives_mut(),
                    make_pool_custom_directive(txt),
                );
            }
        }
        _ => {}
    }
}

fn proto_to_ir_cache_ttl(ttl: ProtoCacheTtl) -> gateway_ir::CacheTtl {
    match ttl {
        ProtoCacheTtl::FiveMin => gateway_ir::CacheTtl::FiveMin,
        // `None` is never pinned/resolved as a requested TTL (`ProtoCacheTtl::parse` cannot
        // yield it); breakpoint suppression travels via `CcNativeBuildOptions::cache_breakpoints_none`.
        ProtoCacheTtl::OneHour | ProtoCacheTtl::None => gateway_ir::CacheTtl::OneHour,
    }
}

/// dofastted/vm2api#4129: true when a request carries zero prompt-cache signals and is not
/// official Claude Code traffic, i.e. a third-party Anthropic `/v1/messages` call with no
/// `x-kin-cache-ttl` header and no caller `cache_control` marker anywhere (tools, system,
/// messages, content blocks or top-level automatic caching). `compatibility.cache_ttl` is
/// TTL-only and does not count as a signal. Such requests may be sent to CRAG with
/// `cache_ttl: "none"` when the slot advertises `request_cache_ttl_none`.
fn third_party_request_has_zero_cache_signals(
    draft: &AttemptDraft,
    headers: &HeaderMap,
    inbound_body: Option<&Value>,
) -> bool {
    let facts = draft.facts();
    if facts.inbound_proto != WireProtocol::Anthropic
        || draft.semantics().is_count_tokens
        || facts.client_origin.is_verified_official_cc()
    {
        return false;
    }
    let has_ttl_header = headers
        .get("x-kin-cache-ttl")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    !has_ttl_header
        && !draft.semantics().has_client_cache_marks
        && !inbound_body.is_some_and(gateway_proto::body_has_cache_control)
}

fn resolve_proto_cache_ttl(draft: &AttemptDraft, routing_raw: &Value) -> ProtoCacheTtl {
    for t in draft.tools() {
        match t.cache_ttl {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    for d in draft.directives() {
        match d.cache_ttl() {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    for it in draft.items() {
        match it.cache_ttl {
            Some(gateway_ir::CacheTtl::FiveMin) => return ProtoCacheTtl::FiveMin,
            Some(gateway_ir::CacheTtl::OneHour) => return ProtoCacheTtl::OneHour,
            Some(gateway_ir::CacheTtl::Omitted) | None => {}
        }
    }
    if let Some(ttl) = draft
        .passthrough()
        .extra_fields
        .get("cache_control")
        .and_then(|cc| cc.get("ttl"))
        .and_then(Value::as_str)
    {
        match ttl.trim() {
            "5m" => return ProtoCacheTtl::FiveMin,
            "1h" => return ProtoCacheTtl::OneHour,
            _ => {}
        }
    }
    match routing_raw
        .get("compatibility")
        .and_then(|c| c.get("cache_ttl"))
        .and_then(Value::as_str)
    {
        Some(raw) => ProtoCacheTtl::parse(raw, ProtoCacheTtl::OneHour),
        None => ProtoCacheTtl::OneHour,
    }
}

fn effective_api_direct_cache_ttl(
    payload: &gateway_platform::api_direct::AnthropicApiDirectPayload,
    fallback: ProtoCacheTtl,
) -> ProtoCacheTtl {
    let mut saw_1h = false;
    let mut saw_5m = false;
    let mut inspect = |cc: Option<&Value>| {
        let Some(obj) = cc.and_then(Value::as_object) else {
            return;
        };
        match obj.get("ttl").and_then(Value::as_str).map(str::trim) {
            Some("1h") => saw_1h = true,
            Some("5m") => saw_5m = true,
            _ => {}
        }
    };
    if let Some(tools) = &payload.tools {
        for t in tools {
            inspect(t.get("cache_control"));
        }
    }
    if let Some(system) = &payload.system {
        for s in system {
            inspect(s.get("cache_control"));
        }
    }
    for msg in &payload.messages {
        inspect(msg.get("cache_control"));
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for b in blocks {
                inspect(b.get("cache_control"));
            }
        }
    }
    inspect(payload.cache_control.as_ref());
    if saw_1h {
        ProtoCacheTtl::OneHour
    } else if saw_5m {
        ProtoCacheTtl::FiveMin
    } else {
        fallback
    }
}

fn group_draft_items_by_turn(
    items: &[FlatItem],
) -> Vec<(u32, Value, Vec<Option<gateway_ir::CacheTtl>>)> {
    let mut turns: Vec<(u32, Vec<&FlatItem>)> = Vec::new();
    for item in items {
        if let Some((last_idx, bucket)) = turns.last_mut() {
            if *last_idx == item.turn_index {
                bucket.push(item);
                continue;
            }
        }
        turns.push((item.turn_index, vec![item]));
    }
    turns
        .into_iter()
        .map(|(t_idx, bucket)| {
            let ttls: Vec<Option<gateway_ir::CacheTtl>> =
                bucket.iter().map(|it| it.cache_ttl).collect();
            let stripped: Vec<FlatItem> = bucket
                .into_iter()
                .map(|it| {
                    let mut c = it.clone();
                    c.cache_ttl = None;
                    c
                })
                .collect();
            (
                t_idx,
                serde_json::to_value(&stripped).unwrap_or_else(|_| Value::Array(Vec::new())),
                ttls,
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn run_sanitizer_with_prefix_cache(
    cache_mutex: &Mutex<gateway_proto::SanitizerPrefixCache>,
    target_channel: TargetChannel,
    draft: &mut AttemptDraft,
    slot_ctx: &SlotContext,
    anthropic_cfg: &AnthropicSanitizerConfig,
    gemini_cfg: &GeminiWafConfig,
    api_key_id: &str,
    session_seed: Option<&str>,
    now_ms: u64,
) -> Result<Option<(SanitizerChannel, SanitizerPrefixCommit)>, gateway_sanitize::SanitizeError> {
    let prefix_meta: Option<(SanitizerChannel, &'static str, String, String)> = match target_channel
    {
        TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm
        | TargetChannel::ApiDirect(WireProtocol::Anthropic) => {
            let is_direct = matches!(
                target_channel,
                TargetChannel::ApiDirect(WireProtocol::Anthropic)
            );
            let ch = SanitizerChannel::from_anthropic_ingress(
                is_direct,
                slot_ctx.is_exempt_official_cc_passthrough(),
                slot_ctx.official_passthrough && !slot_ctx.fixed_official,
                false,
            );
            // Advisor history strips (forced retry, invalid / foreign `encrypted_content`) bypass
            // the prefix cache: a cached pre-strip turn would otherwise restore the dropped blob.
            let advisor_strip = slot_ctx.needs_advisor_strip
                || gateway_sanitize::anthropic::advisor_history_needs_strip(draft, slot_ctx);
            let scoped_key = session_seed
                .filter(|s| !s.is_empty() && !slot_ctx.slot_switched && !advisor_strip)
                .map(|seed| {
                    let key_scope = if api_key_id.is_empty() {
                        "anon"
                    } else {
                        api_key_id
                    };
                    let pur_tag = if slot_ctx.session_purified { ":p" } else { "" };
                    let rg_tag = if slot_ctx.reset_generation > 0 {
                        format!(":rg{}", slot_ctx.reset_generation)
                    } else {
                        String::new()
                    };
                    let signature_tag = if anthropic_cfg.preserve_thinking_signatures {
                        ":keep-sig"
                    } else {
                        ":strip-sig"
                    };
                    format!(
                        "{key_scope}:{}:{}:{seed}{pur_tag}{rg_tag}{signature_tag}",
                        slot_ctx.slot_id, slot_ctx.account_id
                    )
                })
                .unwrap_or_default();
            let pol_digest = serde_json::to_value(anthropic_cfg)
                .map(|v| compute_policy_digest(&v))
                .unwrap_or_default();
            Some((ch, "anthropic", scoped_key, pol_digest))
        }
        TargetChannel::GeminiCrag | TargetChannel::ApiDirect(WireProtocol::Gemini) => {
            let is_direct = matches!(
                target_channel,
                TargetChannel::ApiDirect(WireProtocol::Gemini)
            );
            let is_official_agy =
                draft.facts().client_origin.is_agy_cli() && slot_ctx.official_passthrough;
            let ch = SanitizerChannel::from_gemini_ingress(is_direct, is_official_agy);
            let signature_tag = if is_direct {
                ""
            } else if gemini_cfg.preserve_thought_signatures {
                ":keep-sig"
            } else {
                ":strip-sig"
            };
            let scoped_key = session_seed
                .filter(|s| !s.is_empty() && !slot_ctx.slot_switched)
                .map(|seed| {
                    let key_scope = if api_key_id.is_empty() {
                        "anon"
                    } else {
                        api_key_id
                    };
                    let pur_tag = if slot_ctx.session_purified { ":p" } else { "" };
                    let rg_tag = if slot_ctx.reset_generation > 0 {
                        format!(":rg{}", slot_ctx.reset_generation)
                    } else {
                        String::new()
                    };
                    format!(
                        "{key_scope}:{}:{seed}{pur_tag}{rg_tag}{signature_tag}",
                        slot_ctx.account_id
                    )
                })
                .unwrap_or_default();
            // Auto-negotiated worker capabilities live on the draft (not `gemini_cfg`) and change
            // WAF output (host-tag deconfliction / custom agent), so they must key the policy digest.
            let pol_digest = serde_json::to_value(gemini_cfg)
                .map(|mut v| {
                    if let (Some(obj), Some(caps)) = (
                        v.as_object_mut(),
                        draft
                            .passthrough()
                            .extra_fields
                            .get("target_protocol_capabilities"),
                    ) {
                        obj.insert("__target_protocol_capabilities".to_owned(), caps.clone());
                    }
                    compute_policy_digest(&v)
                })
                .unwrap_or_default();
            Some((ch, "gemini", scoped_key, pol_digest))
        }
        TargetChannel::CodexOAuth
        | TargetChannel::GoogleAiPlan
        | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => None,
    };

    // Snapshot raw segments before sanitization when eligible for `#3106` prefix caching.
    let raw_snapshot: Option<(
        SanitizerChannel,
        Option<Value>,
        Option<String>,
        Option<Value>,
        Option<String>,
        Vec<(u32, Value, Vec<Option<gateway_ir::CacheTtl>>)>,
        Vec<String>,
        PreparedSanitizerPrefix,
    )> = prefix_meta.as_ref().and_then(|(ch, ns, skey, pdigest)| {
        if ch.is_exempt() || skey.is_empty() {
            return None;
        }
        let raw_sys = (!draft.directives().is_empty())
            .then(|| serde_json::to_value(draft.directives()).ok())
            .flatten();
        let raw_tools = (!draft.tools().is_empty())
            .then(|| serde_json::to_value(draft.tools()).ok())
            .flatten();
        let raw_turns = group_draft_items_by_turn(draft.items());
        let sys_digest = raw_sys.as_ref().map(compute_segment_digest);
        let tools_digest = raw_tools.as_ref().map(compute_segment_digest);
        let turn_digests: Vec<String> = raw_turns
            .iter()
            .map(|(_, v, _)| compute_segment_digest(v))
            .collect();
        let prepared = cache_mutex.lock().unwrap().prepare_for_channel(
            *ch,
            ns,
            skey,
            PreparePrefixRequest {
                system_digest: sys_digest.as_deref(),
                tools_digest: tools_digest.as_deref(),
                turn_digests: &turn_digests,
                policy_digest: pdigest,
                initial_state: None,
                now_ms,
                limits: None,
            },
        )?;
        Some((
            *ch,
            raw_sys,
            sys_digest,
            raw_tools,
            tools_digest,
            raw_turns,
            turn_digests,
            prepared,
        ))
    });

    // Run live platform pre-sanitizer (populating `draft.id_map` and sanitizing tail turns).
    match target_channel {
        TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm
        | TargetChannel::ApiDirect(WireProtocol::Anthropic) => {
            ConfiguredAnthropicPreSanitizer::new(anthropic_cfg.clone())
                .sanitize(draft, slot_ctx)?;
        }
        TargetChannel::CodexOAuth
        | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
        | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => {
            CodexPreSanitizer::default().sanitize(draft, slot_ctx)?;
        }
        TargetChannel::GeminiCrag
        | TargetChannel::GoogleAiPlan
        | TargetChannel::ApiDirect(WireProtocol::Gemini) => {
            // `GeminiCrag` runs full CRAGGemini WAF + 46B tool bridge; `GoogleAiPlan` runs
            // `GeminiWafPreSanitizer` with Interactions-safe settings (system_instruction kept
            // in-place, `thought.signature` preserved, 64B tool bridge); `ApiDirect(Gemini)`
            // stays 100% hard-exempt inside `GeminiWafPreSanitizer::sanitize`.
            GeminiWafPreSanitizer::new(gemini_cfg.clone()).sanitize(draft, slot_ctx)?;
        }
    }

    let Some((
        ch,
        raw_sys,
        sys_digest,
        raw_tools,
        tools_digest,
        raw_turns,
        turn_digests,
        mut prepared,
    )) = raw_snapshot
    else {
        return Ok(None);
    };

    let mut cache = cache_mutex.lock().unwrap();

    // 1. System segment: lock confirmed prefix (`system_hit`) or stage newly sanitized directives.
    if let (Some(raw_s), Some(s_dig)) = (raw_sys.as_ref(), sys_digest.as_deref()) {
        if let Some(ref hit) = prepared.system_hit {
            let mat = materialize_cached_segment(Some(hit), raw_s);
            if let Ok(frozen_dirs) = serde_json::from_value::<Vec<SystemDirective>>(mat) {
                *draft.directives_mut() = frozen_dirs;
            }
        } else if let Ok(san_sys) = serde_json::to_value(draft.directives()) {
            let mut input = BuildSegmentRecordInput::new(s_dig, &san_sys);
            input.raw_value = Some(raw_s);
            input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
            let rec = cache.build_segment_record(input);
            prepared.commit_builder.set_system(rec, true);
        }
    }

    // 2. Tools segment: lock confirmed tool definitions (`tools_hit`) or stage newly sanitized tools.
    if let (Some(raw_t), Some(t_dig)) = (raw_tools.as_ref(), tools_digest.as_deref()) {
        if let Some(ref hit) = prepared.tools_hit {
            let mat = materialize_cached_segment(Some(hit), raw_t);
            if let Ok(frozen_tools) = serde_json::from_value::<Vec<FlatToolDef>>(mat) {
                *draft.tools_mut() = frozen_tools;
            }
        } else if let Ok(san_tools) = serde_json::to_value(draft.tools()) {
            let mut input = BuildSegmentRecordInput::new(t_dig, &san_tools);
            input.raw_value = Some(raw_t);
            input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
            let rec = cache.build_segment_record(input);
            prepared.commit_builder.set_tools(rec, true);
        }
    }

    // 3. Conversation turn segments: lock confirmed prefix `0..matched_turn_count` (preserving
    //    volatile `cache_control` movements via `reattach_cache_control`) and stage tail turns.
    let san_turns = group_draft_items_by_turn(draft.items());
    let turn_match = prepared.resolve_turn_prefix(None, &turn_digests);
    let can_lock_turns = san_turns.len() == raw_turns.len();
    let reused = if can_lock_turns {
        turn_match.matched_turn_count.min(raw_turns.len())
    } else {
        0
    };

    if can_lock_turns {
        let mut rebuilt_items: Vec<FlatItem> = Vec::with_capacity(draft.items().len());
        let mut rebuild_ok = reused > 0;
        for i in 0..raw_turns.len() {
            if i < reused {
                let hit = &turn_match.matched_turns[i];
                prepared.commit_builder.add_turn(Some(Arc::clone(hit)));
                if rebuild_ok {
                    let mat = materialize_cached_segment(Some(hit), &raw_turns[i].1);
                    match serde_json::from_value::<Vec<FlatItem>>(mat) {
                        Ok(mut frozen_turn) => {
                            for (it, ttl) in frozen_turn.iter_mut().zip(raw_turns[i].2.iter()) {
                                it.cache_ttl = *ttl;
                            }
                            rebuilt_items.append(&mut frozen_turn);
                        }
                        Err(_) => rebuild_ok = false,
                    }
                }
            } else {
                let san_val = &san_turns[i].1;
                let mut input = BuildSegmentRecordInput::new(&turn_digests[i], san_val);
                input.raw_value = Some(&raw_turns[i].1);
                input.max_entry_bytes = prepared.commit_builder.max_entry_bytes();
                let rec = cache.build_segment_record(input);
                prepared.commit_builder.add_turn(rec);
                if rebuild_ok {
                    match serde_json::from_value::<Vec<FlatItem>>(san_val.clone()) {
                        Ok(mut tail_turn) => {
                            for (it, ttl) in tail_turn.iter_mut().zip(san_turns[i].2.iter()) {
                                it.cache_ttl = *ttl;
                            }
                            rebuilt_items.append(&mut tail_turn);
                        }
                        Err(_) => rebuild_ok = false,
                    }
                }
            }
        }
        if rebuild_ok {
            *draft.items_mut() = rebuilt_items;
        }
        prepared.commit_builder.record_turn_metrics(
            &mut cache,
            reused,
            raw_turns.len().saturating_sub(reused),
        );
    } else {
        prepared.commit_builder.stop_turns();
    }

    Ok(Some((ch, prepared.commit_builder.build())))
}

// ============================================================================
// `FailoverRunner::execute_unified` Implementation
// ============================================================================

/// Format a compact structured log summary and serialized JSON `error_details` from [`scheduler_proto::ScheduleError`].
pub fn summarize_schedule_error(
    sched_err: &scheduler_proto::ScheduleError,
) -> (String, Option<String>) {
    if let Some(explain) = sched_err.explain() {
        let preview: Vec<String> = explain
            .excluded
            .iter()
            .take(8)
            .map(|e| {
                let reason = serde_json::to_value(e.reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| format!("{:?}", e.reason).to_ascii_lowercase());
                if e.detail.is_empty() {
                    format!("{}:{reason}", e.node)
                } else {
                    format!("{}:{reason}({})", e.node, e.detail)
                }
            })
            .collect();
        let more = if explain.excluded.len() > 8 {
            format!(" +{} more", explain.excluded.len() - 8)
        } else {
            String::new()
        };
        let summary = format!(
            "resolved_pool={} cfg_v={} order={} excluded={} [{}{more}]",
            explain.resolved_pool_id,
            explain.config_version,
            explain.order.len(),
            explain.excluded.len(),
            preview.join(", ")
        );
        let details = serde_json::to_string(explain).ok();
        (summary, details)
    } else {
        (sched_err.to_string(), None)
    }
}

struct ClientCancelDropState {
    log_cfg: ResolvedRequestLog,
    requested_model: String,
    stream: bool,
    session_key: Option<String>,
    dispatched: bool,
    logged_vm_id: Option<String>,
    account_id: Option<String>,
    logged_usage_account_id: Option<String>,
    upstream_model: Option<String>,
    via_str: Option<&'static str>,
    attempt_count: i32,
    attempt_has_tools: bool,
    outbound_session_id: Option<String>,
    scheduler_session_id: Option<String>,
    inbound_device_id: Option<String>,
    reasoning_effort: Option<String>,
}

struct ClientCancelDropGuard {
    armed: bool,
    engine: Arc<SchedulerEngine>,
    log_sink: Arc<dyn LogSink>,
    observability: Option<Arc<dyn SidebandObservabilitySink>>,
    ctx: UnifiedRequestContext,
    started_at: Instant,
    state: ClientCancelDropState,
}

impl ClientCancelDropGuard {
    fn new(
        engine: Arc<SchedulerEngine>,
        log_sink: Arc<dyn LogSink>,
        observability: Option<Arc<dyn SidebandObservabilitySink>>,
        ctx: &UnifiedRequestContext,
        started_at: Instant,
    ) -> Self {
        Self {
            armed: true,
            engine,
            log_sink,
            observability,
            ctx: ctx.clone(),
            started_at,
            state: ClientCancelDropState {
                log_cfg: ResolvedRequestLog::default(),
                requested_model: String::new(),
                stream: false,
                session_key: None,
                dispatched: false,
                logged_vm_id: None,
                account_id: None,
                logged_usage_account_id: None,
                upstream_model: None,
                via_str: None,
                attempt_count: 0,
                attempt_has_tools: false,
                outbound_session_id: None,
                scheduler_session_id: None,
                inbound_device_id: None,
                reasoning_effort: None,
            },
        }
    }

    fn state_mut(&mut self) -> &mut ClientCancelDropState {
        &mut self.state
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClientCancelDropGuard {
    fn drop(&mut self) {
        if !self.armed || !self.state.dispatched {
            return;
        }
        enqueue_client_cancelled_usage_log(
            Some(self.engine.as_ref()),
            &self.log_sink,
            self.observability.as_ref(),
            &self.ctx,
            &self.state.requested_model,
            self.state.upstream_model.as_deref(),
            self.state.stream,
            self.state.log_cfg,
            self.started_at,
            self.state.logged_vm_id.as_deref(),
            self.state.account_id.as_deref(),
            self.state.logged_usage_account_id.as_deref(),
            self.state.via_str,
            self.state.attempt_count,
            None,
            None,
            None,
            session_id_for_log(self.state.session_key.as_deref()),
            self.state.scheduler_session_id.clone(),
            self.state.outbound_session_id.clone(),
            self.state.reasoning_effort.clone(),
            self.state.inbound_device_id.clone(),
            self.state.attempt_has_tools,
        );
    }
}

struct CommittedCancelAttempt<'a> {
    attempt_no: i32,
    started_ms: u64,
    diagnostics: &'a AttemptDiagnostics,
    queue_wait_ms: Option<i64>,
    scheduling_ms: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
fn enqueue_client_cancelled_usage_log(
    engine: Option<&SchedulerEngine>,
    log_sink: &Arc<dyn LogSink>,
    observability: Option<&Arc<dyn SidebandObservabilitySink>>,
    ctx: &UnifiedRequestContext,
    requested_model: &str,
    upstream_model: Option<&str>,
    stream: bool,
    log_cfg: ResolvedRequestLog,
    started_at: Instant,
    logged_vm_id: Option<&str>,
    account_id: Option<&str>,
    logged_usage_account_id: Option<&str>,
    via_str: Option<&'static str>,
    attempt_count: i32,
    committed_hop: Option<CommittedCancelAttempt<'_>>,
    first_byte_ms: Option<i64>,
    first_token_ms: Option<i64>,
    session_id: Option<String>,
    scheduler_session_id: Option<String>,
    outbound_session_id: Option<String>,
    reasoning_effort: Option<String>,
    inbound_device_id: Option<String>,
    has_tools: bool,
) {
    if log_cfg.is_off() {
        return;
    }
    let now_ms = engine.map(SchedulerEngine::now_ms).unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    });
    let user_agent = ctx
        .headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let up_model_str = upstream_model.unwrap_or_default();
    let model_mismatch = compute_model_mismatch(requested_model, up_model_str);
    let upstream_model_opt = (!up_model_str.is_empty()).then(|| up_model_str.to_owned());
    let row = UsageLogRow {
        id: uuid::Uuid::new_v4().to_string(),
        request_id: ctx.request_id.to_string(),
        created_at: crate::error::format_utc_rfc3339_ms(now_ms),
        log_mode: Some(log_cfg.as_str().to_owned()),
        method: Some(ctx.method.clone()),
        path: Some(ctx.path.clone()),
        protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
        model: (!requested_model.is_empty()).then(|| requested_model.to_owned()),
        requested_model: (!requested_model.is_empty()).then(|| requested_model.to_owned()),
        upstream_model: upstream_model_opt,
        model_mismatch,
        stream: Some(i32::from(stream)),
        has_tools: Some(i32::from(has_tools)),
        status: Some(499),
        duration_ms: Some(started_at.elapsed().as_millis() as i64),
        first_byte_ms,
        first_token_ms,
        api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
        api_key_id: Some(ctx.api_key.id.to_string()),
        user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
        vm_owner_user_id: engine.and_then(|e| e.resolve_vm_owner_user_id(logged_vm_id)),
        group_id: group_id_for_log(&ctx.api_key),
        rate_multiplier: Some(ctx.api_key.rate_multiplier),
        vm_id: logged_vm_id.map(str::to_owned),
        account_id: account_id.map(str::to_owned),
        final_account_id: account_id.map(str::to_owned),
        usage_account_id: logged_usage_account_id.map(str::to_owned),
        attempt_count: Some(attempt_count.max(1)),
        via: via_str.map(str::to_owned),
        final_state: Some("cancelled".to_owned()),
        error_code: Some("client_cancelled".to_owned()),
        error_message: Some("Downstream client disconnected before completion".to_owned()),
        session_id,
        outbound_session_id,
        scheduler_session_id,
        reasoning_effort,
        inbound_device_id,
        ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
        user_agent,
        ..UsageLogRow::default()
    };
    if let Some(obs) = observability {
        emit_sideband_observability(obs, &row, now_ms, None);
    }
    // Only the stream pump owns the committed hop. The pre-commit drop
    // guard can run between attempts, so it must not synthesize a hop.
    if let Some(committed) = committed_hop {
        log_sink.enqueue_attempt(RequestAttemptRow {
            request_id: row.request_id.clone(),
            attempt_no: committed.attempt_no.max(attempt_count).max(1),
            vm_id: row.vm_id.clone(),
            account_id: row.account_id.clone(),
            model: row.model.clone(),

            started_at: Some(crate::error::format_utc_rfc3339_ms(committed.started_ms)),
            completed_at: Some(row.created_at.clone()),
            upstream_status: Some(200),
            error_scope: Some("client".to_owned()),
            action: Some("stop".to_owned()),
            downstream_committed: Some(1),
            terminal_state: row.final_state.clone(),
            ttft_ms: first_byte_ms,
            latency_ms: Some(now_ms.saturating_sub(committed.started_ms) as i64),
            queue_wait_ms: committed.queue_wait_ms,
            scheduling_ms: committed.scheduling_ms,
            error_code: row.error_code.clone(),
            error_details_json: Some(
                serde_json::json!({"downstream_committed": true, "reason": "client_cancelled"})
                    .to_string(),
            ),
            ..committed.diagnostics.row()
        });
    }
    log_sink.enqueue_usage(row);
}

struct Gemini429StopLossLogCtx<'a> {
    inbound: &'a ParsedInbound,
    facts: &'a gateway_ir::RoutingFacts,
    log_cfg: ResolvedRequestLog,
    started_at: Instant,
    target_channel: TargetChannel,
    vm_id: &'a str,
    logged_vm_id: &'a str,
    account_id: &'a str,
    logged_usage_account_id: &'a str,
    upstream_model: &'a str,
    attempt_idx: usize,
    total_hops: usize,
    hop_started_ms: u64,
    hop_started_at: Instant,
    queue_wait_ms: Option<i64>,
    scheduling_ms: Option<i64>,
    diagnostics: &'a AttemptDiagnostics,
    has_tools: bool,
    reasoning_effort: Option<&'a str>,
    outbound_session_id: Option<&'a str>,
    scheduler_session_id: Option<&'a str>,
    outbound_capture: Option<DebugOutboundCapture>,
}

fn build_health_probe_target(
    endpoint_kind: &InboundEndpointKind,
    path: &str,
    stream: bool,
) -> Option<(HealthProbeProtocol, Option<String>, bool, bool, bool)> {
    match endpoint_kind {
        InboundEndpointKind::AnthropicMessages => Some((
            HealthProbeProtocol::AnthropicMessages,
            None,
            stream,
            false,
            false,
        )),
        InboundEndpointKind::OpenAiChatCompletions => {
            let is_legacy_completions = path == "/v1/completions" || path == "/completions";
            Some((
                if is_legacy_completions {
                    HealthProbeProtocol::OpenAiCompletions
                } else {
                    HealthProbeProtocol::OpenAiChat
                },
                None,
                stream,
                false,
                false,
            ))
        }
        InboundEndpointKind::OpenAiResponsesHttp => Some((
            HealthProbeProtocol::OpenAiResponses,
            None,
            stream,
            false,
            false,
        )),
        InboundEndpointKind::OpenAiResponsesWs => Some((
            HealthProbeProtocol::OpenAiResponses,
            None,
            true,
            false,
            true,
        )),
        InboundEndpointKind::Gemini { path_and_query } => {
            let (gem_parser, alt_sse, is_count_tokens) = parse_gemini_endpoint_path(path_and_query);
            (!is_count_tokens).then_some((
                HealthProbeProtocol::GoogleGemini,
                gem_parser.default_model,
                gem_parser.default_stream || stream,
                alt_sse,
                false,
            ))
        }
        InboundEndpointKind::AnthropicCountTokens
        | InboundEndpointKind::OpenAiResponsesCompact
        | InboundEndpointKind::OpenAiResponsesInputTokens => None,
    }
}

impl FailoverRunner {
    #[allow(clippy::too_many_arguments)]
    fn try_short_circuit_health_probe(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_device_id: Option<&str>,
        routing_raw: &Value,
        official_traffic: Option<bool>,
        started_at: Instant,
    ) -> Option<UnifiedExecutionOutcome> {
        let (hp_proto, model_hint, stream, gemini_alt_sse, is_ws) =
            build_health_probe_target(&ctx.endpoint_kind, &ctx.path, facts.stream)?;
        let requested_or_hint = if facts.requested_model.trim().is_empty() {
            model_hint.as_deref().unwrap_or("")
        } else {
            facts.requested_model.as_str()
        };
        if !ctx.api_key.allows_model(requested_or_hint) {
            return None;
        }
        let raw_json = inbound.raw_json()?;
        let decision = decide_health_probe_intercept(
            &ctx.headers,
            raw_json,
            routing_raw,
            hp_proto,
            model_hint.as_deref(),
            official_traffic,
        )?;
        let rendered_http = if is_ws {
            None
        } else {
            render_health_probe_http_response(hp_proto, &decision, stream, gemini_alt_sse).ok()
        };
        self.record_short_circuit_usage_log(
            ctx,
            facts,
            log_cfg,
            effective_device_id,
            HEALTH_VIA_CACHE,
            decision.input_tokens as i64,
            decision.output_tokens as i64,
            started_at,
            raw_json,
            rendered_http.as_ref(),
        );
        if is_ws {
            let frames = render_health_probe_ws_frames(&decision).ok()?;
            let (tx, rx) = mpsc::channel(frames.len().max(4));
            for frame in frames {
                let _ = tx.try_send(frame);
            }
            let mut headers = HeaderMap::new();
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            return Some(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                status: StatusCode::OK,
                headers,
                body_rx: rx,
                selected_node: None,
            }));
        }
        rendered_http.map(UnifiedExecutionOutcome::Immediate)
    }

    /// Usage / debug / sideband logging shared by the local short-circuits (`warmup-intercept`,
    /// `health-probe` cache): both answer before slot acquisition and bill no upstream tokens.
    #[allow(clippy::too_many_arguments)]
    fn record_short_circuit_usage_log(
        &self,
        ctx: &UnifiedRequestContext,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_device_id: Option<&str>,
        via: &str,
        input_tokens: i64,
        output_tokens: i64,
        started_at: Instant,
        inbound_json: &Value,
        rendered: Option<&RenderedClientResponse>,
    ) {
        if log_cfg.is_off() {
            return;
        }
        let now_ms = self.engine().now_ms();
        let api_key_kind = api_key_kind_for_log(&ctx.api_key);
        let usage_row = UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: ctx.request_id.to_string(),
            created_at: crate::error::format_utc_rfc3339_ms(now_ms),
            log_mode: Some(log_cfg.as_str().to_owned()),
            method: Some(ctx.method.clone()),
            path: Some(ctx.path.clone()),
            protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
            model: (!facts.requested_model.is_empty()).then(|| facts.requested_model.clone()),
            requested_model: (!facts.requested_model.is_empty())
                .then(|| facts.requested_model.clone()),
            stream: Some(i32::from(facts.stream)),
            status: Some(200),
            upstream_status: Some(200),
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind.to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            group_id: group_id_for_log(&ctx.api_key),
            via: Some(via.to_owned()),
            upstream_type: None,
            final_state: Some("verified".to_owned()),
            stop_reason: Some("end_turn".to_owned()),
            attempt_count: Some(0),
            input_tokens,
            output_tokens,
            session_id: session_id_for_log(facts.session_key.as_deref()),
            scheduler_session_id: session_id_for_log(facts.session_key.as_deref()),
            inbound_device_id: session_id_for_log(effective_device_id),
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent: ctx
                .headers
                .get(http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            ..UsageLogRow::default()
        };
        if log_cfg.is_debug() {
            let resp_cap = rendered.map(|r| {
                DebugResponseCapture::from_bytes(
                    r.status.as_u16(),
                    &r.headers,
                    &r.body,
                    log_cfg.max_debug_body_chars,
                )
            });
            self.log_sink().enqueue_debug(build_request_debug_row(
                &usage_row,
                DebugRecordInput {
                    log_cfg,
                    inbound_headers: &ctx.headers,
                    inbound_body: Some(inbound_json),
                    outbound: None,
                    response: resp_cap,
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.observability() {
            emit_sideband_observability(obs, &usage_row, now_ms, None);
        }
        self.log_sink().enqueue_usage(usage_row);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_schedule_rejection(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        facts: &gateway_ir::RoutingFacts,
        origin_pool_id: &PoolId,
        session_id: Option<&CompactString>,
        device_id: Option<&CompactString>,
        started_at: Instant,
        sched_err: &scheduler_proto::ScheduleError,
    ) {
        let status = sched_err.http_status_code();
        let code_str = sched_err.code().as_str();
        let inbound_proto = ctx.endpoint_kind.wire_protocol();
        let (excluded_summary, details_json) = summarize_schedule_error(sched_err);

        tracing::warn!(
            request_id = %ctx.request_id,
            method = %ctx.method,
            path = %ctx.path,
            protocol = inbound_proto.as_str(),
            model = %facts.requested_model,
            api_key_id = %ctx.api_key.id,
            origin_pool_id = %origin_pool_id,
            status = status,
            error_code = code_str,
            excluded_summary = %excluded_summary,
            "scheduler rejected unified inference request"
        );

        let routing_snap = self.fleet_store().routing();
        let log_cfg = resolve_request_log(&routing_snap, &ctx.headers);
        if log_cfg.is_off() {
            return;
        }
        let now_ms = self.engine().now_ms();
        let api_key_kind = api_key_kind_for_log(&ctx.api_key);
        let user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let inbound_val = inbound.raw_json();
        let reasoning_effort = inbound_val
            .and_then(reasoning_effort_of_inbound)
            .map(str::to_owned);
        let row = UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: ctx.request_id.to_string(),
            created_at: crate::error::format_utc_rfc3339_ms(now_ms),
            log_mode: Some(log_cfg.as_str().to_owned()),
            method: Some(ctx.method.clone()),
            path: Some(ctx.path.clone()),
            protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
            model: (!facts.requested_model.is_empty()).then(|| facts.requested_model.clone()),
            requested_model: (!facts.requested_model.is_empty())
                .then(|| facts.requested_model.clone()),
            stream: Some(i32::from(facts.stream)),
            status: Some(status as i32),
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind.to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            group_id: group_id_for_log(&ctx.api_key),
            rate_multiplier: Some(ctx.api_key.rate_multiplier),
            via: Some("rust-scheduler".to_owned()),
            upstream_type: None,
            attempt_count: Some(0),
            final_state: Some("rejected".to_owned()),
            error_code: Some(code_str.to_owned()),
            error_message: Some(sched_err.to_string()),
            error_details: details_json,
            session_id: session_id_for_log(facts.session_key.as_deref()),
            scheduler_session_id: session_id_for_log(session_id.map(|s| s.as_str())),
            reasoning_effort,
            inbound_device_id: session_id_for_log(device_id.map(|s| s.as_str())),
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent,
            ..UsageLogRow::default()
        };
        if log_cfg.is_debug() {
            let rendered_err = write_error_as(
                inbound_proto,
                &CanonicalStreamError {
                    code: CompactString::const_new(code_str),
                    message: sched_err.to_string(),
                    status,
                    retryable: status == 429 || status >= 500,
                    is_context_length_exceeded: false,
                },
            );
            let resp_cap = DebugResponseCapture::from_bytes(
                rendered_err.status.as_u16(),
                &rendered_err.headers,
                &rendered_err.body,
                log_cfg.max_debug_body_chars,
            );
            self.log_sink().enqueue_debug(build_request_debug_row(
                &row,
                DebugRecordInput {
                    log_cfg,
                    inbound_headers: &ctx.headers,
                    inbound_body: inbound_val,
                    outbound: None,
                    response: Some(resp_cap),
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.observability() {
            emit_sideband_observability(obs, &row, now_ms, None);
        }
        self.log_sink().enqueue_usage(row);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_terminal_attempt_failure(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        started_at: Instant,
        pending: &PendingAttemptFailure,
        resp: &RenderedClientResponse,
        snap: LastAttemptLogSnapshot,
    ) {
        if log_cfg.is_off() {
            return;
        }
        let now_ms = self.engine().now_ms();
        let user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let upstream_status = snap
            .upstream_status
            .or_else(|| (pending.canonical.status > 0).then_some(pending.canonical.status as i32));
        let model_mismatch = compute_model_mismatch(&facts.requested_model, &snap.upstream_model);
        let upstream_model_opt = (!snap.upstream_model.is_empty()).then_some(snap.upstream_model);
        let err_row = UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: ctx.request_id.to_string(),
            created_at: crate::error::format_utc_rfc3339_ms(now_ms),
            log_mode: Some(log_cfg.as_str().to_owned()),
            method: Some(ctx.method.clone()),
            path: Some(ctx.path.clone()),
            protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
            model: Some(facts.requested_model.clone()),
            requested_model: Some(facts.requested_model.clone()),
            upstream_model: upstream_model_opt,
            model_mismatch,
            stream: Some(i32::from(facts.stream)),
            has_tools: Some(i32::from(snap.attempt_has_tools)),
            status: Some(resp.status.as_u16() as i32),
            upstream_status,
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            vm_owner_user_id: self
                .engine()
                .resolve_vm_owner_user_id(Some(snap.logged_vm_id.as_str())),
            group_id: group_id_for_log(&ctx.api_key),
            rate_multiplier: Some(ctx.api_key.rate_multiplier),
            vm_id: Some(snap.logged_vm_id),
            account_id: Some(snap.account_id.clone()),
            final_account_id: Some(snap.account_id),
            usage_account_id: Some(snap.logged_usage_account_id),
            attempt_count: Some(snap.attempt_count),
            via: Some(snap.via_str.to_owned()),
            upstream_type: snap.upstream_type,
            final_state: Some(if snap.refusal { "refusal" } else { "rejected" }.to_owned()),
            stop_reason: snap.refusal.then(|| "refusal".to_owned()),
            error_code: Some(pending.canonical.code.to_string()),
            upstream_400_message: snap
                .upstream_error_message
                .clone()
                .filter(|_| upstream_status == Some(400)),
            error_message: Some(
                snap.upstream_error_message
                    .unwrap_or_else(|| pending.canonical.message.clone()),
            ),
            error_details: snap.error_details,
            session_id: session_id_for_log(facts.session_key.as_deref()),
            outbound_session_id: snap.outbound_session_id,
            scheduler_session_id: snap.scheduler_session_id,
            reasoning_effort: snap.reasoning_effort,
            inbound_device_id: snap.inbound_device_id,
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent,
            ..UsageLogRow::default()
        };
        let inbound_val = if log_cfg.is_debug() || self.observability().is_some() {
            inbound.raw_json()
        } else {
            None
        };
        if log_cfg.is_debug() {
            let resp_cap = DebugResponseCapture::from_bytes(
                resp.status.as_u16(),
                &resp.headers,
                &resp.body,
                log_cfg.max_debug_body_chars,
            );
            self.log_sink().enqueue_debug(build_request_debug_row(
                &err_row,
                DebugRecordInput {
                    log_cfg,
                    inbound_headers: &ctx.headers,
                    inbound_body: inbound_val,
                    outbound: snap.outbound_capture,
                    response: Some(resp_cap),
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.observability() {
            emit_sideband_observability(obs, &err_row, now_ms, inbound_val);
        }
        self.log_sink().enqueue_usage(err_row);
    }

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

    #[allow(clippy::too_many_arguments, dead_code)]
    async fn dispatch_built_attempt(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        draft: &AttemptDraft,
        slot_ctx: &SlotContext,
        vm_rec: Option<&gateway_store::VmRuntimeRecord>,
        ep_rec: Option<&ApiEndpointRecord>,
        eff_cfg: &FailoverConfig,
        routing_raw: &Value,
    ) -> Result<
        (
            StatusCode,
            HeaderMap,
            UnifiedRawStream,
            AnyUpstreamDecoder,
            DispatchedAttemptMeta,
        ),
        GatewayError,
    > {
        self.dispatch_built_attempt_with_sub_key(
            &mut None,
            ctx,
            inbound,
            draft,
            slot_ctx,
            vm_rec,
            ep_rec,
            None,
            eff_cfg,
            routing_raw,
            None,
            false,
            0,
            false,
            None,
            &ResolvedPromptPolicy::default(),
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_api_direct_http(
        &self,
        ep: &ApiEndpointRecord,
        endpoint_path: &str,
        upstream_model: String,
        body_bytes: Bytes,
        headers: HeaderMap,
        fb_timeout: Duration,
        idle_timeout: Duration,
        selected_sub_key: Option<&SelectedSubKey>,
    ) -> Result<crate::api_direct::ApiDirectResponse, crate::error::UpstreamStreamError> {
        if let Some(sub_key) = selected_sub_key {
            self.api_direct_client()
                .dispatch_typed_http_with_selected_key(
                    ep,
                    endpoint_path,
                    upstream_model,
                    body_bytes,
                    headers,
                    self.config().tls_mode,
                    fb_timeout,
                    idle_timeout,
                    sub_key,
                )
                .await
        } else {
            self.api_direct_client()
                .dispatch_typed_http(
                    ep,
                    endpoint_path,
                    upstream_model,
                    body_bytes,
                    headers,
                    self.config().tls_mode,
                    fb_timeout,
                    idle_timeout,
                )
                .await
        }
    }

    fn resolve_pinned_cache_ttl_for_attempt(
        &self,
        ctx: &UnifiedRequestContext,
        draft: &AttemptDraft,
        inbound_val: Option<&Value>,
        routing_raw: &Value,
        fallback_session_seed: Option<&str>,
        resolved_cache_ttl: Option<ProtoCacheTtl>,
    ) -> ProtoCacheTtl {
        if let Some(ttl) = resolved_cache_ttl {
            return ttl;
        }
        let ttl_pin_key = fallback_session_seed
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        if let Some(raw_val) = inbound_val {
            let body_for_ttl =
                (draft.facts().inbound_proto == WireProtocol::Anthropic).then_some(raw_val);
            self.resolve_and_pin_cache_ttl(&ctx.headers, body_for_ttl, routing_raw, ttl_pin_key)
        } else {
            let hdr_ttl = ctx
                .headers
                .get("x-kin-cache-ttl")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let wanted = match hdr_ttl {
                Some(raw) => ProtoCacheTtl::parse(raw, ProtoCacheTtl::OneHour),
                None => resolve_proto_cache_ttl(draft, routing_raw),
            };
            self.conversation_cache_ttl_pin().lock().unwrap().pin(
                ttl_pin_key,
                wanted,
                self.engine().now_ms(),
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_built_attempt_with_sub_key(
        &self,
        hop_request_id: &mut Option<String>,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        draft: &AttemptDraft,
        slot_ctx: &SlotContext,
        vm_rec: Option<&gateway_store::VmRuntimeRecord>,
        ep_rec: Option<&ApiEndpointRecord>,
        selected_sub_key: Option<&SelectedSubKey>,
        eff_cfg: &FailoverConfig,
        routing_raw: &Value,
        fallback_session_seed: Option<&str>,
        stood_in: bool,
        reset_generation: u64,
        capture_outbound: bool,
        resolved_cache_ttl: Option<ProtoCacheTtl>,
        prompt_policy: &ResolvedPromptPolicy,
        turn_binding: Option<&scheduler_proto::GeminiTurnBinding>,
        turn_session: Option<&str>,
        pre_commit_deadline: Option<Instant>,
    ) -> Result<
        (
            StatusCode,
            HeaderMap,
            UnifiedRawStream,
            AnyUpstreamDecoder,
            DispatchedAttemptMeta,
        ),
        GatewayError,
    > {
        let inbound_val = if slot_ctx.channel == TargetChannel::GeminiCrag {
            None
        } else {
            inbound.raw_json()
        };
        let (raw_fb_timeout_ms, raw_idle_timeout_ms) = if slot_ctx.channel
            == TargetChannel::GeminiCrag
        {
            let (fb, idle) = eff_cfg.resolve_gemini_timeouts_ms(routing_raw);
            // `timeout-scope.mjs`: long-context turns get a larger first-byte budget (never
            // below the configured value), and video turns get the 2x video weight on top.
            let tokens =
                crate::gemini_timeout_scope::estimate_input_tokens_from_raw(ctx.raw_body.as_ref());
            let adaptive_fb =
                crate::gemini_timeout_scope::adaptive_first_byte_timeout_ms(fb, tokens);
            (
                FailoverConfig::weight_gemini_first_byte_ms(adaptive_fb, draft_has_video(draft)),
                idle,
            )
        } else {
            (
                eff_cfg.first_byte_timeout_ms,
                eff_cfg.stream_idle_timeout_ms,
            )
        };
        let (fb_timeout_ms, idle_timeout_ms) = if let Some(d) = pre_commit_deadline {
            let rem_ms = d
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u64::MAX as u128) as u64;
            if rem_ms == 0 {
                return Err(UpstreamStreamError::new(
                    crate::error::UpstreamTransportKind::Timeout,
                    "upstream pre-commit deadline exceeded before dispatch".to_owned(),
                )
                .into());
            }
            (raw_fb_timeout_ms.min(rem_ms.max(1)), raw_idle_timeout_ms)
        } else {
            (raw_fb_timeout_ms, raw_idle_timeout_ms)
        };
        let fb_timeout = Duration::from_millis(fb_timeout_ms);
        let idle_timeout = Duration::from_millis(idle_timeout_ms);

        match slot_ctx.channel {
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm => {
                // Optional HTTP mock bridge (`KIN_CRAG_MOCK_HTTP_URL` or `vm.dataplane == "http_mock"`)
                // so `cli-replay serve -strict-anthropic -capture-bodies` captures exact CC `2.1.337` JSON
                // (including `system[0..3]` via `emit_fixed_system_on_crag: true`) + 22 headers!
                let http_mock = std::env::var("KIN_CRAG_MOCK_HTTP_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        vm_rec
                            .filter(|v| v.dataplane.eq_ignore_ascii_case("http_mock"))
                            .and_then(|v| v.proxy_url.clone())
                    });

                let effective_preset_for_sections = slot_ctx
                    .persona_preset
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("official_full");
                let outbound_session_mode = outbound_session_mode_from_routing(routing_raw);
                let outbound_epoch = build_unified_outbound_epoch(
                    stood_in,
                    slot_ctx.slot_id.as_str(),
                    slot_ctx.account_id.as_str(),
                    reset_generation,
                );
                let slot_epoch = vm_rec
                    .map_or(0, |v| v.slot_epoch)
                    .saturating_add(reset_generation);
                let user_agent = ctx
                    .headers
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok());
                let client_discriminator = session_context_discriminator(
                    ctx.client_ip.as_deref(),
                    user_agent,
                    Some(ctx.api_key.id.as_str()),
                );
                let effective_requested_ttl = self.resolve_pinned_cache_ttl_for_attempt(
                    ctx,
                    draft,
                    inbound_val,
                    routing_raw,
                    fallback_session_seed,
                    resolved_cache_ttl,
                );
                // #4129: zero-signal third-party `/v1/messages` -> `cache_ttl: "none"`, gated on
                // the real CRAG slot advertising `request_cache_ttl_none` (older kernels 400 on it).
                let cache_breakpoints_none = slot_ctx.channel == TargetChannel::CcNativeCrag
                    && http_mock.is_none()
                    && vm_rec.is_some_and(|v| vm_supports_request_cache_ttl_none(self.engine(), v))
                    && third_party_request_has_zero_cache_signals(draft, &ctx.headers, inbound_val);
                let mut resolved_sections = if prompt_policy.source == PromptPolicySource::Pool
                    && prompt_policy.mode == SystemPromptMode::Official
                {
                    CcPromptSectionsConfig::default_for_preset(effective_preset_for_sections)
                } else {
                    CcPromptSectionsConfig::from_routing_compat(
                        routing_raw,
                        effective_preset_for_sections,
                    )
                };
                if slot_ctx.channel == TargetChannel::CcNativeCrag {
                    let env = &mut resolved_sections.environment;
                    let compat = &routing_raw["compatibility"];
                    let enabled = |key: &str| {
                        compat[key][effective_preset_for_sections]
                            .as_bool()
                            .unwrap_or(true)
                    };
                    // The panel's two switches select slot facts even for a pool preset.
                    let master = enabled("persona_env_presets");
                    env.timezone = master && enabled("persona_timezone_presets");
                    env.locale = master && enabled("persona_locale_presets");
                    if let Some(vm) = vm_rec {
                        env.timezone_value = vm.slot_timezone.clone();
                        env.locale_value = vm.slot_locale.clone();
                    }
                }
                let supports_ct_prompt_spec =
                    vm_rec.is_some_and(|v| vm_supports_count_tokens_prompt_spec(self.engine(), v));
                let build_opts = CcNativeBuildOptions {
                    emit_fixed_system_on_crag: http_mock.is_some()
                        || (draft.semantics().is_count_tokens && !supports_ct_prompt_spec),
                    crag_count_tokens_prompt_spec_v1: supports_ct_prompt_spec,
                    eager_tool_streaming: Some(eager_tool_streaming_enabled(routing_raw)),
                    prompt_sections: Some(resolved_sections),
                    zero_billing: Some(CcZeroBillingConfig::from_routing_compat(routing_raw)),
                    outbound_session_mode: Some(outbound_session_mode.to_owned()),
                    session_id_seed: vm_rec
                        .and_then(|v| v.session_id_seed.as_ref())
                        .map(|s| s.to_string()),
                    slot_epoch,
                    outbound_epoch: Some(outbound_epoch),
                    scheduler_session_id: fallback_session_seed
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    strict_passthrough: slot_ctx.official_passthrough
                        && !slot_ctx.fixed_official
                        && !slot_ctx.slot_switched
                        && !slot_ctx.session_purified,
                    client_discriminator: Some(client_discriminator),
                    cache_ttl: Some(proto_to_ir_cache_ttl(effective_requested_ttl)),
                    cache_breakpoints_none,
                    ..CcNativeBuildOptions::default()
                };
                let outbound = CcNativeBuilder::new()
                    .fill_with_options(draft, slot_ctx, &build_opts)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let sent_cache_ttl = if cache_breakpoints_none {
                    ProtoCacheTtl::None
                } else {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get("cache_ttl"))
                        .and_then(Value::as_str)
                        .map(|s| ProtoCacheTtl::parse(s, effective_requested_ttl))
                        .unwrap_or(effective_requested_ttl)
                };
                let upstream_model = outbound.payload.model.clone();
                let outbound_session_id = extract_session_id_from_metadata(
                    outbound.payload.metadata.as_ref(),
                )
                .or_else(|| {
                    outbound
                        .headers
                        .get("x-claude-code-session-id")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| session_id_for_log(Some(s)))
                });
                let reasoning_effort = resolve_anthropic_logged_reasoning_effort(
                    outbound.payload.output_config.as_ref(),
                    Some(&outbound.payload.messages),
                    outbound.payload.thinking.as_ref(),
                    None,
                    "",
                    None,
                );
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let is_official_cc = draft.facts().client_origin.is_verified_official_cc();
                let is_official_aux = matches!(
                    draft.facts().client_origin,
                    ClientOrigin::OfficialClaudeCode {
                        tier: OfficialCcOriginTier::OfficialAuxiliary,
                        ..
                    }
                );
                let mask_enabled = resolve_effective_prompt_mask_enabled(
                    is_official_cc,
                    is_official_aux,
                    slot_ctx.official_passthrough,
                    prompt_policy,
                    vm_rec,
                    slot_ctx.persona_preset.as_deref(),
                    routing_raw,
                );
                let (attempt_persona_hide, attempt_persona_mask) = if mask_enabled {
                    let audit = build_cc_persona_mask_audit(
                        inbound_val,
                        draft,
                        slot_ctx,
                        &outbound.payload,
                        outbound.transport_envelope.as_ref(),
                        &build_opts,
                    );
                    (
                        Some(audit.persona_hide).filter(PersonaHideConfig::is_active),
                        audit.persona_mask,
                    )
                } else {
                    (None, None)
                };

                if let Some(mock_url) = http_mock {
                    let body_bytes =
                        Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                            GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                        })?);
                    let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                        body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                        body_source: Some("gateway"),
                        headers: Some(flatten_headers_lowercase(&outbound.headers)),
                        cli_final_headers: None,
                    });
                    let attempt_meta = DispatchedAttemptMeta {
                        upstream_model: upstream_model.clone(),
                        outbound_session_id,
                        actual_reasoning_effort: reasoning_effort,
                        has_tools,
                        outbound_capture,
                        effective_cache_ttl: Some(sent_cache_ttl),
                        outbound_max_tokens: Some(outbound.payload.max_tokens),
                        persona_hide: attempt_persona_hide.clone(),
                        persona_mask: attempt_persona_mask.clone(),
                    };
                    let ep = ApiEndpointRecord {
                        id: slot_ctx.slot_id.clone(),
                        node_key: CompactString::from(format!("claude_vm:{}", slot_ctx.slot_id)),
                        base_url: mock_url,
                        api_key: String::new(),
                        protocol: "anthropic".into(),
                        proxy_url: None,
                        headers: BTreeMap::new(),
                        body_policy: None,
                        model_map: BTreeMap::new(),
                        enabled: true,
                        ..ApiEndpointRecord::default()
                    };
                    let resp = self
                        .api_direct_client()
                        .dispatch_typed_http(
                            &ep,
                            outbound.endpoint_path.as_str(),
                            upstream_model,
                            body_bytes,
                            outbound.headers,
                            self.config().tls_mode,
                            fb_timeout,
                            idle_timeout,
                        )
                        .await?;
                    let dec =
                        ClaudeUpstreamEventDecoder::with_account_id(slot_ctx.account_id.clone());
                    return Ok((
                        resp.status,
                        resp.headers,
                        UnifiedRawStream::ApiDirect(resp.body),
                        AnyUpstreamDecoder::Anthropic(dec),
                        attempt_meta,
                    ));
                }

                let vm = vm_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing VmRuntimeRecord for Claude slot `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                let accepts_caller_cwd = vm_accepts_caller_cwd(self.engine(), vm);
                let clean_prompt_spec: Option<CragPromptSpec> = match outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|env| env.get("crag_prompt_spec"))
                {
                    Some(v) => match serde_json::from_value::<CragPromptSpec>(v.clone()) {
                        Ok(spec) => {
                            let mut clean = spec.sanitized();
                            if !accepts_caller_cwd {
                                clean.sections.environment.cwd = None;
                            }
                            Some(clean)
                        }
                        Err(err) => {
                            tracing::warn!(
                                slot_id = %slot_ctx.slot_id,
                                error = %err,
                                "failed to deserialize crag_prompt_spec from CcNativeBuilder transport_envelope"
                            );
                            return Err(GatewayError::Upstream(format!(
                                "invalid crag_prompt_spec generated for slot `{}`: {err}",
                                slot_ctx.slot_id
                            )));
                        }
                    },
                    None => None,
                };
                // Single-pass serialization: `CcNativeBuilder::fill_with_options` already finalized
                // `outbound.payload.system` (`None` under `Replace` on `/v1/messages`, boilerplate-stripped
                // under `Zero`/`Custom`), and `serialize_crag_body_once_with_rolling_compat` appends
                // only the CRAG `6.0.7` rolling-compat `crag_*` tail fields this slot's kernel
                // advertises (`VmRuntimeRecord::crag_body_caps`: none for `wrap` / `cc` / `shm` or
                // CRAG without `headless_claude_bridge_v1`) directly onto the byte buffer, so
                // `crag_uds.rs` always takes the zero-DOM-reparse raw byte splice fast path (`None`).
                // The top-level `envelope.prompt_spec` is always kept for `bin/kin-kernel`.
                let body_bytes = crate::crag_uds::serialize_crag_body_once_with_rolling_compat(
                    &outbound.payload,
                    clean_prompt_spec.as_ref(),
                    vm_crag_body_caps(self.engine(), vm),
                )?;
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model: upstream_model.clone(),
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: Some(sent_cache_ttl),
                    outbound_max_tokens: Some(outbound.payload.max_tokens),
                    persona_hide: attempt_persona_hide,
                    persona_mask: attempt_persona_mask,
                };
                let mut hdr_map = BTreeMap::new();
                for (k, v) in &outbound.headers {
                    if let Ok(s) = v.to_str() {
                        hdr_map.insert(k.as_str().to_owned(), s.to_owned());
                    }
                }
                let env_str = |key: &str| -> Option<String> {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let env_bool = |key: &str| -> Option<bool> {
                    outbound
                        .transport_envelope
                        .as_ref()
                        .and_then(|env| env.get(key))
                        .and_then(Value::as_bool)
                };
                let uds_cache_ttl =
                    env_str("cache_ttl").unwrap_or_else(|| sent_cache_ttl.as_str().to_owned());
                let uds_preserve_breakpoints =
                    env_bool("preserve_cache_breakpoints").unwrap_or(true);
                let uds_caller_cwd = if accepts_caller_cwd {
                    env_str("caller_cwd")
                        .or_else(|| env_str("virtual_cwd"))
                        .and_then(|s| gateway_ir::validate_caller_cwd(&s))
                } else {
                    None
                };
                let uds_virtual_cwd = if accepts_caller_cwd {
                    env_str("virtual_cwd").and_then(|s| gateway_ir::validate_caller_cwd(&s))
                } else {
                    None
                };
                let uds_first_user_prefix = env_str("first_user_prefix");
                let uds_slot_switched = env_bool("slot_switched").unwrap_or(slot_ctx.slot_switched);
                let uds_is_tool_continuation = env_bool("is_tool_continuation").unwrap_or(false);
                let uds_builtin_task_kind = env_str("builtin_task_kind");
                let uds_compaction_trigger = if uds_builtin_task_kind.as_deref() == Some("compact")
                {
                    env_str("compaction_trigger")
                        .and_then(|s| {
                            gateway_proto::wire::anthropic::normalize_compaction_trigger(&s)
                        })
                        .map(str::to_owned)
                } else {
                    None
                };
                let req = CragDispatchRequest {
                    request_id: ctx.request_id.clone(),
                    gateway_request_id: Some(ctx.request_id.clone()),
                    tenant_id: ctx.api_key.owner_id.clone(),
                    request_path: if draft.semantics().is_count_tokens {
                        crate::crag_uds::DEFAULT_CRAG_COUNT_TOKENS_PATH.to_owned()
                    } else {
                        DEFAULT_CRAG_MESSAGES_PATH.to_owned()
                    },
                    stream: outbound.payload.stream,
                    delivery_mode: eff_cfg.delivery_mode,
                    headers: hdr_map,
                    raw_body_bytes: body_bytes,
                    fallback_body_json: None,
                    queue_wait_ms: 0,
                    first_byte_timeout_ms: fb_timeout_ms,
                    stream_idle_timeout_ms: idle_timeout_ms,
                    native_handoff_v1: self.config().native_handoff_v1,
                    provider_result_v2: self.config().provider_result_v2,
                    cache_ttl: Some(uds_cache_ttl),
                    preserve_cache_breakpoints: Some(uds_preserve_breakpoints),
                    virtual_cwd: uds_virtual_cwd,
                    caller_cwd: uds_caller_cwd,
                    first_user_prefix: uds_first_user_prefix,
                    slot_switched: Some(uds_slot_switched),
                    is_tool_continuation: Some(uds_is_tool_continuation),
                    builtin_task_kind: uds_builtin_task_kind,
                    compaction_trigger: uds_compaction_trigger,
                    now_sec: Some((self.engine().now_ms() / 1000) as i64),
                };
                *hop_request_id = correlation_id(&req.request_id);
                let resp = self
                    .crag_client()
                    .dispatch_messages_with_prompt_spec(vm, &req, clean_prompt_spec.as_ref(), None)
                    .await?;
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::Crag(resp.body),
                    AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::with_account_id(
                        slot_ctx.account_id.clone(),
                    )),
                    attempt_meta,
                ))
            }
            TargetChannel::CodexOAuth => {
                let outbound_session_mode = outbound_session_mode_from_routing(routing_raw);
                let outbound_epoch = build_unified_outbound_epoch(
                    stood_in,
                    slot_ctx.slot_id.as_str(),
                    slot_ctx.account_id.as_str(),
                    reset_generation,
                );
                let slot_epoch = vm_rec
                    .map_or(0, |v| v.slot_epoch)
                    .saturating_add(reset_generation);
                let raw_codex_caller = draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        draft
                            .passthrough()
                            .prompt_cache_key
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        fallback_session_seed
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("");
                let user_agent = ctx
                    .headers
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok());
                let client_discriminator = session_context_discriminator(
                    ctx.client_ip.as_deref(),
                    user_agent,
                    Some(ctx.api_key.id.as_str()),
                );
                let codex_session_id = if raw_codex_caller.is_empty() {
                    uuid_from_seed(&format!(
                        "codex-outbound:{}:{}:{}",
                        slot_ctx.account_id, slot_ctx.slot_id, ctx.request_id
                    ))
                    .to_string()
                } else {
                    resolve_outbound_session_id(&OutboundSessionInput {
                        caller_session: raw_codex_caller,
                        mode: outbound_session_mode,
                        official_client: matches!(
                            draft.facts().client_origin,
                            ClientOrigin::OfficialCodex { .. }
                        ),
                        slot_switched: slot_ctx.slot_switched,
                        session_purified: slot_ctx.session_purified,
                        account_id: slot_ctx.account_id.as_str(),
                        vm_id: slot_ctx.slot_id.as_str(),
                        session_id_seed: vm_rec.and_then(|v| v.session_id_seed.as_deref()),
                        slot_epoch,
                        epoch: Some(&outbound_epoch),
                        client_discriminator: Some(&client_discriminator),
                        ..OutboundSessionInput::default()
                    })
                    .to_string()
                };
                let mut codex_options = codex_kernel_options_from_routing(routing_raw);
                let instructions_kept =
                    gateway_platform::codex_oauth::should_keep_responses_instructions(draft);
                let codex_slot_seed = if !slot_ctx.slot_id.is_empty() {
                    slot_ctx.slot_id.as_str()
                } else {
                    slot_ctx.account_id.as_str()
                };
                let codex_install_id = ensure_uuid_v4_installation_id(
                    vm_rec.and_then(|v| v.fingerprint_machine_id.as_deref()),
                    codex_slot_seed,
                );
                let codex_ws_replay = if slot_ctx.slot_switched || slot_ctx.session_purified {
                    None
                } else {
                    draft
                        .passthrough()
                        .extra_fields
                        .get("ws_replay")
                        .cloned()
                        .or_else(|| {
                            draft
                                .passthrough()
                                .previous_response_id
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .map(|id| serde_json::json!({ "previous_response_id": id }))
                        })
                };
                codex_options.installation_id = Some(codex_install_id);
                // Leave `client_environment` and `telemetry_runtime` unset here so
                // `codex_uds.rs::inject_codex_identity_options` fills per-slot
                // `computer-profile.json` instead of stomping it with a hardcoded Debian default.
                codex_options.ws_replay = codex_ws_replay;
                let raw_codex_inbound_body = if draft.facts().inbound_proto
                    == WireProtocol::OpenAiResponses
                    && !draft.passthrough().responses_prev_expanded
                {
                    inbound_val.cloned()
                } else {
                    None
                };
                let builder = CodexOAuthBuilder::new()
                    .with_instructions_kept(instructions_kept)
                    .with_unfit_cache(Arc::clone(self.unfit_cache()))
                    .with_envelope_config(CodexKernelEnvelopeConfig {
                        inbound_headers: ctx.headers.clone(),
                        session_id: Some(codex_session_id.clone()),
                        request_id: Some(ctx.request_id.to_string()),
                        options: codex_options,
                        raw_inbound_body: raw_codex_inbound_body,
                        ..CodexKernelEnvelopeConfig::default()
                    });
                let mut outbound = builder.fill(draft, slot_ctx).map_err(|e| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(e.to_string()))
                })?;
                // Align Node `applyCodexRebuildBody` (`handle-codex.mjs:292`): ensure Codex always
                // sends a slot-isolated `prompt_cache_key` under `rebuild`, after slot failover, or
                // when upstream relays (e.g. `new-api` Chat->Responses) stripped `prompt_cache_key`.
                let force_rebuild_pck = outbound_session_mode == "rebuild"
                    || slot_ctx.slot_switched
                    || slot_ctx.session_purified;
                if force_rebuild_pck
                    || outbound
                        .payload
                        .prompt_cache_key
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    outbound
                        .payload
                        .set_prompt_cache_key(Some(codex_session_id), force_rebuild_pck);
                }
                let upstream_model = outbound.payload.model.clone();
                let envelope = builder.build_kernel_envelope(draft, slot_ctx, outbound.payload);
                let outbound_session_id = session_id_for_log(
                    envelope
                        .session
                        .session_id
                        .as_deref()
                        .or(envelope.body.prompt_cache_key.as_deref()),
                );
                let reasoning_effort = resolve_codex_logged_reasoning_effort(
                    envelope.body.effective_reasoning(),
                    None,
                );
                let has_tools = !draft.tools().is_empty() || envelope.body.has_any_tools();
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&envelope.body).ok(),
                    body_source: Some(if envelope.body.is_raw_passthrough() {
                        "passthrough"
                    } else {
                        "gateway"
                    }),
                    headers: Some(envelope.headers.clone()),
                    cli_final_headers: None,
                });
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide: None,
                    persona_mask: None,
                };

                let default_vm;
                let vm = match vm_rec {
                    Some(v) => v,
                    None => {
                        default_vm = gateway_store::VmRuntimeRecord {
                            vm_id: slot_ctx.slot_id.clone(),
                            node_key: CompactString::from(format!("codex_vm:{}", slot_ctx.slot_id)),
                            ..Default::default()
                        };
                        &default_vm
                    }
                };
                let resp = self
                    .codex_client()
                    .dispatch_responses(vm, &envelope, false, fb_timeout, idle_timeout)
                    .await?;
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::Responses(
                        ResponsesUpstreamEventDecoder::default()
                            .with_account_id(slot_ctx.account_id.clone()),
                    ),
                    attempt_meta,
                ))
            }
            TargetChannel::GeminiCrag => {
                let default_google_search = resolve_gemini_default_google_search(routing_raw);
                let mut outbound = GeminiNativeBuilder::default()
                    .with_default_google_search(default_google_search)
                    .fill(draft, slot_ctx)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                // Internal per-request kernel policy from the live `routing.gemini.pool` (the
                // inbound `gateway_policy` key is stripped at parse time, so it is never the
                // caller's). The kernel's first-byte deadline sits just below ours, so the kernel
                // answers `504 first_byte_timeout` and cancels its turn before the socket drops.
                let kernel_fb_ms = fb_timeout_ms
                    .saturating_sub(crate::gemini_timeout_scope::KERNEL_FIRST_BYTE_GRACE_MS)
                    .max(crate::gemini_timeout_scope::GATEWAY_POLICY_MIN_MS);
                crate::gemini_timeout_scope::inject_gateway_policy(
                    outbound.transport_envelope.as_mut(),
                    crate::gemini_timeout_scope::build_gateway_policy(
                        routing_raw,
                        kernel_fb_ms,
                        idle_timeout_ms,
                    ),
                );
                let upstream_model = outbound
                    .payload
                    .model
                    .clone()
                    .unwrap_or_else(|| draft.effective_model().to_owned());
                let envelope_conv_id = outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|env| env.get("conversation_id"))
                    .and_then(Value::as_str)
                    .and_then(|s| session_id_for_log(Some(s)));
                let reasoning_effort = resolve_gemini_logged_reasoning_effort(
                    outbound.payload.generation_config.as_ref(),
                    None,
                    "",
                    "",
                    None,
                );
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&outbound.payload).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let response = self
                    .gemini_client()
                    .dispatch_turn(
                        vm_rec,
                        &mut outbound,
                        fb_timeout,
                        idle_timeout,
                        turn_binding,
                        turn_session,
                    )
                    .await;
                *hop_request_id = outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|e| e.get("request_id"))
                    .and_then(Value::as_str)
                    .and_then(correlation_id);
                let mut resp = response?;
                if resp.status == StatusCode::NOT_FOUND
                    && outbound.endpoint_path.ends_with("/responses/compact")
                {
                    // Rolling-upgrade fallback for older craggemini kernels lacking `/responses/compact`:
                    // `outbound` already carries `x-craggemini-compact: 1`, `x-craggemini-session-ephemeral: 1`,
                    // cleared tools, and the default compaction prompt.
                    let mut fallback = outbound;
                    let prefix = fallback
                        .endpoint_path
                        .trim_end_matches("/responses/compact");
                    fallback.endpoint_path = CompactString::new(format!("{prefix}/messages"));
                    let compact_fb_timeout = if let Some(d) = pre_commit_deadline {
                        let rem_ms = d
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .min(u64::MAX as u128) as u64;
                        if rem_ms == 0 {
                            return Err(UpstreamStreamError::new(
                                crate::error::UpstreamTransportKind::Timeout,
                                "upstream pre-commit deadline exceeded before compact fallback dispatch"
                                    .to_owned(),
                            )
                            .into());
                        }
                        fb_timeout.min(Duration::from_millis(rem_ms))
                    } else {
                        fb_timeout
                    };
                    let response = self
                        .gemini_client()
                        .dispatch_turn(
                            vm_rec,
                            &mut fallback,
                            compact_fb_timeout,
                            idle_timeout,
                            turn_binding,
                            turn_session,
                        )
                        .await;
                    *hop_request_id = fallback
                        .transport_envelope
                        .as_ref()
                        .and_then(|e| e.get("request_id"))
                        .and_then(Value::as_str)
                        .and_then(correlation_id);
                    resp = response?;
                }
                let mut dec = GeminiUpstreamEventDecoder::new(
                    Some(slot_ctx.account_id.clone()),
                    upstream_model.clone(),
                )
                .with_id_map(draft.id_map.clone());
                dec.observe_response_headers(&resp.headers);
                let outbound_session_id = dec
                    .provider_result_meta()
                    .conversation_id
                    .as_deref()
                    .and_then(|s| session_id_for_log(Some(s)))
                    .or(envelope_conv_id)
                    .or_else(|| {
                        resp.headers
                            .get("x-craggemini-conversation-id")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| session_id_for_log(Some(s)))
                    });
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id,
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide: None,
                    persona_mask: None,
                };
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::Gemini(resp.body),
                    AnyUpstreamDecoder::Gemini(Box::new(dec)),
                    attempt_meta,
                ))
            }
            TargetChannel::GoogleAiPlan => {
                let gap_client = self.google_ai_plan_client().ok_or_else(|| {
                    GatewayError::Upstream(
                        "Google AI Plan client is not initialized on FailoverRunner".to_owned(),
                    )
                })?;
                let gap_cfg = GoogleAiPlanConfig::from_routing_json(routing_raw);
                let outbound = GoogleInteractionsBuilder::new(gap_cfg.clone())
                    .fill(draft, slot_ctx)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let upstream_model = outbound.payload.model.clone();
                let reasoning_effort = outbound
                    .payload
                    .generation_config
                    .as_ref()
                    .and_then(|gc| gc.get("thinking_level"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let has_tools = !draft.tools().is_empty()
                    || outbound
                        .payload
                        .tools
                        .as_ref()
                        .is_some_and(|t| !t.is_empty());
                let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::to_value(&outbound.payload).ok(),
                    body_source: Some("gateway"),
                    headers: Some(flatten_headers_lowercase(&outbound.headers)),
                    cli_final_headers: None,
                });
                let resp = gap_client
                    .dispatch_interactions(
                        slot_ctx.slot_id.as_str(),
                        &outbound,
                        Some(&gap_cfg),
                        None,
                        Some(Duration::from_millis(gap_cfg.header_timeout_ms).min(fb_timeout)),
                        Some(Duration::from_millis(gap_cfg.stream_idle_timeout_ms)),
                    )
                    .await?;
                let dec = GoogleInteractionsUpstreamEventDecoder::new(upstream_model.clone())
                    .with_account_id(slot_ctx.account_id.clone());
                let attempt_meta = DispatchedAttemptMeta {
                    upstream_model,
                    outbound_session_id: session_id_for_log(fallback_session_seed),
                    actual_reasoning_effort: reasoning_effort,
                    has_tools,
                    outbound_capture,
                    effective_cache_ttl: None,
                    outbound_max_tokens: None,
                    persona_hide: None,
                    persona_mask: None,
                };
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::GoogleInteractions(Box::new(dec)),
                    attempt_meta,
                ))
            }
            TargetChannel::ApiDirect(proto) => {
                let ep = ep_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing ApiEndpointRecord for `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                match proto {
                    WireProtocol::Anthropic => {
                        let effective_requested_ttl = self.resolve_pinned_cache_ttl_for_attempt(
                            ctx,
                            draft,
                            inbound_val,
                            routing_raw,
                            fallback_session_seed,
                            resolved_cache_ttl,
                        );
                        let preserve_caller_body = ep
                            .body_policy
                            .as_ref()
                            .and_then(|v| {
                                v.as_str().or_else(|| v.get("mode").and_then(Value::as_str))
                            })
                            .is_some_and(|p| p.trim().eq_ignore_ascii_case("caller"));
                        let outbound = AnthropicApiDirectBuilder::default()
                            .with_cache_ttl(
                                proto_to_ir_cache_ttl(effective_requested_ttl),
                                !preserve_caller_body,
                            )
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let sent_cache_ttl = effective_api_direct_cache_ttl(
                            &outbound.payload,
                            effective_requested_ttl,
                        );
                        let upstream_model = outbound.payload.model.clone();
                        let outbound_session_id =
                            extract_session_id_from_anthropic_body(inbound_val)
                                .or_else(|| session_id_for_log(fallback_session_seed));
                        let reasoning_effort = resolve_anthropic_logged_reasoning_effort(
                            outbound.payload.output_config.as_ref(),
                            None,
                            outbound.payload.thinking.as_ref(),
                            None,
                            "",
                            None,
                        );
                        let has_tools = !draft.tools().is_empty()
                            || outbound
                                .payload
                                .tools
                                .as_ref()
                                .is_some_and(|t| !t.is_empty());
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let endpoint_path = outbound.endpoint_path.as_str();
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id,
                            actual_reasoning_effort: reasoning_effort,
                            has_tools,
                            outbound_capture,
                            effective_cache_ttl: Some(sent_cache_ttl),
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                        };
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                endpoint_path,
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Anthropic(
                                ClaudeUpstreamEventDecoder::with_account_id(
                                    slot_ctx.account_id.clone(),
                                ),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::OpenAiChat => {
                        let outbound =
                            OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
                                .fill(draft, slot_ctx)
                                .map_err(|e| {
                                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                        e.to_string(),
                                    ))
                                })?;
                        let upstream_model = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { model, .. }
                            | OpenAiApiDirectPayload::Responses { model, .. } => model.clone(),
                            OpenAiApiDirectPayload::StandardResponses(sr) => sr.model.clone(),
                        };
                        let reasoning_effort = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions {
                                reasoning_effort, ..
                            } => normalize_reasoning_effort(reasoning_effort.as_deref())
                                .map(str::to_owned),
                            OpenAiApiDirectPayload::Responses { reasoning, .. } => {
                                resolve_codex_logged_reasoning_effort(reasoning.as_ref(), None)
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                resolve_codex_logged_reasoning_effort(sr.reasoning.as_ref(), None)
                            }
                        };
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id: session_id_for_log(
                                draft
                                    .passthrough()
                                    .prompt_cache_key
                                    .as_deref()
                                    .or(fallback_session_seed),
                            ),
                            actual_reasoning_effort: reasoning_effort,
                            has_tools: !draft.tools().is_empty(),
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                        };
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::OpenAiChat(
                                OpenAiChatUpstreamEventDecoder::default(),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::OpenAiResponses => {
                        let instructions_kept =
                            gateway_platform::codex_oauth::should_keep_responses_instructions(
                                draft,
                            );
                        let outbound = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
                            .with_instructions_kept(instructions_kept)
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let upstream_model = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions { model, .. }
                            | OpenAiApiDirectPayload::Responses { model, .. } => model.clone(),
                            OpenAiApiDirectPayload::StandardResponses(sr) => sr.model.clone(),
                        };
                        let outbound_session_id = match &outbound.payload {
                            OpenAiApiDirectPayload::StandardResponses(sr) => session_id_for_log(
                                sr.prompt_cache_key
                                    .as_deref()
                                    .or(draft.passthrough().prompt_cache_key.as_deref())
                                    .or(fallback_session_seed),
                            ),
                            _ => session_id_for_log(
                                draft
                                    .passthrough()
                                    .prompt_cache_key
                                    .as_deref()
                                    .or(fallback_session_seed),
                            ),
                        };
                        let reasoning_effort = match &outbound.payload {
                            OpenAiApiDirectPayload::ChatCompletions {
                                reasoning_effort, ..
                            } => normalize_reasoning_effort(reasoning_effort.as_deref())
                                .map(str::to_owned),
                            OpenAiApiDirectPayload::Responses { reasoning, .. } => {
                                resolve_codex_logged_reasoning_effort(reasoning.as_ref(), None)
                            }
                            OpenAiApiDirectPayload::StandardResponses(sr) => {
                                resolve_codex_logged_reasoning_effort(sr.reasoning.as_ref(), None)
                            }
                        };
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id,
                            actual_reasoning_effort: reasoning_effort,
                            has_tools: !draft.tools().is_empty(),
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                        };
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model,
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Responses(
                                ResponsesUpstreamEventDecoder::default()
                                    .with_account_id(slot_ctx.account_id.clone()),
                            ),
                            attempt_meta,
                        ))
                    }
                    WireProtocol::Gemini => {
                        let outbound = GeminiApiDirectBuilder::with_model_map(ep.model_map.clone())
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let (parsed_ep, _, _) =
                            parse_gemini_endpoint_path(outbound.endpoint_path.as_str());
                        let upstream_model = parsed_ep
                            .default_model
                            .unwrap_or_else(|| draft.effective_model().to_owned());
                        let reasoning_effort = resolve_gemini_logged_reasoning_effort(
                            outbound.payload.generation_config.as_ref(),
                            None,
                            "",
                            "",
                            None,
                        );
                        let has_tools = !draft.tools().is_empty()
                            || outbound
                                .payload
                                .tools
                                .as_ref()
                                .is_some_and(|t| !t.is_empty());
                        let outbound_capture = capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice::<Value>(&body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: Some(flatten_headers_lowercase(&outbound.headers)),
                            cli_final_headers: None,
                        });
                        let attempt_meta = DispatchedAttemptMeta {
                            upstream_model: upstream_model.clone(),
                            outbound_session_id: session_id_for_log(fallback_session_seed),
                            actual_reasoning_effort: reasoning_effort,
                            has_tools,
                            outbound_capture,
                            effective_cache_ttl: None,
                            outbound_max_tokens: None,
                            persona_hide: None,
                            persona_mask: None,
                        };
                        let resp = self
                            .dispatch_api_direct_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                fb_timeout,
                                idle_timeout,
                                selected_sub_key,
                            )
                            .await?;
                        let dec = GeminiUpstreamEventDecoder::new(
                            Some(slot_ctx.account_id.clone()),
                            upstream_model,
                        )
                        .with_id_map(draft.id_map.clone());
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Gemini(Box::new(dec)),
                            attempt_meta,
                        ))
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_terminal_usage_with_debug(
        &self,
        ctx: &UnifiedRequestContext,
        row: UsageLogRow,
        log_cfg: ResolvedRequestLog,
        now_ms: u64,
        inbound_val: Option<&Value>,
        outbound_capture: Option<DebugOutboundCapture>,
        rendered: &RenderedClientResponse,
        attempt_row: Option<RequestAttemptRow>,
    ) {
        if log_cfg.is_debug() {
            let resp_cap = DebugResponseCapture::from_bytes(
                rendered.status.as_u16(),
                &rendered.headers,
                &rendered.body,
                log_cfg.max_debug_body_chars,
            );
            self.log_sink().enqueue_debug(build_request_debug_row(
                &row,
                DebugRecordInput {
                    log_cfg,
                    inbound_headers: &ctx.headers,
                    inbound_body: inbound_val,
                    outbound: outbound_capture,
                    response: Some(resp_cap),
                    hop_meta: None,
                },
            ));
        }
        if let Some(obs) = self.observability() {
            emit_sideband_observability(obs, &row, now_ms, inbound_val);
        }
        if let Some(attempt) = attempt_row {
            self.log_sink().enqueue_attempt(attempt);
        }
        self.log_sink().enqueue_usage(row);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_inbound_gate_log(
        &self,
        ctx: &UnifiedRequestContext,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_device_id: Option<&str>,
        started_at: Instant,
        inbound_body: &Value,
        rendered: &RenderedClientResponse,
        gate_fields: UsageLogRow,
    ) {
        if log_cfg.is_off() {
            return;
        }
        let now_ms = self.engine().now_ms();
        let row = UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: ctx.request_id.to_string(),
            created_at: crate::error::format_utc_rfc3339_ms(now_ms),
            log_mode: Some(log_cfg.as_str().to_owned()),
            method: Some(ctx.method.clone()),
            path: Some(ctx.path.clone()),
            protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
            model: (!facts.requested_model.is_empty()).then(|| facts.requested_model.clone()),
            requested_model: (!facts.requested_model.is_empty())
                .then(|| facts.requested_model.clone()),
            stream: Some(i32::from(facts.stream)),
            has_tools: Some(i32::from(inbound_body_has_tools(inbound_body))),
            status: Some(i32::from(rendered.status.as_u16())),
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            group_id: group_id_for_log(&ctx.api_key),
            rate_multiplier: Some(ctx.api_key.rate_multiplier),
            session_id: session_id_for_log(facts.session_key.as_deref()),
            inbound_device_id: session_id_for_log(effective_device_id),
            reasoning_effort: reasoning_effort_of_inbound(inbound_body).map(str::to_owned),
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent: ctx
                .headers
                .get(http::header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            ..gate_fields
        };
        self.enqueue_terminal_usage_with_debug(
            ctx,
            row,
            log_cfg,
            now_ms,
            Some(inbound_body),
            None,
            rendered,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_pre_dispatch_block_log(
        &self,
        ctx: &UnifiedRequestContext,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_pre_session_id: Option<&str>,
        effective_device_id: Option<&str>,
        gemini_ban_session_id: Option<&str>,
        started_at: Instant,
        inbound_body_json: &Value,
        err_code: &str,
        err_message: &str,
        rendered: &RenderedClientResponse,
        selected: Option<(&str, &str, i32, Option<&gateway_risk::AccountBlock>)>,
    ) {
        if log_cfg.is_off() {
            return;
        }
        let (via, final_state, stop_reason) = match err_code {
            "refusal_guard" => {
                let state = if is_session_block_refusal_message(err_message) {
                    "refusal_session"
                } else if err_message.contains("该设备此前已被封禁") {
                    "refusal_device"
                } else if err_message.contains("相似") {
                    "refusal_similar"
                } else {
                    "refusal_guard"
                };
                ("refusal-guard", state, Some("refusal"))
            }
            "distill_blocked" => ("distill-detect", "distill_blocked", Some("refusal")),
            "policy_blocked" => {
                let via = if err_message.contains("决策模型") {
                    "jev"
                } else {
                    "hard-regex"
                };
                (via, "policy_blocked", Some("refusal"))
            }
            _ => ("pre-dispatch", "rejected", None),
        };
        let now_ms = self.engine().now_ms();
        let user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let reasoning_effort = reasoning_effort_of_inbound(inbound_body_json).map(str::to_owned);
        let error_details = gemini_ban_session_id
            .filter(|s| s.starts_with("gemfp_"))
            .map(|sid| serde_json::json!({ "ban_session_id": sid }).to_string());
        let jev_state = (err_code == "policy_blocked" || err_code == "refusal_guard")
            .then(|| "blocked".to_owned());
        let mut row = UsageLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: ctx.request_id.to_string(),
            created_at: crate::error::format_utc_rfc3339_ms(now_ms),
            log_mode: Some(log_cfg.as_str().to_owned()),
            method: Some(ctx.method.clone()),
            path: Some(ctx.path.clone()),
            protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
            model: (!facts.requested_model.is_empty()).then(|| facts.requested_model.clone()),
            requested_model: (!facts.requested_model.is_empty())
                .then(|| facts.requested_model.clone()),
            stream: Some(i32::from(facts.stream)),
            has_tools: Some(i32::from(inbound_body_has_tools(inbound_body_json))),
            status: Some(rendered.status.as_u16() as i32),
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            group_id: group_id_for_log(&ctx.api_key),
            rate_multiplier: Some(ctx.api_key.rate_multiplier),
            via: Some(via.to_owned()),
            upstream_type: None,
            attempt_count: Some(0),
            final_state: Some(final_state.to_owned()),
            stop_reason: stop_reason.map(str::to_owned),
            error_code: Some(err_code.to_owned()),
            error_message: Some(err_message.to_owned()),
            error_details,
            jev_state,
            session_id: session_id_for_log(facts.session_key.as_deref()),
            scheduler_session_id: session_id_for_log(effective_pre_session_id),
            reasoning_effort,
            inbound_device_id: session_id_for_log(effective_device_id),
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent,
            ..UsageLogRow::default()
        };
        if let Some((vm_id, account_id, hops, block)) = selected {
            row.vm_id = Some(vm_id.to_owned());
            row.account_id = Some(account_id.to_owned());
            row.final_account_id = row.account_id.clone();
            row.attempt_count = Some(hops);
            if let Some(block) = block {
                row.via = block.via.clone().or(row.via);
                row.final_state = block.final_state.clone().or(row.final_state);
                row.intercept = block.intercept.clone();
            }
        }
        let inbound_ref = if log_cfg.is_debug() || self.observability().is_some() {
            Some(inbound_body_json)
        } else {
            None
        };
        self.enqueue_terminal_usage_with_debug(
            ctx,
            row,
            log_cfg,
            now_ms,
            inbound_ref,
            None,
            rendered,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_upstream_refusal_bounded(
        &self,
        principal: RiskPrincipal,
        request_id: String,
        http_status: u16,
        error_code: Option<String>,
        err_text: String,
        stop_reason: Option<&'static str>,
        is_auto_mode_classifier: bool,
        deadline: Instant,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Option<gateway_store::BanRecord> {
        if is_auto_mode_classifier {
            return None;
        }
        let pre_dispatch = Arc::clone(self.pre_dispatch());
        let req_id_log = request_id.clone();
        let mut risk_task = tokio::spawn(async move {
            let _inflight = inflight_token;
            pre_dispatch
                .record_upstream_400_refusal_or_session_ban(
                    &principal,
                    request_id.as_str(),
                    http_status,
                    error_code.as_deref(),
                    err_text.as_str(),
                    stop_reason,
                )
                .await
                .ok()
                .flatten()
        });
        const MAX_PRE_RESPONSE_RISK_WAIT_MS: u64 = 500;
        let risk_wait_until = std::cmp::min(
            tokio::time::Instant::from_std(deadline),
            tokio::time::Instant::now() + Duration::from_millis(MAX_PRE_RESPONSE_RISK_WAIT_MS),
        );
        if tokio::time::Instant::now() < risk_wait_until {
            match tokio::time::timeout_at(risk_wait_until, &mut risk_task).await {
                // Recorded in time: surface the ban record so 400 client copy keeps the
                // authoritative scope/expiry (`refusal_guard`, #9ac3d1f9d).
                Ok(joined) => joined.ok().flatten(),
                Err(_) => {
                    tracing::warn!(
                        request_id = %req_id_log,
                        status = http_status,
                        "timed out recording upstream refusal to risk store within pre-commit deadline; continuing in background"
                    );
                    None
                }
            }
        } else {
            tracing::warn!(
                request_id = %req_id_log,
                status = http_status,
                "pre-commit deadline already reached before upstream refusal risk record; continuing in background"
            );
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn remember_vm2_upstream_refusal_bounded(
        &self,
        inbound_json: Value,
        headers: BTreeMap<String, String>,
        request_id: String,
        http_status: u16,
        error_code: Option<String>,
        error_message: String,
        stop_reason: Option<&'static str>,
        device_trusted: bool,
        is_auto_mode_classifier: bool,
        deadline: Instant,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) {
        if is_auto_mode_classifier {
            return;
        }
        let pre_dispatch = Arc::clone(self.pre_dispatch());
        let mut task = tokio::spawn(async move {
            let _inflight = inflight_token;
            let _ = pre_dispatch
                .remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
                    inbound_json: &inbound_json,
                    headers: &headers,
                    request_id: request_id.as_str(),
                    http_status,
                    error_code: error_code.as_deref(),
                    error_message: error_message.as_str(),
                    stop_reason,
                    device_trusted,
                    is_auto_mode_classifier,
                })
                .await;
        });
        const MAX_VM2_REFUSAL_WAIT_MS: u64 = 500;
        let wait_until = std::cmp::min(
            tokio::time::Instant::from_std(deadline),
            tokio::time::Instant::now() + Duration::from_millis(MAX_VM2_REFUSAL_WAIT_MS),
        );
        if tokio::time::Instant::now() < wait_until {
            let _ = tokio::time::timeout_at(wait_until, &mut task).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_and_render_gemini_429_stop_loss(
        &self,
        inbound_proto: WireProtocol,
        ctx: &UnifiedRequestContext,
        session_id: Option<CompactString>,
        device_id: Option<CompactString>,
        ban_model: &str,
        prefix_seed: &str,
        http_status: u16,
        error_code: Option<&str>,
        error_text: &str,
        deadline: Instant,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        log_ctx: Gemini429StopLossLogCtx<'_>,
    ) -> RenderedClientResponse {
        let principal =
            RiskPrincipal::for_api_key(&ctx.api_key, session_id, device_id, ctx.client_ip.clone());
        let is_res_exhausted =
            is_gemini_resource_exhausted_429(http_status, error_code, error_text);
        let pre_dispatch = Arc::clone(self.pre_dispatch());
        let principal_bg = principal.clone();
        let req_id_bg = ctx.request_id.to_string();
        let ban_model_bg = ban_model.to_owned();
        let prefix_seed_bg = prefix_seed.to_owned();
        let mut ban_task = tokio::spawn(async move {
            let _inflight = inflight_token;
            pre_dispatch
                .record_gemini_429_session_ban(
                    &principal_bg,
                    req_id_bg.as_str(),
                    ban_model_bg.as_str(),
                    prefix_seed_bg.as_str(),
                    is_res_exhausted,
                )
                .await
        });
        const MAX_PRE_RESPONSE_RISK_WAIT_MS: u64 = 500;
        let risk_wait_until = std::cmp::min(
            tokio::time::Instant::from_std(deadline),
            tokio::time::Instant::now() + Duration::from_millis(MAX_PRE_RESPONSE_RISK_WAIT_MS),
        );
        let ban_written = if tokio::time::Instant::now() < risk_wait_until {
            match tokio::time::timeout_at(risk_wait_until, &mut ban_task).await {
                Ok(Ok(Ok(Some(_)))) => true,
                Ok(_) => false,
                Err(_) => {
                    tracing::warn!(
                        request_id = %ctx.request_id,
                        "timed out recording gemini 429 session ban within pre-commit deadline; continuing in background"
                    );
                    false
                }
            }
        } else {
            tracing::warn!(
                request_id = %ctx.request_id,
                "pre-commit deadline already reached before gemini 429 session ban; continuing in background"
            );
            false
        };

        let gemini_block_msg = self.pre_dispatch().gemini_429_client_message();
        let err = CanonicalStreamError {
            code: CompactString::const_new("refusal_guard"),
            message: gemini_block_msg.clone(),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        };
        let rendered = with_no_retry_header(write_error_as(inbound_proto, &err));

        if !log_ctx.log_cfg.is_off() {
            let now_ms = self.engine().now_ms();
            let upstream_status_i32 = i32::from(if http_status == 0 { 429 } else { http_status });
            let final_state = if ban_written {
                "refusal_session"
            } else {
                "refusal_guard"
            };
            let upstream_reason = if is_res_exhausted {
                GEMINI_429_REFUSAL_REASON
            } else {
                GEMINI_429_SESSION_REASON
            };
            let upstream_type = extract_upstream_error_type(error_text);
            let upstream_snippet: String = error_text.chars().take(512).collect();
            let mut details_map = serde_json::Map::new();
            details_map.insert(
                "risk_upstream_reason".to_owned(),
                serde_json::json!(upstream_reason),
            );
            details_map.insert(
                "upstream_status".to_owned(),
                serde_json::json!(upstream_status_i32),
            );
            details_map.insert(
                "upstream_error_code".to_owned(),
                serde_json::json!(error_code),
            );
            details_map.insert(
                "upstream_message".to_owned(),
                serde_json::json!(upstream_snippet),
            );
            details_map.insert(
                "ban_session_id".to_owned(),
                serde_json::json!(principal.session_id.as_deref()),
            );
            insert_gemini_429_flavour_details(
                &mut details_map,
                http_status,
                error_code,
                error_text,
            );
            let details_json = serde_json::to_string(&Value::Object(details_map)).ok();
            let user_agent = ctx
                .headers
                .get(http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let inbound_val = if log_ctx.log_cfg.is_debug() || self.observability().is_some() {
                log_ctx.inbound.raw_json()
            } else {
                None
            };
            let row = UsageLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                request_id: ctx.request_id.to_string(),
                created_at: crate::error::format_utc_rfc3339_ms(now_ms),
                log_mode: Some(log_ctx.log_cfg.as_str().to_owned()),
                method: Some(ctx.method.clone()),
                path: Some(ctx.path.clone()),
                protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
                model: (!log_ctx.facts.requested_model.is_empty())
                    .then(|| log_ctx.facts.requested_model.clone()),
                requested_model: (!log_ctx.facts.requested_model.is_empty())
                    .then(|| log_ctx.facts.requested_model.clone()),
                upstream_model: Some(log_ctx.upstream_model.to_owned()),
                model_mismatch: compute_model_mismatch(
                    &log_ctx.facts.requested_model,
                    log_ctx.upstream_model,
                ),
                stream: Some(i32::from(log_ctx.facts.stream)),
                has_tools: Some(i32::from(log_ctx.has_tools)),
                status: Some(rendered.status.as_u16() as i32),
                upstream_status: Some(upstream_status_i32),
                duration_ms: Some(log_ctx.started_at.elapsed().as_millis() as i64),
                api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
                api_key_id: Some(ctx.api_key.id.to_string()),
                user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
                vm_owner_user_id: self
                    .engine()
                    .resolve_vm_owner_user_id(Some(log_ctx.logged_vm_id)),
                group_id: group_id_for_log(&ctx.api_key),
                rate_multiplier: Some(ctx.api_key.rate_multiplier),
                vm_id: Some(log_ctx.logged_vm_id.to_owned()),
                account_id: Some(log_ctx.account_id.to_owned()),
                final_account_id: Some(log_ctx.account_id.to_owned()),
                usage_account_id: Some(log_ctx.logged_usage_account_id.to_owned()),
                attempt_count: Some(log_ctx.attempt_idx as i32),
                via: Some(target_channel_via(log_ctx.target_channel).to_owned()),
                upstream_type: upstream_type.clone(),
                final_state: Some(final_state.to_owned()),
                stop_reason: Some("refusal".to_owned()),
                error_code: Some("refusal_guard".to_owned()),
                error_message: Some(gemini_block_msg),
                error_details: details_json.clone(),
                session_id: session_id_for_log(log_ctx.facts.session_key.as_deref()),
                outbound_session_id: session_id_for_log(log_ctx.outbound_session_id),
                scheduler_session_id: session_id_for_log(log_ctx.scheduler_session_id),
                reasoning_effort: log_ctx.reasoning_effort.map(str::to_owned),
                inbound_device_id: session_id_for_log(principal.device_id.as_deref()),
                ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
                user_agent,
                ..UsageLogRow::default()
            };
            let attempt_row = RequestAttemptRow {
                request_id: ctx.request_id.to_string(),
                attempt_no: log_ctx.total_hops.max(1) as i32,
                vm_id: Some(log_ctx.vm_id.to_owned()),
                account_id: Some(log_ctx.account_id.to_owned()),
                model: (!log_ctx.facts.requested_model.is_empty())
                    .then(|| log_ctx.facts.requested_model.clone()),

                started_at: Some(crate::error::format_utc_rfc3339_ms(log_ctx.hop_started_ms)),
                completed_at: Some(crate::error::format_utc_rfc3339_ms(now_ms)),
                upstream_status: Some(upstream_status_i32),
                error_scope: Some("request".to_owned()),
                action: Some("stop".to_owned()),
                downstream_committed: Some(0),
                terminal_state: Some(final_state.to_owned()),
                latency_ms: Some(log_ctx.hop_started_at.elapsed().as_millis() as i64),
                queue_wait_ms: log_ctx.queue_wait_ms,
                scheduling_ms: log_ctx.scheduling_ms,
                error_code: Some("refusal_guard".to_owned()),
                upstream_type,
                error_details_json: details_json,
                ..log_ctx.diagnostics.row()
            };
            self.enqueue_terminal_usage_with_debug(
                ctx,
                row,
                log_ctx.log_cfg,
                now_ms,
                inbound_val,
                log_ctx.outbound_capture,
                &rendered,
                Some(attempt_row),
            );
        }

        rendered
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_unified_usage_and_billing(
        &self,
        ctx: &UnifiedRequestContext,
        inbound_json: Option<&Value>,
        req_model: &str,
        up_model: &str,
        slot_id: &str,
        account_id: &str,
        target_channel: TargetChannel,
        usage: &FlatUsage,
        extra_billing: &ExtraBillingUsage,
        stream: bool,
        cache_ttl: Option<ProtoCacheTtl>,
        fast_mode: bool,
        service_tier: Option<&str>,
        duration_ms: i64,
        jev_state: Option<&str>,
        deadline: Instant,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
        meta: UnifiedUsageLogMeta,
    ) {
        record_usage_and_billing_impl(
            Some(self.engine().as_ref()),
            self.auth_store(),
            self.log_sink(),
            self.price_catalog(),
            self.observability(),
            ctx,
            inbound_json,
            req_model,
            up_model,
            slot_id,
            account_id,
            target_channel,
            usage,
            extra_billing,
            stream,
            cache_ttl,
            fast_mode,
            service_tier,
            duration_ms,
            jev_state,
            meta,
            Some((deadline, inflight_token)),
        )
        .await;
    }
}

fn insert_gemini_429_flavour_details(
    map: &mut serde_json::Map<String, Value>,
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> bool {
    let Some(flavour) = gemini_429_flavour_details(http_status, error_code, error_text) else {
        return false;
    };
    map.insert(
        "gemini_429_kind".to_owned(),
        Value::String(flavour.kind.as_str().to_owned()),
    );
    if let Some(status_text) = flavour.upstream_status_text {
        map.insert(
            "gemini_429_upstream_status_text".to_owned(),
            Value::String(status_text),
        );
    }
    if let Some(msg) = flavour.upstream_message {
        map.insert("gemini_429_upstream_message".to_owned(), Value::String(msg));
    }
    true
}

fn gemini_429_flavour_details_json(
    attempt_details: &mut serde_json::Map<String, Value>,
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> Option<String> {
    let mut map = serde_json::Map::new();
    if !insert_gemini_429_flavour_details(&mut map, http_status, error_code, error_text) {
        return None;
    }
    attempt_details.extend(map.clone());
    Some(Value::Object(map).to_string())
}

/// Rolling-compat `body.crag_*` capabilities for a Claude slot: the record's own capability
/// lists plus the scheduler's live `runtime_capabilities` (kernel `/health` cache and installed
/// CRAG manifest pushed by control-plane telemetry). Unknown stays fail-safe (no `crag_*`).
pub(crate) fn vm_crag_body_caps(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> gateway_store::CragBodyCaps {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return gateway_store::CragBodyCaps::default();
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => vm.crag_body_caps_with_runtime(&rt.inner.lock().runtime_capabilities),
        None => vm.crag_body_caps(),
    }
}

/// True when this slot is a CRAG kernel advertising `caller_cwd` or
/// `caller_cwd_env_passthrough_v1` in record or live scheduler runtime capabilities.
pub(crate) fn vm_accepts_caller_cwd(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => vm.accepts_caller_cwd_with_runtime(&rt.inner.lock().runtime_capabilities),
        None => vm.accepts_caller_cwd(),
    }
}

/// True when this slot is a CRAG kernel advertising `request_cache_ttl_none` in record or live
/// scheduler runtime capabilities (safe to dispatch `cache_ttl: "none"`; #4129).
pub(crate) fn vm_supports_request_cache_ttl_none(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => {
            vm.supports_request_cache_ttl_none_with_runtime(&rt.inner.lock().runtime_capabilities)
        }
        None => vm.supports_request_cache_ttl_none_with_runtime(&BTreeMap::new()),
    }
}

/// True when this slot is a CRAG kernel advertising `crag_count_tokens_prompt_spec_v1` in
/// record or live scheduler runtime capabilities (safe to omit hardcoded `system` on
/// `/internal/v1/messages/count_tokens` and delegate system assembly to CRAG).
pub(crate) fn vm_supports_count_tokens_prompt_spec(
    engine: &SchedulerEngine,
    vm: &gateway_store::VmRuntimeRecord,
) -> bool {
    if !vm.dataplane.eq_ignore_ascii_case("crag") {
        return false;
    }
    let snap = engine.config_snapshot();
    match snap.get_node_rt(vm.node_key.as_str()) {
        Some(rt) => {
            vm.supports_count_tokens_prompt_spec_with_runtime(&rt.inner.lock().runtime_capabilities)
        }
        None => vm.supports_count_tokens_prompt_spec(),
    }
}

fn resolve_target_channel(
    node_type: NodeType,
    inbound_proto: WireProtocol,
    vm: Option<&gateway_store::VmRuntimeRecord>,
    ep: Option<&ApiEndpointRecord>,
) -> TargetChannel {
    match node_type {
        NodeType::ClaudeVm => {
            if vm.is_some_and(|v| v.dataplane.eq_ignore_ascii_case("shm")) {
                TargetChannel::CcNativeShm
            } else {
                TargetChannel::CcNativeCrag
            }
        }
        NodeType::CodexVm => TargetChannel::CodexOAuth,
        NodeType::GeminiEnv => TargetChannel::GeminiCrag,
        NodeType::ApiEndpoint => {
            let p = ep
                .map(|e| e.protocol.to_ascii_lowercase())
                .unwrap_or_default();
            if p.contains("gemini") || p.contains("google") {
                TargetChannel::ApiDirect(WireProtocol::Gemini)
            } else if p.contains("responses") {
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
            } else if p.contains("openai") || p.contains("chat") {
                if inbound_proto == WireProtocol::OpenAiResponses && p == "openai_auto" {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
                } else {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                }
            } else {
                TargetChannel::ApiDirect(WireProtocol::Anthropic)
            }
        }
    }
}

fn responses_output_started(decoder: &AnyUpstreamDecoder) -> bool {
    matches!(decoder, AnyUpstreamDecoder::Responses(d) if d.has_started_output())
}

async fn hold_until_first_stream_commit(
    diagnostics: &mut AttemptDiagnostics,
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    upstream_model: &str,
    deadline: Instant,
) -> Result<(Vec<FlatStreamEvent>, bool, Utf8SseFrameDecoder, Vec<u8>), CanonicalStreamError> {
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    if !upstream_is_sse && !decoder.is_gemini() {
        // Upstream returned a full JSON response instead of SSE (e.g. non-streaming mock):
        // decode once into canonical events and deliver immediately.
        let bytes = tokio::time::timeout_at(
            tokio_deadline,
            up_stream.collect_bounded(MAX_UPSTREAM_JSON_BYTES),
        )
        .await
        .map_err(|_| CanonicalStreamError {
            code: CompactString::const_new("upstream_timeout"),
            message: "upstream pre-commit deadline exceeded".to_owned(),
            status: 504,
            retryable: true,
            is_context_length_exceeded: false,
        })?
        .map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_stream_error"),
            message: e.to_string(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        })?;
        let decode_err = |message: String| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message,
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        };
        let body = serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| decode_err(DecodeError::from(e).to_string()))?;
        diagnostics.observe_body(&body);
        let evs = decode_upstream_json_events(decoder, &body, upstream_model)
            .map_err(|e| decode_err(e.to_string()))?;
        return Ok((evs, true, new_upstream_sse_framer(), Vec::new()));
    }

    let mut framer = new_upstream_sse_framer();
    let mut utf8_rem = Vec::new();
    let mut buffered = Vec::new();

    loop {
        let next_chunk = match tokio::time::timeout_at(tokio_deadline, up_stream.next_chunk()).await
        {
            Ok(opt) => opt,
            Err(_) => {
                return Err(CanonicalStreamError {
                    code: CompactString::const_new("upstream_timeout"),
                    message: "upstream pre-commit deadline exceeded".to_owned(),
                    status: 504,
                    retryable: true,
                    is_context_length_exceeded: false,
                });
            }
        };
        match next_chunk {
            Some(Ok(chunk)) => {
                if upstream_is_sse {
                    let batch = framer
                        .push_events(&chunk)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: true,
                            is_context_length_exceeded: false,
                        })?;
                    for (ev_name, data) in batch {
                        diagnostics.observe_frame(ev_name.as_deref(), &data);
                        decoder
                            .decode_chunk(ev_name.as_deref(), &data, &mut buffered)
                            .map_err(|e| CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: !responses_output_started(decoder),
                                is_context_length_exceeded: false,
                            })?;
                    }
                } else {
                    utf8_rem.extend_from_slice(&chunk);
                    let valid_len = valid_utf8_prefix_len(&utf8_rem);
                    if valid_len > 0 {
                        let s = std::str::from_utf8(&utf8_rem[..valid_len])
                            .unwrap()
                            .to_owned();
                        utf8_rem.drain(..valid_len);
                        decoder.decode_chunk(None, &s, &mut buffered).map_err(|e| {
                            CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            }
                        })?;
                    }
                }

                // Drain the whole batch before handing off. A hosted tool can start and
                // fail in the same chunk without producing a single flat content event.
                if responses_output_started(decoder) {
                    return Ok((buffered, false, framer, utf8_rem));
                }

                // Errors before content still go through the normal retry policy.
                if let Some(FlatStreamEvent::Error(err)) = buffered
                    .iter()
                    .find(|e| matches!(e, FlatStreamEvent::Error(_)))
                {
                    if buffered.iter().all(|e| {
                        matches!(
                            e,
                            FlatStreamEvent::MessageStart { .. }
                                | FlatStreamEvent::KeepAlive
                                | FlatStreamEvent::Error(_)
                        )
                    }) {
                        if let UnifiedRawStream::Gemini(body) = up_stream {
                            body.complete().await;
                        }
                        return Err(err.clone());
                    }
                }

                // Responses opening frames also emit MessageStart. Keep it buffered
                // until the decoder sees actual progress or a terminal event.
                let has_meaningful = !matches!(decoder, AnyUpstreamDecoder::Responses(_))
                    && buffered
                        .iter()
                        .any(|e| !matches!(e, FlatStreamEvent::KeepAlive));
                if has_meaningful {
                    return Ok((buffered, false, framer, utf8_rem));
                }
            }
            Some(Err(e)) => {
                return Err(CanonicalStreamError {
                    code: CompactString::const_new("upstream_precommit_disconnect"),
                    message: e.to_string(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                });
            }
            None => {
                if upstream_is_sse {
                    if let Some((ev_name, data)) = framer.finish_events() {
                        diagnostics.observe_frame(ev_name.as_deref(), &data);
                        decoder
                            .decode_chunk(ev_name.as_deref(), &data, &mut buffered)
                            .map_err(|e| CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: !responses_output_started(decoder),
                                is_context_length_exceeded: false,
                            })?;
                    }
                }
                decoder
                    .finish(&mut buffered)
                    .map_err(|e| CanonicalStreamError {
                        code: CompactString::const_new("upstream_truncated_empty"),
                        message: e.to_string(),
                        status: 502,
                        retryable: !responses_output_started(decoder),
                        is_context_length_exceeded: false,
                    })?;
                if let Some(FlatStreamEvent::Error(err)) = buffered
                    .iter()
                    .find(|e| matches!(e, FlatStreamEvent::Error(_)))
                {
                    if buffered.iter().all(|e| {
                        matches!(
                            e,
                            FlatStreamEvent::MessageStart { .. }
                                | FlatStreamEvent::KeepAlive
                                | FlatStreamEvent::Error(_)
                        )
                    }) {
                        return Err(err.clone());
                    }
                }
                if buffered.is_empty() {
                    return Err(CanonicalStreamError {
                        code: CompactString::const_new("upstream_empty_stream"),
                        message: "Upstream closed stream with zero events".to_owned(),
                        status: 502,
                        retryable: true,
                        is_context_length_exceeded: false,
                    });
                }
                return Ok((buffered, true, framer, utf8_rem));
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ExtraBillingUsage {
    web_search_requests: u32,
    advisor_usage: Vec<AdvisorIterationUsage>,
    advisor_usage_json: Option<String>,
    image: Option<ImageUsageInput>,
    image_usage_json: Option<String>,
    stop_details_category: Option<String>,
}

impl ExtraBillingUsage {
    fn maybe_merge_raw_str(&mut self, data: &str) {
        if !data.contains("web_search_requests")
            && !data.contains("iterations")
            && !data.contains("image_gen")
            && !data.contains("stop_details")
        {
            return;
        }
        if let Ok(val) = serde_json::from_str::<Value>(data) {
            self.merge_from_json(&val);
        }
    }

    fn merge_from_json(&mut self, val: &Value) {
        let stop_cat = val
            .get("delta")
            .and_then(|d| d.get("stop_details"))
            .and_then(|s| s.get("category"))
            .and_then(Value::as_str)
            .or_else(|| {
                val.get("stop_details")
                    .and_then(|s| s.get("category"))
                    .and_then(Value::as_str)
            })
            .or_else(|| {
                val.get("message")
                    .and_then(|m| m.get("stop_details"))
                    .and_then(|s| s.get("category"))
                    .and_then(Value::as_str)
            });
        if let Some(cat) = stop_cat.map(str::trim).filter(|s| !s.is_empty()) {
            self.stop_details_category = Some(cat.to_owned());
        }
        let usage_obj = val
            .get("usage")
            .or_else(|| val.get("message").and_then(|m| m.get("usage")))
            .or_else(|| val.get("response").and_then(|r| r.get("usage")));
        if let Some(u) = usage_obj {
            if let Some(ws) = u
                .get("server_tool_use")
                .and_then(|s| s.get("web_search_requests"))
                .and_then(Value::as_u64)
            {
                self.web_search_requests =
                    self.web_search_requests.max(ws.min(u32::MAX as u64) as u32);
            }
            let adv = advisor_usage_from_iterations_json(u);
            if !adv.is_empty() {
                self.advisor_usage_json = serde_json::to_string(&adv).ok();
                self.advisor_usage = adv;
            }
        }
        if let Some(ig) = val.get("tool_usage").and_then(|t| t.get("image_gen")) {
            self.image_usage_json = serde_json::to_string(ig).ok();
            self.image = Some(ImageUsageInput::from_usage_json(ig, None, false));
        }
    }
}

/// Returns `true` when an SSE frame carries substantive provider generation progress
/// (as opposed to stream-open stubs or keepalive pings). Used by non-streaming SSE
/// assembly so active long responses past the 55s pre-commit deadline switch to the
/// per-progress `stream_idle_timeout_ms`, while pre-commit ping-only stalls still fail
/// fast at `total_retry_deadline_ms`.
fn sse_frame_is_substantive_progress(
    ev_name: Option<&str>,
    data: &str,
    accept_start: bool,
) -> bool {
    let ev = ev_name.map(str::trim).unwrap_or("");
    let metadata = |kind: &str| {
        [
            "ping",
            "keepalive",
            "response.created",
            "response.in_progress",
            "response.queued",
            "response.keepalive",
            "response.metadata",
            "codex.response.metadata",
            "codex.rate_limits",
            "response.rate_limits",
            "rate_limits",
            "rate_limits.updated",
        ]
        .iter()
        .any(|name| kind.eq_ignore_ascii_case(name))
    };
    if metadata(ev) {
        return false;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or(ev);
    if obj.is_empty() || metadata(ty) {
        return false;
    }
    if ev.eq_ignore_ascii_case("message_start") || ty.eq_ignore_ascii_case("message_start") {
        return accept_start
            && ty.eq_ignore_ascii_case("message_start")
            && obj
                .get("message")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty());
    }
    if ty.starts_with("response.") && ty.ends_with(".delta") {
        return obj
            .get("delta")
            .is_some_and(|d| !d.is_null() && d.as_str() != Some(""));
    }
    if ty == "content_block_delta" {
        return obj
            .get("delta")
            .and_then(Value::as_object)
            .is_some_and(|delta| {
                delta.iter().any(|(key, value)| {
                    key != "type" && !value.is_null() && value.as_str() != Some("")
                })
            });
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn collect_full_response_from_upstream(
    diagnostics: &mut AttemptDiagnostics,
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    upstream_model: &str,
    id_map: &AttemptIdMap,
    limiter: &mut Option<ClientOutputLimiter>,
    mut collection: SseCollectionDeadline,
) -> Result<
    (
        CollectedFlatResponse,
        Option<CompactString>,
        ExtraBillingUsage,
    ),
    CanonicalStreamError,
> {
    let mut extra_billing = ExtraBillingUsage::default();
    let mut json_usage_iterations: Option<Vec<Value>> = None;
    let mut restorer = SseRedactionRestorer::new();
    let mut collector = FlatResultCollector::new();
    let mut explicit_stream_err: Option<CanonicalStreamError> = None;

    let push_batch = |events: Vec<FlatStreamEvent>,
                      restorer: &mut SseRedactionRestorer,
                      limiter: &mut Option<ClientOutputLimiter>,
                      collector: &mut FlatResultCollector,
                      explicit_stream_err: &mut Option<CanonicalStreamError>| {
        for mut ev in events {
            if limiter
                .as_ref()
                .is_some_and(ClientOutputLimiter::is_triggered)
            {
                break;
            }
            let mut pre_flushed = Vec::new();
            restorer.restore_stream_event(&mut ev, id_map, &mut pre_flushed);
            if let Some(lim) = limiter.as_mut() {
                let mut filtered = Vec::new();
                for pf in pre_flushed {
                    lim.push_event(pf, &mut filtered);
                }
                lim.push_event(ev, &mut filtered);
                for fev in filtered {
                    if let FlatStreamEvent::Error(ref ce) = fev {
                        *explicit_stream_err = Some(ce.clone());
                    }
                    collector.push(fev);
                }
                if lim.is_triggered() {
                    break;
                }
            } else {
                for pf in pre_flushed {
                    collector.push(pf);
                }
                if let FlatStreamEvent::Error(ref ce) = ev {
                    *explicit_stream_err = Some(ce.clone());
                }
                collector.push(ev);
            }
        }
    };

    let json_service_tier = if !upstream_is_sse && !decoder.is_gemini() {
        let bytes = tokio::time::timeout_at(
            collection.at,
            up_stream.collect_bounded(MAX_UPSTREAM_JSON_BYTES),
        )
        .await
        .map_err(|_| collection.timeout())?
        .map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_stream_error"),
            message: e.to_string(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        })?;
        let decode_err = |message: String| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message,
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        };
        let val = serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| decode_err(DecodeError::from(e).to_string()))?;
        diagnostics.observe_body(&val);
        extra_billing.merge_from_json(&val);
        if let Some(iters) = val
            .get("usage")
            .and_then(|u| u.get("iterations"))
            .and_then(Value::as_array)
        {
            if !iters.is_empty() {
                json_usage_iterations = Some(iters.clone());
            }
        }
        let evs = decode_upstream_json_events(decoder, &val, upstream_model)
            .map_err(|e| decode_err(e.to_string()))?;
        push_batch(
            evs,
            &mut restorer,
            limiter,
            &mut collector,
            &mut explicit_stream_err,
        );
        decoder.upstream_service_tier()
    } else {
        let mut framer = new_upstream_sse_framer();
        let mut utf8_rem = Vec::new();
        let mut total_sse_bytes: usize = 0;
        loop {
            let chunk_res =
                match tokio::time::timeout_at(collection.at, up_stream.next_chunk()).await {
                    Ok(Some(res)) => res,
                    Ok(None) => break,
                    Err(_) => return Err(collection.timeout()),
                };
            let chunk = chunk_res.map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_truncated"),
                message: e.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            })?;
            total_sse_bytes = total_sse_bytes.saturating_add(chunk.len());
            if total_sse_bytes > MAX_UPSTREAM_JSON_BYTES {
                return Err(CanonicalStreamError {
                    code: CompactString::const_new("upstream_response_too_large"),
                    message: format!(
                        "upstream non-streaming SSE response exceeded {MAX_UPSTREAM_JSON_BYTES} bytes"
                    ),
                    status: 502,
                    retryable: false,
                    is_context_length_exceeded: false,
                });
            }
            let mut evs = Vec::new();
            if upstream_is_sse {
                let batch = framer
                    .push_events(&chunk)
                    .map_err(|e| CanonicalStreamError {
                        code: CompactString::const_new("upstream_response_too_large"),
                        message: e.to_string(),
                        status: 502,
                        retryable: false,
                        is_context_length_exceeded: false,
                    })?;
                collection.observe_sse(&batch);
                for (ev_name, data) in batch {
                    diagnostics.observe_frame(ev_name.as_deref(), &data);
                    extra_billing.maybe_merge_raw_str(&data);
                    decoder
                        .decode_chunk(ev_name.as_deref(), &data, &mut evs)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        })?;
                }
            } else {
                utf8_rem.extend_from_slice(&chunk);
                let valid_len = valid_utf8_prefix_len(&utf8_rem);
                if valid_len > 0 {
                    let s = std::str::from_utf8(&utf8_rem[..valid_len])
                        .unwrap()
                        .to_owned();
                    utf8_rem.drain(..valid_len);
                    decoder
                        .decode_chunk(None, &s, &mut evs)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        })?;
                }
                if evs.iter().any(|e| {
                    !matches!(
                        e,
                        FlatStreamEvent::MessageStart { .. } | FlatStreamEvent::KeepAlive
                    )
                }) {
                    collection.progress();
                }
            }
            push_batch(
                evs,
                &mut restorer,
                limiter,
                &mut collector,
                &mut explicit_stream_err,
            );
            if limiter
                .as_ref()
                .is_some_and(ClientOutputLimiter::is_triggered)
            {
                break;
            }
        }
        if !limiter
            .as_ref()
            .is_some_and(ClientOutputLimiter::is_triggered)
        {
            let mut tail_evs = Vec::new();
            if upstream_is_sse {
                if let Some((ev_name, data)) = framer.finish_events() {
                    diagnostics.observe_frame(ev_name.as_deref(), &data);
                    extra_billing.maybe_merge_raw_str(&data);
                    decoder
                        .decode_chunk(ev_name.as_deref(), &data, &mut tail_evs)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        })?;
                }
            }
            decoder
                .finish(&mut tail_evs)
                .map_err(|e| CanonicalStreamError {
                    code: CompactString::const_new("upstream_truncated"),
                    message: e.to_string(),
                    status: 502,
                    retryable: false,
                    is_context_length_exceeded: false,
                })?;
            push_batch(
                tail_evs,
                &mut restorer,
                limiter,
                &mut collector,
                &mut explicit_stream_err,
            );
        }
        decoder.upstream_service_tier()
    };

    collector.set_usage_iterations(
        json_usage_iterations.or_else(|| decoder.usage_iterations().map(|s| s.to_vec())),
    );
    if !limiter
        .as_ref()
        .is_some_and(ClientOutputLimiter::is_triggered)
    {
        let mut eof_flushed = Vec::new();
        restorer.flush_remaining(id_map, &mut eof_flushed);
        if let Some(lim) = limiter.as_mut() {
            let mut filtered = Vec::new();
            for pf in eof_flushed {
                lim.push_event(pf, &mut filtered);
            }
            lim.flush_eof(&mut filtered);
            for fev in filtered {
                collector.push(fev);
            }
        } else {
            for pf in eof_flushed {
                collector.push(pf);
            }
        }
    }

    let collected = collector.finish().map_err(|ir_err| {
        if let Some(ce) = explicit_stream_err {
            return ce;
        }
        match ir_err {
            gateway_ir::IrError::StreamError {
                code,
                message,
                status,
            } => CanonicalStreamError {
                is_context_length_exceeded: is_context_length_exceeded_message(&message),
                code,
                message,
                status,
                retryable: matches!(status, 429 | 500 | 503 | 504 | 529),
            },
            other => CanonicalStreamError {
                code: CompactString::const_new("truncated_response"),
                message: other.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            },
        }
    })?;
    Ok((collected, json_service_tier, extra_billing))
}

fn valid_utf8_prefix_len(buf: &[u8]) -> usize {
    match std::str::from_utf8(buf) {
        Ok(_) => buf.len(),
        Err(e) => e.valid_up_to(),
    }
}

fn extract_readable_upstream_error(raw: &str, status: StatusCode, managed_cc: bool) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return msg.to_owned();
        }
        if let Some(msg) = val.get("message").and_then(Value::as_str) {
            return msg.to_owned();
        }
        // Don't stringify an internal identity-bearing object into the public
        // error message. Only the separately projected fields may cross over.
        if managed_cc && val.is_object() {
            return format!("Upstream returned HTTP {}", status.as_u16());
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        format!("Upstream returned HTTP {}", status.as_u16())
    } else {
        trimmed.chars().take(1024).collect()
    }
}

fn resolve_gemini_target_channel_plan(
    env_id: &str,
    requested_model: &str,
    override_mode: Option<GeminiTransportOverride>,
    gap_client: Option<&crate::google_ai_plan::GoogleAiPlanClient>,
    gap_config: &GoogleAiPlanConfig,
) -> (TargetChannel, bool) {
    match override_mode {
        Some(GeminiTransportOverride::GoogleAiPlanOnly) => {
            return (TargetChannel::GoogleAiPlan, false);
        }
        Some(GeminiTransportOverride::CragGeminiOnly) => {
            return (TargetChannel::GeminiCrag, false);
        }
        None => {}
    }

    let Some(client) = gap_client else {
        return (TargetChannel::GeminiCrag, false);
    };
    let store = client.store();
    if store.is_standalone_env(env_id) {
        return (TargetChannel::GoogleAiPlan, false);
    }

    let model_supported = is_google_ai_plan_model(requested_model);
    let cred_ready = store.is_account_ready(env_id);
    match store.get_transport_mode(env_id) {
        GoogleAiPlanTransportMode::CragGemini => (TargetChannel::GeminiCrag, false),
        GoogleAiPlanTransportMode::GoogleAiPlan => (TargetChannel::GoogleAiPlan, false),
        GoogleAiPlanTransportMode::AutoFallback => {
            if model_supported && cred_ready {
                (TargetChannel::GoogleAiPlan, true)
            } else {
                (TargetChannel::GeminiCrag, false)
            }
        }
        GoogleAiPlanTransportMode::Inherit => {
            if !gap_config.enabled {
                return (TargetChannel::GeminiCrag, false);
            }
            match gap_config.default_transport {
                GoogleAiPlanDefaultTransport::CragGemini => (TargetChannel::GeminiCrag, false),
                GoogleAiPlanDefaultTransport::GoogleAiPlan => {
                    if model_supported && cred_ready {
                        (TargetChannel::GoogleAiPlan, false)
                    } else {
                        (TargetChannel::GeminiCrag, false)
                    }
                }
                GoogleAiPlanDefaultTransport::AutoFallback => {
                    if model_supported && cred_ready {
                        (TargetChannel::GoogleAiPlan, true)
                    } else {
                        (TargetChannel::GeminiCrag, false)
                    }
                }
            }
        }
    }
}

fn target_channel_via(ch: TargetChannel) -> &'static str {
    match ch {
        TargetChannel::CcNativeCrag => "crag-uds",
        TargetChannel::CcNativeShm => "shm",
        TargetChannel::CodexOAuth => "codex-uds",
        TargetChannel::GeminiCrag => "craggemini",
        TargetChannel::GoogleAiPlan => "google-ai-plan",
        TargetChannel::ApiDirect(_) => "api-direct",
    }
}

fn target_channel_auth_method(ch: TargetChannel) -> Option<&'static str> {
    match ch {
        TargetChannel::GeminiCrag
        | TargetChannel::GoogleAiPlan
        | TargetChannel::CodexOAuth
        | TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm => Some("oauth"),
        TargetChannel::ApiDirect(_) => Some("apikey"),
    }
}

fn canonical_logged_vm_id(ch: TargetChannel, slot_id: &str) -> String {
    if matches!(ch, TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan) {
        gateway_store::canonical_gemini_vm_id(slot_id)
    } else {
        slot_id.trim().to_owned()
    }
}

fn canonical_logged_usage_account_id(ch: TargetChannel, slot_id: &str, account_id: &str) -> String {
    if matches!(ch, TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan) {
        gateway_store::canonical_gemini_usage_account_id(slot_id, account_id)
    } else {
        account_id.trim().to_owned()
    }
}

struct DispatchedAttemptMeta {
    upstream_model: String,
    outbound_session_id: Option<String>,
    actual_reasoning_effort: Option<String>,
    has_tools: bool,
    outbound_capture: Option<DebugOutboundCapture>,
    effective_cache_ttl: Option<ProtoCacheTtl>,
    outbound_max_tokens: Option<u32>,
    persona_hide: Option<PersonaHideConfig>,
    persona_mask: Option<PersonaResponseMaskConfig>,
}

#[derive(Clone, Debug, Default)]
struct UnifiedUsageLogMeta {
    overload: Option<CodexOverload>,
    client_session_id: Option<String>,
    scheduler_session_id: Option<String>,
    outbound_session_id: Option<String>,
    inbound_device_id: Option<String>,
    actual_reasoning_effort: Option<String>,
    has_tools: bool,
    attempt_count: i32,
    attempt_no: i32,
    diagnostics: AttemptDiagnostics,
    attempt_started_ms: Option<u64>,
    queue_wait_ms: Option<i64>,
    scheduling_ms: Option<i64>,
    stop_reason: Option<String>,
    first_byte_ms: Option<i64>,
    first_token_ms: Option<i64>,
    generation_ms: Option<i64>,
    final_state: &'static str,
    error_code: Option<String>,
    log_cfg: ResolvedRequestLog,
    outbound_capture: Option<DebugOutboundCapture>,
    response_capture: Option<DebugResponseCapture>,
}

fn committed_stream_log_outcome(
    incomplete: bool,
    transport_error: Option<crate::error::UpstreamTransportKind>,
    event_code: Option<&str>,
) -> (&'static str, Option<String>) {
    use crate::error::UpstreamTransportKind::{IdleTimeout, Timeout};
    if !incomplete {
        return ("verified", None);
    }
    let code = if matches!(transport_error, Some(Timeout | IdleTimeout))
        || event_code == Some("stream_timeout")
    {
        "stream_timeout"
    } else {
        "upstream_stream_error"
    };
    ("incomplete", Some(code.to_owned()))
}

fn observe_stream_events_for_log(
    events: &[FlatStreamEvent],
    started_at: Instant,
    first_token_ms: &mut Option<i64>,
    stop_reason: &mut Option<String>,
    stream_error_code: &mut Option<CompactString>,
) {
    for ev in events {
        if let FlatStreamEvent::Error(err) = ev {
            *stream_error_code = Some(err.code.clone());
        }
        if first_token_ms.is_none()
            && matches!(
                ev,
                FlatStreamEvent::TextDelta { .. }
                    | FlatStreamEvent::ThinkingDelta { .. }
                    | FlatStreamEvent::ToolCallStart { .. }
                    | FlatStreamEvent::ToolCallArgsDelta { .. }
                    | FlatStreamEvent::MediaOutput { .. }
            )
        {
            *first_token_ms = Some(started_at.elapsed().as_millis() as i64);
        }
        if let FlatStreamEvent::Stop { reason, .. } = ev {
            if let Some(sr) = flat_stop_reason_to_log(reason) {
                *stop_reason = Some(sr);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_usage_and_billing_standalone(
    engine: Option<&scheduler_core::SchedulerEngine>,
    auth_store: &Arc<dyn gateway_store::AuthStore>,
    log_sink: &Arc<dyn gateway_store::LogSink>,
    price_catalog: &Arc<PriceCatalog>,
    observability: Option<&Arc<dyn gateway_store::SidebandObservabilitySink>>,
    ctx: &UnifiedRequestContext,
    inbound_json: Option<&Value>,
    req_model: &str,
    up_model: &str,
    slot_id: &str,
    account_id: &str,
    target_channel: TargetChannel,
    usage: &FlatUsage,
    extra_billing: &ExtraBillingUsage,
    stream: bool,
    cache_ttl: Option<ProtoCacheTtl>,
    fast_mode: bool,
    service_tier: Option<&str>,
    duration_ms: i64,
    jev_state: Option<&str>,
    meta: UnifiedUsageLogMeta,
) {
    record_usage_and_billing_impl(
        engine,
        auth_store,
        log_sink,
        price_catalog,
        observability,
        ctx,
        inbound_json,
        req_model,
        up_model,
        slot_id,
        account_id,
        target_channel,
        usage,
        extra_billing,
        stream,
        cache_ttl,
        fast_mode,
        service_tier,
        duration_ms,
        jev_state,
        meta,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn record_usage_and_billing_impl(
    engine: Option<&scheduler_core::SchedulerEngine>,
    auth_store: &Arc<dyn gateway_store::AuthStore>,
    log_sink: &Arc<dyn gateway_store::LogSink>,
    price_catalog: &Arc<PriceCatalog>,
    observability: Option<&Arc<dyn gateway_store::SidebandObservabilitySink>>,
    ctx: &UnifiedRequestContext,
    inbound_json: Option<&Value>,
    req_model: &str,
    up_model: &str,
    slot_id: &str,
    account_id: &str,
    target_channel: TargetChannel,
    usage: &FlatUsage,
    extra_billing: &ExtraBillingUsage,
    stream: bool,
    cache_ttl: Option<ProtoCacheTtl>,
    fast_mode: bool,
    service_tier: Option<&str>,
    duration_ms: i64,
    jev_state: Option<&str>,
    meta: UnifiedUsageLogMeta,
    pre_response_bound: Option<(Instant, Option<Arc<dyn std::any::Any + Send + Sync>>)>,
) {
    let in_tok = usage.input_tokens.unwrap_or(0);
    let out_tok = usage.output_tokens.unwrap_or(0);
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let cache_5m = usage.cache_creation_5m_tokens.unwrap_or(0);
    let cache_1h = usage.cache_creation_1h_tokens.unwrap_or(0);
    let cache_total = usage
        .cache_creation_input_tokens
        .unwrap_or(cache_5m + cache_1h);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let via_str = target_channel_via(target_channel);
    let pricing_in = UnifiedPricingInput {
        input_tokens: in_tok,
        output_tokens: out_tok,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_total,
        cache_creation_5m_tokens: cache_5m,
        cache_creation_1h_tokens: cache_1h,
        cache_ttl,
        web_search_requests: extra_billing.web_search_requests,
        speed: fast_mode.then(|| "fast".to_owned()),
        service_tier: service_tier.map(str::to_owned),
        advisor_usage: extra_billing.advisor_usage.clone(),
        image: extra_billing.image.clone(),
        channel: PricingChannelContext {
            via: Some(via_str.to_owned()),
            auth_method: target_channel_auth_method(target_channel).map(str::to_owned),
        },
    };
    let mut cost = price_catalog.calculate_cost(
        up_model,
        &pricing_in,
        ctx.api_key.rate_multiplier,
        now_ms as i64,
    );
    if !cost.known && !req_model.is_empty() && req_model != up_model {
        let fallback_cost = price_catalog.calculate_cost(
            req_model,
            &pricing_in,
            ctx.api_key.rate_multiplier,
            now_ms as i64,
        );
        if fallback_cost.known {
            cost = fallback_cost;
        }
    }

    let billing_pending = if cost.actual_cost > 0.0
        || in_tok > 0
        || out_tok > 0
        || ctx.api_key.effective_quota_requests() > 0
    {
        let force_sync =
            should_force_sync_flush_for_request(&ctx.api_key, cost.actual_cost, 1, now_ms);
        let delta = BillingDelta {
            api_key_id: ctx.api_key.id.clone(),
            requests: 1,
            tokens_in: in_tok,
            tokens_out: out_tok,
            cache_read,
            cache_write: cache_total,
            cost_usd: cost.actual_cost,
            now_ms,
            force_sync_flush: force_sync,
        };
        let staged = auth_store.stage_billing_overlay(&delta);
        Some((delta, staged))
    } else {
        None
    };

    if !meta.log_cfg.is_off() || meta.overload.is_some() {
        let final_state = if meta.final_state.is_empty() {
            "verified"
        } else {
            meta.final_state
        };
        let attempt_error_code = meta.error_code.clone();
        let attempt_row = RequestAttemptRow {
            request_id: ctx.request_id.to_string(),
            attempt_no: meta.attempt_no.max(meta.attempt_count).max(1),
            vm_id: Some(slot_id.to_owned()),
            account_id: Some(account_id.to_owned()),
            model: Some(req_model.to_owned()),

            started_at: Some(crate::error::format_utc_rfc3339_ms(
                meta.attempt_started_ms
                    .unwrap_or_else(|| now_ms.saturating_sub(duration_ms.max(0) as u64)),
            )),
            completed_at: Some(crate::error::format_utc_rfc3339_ms(now_ms)),
            upstream_status: Some(200),
            error_scope: attempt_error_code.is_some().then(|| "stream".to_owned()),
            action: Some(
                if attempt_error_code.is_some() {
                    "stop"
                } else {
                    "complete"
                }
                .to_owned(),
            ),
            downstream_committed: Some(1),
            terminal_state: Some(final_state.to_owned()),
            ttft_ms: meta.first_byte_ms,
            latency_ms: Some(duration_ms),
            queue_wait_ms: meta.queue_wait_ms,
            scheduling_ms: meta.scheduling_ms,
            upstream_type: attempt_error_code.as_ref().map(|code| {
                meta.diagnostics
                    .upstream_type
                    .clone()
                    .unwrap_or_else(|| code.clone())
            }),
            error_details_json: attempt_error_code.as_deref().map(|code| {
                meta.diagnostics.failure_details(
                    200,
                    code,
                    meta.diagnostics.upstream_type.as_deref().or(Some(code)),
                )
            }),
            error_code: attempt_error_code,
            ..meta.diagnostics.row()
        };
        if meta.log_cfg.is_off() {
            codex_overload::enqueue_attempt(
                log_sink.as_ref(),
                attempt_row,
                false,
                meta.overload.as_ref(),
                None,
            );
        } else {
            let user_agent = ctx
                .headers
                .get(http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let logged_vm_id = canonical_logged_vm_id(target_channel, slot_id);
            let logged_usage_account_id =
                canonical_logged_usage_account_id(target_channel, slot_id, account_id);
            let usage_row = UsageLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                request_id: ctx.request_id.to_string(),
                created_at: crate::error::format_utc_rfc3339_ms(now_ms),
                log_mode: Some(meta.log_cfg.as_str().to_owned()),
                method: Some(ctx.method.clone()),
                path: Some(ctx.path.clone()),
                protocol: Some(ctx.endpoint_kind.log_protocol().to_owned()),
                model: Some(req_model.to_owned()),
                requested_model: Some(req_model.to_owned()),
                upstream_model: Some(up_model.to_owned()),
                model_mismatch: compute_model_mismatch(req_model, up_model),
                stream: Some(i32::from(stream)),
                has_tools: Some(i32::from(meta.has_tools)),
                status: Some(200),
                upstream_status: Some(200),
                duration_ms: Some(duration_ms),
                first_byte_ms: meta.first_byte_ms,
                first_token_ms: meta.first_token_ms,
                generation_ms: meta.generation_ms,
                stop_reason: meta.stop_reason,
                attempt_count: Some(meta.attempt_count.max(1)),
                api_key_kind: Some(api_key_kind_for_log(&ctx.api_key).to_owned()),
                api_key_id: Some(ctx.api_key.id.to_string()),
                user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
                vm_owner_user_id: engine.and_then(|e| {
                    e.resolve_vm_owner_user_id(
                        (!logged_vm_id.is_empty())
                            .then_some(logged_vm_id.as_str())
                            .or(Some(slot_id)),
                    )
                }),
                group_id: group_id_for_log(&ctx.api_key),
                vm_id: (!logged_vm_id.is_empty()).then_some(logged_vm_id),
                account_id: Some(account_id.to_owned()),
                final_account_id: Some(account_id.to_owned()),
                usage_account_id: (!logged_usage_account_id.is_empty())
                    .then_some(logged_usage_account_id),
                via: Some(via_str.to_owned()),
                upstream_type: None,
                final_state: Some(final_state.to_owned()),
                error_code: meta.error_code,
                input_tokens: in_tok as i64,
                output_tokens: out_tok as i64,
                cache_read_tokens: cache_read as i64,
                cache_creation_tokens: Some(cache_total as i64),
                cache_creation_5m_tokens: cost.cache_creation_5m_tokens as i64,
                cache_creation_1h_tokens: cost.cache_creation_1h_tokens as i64,
                web_search_requests: cost.web_search_requests as i32,
                input_cost: cost.known.then_some(cost.input_cost),
                output_cost: cost.known.then_some(cost.output_cost),
                cache_read_cost: cost.known.then_some(cost.cache_read_cost),
                cache_creation_cost: cost.known.then_some(cost.cache_creation_cost),
                web_search_cost: cost.known.then_some(cost.web_search_cost),
                image_cost: cost.known.then_some(cost.image_cost).flatten(),
                image_usage: extra_billing.image_usage_json.clone(),
                advisor_cost: cost.known.then_some(cost.advisor_cost).flatten(),
                advisor_usage: extra_billing.advisor_usage_json.clone(),
                total_cost: cost.known.then_some(cost.total_cost),
                actual_cost: cost.known.then_some(cost.actual_cost),
                pricing_model: Some(cost.db_pricing_model().to_owned()),
                price_source: cost.known.then_some(cost.price_source).flatten(),
                price_version: cost.known.then_some(cost.price_version).flatten(),
                rate_multiplier: Some(cost.effective_rate_multiplier),
                service_tier: cost.service_tier.clone(),
                speed: Some(cost.speed.clone()),
                long_context: Some(i32::from(cost.long_context)),
                session_id: session_id_for_log(meta.client_session_id.as_deref()),
                outbound_session_id: session_id_for_log(meta.outbound_session_id.as_deref()),
                scheduler_session_id: session_id_for_log(meta.scheduler_session_id.as_deref()),
                reasoning_effort: inbound_json
                    .and_then(reasoning_effort_of_inbound)
                    .map(str::to_owned),
                actual_reasoning_effort: meta.actual_reasoning_effort,
                inbound_device_id: session_id_for_log(
                    meta.inbound_device_id
                        .as_deref()
                        .or(ctx.device_id.as_deref()),
                ),
                ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
                user_agent,
                jev_state: jev_state.map(str::to_owned),
                ..UsageLogRow::default()
            };
            let inbound_val = if meta.log_cfg.is_debug() || observability.is_some() {
                inbound_json
            } else {
                None
            };
            if meta.log_cfg.is_debug() {
                log_sink.enqueue_debug(build_request_debug_row(
                    &usage_row,
                    DebugRecordInput {
                        log_cfg: meta.log_cfg,
                        inbound_headers: &ctx.headers,
                        inbound_body: inbound_val,
                        outbound: meta.outbound_capture,
                        response: meta.response_capture,
                        hop_meta: None,
                    },
                ));
            }
            if let Some(obs) = observability {
                emit_sideband_observability(obs, &usage_row, now_ms, inbound_val);
            }
            codex_overload::enqueue_attempt(
                log_sink.as_ref(),
                attempt_row,
                true,
                meta.overload.as_ref(),
                None,
            );
            log_sink.enqueue_usage(usage_row);
        }
    }

    if let Some((delta, staged)) = billing_pending {
        if let Some((deadline, inflight_token)) = pre_response_bound {
            let auth_store_bg = Arc::clone(auth_store);
            let mut billing_task = tokio::spawn(async move {
                let _inflight = inflight_token;
                let _ = auth_store_bg
                    .record_billing_delta_with_stage(delta, staged)
                    .await;
            });
            const MAX_PRE_RESPONSE_BILLING_WAIT_MS: u64 = 500;
            let billing_wait_until = std::cmp::min(
                tokio::time::Instant::from_std(deadline),
                tokio::time::Instant::now()
                    + Duration::from_millis(MAX_PRE_RESPONSE_BILLING_WAIT_MS),
            );
            if tokio::time::Instant::now() < billing_wait_until {
                let _ = tokio::time::timeout_at(billing_wait_until, &mut billing_task).await;
            }
        } else {
            let _ = auth_store
                .record_billing_delta_with_stage(delta, staged)
                .await;
        }
    }
}

/// Compute the stable monotonic outbound session epoch generation for an acquired lease.
///
/// `scheduler-core` treats `reset_generation` as a one-shot watermark signal (`> 0` on the
/// first attempt after a fault/reset unbind, then `0` once committed at `sticky_generation`),
/// while `sticky_generation` stays monotonically pinned across all settled turns on the new
/// slot. Deriving the outbound epoch generation from
/// `sticky_generation.saturating_sub(1).max(reset_generation)` keeps `outbound_epoch` and
/// `X-Claude-Code-Session-Id` identical across `B1`, `B2`, and auxiliary follow-ups on the
/// switched slot, while keeping `0` on fresh `gen=1` sessions and bumping cleanly on every
/// switch or reset.
fn resolve_stable_outbound_epoch_generation(sticky_generation: u64, reset_generation: u64) -> u64 {
    sticky_generation.saturating_sub(1).max(reset_generation)
}

fn build_unified_outbound_epoch(
    stood_in: bool,
    slot_id: &str,
    account_id: &str,
    epoch_generation: u64,
) -> String {
    let prefix = if stood_in { "standin" } else { "vm" };
    if epoch_generation > 0 {
        format!("{prefix}:{slot_id}:{account_id}:rg{epoch_generation}")
    } else {
        format!("{prefix}:{slot_id}:{account_id}")
    }
}

const MAX_SESSION_LAST_MESSAGE_IDS: usize = 8192;
type SessionLastMsgIdMap =
    std::sync::Mutex<std::collections::HashMap<(String, String, String, String), String>>;
static SESSION_LAST_MESSAGE_IDS: std::sync::OnceLock<SessionLastMsgIdMap> =
    std::sync::OnceLock::new();

fn session_last_message_id_map() -> &'static SessionLastMsgIdMap {
    SESSION_LAST_MESSAGE_IDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn record_session_last_message_id(
    session_key: &str,
    account_id: &str,
    slot_id: &str,
    outbound_epoch: &str,
    message_id: &str,
) {
    let sk = session_key.trim();
    let epoch = outbound_epoch.trim();
    let mid = message_id.trim();
    if sk.is_empty() || epoch.is_empty() || mid.is_empty() || !mid.starts_with("msg_") {
        return;
    }
    if let Ok(mut guard) = session_last_message_id_map().lock() {
        if guard.len() >= MAX_SESSION_LAST_MESSAGE_IDS {
            let to_remove: Vec<_> = guard
                .keys()
                .take(MAX_SESSION_LAST_MESSAGE_IDS / 2)
                .cloned()
                .collect();
            for k in to_remove {
                guard.remove(&k);
            }
        }
        guard.insert(
            (
                sk.to_owned(),
                account_id.to_owned(),
                slot_id.to_owned(),
                epoch.to_owned(),
            ),
            mid.to_owned(),
        );
    }
}

fn lookup_session_last_message_id(
    session_key: &str,
    account_id: &str,
    slot_id: &str,
    outbound_epoch: &str,
) -> Option<String> {
    let sk = session_key.trim();
    let epoch = outbound_epoch.trim();
    if sk.is_empty() || epoch.is_empty() {
        return None;
    }
    session_last_message_id_map().lock().ok().and_then(|guard| {
        guard
            .get(&(
                sk.to_owned(),
                account_id.to_owned(),
                slot_id.to_owned(),
                epoch.to_owned(),
            ))
            .cloned()
    })
}

fn should_repair_thinking_signature(
    repair_enabled: bool,
    preserved: bool,
    channel: TargetChannel,
    status: StatusCode,
    body_text: &str,
) -> bool {
    repair_enabled
        && preserved
        && matches!(
            channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        )
        && is_invalid_thinking_signature_400(status, body_text)
}

fn is_advisor_tool_result_unprocessable_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("advisor tool result content could not be processed")
        || (lower.contains("advisor_tool_result") && lower.contains("could not be processed"))
}

fn is_invalid_thinking_signature_400(status: StatusCode, body_text: &str) -> bool {
    status == StatusCode::BAD_REQUEST
        && body_text
            .to_ascii_lowercase()
            .contains("invalid signature in thinking")
}

fn is_gemini_compact_overflow_retryable(err_text: &str) -> bool {
    if is_context_length_exceeded_message(err_text) {
        return true;
    }
    let lower = err_text.to_ascii_lowercase();
    lower.contains("reduce the size of the prompt or conversation history")
        || lower.contains("exceeds acp oom safety limit")
        || lower.contains("exceeds acp single-part limit")
}

fn compact_floor_utf8(s: &str, idx: usize) -> usize {
    let mut end = idx.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn compact_ceil_utf8(s: &str, idx: usize) -> usize {
    let mut start = idx.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn compact_truncate_utf8_keep_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let worst_marker = format!(
        "\n[... omitted {} bytes during gateway compaction retry ...]\n",
        text.len()
    );
    if max_bytes <= worst_marker.len() {
        return text[..compact_floor_utf8(text, max_bytes)].to_owned();
    }
    let budget = max_bytes - worst_marker.len();
    let head_budget = (budget * 2) / 5;
    let tail_budget = budget - head_budget;
    let head_end = compact_floor_utf8(text, head_budget);
    let tail_start = compact_ceil_utf8(text, text.len().saturating_sub(tail_budget)).max(head_end);
    let omitted = tail_start.saturating_sub(head_end);
    let marker = format!("\n[... omitted {omitted} bytes during gateway compaction retry ...]\n");
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    out
}

fn measure_flat_draft_text_bytes(draft: &AttemptDraft) -> usize {
    let mut total = 0usize;
    for dir in draft.directives() {
        total += dir.text.len();
    }
    for item in draft.items() {
        match &item.block {
            FlatBlock::Text { text, .. } => total += text.len(),
            FlatBlock::ToolResult { output_text, .. } => total += output_text.len(),
            FlatBlock::ToolCall { args_json, .. } => total += args_json.len(),
            _ => {}
        }
    }
    total
}

/// Progressively shrink a `/compact` `AttemptDraft` before retrying on the same CRAGGemini slot
/// after an upstream 400/413 context-overflow error. Preserves the opening user goal (item 0) and
/// trailing compact instruction while dropping older middle history and truncating oversized texts
/// on valid UTF-8 boundaries. Returns `true` iff total draft text bytes strictly decreased.
fn trim_compact_flat_draft(draft: &mut AttemptDraft, pass: u8) -> bool {
    let before = measure_flat_draft_text_bytes(draft);
    let (sys_cap, keep_tail_items, per_item_cap) = match pass {
        1 => (4_096usize, 8usize, 24_000usize),
        _ => (2_048usize, 4usize, 8_000usize),
    };

    // 1. Shed non-leading mid-turn reminders & cap leading system directives
    {
        let dirs = draft.directives_mut();
        dirs.retain(|d| matches!(d.position, DirectivePos::Leading));
        for d in dirs.iter_mut() {
            if d.text.len() > sys_cap {
                d.text = compact_truncate_utf8_keep_head_tail(&d.text, sys_cap);
            }
        }
        if pass >= 2 && dirs.len() > 1 {
            dirs.truncate(1);
        }
    }

    // 2. Drop older middle items (keeping opening item 0 + trailing `keep_tail_items`),
    //    inserting a compact omission marker so the summarizer knows middle turns were elided.
    {
        let items = draft.items_mut();
        let min_keep = 1 + keep_tail_items;
        if items.len() > min_keep {
            let tail_start = items.len() - keep_tail_items;
            let dropped = tail_start.saturating_sub(1);
            let mut next = Vec::with_capacity(min_keep + 1);
            next.push(items[0].clone());
            next.push(FlatItem::user_text(
                items[0].turn_index.saturating_add(1),
                format!(
                    "[... {dropped} older middle conversation items omitted during compaction retry ...]"
                ),
            ));
            next.extend_from_slice(&items[tail_start..]);
            *items = next;
        }
        // 3. Truncate oversized individual item texts / tool outputs on valid UTF-8 boundaries
        for item in items.iter_mut() {
            match &mut item.block {
                FlatBlock::Text { text, .. } if text.len() > per_item_cap => {
                    *text = compact_truncate_utf8_keep_head_tail(text, per_item_cap);
                }
                FlatBlock::ToolResult { output_text, .. } if output_text.len() > per_item_cap => {
                    *output_text = compact_truncate_utf8_keep_head_tail(output_text, per_item_cap);
                }
                FlatBlock::ToolCall { args_json, .. } if args_json.len() > per_item_cap => {
                    *args_json = "{}".to_owned();
                }
                _ => {}
            }
        }
    }

    let after = measure_flat_draft_text_bytes(draft);
    after < before
}

fn resolve_continuing_node_keys_for_family(
    engine: &SchedulerEngine,
    has_stable_scheduler_session: bool,
    model_family: ModelFamily,
    api_key_id: &str,
    session_id: &str,
) -> Vec<NodeKey> {
    if !has_stable_scheduler_session
        || session_id.is_empty()
        || !matches!(
            model_family,
            ModelFamily::Claude | ModelFamily::Gemini | ModelFamily::Openai
        )
    {
        return Vec::new();
    }
    let platform = match model_family {
        ModelFamily::Claude => Some("anthropic"),
        ModelFamily::Gemini => Some("gemini"),
        ModelFamily::Openai => Some("openai"),
        _ => None,
    };
    let lookup_sid = if model_family == ModelFamily::Openai {
        scheduler_core::daily_gate::DailySessionLedger::session_key(
            NodeType::CodexVm,
            api_key_id,
            &CompactString::from(session_id),
        )
    } else {
        CompactString::from(session_id)
    };
    engine.continuing_node_keys_for_session(lookup_sid.as_str(), platform)
}

#[cfg(test)]
mod tests;
