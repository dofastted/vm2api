//! Lifecycle RAII guards, lease heartbeats, keepalive, pre-commit deadlines, and client-cancel logging.

use super::{
    Arc, AttemptDiagnostics, BillingDelta, Bytes, BytesMut, CanonicalStreamError,
    ClientStreamEncoder, ClientWireOptions, CompactString, DebugResponseCapture, Duration,
    ExtraBillingUsage, FailoverConfig, FlatStreamEvent, FlatUsage, HeaderMap, HeartbeatRequest,
    InboundEndpointKind, InflightMeta, Instant, LogSink, ModelFamily, ParsedInbound,
    PersonaHideConfig, PriceCatalog, PricingChannelContext, ProtoCacheTtl, RawAttemptTelemetry,
    RequestAttemptRow, ResolvedRequestLog, SchedulerEngine, SidebandObservabilitySink,
    SseStreamProcessor, TargetChannel, UnifiedPricingInput, UnifiedRequestContext, UsageLogRow,
    Value, api_key_kind_for_log, apply_persona_hide_to_flat_usage, build_client_stream_encoder,
    compute_model_mismatch, emit_sideband_observability_with_billing,
    extract_image_tool_model_from_inbound, extract_inbound_facts, group_id_for_log, mpsc,
    scheduler_wait_ms, session_id_for_log, should_force_sync_flush_for_request,
    sse_frame_is_substantive_progress, target_channel_auth_method, target_channel_via,
};

use super::billing_and_logging::cache_ttl_for_pricing;

/// RAII guard for unified data-plane live inflight tracking (`vm2api:live:inflight` +
/// `vm2api:live:req:{id}`), mirroring Node `RequestLogger` + legacy `failover::InflightGuard`.
/// Tracks `routing` -> `acquiring` -> `streaming` phase transitions and guarantees
/// `LogSink::clear_inflight` on completion, error, abort, or task drop.
pub(super) struct UnifiedInflightGuard {
    log_sink: Arc<dyn LogSink>,
    meta: Arc<parking_lot::Mutex<Option<InflightMeta>>>,
}

impl UnifiedInflightGuard {
    pub(super) fn start(log_sink: Arc<dyn LogSink>, meta: InflightMeta) -> Self {
        let skipped = meta.log_mode.as_deref() == Some("off");
        if !skipped {
            log_sink.mark_inflight(meta.request_id.as_str(), &meta);
        }
        Self {
            log_sink,
            meta: Arc::new(parking_lot::Mutex::new((!skipped).then_some(meta))),
        }
    }

    pub(super) fn update_phase(&mut self, mutate: impl FnOnce(&mut InflightMeta)) {
        if let Some(meta) = self.meta.lock().as_mut() {
            mutate(meta);
            self.log_sink.mark_inflight(meta.request_id.as_str(), meta);
        }
    }

    pub(super) fn clear_now(&mut self) {
        if let Some(meta) = self.meta.lock().take() {
            self.log_sink.clear_inflight(meta.request_id.as_str());
        }
    }
}

impl Drop for UnifiedInflightGuard {
    fn drop(&mut self) {
        self.clear_now();
    }
}

/// RAII background heartbeat keeping an acquired scheduler lease AND Redis `live:req:{id}` TTL
/// alive through pre-TTFB, upstream reads and downstream backpressure.
pub(crate) struct ActiveLeaseHeartbeatGuard {
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
}

/// Renews a lease which has no live inflight row until the guard is dropped.
pub(crate) fn renew_lease(
    engine: Arc<SchedulerEngine>,
    lease_id: scheduler_proto::LeaseId,
) -> ActiveLeaseHeartbeatGuard {
    ActiveLeaseHeartbeatGuard::spawn(engine, lease_id, None)
}

