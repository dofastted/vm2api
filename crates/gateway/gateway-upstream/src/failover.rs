use crate::api_direct::{
    ApiDirectBodyStream, ApiDirectClient, ApiDirectRequest, UpstreamTlsMode,
    is_api_content_policy_error_text,
};
use crate::codex_uds::CodexUdsClient;
use crate::crag_uds::{
    CragBodyStream, CragCallerSystemPolicy, CragCallerSystemSpec, CragDispatchRequest,
    CragEnvironmentSectionSpec, CragPromptIdentitySpec, CragPromptSectionsSpec, CragPromptSpec,
    CragPromptSpecMode, CragUdsClient, DEFAULT_CRAG_MESSAGES_PATH,
};
use crate::craggemini_client::CragGeminiClient;
use crate::debug_log::{
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, ResolvedRequestLog,
    build_request_debug_row, resolve_request_log,
};
use crate::error::{GatewayError, UpstreamStreamError, format_utc_rfc3339_ms};
use crate::google_ai_plan::GoogleAiPlanClient;
use crate::lease_guard::LeaseGuard;
use crate::log_fields::{
    api_key_kind_for_log, compute_model_mismatch, extract_device_id_from_body,
    extract_session_id_from_anthropic_body, extract_upstream_error_type, group_id_for_log,
    resolve_anthropic_logged_reasoning_effort, session_id_for_log,
};
use crate::pricing::{
    ImageUsageInput, PriceCatalog, PricingChannelContext, UnifiedCostBreakdown,
    UnifiedPricingInput, advisor_usage_from_iterations_json, should_force_sync_flush,
};
use crate::quota_headers::{
    apply_upstream_response_telemetry, classify_upstream_http_response, to_scheduler_quota_headers,
};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_proto::{
    AnthropicBodyPrepOptions, AnthropicInboundRequest, CacheBreakpointConfig, CacheTtl,
    ClaudeCodeSpec, FORBIDDEN_INBOUND_FORWARD_HEADERS, OfficialCcDetailedVerdict, OfficialCcTier,
    PreparedAnthropicBody, ProtoError, RawSseGateInput, SpecRegistry, SseMode, SseProcessorConfig,
    SseStreamProcessor, SseTransformOptions, SseTransformPlan, StreamOutcome, TokenUsage,
    eager_tool_streaming_enabled, evaluate_raw_sse_fast_path_parity, format_spec_stripped_header,
    global_spec_registry, is_allowed_inbound_forward_header, is_tool_use_block_type,
    prepare_anthropic_body, restore_tool_names_in_response, rewrite_safeguard_tool_ids_in_place,
    seed_to_key, unmap_tool_use_id_from_account,
};
use gateway_risk::{PreDispatchDecision, PreDispatchGate, PreDispatchInput};
use gateway_store::{
    ApiKeyAuthRecord, AuthStore, BillingDelta, CredentialLifecycleDelta, EVIDENCE_KIND_AUTH_EVENT,
    EVIDENCE_KIND_REFUSAL, EVIDENCE_KIND_SESSION_SNAPSHOT, EvidenceCaptureInput,
    FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, SidebandObservabilitySink,
    UsageLogRow, is_account_auth_event_evidence, is_upstream_refusal_evidence,
};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use http::{HeaderMap, StatusCode};
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, AffinityWhy, ApiKeyScope, ErrorClass, FailureReport,
    HeartbeatRequest, ModelFamily, NodeKey, NodeType, PoolBindingMode, PoolId, QuotaHeaders,
    ReleaseOutcome, ScheduleError,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

pub const MAX_ACCOUNTS_PER_REQUEST_CAP: usize = 16;
pub const DEFAULT_MAX_ACCOUNTS_PER_REQUEST: usize = 4;
pub const STREAM_IDLE_TIMEOUT_MIN_MS: u64 = 30_000;
pub const STREAM_IDLE_TIMEOUT_MAX_MS: u64 = 3_600_000;
/// Gemini sampling/encoding of `video/*` input delays the first byte far beyond text turns.
pub const GEMINI_VIDEO_FIRST_BYTE_MULTIPLIER: u64 = 2;
pub const HEADER_KIN_SPEC_STRIPPED: &str = "x-kin-spec-stripped";
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// A 429 whose only rejected window is Fable's `7d_oi` (`classify_upstream_http_response` reason
/// `fable_rate_limited`) must cool just the Fable family, never the whole node (#3626).
fn is_fable_rate_limited(reason: &str) -> bool {
    reason == "fable_rate_limited"
}

fn fable_cooldown_scope(reason: &str) -> Option<CompactString> {
    is_fable_rate_limited(reason).then(|| CompactString::const_new("group:fable"))
}
const MAX_NON_STREAM_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_TAIL_TEXT_BYTES: usize = 8 * 1024;
const MAX_STICKY_BETA_ACCOUNTS: usize = 4096;

#[derive(Clone, Debug, Default)]
pub struct AnthropicRequestContext {
    pub request_id: CompactString,
    pub api_key: ApiKeyAuthRecord,
    pub headers: HeaderMap,
    pub client_ip: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub origin_pool_id: PoolId,
    /// True when `evaluate_inbound_gates` enabled zero-modification `strictPassthrough`.
    pub strict_passthrough: bool,
    /// True when `evaluate_inbound_gates` granted official CC passthrough.
    pub official_passthrough: bool,
    /// Optional detailed Official Claude Code verdict from `evaluate_inbound_gates`.
    pub official_verdict: Option<OfficialCcDetailedVerdict>,
    /// Optional per-request `native_handoff_v1` override (falls back to `FailoverConfig`).
    pub native_handoff: Option<bool>,
    /// Optional explicit body preparation options; if `None`, derived from `strict_passthrough`,
    /// `official_verdict`, and `FleetSnapshotStore::routing()`.
    pub body_prep_options: Option<AnthropicBodyPrepOptions>,
    /// Optional additional 9-gate `RawSseGateInput` flags (persona mask/hide, redaction, replay).
    pub raw_sse_gate_overrides: Option<RawSseGateInput>,
    /// Optional per-slot persona preset override (`official` | `official_full` | `zero` | `custom`).
    pub slot_persona_preset: Option<CompactString>,
    /// Optional pool prompt policy mode (`official` | `append` | `passthrough` | `override` | `zero_inject`).
    pub pool_prompt_mode: Option<CompactString>,
    /// Optional caller/slot-level sticky-rejected beta tokens to atomically strip with their tool/body fields.
    pub sticky_rejected_betas: Vec<String>,
}

impl AnthropicRequestContext {
    pub fn with_strict_passthrough(mut self, strict: bool) -> Self {
        self.strict_passthrough = strict;
        self
    }

    pub fn with_official_passthrough(mut self, passthrough: bool) -> Self {
        self.official_passthrough = passthrough;
        self
    }

    pub fn with_official_verdict(mut self, verdict: OfficialCcDetailedVerdict) -> Self {
        self.official_verdict = Some(verdict);
        self
    }

    pub fn with_native_handoff(mut self, enabled: bool) -> Self {
        self.native_handoff = Some(enabled);
        self
    }

    pub fn with_body_prep_options(mut self, opts: AnthropicBodyPrepOptions) -> Self {
        self.body_prep_options = Some(opts);
        self
    }

    pub fn with_raw_sse_gate_overrides(mut self, input: RawSseGateInput) -> Self {
        self.raw_sse_gate_overrides = Some(input);
        self
    }

    pub fn with_slot_persona_preset(mut self, preset: impl Into<CompactString>) -> Self {
        self.slot_persona_preset = Some(preset.into());
        self
    }

    pub fn with_pool_prompt_mode(mut self, mode: impl Into<CompactString>) -> Self {
        self.pool_prompt_mode = Some(mode.into());
        self
    }

    pub fn with_sticky_rejected_betas(mut self, betas: Vec<String>) -> Self {
        self.sticky_rejected_betas = betas;
        self
    }

    fn is_official_traffic(&self) -> bool {
        self.official_verdict.as_ref().is_some_and(|v| v.official)
            || self.strict_passthrough
            || self.official_passthrough
    }

    fn is_official_auxiliary(&self) -> bool {
        self.official_verdict
            .as_ref()
            .is_some_and(|v| v.auxiliary || v.tier == OfficialCcTier::OfficialAuxiliary)
            || self
                .body_prep_options
                .as_ref()
                .is_some_and(|o| o.official_auxiliary)
    }
}

/// `routing.gemini.pool.first_byte_timeout_ms` default (`DEFAULT_GEMINI_ROUTING` /
/// `vm2-core` routing normalize): a Gemini turn without an explicit pool value waits 180s for its
/// first byte, not the generic 600s `failover.first_byte_timeout_ms`.
pub const GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS: u64 = 180_000;

#[derive(Debug)]
pub struct GatewayStreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body_rx: mpsc::Receiver<Bytes>,
    pub selected_node: Option<NodeKey>,
}

/// Failover & streaming orchestration configuration (aligned 1:1 with `failover-runner.mjs`).
#[derive(Clone, Debug)]
pub struct FailoverConfig {
    /// Capped at `MAX_ACCOUNTS_PER_REQUEST_CAP` (16; default 4).
    pub max_accounts_per_request: usize,
    pub max_account_switches: usize,
    pub max_total_attempts: usize,
    pub max_same_account_retries: usize,
    pub same_account_retry_delay_ms: u64,
    pub same_account_retry_max_hop_ms: u64,
    pub total_retry_deadline_ms: u64,
    pub delivery_mode: SseMode,
    pub first_byte_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    pub stream_channel_capacity: usize,
    pub controller_epoch: CompactString,
    pub min_config_version: u64,
    pub native_handoff_v1: bool,
    pub provider_result_v2: bool,
    pub tls_mode: UpstreamTlsMode,
    pub keep_session_home: bool,
    pub signature_repair: bool,
    pub home_slot_busy_retry_ms: u64,
    pub home_slot_busy_max_wait_ms: u64,
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            max_accounts_per_request: DEFAULT_MAX_ACCOUNTS_PER_REQUEST,
            max_account_switches: 3,
            max_total_attempts: 12,
            max_same_account_retries: 1,
            same_account_retry_delay_ms: 500,
            same_account_retry_max_hop_ms: 10_000,
            total_retry_deadline_ms: 120_000,
            delivery_mode: SseMode::Realtime,
            first_byte_timeout_ms: 600_000,
            stream_idle_timeout_ms: 180_000,
            stream_channel_capacity: 64,
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            native_handoff_v1: false,
            provider_result_v2: true,
            tls_mode: UpstreamTlsMode::Default,
            keep_session_home: false,
            signature_repair: false,
            home_slot_busy_retry_ms: 2_000,
            home_slot_busy_max_wait_ms: 0,
        }
    }
}

fn json_nonneg_u64(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f <= (u64::MAX as f64) {
        Some(f.round() as u64)
    } else {
        None
    }
}

fn json_positive_u64(v: &serde_json::Value) -> Option<u64> {
    json_nonneg_u64(v).filter(|&n| n > 0)
}

impl FailoverConfig {
    #[inline]
    pub fn effective_account_cap(&self) -> usize {
        self.max_accounts_per_request
            .clamp(1, MAX_ACCOUNTS_PER_REQUEST_CAP)
    }

    /// Overlay live `routing.json` `failover.*` panel settings onto `self`, keeping
    /// `self.<field>` when omitted or invalid (matches `src/lib/core/config.mjs` and
    /// `src/lib/pool/failover-runner.mjs`).
    pub fn resolve_with_routing(&self, routing: &serde_json::Value) -> Self {
        let mut out = self.clone();
        let Some(fo) = routing.get("failover").and_then(|v| v.as_object()) else {
            return out;
        };
        let switches_present = fo.get("max_account_switches").and_then(json_nonneg_u64);
        if let Some(n) = switches_present {
            out.max_account_switches = usize::try_from(n).unwrap_or(usize::MAX);
        }
        if let Some(n) = fo
            .get("max_accounts_per_request")
            .and_then(json_positive_u64)
        {
            out.max_accounts_per_request = (n as usize).clamp(1, MAX_ACCOUNTS_PER_REQUEST_CAP);
        } else if switches_present.is_some() {
            out.max_accounts_per_request = out
                .max_account_switches
                .saturating_add(1)
                .clamp(1, MAX_ACCOUNTS_PER_REQUEST_CAP);
        }
        if let Some(n) = fo.get("max_total_attempts").and_then(json_positive_u64) {
            out.max_total_attempts = usize::try_from(n).unwrap_or(usize::MAX).max(1);
        }
        if let Some(n) = fo.get("max_same_account_retries").and_then(json_nonneg_u64) {
            out.max_same_account_retries = usize::try_from(n).unwrap_or(usize::MAX);
        }
        if let Some(n) = fo
            .get("same_account_retry_delay_ms")
            .and_then(json_nonneg_u64)
        {
            out.same_account_retry_delay_ms = n;
        }
        if let Some(n) = fo
            .get("same_account_retry_max_hop_ms")
            .and_then(json_positive_u64)
        {
            out.same_account_retry_max_hop_ms = n;
        }
        if let Some(n) = fo
            .get("total_retry_deadline_ms")
            .and_then(json_positive_u64)
        {
            out.total_retry_deadline_ms = n;
        }
        if let Some(n) = fo.get("first_byte_timeout_ms").and_then(json_positive_u64) {
            out.first_byte_timeout_ms = n.clamp(100, STREAM_IDLE_TIMEOUT_MAX_MS);
        }
        if let Some(n) = fo.get("stream_idle_timeout_ms").and_then(json_positive_u64) {
            out.stream_idle_timeout_ms =
                n.clamp(STREAM_IDLE_TIMEOUT_MIN_MS, STREAM_IDLE_TIMEOUT_MAX_MS);
        }
        if let Some(mode) = fo.get("delivery_mode").and_then(|v| v.as_str()) {
            match mode.trim().to_ascii_lowercase().as_str() {
                "realtime" => out.delivery_mode = SseMode::Realtime,
                "verified" => out.delivery_mode = SseMode::Verified,
                _ => {}
            }
        }
        if let Some(b) = fo.get("keep_session_home").and_then(|v| v.as_bool()) {
            out.keep_session_home = b;
        }
        if let Some(enabled) = fo
            .get("signature_repair")
            .and_then(serde_json::Value::as_bool)
        {
            out.signature_repair = enabled;
        }
        if let Some(n) = fo.get("home_slot_busy_retry_ms").and_then(json_nonneg_u64) {
            out.home_slot_busy_retry_ms = n;
        }
        if let Some(n) = fo
            .get("home_slot_busy_max_wait_ms")
            .and_then(json_nonneg_u64)
        {
            out.home_slot_busy_max_wait_ms = n;
        }
        out
    }

    /// Resolve `(first_byte_timeout_ms, stream_idle_timeout_ms)` for `GeminiCrag`,
    /// preferring `routing.gemini.pool.{first_byte_timeout_ms, idle_timeout_ms}`
    /// (`100..=3_600_000`, matching `src/lib/gemini/routing-config.mjs`).
    pub fn resolve_gemini_timeouts_ms(&self, routing: &serde_json::Value) -> (u64, u64) {
        let pool = routing
            .get("gemini")
            .and_then(|g| g.get("pool"))
            .and_then(|p| p.as_object());
        let fb = pool
            .and_then(|p| p.get("first_byte_timeout_ms"))
            .and_then(json_positive_u64)
            .map(|ms| ms.clamp(100, STREAM_IDLE_TIMEOUT_MAX_MS))
            .unwrap_or_else(|| {
                // An explicit `routing.failover.first_byte_timeout_ms` still applies (already
                // resolved into `self`); otherwise the Gemini pool default, not the generic 600s.
                let explicit_failover = routing
                    .get("failover")
                    .and_then(|f| f.get("first_byte_timeout_ms"))
                    .and_then(json_positive_u64)
                    .is_some();
                if explicit_failover {
                    self.first_byte_timeout_ms
                } else {
                    GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS
                }
            });
        let idle = pool
            .and_then(|p| p.get("idle_timeout_ms"))
            .and_then(json_positive_u64)
            .map(|ms| ms.clamp(100, STREAM_IDLE_TIMEOUT_MAX_MS))
            .unwrap_or(self.stream_idle_timeout_ms);
        (fb, idle)
    }

    /// Video-weighted Gemini first-byte budget: a turn carrying `video/*` media gets
    /// `GEMINI_VIDEO_FIRST_BYTE_MULTIPLIER`x the resolved budget (e.g. 180s -> 360s), capped at
    /// `STREAM_IDLE_TIMEOUT_MAX_MS`; anything else keeps the configured budget unchanged.
    pub fn weight_gemini_first_byte_ms(first_byte_ms: u64, has_video: bool) -> u64 {
        if has_video {
            first_byte_ms
                .saturating_mul(GEMINI_VIDEO_FIRST_BYTE_MULTIPLIER)
                .min(STREAM_IDLE_TIMEOUT_MAX_MS)
                .max(first_byte_ms)
        } else {
            first_byte_ms
        }
    }

    /// Resolve `max_account_switches` for Gemini: inherit `settings/pool` (`routing.failover`)
    /// as SSOT, allowing an explicit non-null `routing.gemini.failover.max_account_switches` override.
    pub fn resolve_gemini_max_switches(&self, routing: &serde_json::Value) -> usize {
        routing
            .get("gemini")
            .and_then(|g| g.get("failover"))
            .and_then(|f| f.get("max_account_switches"))
            .filter(|v| !v.is_null())
            .and_then(json_nonneg_u64)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .unwrap_or(self.max_account_switches)
    }
}

enum UpstreamBody {
    Crag(CragBodyStream),
    ApiDirect(ApiDirectBodyStream),
}

impl UpstreamBody {
    async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Crag(s) => s.next_chunk().await,
            Self::ApiDirect(s) => s.next_chunk().await,
        }
    }

    async fn collect_bounded(&mut self, max_bytes: usize) -> Result<Bytes, UpstreamStreamError> {
        match self {
            Self::Crag(s) => s.collect_bounded(max_bytes).await,
            Self::ApiDirect(s) => s.collect_bounded(max_bytes).await,
        }
    }
}

struct DispatchedUpstream {
    status: StatusCode,
    headers: HeaderMap,
    body: UpstreamBody,
    via: &'static str,
    account_id: Option<String>,
    vm_id: Option<String>,
    upstream_model: String,
    prepared: PreparedAnthropicBody,
    tool_id_seed: Option<String>,
    native_handoff: bool,
    effective_strict_passthrough: bool,
}

/// RAII guard ensuring `LogSink::clear_inflight` always runs on normal finish, error, or task drop.
struct InflightGuard {
    log_sink: Arc<dyn LogSink>,
    request_id: CompactString,
    cleared: bool,
}

impl InflightGuard {
    fn new(log_sink: Arc<dyn LogSink>, request_id: CompactString, meta: &InflightMeta) -> Self {
        let skipped = meta.log_mode.as_deref() == Some("off");
        if !skipped {
            log_sink.mark_inflight(request_id.as_str(), meta);
        }
        Self {
            log_sink,
            request_id,
            cleared: skipped,
        }
    }

    fn clear_now(&mut self) {
        if !self.cleared {
            self.cleared = true;
            self.log_sink.clear_inflight(self.request_id.as_str());
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.clear_now();
    }
}

struct LastErrorResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    selected_node: Option<NodeKey>,
    vm_id: Option<String>,
    account_id: Option<String>,
    via: &'static str,
    error_code: Option<String>,
    error_message: Option<String>,
    upstream_type: Option<String>,
}

struct PumpMetadata {
    request_id: CompactString,
    api_key: ApiKeyAuthRecord,
    model: CompactString,
    upstream_model: String,
    stream: bool,
    has_tools: bool,
    session_id: Option<String>,
    outbound_session_id: Option<String>,
    reasoning_effort: Option<String>,
    device_id: Option<String>,
    client_ip: Option<String>,
    user_agent: Option<String>,
    node_key: NodeKey,
    vm_id: Option<String>,
    account_id: Option<String>,
    via: &'static str,
    attempt_no: u32,
    attempt_started_ms: u64,
    request_started_at: Instant,
    attempt_started_at: Instant,
    ttft_ms: u64,
    status: StatusCode,
    quota_headers: Option<QuotaHeaders>,
    jev_state: Option<String>,
    selection_reason: Option<String>,
    resolved_cache_ttl: CacheTtl,
    fast_mode: bool,
    inbound_body_json: Option<serde_json::Value>,
    log_cfg: ResolvedRequestLog,
    inbound_headers: HeaderMap,
    response_headers: HeaderMap,
    outbound_capture: Option<DebugOutboundCapture>,
}

