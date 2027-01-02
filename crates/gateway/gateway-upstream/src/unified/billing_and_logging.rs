//! Usage/billing recording, terminal/gate/stop-loss logging, health-probe short-circuiting, and refusal accounting.

use super::{
    AdvisorIterationUsage, Arc, AttemptDiagnostics, BillingDelta, CONTENT_TYPE,
    CancelledUsageBilling, CanonicalStreamError, CodexOverload, CompactString,
    DebugOutboundCapture, DebugRecordInput, DebugResponseCapture, Duration, FailoverRunner,
    FlatStreamEvent, FlatUsage, GEMINI_429_REFUSAL_REASON, GEMINI_429_SESSION_REASON,
    GatewayStreamResponse, Gemini429StopLossLogCtx, HEALTH_VIA_CACHE, HeaderMap, HeaderValue,
    HealthProbeConfig, ImageUsageInput, Instant, LastAttemptLogSnapshot, PROBE_BLOCK_VIA,
    ParsedInbound, PendingAttemptFailure, PersonaHideConfig, PersonaResponseMaskConfig, PoolId,
    PriceCatalog, PricingChannelContext, ProtoCacheTtl, RawAttemptTelemetry,
    RenderedClientResponse, RequestAttemptRow, ResolvedRequestLog, RiskPrincipal, StatusCode,
    TargetChannel, UnifiedExecutionOutcome, UnifiedPricingInput, UnifiedRequestContext,
    UpstreamRefusalRememberInput, UsageLogRow, Value, WireProtocol,
    advisor_usage_from_iterations_json, api_key_kind_for_log, build_health_probe_target,
    build_request_debug_row, codex_overload, compute_model_mismatch, decide_health_probe_intercept,
    decide_probe_block_with_cfg, emit_sideband_observability, enqueue_client_cancelled_usage_log,
    extract_upstream_error_type, flat_stop_reason_to_log, group_id_for_log, inbound_body_has_tools,
    insert_gemini_429_flavour_details, is_gemini_resource_exhausted_429,
    is_session_block_refusal_message, mpsc, reasoning_effort_of_inbound,
    render_health_probe_http_response, render_health_probe_ws_frames, resolve_request_log,
    scheduler_wait_ms, session_id_for_log, should_force_sync_flush_for_request,
    summarize_schedule_error, with_no_retry_header, write_error_as,
};

#[derive(Clone, Debug)]
pub(super) enum BoundedRefusalRecordOutcome {
    /// Risk persistence completed before the pre-commit deadline and recorded a ban.
    Recorded(gateway_store::BanRecord),
    /// Risk persistence completed before the pre-commit deadline and definitively did not block.
    NotBlocked,
    /// Risk persistence timed out, skipped waiting due to deadline, or errored; the background
    /// write may still persist a session/device ban.
    Unknown,
}

impl BoundedRefusalRecordOutcome {
    pub(super) fn ban(&self) -> Option<&gateway_store::BanRecord> {
        match self {
            Self::Recorded(ban) => Some(ban),
            Self::NotBlocked | Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct ExtraBillingUsage {
    pub(super) web_search_requests: u32,
    pub(super) advisor_usage: Vec<AdvisorIterationUsage>,
    pub(super) advisor_usage_json: Option<String>,
    pub(super) image: Option<ImageUsageInput>,
    pub(super) image_usage_json: Option<String>,
    pub(super) stop_details_category: Option<String>,
}

/// Enrich the `usage_logs.intercept` JSON string with upstream `stop_details.category`
/// (e.g. `frontier_llm`, `cyber`, `bio`, `reasoning_extraction`) when present so monitoring
/// can separate benign probabilistic `frontier_llm` refusals from true policy refusals.
pub(super) fn enrich_intercept_stop_category(
    intercept: Option<String>,
    stop_category: Option<&str>,
) -> Option<String> {
    let cat = stop_category.map(str::trim).filter(|s| !s.is_empty());
    let Some(cat) = cat else {
        return intercept;
    };
    match intercept {
        Some(raw) if !raw.trim().is_empty() => {
            if let Ok(mut val) = serde_json::from_str::<Value>(&raw)
                && let Some(obj) = val.as_object_mut()
            {
                obj.insert("stop_category".to_owned(), Value::String(cat.to_owned()));
                return serde_json::to_string(&val).ok().or(Some(raw));
            }
            Some(raw)
        }
        _ => Some(serde_json::json!({ "stop_category": cat }).to_string()),
    }
}

pub(super) fn with_openai_cache(intercept: Option<String>, usage: &FlatUsage) -> Option<String> {
    let Some(w) = usage.openai_write else {
        return intercept;
    };
    let mut obj = match intercept.as_deref() {
        None => serde_json::Map::new(),
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(o)) => o,
            _ => return intercept,
        },
    };
    let total = usage.cache_creation_input_tokens.unwrap_or(0);
    usage.write_openai_cache(&mut obj);
    let (_, _, unsplit) = w.split(total);
    if unsplit > 0 {
        obj.insert("cache_write_unsplit_tokens".into(), unsplit.into());
    }
    Some(Value::Object(obj).to_string())
}

impl ExtraBillingUsage {
    pub(super) fn has_billable(&self) -> bool {
        self.web_search_requests > 0 || !self.advisor_usage.is_empty() || self.image.is_some()
    }

