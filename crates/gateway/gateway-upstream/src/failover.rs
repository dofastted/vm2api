use crate::anthropic_rate_limits::AnthropicResponseHeadersTap;
use crate::api_direct::{ApiDirectClient, UpstreamTlsMode};
use crate::codex_rate_limits::{CodexRateLimitTap, FrameQuotaCell, FrameQuotaObservation};
use crate::codex_uds::CodexUdsClient;
use crate::crag_uds::CragUdsClient;
use crate::craggemini_client::CragGeminiClient;
use crate::google_ai_plan::GoogleAiPlanClient;
use crate::pricing::PriceCatalog;
use crate::quota_headers::{
    AnthropicQuotaPersistEvent, CodexRuntimePersistEvent,
    apply_upstream_attempt_response_telemetry, extract_anthropic_quota_persist_event,
    extract_codex_runtime_persist_event, parse_retry_after_sec,
    to_scheduler_quota_headers_with_context,
};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_platform::gemini_native::normalize_gemini_model_and_effort;
use gateway_platform::google_interactions::resolve_google_ai_plan_model;
use gateway_proto::{CacheTtl, ClaudeCodeSpec, SpecRegistry, SseMode, global_spec_registry};
use gateway_risk::PreDispatchGate;
use gateway_store::{
    AuthStore, CredentialLifecycleDelta, EVIDENCE_KIND_AUTH_EVENT, EVIDENCE_KIND_REFUSAL,
    EVIDENCE_KIND_SESSION_SNAPSHOT, EvidenceCaptureInput, FleetSnapshotStore, LogSink,
    SidebandObservabilitySink, UsageLogRow, is_account_auth_event_evidence,
    is_upstream_refusal_evidence,
};
use http::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use http::{HeaderMap, StatusCode};
use scheduler_core::SchedulerEngine;
use scheduler_proto::{AcquireResponse, AffinityWhy, ErrorClass, NodeKey, NodeType};
use std::collections::HashSet;
use std::sync::{Arc, Weak};
use tokio::sync::mpsc;

pub const MAX_ACCOUNTS_PER_REQUEST_CAP: usize = 16;
pub const DEFAULT_MAX_ACCOUNTS_PER_REQUEST: usize = 4;
pub const STREAM_IDLE_TIMEOUT_MIN_MS: u64 = 30_000;
pub const STREAM_IDLE_TIMEOUT_MAX_MS: u64 = 3_600_000;
/// Gemini sampling/encoding of `video/*` input delays the first byte far beyond text turns.
pub const GEMINI_VIDEO_FIRST_BYTE_MULTIPLIER: u64 = 2;

/// A 429 whose only rejected window is Fable's `7d_oi` (`classify_upstream_http_response` reason
/// `fable_rate_limited`) must cool just the Fable family, never the whole node (#3626).
fn is_fable_rate_limited(reason: &str) -> bool {
    reason == "fable_rate_limited"
}

pub(crate) fn fable_cooldown_scope(reason: &str) -> Option<CompactString> {
    is_fable_rate_limited(reason).then(|| CompactString::const_new("group:fable"))
}
const MAX_STICKY_BETA_ACCOUNTS: usize = 4096;

/// `routing.gemini.pool.first_byte_timeout_ms` default (`DEFAULT_GEMINI_ROUTING` /
/// `vm2-core` routing normalize): a Gemini turn without an explicit pool value waits 180s for its
/// first byte, not the generic 600s `failover.first_byte_timeout_ms`.
pub const GEMINI_DEFAULT_FIRST_BYTE_TIMEOUT_MS: u64 = 180_000;
/// Default bounded drain window after sending an upstream graceful interrupt on client cancel (5s).
pub const DEFAULT_CANCEL_DRAIN_TIMEOUT_MS: u64 = 5_000;
/// Hard ceiling for graceful interrupt drain timeout (5s).
pub const CANCEL_DRAIN_TIMEOUT_MAX_MS: u64 = 5_000;

#[derive(Debug)]
pub struct GatewayStreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body_rx: mpsc::Receiver<Bytes>,
    pub selected_node: Option<NodeKey>,
    /// Captured when the upstream was selected, before any workspace rotation.
    pub response_metadata: crate::ResponseMetadata,
    /// Graceful turn-interrupt signal shared with the background stream pump.
    pub cancel_token: Option<crate::codex_ws::CancelToken>,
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
    /// Bounded timeout (ms, capped at 5s) to drain upstream terminal usage after client cancel.
    pub cancel_drain_timeout_ms: u64,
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
            signature_repair: true,
            home_slot_busy_retry_ms: 2_000,
            home_slot_busy_max_wait_ms: 0,
            cancel_drain_timeout_ms: DEFAULT_CANCEL_DRAIN_TIMEOUT_MS,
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
    /// Before reading the model only the ingress ceiling is known. The selected
    /// vendor's deadline includes time already spent reading and authenticating.
    pub fn before_classification(&self, routing: &serde_json::Value) -> Self {
        if routing.get("vendors").is_some() {
            self.clone()
        } else {
            self.resolve_with_routing(routing)
        }
    }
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
            .and_then(json_nonneg_u64)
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
        if let Some(n) = fo.get("cancel_drain_timeout_ms").and_then(json_nonneg_u64) {
            out.cancel_drain_timeout_ms = n.min(CANCEL_DRAIN_TIMEOUT_MAX_MS);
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

/// Non-blocking callback receiving parsed Codex response runtime snapshots for async PG write-behind.
pub type CodexRuntimePersistHook = Arc<dyn Fn(CodexRuntimePersistEvent) + Send + Sync>;

/// Non-blocking callback receiving passive Anthropic unified quota snapshots for write-behind into
/// `accounts.extra` (#4016). Must never block the response path.
pub type AnthropicQuotaPersistHook = Arc<dyn Fn(AnthropicQuotaPersistEvent) + Send + Sync>;

/// Outcome of an in-request ABI 1 per-slot Codex OAuth 401 refresh attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CodexAccessRefreshOutcome {
    /// Access token rotated and persisted to `vms/<id>/codex-credentials.json`; replay once on same slot.
    Rotated,
    /// OAuth token endpoint reported explicit revocation/dead grant; park slot and fail over.
    GrantDead {
        reason: CompactString,
        grant: scheduler_proto::CodexGrant,
        observed_at_ms: u64,
    },
    /// Refresh skipped (e.g. shared kernel mode, missing RT, or transient network failure).
    Skipped { reason: CompactString },
}