impl ActiveLeaseHeartbeatGuard {
    pub(super) fn spawn(
        engine: Arc<SchedulerEngine>,
        lease_id: scheduler_proto::LeaseId,
        inflight: Option<&UnifiedInflightGuard>,
    ) -> Self {
        // Serialize refresh with updates and clear. A pre-dispatch snapshot would
        // erase the outbound ID on every heartbeat or resurrect a finished row.
        let refresh = inflight.map(|guard| (Arc::clone(&guard.log_sink), Arc::clone(&guard.meta)));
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
                if let Some((sink, current)) = &refresh {
                    if let Some(meta) = current.lock().as_ref() {
                        sink.mark_inflight(meta.request_id.as_str(), meta);
                    }
                }
            }
        });
        Self {
            handle: Some(handle),
        }
    }

    pub(super) fn stop(&mut self) {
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

pub(crate) struct StreamKeepalive(pub(super) Option<tokio::time::Interval>);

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

    pub(super) async fn tick(&mut self) {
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
        mut target: KeepaliveTarget<'_>,
    ) -> Result<T, ()> {
        tokio::pin!(read);
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => return Err(()),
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

    pub(super) fn reset(&mut self) {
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

pub(super) const PRE_COMMIT_SILENT_DEADLINE_CAP_MS: u64 = 55_000;

pub(super) struct SseCollectionDeadline {
    pub(super) at: tokio::time::Instant,
    pub(super) pre_commit_ms: u64,
    pub(super) idle: Duration,
    pub(super) silent_cap_applied: bool,
    pub(super) started: bool,
}

impl SseCollectionDeadline {
    pub(super) fn progress(&mut self) {
        self.started = true;
        self.at = tokio::time::Instant::now() + self.idle;
    }

    pub(super) fn observe_sse(&mut self, frames: &[(Option<String>, String)]) {
        let accept_start = self.silent_cap_applied && !self.started;
        if frames.iter().any(|(name, data)| {
            sse_frame_is_substantive_progress(name.as_deref(), data, accept_start)
        }) {
            self.progress();
        }
    }

    pub(super) fn timeout(&self) -> CanonicalStreamError {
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

/// Total time of an image request. One 4K image alone often takes longer than the silent cap.
const IMAGE_DEADLINE_MS: u64 = 300_000;
/// Longest wait of an image request for an account. The longer total is for generating only.
pub const IMAGE_QUEUE_WAIT_MAX_MS: u64 = PRE_COMMIT_SILENT_DEADLINE_CAP_MS;

/// Image counterpart of [`effective_pre_commit_deadline_ms`]. Shorter settings stay in force.
pub fn effective_image_deadline_ms(configured_ms: u64) -> u64 {
    if configured_ms >= 60_000 {
        IMAGE_DEADLINE_MS
    } else {
        configured_ms.max(1)
    }
}

/// First-byte or idle timeout of an image call. Upstream is silent while it generates, so an
/// ordinary timeout must not end the call before its deadline. Shorter settings stay in force.
pub fn effective_image_timeout(configured: Duration) -> Duration {
    if configured >= Duration::from_secs(60) {
        configured.max(Duration::from_millis(IMAGE_DEADLINE_MS))
    } else {
        configured
    }
}

/// Head-room on top of the first-byte budget for scheduling, sanitizing and the kernel grace.
pub(super) const KEEPALIVE_PRE_COMMIT_MARGIN_MS: u64 = 10_000;

fn gemini_budget(eff_cfg: &FailoverConfig, routing_raw: &Value, tokens: u64) -> u64 {
    let (fb, _) = eff_cfg.resolve_gemini_timeouts_ms(routing_raw);
    let fb = crate::gemini_timeout_scope::adaptive_first_byte_timeout_ms(fb, tokens);
    let gap_header =
        gateway_platform::google_interactions::GoogleAiPlanConfig::from_routing_json(routing_raw)
            .effective_header_timeout_ms(routing_raw);
    fb.max(gap_header)
}

/// Pre-commit deadline for a streaming request whose ingress already keeps the client alive
/// before the first byte. The 55s silent cap does not apply (the client is not silent), and
/// Gemini/OpenAI first-byte budgets are never cut short by `total_retry_deadline_ms`.
pub fn keepalive_pre_commit_deadline_ms(
    eff_cfg: &FailoverConfig,
    routing_raw: &Value,
    is_gemini: bool,
    raw_body: &[u8],
) -> u64 {
    keepalive_pre_commit_deadline_ms_for_family(
        eff_cfg,
        routing_raw,
        if is_gemini {
            ModelFamily::Gemini
        } else {
            ModelFamily::Claude
        },
        raw_body,
    )
}

pub fn keepalive_pre_commit_deadline_ms_for_family(
    eff_cfg: &FailoverConfig,
    routing_raw: &Value,
    family: ModelFamily,
    raw_body: &[u8],
) -> u64 {
    keepalive_deadline_for_family(eff_cfg, routing_raw, family, || {
        crate::gemini_timeout_scope::estimate_input_tokens_from_raw(raw_body)
    })
}

pub(super) fn keepalive_deadline_for_family(
    eff_cfg: &FailoverConfig,
    routing_raw: &Value,
    family: ModelFamily,
    estimate: impl FnOnce() -> u64,
) -> u64 {
    let base = eff_cfg.total_retry_deadline_ms.max(1);
    match family {
        ModelFamily::Gemini => {
            let budget = gemini_budget(eff_cfg, routing_raw, estimate())
                .saturating_add(crate::gemini_timeout_scope::KERNEL_FIRST_BYTE_GRACE_MS)
                .saturating_add(KEEPALIVE_PRE_COMMIT_MARGIN_MS);
            base.max(budget)
        }
        ModelFamily::Openai => {
            let budget = eff_cfg
                .first_byte_timeout_ms
                .saturating_add(KEEPALIVE_PRE_COMMIT_MARGIN_MS);
            base.max(budget)
        }
        ModelFamily::Claude | ModelFamily::Other => base,
    }
}

/// Pre-first-byte keepalive for a streaming request (Node `createDownstreamKeepalive().armAfter`):
/// the first heartbeat waits `delay` so a short failure still answers with a real HTTP status,
/// then commits `200 text/event-stream` and repeats `frame` every `interval`.
#[derive(Clone, Debug)]
pub struct PreCommitKeepalivePlan {
    pub delay: Duration,
    pub interval: Duration,
    pub frame: Bytes,
    /// Set by ingress before sending the first heartbeat, which commits HTTP 200.
    pub committed: Arc<std::sync::atomic::AtomicBool>,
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
    plan_keepalive(
        endpoint_kind,
        headers,
        routing_raw,
        panel_diagnostics,
        || extract_inbound_facts(endpoint_kind, raw_body, headers).is_ok_and(|f| f.stream),
    )
}

fn plan_keepalive(
    endpoint_kind: &InboundEndpointKind,
    headers: &HeaderMap,
    routing_raw: &Value,
    panel_diagnostics: bool,
    streaming: impl FnOnce() -> bool,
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
    if !streaming() {
        return None;
    }
    keepalive_settings(
        endpoint_kind.log_protocol(),
        endpoint_kind.gemini_alt_sse(),
        headers,
        routing_raw,
    )
}

/// Keepalive of a streaming image request, with the same settings as text. `bridge` is the
/// endpoint of a Chat or Responses turn, `None` for the Images endpoints.
pub fn plan_image_keepalive(
    bridge: Option<&InboundEndpointKind>,
    headers: &HeaderMap,
    routing_raw: &Value,
) -> Option<PreCommitKeepalivePlan> {
    let protocol = bridge.map_or("openai.images", InboundEndpointKind::log_protocol);
    keepalive_settings(protocol, false, headers, routing_raw)
}

fn keepalive_settings(
    protocol: &str,
    gemini_alt_sse: bool,
    headers: &HeaderMap,
    routing_raw: &Value,
) -> Option<PreCommitKeepalivePlan> {
    let interval_ms = gateway_proto::stream_keepalive_ms(Some(routing_raw), Some(15_000));
    if interval_ms == 0 {
        return None;
    }
    let user_agent = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let frame = gateway_proto::pre_commit_keepalive_frame(protocol, user_agent, gemini_alt_sse)?;
    let env_delay = std::env::var("KIN_QUEUE_KEEPALIVE_DELAY").ok();
    let delay_ms =
        gateway_proto::queue_keepalive_delay_ms(Some(routing_raw), env_delay.as_deref(), None);
    Some(PreCommitKeepalivePlan {
        delay: Duration::from_millis(delay_ms),
        interval: Duration::from_millis(interval_ms),
        frame,
        committed: Arc::default(),
    })
}

/// Keep the wire facts tied to the exact headers, endpoint and bytes that produced them.
/// A failed probe is delivered by the normal pre-dispatch error path after admission.
pub struct UnifiedIngress {
    ctx: UnifiedRequestContext,
    parsed: Option<Result<Arc<ParsedInbound>, super::WireError>>,
    resolved_vendor: Option<&'static str>,
}

impl From<UnifiedRequestContext> for UnifiedIngress {
    fn from(ctx: UnifiedRequestContext) -> Self {
        Self {
            ctx,
            parsed: None,
            resolved_vendor: None,
        }
    }
}

impl UnifiedIngress {
    pub fn routing_vendor(
        &mut self,
        fleet: &dyn gateway_store::FleetSnapshotStore,
    ) -> Option<&'static str> {
        let ctx = &self.ctx;
        let parsed = self
            .parsed
            .get_or_insert_with(|| Self::parse(ctx))
            .as_ref()
            .ok()?;
        let vendor = super::request_vendor(
            &ctx.endpoint_kind,
            &parsed.facts.requested_model,
            &ctx.api_key,
            fleet,
        );
        self.resolved_vendor = Some(vendor);
        Some(vendor)
    }

    fn parse(ctx: &UnifiedRequestContext) -> Result<Arc<ParsedInbound>, super::WireError> {
        ParsedInbound::from_raw(
            ctx.endpoint_kind.clone(),
            ctx.raw_body.clone(),
            &ctx.headers,
        )
        .map(Arc::new)
    }

    pub fn keepalive(
        &mut self,
        routing: &Value,
        panel_diagnostics: bool,
    ) -> Option<PreCommitKeepalivePlan> {
        let ctx = &self.ctx;
        plan_keepalive(
            &ctx.endpoint_kind,
            &ctx.headers,
            routing,
            panel_diagnostics,
            || {
                self.parsed
                    .get_or_insert_with(|| Self::parse(ctx))
                    .as_ref()
                    .is_ok_and(|p| p.facts.stream)
            },
        )
    }

    pub fn raw_json(&mut self) -> Option<Arc<Value>> {
        match self.parsed.get_or_insert_with(|| Self::parse(&self.ctx)) {
            Ok(parsed) => parsed.raw_json_arc(),
            // The image bridge historically accepts valid JSON even on a failed facts probe.
            Err(_) => serde_json::from_slice(&self.ctx.raw_body)
                .ok()
                .map(Arc::new),
        }
    }

    pub fn context(&self) -> &UnifiedRequestContext {
        &self.ctx
    }

    pub fn keepalive_deadline_ms(&mut self, config: &FailoverConfig, routing: &Value) -> u64 {
        // HTTP applies the wider outer deadline until routing determines the model family.
        // OpenAI/Codex streaming turns with pre-commit keepalive must cover `first_byte_timeout_ms`
        // rather than clamping to Gemini's adaptive default or `total_retry_deadline_ms`.
        let allow_openai = match self.resolved_vendor {
            Some("openai") => true,
            Some(_) => false,
            None => {
                matches!(
                    self.ctx.endpoint_kind,
                    InboundEndpointKind::OpenAiResponsesHttp
                        | InboundEndpointKind::OpenAiResponsesWs
                        | InboundEndpointKind::OpenAiChatCompletions
                ) || self
                    .parsed
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|p| {
                        super::classify_model_family_for_request(
                            &self.ctx.endpoint_kind,
                            &p.facts.requested_model,
                            &self.ctx.api_key,
                            None,
                            routing,
                        )
                    })
                    .is_some_and(|(family, _)| family == ModelFamily::Openai)
            }
        };
        let gemini_dl = keepalive_deadline_for_family(config, routing, ModelFamily::Gemini, || {
            if !crate::gemini_timeout_scope::needs_token_estimate(self.ctx.raw_body.len()) {
                return 0;
            }
            self.raw_json()
                .as_deref()
                .map_or(0, crate::gemini_timeout_scope::estimate_input_tokens)
        });
        if allow_openai {
            gemini_dl.max(keepalive_deadline_for_family(
                config,
                routing,
                ModelFamily::Openai,
                || 0,
            ))
        } else {
            gemini_dl
        }
    }

    pub fn into_context(self) -> UnifiedRequestContext {
        self.ctx
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        UnifiedRequestContext,
        Result<Arc<ParsedInbound>, super::WireError>,
    ) {
        let parsed = self.parsed.unwrap_or_else(|| Self::parse(&self.ctx));
        (self.ctx, parsed)
    }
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

pub(super) struct ClientCancelDropState {
    pub(super) request_store: Option<Arc<dyn gateway_store::AuthStore>>,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) requested_model: String,
    pub(super) stream: bool,
    pub(super) session_key: Option<String>,
    pub(super) parsed_inbound: Option<Arc<ParsedInbound>>,
    pub(super) dispatched: bool,
    pub(super) logged_vm_id: Option<String>,
    pub(super) account_id: Option<String>,
    pub(super) logged_usage_account_id: Option<String>,
    pub(super) upstream_model: Option<String>,
    pub(super) via_str: Option<&'static str>,
    pub(super) target_channel: Option<TargetChannel>,
    pub(super) attempt_count: i32,
    pub(super) attempt_has_tools: bool,
    pub(super) outbound_session_id: Option<String>,
    pub(super) scheduler_session_id: Option<String>,
    pub(super) inbound_device_id: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) observed_usage: FlatUsage,
    pub(super) extra_billing: ExtraBillingUsage,
    pub(super) persona_hide: Option<PersonaHideConfig>,
    pub(super) cache_ttl: Option<ProtoCacheTtl>,
    pub(super) fast_mode: bool,
    pub(super) observed_service_tier: Option<String>,
}

impl ClientCancelDropState {
    pub(super) fn billing_store<'a>(
        &'a self,
        fallback: &'a Arc<dyn gateway_store::AuthStore>,
    ) -> &'a Arc<dyn gateway_store::AuthStore> {
        self.request_store.as_ref().unwrap_or(fallback)
    }

    pub(super) fn reset_attempt_observed_billing(&mut self) {
        self.observed_usage = FlatUsage::default();
        self.extra_billing = ExtraBillingUsage::default();
        self.observed_service_tier = None;
    }

    pub(super) fn observe_usage(&mut self, usage: &FlatUsage) {
        self.observed_usage.merge_from(usage);
    }

    pub(super) fn observe_service_tier(&mut self, tier: Option<&str>) {
        if let Some(st) = tier.map(str::trim).filter(|s| !s.is_empty()) {
            self.observed_service_tier = Some(st.to_owned());
        }
    }

    pub(super) fn sync_from_raw_telemetry(&mut self, telemetry: &RawAttemptTelemetry) {
        self.observed_usage = telemetry.observed_usage;
        self.extra_billing = telemetry.observed_extra_billing.clone();
        self.observed_service_tier = telemetry.observed_service_tier.clone();
    }

    /// Marks the request as already committed to a final usage/billing write so a
    /// drop during post-enqueue async flush awaits cannot emit a duplicate 499 row.
    pub(super) fn mark_finalized(&mut self) {
        self.dispatched = false;
    }
}

