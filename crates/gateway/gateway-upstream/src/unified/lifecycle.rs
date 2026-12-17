//! Lifecycle RAII guards, lease heartbeats, keepalive, pre-commit deadlines, and client-cancel logging.

use super::{
    Arc, AttemptDiagnostics, Bytes, BytesMut, CanonicalStreamError, ClientStreamEncoder,
    ClientWireOptions, CompactString, DebugResponseCapture, Duration, FailoverConfig,
    FlatStreamEvent, HeaderMap, HeartbeatRequest, InboundEndpointKind, InflightMeta, Instant,
    LogSink, RequestAttemptRow, ResolvedRequestLog, SchedulerEngine, SidebandObservabilitySink,
    SseStreamProcessor, UnifiedRequestContext, UsageLogRow, Value, api_key_kind_for_log,
    build_client_stream_encoder, compute_model_mismatch, emit_sideband_observability,
    extract_inbound_facts, group_id_for_log, mpsc, session_id_for_log,
    sse_frame_is_substantive_progress,
};

/// RAII guard for unified data-plane live inflight tracking (`vm2api:live:inflight` +
/// `vm2api:live:req:{id}`), mirroring Node `RequestLogger` + legacy `failover::InflightGuard`.
/// Tracks `routing` -> `acquiring` -> `streaming` phase transitions and guarantees
/// `LogSink::clear_inflight` on completion, error, abort, or task drop.
pub(super) struct UnifiedInflightGuard {
    pub(super) log_sink: Arc<dyn LogSink>,
    pub(super) request_id: CompactString,
    pub(super) meta: InflightMeta,
    pub(super) cleared: bool,
}

impl UnifiedInflightGuard {
    pub(super) fn start(log_sink: Arc<dyn LogSink>, meta: InflightMeta) -> Self {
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

    pub(super) fn update_phase(&mut self, mutate: impl FnOnce(&mut InflightMeta)) {
        if self.cleared {
            return;
        }
        mutate(&mut self.meta);
        self.log_sink
            .mark_inflight(self.request_id.as_str(), &self.meta);
    }

    pub(super) fn snapshot_meta(&self) -> Option<(Arc<dyn LogSink>, CompactString, InflightMeta)> {
        (!self.cleared).then(|| {
            (
                Arc::clone(&self.log_sink),
                self.request_id.clone(),
                self.meta.clone(),
            )
        })
    }

    pub(super) fn clear_now(&mut self) {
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
pub(super) struct ActiveLeaseHeartbeatGuard {
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveLeaseHeartbeatGuard {
    pub(super) fn spawn(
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

/// Head-room on top of the first-byte budget for scheduling, sanitizing and the kernel grace.
pub(super) const KEEPALIVE_PRE_COMMIT_MARGIN_MS: u64 = 10_000;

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

pub(super) struct ClientCancelDropState {
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) requested_model: String,
    pub(super) stream: bool,
    pub(super) session_key: Option<String>,
    pub(super) dispatched: bool,
    pub(super) logged_vm_id: Option<String>,
    pub(super) account_id: Option<String>,
    pub(super) logged_usage_account_id: Option<String>,
    pub(super) upstream_model: Option<String>,
    pub(super) via_str: Option<&'static str>,
    pub(super) attempt_count: i32,
    pub(super) attempt_has_tools: bool,
    pub(super) outbound_session_id: Option<String>,
    pub(super) scheduler_session_id: Option<String>,
    pub(super) inbound_device_id: Option<String>,
    pub(super) reasoning_effort: Option<String>,
}

pub(super) struct ClientCancelDropGuard {
    pub(super) armed: bool,
    pub(super) engine: Arc<SchedulerEngine>,
    pub(super) log_sink: Arc<dyn LogSink>,
    pub(super) observability: Option<Arc<dyn SidebandObservabilitySink>>,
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

pub(super) struct CommittedCancelAttempt<'a> {
    pub(super) attempt_no: i32,
    pub(super) started_ms: u64,
    pub(super) diagnostics: &'a AttemptDiagnostics,
    pub(super) queue_wait_ms: Option<i64>,
    pub(super) scheduling_ms: Option<i64>,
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