/// Async singleflight-coalesced hook refreshing a per-slot Codex VM's OAuth access token on 401 `token_expired`.
pub type CodexPerSlotRefreshHook = Arc<
    dyn Fn(
            String,
            scheduler_proto::CodexGrant,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = CodexAccessRefreshOutcome> + Send>>
        + Send
        + Sync,
>;

pub type LiveProbe = dyn Fn(
        &HeaderMap,
        &serde_json::Value,
        gateway_proto::health_probe::HealthProbeProtocol,
        Option<bool>,
        &str,
    ) -> Result<Option<gateway_proto::health_probe::HealthProbeDecision>, ()>
    + Send
    + Sync;

/// Synchronous hook notified whenever a Claude VM observes pre-commit `auth_dead` / ban telemetry,
/// allowing the control plane to run same-`/24` subnet cascade alerting & protective pausing.
pub type ClaudeAuthDeadHook = Arc<dyn Fn(&NodeKey, &str) + Send + Sync>;

const MAX_ANTHROPIC_SANITIZER_CACHE_ENTRIES: usize = 8;

#[derive(Clone)]
struct CachedAnthropicSanitizerEntry {
    snapshot: Weak<gateway_store::RoutingSnapshot>,
    config: Arc<gateway_sanitize::anthropic::AnthropicSanitizerConfig>,
}

/// Snapshot-keyed cache for parsed [`gateway_sanitize::anthropic::AnthropicSanitizerConfig`].
///
/// Keying by [`Weak<gateway_store::RoutingSnapshot>`] guarantees:
/// - Zero ABA: while a `Weak` remains cached, the underlying `ArcInner` heap allocation cannot be
///   freed or reused at the same address, and `weak_count >= 1` also blocks in-place `Arc::get_mut`.
/// - Immediate refresh on reload: newly published `Arc<RoutingSnapshot>` instances always have a
///   distinct allocation address and immediately parse once while pruning dead `Weak` entries.
/// - Zero stale payload retention: dropping an old `Arc<RoutingSnapshot>` immediately frees its
///   `raw: serde_json::Value` without waiting for cache eviction.
/// - Zero per-request copy: hits only perform a wait-free `ArcSwap::load`, pointer comparison, and
///   `Arc::clone` of the shared config.
pub(crate) struct AnthropicSanitizerConfigCache {
    entries: arc_swap::ArcSwap<Vec<CachedAnthropicSanitizerEntry>>,
    write_lock: parking_lot::Mutex<()>,
}

impl Default for AnthropicSanitizerConfigCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicSanitizerConfigCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: arc_swap::ArcSwap::from_pointee(Vec::new()),
            write_lock: parking_lot::Mutex::new(()),
        }
    }

    pub(crate) fn get_or_parse(
        &self,
        routing_snap: &Arc<gateway_store::RoutingSnapshot>,
    ) -> Arc<gateway_sanitize::anthropic::AnthropicSanitizerConfig> {
        self.get_or_parse_with(
            routing_snap,
            gateway_sanitize::anthropic::AnthropicSanitizerConfig::from_routing_json,
        )
    }

    pub(crate) fn get_or_parse_with<F>(
        &self,
        routing_snap: &Arc<gateway_store::RoutingSnapshot>,
        parse: F,
    ) -> Arc<gateway_sanitize::anthropic::AnthropicSanitizerConfig>
    where
        F: FnOnce(&serde_json::Value) -> gateway_sanitize::anthropic::AnthropicSanitizerConfig,
    {
        let target_ptr = Arc::as_ptr(routing_snap);
        {
            let entries = self.entries.load();
            if let Some(hit) = entries
                .iter()
                .find(|entry| std::ptr::eq(entry.snapshot.as_ptr(), target_ptr))
            {
                return Arc::clone(&hit.config);
            }
        }

        let _guard = self.write_lock.lock();
        let current = self.entries.load();
        if let Some(hit) = current
            .iter()
            .find(|entry| std::ptr::eq(entry.snapshot.as_ptr(), target_ptr))
        {
            return Arc::clone(&hit.config);
        }

        let parsed = Arc::new(parse(&routing_snap.raw));
        let mut next: Vec<CachedAnthropicSanitizerEntry> = current
            .iter()
            .filter(|entry| entry.snapshot.strong_count() > 0)
            .cloned()
            .collect();
        if next.len() >= MAX_ANTHROPIC_SANITIZER_CACHE_ENTRIES {
            let drop_count = next.len() + 1 - MAX_ANTHROPIC_SANITIZER_CACHE_ENTRIES;
            next.drain(..drop_count);
        }
        next.push(CachedAnthropicSanitizerEntry {
            snapshot: Arc::downgrade(routing_snap),
            config: Arc::clone(&parsed),
        });
        self.entries.store(Arc::new(next));
        parsed
    }

    #[cfg(test)]
    pub(crate) fn cached_len(&self) -> usize {
        self.entries.load().len()
    }
}

/// `true` when the administrator switched off the Gemini model a caller asked for, in any spelling.
pub type GeminiModelDisabled = dyn Fn(&str) -> bool + Send + Sync;