pub(super) struct ClientCancelBillingDeps {
    pub(super) auth_store: Arc<dyn gateway_store::AuthStore>,
    pub(super) price_catalog: Arc<PriceCatalog>,
    pub(super) inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

pub(super) struct ClientCancelDropGuard {
    pub(super) armed: bool,
    pub(super) engine: Arc<SchedulerEngine>,
    pub(super) log_sink: Arc<dyn LogSink>,
    pub(super) observability: Option<Arc<dyn SidebandObservabilitySink>>,
    pub(super) billing_deps: Option<ClientCancelBillingDeps>,
    pub(super) ctx: UnifiedRequestContext,
    pub(super) started_at: Instant,
    pub(super) state: ClientCancelDropState,
}

impl ClientCancelDropGuard {
    pub(super) fn new(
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
            billing_deps: None,
            ctx: ctx.clone(),
            started_at,
            state: ClientCancelDropState {
                request_store: None,
                log_cfg: ResolvedRequestLog::default(),
                requested_model: String::new(),
                stream: false,
                session_key: None,
                parsed_inbound: None,
                dispatched: false,
                logged_vm_id: None,
                account_id: None,
                logged_usage_account_id: None,
                upstream_model: None,
                via_str: None,
                target_channel: None,
                attempt_count: 0,
                attempt_has_tools: false,
                outbound_session_id: None,
                scheduler_session_id: None,
                inbound_device_id: None,
                reasoning_effort: None,
                observed_usage: FlatUsage::default(),
                extra_billing: ExtraBillingUsage::default(),
                persona_hide: None,
                cache_ttl: None,
                fast_mode: false,
                observed_service_tier: None,
            },
        }
    }