    pub(super) fn maybe_merge_raw_str(&mut self, data: &str) {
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

    pub(super) fn merge_from_json(&mut self, val: &Value) {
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
        let ig = val
            .get("tool_usage")
            .and_then(|t| t.get("image_gen"))
            .or_else(|| {
                val.get("response")
                    .and_then(|r| r.get("tool_usage"))
                    .and_then(|t| t.get("image_gen"))
            });
        if let Some(ig) = ig {
            let ig_model = ig
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let image = ImageUsageInput::from_usage_json(ig, ig_model, false);
            let verified = image.checked_inputs().is_some();
            self.image_usage_json = if !verified || ImageUsageInput::cache_count_omitted(ig) {
                let mut evidence = ig.as_object().cloned().unwrap_or_default();
                evidence.insert("image_usage_incomplete".into(), Value::Bool(true));
                Some(Value::Object(evidence).to_string())
            } else {
                serde_json::to_string(ig).ok()
            };
            if verified {
                self.image = Some(image);
            } else {
                // A missing tool split must not erase independently measured base-model
                // charges. Preserve the evidence and only price verified image output.
                self.image = None;
                if let Some(out) = ig
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0)
                    && ig.get("output_tokens_details").is_none_or(|d| {
                        d["image_tokens"].as_u64() == Some(out)
                            && d.get("text_tokens").is_none_or(|v| v.as_u64() == Some(0))
                    })
                {
                    self.image = Some(ImageUsageInput {
                        model: image.model,
                        output_tokens: out,
                        text_input_tokens: Some(0),
                        image_input_tokens: Some(0),
                        cached_input_tokens: Some(0),
                        ..Default::default()
                    });
                }
            }
        }
    }
}

pub(super) fn extract_image_tool_model_from_inbound(
    inbound_json: Option<&Value>,
) -> Option<String> {
    let tools = inbound_json?.get("tools")?.as_array()?;
    for tool in tools {
        let ty = tool.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "image_generation" || ty == "image_gen" {
            if let Some(model) = tool
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(model.to_owned());
            }
        }
    }
    None
}

pub(super) fn target_channel_via(ch: TargetChannel) -> &'static str {
    match ch {
        TargetChannel::CcNativeCrag => "crag-uds",
        TargetChannel::CcNativeShm => "shm",
        TargetChannel::CodexOAuth => "codex-uds",
        TargetChannel::Siwc => "siwc",
        TargetChannel::GeminiCrag => "craggemini",
        TargetChannel::GoogleAiPlan => "google-ai-plan",
        TargetChannel::ApiDirect(_) => "api-direct",
    }
}

pub(super) fn target_channel_auth_method(ch: TargetChannel) -> Option<&'static str> {
    match ch {
        TargetChannel::GeminiCrag
        | TargetChannel::GoogleAiPlan
        | TargetChannel::CodexOAuth
        | TargetChannel::Siwc
        | TargetChannel::CcNativeCrag
        | TargetChannel::CcNativeShm => Some("oauth"),
        TargetChannel::ApiDirect(_) => Some("apikey"),
    }
}

pub(super) fn canonical_logged_vm_id(ch: TargetChannel, slot_id: &str) -> String {
    if matches!(ch, TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan) {
        gateway_store::canonical_gemini_vm_id(slot_id)
    } else {
        slot_id.trim().to_owned()
    }
}

pub(super) fn canonical_logged_usage_account_id(
    ch: TargetChannel,
    slot_id: &str,
    account_id: &str,
) -> String {
    if matches!(ch, TargetChannel::GeminiCrag | TargetChannel::GoogleAiPlan) {
        gateway_store::canonical_gemini_usage_account_id(slot_id, account_id)
    } else if matches!(ch, TargetChannel::CodexOAuth | TargetChannel::Siwc) {
        gateway_store::canonical_openai_usage_account_id(slot_id, account_id)
    } else {
        account_id.trim().to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ServiceTierTrace {
    pub(super) policy: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) outbound: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) fallback_reason: Option<String>,
}

pub(super) fn extract_client_requested_service_tier(
    req_model: &str,
    inbound_service_tier: Option<&str>,
) -> Option<String> {
    if let Some(raw) = inbound_service_tier
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(raw.to_ascii_lowercase());
    }
    if gateway_platform::codex_oauth::resolve_codex_fast_alias(req_model)
        .1
        .is_some()
    {
        return Some("fast_alias".to_owned());
    }
    None
}

pub(super) fn build_service_tier_trace(
    policy: gateway_ir::PoolServiceTierPolicy,
    req_model: &str,
    inbound_service_tier: Option<&str>,
    outbound_service_tier: Option<&str>,
    fallback_reason: Option<&str>,
) -> Option<ServiceTierTrace> {
    let client = extract_client_requested_service_tier(req_model, inbound_service_tier);
    let fallback_reason = fallback_reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if policy == gateway_ir::PoolServiceTierPolicy::FollowClient
        && client.is_none()
        && fallback_reason.is_none()
    {
        return None;
    }
    let outbound = outbound_service_tier
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| Some("standard".to_owned()));
    Some(ServiceTierTrace {
        policy: policy.as_str(),
        client,
        outbound,
        fallback_reason,
    })
}

pub(super) fn merge_service_tier_trace_into_error_details(
    existing: Option<String>,
    trace: Option<&ServiceTierTrace>,
) -> Option<String> {
    let Some(trace) = trace else {
        return existing;
    };
    let Ok(val) = serde_json::to_value(trace) else {
        return existing;
    };
    let mut obj = existing
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    obj.insert("service_tier_trace".to_owned(), val);
    serde_json::to_string(&Value::Object(obj)).ok()
}