pub type GptPrioritySupportResolver = dyn Fn(&str) -> Option<bool> + Send + Sync;

type GptPolicyFallbackCache =
    Arc<parking_lot::Mutex<Option<(std::time::Instant, Option<serde_json::Value>)>>>;

pub struct FailoverRunner {
    pub(crate) tool_history: Arc<parking_lot::Mutex<crate::tool_history::History>>,
    pub live_probe: std::sync::OnceLock<Arc<LiveProbe>>,
    /// The panel's model policy. Unset (no control plane) = nothing is switched off.
    pub gemini_model_disabled: std::sync::OnceLock<Arc<GeminiModelDisabled>>,
    /// Live per-model context-window resolver wired from `PolicyStore` + `GptPolicyCache`.
    /// Unset (no control plane) falls back to embedded seed catalogs.
    pub model_context_window:
        std::sync::OnceLock<Arc<crate::context_limit::ModelContextWindowResolver>>,
    pub gpt_priority_supported: std::sync::OnceLock<Arc<GptPrioritySupportResolver>>,
    pub claude_auth_dead_hook: std::sync::OnceLock<ClaudeAuthDeadHook>,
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
    gpt_policy_fallback_cache: GptPolicyFallbackCache,
    anthropic_sanitizer_cache: Arc<AnthropicSanitizerConfigCache>,
    sanitizer_prefix_cache: Arc<std::sync::Mutex<gateway_proto::SanitizerPrefixCache>>,
    conversation_cache_ttl_pin: Arc<std::sync::Mutex<gateway_proto::ConversationCacheTtlPin>>,
    pub(crate) quota_reads: Arc<crate::unified::quota_reads::QuotaReads>,
    previous_responses: Arc<crate::unified::PreviousResponseStore>,
    non_resumable_tool_continuations: Arc<crate::unified::NonResumableToolContinuationStore>,
    gemini_tool_continuations: Arc<crate::unified::GeminiToolContinuationStore>,
    gemini_conversation_lineage: Arc<crate::unified::GeminiConversationLineageStore>,
    gemini_system_prefix_affinity: Arc<crate::unified::GeminiSystemPrefixAffinityStore>,
    gemini_session_presets: Arc<crate::unified::GeminiSessionPresetStore>,
    session_home_paths: Arc<crate::unified::SessionHomePathStore>,
    session_brands: Arc<crate::unified::SessionBrandStore>,
    session_context_usage: Arc<crate::context_limit::SessionContextUsageStore>,
    context_calibration: Arc<crate::context_limit::ContextCalibrationStore>,
    codex_files: Arc<crate::codex_uds::CodexFileOwnershipRegistry>,
    codex_realtime: Arc<crate::codex_uds::CodexRealtimeCallRegistry>,
    codex_runtime_persist_hook: Option<CodexRuntimePersistHook>,
    anthropic_quota_persist_hook: Option<AnthropicQuotaPersistHook>,
    codex_per_slot_refresh_hook: Option<CodexPerSlotRefreshHook>,
    codex_degraded_passive_hook: Option<crate::codex_degraded::CodexDegradedPassiveHook>,
    prompt_translator: Option<Arc<dyn crate::prompt_translation::PromptTranslator>>,
    thinking_sig_cipher: Option<Arc<gateway_proto::thinking_sig_cipher::ThinkingSigCipher>>,
    siwc_provider: Arc<parking_lot::RwLock<Option<Arc<dyn crate::siwc::SiwcCredentialProvider>>>>,
    config: FailoverConfig,
}

/// The account's kernel refuses longer model names. The switch is not asked about them: reading one
/// takes it time in proportion to its length.
const MAX_GOOGLE_MODEL_NAME: usize = 128;

/// Old names the account's kernel turns into another model and the switch does not know, or knows
/// only without a tier suffix (`nano-banana-3`). Copied from `normalize_known_base_alias` in
/// `src/models.rs` of `antigravity-cli-proxy`, without the renames the switch reads by itself.
/// A rename added there has to be added here, or the old name reaches a model that is switched off.
const KERNEL_RENAMED_MODELS: [(&str, &str); 8] = [
    ("nano-banana-2", "gemini-3.1-flash-image"),
    ("nano-banana-3", "gemini-nano-banana-3"),
    ("nano-banana-3-preview", "gemini-nano-banana-3"),
    ("claude-4-6-opus", "claude-opus-4-6"),
    ("claude-4-6-sonnet", "claude-sonnet-4-6"),
    ("claude-4-5-sonnet", "claude-sonnet-4-5"),
    ("claude-4-5-haiku", "claude-haiku-4-5"),
    ("claude-5-5-opus", "claude-opus-5-5"),
];

/// The model the kernel makes of an old name, and the tier suffix the name carried. Same order as
/// the kernel's `parse_model_spec`; the caller has taken off what comes before the tier.
fn kernel_renamed_model(name: &str) -> Option<(&'static str, Option<&'static str>)> {
    let lower = name.to_ascii_lowercase();
    let mut base = lower.strip_prefix("ag-").unwrap_or(&lower).to_owned();
    // `claude-4.6-opus`. The kernel looks at dots between digits only; no model has one elsewhere.
    if base.starts_with("claude-") {
        base = base.replace('.', "-");
    }
    let renamed = |base: &str| {
        KERNEL_RENAMED_MODELS
            .iter()
            .find(|(old, _)| *old == base)
            .map(|(_, new)| *new)
    };
    if let Some(model) = renamed(&base) {
        return Some((model, None));
    }
    [
        "extra-high",
        "minimal",
        "medium",
        "xhigh",
        "high",
        "low",
        "max",
    ]
    .into_iter()
    .find_map(|tier| {
        let base = base.strip_suffix(tier)?.strip_suffix('-')?;
        Some((renamed(base)?, Some(tier)))
    })
}