    pub(super) fn with_billing(
        mut self,
        auth_store: Arc<dyn gateway_store::AuthStore>,
        price_catalog: Arc<PriceCatalog>,
        inflight_token: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        self.billing_deps = Some(ClientCancelBillingDeps {
            auth_store,
            price_catalog,
            inflight_token,
        });
        self
    }

    pub(super) fn state_mut(&mut self) -> &mut ClientCancelDropState {
        &mut self.state
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClientCancelDropGuard {
    fn drop(&mut self) {
        if !self.armed || !self.state.dispatched {
            return;
        }
        let inbound_json = self
            .state
            .parsed_inbound
            .as_deref()
            .and_then(ParsedInbound::raw_json);
        let req_service_tier = inbound_json.and_then(|v| {
            v.get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let eff_tier = self
            .state
            .observed_service_tier
            .as_deref()
            .or(req_service_tier.as_deref());
        let billing = match (&self.billing_deps, self.state.target_channel) {
            (Some(deps), Some(target_channel)) => Some(CancelledUsageBilling {
                auth_store: self.state.billing_store(&deps.auth_store),
                price_catalog: &deps.price_catalog,
                inbound_json,
                target_channel,
                observed_usage: Some(&self.state.observed_usage),
                extra_billing: Some(&self.state.extra_billing),
                persona_hide: self.state.persona_hide.as_ref(),
                cache_ttl: self.state.cache_ttl,
                fast_mode: self.state.fast_mode,
                service_tier: eff_tier,
                upstream_service_tier: self.state.observed_service_tier.as_deref(),
            }),
            _ => None,
        };
        if let Some((delta, staged)) = enqueue_client_cancelled_usage_log(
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
            billing,
        ) {
            if let Some(deps) = &self.billing_deps
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                let auth_store = Arc::clone(self.state.billing_store(&deps.auth_store));
                let inflight_token = deps.inflight_token.clone();
                handle.spawn(async move {
                    let _inflight = inflight_token;
                    let _ = auth_store
                        .record_billing_delta_with_stage(delta, staged)
                        .await;
                });
            }
        }
    }
}

pub(super) struct CommittedCancelAttempt<'a> {
    pub(super) attempt_no: i32,
    pub(super) started_ms: u64,
    pub(super) diagnostics: &'a AttemptDiagnostics,
    pub(super) queue_wait_ms: Option<i64>,
    pub(super) scheduling_ms: Option<i64>,
}

pub(super) struct CancelledUsageBilling<'a> {
    pub(super) auth_store: &'a Arc<dyn gateway_store::AuthStore>,
    pub(super) price_catalog: &'a Arc<PriceCatalog>,
    pub(super) inbound_json: Option<&'a Value>,
    pub(super) target_channel: TargetChannel,
    pub(super) observed_usage: Option<&'a FlatUsage>,
    pub(super) extra_billing: Option<&'a ExtraBillingUsage>,
    pub(super) persona_hide: Option<&'a PersonaHideConfig>,
    pub(super) cache_ttl: Option<ProtoCacheTtl>,
    pub(super) fast_mode: bool,
    pub(super) service_tier: Option<&'a str>,
    pub(super) upstream_service_tier: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_client_cancelled_usage_log(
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
    billing: Option<CancelledUsageBilling<'_>>,
) -> Option<(BillingDelta, bool)> {
    let now_ms = engine.map(SchedulerEngine::now_ms).unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    });
    let up_model_str = upstream_model.unwrap_or_default();