pub struct FailoverRunner {
    engine: Arc<SchedulerEngine>,
    auth_store: Arc<dyn AuthStore>,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    log_sink: Arc<dyn LogSink>,
    pre_dispatch: Arc<dyn PreDispatchGate>,
    crag_client: Arc<CragUdsClient>,
    codex_client: Arc<CodexUdsClient>,
    gemini_client: Arc<CragGeminiClient>,
    google_ai_plan_client: Option<Arc<GoogleAiPlanClient>>,
    api_direct_client: Arc<ApiDirectClient>,
    spec_registry: Arc<SpecRegistry>,
    price_catalog: Arc<PriceCatalog>,
    observability: Option<Arc<dyn SidebandObservabilitySink>>,
    sticky_rejected_betas: DashMap<CompactString, HashSet<String>>,
    unfit_cache: Arc<gateway_platform::UnfitFeatureCache>,
    sanitizer_prefix_cache: Arc<std::sync::Mutex<gateway_proto::SanitizerPrefixCache>>,
    conversation_cache_ttl_pin: Arc<std::sync::Mutex<gateway_proto::ConversationCacheTtlPin>>,
    pub(crate) quota_reads: Arc<crate::unified::quota_reads::QuotaReads>,
    previous_responses: Arc<crate::unified::PreviousResponseStore>,
    gemini_tool_continuations: Arc<crate::unified::GeminiToolContinuationStore>,
    gemini_session_presets: Arc<crate::unified::GeminiSessionPresetStore>,
    codex_files: Arc<crate::codex_uds::CodexFileOwnershipRegistry>,
    codex_realtime: Arc<crate::codex_uds::CodexRealtimeCallRegistry>,
    config: FailoverConfig,
}