/// An old name in parentheses form under the kernel's name for it, parentheses as written. The switch
/// reads `(auto)` as a tier, which the sender's normalization does not pass on.
fn renamed_with_parentheses(name: &str) -> Option<String> {
    fn without_1m(name: &str) -> &str {
        let name = name.trim();
        name.strip_suffix("[1m]")
            .or_else(|| name.strip_suffix("[1M]"))
            .unwrap_or(name)
            .trim()
    }
    let name = without_1m(name);
    let (stem, parentheses) = name.split_at(name.rfind('(')?);
    let stem = without_1m(stem);
    let stem = stem
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("anti-"))
        .map_or(stem, |_| &stem[5..]);
    let (model, _) = kernel_renamed_model(stem)?;
    Some(format!("{model}{parentheses}"))
}

/// Whether `model`, or any name the senders make of it on the way to a Google account, is switched
/// off. The switch reads fewer spellings than the senders do, so it is asked about their names too.
/// Each sender drops a marker once, so eight rounds see every name one of them can end up with.
fn reaches_disabled_gemini_model(model: &str, disabled: &GeminiModelDisabled) -> bool {
    // All the switch reads of a path. Taken here so that a long path costs it nothing.
    fn last_segment(name: &str) -> &str {
        let name = name.trim();
        name.split('/')
            .rfind(|part| !part.is_empty())
            .unwrap_or(name)
            .trim()
    }
    let mut name = model.to_owned();
    let mut effort: Option<String> = None;
    for _ in 0..8 {
        let segment = last_segment(&name);
        let ask = |name: &str, effort: Option<&str>| match effort {
            Some(effort) => disabled(&format!("{name}({effort})")),
            None => disabled(name),
        };
        let asked = segment.len() <= MAX_GOOGLE_MODEL_NAME
            && (ask(segment, effort.as_deref())
                || kernel_renamed_model(segment)
                    .is_some_and(|(model, tier)| ask(model, effort.as_deref().or(tier)))
                || renamed_with_parentheses(segment).is_some_and(|name| disabled(&name)));
        if asked || resolve_google_ai_plan_model(&name).is_some_and(|(spec, _)| disabled(spec.id)) {
            return true;
        }
        let (mut next, implied) = normalize_gemini_model_and_effort(&name);
        // `auto` is no tier of its own: the switch would read it as `medium`.
        effort = effort.or(implied.filter(|e| e != "auto"));
        if next == name {
            // The account's kernel drops these too when the gateway leaves them in place.
            let lower = name.to_ascii_lowercase();
            let Some(end) = lower
                .strip_suffix(')')
                .and_then(|s| s.rfind('('))
                .or_else(|| lower.strip_suffix("-latest").map(str::len))
                .or_else(|| lower.strip_suffix("-thinking").map(str::len))
            else {
                return false;
            };
            next = name[..end].trim().to_owned();
        }
        name = next;
        if last_segment(&name).len() > MAX_GOOGLE_MODEL_NAME {
            return false;
        }
    }
    false
}