    // (input, output, cache_read, cache_total, cost, extra, image_model, service_tier)
    type BilledSnapshot = (
        u64,
        u64,
        u64,
        u64,
        crate::pricing::UnifiedCostBreakdown,
        ExtraBillingUsage,
        Option<String>,
        Option<String>,
    );
    let mut billed_snapshot: Option<BilledSnapshot> = None;
    let mut cache_metadata = None;
    let mut billing_pending: Option<(BillingDelta, bool)> = None;

    if let Some(b) = billing {
        let mut usage = b.observed_usage.copied().unwrap_or_default();
        if let Some(hide_cfg) = b.persona_hide {
            apply_persona_hide_to_flat_usage(&mut usage, hide_cfg);
        }
        let extra = b.extra_billing.cloned().unwrap_or_default();
        let in_tok = usage.input_tokens.unwrap_or(0);
        let out_tok = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_5m = usage.cache_creation_5m_tokens.unwrap_or(0);
        let cache_1h = usage.cache_creation_1h_tokens.unwrap_or(0);
        let cache_total = usage
            .cache_creation_input_tokens
            .unwrap_or(cache_5m + cache_1h);
        let has_observed_usage =
            in_tok > 0 || out_tok > 0 || cache_read > 0 || cache_total > 0 || extra.has_billable();

        if has_observed_usage {
            let resolved_image_model = extra.image.as_ref().and_then(|img| {
                img.model
                    .clone()
                    .or_else(|| extract_image_tool_model_from_inbound(b.inbound_json))
            });
            let pricing_image = extra.image.as_ref().map(|img| {
                let mut cloned = img.clone();
                if cloned.model.is_none() {
                    cloned.model = resolved_image_model.clone();
                }
                cloned
            });
            let channel_via = target_channel_via(b.target_channel);
            let effective_service_tier =
                super::billing_and_logging::resolve_effective_billing_service_tier(
                    b.target_channel,
                    requested_model,
                    up_model_str,
                    b.service_tier,
                );
            let pricing_in = UnifiedPricingInput {
                input_tokens: in_tok,
                output_tokens: out_tok,
                cache_read_tokens: cache_read,
                cache_creation_tokens: cache_total,
                cache_creation_5m_tokens: cache_5m,
                cache_creation_1h_tokens: cache_1h,
                cache_ttl: cache_ttl_for_pricing(b.cache_ttl, cache_5m, cache_1h),
                web_search_requests: extra.web_search_requests,
                speed: b.fast_mode.then(|| "fast".to_owned()),
                service_tier: effective_service_tier.map(str::to_owned),
                advisor_usage: extra.advisor_usage.clone(),
                image: pricing_image,
                channel: PricingChannelContext {
                    via: Some(channel_via.to_owned()),
                    auth_method: target_channel_auth_method(b.target_channel).map(str::to_owned),
                },
                openai_write: usage.openai_write,
            };
            cache_metadata = super::billing_and_logging::with_openai_cache(None, &usage);
            let mut cost = b.price_catalog.calculate_cost(
                up_model_str,
                &pricing_in,
                ctx.api_key.rate_multiplier,
                now_ms as i64,
            );
            if !cost.known && !requested_model.is_empty() && requested_model != up_model_str {
                let fallback_cost = b.price_catalog.calculate_cost(
                    requested_model,
                    &pricing_in,
                    ctx.api_key.rate_multiplier,
                    now_ms as i64,
                );
                if fallback_cost.known {
                    cost = fallback_cost;
                }
            }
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
            let staged = b.auth_store.stage_billing_overlay(&delta);
            billing_pending = Some((delta, staged));
            let upstream_service_tier_opt = b
                .upstream_service_tier
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            billed_snapshot = Some((
                in_tok,
                out_tok,
                cache_read,
                cache_total,
                cost,
                extra,
                resolved_image_model,
                upstream_service_tier_opt,
            ));
        }
    }