impl FailoverRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        engine: Arc<SchedulerEngine>,
        auth_store: Arc<dyn AuthStore>,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        log_sink: Arc<dyn LogSink>,
        pre_dispatch: Arc<dyn PreDispatchGate>,
        crag_client: Arc<CragUdsClient>,
        api_direct_client: Arc<ApiDirectClient>,
    ) -> Self {
        Self::with_config(
            engine,
            auth_store,
            fleet_store,
            log_sink,
            pre_dispatch,
            crag_client,
            api_direct_client,
            FailoverConfig::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_config(
        engine: Arc<SchedulerEngine>,
        auth_store: Arc<dyn AuthStore>,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        log_sink: Arc<dyn LogSink>,
        pre_dispatch: Arc<dyn PreDispatchGate>,
        crag_client: Arc<CragUdsClient>,
        api_direct_client: Arc<ApiDirectClient>,
        config: FailoverConfig,
    ) -> Self {
        let project_root = std::env::var("KIN_PROJECT_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let codex_client = Arc::new(CodexUdsClient::new(
            project_root.clone(),
            Arc::clone(&fleet_store),
            Arc::clone(&api_direct_client),
        ));
        let gemini_client = Arc::new(CragGeminiClient::new(
            project_root,
            Arc::clone(&fleet_store),
            Arc::clone(&api_direct_client),
        ));
        Self {
            engine,
            auth_store,
            fleet_store,
            log_sink,
            pre_dispatch,
            crag_client,
            codex_client,
            gemini_client,
            google_ai_plan_client: None,
            api_direct_client,
            spec_registry: Arc::clone(global_spec_registry()),
            price_catalog: Arc::new(PriceCatalog::new()),
            observability: None,
            sticky_rejected_betas: DashMap::new(),
            unfit_cache: Arc::new(gateway_platform::UnfitFeatureCache::default()),
            sanitizer_prefix_cache: Arc::new(std::sync::Mutex::new(
                gateway_proto::SanitizerPrefixCache::new(),
            )),
            conversation_cache_ttl_pin: Arc::new(std::sync::Mutex::new(
                gateway_proto::ConversationCacheTtlPin::default(),
            )),
            quota_reads: Arc::default(),
            previous_responses: Arc::new(crate::unified::PreviousResponseStore::new()),
            gemini_tool_continuations: Arc::new(crate::unified::GeminiToolContinuationStore::new()),
            gemini_session_presets: Arc::new(crate::unified::GeminiSessionPresetStore::new()),
            codex_files: Arc::new(crate::codex_uds::CodexFileOwnershipRegistry::default()),
            codex_realtime: Arc::new(crate::codex_uds::CodexRealtimeCallRegistry::default()),
            config,
        }
    }

    pub fn with_codex_client(mut self, codex_client: Arc<CodexUdsClient>) -> Self {
        self.codex_client = codex_client;
        self
    }

    pub fn with_gemini_client(mut self, gemini_client: Arc<CragGeminiClient>) -> Self {
        self.gemini_client = gemini_client;
        self
    }

    pub fn with_google_ai_plan_client(
        mut self,
        google_ai_plan_client: Arc<GoogleAiPlanClient>,
    ) -> Self {
        self.google_ai_plan_client = Some(google_ai_plan_client);
        self
    }

    pub fn codex_client(&self) -> &Arc<CodexUdsClient> {
        &self.codex_client
    }

    pub fn gemini_client(&self) -> &Arc<CragGeminiClient> {
        &self.gemini_client
    }

    pub fn google_ai_plan_client(&self) -> Option<&Arc<GoogleAiPlanClient>> {
        self.google_ai_plan_client.as_ref()
    }

    pub fn unfit_cache(&self) -> &Arc<gateway_platform::UnfitFeatureCache> {
        &self.unfit_cache
    }

    pub fn sanitizer_prefix_cache(
        &self,
    ) -> &Arc<std::sync::Mutex<gateway_proto::SanitizerPrefixCache>> {
        &self.sanitizer_prefix_cache
    }

    pub fn conversation_cache_ttl_pin(
        &self,
    ) -> &Arc<std::sync::Mutex<gateway_proto::ConversationCacheTtlPin>> {
        &self.conversation_cache_ttl_pin
    }

    pub fn gemini_tool_continuations(&self) -> &Arc<crate::unified::GeminiToolContinuationStore> {
        &self.gemini_tool_continuations
    }

    pub fn gemini_session_presets(&self) -> &Arc<crate::unified::GeminiSessionPresetStore> {
        &self.gemini_session_presets
    }

    pub fn codex_file_registry(&self) -> &Arc<crate::codex_uds::CodexFileOwnershipRegistry> {
        &self.codex_files
    }

    pub fn codex_realtime_registry(&self) -> &Arc<crate::codex_uds::CodexRealtimeCallRegistry> {
        &self.codex_realtime
    }

    /// Resolves prompt cache TTL following Node SSOT (`src/lib/protocol/cache-ttl.mjs`):
    /// `x-kin-cache-ttl` header -> first explicit `5m`/`1h` in inbound body
    /// (`tools -> system -> messages -> root`) -> `routing.compatibility.cache_ttl` -> `1h`,
    /// then pins per-conversation via [`gateway_proto::ConversationCacheTtlPin`].
    pub fn resolve_and_pin_cache_ttl(
        &self,
        headers: &HeaderMap,
        body: Option<&serde_json::Value>,
        routing_raw: &serde_json::Value,
        conversation_key: &str,
    ) -> CacheTtl {
        let header_override = headers.get("x-kin-cache-ttl").and_then(|v| v.to_str().ok());
        let empty = serde_json::Value::Object(serde_json::Map::new());
        let wanted = gateway_proto::resolve_cache_ttl(
            header_override,
            body.unwrap_or(&empty),
            Some(routing_raw),
        );
        let now_ms = self.engine.now_ms();
        self.conversation_cache_ttl_pin
            .lock()
            .unwrap()
            .pin(conversation_key, wanted, now_ms)
    }

    pub fn previous_responses(&self) -> &Arc<crate::unified::PreviousResponseStore> {
        &self.previous_responses
    }

    pub fn with_spec_registry(mut self, spec_registry: Arc<SpecRegistry>) -> Self {
        self.spec_registry = spec_registry;
        self
    }

    pub fn spec_registry(&self) -> &Arc<SpecRegistry> {
        &self.spec_registry
    }

    pub fn with_price_catalog(mut self, price_catalog: Arc<PriceCatalog>) -> Self {
        self.price_catalog = price_catalog;
        self
    }

    pub fn price_catalog(&self) -> &Arc<PriceCatalog> {
        &self.price_catalog
    }

    pub fn with_observability(mut self, observability: Arc<dyn SidebandObservabilitySink>) -> Self {
        self.observability = Some(observability);
        self
    }

    pub fn observability(&self) -> Option<&Arc<dyn SidebandObservabilitySink>> {
        self.observability.as_ref()
    }

    pub fn record_sticky_rejected_beta(
        &self,
        account_key: impl Into<CompactString>,
        beta: impl Into<String>,
    ) {
        let beta_clean = beta.into().trim().to_owned();
        if beta_clean.is_empty() {
            return;
        }
        let key = account_key.into();
        if !self.sticky_rejected_betas.contains_key(&key)
            && self.sticky_rejected_betas.len() >= MAX_STICKY_BETA_ACCOUNTS
        {
            if let Some(first) = self
                .sticky_rejected_betas
                .iter()
                .next()
                .map(|e| e.key().clone())
            {
                self.sticky_rejected_betas.remove(&first);
            }
        }
        self.sticky_rejected_betas
            .entry(key)
            .or_default()
            .insert(beta_clean);
    }

    pub fn sticky_rejected_betas_for(&self, account_key: &str) -> Vec<String> {
        self.sticky_rejected_betas
            .get(account_key)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear_sticky_rejected_betas(&self, account_key: &str) {
        self.sticky_rejected_betas.remove(account_key);
    }

    pub fn engine(&self) -> &Arc<SchedulerEngine> {
        &self.engine
    }

    pub fn auth_store(&self) -> &Arc<dyn AuthStore> {
        &self.auth_store
    }

    pub fn fleet_store(&self) -> &Arc<dyn FleetSnapshotStore> {
        &self.fleet_store
    }

    pub fn log_sink(&self) -> &Arc<dyn LogSink> {
        &self.log_sink
    }

    pub fn pre_dispatch(&self) -> &Arc<dyn PreDispatchGate> {
        &self.pre_dispatch
    }

    pub fn crag_client(&self) -> &Arc<CragUdsClient> {
        &self.crag_client
    }

    pub fn api_direct_client(&self) -> &Arc<ApiDirectClient> {
        &self.api_direct_client
    }

    pub fn config(&self) -> &FailoverConfig {
        &self.config
    }

    /// Execute an Anthropic `/v1/messages` request end-to-end:
    /// 1. `PreDispatchGate::evaluate` strictly before any slot/endpoint acquire;
    /// 2. In-process `SchedulerEngine::acquire`/`switch` guarded by RAII `LeaseGuard`;
    /// 3. Prepare body via `gateway_proto::prepare_anthropic_body` (zero-copy on `strict_passthrough`);
    /// 4. Route to `CragUdsClient` or `ApiDirectClient`;
    /// 5. Write passive quota headers under `TelemetrySource::DataPlane`;
    /// 6. Evaluate 9-gate `evaluate_raw_sse_fast_path_parity` -> `SseStreamProcessor::with_config`;
    /// 7. Compute Anthropic USD pricing + `force_sync_flush` and emit `LogSink` + `AuthStore::record_billing_delta`.
    pub async fn execute_anthropic(
        &self,
        ctx: AnthropicRequestContext,
        req: AnthropicInboundRequest,
    ) -> Result<GatewayStreamResponse, GatewayError> {
        let request_started_at = Instant::now();
        let request_started_ms = self.engine.now_ms();
        let log_cfg = resolve_request_log(&self.fleet_store.routing(), &ctx.headers);
        let flat_headers = flatten_headers(&ctx.headers);
        let user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let messages_tail_text = extract_messages_tail_text(&req.body_json);
        let request_fast_mode = req
            .body_json
            .get("speed")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("fast"));

        // 1. PreDispatchGate strictly BEFORE acquiring any scheduler lease.
        let requested_pool_hdr = ctx
            .headers
            .get("x-vm2api-pool")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pre_pool_id = ctx
            .api_key
            .resolve_requested_pool_id(requested_pool_hdr)
            .unwrap_or_else(|| ctx.origin_pool_id.clone());
        let pool_jev_profile = self
            .engine
            .config_snapshot()
            .get_pool(pre_pool_id.as_str())
            .map(|p| p.jev_profile);
        let pre_input = PreDispatchInput {
            request_id: ctx.request_id.clone(),
            protocol: CompactString::const_new("anthropic.messages"),
            model: req.model.clone(),
            api_key: &ctx.api_key,
            resolved_pool_id: Some(pre_pool_id),
            pool_jev_profile,
            session_id: if req.session_id.is_empty() {
                None
            } else {
                Some(req.session_id.clone())
            },
            device_id: ctx.device_id.clone(),
            client_ip: ctx.client_ip.clone(),
            headers: flat_headers.clone(),
            messages_tail_text,
            refusal_text: gateway_risk::refusal_user_text(&req.body_json),
            is_auto_mode_classifier: gateway_proto::inbound::is_verified_auto_mode_classifier(
                &req.body_json,
                ctx.official_verdict.as_ref().is_some_and(|v| v.official),
            ),
        };

        let (jev_downgrade_pool_id, jev_state) =
            match self.pre_dispatch.evaluate(&pre_input).await? {
                PreDispatchDecision::Allow => (None, None),
                PreDispatchDecision::Downgrade { pool_id, reason } => {
                    (Some(pool_id.as_pool_id().clone()), Some(reason.to_string()))
                }
                PreDispatchDecision::Block {
                    http_status,
                    code,
                    message,
                } => {
                    self.emit_usage_log(UsageLogParams {
                        request_id: &ctx.request_id,
                        api_key: &ctx.api_key,
                        model: &req.model,
                        upstream_model: None,
                        stream: req.stream,
                        has_tools: req.tools_present,
                        session_id: non_empty(&req.session_id),
                        outbound_session_id: None,
                        reasoning_effort: None,
                        device_id: ctx.device_id.as_deref(),
                        client_ip: ctx.client_ip.as_deref(),
                        user_agent: user_agent.as_deref(),
                        status: http_status as i32,
                        upstream_status: None,
                        duration_ms: request_started_at.elapsed().as_millis() as i64,
                        ttft_ms: None,
                        vm_id: None,
                        account_id: None,
                        via: "pre-dispatch",
                        upstream_type: None,
                        attempt_count: 0,
                        final_state: "blocked",
                        stop_reason: None,
                        error_code: Some(code.as_str()),
                        error_message: Some(message.as_str()),
                        intercept: Some(code.as_str()),
                        jev_state: Some("blocked"),
                        usage: None,
                        cost: None,
                        advisor_usage_json: None,
                        inbound_body_json: Some(&req.body_json),
                        inbound_headers: &ctx.headers,
                        log_cfg,
                        outbound_capture: None,
                        response_capture: None,
                        now_ms: self.engine.now_ms(),
                    });
                    return Err(GatewayError::Blocked {
                        http_status,
                        code,
                        message,
                    });
                }
            };

        // 2. Track inflight lifecycle with RAII drop guarantee.
        let mut inflight_guard = InflightGuard::new(
            Arc::clone(&self.log_sink),
            ctx.request_id.clone(),
            &InflightMeta {
                request_id: ctx.request_id.clone(),
                api_key_id: Some(ctx.api_key.id.clone()),
                owner_id: ctx.api_key.owner_id.clone(),
                group_id: group_id_for_log(&ctx.api_key),
                protocol: CompactString::const_new("anthropic.messages"),
                model: req.model.clone(),
                session_id: if req.session_id.is_empty() {
                    None
                } else {
                    Some(req.session_id.clone())
                },
                vm_id: None,
                started_at_ms: request_started_ms,
                phase: CompactString::const_new("acquiring"),
                log_mode: Some(CompactString::const_new(log_cfg.as_str())),
                ..InflightMeta::default()
            },
        );

        let routing_at_start = self.fleet_store.routing();
        let eff_cfg = self.config.resolve_with_routing(&routing_at_start.raw);
        drop(routing_at_start);
        let deadline =
            request_started_at + Duration::from_millis(eff_cfg.total_retry_deadline_ms.max(1));
        let account_cap = eff_cfg.effective_account_cap();
        let max_total_attempts = eff_cfg.max_total_attempts.max(1);

        let base_acquire = self.build_acquire_request_with_context(
            &ctx,
            &req,
            jev_downgrade_pool_id.clone(),
            1,
            vec![],
            &[],
            &self.fleet_store.routing().raw,
            deadline,
        );
        let keep_home_eligible = eff_cfg.keep_session_home
            && !base_acquire.is_admin_diagnostic
            && !base_acquire.is_ephemeral_probe
            && !base_acquire.session_id.is_empty()
            && base_acquire.parent_session_id.is_none();
        let allow_queue = !base_acquire.no_queue;

        // 3. Acquire initial lease in-process (zero IPC) and immediately wrap in RAII `LeaseGuard`.
        let mut acquired = match self.engine.acquire(base_acquire).await {
            Ok(acq) => acq,
            Err(err) => {
                self.emit_usage_log(UsageLogParams {
                    request_id: &ctx.request_id,
                    api_key: &ctx.api_key,
                    model: &req.model,
                    upstream_model: None,
                    stream: req.stream,
                    has_tools: req.tools_present,
                    session_id: non_empty(&req.session_id),
                    outbound_session_id: None,
                    reasoning_effort: None,
                    device_id: ctx.device_id.as_deref(),
                    client_ip: ctx.client_ip.as_deref(),
                    user_agent: user_agent.as_deref(),
                    status: err.http_status_code() as i32,
                    upstream_status: None,
                    duration_ms: request_started_at.elapsed().as_millis() as i64,
                    ttft_ms: None,
                    vm_id: None,
                    account_id: None,
                    via: "rust-scheduler",
                    upstream_type: None,
                    attempt_count: 0,
                    final_state: "scheduler_rejected",
                    stop_reason: None,
                    error_code: Some(format!("{:?}", err.code()).as_str()),
                    error_message: Some(&err.to_string()),
                    intercept: None,
                    jev_state: jev_state.as_deref(),
                    usage: None,
                    cost: None,
                    advisor_usage_json: None,
                    inbound_body_json: Some(&req.body_json),
                    inbound_headers: &ctx.headers,
                    log_cfg,
                    outbound_capture: None,
                    response_capture: None,
                    now_ms: self.engine.now_ms(),
                });
                return Err(GatewayError::Schedule(err));
            }
        };

        let home_node_key = (keep_home_eligible && acquired_with_session_pin(&acquired))
            .then(|| acquired.selected_node.node_key.clone());

        let mut guard = LeaseGuard::with_node(
            Arc::clone(&self.engine),
            acquired.lease_id.clone(),
            acquired.selected_node.node_key.clone(),
        );

        let mut attempt_no: u32 = 1;
        let mut switches_used: usize = 0;
        let mut excluded_nodes: Vec<NodeKey> = Vec::new();
        let mut attempt_model_gated_nodes: Vec<NodeKey> = Vec::new();
        let mut attempted_accounts: HashSet<CompactString> = HashSet::new();
        let mut same_account_retries: HashMap<CompactString, usize> = HashMap::new();
        let mut last_error_response: Option<LastErrorResponse> = None;

        loop {
            let selected = &acquired.selected_node;
            let node_key = selected.node_key.clone();
            let account_key = self.resolve_account_key(selected);
            let exit_id = self.resolve_exit_id(selected);
            guard.set_exit_id(exit_id.clone());
            attempted_accounts.insert(account_key.clone());

            let attempt_started_at = Instant::now();
            let attempt_started_ms = self.engine.now_ms();
            let selection_reason = Some(format!("{:?}", acquired.explain.affinity.why));

            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            if remaining_ms == 0 {
                let fail = FailureReport {
                    http_status: 504,
                    error_class: ErrorClass::Timeout,
                    error_signature: Some("pool_deadline_exceeded".to_owned()),
                    error_message: Some("failover retry deadline exceeded".to_owned()),
                    retry_after_sec: Some(1),
                    quota_headers: None,
                    cooldown_scope: None,
                    exit_id: exit_id.clone(),
                    ..Default::default()
                };
                let _ = guard.release_failure(ReleaseOutcome::Timeout, fail, None);
                return self.finish_with_last_or_error(
                    last_error_response,
                    GatewayError::Upstream("failover retry deadline exceeded".to_owned()),
                    &ctx,
                    &req,
                    user_agent.as_deref(),
                    jev_state.as_deref(),
                    request_started_at,
                    attempt_no,
                );
            }

            // 4. Prepare request body & dispatch to CRAG UDS or Embedded API-Direct.
            let dispatch_res = self
                .dispatch_selected(
                    &acquired,
                    &ctx,
                    &req,
                    &flat_headers,
                    &eff_cfg,
                    attempt_no,
                    remaining_ms,
                )
                .await;

            let mut upstream = match dispatch_res {
                Ok(u) => u,
                Err(DispatchError::Blocked(err)) => {
                    // Fail-closed license denial: non-retryable, never switch.
                    let now_ms = self.engine.now_ms();
                    self.emit_attempt_log(RequestAttemptRow {
                        request_id: ctx.request_id.to_string(),
                        attempt_no: attempt_no as i32,
                        vm_id: Some(selected.node_id.to_string()),
                        account_id: Some(account_key.to_string()),
                        model: Some(req.model.to_string()),
                        selection_reason,
                        started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                        completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                        upstream_status: Some(err.http_status() as i32),
                        error_scope: Some("request".to_owned()),
                        action: Some("stop".to_owned()),
                        downstream_committed: Some(0),
                        terminal_state: Some("blocked".to_owned()),
                        latency_ms: Some(attempt_started_at.elapsed().as_millis() as i64),
                        error_code: Some("crag_license_denied".to_owned()),
                        upstream_type: None,
                        ..Default::default()
                    });
                    let fail = FailureReport {
                        http_status: err.http_status(),
                        error_class: ErrorClass::Client4xx,
                        error_signature: Some("crag_license_denied".to_owned()),
                        error_message: Some(err.to_string()),
                        retry_after_sec: None,
                        quota_headers: None,
                        cooldown_scope: None,
                        exit_id: exit_id.clone(),
                        ..Default::default()
                    };
                    let _ = guard.release_failure(ReleaseOutcome::Error, fail, None);
                    self.emit_usage_log(UsageLogParams {
                        request_id: &ctx.request_id,
                        api_key: &ctx.api_key,
                        model: &req.model,
                        upstream_model: None,
                        stream: req.stream,
                        has_tools: req.tools_present,
                        session_id: non_empty(&req.session_id),
                        outbound_session_id: None,
                        reasoning_effort: None,
                        device_id: ctx.device_id.as_deref(),
                        client_ip: ctx.client_ip.as_deref(),
                        user_agent: user_agent.as_deref(),
                        status: err.http_status() as i32,
                        upstream_status: Some(err.http_status() as i32),
                        duration_ms: request_started_at.elapsed().as_millis() as i64,
                        ttft_ms: None,
                        vm_id: Some(selected.node_id.as_str()),
                        account_id: Some(account_key.as_str()),
                        via: "crag-uds",
                        upstream_type: None,
                        attempt_count: attempt_no as i32,
                        final_state: "blocked",
                        stop_reason: None,
                        error_code: Some("crag_license_denied"),
                        error_message: Some(&err.to_string()),
                        intercept: Some("crag_license_denied"),
                        jev_state: jev_state.as_deref(),
                        usage: None,
                        cost: None,
                        advisor_usage_json: None,
                        inbound_body_json: Some(&req.body_json),
                        inbound_headers: &ctx.headers,
                        log_cfg,
                        outbound_capture: None,
                        response_capture: None,
                        now_ms,
                    });
                    return Err(err);
                }
                Err(DispatchError::Proto(err)) => {
                    let fail = FailureReport {
                        http_status: 400,
                        error_class: ErrorClass::RequestProtocol,
                        error_signature: Some("body_prep_failed".to_owned()),
                        error_message: Some(err.to_string()),
                        retry_after_sec: None,
                        quota_headers: None,
                        cooldown_scope: None,
                        exit_id: exit_id.clone(),
                        ..Default::default()
                    };
                    let _ = guard.release_failure(ReleaseOutcome::Error, fail, None);
                    return Err(GatewayError::Proto(err));
                }
                Err(DispatchError::Transport(err)) => {
                    let hop_ms = attempt_started_at.elapsed().as_millis() as u64;
                    let now_ms = self.engine.now_ms();
                    let failure = FailureReport {
                        http_status: 0,
                        error_class: err.error_class(),
                        error_signature: Some(err.kind.code().to_owned()),
                        error_message: Some(truncate_str(&err.message, 300).to_owned()),
                        retry_after_sec: None,
                        quota_headers: None,
                        cooldown_scope: None,
                        exit_id: exit_id.clone(),
                        ..Default::default()
                    };
                    self.emit_attempt_log(RequestAttemptRow {
                        request_id: ctx.request_id.to_string(),
                        attempt_no: attempt_no as i32,
                        vm_id: Some(selected.node_id.to_string()),
                        account_id: Some(account_key.to_string()),
                        model: Some(req.model.to_string()),
                        selection_reason,
                        started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                        completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                        upstream_status: None,
                        error_scope: Some("transport".to_owned()),
                        action: Some("retry".to_owned()),
                        downstream_committed: Some(0),
                        terminal_state: Some("transport_error".to_owned()),
                        latency_ms: Some(hop_ms as i64),
                        error_code: Some(err.kind.code().to_owned()),
                        ..Default::default()
                    });

                    match self
                        .advance_pre_commit_failure(
                            guard,
                            &node_key,
                            &account_key,
                            failure,
                            true,
                            hop_ms,
                            deadline,
                            attempt_no,
                            switches_used,
                            account_cap,
                            max_total_attempts,
                            &eff_cfg,
                            home_node_key.as_ref(),
                            allow_queue,
                            request_started_at,
                            &mut excluded_nodes,
                            &mut attempt_model_gated_nodes,
                            &attempted_accounts,
                            &mut same_account_retries,
                            &ctx,
                            &req,
                            jev_downgrade_pool_id.clone(),
                        )
                        .await
                    {
                        AdvanceDecision::RetrySame(kept_guard) => {
                            guard = kept_guard;
                            attempt_no += 1;
                            continue;
                        }
                        AdvanceDecision::Switched(next_acq, next_guard) => {
                            switches_used += 1;
                            attempt_no += 1;
                            acquired = *next_acq;
                            guard = next_guard;
                            continue;
                        }
                        AdvanceDecision::Stop(schedule_err) => {
                            let final_err = schedule_err
                                .map(GatewayError::Schedule)
                                .unwrap_or_else(|| GatewayError::Upstream(err.to_string()));
                            return self.finish_with_last_or_error(
                                last_error_response,
                                final_err,
                                &ctx,
                                &req,
                                user_agent.as_deref(),
                                jev_state.as_deref(),
                                request_started_at,
                                attempt_no,
                            );
                        }
                        AdvanceDecision::StopWithResponse(err_resp) => {
                            inflight_guard.clear_now();
                            return self.finish_with_last_or_error(
                                Some(err_resp),
                                GatewayError::Upstream("session_home_slot_busy".to_owned()),
                                &ctx,
                                &req,
                                user_agent.as_deref(),
                                jev_state.as_deref(),
                                request_started_at,
                                attempt_no,
                            );
                        }
                    }
                }
            };

            // 5. Immediately parse passive quota headers and push to `SchedulerEngine` under `DataPlane`.
            let _ = apply_upstream_response_telemetry(
                &self.engine,
                node_key.clone(),
                upstream.status,
                &upstream.headers,
                None,
            );
            let quota_headers = to_scheduler_quota_headers(&upstream.headers);

            // 6. Non-2xx HTTP status: read bounded error body, classify, and decide stop vs switch/retry.
            if !upstream.status.is_success() {
                let err_body = upstream
                    .body
                    .collect_bounded(MAX_ERROR_BODY_BYTES)
                    .await
                    .unwrap_or_default();
                let body_text = String::from_utf8_lossy(&err_body);
                let error_message_truncated = truncate_str(body_text.as_ref(), 300).to_owned();
                let hop_ms = attempt_started_at.elapsed().as_millis() as u64;
                let now_ms = self.engine.now_ms();

                // Re-apply telemetry with body snippet (catches 401/403 auth_dead / org disabled).
                let _ = apply_upstream_response_telemetry(
                    &self.engine,
                    node_key.clone(),
                    upstream.status,
                    &upstream.headers,
                    Some(body_text.as_ref()),
                );

                // Learn sticky-rejected betas from upstream 400 beta rejection errors so subsequent
                // turns atomically strip both the beta header and paired tool/body fields.
                if upstream.status == StatusCode::BAD_REQUEST {
                    let active_spec = self.spec_registry.spec();
                    for beta in
                        extract_rejected_betas_from_error_body(body_text.as_ref(), &active_spec)
                    {
                        self.record_sticky_rejected_beta(account_key.clone(), beta);
                    }
                }

                let class = classify_upstream_http_response(
                    upstream.status,
                    &upstream.headers,
                    Some(body_text.as_ref()),
                    now_ms,
                );
                let is_fable_scoped = is_fable_rate_limited(class.reason.as_str());
                let failure = FailureReport {
                    http_status: upstream.status.as_u16(),
                    error_class: class.error_class,
                    error_signature: Some(class.reason.to_string()),
                    error_message: Some(error_message_truncated.clone()),
                    retry_after_sec: class.retry_after_sec,
                    quota_headers,
                    cooldown_scope: fable_cooldown_scope(class.reason.as_str()),
                    exit_id: exit_id.clone(),
                    wording_only_ban: class.wording_only_ban,
                    upstream_reason: class.upstream_reason.clone(),
                    action_url: class.action_url.clone(),
                    html_or_edge_403: class.html_or_edge_403,
                    quota_exhausted_confirmed: class.quota_exhausted_confirmed,
                };

                let upstream_err_type = extract_upstream_error_type(body_text.as_ref());
                self.emit_attempt_log(RequestAttemptRow {
                    request_id: ctx.request_id.to_string(),
                    attempt_no: attempt_no as i32,
                    vm_id: upstream.vm_id.clone(),
                    account_id: upstream.account_id.clone(),
                    model: Some(req.model.to_string()),
                    selection_reason,
                    started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                    completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                    upstream_status: Some(upstream.status.as_u16() as i32),
                    error_scope: Some(
                        if is_fable_scoped {
                            "model"
                        } else if class.retryable {
                            "account"
                        } else {
                            "request"
                        }
                        .to_owned(),
                    ),
                    action: Some(if class.retryable { "continue" } else { "stop" }.to_owned()),
                    downstream_committed: Some(0),
                    terminal_state: Some("rejected".to_owned()),
                    latency_ms: Some(hop_ms as i64),
                    error_code: Some(class.reason.to_string()),
                    upstream_type: upstream_err_type.clone(),
                    ..Default::default()
                });

                drop(body_text);
                let err_resp = LastErrorResponse {
                    status: upstream.status,
                    headers: upstream.headers,
                    body: err_body,
                    selected_node: Some(node_key.clone()),
                    vm_id: upstream.vm_id.clone(),
                    account_id: upstream.account_id.clone(),
                    via: upstream.via,
                    error_code: Some(class.reason.to_string()),
                    error_message: Some(error_message_truncated),
                    upstream_type: upstream_err_type,
                };

                // Non-retryable (e.g. upstream 400 or refusal intercept): stop immediately!
                if !class.retryable {
                    let _ = guard.release_failure(ReleaseOutcome::Error, failure, None);
                    let routing_snap = self.fleet_store.routing();
                    let (outbound_sid, logged_effort) = extract_anthropic_prepared_log_meta(
                        &upstream.prepared.body_bytes,
                        &req.body_json,
                        &upstream.upstream_model,
                        non_empty(&req.session_id),
                        Some(&routing_snap.raw),
                    );
                    drop(routing_snap);
                    self.emit_usage_log(UsageLogParams {
                        request_id: &ctx.request_id,
                        api_key: &ctx.api_key,
                        model: &req.model,
                        upstream_model: Some(&upstream.upstream_model),
                        stream: req.stream,
                        has_tools: req.tools_present,
                        session_id: non_empty(&req.session_id),
                        outbound_session_id: outbound_sid.as_deref(),
                        reasoning_effort: logged_effort.as_deref(),
                        device_id: ctx.device_id.as_deref(),
                        client_ip: ctx.client_ip.as_deref(),
                        user_agent: user_agent.as_deref(),
                        status: err_resp.status.as_u16() as i32,
                        upstream_status: Some(err_resp.status.as_u16() as i32),
                        duration_ms: request_started_at.elapsed().as_millis() as i64,
                        ttft_ms: None,
                        vm_id: err_resp.vm_id.as_deref(),
                        account_id: err_resp.account_id.as_deref(),
                        via: err_resp.via,
                        upstream_type: err_resp.upstream_type.as_deref(),
                        attempt_count: attempt_no as i32,
                        final_state: if class.refusal { "refusal" } else { "rejected" },
                        stop_reason: if class.refusal { Some("refusal") } else { None },
                        error_code: err_resp.error_code.as_deref(),
                        error_message: err_resp.error_message.as_deref(),
                        intercept: if class.refusal {
                            Some("refusal_intercept")
                        } else {
                            None
                        },
                        jev_state: jev_state.as_deref(),
                        usage: None,
                        cost: None,
                        advisor_usage_json: None,
                        inbound_body_json: Some(&req.body_json),
                        inbound_headers: &ctx.headers,
                        log_cfg,
                        outbound_capture: log_cfg.capture_outbound.then(|| DebugOutboundCapture {
                            body: serde_json::from_slice(&upstream.prepared.body_bytes).ok(),
                            body_source: Some("gateway"),
                            headers: None,
                            cli_final_headers: None,
                        }),
                        response_capture: log_cfg.is_debug().then(|| {
                            DebugResponseCapture::from_bytes(
                                err_resp.status.as_u16(),
                                &err_resp.headers,
                                &err_resp.body,
                                log_cfg.max_debug_body_chars,
                            )
                        }),
                        now_ms,
                    });
                    inflight_guard.clear_now();
                    return Ok(single_chunk_response(
                        err_resp.status,
                        err_resp.headers,
                        err_resp.body,
                        err_resp.selected_node,
                    ));
                }

                last_error_response = Some(err_resp);

                match self
                    .advance_pre_commit_failure(
                        guard,
                        &node_key,
                        &account_key,
                        failure,
                        class.retry_same_account,
                        hop_ms,
                        deadline,
                        attempt_no,
                        switches_used,
                        account_cap,
                        max_total_attempts,
                        &eff_cfg,
                        home_node_key.as_ref(),
                        allow_queue,
                        request_started_at,
                        &mut excluded_nodes,
                        &mut attempt_model_gated_nodes,
                        &attempted_accounts,
                        &mut same_account_retries,
                        &ctx,
                        &req,
                        jev_downgrade_pool_id.clone(),
                    )
                    .await
                {
                    AdvanceDecision::RetrySame(kept_guard) => {
                        guard = kept_guard;
                        attempt_no += 1;
                        continue;
                    }
                    AdvanceDecision::Switched(next_acq, next_guard) => {
                        switches_used += 1;
                        attempt_no += 1;
                        acquired = *next_acq;
                        guard = next_guard;
                        continue;
                    }
                    AdvanceDecision::Stop(schedule_err) => {
                        let fallback_err =
                            schedule_err.map(GatewayError::Schedule).unwrap_or_else(|| {
                                GatewayError::Upstream("upstream retries exhausted".to_owned())
                            });
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            last_error_response,
                            fallback_err,
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                    AdvanceDecision::StopWithResponse(err_resp) => {
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            Some(err_resp),
                            GatewayError::Upstream("session_home_slot_busy".to_owned()),
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                }
            }

            // 7. HTTP 2xx Non-Streaming path.
            if !req.stream {
                match upstream
                    .body
                    .collect_bounded(MAX_NON_STREAM_BODY_BYTES)
                    .await
                {
                    Ok(raw_full_body) => {
                        let now_ms = self.engine.now_ms();
                        let ttft_ms = attempt_started_at.elapsed().as_millis() as u64;
                        let mut full_body = raw_full_body;
                        if !upstream.prepared.tool_name_reverse.is_empty()
                            || upstream.tool_id_seed.is_some()
                        {
                            if let Ok(mut parsed) =
                                serde_json::from_slice::<serde_json::Value>(&full_body)
                            {
                                let mut restored = false;
                                if !upstream.prepared.tool_name_reverse.is_empty() {
                                    restored |= restore_tool_names_in_response(
                                        &mut parsed,
                                        &upstream.prepared.tool_name_reverse,
                                    );
                                }
                                if let Some(ref seed) = upstream.tool_id_seed {
                                    restored |=
                                        restore_non_stream_tool_ids_in_place(&mut parsed, seed);
                                }
                                if restored {
                                    if let Ok(re_encoded) = serde_json::to_vec(&parsed) {
                                        full_body = Bytes::from(re_encoded);
                                        upstream.headers.remove(http::header::CONTENT_LENGTH);
                                    }
                                }
                            }
                        }
                        let meta = parse_non_stream_json_meta(
                            &full_body,
                            upstream.prepared.resolved_cache_ttl,
                            request_fast_mode,
                            upstream.via,
                        );
                        let billing_model = meta
                            .response_model
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(upstream.upstream_model.as_str());
                        let cost = self.price_catalog.calculate_cost(
                            billing_model,
                            &meta.pricing_input,
                            ctx.api_key.rate_multiplier,
                            now_ms as i64,
                        );
                        let force_sync_flush =
                            should_force_sync_flush(&ctx.api_key, cost.actual_cost, now_ms);
                        let total_tokens = usage_total_tokens(&meta.usage);

                        let _ = guard.commit();
                        let _ = guard.release_ok(
                            Some(ttft_ms),
                            if total_tokens > 0 {
                                Some(total_tokens)
                            } else {
                                None
                            },
                            quota_headers,
                        );

                        let routing_snap = self.fleet_store.routing();
                        let (outbound_sid, logged_effort) = extract_anthropic_prepared_log_meta(
                            &upstream.prepared.body_bytes,
                            &req.body_json,
                            billing_model,
                            non_empty(&req.session_id),
                            Some(&routing_snap.raw),
                        );
                        drop(routing_snap);
                        self.emit_attempt_log(RequestAttemptRow {
                            request_id: ctx.request_id.to_string(),
                            attempt_no: attempt_no as i32,
                            vm_id: upstream.vm_id.clone(),
                            account_id: upstream.account_id.clone(),
                            model: Some(req.model.to_string()),
                            selection_reason,
                            started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                            completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                            upstream_status: Some(upstream.status.as_u16() as i32),
                            action: Some("complete".to_owned()),
                            downstream_committed: Some(1),
                            terminal_state: Some("verified".to_owned()),
                            ttft_ms: Some(ttft_ms as i64),
                            latency_ms: Some(ttft_ms as i64),
                            upstream_type: None,
                            ..Default::default()
                        });
                        self.emit_usage_log(UsageLogParams {
                            request_id: &ctx.request_id,
                            api_key: &ctx.api_key,
                            model: &req.model,
                            upstream_model: Some(billing_model),
                            stream: false,
                            has_tools: req.tools_present,
                            session_id: non_empty(&req.session_id),
                            outbound_session_id: outbound_sid.as_deref(),
                            reasoning_effort: logged_effort.as_deref(),
                            device_id: ctx.device_id.as_deref(),
                            client_ip: ctx.client_ip.as_deref(),
                            user_agent: user_agent.as_deref(),
                            status: upstream.status.as_u16() as i32,
                            upstream_status: Some(upstream.status.as_u16() as i32),
                            duration_ms: request_started_at.elapsed().as_millis() as i64,
                            ttft_ms: Some(ttft_ms as i64),
                            vm_id: upstream.vm_id.as_deref(),
                            account_id: upstream.account_id.as_deref(),
                            via: upstream.via,
                            upstream_type: None,
                            attempt_count: attempt_no as i32,
                            final_state: "verified",
                            stop_reason: meta.stop_reason.as_deref(),
                            error_code: None,
                            error_message: None,
                            intercept: None,
                            jev_state: jev_state.as_deref(),
                            usage: Some(&meta.usage),
                            cost: Some(&cost),
                            advisor_usage_json: meta.advisor_usage_json.as_deref(),
                            inbound_body_json: Some(&req.body_json),
                            inbound_headers: &ctx.headers,
                            log_cfg,
                            outbound_capture: log_cfg.capture_outbound.then(|| {
                                DebugOutboundCapture {
                                    body: serde_json::from_slice(&upstream.prepared.body_bytes)
                                        .ok(),
                                    body_source: Some("gateway"),
                                    headers: None,
                                    cli_final_headers: None,
                                }
                            }),
                            response_capture: log_cfg.is_debug().then(|| {
                                DebugResponseCapture::from_bytes(
                                    upstream.status.as_u16(),
                                    &upstream.headers,
                                    &full_body,
                                    log_cfg.max_debug_body_chars,
                                )
                            }),
                            now_ms,
                        });
                        let _ = self
                            .auth_store
                            .record_billing_delta(BillingDelta {
                                api_key_id: ctx.api_key.id.clone(),
                                requests: 1,
                                tokens_in: meta.usage.input_tokens,
                                tokens_out: meta.usage.output_tokens,
                                cache_read: meta.usage.cache_read_input_tokens,
                                cache_write: meta.usage.cache_creation_input_tokens,
                                cost_usd: cost.actual_cost,
                                now_ms,
                                force_sync_flush,
                            })
                            .await;
                        inflight_guard.clear_now();
                        return Ok(single_chunk_response(
                            upstream.status,
                            upstream.headers,
                            full_body,
                            Some(node_key),
                        ));
                    }
                    Err(err) => {
                        let hop_ms = attempt_started_at.elapsed().as_millis() as u64;
                        let failure = FailureReport {
                            http_status: upstream.status.as_u16(),
                            error_class: err.error_class(),
                            error_signature: Some(err.kind.code().to_owned()),
                            error_message: Some(truncate_str(&err.message, 300).to_owned()),
                            retry_after_sec: None,
                            quota_headers,
                            cooldown_scope: None,
                            exit_id: exit_id.clone(),
                            ..Default::default()
                        };
                        match self
                            .advance_pre_commit_failure(
                                guard,
                                &node_key,
                                &account_key,
                                failure,
                                true,
                                hop_ms,
                                deadline,
                                attempt_no,
                                switches_used,
                                account_cap,
                                max_total_attempts,
                                &eff_cfg,
                                home_node_key.as_ref(),
                                allow_queue,
                                request_started_at,
                                &mut excluded_nodes,
                                &mut attempt_model_gated_nodes,
                                &attempted_accounts,
                                &mut same_account_retries,
                                &ctx,
                                &req,
                                jev_downgrade_pool_id.clone(),
                            )
                            .await
                        {
                            AdvanceDecision::RetrySame(kept_guard) => {
                                guard = kept_guard;
                                attempt_no += 1;
                                continue;
                            }
                            AdvanceDecision::Switched(next_acq, next_guard) => {
                                switches_used += 1;
                                attempt_no += 1;
                                acquired = *next_acq;
                                guard = next_guard;
                                continue;
                            }
                            AdvanceDecision::Stop(schedule_err) => {
                                let final_err = schedule_err
                                    .map(GatewayError::Schedule)
                                    .unwrap_or_else(|| GatewayError::Upstream(err.to_string()));
                                inflight_guard.clear_now();
                                return self.finish_with_last_or_error(
                                    last_error_response,
                                    final_err,
                                    &ctx,
                                    &req,
                                    user_agent.as_deref(),
                                    jev_state.as_deref(),
                                    request_started_at,
                                    attempt_no,
                                );
                            }
                            AdvanceDecision::StopWithResponse(err_resp) => {
                                inflight_guard.clear_now();
                                return self.finish_with_last_or_error(
                                    Some(err_resp),
                                    GatewayError::Upstream("session_home_slot_busy".to_owned()),
                                    &ctx,
                                    &req,
                                    user_agent.as_deref(),
                                    jev_state.as_deref(),
                                    request_started_at,
                                    attempt_no,
                                );
                            }
                        }
                    }
                }
            }

            // 8. HTTP 2xx Streaming path via 9-gate `evaluate_raw_sse_fast_path_parity` + `SseStreamProcessor::with_config`.
            let channel_cap = self.config.stream_channel_capacity.max(8);
            let (body_tx, body_rx) = mpsc::channel::<Bytes>(channel_cap);
            let tx_watch = body_tx.clone();
            let (transform_plan, mut sse_config) =
                self.build_sse_pipeline_config(&ctx, &req, &upstream);
            if log_cfg.is_debug() {
                sse_config.max_response_capture_bytes = log_cfg.max_debug_body_chars;
            }
            let mut processor = SseStreamProcessor::with_config(
                eff_cfg.delivery_mode,
                transform_plan,
                sse_config,
                body_tx,
            );

            let mut pre_commit_stream_err: Option<UpstreamStreamError> = None;
            let mut committed_first_byte = false;

            while let Some(chunk_res) = upstream.body.next_chunk().await {
                match chunk_res {
                    Ok(chunk) => {
                        if let Err(proto_err) = processor.push_chunk(&chunk).await {
                            let _ = guard.release_aborted(Some(proto_err.to_string()));
                            return Err(GatewayError::Proto(proto_err));
                        }
                        if eff_cfg.delivery_mode == SseMode::Realtime
                            && tx_watch.capacity() < channel_cap
                        {
                            // First downstream byte emitted -> COMMIT immediately (stops any switch!).
                            committed_first_byte = true;
                            break;
                        }
                    }
                    Err(stream_err) => {
                        pre_commit_stream_err = Some(stream_err);
                        break;
                    }
                }
            }

            if let Some(stream_err) = pre_commit_stream_err {
                // Failed BEFORE downstream commit -> eligible for pre-commit failover switch!
                let hop_ms = attempt_started_at.elapsed().as_millis() as u64;
                let now_ms = self.engine.now_ms();
                let failure = FailureReport {
                    http_status: upstream.status.as_u16(),
                    error_class: stream_err.error_class(),
                    error_signature: Some(stream_err.kind.code().to_owned()),
                    error_message: Some(truncate_str(&stream_err.message, 300).to_owned()),
                    retry_after_sec: None,
                    quota_headers,
                    cooldown_scope: None,
                    exit_id: exit_id.clone(),
                    ..Default::default()
                };
                self.emit_attempt_log(RequestAttemptRow {
                    request_id: ctx.request_id.to_string(),
                    attempt_no: attempt_no as i32,
                    vm_id: upstream.vm_id.clone(),
                    account_id: upstream.account_id.clone(),
                    model: Some(req.model.to_string()),
                    selection_reason,
                    started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                    completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                    upstream_status: Some(upstream.status.as_u16() as i32),
                    error_scope: Some("stream".to_owned()),
                    action: Some("continue".to_owned()),
                    downstream_committed: Some(0),
                    terminal_state: Some("incomplete".to_owned()),
                    latency_ms: Some(hop_ms as i64),
                    error_code: Some(stream_err.kind.code().to_owned()),
                    upstream_type: None,
                    ..Default::default()
                });

                match self
                    .advance_pre_commit_failure(
                        guard,
                        &node_key,
                        &account_key,
                        failure,
                        true,
                        hop_ms,
                        deadline,
                        attempt_no,
                        switches_used,
                        account_cap,
                        max_total_attempts,
                        &eff_cfg,
                        home_node_key.as_ref(),
                        allow_queue,
                        request_started_at,
                        &mut excluded_nodes,
                        &mut attempt_model_gated_nodes,
                        &attempted_accounts,
                        &mut same_account_retries,
                        &ctx,
                        &req,
                        jev_downgrade_pool_id.clone(),
                    )
                    .await
                {
                    AdvanceDecision::RetrySame(kept_guard) => {
                        guard = kept_guard;
                        attempt_no += 1;
                        continue;
                    }
                    AdvanceDecision::Switched(next_acq, next_guard) => {
                        switches_used += 1;
                        attempt_no += 1;
                        acquired = *next_acq;
                        guard = next_guard;
                        continue;
                    }
                    AdvanceDecision::Stop(schedule_err) => {
                        let final_err = schedule_err
                            .map(GatewayError::Schedule)
                            .unwrap_or_else(|| GatewayError::Upstream(stream_err.to_string()));
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            last_error_response,
                            final_err,
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                    AdvanceDecision::StopWithResponse(err_resp) => {
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            Some(err_resp),
                            GatewayError::Upstream("session_home_slot_busy".to_owned()),
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                }
            }

            if committed_first_byte {
                // Realtime post-commit: lock in lease commit and hand remaining stream to background pump.
                let ttft_ms = attempt_started_at.elapsed().as_millis() as u64;
                let _ = guard.commit();

                let routing_snap = self.fleet_store.routing();
                let (outbound_sid, logged_effort) = extract_anthropic_prepared_log_meta(
                    &upstream.prepared.body_bytes,
                    &req.body_json,
                    &upstream.upstream_model,
                    non_empty(&req.session_id),
                    Some(&routing_snap.raw),
                );
                let keepalive_ms =
                    gateway_proto::stream_keepalive_ms(Some(&routing_snap.raw), Some(15_000));
                drop(routing_snap);
                let pump_meta = PumpMetadata {
                    request_id: ctx.request_id.clone(),
                    api_key: ctx.api_key.clone(),
                    model: req.model.clone(),
                    upstream_model: upstream.upstream_model,
                    stream: true,
                    has_tools: req.tools_present,
                    session_id: non_empty(&req.session_id).map(str::to_owned),
                    outbound_session_id: outbound_sid,
                    reasoning_effort: logged_effort,
                    device_id: ctx
                        .device_id
                        .as_deref()
                        .map(str::to_owned)
                        .or_else(|| extract_device_id_from_body(Some(&req.body_json))),
                    client_ip: ctx.client_ip.as_deref().map(str::to_owned),
                    user_agent,
                    node_key: node_key.clone(),
                    vm_id: upstream.vm_id,
                    account_id: upstream.account_id,
                    via: upstream.via,
                    attempt_no,
                    attempt_started_ms,
                    request_started_at,
                    attempt_started_at,
                    ttft_ms,
                    status: upstream.status,
                    quota_headers,
                    jev_state,
                    selection_reason,
                    resolved_cache_ttl: upstream.prepared.resolved_cache_ttl,
                    fast_mode: request_fast_mode,
                    inbound_body_json: (log_cfg.is_debug() || self.observability.is_some())
                        .then(|| req.body_json.clone()),
                    log_cfg,
                    inbound_headers: ctx.headers.clone(),
                    response_headers: upstream.headers.clone(),
                    outbound_capture: log_cfg.capture_outbound.then(|| DebugOutboundCapture {
                        body: serde_json::from_slice(&upstream.prepared.body_bytes).ok(),
                        body_source: Some("gateway"),
                        headers: None,
                        cli_final_headers: None,
                    }),
                };

                let engine = Arc::clone(&self.engine);
                let log_sink = Arc::clone(&self.log_sink);
                let auth_store = Arc::clone(&self.auth_store);
                let price_catalog = Arc::clone(&self.price_catalog);
                let observability = self.observability.clone();
                let upstream_body = upstream.body;

                tokio::spawn(async move {
                    run_committed_stream_pump(
                        engine,
                        log_sink,
                        auth_store,
                        price_catalog,
                        observability,
                        guard,
                        inflight_guard,
                        processor,
                        tx_watch,
                        upstream_body,
                        keepalive_ms,
                        pump_meta,
                    )
                    .await;
                });

                return Ok(GatewayStreamResponse {
                    status: upstream.status,
                    headers: upstream.headers,
                    body_rx,
                    selected_node: Some(node_key),
                });
            }

            // Stream reached EOF before realtime handoff (either Verified mode or tiny/empty response).
            let outcome = processor.finish().await?;
            let emitted_any = outcome.committed || tx_watch.capacity() < channel_cap;
            drop(tx_watch);

            if !emitted_any {
                // Empty 200 stream with 0 emitted bytes (still pre-commit!) -> retry/switch!
                let hop_ms = attempt_started_at.elapsed().as_millis() as u64;
                let now_ms = self.engine.now_ms();
                let failure = FailureReport {
                    http_status: upstream.status.as_u16(),
                    error_class: outcome.error_class.unwrap_or(ErrorClass::Server5xx),
                    error_signature: Some("empty_response".to_owned()),
                    error_message: Some("upstream stream ended without output".to_owned()),
                    retry_after_sec: None,
                    quota_headers,
                    cooldown_scope: None,
                    exit_id: exit_id.clone(),
                    ..Default::default()
                };
                self.emit_attempt_log(RequestAttemptRow {
                    request_id: ctx.request_id.to_string(),
                    attempt_no: attempt_no as i32,
                    vm_id: upstream.vm_id.clone(),
                    account_id: upstream.account_id.clone(),
                    model: Some(req.model.to_string()),
                    selection_reason,
                    started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                    completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                    upstream_status: Some(upstream.status.as_u16() as i32),
                    error_scope: Some("stream".to_owned()),
                    action: Some("continue".to_owned()),
                    downstream_committed: Some(0),
                    terminal_state: Some("incomplete".to_owned()),
                    latency_ms: Some(hop_ms as i64),
                    error_code: Some("empty_response".to_owned()),
                    upstream_type: None,
                    ..Default::default()
                });
                match self
                    .advance_pre_commit_failure(
                        guard,
                        &node_key,
                        &account_key,
                        failure,
                        true,
                        hop_ms,
                        deadline,
                        attempt_no,
                        switches_used,
                        account_cap,
                        max_total_attempts,
                        &eff_cfg,
                        home_node_key.as_ref(),
                        allow_queue,
                        request_started_at,
                        &mut excluded_nodes,
                        &mut attempt_model_gated_nodes,
                        &attempted_accounts,
                        &mut same_account_retries,
                        &ctx,
                        &req,
                        jev_downgrade_pool_id.clone(),
                    )
                    .await
                {
                    AdvanceDecision::RetrySame(kept_guard) => {
                        guard = kept_guard;
                        attempt_no += 1;
                        continue;
                    }
                    AdvanceDecision::Switched(next_acq, next_guard) => {
                        switches_used += 1;
                        attempt_no += 1;
                        acquired = *next_acq;
                        guard = next_guard;
                        continue;
                    }
                    AdvanceDecision::Stop(schedule_err) => {
                        let final_err =
                            schedule_err.map(GatewayError::Schedule).unwrap_or_else(|| {
                                GatewayError::Upstream(
                                    "upstream stream ended without output".to_owned(),
                                )
                            });
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            last_error_response,
                            final_err,
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                    AdvanceDecision::StopWithResponse(err_resp) => {
                        inflight_guard.clear_now();
                        return self.finish_with_last_or_error(
                            Some(err_resp),
                            GatewayError::Upstream("session_home_slot_busy".to_owned()),
                            &ctx,
                            &req,
                            user_agent.as_deref(),
                            jev_state.as_deref(),
                            request_started_at,
                            attempt_no,
                        );
                    }
                }
            }

            // Completed Verified / single-shot stream cleanly.
            let now_ms = self.engine.now_ms();
            let ttft_ms = attempt_started_at.elapsed().as_millis() as u64;
            let pricing_in = UnifiedPricingInput {
                input_tokens: outcome.usage.input_tokens,
                output_tokens: outcome.usage.output_tokens,
                cache_read_tokens: outcome.usage.cache_read_input_tokens,
                cache_creation_tokens: outcome.usage.cache_creation_input_tokens,
                cache_ttl: Some(upstream.prepared.resolved_cache_ttl),
                speed: request_fast_mode.then(|| "fast".to_owned()),
                channel: PricingChannelContext {
                    via: Some(upstream.via.to_owned()),
                    auth_method: None,
                },
                ..UnifiedPricingInput::default()
            };
            let cost = self.price_catalog.calculate_cost(
                &upstream.upstream_model,
                &pricing_in,
                ctx.api_key.rate_multiplier,
                now_ms as i64,
            );
            let force_sync_flush = should_force_sync_flush(&ctx.api_key, cost.actual_cost, now_ms);
            let total_tokens = usage_total_tokens(&outcome.usage);

            let _ = guard.commit();
            let _ = guard.release_ok(
                Some(ttft_ms),
                if total_tokens > 0 {
                    Some(total_tokens)
                } else {
                    None
                },
                quota_headers,
            );
            let routing_snap = self.fleet_store.routing();
            let (outbound_sid, logged_effort) = extract_anthropic_prepared_log_meta(
                &upstream.prepared.body_bytes,
                &req.body_json,
                &upstream.upstream_model,
                non_empty(&req.session_id),
                Some(&routing_snap.raw),
            );
            drop(routing_snap);
            self.emit_attempt_log(RequestAttemptRow {
                request_id: ctx.request_id.to_string(),
                attempt_no: attempt_no as i32,
                vm_id: upstream.vm_id.clone(),
                account_id: upstream.account_id.clone(),
                model: Some(req.model.to_string()),
                selection_reason,
                started_at: Some(format_utc_rfc3339_ms(attempt_started_ms)),
                completed_at: Some(format_utc_rfc3339_ms(now_ms)),
                upstream_status: Some(upstream.status.as_u16() as i32),
                action: Some("complete".to_owned()),
                downstream_committed: Some(1),
                terminal_state: Some(
                    if outcome.terminal_verified {
                        "verified"
                    } else {
                        "completed"
                    }
                    .to_owned(),
                ),
                ttft_ms: Some(ttft_ms as i64),
                latency_ms: Some(ttft_ms as i64),
                upstream_type: None,
                ..Default::default()
            });
            self.emit_usage_log(UsageLogParams {
                request_id: &ctx.request_id,
                api_key: &ctx.api_key,
                model: &req.model,
                upstream_model: Some(&upstream.upstream_model),
                stream: true,
                has_tools: req.tools_present,
                session_id: non_empty(&req.session_id),
                outbound_session_id: outbound_sid.as_deref(),
                reasoning_effort: logged_effort.as_deref(),
                device_id: ctx.device_id.as_deref(),
                client_ip: ctx.client_ip.as_deref(),
                user_agent: user_agent.as_deref(),
                status: upstream.status.as_u16() as i32,
                upstream_status: Some(upstream.status.as_u16() as i32),
                duration_ms: request_started_at.elapsed().as_millis() as i64,
                ttft_ms: Some(ttft_ms as i64),
                vm_id: upstream.vm_id.as_deref(),
                account_id: upstream.account_id.as_deref(),
                via: upstream.via,
                upstream_type: None,
                attempt_count: attempt_no as i32,
                final_state: "verified",
                stop_reason: outcome.stop_reason.as_deref(),
                error_code: None,
                error_message: None,
                intercept: None,
                jev_state: jev_state.as_deref(),
                usage: Some(&outcome.usage),
                cost: Some(&cost),
                advisor_usage_json: None,
                inbound_body_json: Some(&req.body_json),
                inbound_headers: &ctx.headers,
                log_cfg,
                outbound_capture: log_cfg.capture_outbound.then(|| DebugOutboundCapture {
                    body: serde_json::from_slice(&upstream.prepared.body_bytes).ok(),
                    body_source: Some("gateway"),
                    headers: None,
                    cli_final_headers: outcome.outbound_headers.clone(),
                }),
                response_capture: outcome.captured_response.map(|cap| {
                    DebugResponseCapture::from_captured_sse(
                        upstream.status.as_u16(),
                        &upstream.headers,
                        cap,
                    )
                }),
                now_ms,
            });
            let _ = self
                .auth_store
                .record_billing_delta(BillingDelta {
                    api_key_id: ctx.api_key.id.clone(),
                    requests: 1,
                    tokens_in: outcome.usage.input_tokens,
                    tokens_out: outcome.usage.output_tokens,
                    cache_read: outcome.usage.cache_read_input_tokens,
                    cache_write: outcome.usage.cache_creation_input_tokens,
                    cost_usd: cost.actual_cost,
                    now_ms,
                    force_sync_flush,
                })
                .await;
            inflight_guard.clear_now();
            return Ok(GatewayStreamResponse {
                status: upstream.status,
                headers: upstream.headers,
                body_rx,
                selected_node: Some(node_key),
            });
        }
    }

    /// Build `AcquireRequest` with strict tenant (`owner_id`), model (`allowed_models`), and
    /// key-bound `default_pool_id` isolation (never trusting external headers as `default_pool_id`).
    pub fn build_acquire_request(
        &self,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        jev_downgrade_pool_id: Option<PoolId>,
        attempt_no: u32,
        exclude_nodes: Vec<NodeKey>,
    ) -> AcquireRequest {
        let routing_snap = self.fleet_store.routing();
        let eff_cfg = self.config.resolve_with_routing(&routing_snap.raw);
        let deadline =
            Instant::now() + Duration::from_millis(eff_cfg.total_retry_deadline_ms.max(1));
        self.build_acquire_request_with_context(
            ctx,
            req,
            jev_downgrade_pool_id,
            attempt_no,
            exclude_nodes,
            &[],
            &routing_snap.raw,
            deadline,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_acquire_request_with_context(
        &self,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        jev_downgrade_pool_id: Option<PoolId>,
        attempt_no: u32,
        mut exclude_nodes: Vec<NodeKey>,
        attempt_model_gated: &[NodeKey],
        routing_raw: &serde_json::Value,
        deadline: Instant,
    ) -> AcquireRequest {
        let (pool_binding_mode, default_pool_id, allowed_pool_ids) = ctx
            .api_key
            .resolve_scheduler_pool_scope(&ctx.origin_pool_id);
        let afo_snap = self.fleet_store.afo_runtime();
        let afo_buyer_scope = afo_snap.resolve_buyer_scope(
            &ctx.api_key,
            &self.fleet_store.list_vms(),
            &self.fleet_store.list_api_endpoints(),
        );
        let (allowed_node_keys, sched_owner_id, strict_tenant_only) = if let Some(ref scope) =
            afo_buyer_scope
        {
            let (owner, strict) = scope.resolve_scheduler_owner_scope(ModelFamily::Claude);
            (
                scope.resolve_allowed_node_keys(ModelFamily::Claude),
                owner,
                strict,
            )
        } else {
            let allowed_node_keys: Vec<NodeKey> =
                if pool_binding_mode == PoolBindingMode::StrictPool || !allowed_pool_ids.is_empty()
                {
                    Vec::new()
                } else {
                    crate::unified::resolve_legacy_allowed_node_keys(
                        &ctx.api_key,
                        ModelFamily::Claude,
                        self.fleet_store.as_ref(),
                    )
                };
            let (owner, strict) = ctx.api_key.resolve_scheduler_owner_scope(false);
            (allowed_node_keys, owner, strict)
        };
        let allowed_models = ctx
            .api_key
            .effective_scheduler_allowed_models(req.model.as_str());
        let lower_model = req.model.to_ascii_lowercase();

        let resolved_session = gateway_proto::resolve_scheduler_session_identity_with_model(
            &gateway_proto::SessionIdentityInput {
                request_id: ctx.request_id.as_str(),
                pool_id: ctx.origin_pool_id.as_str(),
                api_key_id: ctx.api_key.id.as_str(),
                machine_id: ctx.device_id.as_deref(),
                explicit_metadata_session_id: req.session_id.as_str(),
                explicit_parent_session_id: req.parent_session_id.as_deref(),
                headers: &ctx.headers,
                body_json: &req.body_json,
            },
            Some(req.model.as_str()),
        );
        let parent_session_id = resolved_session
            .parent_session_id
            .or_else(|| req.parent_session_id.clone());
        let is_auxiliary_or_side_call = ctx.is_official_auxiliary()
            || resolved_session.session_id_source.as_deref() == Some("summary_fork")
            || gateway_proto::is_official_auxiliary_request(
                &req.body_json,
                ctx.official_verdict.as_ref(),
            )
            || gateway_proto::is_session_side_call(&req.body_json);
        let is_ephemeral_probe = resolved_session.is_ephemeral_probe || is_auxiliary_or_side_call;
        let skip_session_gate = resolved_session.session_id_source.is_none() || is_ephemeral_probe;
        let now_ms = self.engine.now_ms();
        let keep_pin_on_model_gate = crate::unified::keep_pin_on_model_gate_enabled(routing_raw);
        let session_affinity_first = crate::unified::session_affinity_first_enabled(routing_raw);
        let mut model_gated_node_keys = crate::unified::collect_model_gated_nodes_for_request(
            self.fleet_store.as_ref(),
            req.model.as_str(),
            None,
            ModelFamily::Claude,
            now_ms,
        );
        for nk in attempt_model_gated {
            if !model_gated_node_keys.contains(nk) {
                model_gated_node_keys.push(nk.clone());
            }
        }
        for nk in &model_gated_node_keys {
            if !exclude_nodes.contains(nk) {
                exclude_nodes.push(nk.clone());
            }
        }
        let continuing_node_keys = if resolved_session.session_id_source.is_some()
            && !resolved_session.session_id.is_empty()
        {
            self.engine.continuing_node_keys_for_session(
                resolved_session.session_id.as_str(),
                Some("anthropic"),
            )
        } else {
            vec![]
        };

        AcquireRequest {
            request_id: ctx.request_id.clone(),
            attempt_no,
            controller_epoch: self.config.controller_epoch.clone(),
            min_config_version: self.config.min_config_version,
            origin_pool_id: ctx.origin_pool_id.clone(),
            jev_downgrade_pool_id,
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
            model: req.model.clone(),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic.messages"),
            machine_id: ctx.device_id.clone(),
            session_id: resolved_session.session_id,
            legacy_session_id: resolved_session.legacy_session_id,
            session_id_source: resolved_session.session_id_source,
            parent_session_id,
            is_ephemeral_probe,
            no_queue: false,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes,
            keep_pin_on_model_gate,
            model_gated_node_keys,
            skip_session_gate,
            session_affinity_first,
            continuing_node_keys,
            quota_group: None,
            is_large_cold: req.is_large_cold,
            estimated_uncached_tokens: req.estimated_uncached_tokens,
            verified_quota_read: None,
            is_fable_model: lower_model.contains("fable") || lower_model.contains("mythos"),
            model_group: None,
            bypass_model_group_quota: false,
            // This legacy entry hard-excludes every failed node through `exclude_nodes` (a strict
            // superset of `execute_unified`'s transient set), so no node is left to re-try only
            // after a recovery wait: the transient set is empty by construction.
            transient_tried_nodes: Vec::new(),
            // Same rule as `execute_unified` for the Claude family: trailing tool results are only
            // extracted for Gemini there, so a turn is a tool continuation only when it carries a
            // stateful `previous_response_id`.
            is_tool_continuation: req
                .body_json
                .get("previous_response_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            max_wait_ms: Some(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            ),
        }
    }

    /// Evaluate the 9-gate `evaluate_raw_sse_fast_path_parity` check and build the matching
    /// `(SseTransformPlan, SseProcessorConfig)` (never hardcoding `RawFastPath`).
    fn build_sse_pipeline_config(
        &self,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        upstream: &DispatchedUpstream,
    ) -> (SseTransformPlan, SseProcessorConfig) {
        let mut gate_input = ctx.raw_sse_gate_overrides.clone().unwrap_or_default();
        gate_input.stream = req.stream;
        gate_input.protocol = CompactString::const_new("anthropic.messages");
        gate_input.strict_passthrough = upstream.effective_strict_passthrough;
        if upstream.prepared.mutated && !upstream.effective_strict_passthrough {
            gate_input.slot_rewrite_active = true;
        }
        if !upstream.prepared.tool_name_reverse.is_empty() {
            gate_input.tool_name_restore_active = true;
        }
        if upstream.tool_id_seed.is_some() {
            gate_input.tool_id_restore_active = true;
        }
        if !upstream.effective_strict_passthrough {
            gate_input.error_remapper_active = true;
        }

        let decision = evaluate_raw_sse_fast_path_parity(&gate_input);
        let plan = if decision.eligible {
            SseTransformPlan::RawFastPath
        } else {
            SseTransformPlan::StatefulTransform(SseTransformOptions {
                tool_name_restore: upstream.prepared.tool_name_reverse.clone(),
                tool_id_restore: BTreeMap::new(),
                strip_slot_markers: gate_input.slot_rewrite_active,
                remap_errors: gate_input.error_remapper_active
                    && !(gate_input.strict_passthrough && gate_input.panel_diagnostics),
            })
        };

        let sse_cfg = SseProcessorConfig {
            native_handoff: upstream.native_handoff,
            strict_passthrough: upstream.effective_strict_passthrough,
            panel_diagnostics: gate_input.panel_diagnostics,
            tool_id_seed: upstream.tool_id_seed.clone(),
            ..Default::default()
        };
        (plan, sse_cfg)
    }

    fn resolve_account_key(&self, selected: &scheduler_proto::SelectedNodeInfo) -> CompactString {
        match selected.node_type {
            NodeType::ClaudeVm => self
                .fleet_store
                .get_vm(selected.node_id.as_str())
                .and_then(|vm| vm.account_id.clone())
                .unwrap_or_else(|| selected.node_key.clone()),
            _ => selected.node_key.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_selected(
        &self,
        acquired: &AcquireResponse,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        flat_headers: &BTreeMap<String, String>,
        eff_cfg: &FailoverConfig,
        attempt_no: u32,
        remaining_ms: u64,
    ) -> Result<DispatchedUpstream, DispatchError> {
        let selected = &acquired.selected_node;
        let first_byte_ms = eff_cfg.first_byte_timeout_ms.min(remaining_ms).max(1);
        let idle_ms = eff_cfg.stream_idle_timeout_ms;
        let routing = self.fleet_store.routing();
        let active_spec = self.spec_registry.spec();
        let is_official = ctx.is_official_traffic();
        let is_official_auxiliary = ctx.is_official_auxiliary();
        let official_tier = ctx.official_verdict.as_ref().map(|v| v.tier);
        let effective_native_handoff = ctx.native_handoff.unwrap_or(self.config.native_handoff_v1);

        let merge_sticky_rejected_betas =
            |target_account_id: &str, node_key: &str| -> Vec<String> {
                let mut merged: HashSet<String> = HashSet::new();
                for b in &ctx.sticky_rejected_betas {
                    let t = b.trim();
                    if !t.is_empty() {
                        merged.insert(t.to_owned());
                    }
                }
                for b in self.sticky_rejected_betas_for(target_account_id) {
                    merged.insert(b);
                }
                if node_key != target_account_id {
                    for b in self.sticky_rejected_betas_for(node_key) {
                        merged.insert(b);
                    }
                }
                let mut out: Vec<String> = merged.into_iter().collect();
                out.sort();
                out
            };

        let pinned_cache_ttl = if ctx.body_prep_options.is_none() {
            Some(self.resolve_and_pin_cache_ttl(
                &ctx.headers,
                Some(&req.body_json),
                &routing.raw,
                req.session_id.as_str(),
            ))
        } else {
            None
        };

        let build_prep_opts = |target_account_id: String,
                               sticky_betas: Vec<String>,
                               fixed_official_dedup: bool,
                               effective_strict_passthrough: bool|
         -> AnthropicBodyPrepOptions {
            let mut opts =
                ctx.body_prep_options
                    .clone()
                    .unwrap_or_else(|| AnthropicBodyPrepOptions {
                        strict_passthrough: effective_strict_passthrough,
                        official: is_official,
                        eager_tool_streaming: eager_tool_streaming_enabled(Some(&routing.raw)),
                        cache_ttl: pinned_cache_ttl.unwrap_or(CacheTtl::OneHour),
                        cache_breakpoints: Some(CacheBreakpointConfig::from_routing(&routing.raw)),
                        ..Default::default()
                    });
            opts.strict_passthrough = effective_strict_passthrough;
            if opts.spec.is_none() {
                opts.spec = Some(Arc::clone(&active_spec));
            }
            if opts.official_tier.is_none() {
                opts.official_tier = official_tier;
            }
            if is_official_auxiliary {
                opts.official_auxiliary = true;
            }
            if fixed_official_dedup && !opts.official_auxiliary {
                opts.fixed_official_dedup = true;
            }
            if !sticky_betas.is_empty() {
                let mut combined: HashSet<String> = opts.sticky_rejected_betas.drain(..).collect();
                combined.extend(sticky_betas);
                let mut sorted: Vec<String> = combined.into_iter().collect();
                sorted.sort();
                opts.sticky_rejected_betas = sorted;
            }
            if opts.target_account_id.is_empty() {
                opts.target_account_id = target_account_id;
            }
            if attempt_no > 1 {
                opts.slot_switched = true;
            }
            opts
        };

        match selected.node_type {
            NodeType::ClaudeVm => {
                let vm = self
                    .fleet_store
                    .get_vm(selected.node_id.as_str())
                    .ok_or_else(|| {
                        DispatchError::Transport(UpstreamStreamError::new(
                            crate::error::UpstreamTransportKind::Connect,
                            format!("vm '{}' not found in fleet snapshot", selected.node_id),
                        ))
                    })?;

                let target_acct = vm
                    .account_id
                    .as_deref()
                    .unwrap_or(vm.vm_id.as_str())
                    .to_owned();
                let sticky_betas =
                    merge_sticky_rejected_betas(&target_acct, selected.node_key.as_str());
                let (crag_fixed_official, mut prompt_spec) = resolve_crag_prompt_spec_for_dispatch(
                    ctx,
                    vm.vm_id.as_str(),
                    &routing.raw,
                    &active_spec,
                );
                let accepts_caller_cwd = crate::unified::vm_accepts_caller_cwd(&self.engine, &vm);
                let detected_caller_cwd = if accepts_caller_cwd {
                    gateway_ir::extract_caller_cwd_from_json_body(&req.body_json)
                } else {
                    None
                };
                if prompt_spec.sections.environment.enabled {
                    prompt_spec.sections.environment.cwd = detected_caller_cwd.clone();
                } else {
                    prompt_spec.sections.environment.cwd = None;
                }
                let sticky_switched = acquired
                    .prior_node_key
                    .as_ref()
                    .is_some_and(|pk| pk != selected.node_key)
                    || acquired.stood_in
                    || attempt_no > 1;
                let redaction_active = routing
                    .raw
                    .get("redaction")
                    .and_then(|r| r.get("enabled"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let slot_rewrite_needed = vm.fingerprint_machine_id.is_some();
                let effective_strict_passthrough = ctx.strict_passthrough
                    && !crag_fixed_official
                    && !sticky_switched
                    && !redaction_active
                    && sticky_betas.is_empty()
                    && !slot_rewrite_needed;
                let mut prep_opts = build_prep_opts(
                    target_acct,
                    sticky_betas.clone(),
                    crag_fixed_official,
                    effective_strict_passthrough,
                );
                if sticky_switched {
                    prep_opts.slot_switched = true;
                }
                let tool_id_seed = prep_opts.tool_id_seed.clone();
                let prepared =
                    prepare_anthropic_body(req, &prep_opts).map_err(DispatchError::Proto)?;

                let crag_headers = build_crag_forward_headers(
                    flat_headers,
                    is_official,
                    &active_spec,
                    &sticky_betas,
                );

                let crag_req = CragDispatchRequest {
                    request_id: ctx.request_id.clone(),
                    gateway_request_id: Some(ctx.request_id.clone()),
                    tenant_id: ctx.api_key.owner_id.clone(),
                    request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
                    stream: req.stream,
                    delivery_mode: eff_cfg.delivery_mode,
                    headers: crag_headers,
                    raw_body_bytes: prepared.body_bytes.clone(),
                    fallback_body_json: if prepared.mutated {
                        None
                    } else {
                        Some(req.body_json.clone())
                    },
                    queue_wait_ms: acquired.session_gate_wait_ms,
                    first_byte_timeout_ms: first_byte_ms,
                    stream_idle_timeout_ms: idle_ms,
                    native_handoff_v1: effective_native_handoff,
                    provider_result_v2: self.config.provider_result_v2,
                    cache_ttl: None,
                    preserve_cache_breakpoints: None,
                    virtual_cwd: None,
                    caller_cwd: detected_caller_cwd,
                    first_user_prefix: None,
                    slot_switched: Some(sticky_switched),
                    is_tool_continuation: None,
                    now_sec: Some((self.engine.now_ms() / 1000) as i64),
                };

                match self
                    .crag_client
                    .dispatch_messages_with_prompt_spec(
                        &vm,
                        &crag_req,
                        Some(&prompt_spec),
                        Some(crate::unified::vm_crag_body_caps(&self.engine, &vm)),
                    )
                    .await
                {
                    Ok(mut resp) => {
                        attach_spec_stripped_header(
                            &mut resp.headers,
                            &prepared.stripped_top_level_fields,
                        );
                        Ok(DispatchedUpstream {
                            status: resp.status,
                            headers: resp.headers,
                            body: UpstreamBody::Crag(resp.body),
                            via: "crag-uds",
                            account_id: vm.account_id.as_ref().map(|s| s.to_string()),
                            vm_id: Some(vm.vm_id.to_string()),
                            upstream_model: req.model.to_string(),
                            prepared,
                            tool_id_seed,
                            native_handoff: effective_native_handoff,
                            effective_strict_passthrough,
                        })
                    }
                    Err(err @ GatewayError::Blocked { .. }) => Err(DispatchError::Blocked(err)),
                    Err(err) => Err(DispatchError::Transport(UpstreamStreamError::new(
                        crate::error::UpstreamTransportKind::Connect,
                        err.to_string(),
                    ))),
                }
            }
            NodeType::ApiEndpoint => {
                let endpoint = self
                    .fleet_store
                    .get_api_endpoint(selected.node_id.as_str())
                    .ok_or_else(|| {
                        DispatchError::Transport(UpstreamStreamError::new(
                            crate::error::UpstreamTransportKind::Connect,
                            format!(
                                "api endpoint '{}' not found in fleet snapshot",
                                selected.node_id
                            ),
                        ))
                    })?;

                let sticky_betas =
                    merge_sticky_rejected_betas(endpoint.id.as_str(), selected.node_key.as_str());
                let effective_strict_passthrough = ctx.strict_passthrough;
                let prep_opts = build_prep_opts(
                    endpoint.id.to_string(),
                    sticky_betas.clone(),
                    false,
                    effective_strict_passthrough,
                );
                let tool_id_seed = prep_opts.tool_id_seed.clone();
                let prepared =
                    prepare_anthropic_body(req, &prep_opts).map_err(DispatchError::Proto)?;

                let api_req = ApiDirectRequest {
                    model: req.model.to_string(),
                    raw_body_bytes: prepared.body_bytes.clone(),
                    fallback_body_json: if prepared.mutated {
                        None
                    } else {
                        Some(req.body_json.clone())
                    },
                    caller_headers: ctx.headers.clone(),
                    passthrough: ctx.strict_passthrough || ctx.official_passthrough,
                    official_traffic: is_official,
                    tls_mode: self.config.tls_mode,
                    first_byte_timeout: Duration::from_millis(first_byte_ms),
                    stream_idle_timeout: Duration::from_millis(idle_ms),
                };

                let mut excluded_sub_keys: HashSet<String> = HashSet::new();
                let max_sub_key_retries = endpoint.api_key_entries.len().min(8);
                let mut sub_key_retries = 0usize;
                let mut resp = loop {
                    let now_ms = self.engine.now_ms();
                    let Some(chosen_key) = self.api_direct_client.select_sub_key(
                        &endpoint,
                        &excluded_sub_keys,
                        now_ms,
                    ) else {
                        return Err(DispatchError::Transport(UpstreamStreamError::new(
                            crate::error::UpstreamTransportKind::Protocol,
                            format!("api endpoint '{}' has no ready sub-keys", endpoint.id),
                        )));
                    };
                    match self
                        .api_direct_client
                        .dispatch_anthropic_with_selected_key(
                            &endpoint,
                            &api_req,
                            &sticky_betas,
                            &chosen_key,
                        )
                        .await
                    {
                        Ok(mut r) => {
                            if !r.status.is_success()
                                && (!endpoint.api_key_entries.is_empty()
                                    || matches!(
                                        r.status,
                                        StatusCode::UNAUTHORIZED
                                            | StatusCode::FORBIDDEN
                                            | StatusCode::TOO_MANY_REQUESTS
                                    ))
                            {
                                let err_bytes = r
                                    .body
                                    .collect_bounded(MAX_ERROR_BODY_BYTES)
                                    .await
                                    .unwrap_or_default();
                                let body_text = String::from_utf8_lossy(&err_bytes);
                                let retry_sec = classify_upstream_http_response(
                                    r.status,
                                    &r.headers,
                                    Some(body_text.as_ref()),
                                    now_ms,
                                )
                                .retry_after_sec;
                                let _cooled = self
                                    .api_direct_client
                                    .mark_sub_key_cooldown_and_sync(
                                        &self.engine,
                                        &endpoint,
                                        chosen_key.key_id.as_deref(),
                                        r.status,
                                        retry_sec,
                                        Some(body_text.as_ref()),
                                        now_ms,
                                    )
                                    .await;
                                let can_retry_sub_key = r.status == StatusCode::UNAUTHORIZED
                                    || r.status == StatusCode::TOO_MANY_REQUESTS
                                    || r.status.is_server_error()
                                    || (r.status == StatusCode::FORBIDDEN
                                        && !is_api_content_policy_error_text(body_text.as_ref()));
                                if can_retry_sub_key {
                                    if let Some(kid) = chosen_key.key_id.as_ref() {
                                        excluded_sub_keys.insert(kid.clone());
                                        if sub_key_retries < max_sub_key_retries
                                            && self.api_direct_client.has_ready_sub_key(
                                                &endpoint,
                                                &excluded_sub_keys,
                                                now_ms,
                                            )
                                        {
                                            sub_key_retries += 1;
                                            continue;
                                        }
                                    }
                                }
                                r.body = ApiDirectBodyStream::from_bytes(err_bytes);
                            }
                            break r;
                        }
                        Err(err) => {
                            if let Some(kid) = chosen_key.key_id.as_ref() {
                                excluded_sub_keys.insert(kid.clone());
                                if sub_key_retries < max_sub_key_retries
                                    && self.api_direct_client.has_ready_sub_key(
                                        &endpoint,
                                        &excluded_sub_keys,
                                        now_ms,
                                    )
                                {
                                    sub_key_retries += 1;
                                    continue;
                                }
                            }
                            return Err(DispatchError::Transport(err));
                        }
                    }
                };
                attach_spec_stripped_header(&mut resp.headers, &prepared.stripped_top_level_fields);

                Ok(DispatchedUpstream {
                    status: resp.status,
                    headers: resp.headers,
                    body: UpstreamBody::ApiDirect(resp.body),
                    via: "api-direct",
                    account_id: Some(endpoint.id.to_string()),
                    vm_id: Some(endpoint.id.to_string()),
                    upstream_model: resp.upstream_model,
                    prepared,
                    tool_id_seed,
                    native_handoff: effective_native_handoff,
                    effective_strict_passthrough,
                })
            }
            other => Err(DispatchError::Transport(UpstreamStreamError::new(
                crate::error::UpstreamTransportKind::Protocol,
                format!("unsupported node type for anthropic failover: {other:?}"),
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn advance_pre_commit_failure(
        &self,
        guard: LeaseGuard,
        node_key: &NodeKey,
        account_key: &CompactString,
        failure: FailureReport,
        allow_same_account: bool,
        hop_ms: u64,
        deadline: Instant,
        attempt_no: u32,
        switches_used: usize,
        account_cap: usize,
        max_total_attempts: usize,
        eff_cfg: &FailoverConfig,
        home_node_key: Option<&NodeKey>,
        allow_queue: bool,
        request_started_at: Instant,
        excluded_nodes: &mut Vec<NodeKey>,
        attempt_model_gated: &mut Vec<NodeKey>,
        attempted_accounts: &HashSet<CompactString>,
        same_account_retries: &mut HashMap<CompactString, usize>,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        jev_downgrade_pool_id: Option<PoolId>,
    ) -> AdvanceDecision {
        let now = Instant::now();
        let retries_used = same_account_retries.get(account_key).copied().unwrap_or(0);
        let can_same_account = allow_same_account
            && retries_used < eff_cfg.max_same_account_retries
            && hop_ms <= eff_cfg.same_account_retry_max_hop_ms
            && (attempt_no as usize) < max_total_attempts
            && now < deadline;

        // `keep_session_home`: a request with an existing session pin retries its home node
        // (waiting on zero-execution slot-busy or stopping 529 `session_home_slot_busy`),
        // and never switches cross-account.
        if home_node_key.is_some_and(|hk| hk == node_key)
            && !matches!(
                failure.error_class,
                ErrorClass::PermanentBan
                    | ErrorClass::AuthError
                    | ErrorClass::QuotaExhausted
                    | ErrorClass::RateLimit429
            )
            && failure.error_signature.as_deref() != Some("model_not_found")
        {
            if is_zero_execution_slot_busy(failure.error_class, failure.error_signature.as_deref())
            {
                let max_wait = eff_cfg.home_slot_busy_max_wait_ms;
                let waited_out =
                    max_wait > 0 && request_started_at.elapsed().as_millis() as u64 >= max_wait;
                if !allow_queue || waited_out || now >= deadline {
                    let outcome = if failure.error_class == ErrorClass::Timeout {
                        ReleaseOutcome::Timeout
                    } else {
                        ReleaseOutcome::Error
                    };
                    let _ = guard.release_failure(outcome, failure, None);
                    let (status, headers, body) = build_session_home_slot_busy_payload(attempt_no);
                    return AdvanceDecision::StopWithResponse(LastErrorResponse {
                        status,
                        headers,
                        body,
                        selected_node: Some(node_key.clone()),
                        vm_id: None,
                        account_id: Some(account_key.to_string()),
                        via: "pool-failover",
                        error_code: Some("pool_overloaded".to_owned()),
                        error_message: Some("session_home_slot_busy".to_owned()),
                        upstream_type: Some("overloaded_error".to_owned()),
                    });
                }
                let mut sleep_ms = eff_cfg
                    .home_slot_busy_retry_ms
                    .min(deadline.saturating_duration_since(now).as_millis() as u64);
                if max_wait > 0 {
                    let left_wait =
                        max_wait.saturating_sub(request_started_at.elapsed().as_millis() as u64);
                    sleep_ms = sleep_ms.min(left_wait);
                }
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                return AdvanceDecision::RetrySame(guard);
            }
            if can_same_account {
                *same_account_retries.entry(account_key.clone()).or_insert(0) += 1;
                let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis() as u64,
                );
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                return AdvanceDecision::RetrySame(guard);
            }
            let outcome = if failure.error_class == ErrorClass::Timeout {
                ReleaseOutcome::Timeout
            } else {
                ReleaseOutcome::Error
            };
            let _ = guard.release_failure(outcome, failure, None);
            return AdvanceDecision::Stop(None);
        }

        let can_switch = switches_used < eff_cfg.max_account_switches
            && attempted_accounts.len() < account_cap
            && (attempt_no as usize) < max_total_attempts
            && now < deadline;

        // If switching is exhausted (or account cap reached), fall back to bounded same-account retry.
        if !can_switch && can_same_account {
            *same_account_retries.entry(account_key.clone()).or_insert(0) += 1;
            let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            );
            if sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
            return AdvanceDecision::RetrySame(guard);
        }

        if !can_switch {
            let outcome = if failure.error_class == ErrorClass::Timeout {
                ReleaseOutcome::Timeout
            } else {
                ReleaseOutcome::Error
            };
            let _ = guard.release_failure(outcome, failure, None);
            return AdvanceDecision::Stop(None);
        }

        let mut next_exclude = excluded_nodes.clone();
        if !next_exclude.contains(node_key) {
            next_exclude.push(node_key.clone());
        }
        if crate::unified::is_upstream_model_gate_error(
            failure.http_status,
            failure.error_signature.as_deref().unwrap_or(""),
            failure.error_message.as_deref().unwrap_or(""),
        ) && !attempt_model_gated.contains(node_key)
        {
            attempt_model_gated.push(node_key.clone());
        }
        let routing_raw = self.fleet_store.routing().raw.clone();
        let next_acquire = self.build_acquire_request_with_context(
            ctx,
            req,
            jev_downgrade_pool_id.clone(),
            attempt_no + 1,
            next_exclude.clone(),
            attempt_model_gated,
            &routing_raw,
            deadline,
        );

        match guard.switch_to(failure, next_acquire).await {
            Ok((next_acq, next_guard)) => {
                *excluded_nodes = next_exclude;
                AdvanceDecision::Switched(Box::new(next_acq), next_guard)
            }
            Err(switch_err) => {
                // If no other node was available (non-terminal error), allow bounded same-account retry.
                let is_terminal = matches!(
                    switch_err,
                    ScheduleError::PoisonAbort { .. }
                        | ScheduleError::PoolForbidden(_)
                        | ScheduleError::Forbidden(_)
                        | ScheduleError::SessionInFlight
                        | ScheduleError::SessionQueueFull
                        | ScheduleError::SessionQueueTimeout
                );
                if !is_terminal && can_same_account {
                    *same_account_retries.entry(account_key.clone()).or_insert(0) += 1;
                    let sleep_ms = eff_cfg.same_account_retry_delay_ms.min(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis() as u64,
                    );
                    if sleep_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                    let reacquire_req = self.build_acquire_request_with_context(
                        ctx,
                        req,
                        jev_downgrade_pool_id,
                        attempt_no + 1,
                        excluded_nodes.clone(),
                        attempt_model_gated,
                        &routing_raw,
                        deadline,
                    );
                    if let Ok(reacquired) = self.engine.acquire(reacquire_req).await {
                        let new_guard = LeaseGuard::with_node(
                            Arc::clone(&self.engine),
                            reacquired.lease_id.clone(),
                            reacquired.selected_node.node_key.clone(),
                        );
                        return AdvanceDecision::Switched(Box::new(reacquired), new_guard);
                    }
                }
                AdvanceDecision::Stop(Some(switch_err))
            }
        }
    }

    pub(crate) fn resolve_exit_id(
        &self,
        selected: &scheduler_proto::SelectedNodeInfo,
    ) -> Option<String> {
        if selected.node_type == NodeType::ApiEndpoint {
            self.fleet_store
                .get_api_endpoint(selected.node_id.as_str())
                .and_then(|ep| ep.exit_id())
        } else {
            self.fleet_store
                .get_vm(selected.node_id.as_str())
                .and_then(|vm| vm.exit_id())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_with_last_or_error(
        &self,
        last_error: Option<LastErrorResponse>,
        fallback_err: GatewayError,
        ctx: &AnthropicRequestContext,
        req: &AnthropicInboundRequest,
        user_agent: Option<&str>,
        jev_state: Option<&str>,
        request_started_at: Instant,
        attempt_no: u32,
    ) -> Result<GatewayStreamResponse, GatewayError> {
        let now_ms = self.engine.now_ms();
        let log_cfg = resolve_request_log(&self.fleet_store.routing(), &ctx.headers);
        if let Some(last) = last_error {
            self.emit_usage_log(UsageLogParams {
                request_id: &ctx.request_id,
                api_key: &ctx.api_key,
                model: &req.model,
                upstream_model: None,
                stream: req.stream,
                has_tools: req.tools_present,
                session_id: non_empty(&req.session_id),
                outbound_session_id: None,
                reasoning_effort: None,
                device_id: ctx.device_id.as_deref(),
                client_ip: ctx.client_ip.as_deref(),
                user_agent,
                status: last.status.as_u16() as i32,
                upstream_status: Some(last.status.as_u16() as i32),
                duration_ms: request_started_at.elapsed().as_millis() as i64,
                ttft_ms: None,
                vm_id: last.vm_id.as_deref(),
                account_id: last.account_id.as_deref(),
                via: last.via,
                upstream_type: last.upstream_type.as_deref(),
                attempt_count: attempt_no as i32,
                final_state: "exhausted",
                stop_reason: None,
                error_code: last.error_code.as_deref(),
                error_message: last.error_message.as_deref(),
                intercept: None,
                jev_state,
                usage: None,
                cost: None,
                advisor_usage_json: None,
                inbound_body_json: Some(&req.body_json),
                inbound_headers: &ctx.headers,
                log_cfg,
                outbound_capture: None,
                response_capture: log_cfg.is_debug().then(|| {
                    DebugResponseCapture::from_bytes(
                        last.status.as_u16(),
                        &last.headers,
                        &last.body,
                        log_cfg.max_debug_body_chars,
                    )
                }),
                now_ms,
            });
            return Ok(single_chunk_response(
                last.status,
                last.headers,
                last.body,
                last.selected_node,
            ));
        }

        self.emit_usage_log(UsageLogParams {
            request_id: &ctx.request_id,
            api_key: &ctx.api_key,
            model: &req.model,
            upstream_model: None,
            stream: req.stream,
            has_tools: req.tools_present,
            session_id: non_empty(&req.session_id),
            outbound_session_id: None,
            reasoning_effort: None,
            device_id: ctx.device_id.as_deref(),
            client_ip: ctx.client_ip.as_deref(),
            user_agent,
            status: fallback_err.http_status() as i32,
            upstream_status: None,
            duration_ms: request_started_at.elapsed().as_millis() as i64,
            ttft_ms: None,
            vm_id: None,
            account_id: None,
            via: "rust-scheduler",
            upstream_type: None,
            attempt_count: attempt_no as i32,
            final_state: "exhausted",
            stop_reason: None,
            error_code: Some("upstream_exhausted"),
            error_message: Some(&fallback_err.to_string()),
            intercept: None,
            jev_state,
            usage: None,
            cost: None,
            advisor_usage_json: None,
            inbound_body_json: Some(&req.body_json),
            inbound_headers: &ctx.headers,
            log_cfg,
            outbound_capture: None,
            response_capture: None,
            now_ms,
        });
        Err(fallback_err)
    }

    fn emit_attempt_log(&self, row: RequestAttemptRow) {
        if let Some(ref obs) = self.observability {
            let is_failed = row.action.as_deref() != Some("complete")
                && (row.error_code.is_some() || row.upstream_status.is_some_and(|s| s >= 400));
            if is_failed {
                if let Some(vm_id) = row.vm_id.as_deref() {
                    let status = row.upstream_status.unwrap_or(0).clamp(0, u16::MAX as i32) as u16;
                    if let Some(delta) = CredentialLifecycleDelta::attempt_error(
                        vm_id,
                        "anthropic",
                        status,
                        row.completed_at.clone(),
                    ) {
                        obs.record_lifecycle_delta(delta);
                    }
                }
            }
        }
        self.log_sink.enqueue_attempt(row);
    }

    fn emit_usage_log(&self, p: UsageLogParams<'_>) {
        if p.log_cfg.is_off() {
            return;
        }
        let usage = p.usage.cloned().unwrap_or_default();
        let cost = p.cost;
        let effective_mult = cost
            .map(|c| c.effective_rate_multiplier)
            .unwrap_or_else(|| {
                if p.api_key.rate_multiplier.is_finite() && p.api_key.rate_multiplier > 0.0 {
                    p.api_key.rate_multiplier
                } else {
                    1.0
                }
            });
        let row = UsageLogRow {
            id: Uuid::new_v4().to_string(),
            request_id: p.request_id.to_string(),
            created_at: format_utc_rfc3339_ms(p.now_ms),
            log_mode: Some(p.log_cfg.as_str().to_owned()),
            method: Some("POST".to_owned()),
            path: Some("/v1/messages".to_owned()),
            protocol: Some("anthropic.messages".to_owned()),
            model: Some(p.model.to_string()),
            stream: Some(i32::from(p.stream)),
            status: Some(p.status),
            duration_ms: Some(p.duration_ms),
            api_key_kind: Some(api_key_kind_for_log(p.api_key).to_owned()),
            api_key_id: Some(p.api_key.id.to_string()),
            vm_id: p.vm_id.map(str::to_owned),
            account_id: p.account_id.map(str::to_owned),
            input_tokens: usage.input_tokens as i64,
            output_tokens: usage.output_tokens as i64,
            error_code: p.error_code.map(str::to_owned),
            error_message: p.error_message.map(|s| truncate_str(s, 500).to_owned()),
            user_agent: p.user_agent.map(str::to_owned),
            ip_address: p.client_ip.map(str::to_owned),
            has_tools: Some(i32::from(p.has_tools)),
            via: Some(p.via.to_owned()),
            cache_read_tokens: usage.cache_read_input_tokens as i64,
            cache_creation_tokens: Some(usage.cache_creation_input_tokens as i64),
            cache_creation_5m_tokens: cost.map(|c| c.cache_creation_5m_tokens as i64).unwrap_or(0),
            cache_creation_1h_tokens: cost.map(|c| c.cache_creation_1h_tokens as i64).unwrap_or(0),
            requested_model: Some(p.model.to_string()),
            upstream_model: p.upstream_model.map(str::to_owned),
            model_mismatch: p
                .upstream_model
                .and_then(|up| compute_model_mismatch(p.model.as_str(), up)),
            first_token_ms: p.ttft_ms,
            first_byte_ms: p.ttft_ms,
            generation_ms: p.ttft_ms.map(|ttft| p.duration_ms.saturating_sub(ttft)),
            stop_reason: p.stop_reason.map(str::to_owned),
            attempt_count: Some(p.attempt_count),
            final_state: Some(p.final_state.to_owned()),
            final_account_id: p.account_id.map(str::to_owned),
            usage_account_id: p.account_id.map(str::to_owned),
            input_cost: cost.filter(|c| c.known).map(|c| c.input_cost),
            output_cost: cost.filter(|c| c.known).map(|c| c.output_cost),
            cache_read_cost: cost.filter(|c| c.known).map(|c| c.cache_read_cost),
            cache_creation_cost: cost.filter(|c| c.known).map(|c| c.cache_creation_cost),
            web_search_requests: cost.map(|c| c.web_search_requests as i32).unwrap_or(0),
            web_search_cost: cost.filter(|c| c.known).map(|c| c.web_search_cost),
            image_cost: cost.filter(|c| c.known).and_then(|c| c.image_cost),
            advisor_usage: p.advisor_usage_json.map(str::to_owned),
            advisor_cost: cost.filter(|c| c.known).and_then(|c| c.advisor_cost),
            total_cost: cost.filter(|c| c.known).map(|c| c.total_cost),
            pricing_model: cost.map(|c| c.db_pricing_model().to_owned()),
            price_source: cost
                .filter(|c| c.known)
                .and_then(|c| c.price_source.clone()),
            price_version: cost
                .filter(|c| c.known)
                .and_then(|c| c.price_version.clone()),
            user_id: p.api_key.owner_id.as_ref().map(|s| s.to_string()),
            actual_cost: cost.filter(|c| c.known).map(|c| c.actual_cost),
            rate_multiplier: Some(effective_mult),
            service_tier: cost.and_then(|c| c.service_tier.clone()),
            speed: cost.map(|c| c.speed.clone()),
            long_context: cost.map(|c| i32::from(c.long_context)),
            session_id: session_id_for_log(p.session_id),
            outbound_session_id: p.outbound_session_id.map(str::to_owned),
            scheduler_session_id: p.session_id.map(str::to_owned),
            reasoning_effort: p.reasoning_effort.map(str::to_owned),
            inbound_device_id: p
                .device_id
                .map(str::to_owned)
                .or_else(|| extract_device_id_from_body(p.inbound_body_json)),
            vm_owner_user_id: self.engine.resolve_vm_owner_user_id(p.vm_id),
            group_id: group_id_for_log(p.api_key),
            upstream_status: p.upstream_status,
            intercept: p.intercept.map(str::to_owned),
            jev_state: p.jev_state.map(str::to_owned),
            upstream_type: p.upstream_type.map(str::to_owned),
            ..Default::default()
        };
        if p.log_cfg.is_debug() {
            self.log_sink.enqueue_debug(build_request_debug_row(
                &row,
                DebugRecordInput {
                    log_cfg: p.log_cfg,
                    inbound_headers: p.inbound_headers,
                    inbound_body: p.inbound_body_json,
                    outbound: p.outbound_capture,
                    response: p.response_capture,
                    hop_meta: None,
                },
            ));
        }
        if let Some(ref obs) = self.observability {
            emit_sideband_observability(obs, &row, p.now_ms, p.inbound_body_json);
        }
        self.log_sink.enqueue_usage(row);
    }
}

enum DispatchError {
    Blocked(GatewayError),
    Proto(ProtoError),
    Transport(UpstreamStreamError),
}

enum AdvanceDecision {
    RetrySame(LeaseGuard),
    Switched(Box<AcquireResponse>, LeaseGuard),
    Stop(Option<ScheduleError>),
    StopWithResponse(LastErrorResponse),
}

/// Returns `true` when `AcquireResponse` shows an existing live session pin
/// (`explain.affinity.why` or `notes` matching `acquiredWithSessionPin` in `failover-runner.mjs`).
pub(crate) fn acquired_with_session_pin(acq: &AcquireResponse) -> bool {
    let aff = &acq.explain.affinity;
    if matches!(
        aff.why,
        Some(
            AffinityWhy::SessionHit
                | AffinityWhy::SessionHitAfterWait
                | AffinityWhy::SessionStandInHit
                | AffinityWhy::SessionSpillBusy
                | AffinityWhy::SessionNodeUnavailable
        )
    ) {
        return true;
    }
    aff.notes.iter().any(|n| {
        matches!(
            n.why,
            AffinityWhy::SessionHit
                | AffinityWhy::SessionHitAfterWait
                | AffinityWhy::SessionStandInHit
                | AffinityWhy::SessionSpillBusy
                | AffinityWhy::SessionNodeUnavailable
        )
    })
}

/// Returns `true` for zero-execution slot-busy kernel rejections (`isZeroExecutionSlotBusyReason`).
pub(crate) fn is_zero_execution_slot_busy(
    error_class: ErrorClass,
    signature: Option<&str>,
) -> bool {
    error_class == ErrorClass::KernelBusy
        || signature.is_some_and(|s| {
            matches!(
                s,
                "slot_busy" | "runtime_queue_full" | "runtime_queue_timeout"
            )
        })
}

/// Builds the parity `529 pool_overloaded` (`reason: "session_home_slot_busy"`) HTTP payload.
pub(crate) fn build_session_home_slot_busy_payload(
    attempt_count: u32,
) -> (StatusCode, HeaderMap, Bytes) {
    let status = StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    let body = Bytes::from(
        serde_json::json!({
            "type": "error",
            "error": {
                "type": "overloaded_error",
                "code": "pool_overloaded",
                "message": "Pool capacity is currently overloaded; please retry shortly.",
                "details": {
                    "reason": "session_home_slot_busy",
                    "attempt_count": attempt_count,
                }
            }
        })
        .to_string(),
    );
    (status, headers, body)
}

struct UsageLogParams<'a> {
    request_id: &'a CompactString,
    api_key: &'a ApiKeyAuthRecord,
    model: &'a CompactString,
    upstream_model: Option<&'a str>,
    stream: bool,
    has_tools: bool,
    session_id: Option<&'a str>,
    outbound_session_id: Option<&'a str>,
    reasoning_effort: Option<&'a str>,
    device_id: Option<&'a str>,
    client_ip: Option<&'a str>,
    user_agent: Option<&'a str>,
    status: i32,
    upstream_status: Option<i32>,
    duration_ms: i64,
    ttft_ms: Option<i64>,
    vm_id: Option<&'a str>,
    account_id: Option<&'a str>,
    via: &'a str,
    upstream_type: Option<&'a str>,
    attempt_count: i32,
    final_state: &'a str,
    stop_reason: Option<&'a str>,
    error_code: Option<&'a str>,
    error_message: Option<&'a str>,
    intercept: Option<&'a str>,
    jev_state: Option<&'a str>,
    usage: Option<&'a TokenUsage>,
    cost: Option<&'a UnifiedCostBreakdown>,
    advisor_usage_json: Option<&'a str>,
    inbound_body_json: Option<&'a serde_json::Value>,
    inbound_headers: &'a HeaderMap,
    log_cfg: ResolvedRequestLog,
    outbound_capture: Option<DebugOutboundCapture>,
    response_capture: Option<DebugResponseCapture>,
    now_ms: u64,
}

/// Emit sideband observability streams (`credential_lifecycles` and problem/snapshot
/// `evidence_files`) from a completed `UsageLogRow` (SSOT helper).
/// Redis `live:recent` + `live:recent:req:{id}` is written exclusively by `GatewayLogSink`.
pub fn emit_sideband_observability(
    obs: &Arc<dyn SidebandObservabilitySink>,
    row: &UsageLogRow,
    _now_ms: u64,
    inbound_body_json: Option<&serde_json::Value>,
) {
    if let Some(delta) = CredentialLifecycleDelta::from_usage_log(row) {
        obs.record_lifecycle_delta(delta);
    }

    let status_u16 = row.status.unwrap_or(0).clamp(0, u16::MAX as i32) as u16;
    let error_class = if row.final_state.as_deref() == Some("refusal")
        || row.stop_reason.as_deref() == Some("refusal")
    {
        Some("refusal")
    } else {
        None
    };
    let account_id = row
        .final_account_id
        .as_deref()
        .or(row.account_id.as_deref());
    let session_key = row
        .session_id
        .as_deref()
        .or(row.outbound_session_id.as_deref());

    let capture_kind = if is_upstream_refusal_evidence(
        row.status,
        row.error_code.as_deref(),
        error_class,
        row.error_details.as_deref(),
    ) {
        Some(EVIDENCE_KIND_REFUSAL)
    } else if is_account_auth_event_evidence(
        account_id,
        row.status,
        row.error_code.as_deref(),
        row.upstream_type.as_deref(),
        row.error_message.as_deref(),
    ) {
        Some(EVIDENCE_KIND_AUTH_EVENT)
    } else if (200..300).contains(&status_u16)
        && row.error_code.is_none()
        && session_key.is_some()
        && inbound_body_json.is_some()
    {
        Some(EVIDENCE_KIND_SESSION_SNAPSHOT)
    } else {
        None
    };

    if let Some(kind) = capture_kind {
        if let Some(body) = inbound_body_json {
            let summary_json = serde_json::to_value(row).unwrap_or_else(|_| serde_json::json!({}));
            obs.record_evidence_capture(EvidenceCaptureInput {
                kind: kind.to_owned(),
                request_id: row.request_id.clone(),
                account_id: account_id.map(str::to_owned),
                vm_id: row.vm_id.clone(),
                session_key: session_key.map(str::to_owned),
                status: row.status,
                error_code: row.error_code.clone(),
                error_class: error_class.map(str::to_owned),
                summary_json,
                inbound_body_json: body.clone(),
                created_at: row.created_at.clone(),
            });
        }
    }
}

/// Post-commit background streaming pump.
///
/// Owns `LeaseGuard` + `InflightGuard`:
/// - On downstream disconnect (`tx_watch.closed()` or `ProtoError::DownstreamClosed`), immediately
///   drops the upstream stream, releases the lease as `Aborted`, and clears inflight.
/// - On upstream mid-stream error, NEVER switches nodes (commit-stops-switch); releases the lease
///   with failure details and logs the incomplete terminal state.
/// - On clean EOF, flushes `SseStreamProcessor::finish()`, computes USD pricing + sync-flush flag,
///   releases `Ok`, logs usage & attempt, and records `BillingDelta`.
#[allow(clippy::too_many_arguments)]
async fn run_committed_stream_pump(
    engine: Arc<SchedulerEngine>,
    log_sink: Arc<dyn LogSink>,
    auth_store: Arc<dyn AuthStore>,
    price_catalog: Arc<PriceCatalog>,
    observability: Option<Arc<dyn SidebandObservabilitySink>>,
    guard: LeaseGuard,
    mut inflight_guard: InflightGuard,
    mut processor: SseStreamProcessor,
    tx_watch: mpsc::Sender<Bytes>,
    mut upstream_body: UpstreamBody,
    keepalive_ms: u64,
    meta: PumpMetadata,
) {
    let mut keepalive = crate::unified::StreamKeepalive::new(keepalive_ms);
    let mut downstream_aborted = false;
    let mut stream_err: Option<UpstreamStreamError> = None;
    let mut lease_heartbeat = tokio::time::interval(
        crate::unified::stream_lease_heartbeat_interval(engine.lease_ttl_ms()),
    );
    lease_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = lease_heartbeat.tick().await;

    loop {
        let next = keepalive
            .wait_for_chunk(
                upstream_body.next_chunk(),
                &tx_watch,
                &mut lease_heartbeat,
                || {
                    let _ = engine.heartbeat(HeartbeatRequest {
                        controller_epoch: CompactString::default(),
                        lease_ids: vec![guard.lease_id().clone()],
                    });
                },
                crate::unified::KeepaliveTarget::Raw(
                    &mut processor,
                    "anthropic.messages",
                    meta.user_agent.as_deref().unwrap_or_default(),
                ),
            )
            .await;
        let Ok(next) = next else {
            downstream_aborted = true;
            break;
        };
        match next {
            Some(Ok(chunk)) => match keepalive.push_raw(&mut processor, &chunk).await {
                Ok(()) => {}
                Err(ProtoError::DownstreamClosed) => {
                    downstream_aborted = true;
                    break;
                }
                Err(err) => {
                    stream_err = Some(UpstreamStreamError::new(
                        crate::error::UpstreamTransportKind::Protocol,
                        err.to_string(),
                    ));
                    break;
                }
            },
            Some(Err(err)) => {
                stream_err = Some(err);
                break;
            }
            None => break,
        }
    }

    // Drop upstream stream before finalizing so socket closes promptly on abort/error.
    drop(upstream_body);
    drop(tx_watch);

    let outcome: StreamOutcome = if downstream_aborted {
        StreamOutcome {
            committed: true,
            outbound_headers: processor.outbound_headers().cloned(),
            captured_response: processor.take_captured_response(),
            ..Default::default()
        }
    } else {
        processor.finish().await.unwrap_or(StreamOutcome {
            committed: true,
            ..Default::default()
        })
    };

    let now_ms = engine.now_ms();
    let latency_ms = meta.attempt_started_at.elapsed().as_millis() as i64;
    let total_duration_ms = meta.request_started_at.elapsed().as_millis() as i64;
    let total_tokens = usage_total_tokens(&outcome.usage);
    let pricing_in = UnifiedPricingInput {
        input_tokens: outcome.usage.input_tokens,
        output_tokens: outcome.usage.output_tokens,
        cache_read_tokens: outcome.usage.cache_read_input_tokens,
        cache_creation_tokens: outcome.usage.cache_creation_input_tokens,
        cache_ttl: Some(meta.resolved_cache_ttl),
        speed: meta.fast_mode.then(|| "fast".to_owned()),
        channel: PricingChannelContext {
            via: Some(meta.via.to_owned()),
            auth_method: None,
        },
        ..UnifiedPricingInput::default()
    };
    let cost = price_catalog.calculate_cost(
        &meta.upstream_model,
        &pricing_in,
        meta.api_key.rate_multiplier,
        now_ms as i64,
    );
    let force_sync_flush = should_force_sync_flush(&meta.api_key, cost.actual_cost, now_ms);

    let (terminal_state, final_state, err_code, err_msg) = if downstream_aborted {
        let _ = guard.release_aborted(Some("downstream_disconnected".to_owned()));
        (
            "cancelled",
            "cancelled",
            Some("client_cancelled".to_owned()),
            Some("downstream client disconnected".to_owned()),
        )
    } else if let Some(err) = stream_err {
        let fail = FailureReport {
            http_status: meta.status.as_u16(),
            error_class: err.error_class(),
            error_signature: Some(err.kind.code().to_owned()),
            error_message: Some(truncate_str(&err.message, 300).to_owned()),
            retry_after_sec: None,
            quota_headers: meta.quota_headers,
            cooldown_scope: None,
            exit_id: guard.exit_id().map(str::to_owned),
            ..Default::default()
        };
        let rel_outcome = if err.error_class() == ErrorClass::Timeout {
            ReleaseOutcome::Timeout
        } else {
            ReleaseOutcome::Error
        };
        let _ = guard.release_failure(rel_outcome, fail, Some(meta.ttft_ms));
        (
            "incomplete",
            "incomplete",
            Some(err.kind.code().to_owned()),
            Some(truncate_str(&err.message, 300).to_owned()),
        )
    } else {
        let _ = guard.release_ok(
            Some(meta.ttft_ms),
            if total_tokens > 0 {
                Some(total_tokens)
            } else {
                None
            },
            meta.quota_headers,
        );
        (
            if outcome.terminal_verified {
                "verified"
            } else {
                "completed"
            },
            "verified",
            None,
            None,
        )
    };

    log_sink.enqueue_attempt(RequestAttemptRow {
        request_id: meta.request_id.to_string(),
        attempt_no: meta.attempt_no as i32,
        vm_id: meta.vm_id.clone(),
        account_id: meta.account_id.clone(),
        model: Some(meta.model.to_string()),
        selection_reason: meta.selection_reason,
        started_at: Some(format_utc_rfc3339_ms(meta.attempt_started_ms)),
        completed_at: Some(format_utc_rfc3339_ms(now_ms)),
        upstream_status: Some(meta.status.as_u16() as i32),
        error_scope: if err_code.is_some() {
            Some("stream".to_owned())
        } else {
            None
        },
        action: Some(
            if err_code.is_some() {
                "stop"
            } else {
                "complete"
            }
            .to_owned(),
        ),
        downstream_committed: Some(1),
        terminal_state: Some(terminal_state.to_owned()),
        ttft_ms: Some(meta.ttft_ms as i64),
        latency_ms: Some(latency_ms),
        error_code: err_code.clone(),
        upstream_type: None,
        ..Default::default()
    });

    if !meta.log_cfg.is_off() {
        let model_mismatch =
            compute_model_mismatch(meta.model.as_str(), meta.upstream_model.as_str());
        let usage_row = UsageLogRow {
            id: Uuid::new_v4().to_string(),
            request_id: meta.request_id.to_string(),
            created_at: format_utc_rfc3339_ms(now_ms),
            log_mode: Some(meta.log_cfg.as_str().to_owned()),
            method: Some("POST".to_owned()),
            path: Some("/v1/messages".to_owned()),
            protocol: Some("anthropic.messages".to_owned()),
            model: Some(meta.model.to_string()),
            stream: Some(i32::from(meta.stream)),
            status: Some(meta.status.as_u16() as i32),
            duration_ms: Some(total_duration_ms),
            api_key_kind: Some(api_key_kind_for_log(&meta.api_key).to_owned()),
            api_key_id: Some(meta.api_key.id.to_string()),
            vm_id: meta.vm_id.clone(),
            account_id: meta.account_id.clone(),
            input_tokens: outcome.usage.input_tokens as i64,
            output_tokens: outcome.usage.output_tokens as i64,
            error_code: err_code,
            error_message: err_msg,
            user_agent: meta.user_agent,
            ip_address: meta.client_ip,
            has_tools: Some(i32::from(meta.has_tools)),
            via: Some(meta.via.to_owned()),
            cache_read_tokens: outcome.usage.cache_read_input_tokens as i64,
            cache_creation_tokens: Some(outcome.usage.cache_creation_input_tokens as i64),
            cache_creation_5m_tokens: cost.cache_creation_5m_tokens as i64,
            cache_creation_1h_tokens: cost.cache_creation_1h_tokens as i64,
            requested_model: Some(meta.model.to_string()),
            upstream_model: Some(meta.upstream_model),
            model_mismatch,
            first_token_ms: Some(meta.ttft_ms as i64),
            first_byte_ms: Some(meta.ttft_ms as i64),
            generation_ms: Some(latency_ms.saturating_sub(meta.ttft_ms as i64)),
            stop_reason: outcome.stop_reason.map(|s| s.to_string()),
            attempt_count: Some(meta.attempt_no as i32),
            final_state: Some(final_state.to_owned()),
            final_account_id: meta.account_id.clone(),
            usage_account_id: meta.account_id,
            input_cost: cost.known.then_some(cost.input_cost),
            output_cost: cost.known.then_some(cost.output_cost),
            cache_read_cost: cost.known.then_some(cost.cache_read_cost),
            cache_creation_cost: cost.known.then_some(cost.cache_creation_cost),
            web_search_requests: cost.web_search_requests as i32,
            web_search_cost: cost.known.then_some(cost.web_search_cost),
            image_cost: cost.known.then_some(cost.image_cost).flatten(),
            advisor_cost: cost.known.then_some(cost.advisor_cost).flatten(),
            total_cost: cost.known.then_some(cost.total_cost),
            pricing_model: Some(cost.db_pricing_model().to_owned()),
            price_source: cost.known.then_some(cost.price_source).flatten(),
            price_version: cost.known.then_some(cost.price_version).flatten(),
            user_id: meta.api_key.owner_id.as_ref().map(|s| s.to_string()),
            actual_cost: cost.known.then_some(cost.actual_cost),
            rate_multiplier: Some(cost.effective_rate_multiplier),
            service_tier: cost.service_tier.clone(),
            speed: Some(cost.speed.clone()),
            long_context: Some(i32::from(cost.long_context)),
            session_id: session_id_for_log(meta.session_id.as_deref()),
            outbound_session_id: meta.outbound_session_id,
            scheduler_session_id: meta.session_id,
            reasoning_effort: meta.reasoning_effort,
            inbound_device_id: meta.device_id,
            vm_owner_user_id: engine.resolve_vm_owner_user_id(meta.vm_id.as_deref()),
            group_id: group_id_for_log(&meta.api_key),
            upstream_status: Some(meta.status.as_u16() as i32),
            jev_state: meta.jev_state,
            upstream_type: None,
            ..Default::default()
        };
        if meta.log_cfg.is_debug() {
            let mut outbound = meta.outbound_capture;
            if meta.log_cfg.capture_outbound {
                if let Some(cli_hdrs) = outcome.outbound_headers {
                    outbound
                        .get_or_insert_with(DebugOutboundCapture::default)
                        .cli_final_headers = Some(cli_hdrs);
                }
            }
            let response_capture = outcome.captured_response.map(|cap| {
                DebugResponseCapture::from_captured_sse(
                    meta.status.as_u16(),
                    &meta.response_headers,
                    cap,
                )
            });
            log_sink.enqueue_debug(build_request_debug_row(
                &usage_row,
                DebugRecordInput {
                    log_cfg: meta.log_cfg,
                    inbound_headers: &meta.inbound_headers,
                    inbound_body: meta.inbound_body_json.as_ref(),
                    outbound,
                    response: response_capture,
                    hop_meta: None,
                },
            ));
        }
        if let Some(ref obs) = observability {
            emit_sideband_observability(obs, &usage_row, now_ms, meta.inbound_body_json.as_ref());
        }
        log_sink.enqueue_usage(usage_row);
    }

    if !downstream_aborted || total_tokens > 0 {
        let _ = auth_store
            .record_billing_delta(BillingDelta {
                api_key_id: meta.api_key.id,
                requests: 1,
                tokens_in: outcome.usage.input_tokens,
                tokens_out: outcome.usage.output_tokens,
                cache_read: outcome.usage.cache_read_input_tokens,
                cache_write: outcome.usage.cache_creation_input_tokens,
                cost_usd: cost.actual_cost,
                now_ms,
                force_sync_flush,
            })
            .await;
    }

    inflight_guard.clear_now();
    tracing::debug!(node_key = %meta.node_key, final_state, "committed stream pump finished");
}

fn single_chunk_response(
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    selected_node: Option<NodeKey>,
) -> GatewayStreamResponse {
    let (tx, rx) = mpsc::channel(1);
    if !body.is_empty() {
        let _ = tx.try_send(body);
    }
    GatewayStreamResponse {
        status,
        headers,
        body_rx: rx,
        selected_node,
    }
}

fn flatten_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut flat = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(val) = v.to_str() {
            flat.insert(k.as_str().to_owned(), val.to_owned());
        }
    }
    flat
}

fn non_empty(s: &CompactString) -> Option<&str> {
    if s.is_empty() { None } else { Some(s.as_str()) }
}

fn extract_anthropic_prepared_log_meta(
    prepared_bytes: &[u8],
    inbound: &serde_json::Value,
    model: &str,
    fallback_session: Option<&str>,
    routing_raw: Option<&serde_json::Value>,
) -> (Option<String>, Option<String>) {
    let prepared_val = serde_json::from_slice::<serde_json::Value>(prepared_bytes).ok();
    let outbound_sid = extract_session_id_from_anthropic_body(prepared_val.as_ref())
        .or_else(|| extract_session_id_from_anthropic_body(Some(inbound)))
        .or_else(|| session_id_for_log(fallback_session));
    let out_messages = prepared_val
        .as_ref()
        .and_then(|v| v.get("messages"))
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice);
    let logged_effort = resolve_anthropic_logged_reasoning_effort(
        prepared_val.as_ref().and_then(|v| v.get("output_config")),
        out_messages,
        prepared_val.as_ref().and_then(|v| v.get("thinking")),
        Some(inbound),
        model,
        routing_raw,
    );
    (outbound_sid, logged_effort)
}

fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn usage_total_tokens(usage: &TokenUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_input_tokens)
        .saturating_add(usage.cache_creation_input_tokens)
}

struct NonStreamJsonMeta {
    usage: TokenUsage,
    pricing_input: UnifiedPricingInput,
    advisor_usage_json: Option<String>,
    stop_reason: Option<String>,
    response_model: Option<String>,
}

fn parse_non_stream_json_meta(
    body: &[u8],
    resolved_cache_ttl: CacheTtl,
    request_fast_mode: bool,
    via: &str,
) -> NonStreamJsonMeta {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return NonStreamJsonMeta {
            usage: TokenUsage::default(),
            pricing_input: UnifiedPricingInput::default(),
            advisor_usage_json: None,
            stop_reason: None,
            response_model: None,
        };
    };
    let usage_val = val.get("usage");
    let usage_obj = usage_val.and_then(|u| u.as_object());
    let input_tokens = usage_obj
        .and_then(|u| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage_obj
        .and_then(|u| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_read = usage_obj
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_create = usage_obj
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_5m = usage_obj
        .and_then(|u| {
            u.get("cache_creation_5m_tokens").or_else(|| {
                u.get("cache_creation")
                    .and_then(|cc| cc.get("ephemeral_5m_input_tokens"))
            })
        })
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_1h = usage_obj
        .and_then(|u| {
            u.get("cache_creation_1h_tokens").or_else(|| {
                u.get("cache_creation")
                    .and_then(|cc| cc.get("ephemeral_1h_input_tokens"))
            })
        })
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let web_search_requests = usage_obj
        .and_then(|u| {
            u.get("server_tool_use")
                .and_then(|s| s.get("web_search_requests"))
                .or_else(|| u.get("web_search_requests"))
        })
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let resp_fast = usage_obj
        .and_then(|u| u.get("speed"))
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("fast"))
        .unwrap_or(request_fast_mode);
    let service_tier = usage_obj
        .and_then(|u| u.get("service_tier"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let advisor_usage = usage_val
        .map(advisor_usage_from_iterations_json)
        .unwrap_or_default();
    let advisor_usage_json = if advisor_usage.is_empty() {
        None
    } else {
        serde_json::to_string(&advisor_usage).ok()
    };
    let image = val
        .get("tool_usage")
        .and_then(|t| t.get("image_gen"))
        .map(|ig| ImageUsageInput::from_usage_json(ig, None, false));

    let usage = TokenUsage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens: cache_read,
        cache_creation_input_tokens: cache_create.max(cache_5m.saturating_add(cache_1h)),
    };
    let pricing_input = UnifiedPricingInput {
        input_tokens,
        output_tokens,
        cache_read_tokens: cache_read,
        cache_creation_tokens: usage.cache_creation_input_tokens,
        cache_creation_5m_tokens: cache_5m,
        cache_creation_1h_tokens: cache_1h,
        cache_ttl: Some(resolved_cache_ttl),
        web_search_requests,
        speed: resp_fast.then(|| "fast".to_owned()),
        service_tier,
        advisor_usage,
        image,
        channel: PricingChannelContext {
            via: Some(via.to_owned()),
            auth_method: None,
        },
    };
    let stop_reason = val
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let response_model = val.get("model").and_then(|v| v.as_str()).map(str::to_owned);

    NonStreamJsonMeta {
        usage,
        pricing_input,
        advisor_usage_json,
        stop_reason,
        response_model,
    }
}

/// Extract the trailing user message text (bounded to 8 KiB) for `PreDispatchInput`.
fn extract_messages_tail_text(body_json: &serde_json::Value) -> String {
    let Some(messages) = body_json.get("messages").and_then(|v| v.as_array()) else {
        return String::new();
    };
    let last = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .or_else(|| messages.last());
    let Some(msg) = last else {
        return String::new();
    };
    let mut out = String::new();
    match msg.get("content") {
        Some(serde_json::Value::String(s)) => out.push_str(s),
        Some(serde_json::Value::Array(parts)) => {
            for part in parts {
                if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(txt);
                }
                if out.len() >= MAX_TAIL_TEXT_BYTES {
                    break;
                }
            }
        }
        _ => {}
    }
    truncate_str(&out, MAX_TAIL_TEXT_BYTES).to_owned()
}

fn attach_spec_stripped_header(headers: &mut HeaderMap, stripped_fields: &[String]) {
    if let Some(formatted) = format_spec_stripped_header(stripped_fields) {
        if let Ok(val) = HeaderValue::from_str(&formatted) {
            headers.insert(HeaderName::from_static(HEADER_KIN_SPEC_STRIPPED), val);
        }
    }
}

fn normalize_persona_preset_mode(raw: &str) -> CragPromptSpecMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zero" => CragPromptSpecMode::Zero,
        "official" | "official_296" => CragPromptSpecMode::Official,
        "custom" => CragPromptSpecMode::Custom,
        _ => CragPromptSpecMode::OfficialFull,
    }
}

fn lookup_pool_prompt_mode(routing_raw: &serde_json::Value, pool_id: &str) -> Option<String> {
    if pool_id.is_empty() {
        return None;
    }
    let extract_mode = |entry: &serde_json::Value| -> Option<String> {
        entry
            .get("prompt_policy")
            .and_then(|p| p.get("mode"))
            .or_else(|| entry.get("prompt_mode"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
    };
    match routing_raw.get("pools") {
        Some(serde_json::Value::Array(arr)) => arr.iter().find_map(|p| {
            let id = p.get("id").and_then(|v| v.as_str()).unwrap_or("");
            (id == pool_id).then(|| extract_mode(p)).flatten()
        }),
        Some(serde_json::Value::Object(map)) => map.get(pool_id).and_then(extract_mode),
        _ => None,
    }
}

fn resolve_slot_persona_preset_str(
    ctx: &AnthropicRequestContext,
    vm_id: &str,
    routing_raw: &serde_json::Value,
) -> String {
    if let Some(p) = ctx
        .slot_persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return p.to_ascii_lowercase();
    }
    for container in ["slots", "vms"] {
        if let Some(p) = routing_raw
            .get(container)
            .and_then(|m| m.get(vm_id))
            .and_then(|v| v.get("persona_preset"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return p.to_ascii_lowercase();
        }
    }
    if let Some(compat) = routing_raw.get("compatibility") {
        if let Some(p) = compat
            .get("persona_preset")
            .or_else(|| compat.get("crag_persona_preset"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return p.to_ascii_lowercase();
        }
    }
    "official_full".to_owned()
}

fn has_custom_persona_template(routing_raw: &serde_json::Value, mode: CragPromptSpecMode) -> bool {
    let key = mode.as_str();
    routing_raw
        .get("compatibility")
        .and_then(|c| c.get("persona_templates"))
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
}

fn resolve_crag_prompt_sections(
    routing_raw: &serde_json::Value,
    mode: CragPromptSpecMode,
) -> CragPromptSectionsSpec {
    let resolved = gateway_platform::cc_native::CcPromptSectionsConfig::from_routing_compat(
        routing_raw,
        mode.as_str(),
    );
    CragPromptSectionsSpec {
        core_prompt: resolved.core_prompt,
        behavior_guidance: resolved.behavior_guidance,
        environment: CragEnvironmentSectionSpec {
            enabled: resolved.environment.enabled,
            instructions: resolved.environment.instructions,
            timezone: resolved.environment.timezone,
            locale: resolved.environment.locale,
            model_extra: resolved.environment.model_extra,
            timezone_value: resolved.environment.timezone_value,
            locale_value: resolved.environment.locale_value,
            cwd: None,
        },
    }
}

/// Resolve CRAG `2.1.337` `CragPromptSpec` and `#3057` fixed-official deduplication policy.
///
/// Fixed-official mode (`official` / `official_full`) enables
/// `dedup_and_relocate_system_for_fixed_official_in_place` + `CragPromptSpec` with
/// `caller_system.policy = "replace"`, `passthrough = false`, `native_tools_mode = "caller"`
/// (delegating official prompt sampling to CRAG), while strictly preserving `#3057` exemptions:
/// - `official_auxiliary` calls (quota/title/WebFetch/WebSearch/summary)
/// - Slot or global `persona_preset: "zero"`
/// - Non-empty custom `persona_templates[mode]`
/// - Pool prompt policy `append` / `passthrough` / `override` / `zero_inject`
pub(crate) fn resolve_crag_prompt_spec_for_dispatch(
    ctx: &AnthropicRequestContext,
    vm_id: &str,
    routing_raw: &serde_json::Value,
    spec: &ClaudeCodeSpec,
) -> (bool, CragPromptSpec) {
    let native_mode = spec.default_native_tools_mode();
    let is_auxiliary = ctx.is_official_auxiliary();
    let pool_mode = ctx
        .pool_prompt_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or_else(|| lookup_pool_prompt_mode(routing_raw, ctx.origin_pool_id.as_str()));

    let pool_is_passthrough = pool_mode.as_deref() == Some("passthrough");
    let pool_is_exempt = matches!(
        pool_mode.as_deref(),
        Some("append" | "passthrough" | "override" | "zero_inject")
    );

    let preset_raw = resolve_slot_persona_preset_str(ctx, vm_id, routing_raw);
    let mode = normalize_persona_preset_mode(&preset_raw);
    let custom_template = has_custom_persona_template(routing_raw, mode);

    if is_auxiliary || pool_is_passthrough {
        return (
            false,
            CragPromptSpec::passthrough(mode).with_native_tools_mode(native_mode),
        );
    }

    if mode == CragPromptSpecMode::Zero {
        return (
            false,
            CragPromptSpec::zero(None).with_native_tools_mode(native_mode),
        );
    }

    let fixed_official = !pool_is_exempt
        && !custom_template
        && matches!(
            mode,
            CragPromptSpecMode::Official | CragPromptSpecMode::OfficialFull
        );
    if fixed_official {
        let sections = resolve_crag_prompt_sections(routing_raw, mode);
        return (
            true,
            CragPromptSpec::fixed_official(mode, sections).with_native_tools_mode(native_mode),
        );
    }

    // Exempted (custom persona_templates / pool append / override / zero_inject / custom mode):
    // preserve caller system and never apply fixed-official stripping.
    let preserved = CragPromptSpec {
        version: crate::crag_uds::CRAG_PROMPT_SPEC_VERSION,
        mode,
        identity: CragPromptIdentitySpec::default(),
        sections: resolve_crag_prompt_sections(routing_raw, mode),
        caller_system: CragCallerSystemSpec {
            policy: CragCallerSystemPolicy::Preserve,
            strip_official_identity: false,
        },
        custom_blocks: None,
        passthrough: false,
        native_tools_mode: native_mode.to_owned(),
    };
    (false, preserved)
}

fn build_crag_forward_headers(
    flat_headers: &BTreeMap<String, String>,
    verified_official: bool,
    spec: &ClaudeCodeSpec,
    sticky_rejected_betas: &[String],
) -> BTreeMap<String, String> {
    let rejected_betas: HashSet<String> = sticky_rejected_betas
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = BTreeMap::new();
    for (raw_k, raw_v) in flat_headers {
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim();
        if key.is_empty()
            || val.is_empty()
            || val.contains('\r')
            || val.contains('\n')
            || key.starts_with("x-kin-")
            || FORBIDDEN_INBOUND_FORWARD_HEADERS.contains(&key.as_str())
        {
            continue;
        }
        if key.starts_with("x-claude-1p-") && !verified_official {
            continue;
        }
        let allowed = is_allowed_inbound_forward_header(&key, verified_official, spec)
            || key == "user-agent"
            || key.starts_with("anthropic-")
            || key.starts_with("x-stainless-");
        if !allowed {
            continue;
        }
        if key == "anthropic-beta" && !rejected_betas.is_empty() {
            let kept: Vec<&str> = val
                .split(',')
                .map(str::trim)
                .filter(|tok| {
                    !tok.is_empty() && !rejected_betas.contains(&tok.to_ascii_lowercase())
                })
                .collect();
            if !kept.is_empty() {
                out.insert(key, kept.join(","));
            }
            continue;
        }
        out.insert(key, val.to_owned());
    }
    out
}

fn restore_non_stream_tool_ids_in_blocks(blocks: &mut [serde_json::Value], seed: &str) -> bool {
    let mut changed = false;
    for blk in blocks.iter_mut() {
        let Some(obj) = blk.as_object_mut() else {
            continue;
        };
        let ty = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        if ty == "thinking" || ty == "redacted_thinking" {
            continue;
        }
        if is_tool_use_block_type(&ty) {
            if let Some(id) = obj.get("id").and_then(|v| v.as_str()).map(str::to_owned) {
                let decoded = unmap_tool_use_id_from_account(seed, &id);
                if decoded != id {
                    obj.insert("id".to_owned(), serde_json::Value::String(decoded));
                    changed = true;
                }
            }
        }
        for key in ["tool_use_id", "parent_tool_use_id"] {
            if let Some(id) = obj.get(key).and_then(|v| v.as_str()).map(str::to_owned) {
                let decoded = unmap_tool_use_id_from_account(seed, &id);
                if decoded != id {
                    obj.insert(key.to_owned(), serde_json::Value::String(decoded));
                    changed = true;
                }
            }
        }
        if let Some(nested) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
            changed |= restore_non_stream_tool_ids_in_blocks(nested, seed);
        }
    }
    changed
}

fn restore_non_stream_tool_ids_in_place(val: &mut serde_json::Value, seed: &str) -> bool {
    let Some(key) = seed_to_key(seed) else {
        return false;
    };
    let Some(obj) = val.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(puid) = obj
        .get("parent_tool_use_id")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
    {
        let decoded = unmap_tool_use_id_from_account(seed, &puid);
        if decoded != puid {
            obj.insert(
                "parent_tool_use_id".to_owned(),
                serde_json::Value::String(decoded),
            );
            changed = true;
        }
    }
    if let Some(blocks) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
        changed |= restore_non_stream_tool_ids_in_blocks(blocks, seed);
    }
    changed |= rewrite_safeguard_tool_ids_in_place(obj, &key, false);
    changed
}

pub(crate) fn extract_rejected_betas_from_error_body(
    body_text: &str,
    spec: &ClaudeCodeSpec,
) -> Vec<String> {
    let lower = body_text.to_ascii_lowercase();
    if !(lower.contains("anthropic-beta")
        || (lower.contains("beta")
            && (lower.contains("unexpected")
                || lower.contains("invalid")
                || lower.contains("unsupported")
                || lower.contains("unknown"))))
    {
        return Vec::new();
    }
    let mut found: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for beta in spec
        .wire_defaults
        .known_betas
        .iter()
        .chain(spec.tools.tool_field_betas.values())
    {
        let b = beta.trim();
        if !b.is_empty() && body_text.contains(b) && seen.insert(b.to_owned()) {
            found.push(b.to_owned());
        }
    }
    // Also catch date-stamped 2.1.337 beta tokens (`<feature>-20YY-MM-DD`) in case a newer
    // beta token is rejected before appearing in `spec.wire_defaults.known_betas`.
    for tok in body_text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')) {
        if tok.len() >= 14 {
            let suffix = &tok[tok.len() - 11..];
            let looks_dated = suffix.starts_with("-20")
                && suffix.as_bytes()[5] == b'-'
                && suffix.as_bytes()[8] == b'-'
                && suffix[1..5].bytes().all(|b| b.is_ascii_digit())
                && suffix[6..8].bytes().all(|b| b.is_ascii_digit())
                && suffix[9..11].bytes().all(|b| b.is_ascii_digit());
            if looks_dated && seen.insert(tok.to_owned()) {
                found.push(tok.to_owned());
            }
        }
    }
    found
}

#[cfg(test)]
mod keep_session_home_tests {
    use super::*;
    use async_trait::async_trait;
    use gateway_proto::parse_anthropic_inbound;
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, RiskError};
    use gateway_store::{
        ApiEndpointRecord, BillingDelta, ConcurrencyPermit, DrainStats, FleetSnapshotStore,
        InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow, RoutingSnapshot, StoreError,
        UsageLogRow, VmRuntimeRecord,
    };
    use scheduler_core::{EngineOptions, ManualClock};
    use scheduler_proto::{
        AffinityExplain, AffinityNote, BackendNodeConfig, BootstrapRequest, ConfigSnapshot,
        DecisionExplain, MemberRole, NodeCapacityConfig, PoolConfig, PoolMemberConfig, Provider,
        ResolvedPromptPolicy, Role, SelectedNodeInfo, WeightTierMode,
    };
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct StubAuth;
    #[async_trait]
    impl AuthStore for StubAuth {
        async fn authenticate_api_key(
            &self,
            _: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(None)
        }
        async fn acquire_concurrency(
            &self,
            k: &str,
            _: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(k, "s1", None))
        }
        async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct StubFleet(serde_json::Value);
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                raw: self.0.clone(),
                ..RoutingSnapshot::default()
            })
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, p: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(p.display().to_string()))
        }
    }

    #[derive(Default)]
    struct StubLog;
    #[async_trait]
    impl LogSink for StubLog {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    struct AllowAll;
    #[async_trait]
    impl PreDispatchGate for AllowAll {
        async fn evaluate(
            &self,
            _: &PreDispatchInput<'_>,
        ) -> Result<PreDispatchDecision, RiskError> {
            Ok(PreDispatchDecision::Allow)
        }
    }

    struct StubLicense;
    impl CragLicenseVerifier for StubLicense {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    fn make_stub_acquire_response(
        why: Option<AffinityWhy>,
        notes: Vec<AffinityNote>,
    ) -> AcquireResponse {
        AcquireResponse {
            lease_id: CompactString::const_new("lease-stub"),
            lease_ttl_ms: 120_000,
            selected_node: SelectedNodeInfo {
                node_key: NodeKey::from("claude_vm:vm1"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm1"),
                provider: Provider::Anthropic,
                effective_weight_tier: 1,
                sub_weight: 10,
            },
            resolved_pool_id: PoolId::from("__virtual_claude__"),
            prompt_policy: ResolvedPromptPolicy::default(),
            stood_in: false,
            preserve_machine_home: false,
            session_gate_wait_ms: 0,
            prior_node_key: None,
            prior_generation: 0,
            keep_session_pin: false,
            parent_node_key: None,
            reset_generation: 0,
            sticky_generation: 0,
            explain: DecisionExplain {
                affinity: AffinityExplain {
                    why,
                    notes,
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    #[test]
    fn only_fable_rate_limited_reason_scopes_the_cooldown_to_group_fable() {
        assert_eq!(
            fable_cooldown_scope("fable_rate_limited").as_deref(),
            Some("group:fable")
        );
        for other in [
            "account_quota_exhausted",
            "rate_limited_429",
            "overloaded_529",
            "fable_timeout",
            "",
        ] {
            assert_eq!(fable_cooldown_scope(other), None, "{other}");
            assert!(!is_fable_rate_limited(other), "{other}");
        }
    }

    #[test]
    fn failover_config_parses_keep_session_home_and_slot_busy_settings() {
        let base = FailoverConfig::default();
        assert!(!base.keep_session_home);
        assert!(!base.signature_repair);
        assert_eq!(base.home_slot_busy_retry_ms, 2_000);
        assert_eq!(base.home_slot_busy_max_wait_ms, 0);

        let resolved = base.resolve_with_routing(&serde_json::json!({
            "failover": {
                "keep_session_home": true,
                "signature_repair": true,
                "home_slot_busy_retry_ms": 250,
                "home_slot_busy_max_wait_ms": 4500
            }
        }));
        assert!(resolved.keep_session_home);
        assert!(resolved.signature_repair);
        assert_eq!(resolved.home_slot_busy_retry_ms, 250);
        assert_eq!(resolved.home_slot_busy_max_wait_ms, 4500);
    }

    #[test]
    fn session_pin_and_slot_busy_predicates_match_node_contract() {
        let acq_empty = make_stub_acquire_response(None, Vec::new());
        assert!(!acquired_with_session_pin(&acq_empty));
        let acq_ranked = make_stub_acquire_response(Some(AffinityWhy::TierRanked), Vec::new());
        assert!(!acquired_with_session_pin(&acq_ranked));

        for why in [
            AffinityWhy::SessionHit,
            AffinityWhy::SessionHitAfterWait,
            AffinityWhy::SessionStandInHit,
        ] {
            let acq = make_stub_acquire_response(Some(why), Vec::new());
            assert!(acquired_with_session_pin(&acq));
        }
        let acq_spill = make_stub_acquire_response(
            Some(AffinityWhy::TierRanked),
            vec![AffinityNote {
                why: AffinityWhy::SessionSpillBusy,
                node: NodeKey::from("claude_vm:vm1"),
            }],
        );
        assert!(acquired_with_session_pin(&acq_spill));

        assert!(is_zero_execution_slot_busy(ErrorClass::KernelBusy, None));
        assert!(is_zero_execution_slot_busy(
            ErrorClass::Server5xx,
            Some("runtime_queue_full")
        ));
        assert!(!is_zero_execution_slot_busy(
            ErrorClass::Server5xx,
            Some("internal_error")
        ));

        let (status, headers, body) = build_session_home_slot_busy_payload(3);
        assert_eq!(status.as_u16(), 529);
        assert_eq!(
            headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"]["code"], "pool_overloaded");
        assert_eq!(
            parsed["error"]["details"]["reason"],
            "session_home_slot_busy"
        );
        assert_eq!(parsed["error"]["details"]["attempt_count"], 3);
    }

    #[tokio::test]
    async fn advance_pre_commit_failure_enforces_keep_session_home_wait_and_no_switch() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = Arc::new(SchedulerEngine::with_clock(EngineOptions::default(), clock));
        let nodes = ["vm-home", "vm-backup"]
            .into_iter()
            .map(|id| BackendNodeConfig {
                node_key: CompactString::from(format!("claude_vm:{id}")),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(id),
                provider: Provider::Anthropic,
                protocol: None,
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 2,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: None,
            })
            .collect::<Vec<_>>();
        let members = ["vm-home", "vm-backup"]
            .into_iter()
            .enumerate()
            .map(|(i, id)| PoolMemberConfig {
                node_key: CompactString::from(format!("claude_vm:{id}")),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(id),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: (i + 1) as i32,
            })
            .collect::<Vec<_>>();
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-home"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes,
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });

        let fleet = Arc::new(StubFleet::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(StubAuth),
            fleet.clone(),
            Arc::new(StubLog),
            Arc::new(AllowAll),
            Arc::new(CragUdsClient::new(
                PathBuf::from("/virtual"),
                fleet,
                Arc::new(StubLicense),
            )),
            Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
        );
        let acq = engine
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req-home-1"),
                attempt_no: 1,
                controller_epoch: CompactString::const_new("ep-home"),
                min_config_version: 1,
                origin_pool_id: CompactString::const_new("__virtual_claude__"),
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("ak-home"),
                    allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
                    default_pool_id: Some(CompactString::const_new("__virtual_claude__")),
                    ..Default::default()
                },
                model: CompactString::const_new("claude-sonnet-4-6"),
                model_family: ModelFamily::Claude,
                protocol: CompactString::const_new("anthropic"),
                machine_id: None,
                session_id: CompactString::const_new("sess-home-1"),
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: false,
                no_queue: false,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: vec![],
                keep_pin_on_model_gate: false,
                model_gated_node_keys: vec![],
                skip_session_gate: false,
                session_affinity_first: true,
                continuing_node_keys: vec![],
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            })
            .await
            .unwrap();
        let guard = LeaseGuard::with_node(
            Arc::clone(&engine),
            acq.lease_id.clone(),
            acq.selected_node.node_key.clone(),
        );
        let home_nk = acq.selected_node.node_key.clone();
        let eff_cfg = FailoverConfig {
            keep_session_home: true,
            home_slot_busy_retry_ms: 5,
            home_slot_busy_max_wait_ms: 25,
            ..Default::default()
        };

        let req = parse_anthropic_inbound(Bytes::from(
            r#"{"model":"claude-sonnet-4-6","stream":true,"max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
        let ctx = AnthropicRequestContext {
            request_id: CompactString::const_new("req-home-1"),
            api_key: ApiKeyAuthRecord {
                id: CompactString::const_new("ak-home"),
                status: CompactString::const_new("active"),
                ..Default::default()
            },
            origin_pool_id: CompactString::const_new("__virtual_claude__"),
            ..Default::default()
        };

        let mut excluded = Vec::new();
        let mut gated = Vec::new();
        let attempted = HashSet::from([home_nk.clone()]);
        let mut same_retries = HashMap::new();
        let started_at = Instant::now();
        let deadline = started_at + Duration::from_secs(5);

        // 1) Within `home_slot_busy_max_wait_ms`, `KernelBusy` retries SAME home guard (never switches).
        let dec1 = runner
            .advance_pre_commit_failure(
                guard,
                &home_nk,
                &home_nk,
                FailureReport {
                    http_status: 503,
                    error_class: ErrorClass::KernelBusy,
                    error_signature: Some("runtime_queue_full".to_owned()),
                    ..Default::default()
                },
                true,
                2,
                deadline,
                1,
                0,
                3,
                12,
                &eff_cfg,
                Some(&home_nk),
                true,
                started_at,
                &mut excluded,
                &mut gated,
                &attempted,
                &mut same_retries,
                &ctx,
                &req,
                None,
            )
            .await;
        let kept_guard = match dec1 {
            AdvanceDecision::RetrySame(g) => g,
            _ => panic!("expected RetrySame on home slot busy before max_wait"),
        };

        // 2) Once `home_slot_busy_max_wait_ms` elapses, emits 529 `session_home_slot_busy` and releases lease.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let dec2 = runner
            .advance_pre_commit_failure(
                kept_guard,
                &home_nk,
                &home_nk,
                FailureReport {
                    http_status: 503,
                    error_class: ErrorClass::KernelBusy,
                    error_signature: Some("runtime_queue_full".to_owned()),
                    ..Default::default()
                },
                true,
                2,
                deadline,
                2,
                0,
                3,
                12,
                &eff_cfg,
                Some(&home_nk),
                true,
                started_at,
                &mut excluded,
                &mut gated,
                &attempted,
                &mut same_retries,
                &ctx,
                &req,
                None,
            )
            .await;
        match dec2 {
            AdvanceDecision::StopWithResponse(resp) => {
                assert_eq!(resp.status.as_u16(), 529);
                assert_eq!(resp.error_code.as_deref(), Some("pool_overloaded"));
                assert_eq!(
                    resp.error_message.as_deref(),
                    Some("session_home_slot_busy")
                );
            }
            _ => panic!("expected StopWithResponse(529) after home_slot_busy_max_wait_ms"),
        }
    }
}