impl FailoverRunner {
    pub fn configure_tool_history(&self, routing: &serde_json::Value) {
        self.tool_history.lock().configure(routing);
    }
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
            live_probe: std::sync::OnceLock::new(),
            gemini_model_disabled: std::sync::OnceLock::new(),
            model_context_window: std::sync::OnceLock::new(),
            gpt_priority_supported: std::sync::OnceLock::new(),
            claude_auth_dead_hook: std::sync::OnceLock::new(),
            tool_history: Arc::default(),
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
            gpt_policy_fallback_cache: Arc::new(parking_lot::Mutex::new(None)),
            anthropic_sanitizer_cache: Arc::new(AnthropicSanitizerConfigCache::new()),
            sanitizer_prefix_cache: Arc::new(std::sync::Mutex::new(
                gateway_proto::SanitizerPrefixCache::new(),
            )),
            conversation_cache_ttl_pin: Arc::new(std::sync::Mutex::new(
                gateway_proto::ConversationCacheTtlPin::default(),
            )),
            quota_reads: Arc::default(),
            previous_responses: Arc::new(crate::unified::PreviousResponseStore::new()),
            non_resumable_tool_continuations: Arc::new(
                crate::unified::NonResumableToolContinuationStore::new(),
            ),
            gemini_tool_continuations: Arc::new(crate::unified::GeminiToolContinuationStore::new()),
            gemini_conversation_lineage: Arc::new(
                crate::unified::GeminiConversationLineageStore::new(),
            ),
            gemini_system_prefix_affinity: Arc::new(
                crate::unified::GeminiSystemPrefixAffinityStore::new(),
            ),
            gemini_session_presets: Arc::new(crate::unified::GeminiSessionPresetStore::new()),
            session_home_paths: Arc::new(crate::unified::SessionHomePathStore::new()),
            session_brands: Arc::new(crate::unified::SessionBrandStore::new()),
            session_context_usage: Arc::new(crate::context_limit::SessionContextUsageStore::new()),
            context_calibration: Arc::new(crate::context_limit::ContextCalibrationStore::new()),
            codex_files: Arc::new(crate::codex_uds::CodexFileOwnershipRegistry::default()),
            codex_realtime: Arc::new(crate::codex_uds::CodexRealtimeCallRegistry::default()),
            codex_runtime_persist_hook: None,
            anthropic_quota_persist_hook: None,
            codex_per_slot_refresh_hook: None,
            codex_degraded_passive_hook: None,
            prompt_translator: None,
            thinking_sig_cipher: None,
            siwc_provider: Arc::new(parking_lot::RwLock::new(None)),
            config,
        }
    }

    pub fn with_codex_client(mut self, codex_client: Arc<CodexUdsClient>) -> Self {
        self.codex_client = codex_client;
        self
    }

    pub fn with_siwc_provider(
        self,
        provider: Arc<dyn crate::siwc::SiwcCredentialProvider>,
    ) -> Self {
        *self.siwc_provider.write() = Some(provider);
        self
    }

    pub fn set_siwc_provider(&self, provider: Arc<dyn crate::siwc::SiwcCredentialProvider>) {
        *self.siwc_provider.write() = Some(provider);
    }

    pub(crate) fn siwc_provider(&self) -> Option<Arc<dyn crate::siwc::SiwcCredentialProvider>> {
        self.siwc_provider.read().clone()
    }

    /// Share Codex file ownership through state Redis instead of process memory.
    pub fn with_codex_file_cache(mut self, cache: Arc<gateway_store::GatewayCache>) -> Self {
        self.codex_files =
            Arc::new(crate::codex_uds::CodexFileOwnershipRegistry::default().with_cache(cache));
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

    pub fn codex_runtime_persist_hook(&self) -> Option<&CodexRuntimePersistHook> {
        self.codex_runtime_persist_hook.as_ref()
    }

    pub fn with_codex_runtime_persist_hook(mut self, hook: CodexRuntimePersistHook) -> Self {
        self.codex_runtime_persist_hook = Some(hook);
        self
    }

    pub fn with_anthropic_quota_persist_hook(mut self, hook: AnthropicQuotaPersistHook) -> Self {
        self.anthropic_quota_persist_hook = Some(hook);
        self
    }

    pub fn with_codex_per_slot_refresh_hook(mut self, hook: CodexPerSlotRefreshHook) -> Self {
        self.codex_per_slot_refresh_hook = Some(hook);
        self
    }

    pub fn report_codex_revocation(
        engine: &SchedulerEngine,
        node_key: NodeKey,
        grant: &scheduler_proto::CodexGrant,
        observed_at_ms: u64,
        reason: CompactString,
    ) -> bool {
        let source = scheduler_proto::TelemetrySource::DataPlane;
        engine
            .update_telemetry_from_at(
                source,
                scheduler_proto::TelemetryBatchRequest {
                    source,
                    nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                        node_key,
                        schedulable: Some(false),
                        unschedulable_reason: Some(Some(reason)),
                        ..Default::default()
                    }],
                },
                observed_at_ms,
                grant,
            )
            .updated
            == 1
    }

    pub fn with_codex_degraded_passive_hook(
        mut self,
        hook: crate::codex_degraded::CodexDegradedPassiveHook,
    ) -> Self {
        self.codex_degraded_passive_hook = Some(hook);
        self
    }

    /// Attach the `claude-translation` plugin: Step 2 lets it rewrite the current user turn of
    /// requests bound for Claude Code slots.
    pub fn with_prompt_translator(
        mut self,
        translator: Arc<dyn crate::prompt_translation::PromptTranslator>,
    ) -> Self {
        self.prompt_translator = Some(translator);
        self
    }

    pub fn prompt_translator(
        &self,
    ) -> Option<&Arc<dyn crate::prompt_translation::PromptTranslator>> {
        self.prompt_translator.as_ref()
    }

    /// Attach the `anthropic-thinking-signature` cipher shared with the panel plugin.
    pub fn with_thinking_sig_cipher(
        mut self,
        cipher: Arc<gateway_proto::thinking_sig_cipher::ThinkingSigCipher>,
    ) -> Self {
        self.thinking_sig_cipher = Some(cipher);
        self
    }

    pub fn thinking_sig_cipher(
        &self,
    ) -> Option<&Arc<gateway_proto::thinking_sig_cipher::ThinkingSigCipher>> {
        self.thinking_sig_cipher.as_ref()
    }

    pub fn codex_degraded_passive_hook(
        &self,
    ) -> Option<&crate::codex_degraded::CodexDegradedPassiveHook> {
        self.codex_degraded_passive_hook.as_ref()
    }

    pub(crate) async fn load_gpt_model_policy_fallback(&self) -> Option<serde_json::Value> {
        const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
        const NEGATIVE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);
        const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

        let now = std::time::Instant::now();
        if let Some((expires_at, cached)) = self.gpt_policy_fallback_cache.lock().as_ref() {
            if *expires_at > now {
                return cached.clone();
            }
        }
        match tokio::time::timeout(
            READ_TIMEOUT,
            self.auth_store.read_setting_json("gpt_model_policy"),
        )
        .await
        {
            Ok(Ok(val)) => {
                *self.gpt_policy_fallback_cache.lock() = Some((now + CACHE_TTL, val.clone()));
                val
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    "failed to read gpt_model_policy for service_tier check; failing open"
                );
                *self.gpt_policy_fallback_cache.lock() = Some((now + NEGATIVE_BACKOFF, None));
                None
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = READ_TIMEOUT.as_millis() as u64,
                    "timed out reading gpt_model_policy for service_tier check; failing open"
                );
                *self.gpt_policy_fallback_cache.lock() = Some((now + NEGATIVE_BACKOFF, None));
                None
            }
        }
    }

    /// Apply a Codex upstream response to the scheduler node and emit its parsed runtime
    /// telemetry (`x-codex-*` windows/credits/park) to the non-blocking PG `codex_slot_runtime`
    /// write-behind channel (`P1-1`), both under the slot's quota order lock
    /// ([`codex_quota_order_lock`]).
    pub fn apply_codex_response(
        &self,
        node_key: NodeKey,
        vm_id: &str,
        grant: &scheduler_proto::CodexGrant,
        status: StatusCode,
        headers: &HeaderMap,
        body_snippet: Option<&str>,
    ) -> Option<scheduler_proto::QuotaHeaders> {
        Self::apply_codex_response_on(
            &self.engine,
            self.codex_runtime_persist_hook.as_ref(),
            node_key,
            (vm_id, grant),
            status,
            headers,
            body_snippet,
        )
    }

    pub fn apply_codex_response_on(
        engine: &SchedulerEngine,
        hook: Option<&CodexRuntimePersistHook>,
        node_key: NodeKey,
        request: (&str, &scheduler_proto::CodexGrant),
        status: StatusCode,
        headers: &HeaderMap,
        body_snippet: Option<&str>,
    ) -> Option<scheduler_proto::QuotaHeaders> {
        let (vm_id, grant) = request;
        let _order = codex_quota_order_lock(vm_id).lock();
        let now_ms = engine.now_ms();
        let before = engine.codex_quota_origins(node_key.as_str()).0;
        let result = crate::quota_headers::apply_response_at(
            engine,
            node_key.clone(),
            status,
            headers,
            body_snippet,
            crate::quota_headers::ResponseSample::Codex(now_ms, grant),
        );
        let batch_zero = result.is_some_and(|batch| batch.updated == 0);
        let grant_mismatch = !engine
            .config_snapshot()
            .codex_grant(&node_key)
            .is_some_and(|g| g.resolve(vm_id, grant).is_some());
        if batch_zero || grant_mismatch {
            tracing::warn!(
                node_key = %node_key,
                vm_id = %vm_id,
                http_status = status.as_u16(),
                batch_updated_zero = batch_zero,
                codex_grant_mismatch = grant_mismatch,
                "dropping codex response telemetry due to codex_grant mismatch or zero updated batch"
            );
            return None;
        }
        if let Some(hook) = hook
            && let Some(mut ev) = extract_codex_runtime_persist_event(
                grant,
                vm_id,
                status,
                headers,
                body_snippet,
                now_ms,
            )
        {
            ev.passive_gens = frame_gens(engine, node_key.as_str(), before);
            hook(ev);
        }
        to_scheduler_quota_headers_with_context(headers, body_snippet, now_ms)
    }

    /// Build the passive in-stream rate-limit observer for one Codex attempt (#4496).
    ///
    /// Every `codex.rate_limits` frame immediately feeds the turn's merged reading to the
    /// scheduler (`DataPlane` telemetry, so quota gates and cooldown revalidation see it even if
    /// the client disconnects before release) and to `codex_slot_runtime`, and stores it in the
    /// returned cell for the attempt's lease release to overlay on the response-header reading.
    pub fn codex_rate_limit_tap(
        &self,
        node_key: NodeKey,
        vm_id: &str,
        grant: scheduler_proto::CodexGrant,
    ) -> (CodexRateLimitTap, FrameQuotaCell) {
        Self::codex_rate_limit_tap_on(
            Arc::clone(&self.engine),
            self.codex_runtime_persist_hook.clone(),
            node_key,
            vm_id,
            grant,
        )
    }

    /// [`Self::codex_rate_limit_tap`] on an explicit engine and write-behind hook.
    pub fn codex_rate_limit_tap_on(
        engine: Arc<SchedulerEngine>,
        hook: Option<CodexRuntimePersistHook>,
        node_key: NodeKey,
        vm_id: &str,
        grant: scheduler_proto::CodexGrant,
    ) -> (CodexRateLimitTap, FrameQuotaCell) {
        let cell: FrameQuotaCell = Arc::default();
        let vm_id = vm_id.to_owned();
        let sink = Arc::clone(&cell);
        // Per field (`QuotaField` order): when the stream last sampled it.
        let mut sampled = [None; 5];
        let mut generations = [0; 5];
        let clock = engine.clone();
        let tap = CodexRateLimitTap::with_delta(
            Some(codex_quota_order_lock(&vm_id)),
            Box::new(move || clock.now_ms()),
            Box::new(move |headers, merged, now_ms| {
                let before = engine.codex_quota_origins(node_key.as_str()).0;
                let result = crate::quota_headers::apply_response_at(
                    &engine,
                    node_key.clone(),
                    StatusCode::OK,
                    headers,
                    None,
                    crate::quota_headers::ResponseSample::Codex(now_ms, &grant),
                );
                if result.is_some_and(|batch| batch.updated == 0)
                    || !engine
                        .config_snapshot()
                        .codex_grant(&node_key)
                        .is_some_and(|g| g.resolve(&vm_id, &grant).is_some())
                {
                    return;
                }
                if let Some(hook) = hook.as_ref()
                    && let Some(mut ev) = extract_codex_runtime_persist_event(
                        &grant,
                        &vm_id,
                        StatusCode::OK,
                        merged,
                        None,
                        now_ms,
                    )
                {
                    // The write-behind event includes the whole turn so a dropped earlier event
                    // does not lose a window. Only the fields the delta carries (what the node just
                    // took) advance their own sampling clock and can win a same-ms tie in PG; a
                    // utilization and a reset of the same window are dated independently.
                    let delta =
                        crate::quota_headers::parse_codex_ratelimit_headers(headers, now_ms)
                            .unwrap_or_default();
                    let credits =
                        crate::quota_headers::parse_codex_credits_headers(headers, now_ms);
                    let present = [
                        delta.quota_util_5h_pct.is_some(),
                        delta.quota_util_7d_pct.is_some(),
                        credits.is_some(),
                        delta.quota_reset_5h_at_ms.is_some(),
                        delta.quota_reset_7d_at_ms.is_some(),
                    ];
                    let installed = frame_gens(&engine, node_key.as_str(), before);
                    for (i, present) in present.into_iter().enumerate() {
                        if present {
                            sampled[i] = Some(now_ms);
                            generations[i] = installed[i];
                        }
                    }
                    for (id, used, reset) in [("5h", 0, 3), ("7d", 1, 4)] {
                        for (suffix, i) in [("sampled_at", used), ("reset_sampled_at", reset)] {
                            if let Some(at) = sampled[i] {
                                ev.extra_patch
                                    .insert(format!("codex_{id}_{suffix}"), serde_json::json!(at));
                            }
                        }
                    }
                    ev.carried = present.map(|p| !p);
                    ev.passive_gens = generations;
                    if let (Some(c), Some(at)) = (&mut ev.credits, sampled[2]) {
                        c.fetched_at_ms = at;
                    }
                    hook(ev);
                }
                let quota = to_scheduler_quota_headers_with_context(merged, None, now_ms);
                let retry_after_sec = parse_retry_after_sec(merged, now_ms);
                if quota.is_some() || retry_after_sec.is_some() {
                    *sink.lock() = Some(FrameQuotaObservation {
                        quota,
                        retry_after_sec,
                    });
                }
            }),
        );
        (tap, cell)
    }

    /// Build the passive in-stream quota observer for one Claude dataplane attempt (#4590).
    ///
    /// `wrap` slots (`kin-kernel` + `cli-node`) carry the upstream `anthropic-ratelimit-unified-*`
    /// headers only inside the SSE body (`event: response_headers`, after `message_stop`). Every
    /// such frame feeds the same two sinks as dispatch-time response headers: the scheduler
    /// (`DataPlane` telemetry) and the `accounts.extra` write-behind. The returned cell lets the
    /// attempt's lease release attach failure-classification metadata (rejected windows,
    /// `Retry-After`) without replaying stale live telemetry over concurrent turns.
    pub fn anthropic_response_headers_tap(
        &self,
        node_key: NodeKey,
        vm_id: &str,
        status: StatusCode,
        request_started_at_ms: u64,
    ) -> (AnthropicResponseHeadersTap, FrameQuotaCell) {
        let cell: FrameQuotaCell = Arc::default();
        let engine = Arc::clone(&self.engine);
        let hook = self.anthropic_quota_persist_hook.clone();
        let account = self.anthropic_quota_account(node_key.as_str(), vm_id);
        let vm_id = vm_id.to_owned();
        let sink = Arc::clone(&cell);
        let tap = AnthropicResponseHeadersTap::new(Box::new(move |headers: &HeaderMap| {
            let now_ms = engine.now_ms();
            let _ = apply_upstream_attempt_response_telemetry(
                &engine,
                node_key.clone(),
                status,
                headers,
                None,
                request_started_at_ms,
            );
            if let Some(hook) = hook.as_ref()
                && let Some(ev) = extract_anthropic_quota_persist_event(
                    &vm_id,
                    &account,
                    status,
                    headers,
                    now_ms,
                    request_started_at_ms,
                )
            {
                hook(ev);
            }
            let quota = to_scheduler_quota_headers_with_context(headers, None, now_ms);
            let retry_after_sec = parse_retry_after_sec(headers, now_ms);
            *sink.lock() = Some(FrameQuotaObservation {
                quota,
                retry_after_sec,
            });
        }));
        (tap, cell)
    }

    /// The account a Claude node's passive quota samples belong to: the node's configured
    /// `account_session_key` at dispatch time (the scheduler's passive sample key); nodes without
    /// one fall back to the slot id like `resolveAccountSessionKey`.
    fn anthropic_quota_account(&self, node_key: &str, vm_id: &str) -> String {
        let snapshot = self.engine.config_snapshot();
        snapshot
            .get_node(node_key)
            .and_then(|n| n.account_session_key.as_deref())
            .filter(|a| !a.trim().is_empty())
            .unwrap_or(vm_id)
            .to_owned()
    }

    /// Emit the passive `anthropic-ratelimit-unified-*` snapshot of an Anthropic upstream response
    /// to the non-blocking `accounts.extra` write-behind (#4016). The account is the node's
    /// configured `account_session_key` at dispatch time (the scheduler's passive sample key);
    /// nodes without one fall back to the slot id like `resolveAccountSessionKey`.
    pub fn record_anthropic_quota_response(
        &self,
        node_key: &str,
        vm_id: &str,
        status: StatusCode,
        headers: &HeaderMap,
        request_started_at_ms: u64,
    ) {
        let Some(ref hook) = self.anthropic_quota_persist_hook else {
            return;
        };
        let account = self.anthropic_quota_account(node_key, vm_id);
        if let Some(ev) = extract_anthropic_quota_persist_event(
            vm_id,
            &account,
            status,
            headers,
            self.engine.now_ms(),
            request_started_at_ms,
        ) {
            hook(ev);
        }
    }

    /// Attempt in-request OAuth access token rotation for ABI 1 (`per-slot`) Codex VMs ONLY (`P0-15`).
    /// Never runs for ABI 2 shared kernel targets so the shared kernel remains the sole credential writer.
    pub async fn refresh_codex_per_slot_if_eligible(
        &self,
        vm: &gateway_store::VmRuntimeRecord,
        grant: &scheduler_proto::CodexGrant,
    ) -> CodexAccessRefreshOutcome {
        if self.codex_client.is_shared_target(vm) {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("shared_kernel_single_writer"),
            };
        }
        let Some(ref hook) = self.codex_per_slot_refresh_hook else {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("no_refresh_hook"),
            };
        };
        hook(vm.vm_id.to_string(), grant.clone()).await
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

    pub(crate) fn anthropic_sanitizer_config(
        &self,
        routing_snap: &Arc<gateway_store::RoutingSnapshot>,
    ) -> Arc<gateway_sanitize::anthropic::AnthropicSanitizerConfig> {
        self.anthropic_sanitizer_cache.get_or_parse(routing_snap)
    }

    #[cfg(test)]
    pub(crate) fn anthropic_sanitizer_cache(&self) -> &Arc<AnthropicSanitizerConfigCache> {
        &self.anthropic_sanitizer_cache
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

    pub fn non_resumable_tool_continuations(
        &self,
    ) -> &Arc<crate::unified::NonResumableToolContinuationStore> {
        &self.non_resumable_tool_continuations
    }

    pub fn gemini_conversation_lineage(
        &self,
    ) -> &Arc<crate::unified::GeminiConversationLineageStore> {
        &self.gemini_conversation_lineage
    }

    pub fn gemini_system_prefix_affinity(
        &self,
    ) -> &Arc<crate::unified::GeminiSystemPrefixAffinityStore> {
        &self.gemini_system_prefix_affinity
    }

    pub fn session_home_paths(&self) -> &Arc<crate::unified::SessionHomePathStore> {
        &self.session_home_paths
    }

    pub fn session_brands(&self) -> &Arc<crate::unified::SessionBrandStore> {
        &self.session_brands
    }

    pub(crate) fn session_context_usage(
        &self,
    ) -> &Arc<crate::context_limit::SessionContextUsageStore> {
        &self.session_context_usage
    }

    pub fn context_calibration(&self) -> &Arc<crate::context_limit::ContextCalibrationStore> {
        &self.context_calibration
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

    /// The answer for a Gemini model the administrator switched off, to be given before any Google
    /// account is picked. The panel's own model tests pass: they decide whether an account can be
    /// scheduled at all.
    pub fn gemini_model_disabled_error(
        &self,
        model: &str,
    ) -> Option<gateway_ir::CanonicalStreamError> {
        let disabled = self.gemini_model_disabled.get()?;
        if !reaches_disabled_gemini_model(model, disabled.as_ref())
            || crate::GEMINI_MODEL_TEST.try_with(|_| ()).is_ok()
        {
            return None;
        }
        Some(gateway_ir::CanonicalStreamError {
            code: CompactString::const_new("model_disabled"),
            message: format!("Model '{model}' has been disabled by the administrator"),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        })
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
                "slot_busy"
                    | "runtime_queue_full"
                    | "runtime_queue_timeout"
                    | "acp_tool_conflict_worker_cap"
                    | "acp_worker_capacity_exhausted"
                    | "acp_mcp_bridge_not_ready"
                    | "queue_full"
                    | "input_busy"
            )
        })
}