    let is_billed = billing_pending.is_some() || billed_snapshot.is_some();
    let is_image_billed =
        billed_snapshot
            .as_ref()
            .is_some_and(|(_, _, _, _, cost, extra, _, _)| {
                (cost.known && cost.image_cost.unwrap_or(0.0) > 0.0)
                    || extra
                        .image
                        .as_ref()
                        .is_some_and(|img| img.input_tokens > 0 || img.output_tokens > 0)
            });

    if log_cfg.is_off() {
        if let Some(obs) = observability {
            let mut minimal_row = UsageLogRow {
                created_at: crate::error::format_utc_rfc3339_ms(now_ms),
                status: Some(499),
                duration_ms: Some(started_at.elapsed().as_millis() as i64),
                first_token_ms,
                vm_owner_user_id: engine.and_then(|e| e.resolve_vm_owner_user_id(logged_vm_id)),
                vm_id: logged_vm_id.map(str::to_owned),
                account_id: account_id.map(str::to_owned),
                final_account_id: account_id.map(str::to_owned),
                usage_account_id: logged_usage_account_id.map(str::to_owned),
                via: via_str.map(str::to_owned),
                error_code: Some("client_cancelled".to_owned()),
                ..UsageLogRow::default()
            };
            if let Some((in_tok, out_tok, cache_read, cache_total, ref cost, _, _, _)) =
                billed_snapshot
            {
                minimal_row.input_tokens = in_tok as i64;
                minimal_row.output_tokens = out_tok as i64;
                minimal_row.cache_read_tokens = cache_read as i64;
                minimal_row.cache_creation_tokens = Some(cache_total as i64);
                minimal_row.image_cost = cost.known.then_some(cost.image_cost).flatten();
                minimal_row.total_cost = cost.known.then_some(cost.total_cost);
                minimal_row.actual_cost = cost.known.then_some(cost.actual_cost);
            }
            if let Some(delta) =
                gateway_store::CredentialLifecycleDelta::from_usage_log_with_billing(
                    &minimal_row,
                    Some(is_billed),
                    is_image_billed,
                )
            {
                obs.record_lifecycle_delta(delta);
            }
        }
        return billing_pending;
    }