pub(super) fn resolve_effective_billing_service_tier<'a>(
    target_channel: TargetChannel,
    req_model: &str,
    up_model: &str,
    policy: gateway_ir::PoolServiceTierPolicy,
    outbound_service_tier: Option<&'a str>,
    observed_service_tier: Option<&'a str>,
    fallback_req_service_tier: Option<&'a str>,
) -> Option<&'a str> {
    if policy == gateway_ir::PoolServiceTierPolicy::ForceStandard {
        return Some("default");
    }
    let outbound_norm = outbound_service_tier
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let observed_norm = observed_service_tier
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if policy == gateway_ir::PoolServiceTierPolicy::ForceFast {
        return observed_norm.or(outbound_norm).or(Some("default"));
    }
    if matches!(
        target_channel,
        TargetChannel::CodexOAuth | TargetChannel::Siwc
    ) && outbound_norm.is_some_and(|tier| {
        tier.eq_ignore_ascii_case("priority") || tier.eq_ignore_ascii_case("fast")
    }) && (gateway_platform::codex_oauth::resolve_codex_fast_alias(req_model)
        .1
        .is_some()
        || gateway_platform::codex_oauth::resolve_codex_fast_alias(up_model)
            .1
            .is_some())
    {
        return Some("priority");
    }
    observed_norm.or(outbound_norm).or_else(|| {
        fallback_req_service_tier
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

pub(super) fn resolve_effective_billing_fast_mode(
    policy: gateway_ir::PoolServiceTierPolicy,
    fast_mode: bool,
    effective_service_tier: Option<&str>,
) -> bool {
    match policy {
        gateway_ir::PoolServiceTierPolicy::FollowClient => fast_mode,
        gateway_ir::PoolServiceTierPolicy::ForceStandard => false,
        gateway_ir::PoolServiceTierPolicy::ForceFast => {
            fast_mode
                && effective_service_tier.is_some_and(|st| {
                    let lower = st.trim().to_ascii_lowercase();
                    lower == "priority" || lower == "fast"
                })
        }
    }
}

/// Resolve the cache TTL used by pricing from the final outbound request.
///
/// Anthropic's unsplit `cache_creation_input_tokens` does not identify its write
/// TTL. The dispatch path records the TTL from the final outbound payload or
/// envelope. When upstream already split the usage, its two token fields are the
/// source of truth and this fallback must stay unused.
pub(super) fn cache_ttl_for_pricing(
    effective_outbound_ttl: Option<ProtoCacheTtl>,
    cache_5m: u64,
    cache_1h: u64,
) -> Option<ProtoCacheTtl> {
    if cache_5m > 0 || cache_1h > 0 {
        return None;
    }
    effective_outbound_ttl
}

pub(super) struct DispatchedAttemptMeta {
    pub(super) upstream_model: String,
    pub(super) outbound_session_id: Option<String>,
    pub(super) actual_reasoning_effort: Option<String>,
    pub(super) has_tools: bool,
    pub(super) outbound_capture: Option<DebugOutboundCapture>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) outbound_max_tokens: Option<u32>,
    pub(super) persona_hide: Option<PersonaHideConfig>,
    pub(super) persona_mask: Option<PersonaResponseMaskConfig>,
    pub(super) codex_interrupt_transport: Option<super::stream_tasks::CodexInterruptTransport>,
    pub(super) codex_kernel_account: Option<gateway_platform::codex_oauth::CodexKernelAccount>,
    pub(super) service_tier_policy: gateway_ir::PoolServiceTierPolicy,
    pub(super) outbound_service_tier: Option<String>,
    pub(super) service_tier_trace: Option<ServiceTierTrace>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct UnifiedUsageLogMeta {
    pub(super) overload: Option<CodexOverload>,
    pub(super) client_session_id: Option<String>,
    pub(super) scheduler_session_id: Option<String>,
    pub(super) outbound_session_id: Option<String>,
    pub(super) inbound_device_id: Option<String>,
    pub(super) actual_reasoning_effort: Option<String>,
    pub(super) has_tools: bool,
    pub(super) attempt_count: i32,
    pub(super) attempt_no: i32,
    pub(super) diagnostics: AttemptDiagnostics,
    pub(super) attempt_started_ms: Option<u64>,
    pub(super) queue_wait_ms: Option<i64>,
    pub(super) scheduling_ms: Option<i64>,
    pub(super) stop_reason: Option<String>,
    pub(super) first_byte_ms: Option<i64>,
    pub(super) first_token_ms: Option<i64>,
    pub(super) generation_ms: Option<i64>,
    pub(super) final_state: &'static str,
    pub(super) error_code: Option<String>,
    pub(super) error_message: Option<String>,
    pub(super) upstream_service_tier: Option<String>,
    pub(super) service_tier_policy: gateway_ir::PoolServiceTierPolicy,
    pub(super) outbound_service_tier: Option<String>,
    pub(super) service_tier_trace: Option<ServiceTierTrace>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) outbound_capture: Option<DebugOutboundCapture>,
    pub(super) response_capture: Option<DebugResponseCapture>,
    pub(super) intercept: Option<String>,
    pub(super) codex_degradation: Option<crate::codex_degraded::CodexDegradedObservation>,
}

pub(super) fn committed_stream_log_outcome(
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

fn siwc_stream_upstream_status(target_channel: TargetChannel, error_code: Option<&str>) -> u16 {
    if target_channel != TargetChannel::Siwc {
        return 200;
    }
    match error_code {
        Some("subscription_sharing_usage_limit_exceeded") => 429,
        Some("subscription_sharing_usage_unavailable") => 503,
        _ => 200,
    }
}

pub(super) fn observe_stream_events_for_log(
    events: &[FlatStreamEvent],
    started_at: Instant,
    first_token_ms: &mut Option<i64>,
    stop_reason: &mut Option<String>,
    stream_error: &mut Option<CanonicalStreamError>,
) {
    for ev in events {
        if let FlatStreamEvent::Error(err) = ev {
            *stream_error = Some(err.clone());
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
pub(super) async fn record_usage_and_billing_standalone(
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

fn is_notable_gemini_lineage_telemetry(tel: &Value) -> bool {
    let Some(obj) = tel.as_object() else {
        return false;
    };
    obj.get("retry_salt").is_some_and(|v| !v.is_null())
        || obj
            .get("trailing_tool_ids_isolated")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        || obj
            .get("continuation_source")
            .and_then(Value::as_str)
            .is_some_and(|s| s == "partial_mismatch")
        || obj
            .get("lineage_branched")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || obj
            .get("fresh_branch_cold_seed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || obj
            .get("slot_switched")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || obj
            .get("hop1_state_mismatch_error")
            .is_some_and(|v| !v.is_null())
}

fn merge_notable_gemini_lineage_telemetry(
    existing: Option<String>,
    diagnostics: &AttemptDiagnostics,
) -> Option<String> {
    let gem_tel = diagnostics
        .error_details
        .get("gemini_lineage_telemetry")
        .filter(|tel| is_notable_gemini_lineage_telemetry(tel));
    let ctx_obs = diagnostics.error_details.get("context_limit_observe");
    if gem_tel.is_none() && ctx_obs.is_none() {
        return existing;
    }
    let mut obj = existing
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(tel) = gem_tel {
        obj.insert("gemini_lineage_telemetry".to_owned(), tel.clone());
    }
    if let Some(obs) = ctx_obs {
        obj.insert("context_limit_observe".to_owned(), obs.clone());
    }
    serde_json::to_string(&Value::Object(obj)).ok()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn record_usage_and_billing_impl(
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
    let pricing_cache_ttl = cache_ttl_for_pricing(cache_ttl, cache_5m, cache_1h);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let via_str = target_channel_via(target_channel);
    let resolved_image_model = extra_billing.image.as_ref().and_then(|img| {
        img.model
            .clone()
            .or_else(|| extract_image_tool_model_from_inbound(inbound_json))
    });
    let pricing_image = extra_billing.image.as_ref().map(|img| {
        let mut cloned = img.clone();
        if cloned.model.is_none() {
            cloned.model = resolved_image_model.clone();
        }
        cloned
    });
    let effective_service_tier = resolve_effective_billing_service_tier(
        target_channel,
        req_model,
        up_model,
        meta.service_tier_policy,
        meta.outbound_service_tier.as_deref(),
        meta.upstream_service_tier.as_deref(),
        service_tier,
    );
    let effective_fast_mode = resolve_effective_billing_fast_mode(
        meta.service_tier_policy,
        fast_mode,
        effective_service_tier,
    );
    let pricing_in = UnifiedPricingInput {
        input_tokens: in_tok,
        output_tokens: out_tok,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_total,
        cache_creation_5m_tokens: cache_5m,
        cache_creation_1h_tokens: cache_1h,
        cache_ttl: pricing_cache_ttl,
        web_search_requests: extra_billing.web_search_requests,
        speed: effective_fast_mode.then(|| "fast".to_owned()),
        service_tier: effective_service_tier.map(str::to_owned),
        advisor_usage: extra_billing.advisor_usage.clone(),
        image: pricing_image,
        channel: PricingChannelContext {
            via: Some(via_str.to_owned()),
            auth_method: target_channel_auth_method(target_channel).map(str::to_owned),
        },
        openai_write: usage.openai_write,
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
        || (matches!(meta.final_state, "" | "verified")
            && meta.error_code.is_none()
            && (ctx.api_key.effective_quota_requests() > 0 || auth_store.has_request_reservation()))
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
        let upstream_status =
            siwc_stream_upstream_status(target_channel, attempt_error_code.as_deref());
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
            upstream_status: Some(i32::from(upstream_status)),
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
            wait_ms: scheduler_wait_ms(meta.queue_wait_ms, meta.scheduling_ms),
            queue_wait_ms: meta.queue_wait_ms,
            scheduling_ms: meta.scheduling_ms,
            cooldown_until: attempt_error_code.as_ref().and_then(|_| {
                let until = meta.diagnostics.cooldown_scope.as_ref()?.lookup(engine?)?;
                i64::try_from(until).ok()
            }),
            upstream_type: attempt_error_code.as_ref().map(|code| {
                meta.diagnostics
                    .upstream_type
                    .clone()
                    .unwrap_or_else(|| code.clone())
            }),
            error_details_json: attempt_error_code.as_deref().map(|code| {
                meta.diagnostics.failure_details(
                    upstream_status,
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
                upstream_status: Some(i32::from(upstream_status)),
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
                upstream_400_message: meta
                    .error_message
                    .clone()
                    .filter(|_| meta.diagnostics.refusal_details.is_some()),
                error_message: meta.error_message,
                error_details: merge_service_tier_trace_into_error_details(
                    merge_notable_gemini_lineage_telemetry(
                        meta.codex_degradation
                            .as_ref()
                            .and_then(|obs| obs.merge_into_error_details_json(None))
                            .or_else(|| {
                                meta.diagnostics
                                    .refusal_details
                                    .as_ref()
                                    .map(Value::to_string)
                            }),
                        &meta.diagnostics,
                    ),
                    meta.service_tier_trace.as_ref(),
                ),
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
                image_model: resolved_image_model,
                image_input_tokens: extra_billing
                    .image
                    .as_ref()
                    .map(|img| img.input_tokens as i64)
                    .unwrap_or(0),
                image_output_tokens: extra_billing
                    .image
                    .as_ref()
                    .map(|img| img.output_tokens as i64)
                    .unwrap_or(0),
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
                upstream_service_tier: meta
                    .upstream_service_tier
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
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
                intercept: enrich_intercept_stop_category(
                    with_openai_cache(meta.intercept, usage),
                    extra_billing.stop_details_category.as_deref(),
                ),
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
                        hop_meta: meta.codex_degradation.as_ref().map(|obs| {
                            serde_json::json!({
                                "codex_degradation": obs.signals_json(),
                            })
                        }),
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

pub(super) struct PreCommitRawSseCancelCtx<'a> {
    pub(super) inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) auth_store: &'a Arc<dyn gateway_store::AuthStore>,
    pub(super) ctx: &'a UnifiedRequestContext,
    pub(super) parsed_inbound: &'a ParsedInbound,
    pub(super) facts: &'a gateway_ir::RoutingFacts,
    pub(super) upstream_model: &'a str,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) started_at: Instant,
    pub(super) logged_vm_id: &'a str,
    pub(super) account_id: &'a str,
    pub(super) logged_usage_account_id: &'a str,
    pub(super) target_channel: TargetChannel,
    pub(super) attempt_idx: usize,
    pub(super) effective_pre_session_id: Option<&'a str>,
    pub(super) attempt_outbound_session_id: Option<&'a str>,
    pub(super) attempt_reasoning_effort: Option<String>,
    pub(super) effective_device_id: Option<&'a str>,
    pub(super) attempt_has_tools: bool,
    pub(super) attempt_persona_hide: Option<&'a PersonaHideConfig>,
    pub(super) effective_cache_ttl: Option<ProtoCacheTtl>,
    pub(super) effective_fast_mode: bool,
    pub(super) service_tier_policy: gateway_ir::PoolServiceTierPolicy,
    pub(super) outbound_service_tier: Option<&'a str>,
    pub(super) service_tier_trace: Option<&'a ServiceTierTrace>,
}

impl FailoverRunner {
    pub(super) async fn record_pre_commit_raw_sse_client_cancel(
        &self,
        cancel: PreCommitRawSseCancelCtx<'_>,
        telemetry: &mut RawAttemptTelemetry,
        diagnostics: &mut AttemptDiagnostics,
    ) {
        telemetry.finish(diagnostics);
        let pre_req_tier = cancel.parsed_inbound.raw_json_arc().and_then(|v| {
            v.get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let pre_eff_tier = telemetry.observed_service_tier.clone().or(pre_req_tier);
        if let Some((delta, staged)) = enqueue_client_cancelled_usage_log(
            Some(self.engine().as_ref()),
            self.log_sink(),
            self.observability(),
            cancel.ctx,
            &cancel.facts.requested_model,
            Some(cancel.upstream_model),
            cancel.facts.stream,
            cancel.log_cfg,
            cancel.started_at,
            Some(cancel.logged_vm_id),
            Some(cancel.account_id),
            Some(cancel.logged_usage_account_id),
            Some(target_channel_via(cancel.target_channel)),
            cancel.attempt_idx as i32,
            None,
            None,
            None,
            session_id_for_log(cancel.facts.session_key.as_deref()),
            session_id_for_log(cancel.effective_pre_session_id),
            session_id_for_log(cancel.attempt_outbound_session_id),
            cancel.attempt_reasoning_effort,
            session_id_for_log(cancel.effective_device_id),
            cancel.attempt_has_tools,
            Some(CancelledUsageBilling {
                auth_store: cancel.auth_store,
                price_catalog: self.price_catalog(),
                inbound_json: cancel.parsed_inbound.raw_json(),
                target_channel: cancel.target_channel,
                observed_usage: Some(&telemetry.observed_usage),
                extra_billing: Some(&telemetry.observed_extra_billing),
                persona_hide: cancel.attempt_persona_hide,
                cache_ttl: cancel.effective_cache_ttl,
                fast_mode: cancel.effective_fast_mode,
                service_tier: pre_eff_tier.as_deref(),
                upstream_service_tier: telemetry.observed_service_tier.as_deref(),
                service_tier_policy: cancel.service_tier_policy,
                outbound_service_tier: cancel.outbound_service_tier,
                service_tier_trace: cancel.service_tier_trace,
            }),
        ) {
            let store = Arc::clone(cancel.auth_store);
            let flush = tokio::spawn(async move {
                let _inflight = cancel.inflight_token;
                store.record_billing_delta_with_stage(delta, staged).await
            });
            if !matches!(flush.await, Ok(Ok(()))) {
                tracing::warn!(request_id = %cancel.ctx.request_id, "raw SSE cancellation billing flush failed");
            }
        }
    }

    /// Hard-rejects disallowed probe requests (e.g. `1+1=` arithmetic probes, tiny `max_tokens`
    /// single-turn probes, or optionally all standard probes) with HTTP 403 before acquiring any
    /// scheduler lease or touching an upstream account.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_block_probe(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_device_id: Option<&str>,
        hp_cfg: &HealthProbeConfig,
        official_traffic: Option<bool>,
        started_at: Instant,
    ) -> Option<UnifiedExecutionOutcome> {
        let (hp_proto, _, _, _, _) =
            build_health_probe_target(&ctx.endpoint_kind, &ctx.path, facts.stream)?;
        let raw_json = inbound.raw_json()?;
        let decision = decide_probe_block_with_cfg(
            &ctx.headers,
            raw_json,
            hp_cfg,
            hp_proto,
            official_traffic,
        )?;
        tracing::warn!(
            request_id = %ctx.request_id,
            api_key_id = %ctx.api_key.id,
            reason = decision.reason.as_str(),
            status = decision.status_code,
            model = %facts.requested_model,
            max_tokens = decision.max_tokens,
            text_preview = %decision.text_preview,
            "hard-blocked probe request before upstream dispatch"
        );
        let err = CanonicalStreamError {
            code: CompactString::const_new("probe_blocked"),
            message: decision.message.clone(),
            status: decision.status_code,
            retryable: false,
            is_context_length_exceeded: false,
        };
        let rendered =
            with_no_retry_header(write_error_as(ctx.endpoint_kind.wire_protocol(), &err));
        self.record_probe_block_usage_log(
            ctx,
            facts,
            log_cfg,
            effective_device_id,
            &decision,
            started_at,
            raw_json,
            &rendered,
        );
        Some(UnifiedExecutionOutcome::Immediate(rendered))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_probe_block_usage_log(
        &self,
        ctx: &UnifiedRequestContext,
        facts: &gateway_ir::RoutingFacts,
        log_cfg: ResolvedRequestLog,
        effective_device_id: Option<&str>,
        decision: &gateway_proto::health_probe::ProbeBlockDecision,
        started_at: Instant,
        inbound_json: &Value,
        rendered: &RenderedClientResponse,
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
            status: Some(i32::from(decision.status_code)),
            upstream_status: None,
            duration_ms: Some(started_at.elapsed().as_millis() as i64),
            api_key_kind: Some(api_key_kind.to_owned()),
            api_key_id: Some(ctx.api_key.id.to_string()),
            user_id: ctx.api_key.owner_id.as_ref().map(|s| s.to_string()),
            group_id: group_id_for_log(&ctx.api_key),
            via: Some(PROBE_BLOCK_VIA.to_owned()),
            upstream_type: None,
            final_state: Some("probe_blocked".to_owned()),
            error_code: Some(decision.reason.as_str().to_owned()),
            error_message: Some(decision.message.clone()),
            attempt_count: Some(0),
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
            let resp_cap = DebugResponseCapture::from_bytes(
                rendered.status.as_u16(),
                &rendered.headers,
                &rendered.body,
                log_cfg.max_debug_body_chars,
            );
            self.log_sink().enqueue_debug(build_request_debug_row(
                &usage_row,
                DebugRecordInput {
                    log_cfg,
                    inbound_headers: &ctx.headers,
                    inbound_body: Some(inbound_json),
                    outbound: None,
                    response: Some(resp_cap),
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
    pub(super) fn try_short_circuit_health_probe(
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
        let live = self.live_probe.get().and_then(|probe| {
            let hp = &routing_raw["health_probe"];
            if hp["intercept_unofficial"] == false
                || !["anthropic", "openai", "google"]
                    .iter()
                    .any(|&p| hp[p]["enabled"] == true)
            {
                return None;
            }
            Some(probe(
                &ctx.headers,
                raw_json,
                hp_proto,
                official_traffic,
                requested_or_hint,
            ))
        });
        let decision = match live {
            Some(Err(())) => {
                let error = CanonicalStreamError {
                    code: "no_schedulable_credential".into(),
                    message: "No available account for this health probe".into(),
                    status: 503,
                    retryable: false,
                    is_context_length_exceeded: false,
                };
                return Some(UnifiedExecutionOutcome::Immediate(write_error_as(
                    ctx.endpoint_kind.wire_protocol(),
                    &error,
                )));
            }
            Some(Ok(Some(decision))) => decision,
            _ => decide_health_probe_intercept(
                &ctx.headers,
                raw_json,
                routing_raw,
                hp_proto,
                model_hint.as_deref(),
                official_traffic,
            )?,
        };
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
                response_metadata: super::ResponseMetadata {
                    api_key_id: ctx.api_key.id.clone(),
                    ..Default::default()
                },
                cancel_token: None,
            }));
        }
        rendered_http.map(UnifiedExecutionOutcome::Immediate)
    }

    /// Usage / debug / sideband logging shared by the local short-circuits (`warmup-intercept`,
    /// `health-probe` cache): both answer before slot acquisition and bill no upstream tokens.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_short_circuit_usage_log(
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
    pub(super) fn record_schedule_rejection(
        &self,
        ctx: &UnifiedRequestContext,
        inbound: &ParsedInbound,
        facts: &gateway_ir::RoutingFacts,
        origin_pool_id: &PoolId,
        session_id: Option<&CompactString>,
        device_id: Option<&CompactString>,
        started_at: Instant,
        sched_err: &scheduler_proto::ScheduleError,
        // What the client actually receives when the gateway maps this rejection locally
        // (e.g. the large-cold quota guard 429); the original explain stays in `error_details`.
        client_error: Option<&CanonicalStreamError>,
    ) {
        let status = client_error.map_or_else(|| sched_err.http_status_code(), |c| c.status);
        let code_str = client_error.map_or_else(|| sched_err.code().as_str(), |c| c.code.as_str());
        let message = client_error.map_or_else(|| sched_err.to_string(), |c| c.message.clone());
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
            error_message: Some(message.clone()),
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
                &client_error
                    .cloned()
                    .unwrap_or_else(|| CanonicalStreamError {
                        code: CompactString::from(code_str),
                        message,
                        status,
                        retryable: status == 429 || status >= 500,
                        is_context_length_exceeded: false,
                    }),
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
    pub(super) fn record_terminal_attempt_failure(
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
            usage_account_id: (!snap.logged_usage_account_id.is_empty())
                .then_some(snap.logged_usage_account_id),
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
            intercept: snap.intercept,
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_terminal_usage_with_debug(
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
    pub(super) fn record_inbound_gate_log(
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
    pub(super) fn record_pre_dispatch_block_log(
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
        pre_dispatch_intercept: Option<&str>,
        selected: Option<(&str, &str, i32, Option<&gateway_risk::BlockLabels>)>,
        block_details: Option<&Value>,
    ) {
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
            "client_protocol_400_guard" => {
                ("client-protocol-guard", "client_protocol_400_guard", None)
            }
            "gemini_429_stop_loss" => {
                let state = if is_session_block_refusal_message(err_message) {
                    "gemini_429_stop_loss_session"
                } else {
                    "gemini_429_stop_loss"
                };
                ("gemini-429-stop-loss", state, None)
            }
            "foreign_session_rejected" => ("foreign-session", "foreign_session_rejected", None),
            "session_verification_unavailable" => {
                ("foreign-session", "session_verification_unavailable", None)
            }
            "distill_blocked" => ("distill-detect", "distill_blocked", Some("refusal")),
            "rate_limit_exceeded" => ("traffic-guard", "rate_limit_exceeded", None),
            "concurrency_limit_exceeded" => ("traffic-guard", "concurrency_limit_exceeded", None),
            "duplicate_request_blocked" => (
                "traffic-guard",
                "duplicate_request_blocked",
                Some("refusal"),
            ),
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
        let mut details_map = serde_json::Map::new();
        if let Some(obj) = block_details.and_then(Value::as_object) {
            for (k, v) in obj {
                if !v.is_null() {
                    details_map.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(sid) = gemini_ban_session_id.filter(|s| s.starts_with("gemfp_")) {
            details_map.insert("ban_session_id".to_owned(), Value::String(sid.to_owned()));
        }
        details_map
            .entry("blocked_by".to_owned())
            .or_insert_with(|| Value::String(final_state.to_owned()));
        details_map
            .entry("error_code".to_owned())
            .or_insert_with(|| Value::String(err_code.to_owned()));
        if let Some(sid) = effective_pre_session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            details_map
                .entry("session_id".to_owned())
                .or_insert_with(|| Value::String(sid.to_owned()));
        }
        if let Some(did) = effective_device_id.map(str::trim).filter(|s| !s.is_empty()) {
            details_map
                .entry("device_id".to_owned())
                .or_insert_with(|| Value::String(did.to_owned()));
        }
        let details_json_str = Value::Object(details_map).to_string();
        tracing::warn!(
            target: "gateway_upstream::risk_block",
            request_id = %ctx.request_id,
            http_status = rendered.status.as_u16(),
            error_code = %err_code,
            via = %via,
            final_state = %final_state,
            session_id = ?effective_pre_session_id,
            device_id = ?effective_device_id,
            api_key_id = %ctx.api_key.id,
            block_details = %details_json_str,
            message = %err_message,
            "request blocked by pre-dispatch risk guard"
        );
        if log_cfg.is_off() {
            return;
        }
        let now_ms = self.engine().now_ms();
        let user_agent = ctx
            .headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let reasoning_effort = reasoning_effort_of_inbound(inbound_body_json).map(str::to_owned);
        let error_details = Some(details_json_str);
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
            intercept: pre_dispatch_intercept.map(str::to_owned),
            session_id: session_id_for_log(facts.session_key.as_deref()),
            scheduler_session_id: session_id_for_log(effective_pre_session_id),
            reasoning_effort,
            inbound_device_id: session_id_for_log(effective_device_id),
            ip_address: ctx.client_ip.as_ref().map(|s| s.to_string()),
            user_agent,
            ..UsageLogRow::default()
        };
        if let Some((vm_id, account_id, hops, labels)) = selected {
            row.vm_id = Some(vm_id.to_owned());
            row.account_id = Some(account_id.to_owned());
            row.final_account_id = row.account_id.clone();
            row.attempt_count = Some(hops);
            if let Some((via, final_state)) = labels {
                row.via = via.clone().or(row.via);
                row.final_state = final_state.clone().or(row.final_state);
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
}

impl super::refusal::Upstream400Guard {
    pub(super) async fn record_upstream_refusal_bounded(
        &self,
        request_id: String,
        http_status: u16,
        error_code: Option<String>,
        err_text: String,
        deadline: Instant,
    ) -> BoundedRefusalRecordOutcome {
        let pre_dispatch = Arc::clone(&self.gate);
        let principal = self.principal.clone();
        let inflight_token = self.inflight.clone();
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
                    None,
                )
                .await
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
                Ok(Ok(Ok(Some(ban)))) => BoundedRefusalRecordOutcome::Recorded(ban),
                Ok(Ok(Ok(None))) => BoundedRefusalRecordOutcome::NotBlocked,
                Ok(Ok(Err(err))) => {
                    tracing::warn!(
                        request_id = %req_id_log,
                        status = http_status,
                        error = %err,
                        "failed recording upstream refusal to risk store; ban outcome unknown"
                    );
                    BoundedRefusalRecordOutcome::Unknown
                }
                Ok(Err(join_err)) => {
                    tracing::warn!(
                        request_id = %req_id_log,
                        status = http_status,
                        error = %join_err,
                        "upstream refusal risk task failed to join; ban outcome unknown"
                    );
                    BoundedRefusalRecordOutcome::Unknown
                }
                Err(_) => {
                    tracing::warn!(
                        request_id = %req_id_log,
                        status = http_status,
                        "timed out recording upstream refusal to risk store within pre-commit deadline; continuing in background"
                    );
                    BoundedRefusalRecordOutcome::Unknown
                }
            }
        } else {
            tracing::warn!(
                request_id = %req_id_log,
                status = http_status,
                "pre-commit deadline already reached before upstream refusal risk record; continuing in background"
            );
            BoundedRefusalRecordOutcome::Unknown
        }
    }

    pub(super) async fn remember_vm2_upstream_refusal_bounded(
        &self,
        ctx: &UnifiedRequestContext,
        http_status: u16,
        code: &str,
        message: &str,
        device_trusted: bool,
        deadline: Instant,
    ) {
        let pre_dispatch = Arc::clone(&self.gate);
        let has_engine = pre_dispatch.has_vm2_engine();
        let inbound_json = self.inbound_json.clone();
        let headers = super::flatten_headers_lowercase(&ctx.headers);
        let request_id = ctx.request_id.clone();
        let error_code = code.to_owned();
        let error_message = message.to_owned();
        let platform = self.platform;
        let principal_id = gateway_store::canonical_principal_id(&RiskPrincipal::for_api_key(
            &ctx.api_key,
            None,
            None,
            None,
        ))
        .to_string();
        let remember = async move {
            if let Err(err) = pre_dispatch
                .remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
                    inbound_json: inbound_json.as_deref().unwrap_or(&Value::Null),
                    headers: &headers,
                    request_id: request_id.as_str(),
                    http_status,
                    error_code: Some(&error_code),
                    error_message: &error_message,
                    stop_reason: None,
                    device_trusted,
                    is_auto_mode_classifier: false,
                    platform,
                    principal_id: (!principal_id.is_empty()).then_some(principal_id.as_str()),
                })
                .await
            {
                tracing::warn!(%request_id, error = %err, "failed remembering upstream refusal body");
            }
        };
        // Without vm2 the gate only enqueues a bounded in-memory backfill.
        if !has_engine {
            remember.await;
            return;
        }
        let inflight_token = self.inflight.clone();
        let mut task = tokio::spawn(async move {
            let _inflight = inflight_token;
            remember.await;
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
}

impl FailoverRunner {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_and_render_gemini_429_stop_loss(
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
            code: CompactString::const_new("gemini_429_stop_loss"),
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
                "gemini_429_stop_loss_session"
            } else {
                "gemini_429_stop_loss"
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
            if let Some(val) = log_ctx
                .diagnostics
                .error_details
                .get("gemini_lineage_telemetry")
            {
                details_map.insert("gemini_lineage_telemetry".to_owned(), val.clone());
            }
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
                usage_account_id: (!log_ctx.logged_usage_account_id.is_empty())
                    .then(|| log_ctx.logged_usage_account_id.to_owned()),
                attempt_count: Some(log_ctx.attempt_idx as i32),
                via: Some(target_channel_via(log_ctx.target_channel).to_owned()),
                upstream_type: upstream_type.clone(),
                final_state: Some(final_state.to_owned()),
                stop_reason: None,
                error_code: Some("gemini_429_stop_loss".to_owned()),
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
                wait_ms: scheduler_wait_ms(log_ctx.queue_wait_ms, log_ctx.scheduling_ms),
                queue_wait_ms: log_ctx.queue_wait_ms,
                scheduling_ms: log_ctx.scheduling_ms,
                error_code: Some("gemini_429_stop_loss".to_owned()),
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
    pub(super) async fn record_unified_usage_and_billing(
        &self,
        auth_store: &Arc<dyn gateway_store::AuthStore>,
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
            auth_store,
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

#[cfg(test)]
mod stop_category_tests {
    use super::{
        ProtoCacheTtl, cache_ttl_for_pricing, enrich_intercept_stop_category,
        target_channel_auth_method, target_channel_via,
    };
    use gateway_ir::{TargetChannel, WireProtocol};

    #[test]
    fn split_cache_pricing_ignores_fallback_ttl() {
        assert_eq!(
            cache_ttl_for_pricing(Some(ProtoCacheTtl::OneHour), 10, 0),
            None,
            "explicit upstream 5m/1h split makes the fallback TTL irrelevant"
        );
    }

    #[test]
    fn unsplit_cache_pricing_uses_filled_outbound_one_hour_ttl() {
        assert_eq!(
            cache_ttl_for_pricing(Some(ProtoCacheTtl::OneHour), 0, 0),
            Some(ProtoCacheTtl::OneHour),
            "the outbound payload was filled to 1h, even though the inbound body omitted ttl"
        );
    }

    #[test]
    fn unsplit_cache_pricing_uses_capped_outbound_five_minute_ttl() {
        assert_eq!(
            cache_ttl_for_pricing(Some(ProtoCacheTtl::FiveMin), 0, 0),
            Some(ProtoCacheTtl::FiveMin),
            "the outbound payload was capped to 5m, even though the inbound body requested 1h"
        );
    }

    #[test]
    fn unsplit_cache_pricing_uses_upstream_default_for_preserved_caller_body() {
        assert_eq!(
            cache_ttl_for_pricing(None, 0, 0),
            None,
            "preserve-caller-body leaves the breakpoint at the upstream default 5m"
        );
    }

    #[test]
    fn enriches_existing_and_missing_intercept_with_stop_category() {
        assert_eq!(
            enrich_intercept_stop_category(None, None),
            None,
            "absent stop_category keeps None"
        );
        assert_eq!(
            enrich_intercept_stop_category(Some(r#"{"by":"jev"}"#.to_owned()), None),
            Some(r#"{"by":"jev"}"#.to_owned()),
            "absent stop_category keeps existing intercept untouched"
        );
        let merged = enrich_intercept_stop_category(
            Some(r#"{"by":"jev","outcome":"pass"}"#.to_owned()),
            Some("frontier_llm"),
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(parsed["by"], "jev");
        assert_eq!(parsed["outcome"], "pass");
        assert_eq!(parsed["stop_category"], "frontier_llm");

        let fresh = enrich_intercept_stop_category(None, Some("cyber")).unwrap();
        let parsed_fresh: serde_json::Value = serde_json::from_str(&fresh).unwrap();
        assert_eq!(parsed_fresh["stop_category"], "cyber");
    }

    #[test]
    fn siwc_billing_is_distinct_while_using_the_openai_oauth_pricing_lane() {
        assert_eq!(target_channel_via(TargetChannel::Siwc), "siwc");
        assert_eq!(
            target_channel_auth_method(TargetChannel::Siwc),
            Some("oauth")
        );
        assert_eq!(target_channel_via(TargetChannel::CodexOAuth), "codex-uds");
        assert_eq!(
            target_channel_auth_method(TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)),
            Some("apikey")
        );
    }
}