/// Builds the `429 pool_overloaded` (`reason: "session_home_slot_busy"`) HTTP payload.
pub(crate) fn build_session_home_slot_busy_payload(
    attempt_count: u32,
) -> (StatusCode, HeaderMap, Bytes) {
    let status = StatusCode::TOO_MANY_REQUESTS;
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
                "message": crate::unified::CLIENT_POOL_BUSY_MESSAGE,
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
        && obs.captures_session_snapshots()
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
                inbound_body_json: if session_key.is_some_and(|s| s.starts_with("audio-probe-")) {
                    crate::debug_log::redact_pdf_payloads(
                        &crate::codex_degraded::redact_probe_audio(body),
                    )
                } else {
                    crate::debug_log::redact_pdf_payloads(body)
                },
                created_at: row.created_at.clone(),
            });
        }
    }
}

pub(crate) fn extract_rejected_betas_from_error_body(
    body_text: &str,
    spec: &ClaudeCodeSpec,
) -> Vec<String> {
    let Some(body_text) = gateway_risk::beta_rejection_text(body_text) else {
        return Vec::new();
    };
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

/// Stripes of the per-slot Codex quota order lock.
const CODEX_QUOTA_ORDER_STRIPES: usize = 64;
static CODEX_QUOTA_ORDER: [parking_lot::Mutex<()>; CODEX_QUOTA_ORDER_STRIPES] =
    [const { parking_lot::const_mutex(()) }; CODEX_QUOTA_ORDER_STRIPES];

/// The slot's Codex quota order lock. A passive reading is applied to the scheduler node and
/// handed to the write-behind queue under it, so the node and the queue (and through it PG)
/// order two readings of the same millisecond the same way (#4680 review P1-2). Neither step
/// blocks: the node update is in memory and the queue send is `try_send`.
fn codex_quota_order_lock(vm_id: &str) -> &'static parking_lot::Mutex<()> {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(vm_id.trim());
    &CODEX_QUOTA_ORDER[(hash % CODEX_QUOTA_ORDER_STRIPES as u64) as usize]
}