    let user_agent = ctx
        .headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let model_mismatch = compute_model_mismatch(requested_model, up_model_str);
    let upstream_model_opt = (!up_model_str.is_empty()).then(|| up_model_str.to_owned());
    let mut row = UsageLogRow {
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
        usage_account_id: logged_usage_account_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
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
    if let Some((
        in_tok,
        out_tok,
        cache_read,
        cache_total,
        cost,
        extra,
        resolved_image_model,
        upstream_service_tier_opt,
    )) = billed_snapshot
    {
        row.input_tokens = in_tok as i64;
        row.output_tokens = out_tok as i64;
        row.intercept = cache_metadata;
        row.cache_read_tokens = cache_read as i64;
        row.cache_creation_tokens = Some(cache_total as i64);
        row.cache_creation_5m_tokens = cost.cache_creation_5m_tokens as i64;
        row.cache_creation_1h_tokens = cost.cache_creation_1h_tokens as i64;
        row.web_search_requests = cost.web_search_requests as i32;
        row.input_cost = cost.known.then_some(cost.input_cost);
        row.output_cost = cost.known.then_some(cost.output_cost);
        row.cache_read_cost = cost.known.then_some(cost.cache_read_cost);
        row.cache_creation_cost = cost.known.then_some(cost.cache_creation_cost);
        row.web_search_cost = cost.known.then_some(cost.web_search_cost);
        row.image_model = resolved_image_model;
        row.image_input_tokens = extra
            .image
            .as_ref()
            .map(|img| img.input_tokens as i64)
            .unwrap_or(0);
        row.image_output_tokens = extra
            .image
            .as_ref()
            .map(|img| img.output_tokens as i64)
            .unwrap_or(0);
        row.image_cost = cost.known.then_some(cost.image_cost).flatten();
        row.image_usage = extra.image_usage_json;
        row.advisor_cost = cost.known.then_some(cost.advisor_cost).flatten();
        row.advisor_usage = extra.advisor_usage_json;
        row.total_cost = cost.known.then_some(cost.total_cost);
        row.actual_cost = cost.known.then_some(cost.actual_cost);
        row.pricing_model = Some(cost.db_pricing_model().to_owned());
        row.price_source = cost.known.then_some(cost.price_source).flatten();
        row.price_version = cost.known.then_some(cost.price_version).flatten();
        row.rate_multiplier = Some(cost.effective_rate_multiplier);
        row.service_tier = cost.service_tier;
        row.upstream_service_tier = upstream_service_tier_opt;
        row.speed = Some(cost.speed);
        row.long_context = Some(i32::from(cost.long_context));
    }
    if let Some(obs) = observability {
        emit_sideband_observability_with_billing(
            obs,
            &row,
            now_ms,
            None,
            Some(is_billed),
            is_image_billed,
        );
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
            wait_ms: scheduler_wait_ms(committed.queue_wait_ms, committed.scheduling_ms),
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
    billing_pending
}