/// Per field, the node's passive frame counter value of a frame applied after the counter read
/// `before` (under the order lock: the frame just applied), `0` for a field it did not install.
fn frame_gens(engine: &SchedulerEngine, node_key: &str, before: u64) -> [u64; 5] {
    engine
        .codex_quota_origins(node_key)
        .1
        .map(|origin| match origin {
            scheduler_proto::codex_quota::QuotaOrigin::Local(generation) if generation > before => {
                generation
            }
            _ => 0,
        })
}

#[cfg(test)]
mod keep_session_home_tests {
    use super::*;
    use scheduler_proto::{
        AffinityExplain, AffinityNote, DecisionExplain, PoolId, Provider, ResolvedPromptPolicy,
        SelectedNodeInfo,
    };

    fn make_stub_acquire_response(
        why: Option<AffinityWhy>,
        notes: Vec<AffinityNote>,
    ) -> AcquireResponse {
        AcquireResponse {
            lease_id: CompactString::const_new("lease-stub"),
            lease_ttl_ms: 120_000,
            selected_node: SelectedNodeInfo {
                gemini_binding: None,
                codex_grant: Default::default(),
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
        assert!(base.signature_repair);
        assert_eq!(base.home_slot_busy_retry_ms, 2_000);
        assert_eq!(base.home_slot_busy_max_wait_ms, 0);

        let resolved = base.resolve_with_routing(&serde_json::json!({
            "failover": {
                "keep_session_home": true,
                "signature_repair": false,
                "home_slot_busy_retry_ms": 250,
                "home_slot_busy_max_wait_ms": 4500
            }
        }));
        assert!(resolved.keep_session_home);
        assert!(!resolved.signature_repair);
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
        assert_eq!(status.as_u16(), 429);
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
}
