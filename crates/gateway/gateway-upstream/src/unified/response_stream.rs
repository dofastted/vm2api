//! Upstream raw/SSE stream decoding, stream masking, event encoding, tail flushing, pre-commit holding, and non-streaming aggregation.

use super::{
    AnyUpstreamDecoder, Arc, AttemptDiagnostics, AttemptDraft, AttemptIdMap, BTreeMap, BTreeSet,
    Bytes, BytesMut, CanonicalStreamError, CcIdentity, ClientCancelDropState, ClientOutputLimiter,
    ClientStreamEncoder, CodexBodyStream, CollectedFlatResponse, CompactString,
    DebugResponseCapture, DecodeError, Duration, ExtraBillingUsage, FlatResultCollector,
    FlatStopReason, FlatStreamEvent, FlatUsage, Instant, PersonaHideConfig,
    PersonaResponseMaskConfig, PersonaTextStreamMasker, RawSseGateInput, ResolvedRequestLog,
    SlotContext, SseCollectionDeadline, SseMode, SseProcessorConfig, SseRedactionRestorer,
    SseStreamProcessor, SseTransformOptions, SseTransformPlan, TargetChannel, UpstreamStreamError,
    Utf8SseFrameDecoder, Value, WireProtocol, apply_persona_hide_to_flat_usage,
    evaluate_raw_sse_fast_path_parity, flat_stop_reason_to_log, is_context_length_exceeded_message,
    mpsc,
};

use crate::anthropic_rate_limits::AnthropicResponseHeadersTap;
use crate::codex_rate_limits::CodexRateLimitTap;
use crate::reply_injection::{ECHO_INDEX, ReplyDisplay, ReplyStream};

pub(super) const MAX_UPSTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;

pub(super) enum UnifiedRawStream {
    Crag(crate::crag_uds::CragBodyStream),
    CodexOrGemini(CodexBodyStream),
    /// Codex body observed by a passive [`CodexRateLimitTap`] (#4496).
    CodexTapped(CodexBodyStream, Box<CodexRateLimitTap>),
    /// Claude dataplane body observed by a passive [`AnthropicResponseHeadersTap`] (#4590).
    CragTapped(
        crate::crag_uds::CragBodyStream,
        Box<AnthropicResponseHeadersTap>,
    ),
    Gemini(crate::gemini_turn::GeminiBody),
    ApiDirect(crate::api_direct::ApiDirectBodyStream),
}

impl UnifiedRawStream {
    pub(super) async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Crag(s) => s.next_chunk().await,
            Self::CodexOrGemini(s) => s.next_chunk().await,
            Self::CodexTapped(s, tap) => {
                let next = s.next_chunk().await;
                match &next {
                    Some(Ok(bytes)) => tap.observe(bytes),
                    None => tap.finish(),
                    Some(Err(_)) => {}
                }
                next
            }
            Self::CragTapped(s, tap) => {
                let next = s.next_chunk().await;
                match &next {
                    Some(Ok(bytes)) => tap.observe(bytes),
                    None => tap.finish(),
                    Some(Err(_)) => {}
                }
                next
            }
            Self::Gemini(body) => body.next_chunk().await,
            Self::ApiDirect(s) => s.next_chunk().await,
        }
    }

    pub(super) async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        match self {
            Self::Crag(s) => s.collect_bounded(max_bytes).await,
            Self::CodexOrGemini(s) => s.collect_bounded(max_bytes).await,
            Self::CodexTapped(..) | Self::CragTapped(..) => {
                // Same contract as the untapped `collect_bounded`, routed through the tap.
                let mut out = Vec::new();
                while let Some(chunk) = self.next_chunk().await {
                    let bytes = chunk?;
                    let take = bytes.len().min(max_bytes.saturating_sub(out.len()));
                    out.extend_from_slice(&bytes[..take]);
                    if out.len() >= max_bytes {
                        break;
                    }
                }
                Ok(Bytes::from(out))
            }
            Self::Gemini(body) => body.collect_bounded(max_bytes).await,
            Self::ApiDirect(s) => s.collect_bounded(max_bytes).await,
        }
    }

    /// Route a Codex body through `tap`; other upstream kinds are returned unchanged.
    pub(super) fn with_codex_rate_limit_tap(self, tap: CodexRateLimitTap) -> Self {
        match self {
            Self::CodexOrGemini(s) => Self::CodexTapped(s, Box::new(tap)),
            other => other,
        }
    }

    /// Route a Claude dataplane body through `tap`; other upstream kinds are returned unchanged.
    pub(super) fn with_anthropic_response_headers_tap(
        self,
        tap: AnthropicResponseHeadersTap,
    ) -> Self {
        match self {
            Self::Crag(s) => Self::CragTapped(s, Box::new(tap)),
            other => other,
        }
    }

    pub(super) fn submission_uncertain(&self, error: &CanonicalStreamError) -> bool {
        matches!(self, Self::Gemini(body) if body.turn.is_some() || matches!(
            error.code.as_str(),
            "upstream_empty_stream" | "upstream_truncated_empty" | UPSTREAM_EMPTY_REPLY
                | "truncated_response"
                | "upstream_truncated" | "upstream_decode_error"
        ))
    }

    pub(super) async fn abort_gemini_turn_for_failover(
        &mut self,
    ) -> Option<crate::gemini_turn::TurnAbortOutcome> {
        if let Self::Gemini(body) = self {
            body.abort_for_failover().await
        } else {
            None
        }
    }
}

/// Upstream SSE framer (SSOT `Utf8SseFrameDecoder`), bounded like the raw `SseStreamProcessor`.
pub(super) fn new_upstream_sse_framer() -> Utf8SseFrameDecoder {
    Utf8SseFrameDecoder::new(gateway_proto::MAX_BUFFER_BYTES)
}

/// Decodes a complete non-streaming upstream JSON completion through the platform SSOT decoder
/// (`decode_json_events(&Value)`, no re-serialization) so it flows through the same
/// `SseRedactionRestorer` + `AttemptIdMap` + encoder / `FlatResultCollector` pipeline as SSE.
/// Fills an empty `MessageStart.model` with the dispatched upstream model.
pub(super) fn decode_upstream_json_events(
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

const MAX_PENDING_SIGNATURES: usize = 64;

pub(super) fn kernel_prompt_audit(
    decoder: &AnyUpstreamDecoder,
) -> Option<(
    Option<&PersonaHideConfig>,
    Option<&PersonaResponseMaskConfig>,
)> {
    match decoder {
        AnyUpstreamDecoder::Gemini(dec) => dec.kernel_prompt_audit(),
        _ => None,
    }
}

/// A Gemini part signature may occur inside a still-open text or thinking block.
struct SignedBlockMasker {
    text: PersonaTextStreamMasker,
    markers: Vec<(usize, FlatStreamEvent)>,
    overflowed_prefix: bool,
}

impl SignedBlockMasker {
    fn new(cfg: &PersonaResponseMaskConfig) -> Self {
        Self {
            text: PersonaTextStreamMasker::new(cfg.clone()),
            markers: Vec::new(),
            overflowed_prefix: false,
        }
    }

    fn marker(&mut self, event: FlatStreamEvent, out: &mut Vec<FlatStreamEvent>) {
        let pending = self.text.pending_bytes();
        if pending == 0 {
            out.push(event);
            return;
        }
        // A signature cannot resolve a partial match. Drop excess metadata and keep
        // matching so ordinary text can still precede its queued signatures on mismatch.
        if self.markers.len() == MAX_PENDING_SIGNATURES {
            self.overflowed_prefix = true;
            return;
        }
        self.markers.push((pending, event));
    }

    fn emit(
        &mut self,
        chunk: &str,
        finish: bool,
        delta: impl Fn(String) -> FlatStreamEvent,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        // A block ending during a flood must not expose the unresolved candidate.
        if finish && self.overflowed_prefix {
            out.extend(self.markers.drain(..).map(|(_, marker)| marker));
            return;
        }
        let (text, ready) = self.text.process_marked(chunk, finish, &mut self.markers);
        // The pending suffix no longer contains any bytes from before this chunk.
        if self.text.pending_bytes() <= chunk.len() {
            self.overflowed_prefix = false;
        }
        let mut start = 0;
        for (end, marker) in self.markers.drain(..ready) {
            if start < end {
                out.push(delta(text[start..end].to_owned()));
            }
            out.push(marker);
            start = end;
        }
        if start < text.len() {
            out.push(delta(if start == 0 {
                text
            } else {
                text[start..].to_owned()
            }));
        }
    }
}

#[derive(Default)]
pub(super) struct GenericStreamMaskState {
    pub(super) mask_cfg: Option<PersonaResponseMaskConfig>,
    pub(super) hide_cfg: Option<PersonaHideConfig>,
    text_maskers: BTreeMap<u32, SignedBlockMasker>,
    pub(super) text_phases: BTreeMap<u32, CompactString>,
    thinking_maskers: BTreeMap<u32, SignedBlockMasker>,
    signed_index: Option<u32>,
    pub(super) raw_usage: FlatUsage,
    pub(super) client_usage_hide_applied: bool,
}

impl GenericStreamMaskState {
    pub(super) fn new(
        mask_cfg: Option<PersonaResponseMaskConfig>,
        hide_cfg: Option<PersonaHideConfig>,
    ) -> Self {
        Self {
            mask_cfg,
            hide_cfg: hide_cfg.filter(PersonaHideConfig::is_active),
            ..Self::default()
        }
    }

    pub(super) fn flush_thinking_index(&mut self, idx: u32, out: &mut Vec<FlatStreamEvent>) {
        if let Some(mut m) = self.thinking_maskers.remove(&idx) {
            m.emit(
                "",
                true,
                |text| FlatStreamEvent::ThinkingDelta { index: idx, text },
                out,
            );
        }
    }

    pub(super) fn flush_text_index(&mut self, idx: u32, out: &mut Vec<FlatStreamEvent>) {
        if let Some(mut m) = self.text_maskers.remove(&idx) {
            let phase = self.text_phases.remove(&idx);
            m.emit(
                "",
                true,
                |text| FlatStreamEvent::TextDelta {
                    index: idx,
                    text,
                    phase: phase.clone(),
                },
                out,
            );
        }
    }

    pub(super) fn flush_open_maskers(&mut self, out: &mut Vec<FlatStreamEvent>) {
        self.signed_index = None;
        let thinking_indices: Vec<u32> = self.thinking_maskers.keys().copied().collect();
        for idx in thinking_indices {
            self.flush_thinking_index(idx, out);
        }
        let text_indices: Vec<u32> = self.text_maskers.keys().copied().collect();
        for idx in text_indices {
            self.flush_text_index(idx, out);
        }
    }

    pub(super) fn process_event(&mut self, event: FlatStreamEvent, out: &mut Vec<FlatStreamEvent>) {
        // A new content block must not overtake the preceding block's pending signature.
        if let Some(previous) = self.signed_index
            && matches!(&event, FlatStreamEvent::ThinkingStart { index, .. }
                | FlatStreamEvent::ThinkingDelta { index, .. }
                | FlatStreamEvent::TextDelta { index, .. }
                | FlatStreamEvent::ThinkingSignature { index, .. }
                | FlatStreamEvent::SealedThinking { index, .. }
                | FlatStreamEvent::TextSignature { index, .. } if *index != previous)
        {
            self.flush_thinking_index(previous, out);
            self.flush_text_index(previous, out);
            self.signed_index = None;
        }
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
                            .or_insert_with(|| SignedBlockMasker::new(cfg));
                        m.emit(
                            &text,
                            false,
                            |text| FlatStreamEvent::TextDelta {
                                index,
                                text,
                                phase: effective_phase.clone(),
                            },
                            out,
                        );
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
                        .or_insert_with(|| SignedBlockMasker::new(cfg));
                    m.emit(
                        &text,
                        false,
                        |text| FlatStreamEvent::ThinkingDelta { index, text },
                        out,
                    );
                } else {
                    out.push(FlatStreamEvent::ThinkingDelta { index, text });
                }
            }
            FlatStreamEvent::ThinkingSignature { index, .. }
            | FlatStreamEvent::SealedThinking { index, .. } => {
                if let Some(block) = self.thinking_maskers.get_mut(&index) {
                    self.signed_index = Some(index);
                    block.marker(event, out);
                } else {
                    out.push(event);
                }
            }
            FlatStreamEvent::TextSignature { index, .. } => {
                if let Some(block) = self.text_maskers.get_mut(&index) {
                    self.signed_index = Some(index);
                    block.marker(event, out);
                } else {
                    out.push(event);
                }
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

    pub(super) fn into_billed_usage(self) -> FlatUsage {
        let mut usage = self.raw_usage;
        if let Some(ref hide) = self.hide_cfg {
            apply_persona_hide_to_flat_usage(&mut usage, hide);
        }
        usage
    }
}

/// 展示段是完整文本，独立还原、遮罩；不触碰原流的跨帧缓冲或任何记录状态。
fn encode_display(
    display: ReplyDisplay,
    stream: &mut ReplyStream,
    id_map: &AttemptIdMap,
    mask_cfg: Option<&PersonaResponseMaskConfig>,
    encoder: &mut dyn ClientStreamEncoder,
    out: &mut BytesMut,
) {
    let (index, text) = match display {
        // 回显来自客户端自己的提问，已带校验和，改一个字下一轮就剥不掉。
        ReplyDisplay::Echo(text) => (ECHO_INDEX, text),
        ReplyDisplay::Suffix { index, mut text } => {
            if let std::borrow::Cow::Owned(restored) = id_map.restore_mapped_text_cow(&text) {
                text = restored;
            }
            if let Some(cfg) = mask_cfg {
                text = super::mask_persona_response_text(&text, cfg).0;
            }
            (index, stream.segment(index, &text))
        }
    };
    if text.is_empty() {
        return;
    }
    let _ = encoder.encode(
        FlatStreamEvent::TextDelta {
            index,
            text,
            phase: None,
        },
        out,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Events update the active stream's encoding, restoration, masking, limiter, and observation state"
)]
pub(super) async fn encode_stream_events(
    raw_events: Vec<FlatStreamEvent>,
    mut reply_stream: Option<&mut ReplyStream>,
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
    mut defer_stop: Option<&mut Option<FlatStreamEvent>>,
) -> BytesMut {
    let mut out_bytes = BytesMut::new();

    for mut event in raw_events {
        if limiter
            .as_ref()
            .is_some_and(ClientOutputLimiter::is_triggered)
        {
            break;
        }
        // 逐条取展示段，限额触发后不再预译同批剩余事件。
        let mut display = match reply_stream.as_deref_mut() {
            Some(stream) => stream.push(&event).await,
            None => None,
        };
        let mut pre_flushed = Vec::new();
        restorer.restore_stream_event(&mut event, id_map, &mut pre_flushed);
        let mut masked = Vec::new();
        for flushed in pre_flushed {
            mask_state.process_event(flushed, &mut masked);
        }
        mask_state.process_event(event, &mut masked);
        let ready = if let Some(lim) = limiter.as_mut() {
            let mut filtered = Vec::new();
            for ev in masked {
                lim.push_event(ev, &mut filtered);
            }
            // 限额可能截掉待译原文的一部分，不能把完整译文补回去。
            if lim.is_triggered() && matches!(display, Some(ReplyDisplay::Suffix { .. })) {
                display = None;
            }
            filtered
        } else {
            masked
        };
        // 先排出上一块尚未发完的英文，再发译文，最后才允许新块或 Stop 关闭它。
        for ev in ready {
            if let Some(stream) = reply_stream.as_deref_mut() {
                if let Some(extra) = display.take_if(|extra| !extra.follows(&ev)) {
                    encode_display(
                        extra,
                        stream,
                        id_map,
                        mask_state.mask_cfg.as_ref(),
                        encoder,
                        &mut out_bytes,
                    );
                }
                stream.observe_shown(&ev);
            }
            observe_and_encode_stream_event(
                ev,
                encoder,
                usage,
                collector,
                saw_error_event,
                saw_refusal,
                observed_stop_reason,
                defer_stop.as_deref_mut(),
                &mut out_bytes,
            );
        }
        if let Some(extra) = display
            && let Some(stream) = reply_stream.as_deref_mut()
        {
            encode_display(
                extra,
                stream,
                id_map,
                mask_state.mask_cfg.as_ref(),
                encoder,
                &mut out_bytes,
            );
        }
    }
    out_bytes
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stream event recording and encoding share active usage, collector, and optional deferred stop state"
)]
fn observe_and_encode_stream_event(
    event: FlatStreamEvent,
    encoder: &mut dyn ClientStreamEncoder,
    usage: &mut FlatUsage,
    collector: &mut Option<FlatResultCollector>,
    saw_error_event: &mut bool,
    saw_refusal: &mut bool,
    observed_stop_reason: &mut Option<String>,
    defer_stop: Option<&mut Option<FlatStreamEvent>>,
    out_bytes: &mut BytesMut,
) {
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
    if let Some(slot) = defer_stop {
        if matches!(event, FlatStreamEvent::Stop { .. }) {
            if slot.is_none() {
                *slot = Some(event);
            }
            return;
        }
    }
    let _ = encoder.encode(event, out_bytes);
}

#[expect(
    clippy::too_many_arguments,
    reason = "EOF output shares the active stream's encoding, restoration, masking, limiter, and collection state"
)]
pub(super) async fn flush_stream_tail(
    tx: &mpsc::Sender<Bytes>,
    tail_events: Vec<FlatStreamEvent>,
    mut reply_stream: Option<&mut ReplyStream>,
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
    mut defer_stop: Option<&mut Option<FlatStreamEvent>>,
) -> Result<(), mpsc::error::SendError<Bytes>> {
    // A caller that defers `Stop` also owns the terminal frame.
    let defers_terminal = defer_stop.is_some();
    if !tail_events.is_empty()
        && !limiter
            .as_ref()
            .is_some_and(ClientOutputLimiter::is_triggered)
    {
        // 解码器可能在 EOF 才吐出正文、工具或 Stop，仍由同一状态机按序闭块。
        let tail_bytes = encode_stream_events(
            tail_events,
            reply_stream.as_deref_mut(),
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
            defer_stop.as_deref_mut(),
        )
        .await;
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
        let mut remaining_bytes = BytesMut::new();
        for event in final_remaining {
            if let Some(stream) = reply_stream.as_deref_mut() {
                stream.observe_shown(&event);
            }
            observe_and_encode_stream_event(
                event,
                encoder,
                usage,
                collector,
                saw_error_event,
                saw_refusal,
                observed_stop_reason,
                defer_stop.as_deref_mut(),
                &mut remaining_bytes,
            );
        }
        // 没有 Stop 时，最后一段译文要等所有真实尾字发完，且必须在 finish 前发出。
        if !truncated
            && !*saw_error_event
            && !limiter
                .as_ref()
                .is_some_and(ClientOutputLimiter::is_triggered)
            && let Some(stream) = reply_stream
            && let Some(extra) = stream.finalize_final().await.or(stream.flush().await)
        {
            encode_display(
                extra,
                stream,
                id_map,
                mask_state.mask_cfg.as_ref(),
                encoder,
                &mut remaining_bytes,
            );
        }
        if !remaining_bytes.is_empty() {
            let frozen = remaining_bytes.freeze();
            if let Some(tap) = debug_resp_tap.as_deref_mut() {
                tap.push_bytes(&frozen);
            }
            tx.send(frozen).await?;
        }
    }

    // #22 Iron Law 6: Never synthesize a terminal frame on truncated or errored streams.
    if !defers_terminal
        && !truncated
        && !*saw_error_event
        && let Some(frozen) = prepare_stream_terminal_frame(None, encoder)
    {
        if let Some(tap) = debug_resp_tap {
            tap.push_bytes(&frozen);
        }
        tx.send(frozen).await?;
    }
    Ok(())
}

pub(super) fn prepare_stream_terminal_frame(
    deferred_stop: Option<FlatStreamEvent>,
    encoder: &mut dyn ClientStreamEncoder,
) -> Option<Bytes> {
    let mut terminal_bytes = BytesMut::new();
    if let Some(stop_event) = deferred_stop {
        let _ = encoder.encode(stop_event, &mut terminal_bytes);
    }
    if encoder.finish(&mut terminal_bytes).is_ok() && !terminal_bytes.is_empty() {
        Some(terminal_bytes.freeze())
    } else {
        None
    }
}

pub(super) fn responses_output_started(decoder: &AnyUpstreamDecoder) -> bool {
    matches!(decoder, AnyUpstreamDecoder::Responses(d) if d.has_started_output())
}

pub(super) fn codex_preamble_commit_grace(routing: &Value) -> Option<std::time::Duration> {
    let ms = routing
        .pointer("/codex/preamble_commit_grace_ms")
        .and_then(Value::as_u64)?;
    if ms == 0 {
        return None;
    }
    Some(std::time::Duration::from_millis(ms.min(10_000)))
}

/// The kernel answered with opening and usage frames only: no text, thought, tool call or finish
/// reason. The same input usually gets the same empty reply again on the same account.
pub(super) const UPSTREAM_EMPTY_REPLY: &str = "upstream_empty_reply";

/// How long a Gemini stream may hold back HTTP 200 after opening frames without content. An empty
/// reply ends within it, and real content normally follows the opening frame within milliseconds.
pub(super) const GEMINI_PREAMBLE_COMMIT_GRACE: std::time::Duration =
    std::time::Duration::from_millis(500);

fn is_preamble_event(event: &FlatStreamEvent) -> bool {
    matches!(
        event,
        FlatStreamEvent::KeepAlive
            | FlatStreamEvent::MessageStart { .. }
            | FlatStreamEvent::Usage(_)
    )
}

// Responses failures may carry usage without any output. Preserve the same
// retry decision for both framed and unterminated terminal events.
fn only_precommit_metadata(decoder: &AnyUpstreamDecoder, buffered: &[FlatStreamEvent]) -> bool {
    buffered.iter().all(|e| {
        matches!(
            e,
            FlatStreamEvent::MessageStart { .. }
                | FlatStreamEvent::KeepAlive
                | FlatStreamEvent::Error(_)
        ) || (matches!(decoder, AnyUpstreamDecoder::Responses(_))
            && matches!(e, FlatStreamEvent::Usage(_)))
    })
}

#[cfg(test)]
pub(super) async fn hold_until_first_stream_commit(
    diagnostics: &mut AttemptDiagnostics,
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    upstream_model: &str,
    deadline: Instant,
) -> Result<(Vec<FlatStreamEvent>, bool, Utf8SseFrameDecoder, Vec<u8>), CanonicalStreamError> {
    let (evs, eof, framer, utf8_rem, _) = hold_until_first_stream_commit_with_cancel(
        diagnostics,
        up_stream,
        decoder,
        upstream_is_sse,
        upstream_model,
        deadline,
        None,
        None,
        None,
    )
    .await?;
    Ok((evs, eof, framer, utf8_rem))
}

/// `stall_after`: when the deadline ends the hold, an upstream silent for at least this long counts
/// as an idle timeout. `None` never counts the deadline as one.
#[allow(clippy::too_many_arguments)]
pub(super) async fn hold_until_first_stream_commit_with_cancel(
    diagnostics: &mut AttemptDiagnostics,
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    upstream_model: &str,
    deadline: Instant,
    stall_after: Option<Duration>,
    mut cancel_state: Option<&mut ClientCancelDropState>,
    preamble_commit_grace: Option<std::time::Duration>,
) -> Result<
    (
        Vec<FlatStreamEvent>,
        bool,
        Utf8SseFrameDecoder,
        Vec<u8>,
        ExtraBillingUsage,
    ),
    CanonicalStreamError,
> {
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    let mut initial_extra_billing = ExtraBillingUsage::default();
    let observe_events =
        |events: &[FlatStreamEvent],
         decoder: &AnyUpstreamDecoder,
         extra: &ExtraBillingUsage,
         cancel_state: &mut Option<&mut ClientCancelDropState>| {
            if let Some(cs) = cancel_state.as_deref_mut() {
                if let Some((hide, _)) = kernel_prompt_audit(decoder) {
                    cs.persona_hide = hide.cloned();
                }
                for ev in events {
                    if let FlatStreamEvent::Usage(u) = ev {
                        cs.observe_usage(u);
                    }
                }
                cs.extra_billing = extra.clone();
                cs.observe_service_tier(decoder.upstream_service_tier().as_deref());
            }
        };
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
        initial_extra_billing.merge_from_json(&body);
        let evs = decode_upstream_json_events(decoder, &body, upstream_model)
            .map_err(|e| decode_err(e.to_string()))?;
        observe_events(&evs, decoder, &initial_extra_billing, &mut cancel_state);
        return Ok((
            evs,
            true,
            new_upstream_sse_framer(),
            Vec::new(),
            initial_extra_billing,
        ));
    }

    let mut framer = new_upstream_sse_framer();
    let mut utf8_rem = Vec::new();
    let mut buffered = Vec::new();
    let mut preamble_commit_deadline: Option<tokio::time::Instant> = None;

    loop {
        let waiting_since = Instant::now();
        let wait_deadline = preamble_commit_deadline
            .map(|gd| gd.min(tokio_deadline))
            .unwrap_or(tokio_deadline);
        let next_chunk = match tokio::time::timeout_at(wait_deadline, up_stream.next_chunk()).await
        {
            Ok(opt) => opt,
            Err(_) => {
                if preamble_commit_deadline.is_some_and(|gd| gd <= tokio_deadline) {
                    return Ok((buffered, false, framer, utf8_rem, initial_extra_billing));
                }
                if stall_after.is_some_and(|silence| waiting_since.elapsed() >= silence) {
                    diagnostics.stream_transport_error =
                        Some(crate::error::UpstreamTransportKind::IdleTimeout);
                }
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
                let prev_len = buffered.len();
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
                        initial_extra_billing.maybe_merge_raw_str(&data);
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
                observe_events(
                    &buffered[prev_len..],
                    decoder,
                    &initial_extra_billing,
                    &mut cancel_state,
                );

                // Drain the whole batch before handing off. A hosted tool can start and
                // fail in the same chunk without producing a single flat content event.
                if responses_output_started(decoder) {
                    return Ok((buffered, false, framer, utf8_rem, initial_extra_billing));
                }

                // Errors before content still go through the normal retry policy.
                if let Some(FlatStreamEvent::Error(err)) = buffered
                    .iter()
                    .find(|e| matches!(e, FlatStreamEvent::Error(_)))
                {
                    if only_precommit_metadata(decoder, &buffered) {
                        if let UnifiedRawStream::Gemini(body) = up_stream {
                            body.complete().await;
                        }
                        return Err(err.clone());
                    }
                }

                // Responses opening frames also emit MessageStart. Keep it buffered
                // until the decoder sees actual progress or a terminal event.
                // Gemini opening frames are held the same way when the caller sets a grace.
                let hold_gemini_preamble = decoder.is_gemini() && preamble_commit_grace.is_some();
                let has_meaningful = !matches!(decoder, AnyUpstreamDecoder::Responses(_))
                    && buffered.iter().any(|e| {
                        if hold_gemini_preamble {
                            !is_preamble_event(e)
                        } else {
                            !matches!(e, FlatStreamEvent::KeepAlive)
                        }
                    });
                if has_meaningful {
                    return Ok((buffered, false, framer, utf8_rem, initial_extra_billing));
                }

                // For Codex Responses SSE, arm a short overload-probe window after
                // MessageStart (`response.created`) so long silent reasoning does not
                // hold HTTP 200 stream headers for seconds.
                if let Some(grace) = preamble_commit_grace
                    && preamble_commit_deadline.is_none()
                    && (hold_gemini_preamble || matches!(decoder, AnyUpstreamDecoder::Responses(_)))
                    && buffered
                        .iter()
                        .any(|e| matches!(e, FlatStreamEvent::MessageStart { .. }))
                {
                    let gd = (tokio::time::Instant::now() + grace).min(tokio_deadline);
                    preamble_commit_deadline = Some(gd);
                }
            }
            Some(Err(e)) => {
                diagnostics.stream_transport_error = Some(e.kind);
                return Err(CanonicalStreamError {
                    code: CompactString::const_new("upstream_precommit_disconnect"),
                    message: e.to_string(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                });
            }
            None => {
                let prev_len = buffered.len();
                if upstream_is_sse {
                    if let Some((ev_name, data)) = framer.finish_events() {
                        diagnostics.observe_frame(ev_name.as_deref(), &data);
                        initial_extra_billing.maybe_merge_raw_str(&data);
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
                if let Err(e) = decoder.finish(&mut buffered) {
                    let empty_reply = decoder.is_gemini()
                        && buffered
                            .iter()
                            .any(|e| matches!(e, FlatStreamEvent::MessageStart { .. }))
                        && buffered.iter().all(is_preamble_event);
                    return Err(CanonicalStreamError {
                        code: CompactString::const_new(if empty_reply {
                            UPSTREAM_EMPTY_REPLY
                        } else {
                            "upstream_truncated_empty"
                        }),
                        message: e.to_string(),
                        status: 502,
                        retryable: !responses_output_started(decoder),
                        is_context_length_exceeded: false,
                    });
                }
                observe_events(
                    &buffered[prev_len..],
                    decoder,
                    &initial_extra_billing,
                    &mut cancel_state,
                );
                if let Some(FlatStreamEvent::Error(err)) = buffered
                    .iter()
                    .find(|e| matches!(e, FlatStreamEvent::Error(_)))
                {
                    if only_precommit_metadata(decoder, &buffered) {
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
                return Ok((buffered, true, framer, utf8_rem, initial_extra_billing));
            }
        }
    }
}

/// Returns `true` when an SSE frame carries substantive provider generation progress
/// (as opposed to stream-open stubs or keepalive pings). Used by non-streaming SSE
/// assembly so active long responses past the 55s pre-commit deadline switch to the
/// per-progress `stream_idle_timeout_ms`, while pre-commit ping-only stalls still fail
/// fast at `total_retry_deadline_ms`.
pub(super) fn sse_frame_is_substantive_progress(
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
pub(super) async fn collect_full_response_from_upstream(
    diagnostics: &mut AttemptDiagnostics,
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    upstream_model: &str,
    id_map: &AttemptIdMap,
    limiter: &mut Option<ClientOutputLimiter>,
    mut collection: SseCollectionDeadline,
    cancel_state: &mut ClientCancelDropState,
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
                      explicit_stream_err: &mut Option<CanonicalStreamError>,
                      cancel_state: &mut ClientCancelDropState| {
        for mut ev in events {
            if limiter
                .as_ref()
                .is_some_and(ClientOutputLimiter::is_triggered)
            {
                break;
            }
            let mut pre_flushed = Vec::new();
            restorer.restore_stream_event(&mut ev, id_map, &mut pre_flushed);
            for pf in &pre_flushed {
                if let FlatStreamEvent::Usage(u) = pf {
                    cancel_state.observe_usage(u);
                }
            }
            if let FlatStreamEvent::Usage(ref u) = ev {
                cancel_state.observe_usage(u);
            }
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
        cancel_state.extra_billing = extra_billing.clone();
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
            cancel_state,
        );
        let tier = decoder.upstream_service_tier();
        cancel_state.observe_service_tier(tier.as_deref());
        tier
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
            let chunk = chunk_res.map_err(|e| {
                diagnostics.stream_transport_error = Some(e.kind);
                CanonicalStreamError {
                    code: CompactString::const_new("upstream_truncated"),
                    message: e.to_string(),
                    status: 502,
                    retryable: false,
                    is_context_length_exceeded: false,
                }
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
                cancel_state.extra_billing = extra_billing.clone();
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
            cancel_state.observe_service_tier(decoder.upstream_service_tier().as_deref());
            if let Some((hide, _)) = kernel_prompt_audit(decoder) {
                cancel_state.persona_hide = hide.cloned();
            }
            push_batch(
                evs,
                &mut restorer,
                limiter,
                &mut collector,
                &mut explicit_stream_err,
                cancel_state,
            );
            // A non-streaming POST can still receive Codex SSE. Its terminal batch
            // already carries the final usage or error, even if the body stays open.
            if cancel_state.target_channel == Some(TargetChannel::CodexOAuth)
                && (decoder.responses_has_emitted_stop() || explicit_stream_err.is_some())
            {
                break;
            }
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
                    cancel_state.extra_billing = extra_billing.clone();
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
            cancel_state.observe_service_tier(decoder.upstream_service_tier().as_deref());
            if let Some((hide, _)) = kernel_prompt_audit(decoder) {
                cancel_state.persona_hide = hide.cloned();
            }
            push_batch(
                tail_evs,
                &mut restorer,
                limiter,
                &mut collector,
                &mut explicit_stream_err,
                cancel_state,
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

pub(super) fn valid_utf8_prefix_len(buf: &[u8]) -> usize {
    match std::str::from_utf8(buf) {
        Ok(_) => buf.len(),
        Err(e) => e.valid_up_to(),
    }
}

pub(super) struct RawSseFastPathInput<'a> {
    pub(super) native_caller_sse: bool,
    pub(super) inbound_proto: WireProtocol,
    pub(super) upstream_is_sse: bool,
    pub(super) target_channel: TargetChannel,
    pub(super) stream: bool,
    pub(super) has_client_output_limiter: bool,
    pub(super) slot_ctx: &'a SlotContext,
    pub(super) draft: &'a AttemptDraft,
    pub(super) attempt_persona_mask: Option<&'a PersonaResponseMaskConfig>,
    pub(super) attempt_persona_hide: Option<&'a PersonaHideConfig>,
    pub(super) panel_diagnostics: bool,
    pub(super) delivery_mode: SseMode,
    pub(super) stream_channel_capacity: usize,
    pub(super) native_handoff_v1: bool,
    pub(super) log_cfg: ResolvedRequestLog,
    pub(super) cc_identity: Option<&'a Arc<CcIdentity>>,
    /// The `claude-translation` reply side is attached: the fast path cannot inject the
    /// bilingual segments (it re-emits upstream bytes verbatim), so the IR path runs.
    pub(super) reply_translation: bool,
}

pub(super) struct BuiltRawSseProcessor {
    pub(super) delivery_mode: SseMode,
    pub(super) channel_cap: usize,
    pub(super) body_rx: mpsc::Receiver<Bytes>,
    pub(super) tx_watch: mpsc::Sender<Bytes>,
    pub(super) processor: SseStreamProcessor,
}

pub(super) fn try_build_raw_sse_processor(
    input: RawSseFastPathInput<'_>,
) -> Option<BuiltRawSseProcessor> {
    let effective_strict_passthrough =
        input.slot_ctx.official_passthrough && !input.slot_ctx.fixed_official;
    let mut rust_sse_caps = BTreeSet::new();
    rust_sse_caps.insert(CompactString::const_new("error_remapper"));
    rust_sse_caps.insert(CompactString::const_new("tool_id_restore"));
    rust_sse_caps.insert(CompactString::const_new("tool_name_restore"));
    rust_sse_caps.insert(CompactString::const_new("slot_rewrite"));
    rust_sse_caps.insert(CompactString::const_new("persona_mask"));
    rust_sse_caps.insert(CompactString::const_new("persona_token_hide"));
    let persona_mask_active = input.attempt_persona_mask.is_some();
    let persona_hide_tokens = input
        .attempt_persona_hide
        .filter(|h| h.is_active())
        .map(|h| h.input_hide.saturating_add(h.cache_hide).max(1))
        .unwrap_or(0);
    let raw_sse_eligible = input.inbound_proto == WireProtocol::Anthropic
        && input.upstream_is_sse
        && !input.reply_translation
        && matches!(
            input.target_channel,
            TargetChannel::CcNativeCrag
                | TargetChannel::CcNativeShm
                | TargetChannel::ApiDirect(WireProtocol::Anthropic)
        )
        && !input.has_client_output_limiter
        && !input.draft.id_map.has_tool_param_rewrites()
        && evaluate_raw_sse_fast_path_parity(&RawSseGateInput {
            stream: input.stream,
            protocol: CompactString::const_new("anthropic.messages"),
            api_non_anthropic: false,
            replay_tracking_active: false,
            slot_rewrite_active: input.slot_ctx.slot_rewrite_required
                || !input.draft.id_map.is_empty(),
            tool_id_restore_active: input.slot_ctx.tool_id_seed.is_some()
                || !input.draft.id_map.is_empty(),
            tool_name_restore_active: !input.draft.id_map.is_empty(),
            persona_mask_active,
            persona_hide_tokens,
            error_remapper_active: !effective_strict_passthrough,
            strict_passthrough: effective_strict_passthrough,
            panel_diagnostics: input.panel_diagnostics,
            redaction_enabled: input.draft.id_map.has_redactions(),
            rust_capabilities: rust_sse_caps,
        })
        .eligible;
    if !raw_sse_eligible {
        return None;
    }

    let channel_cap = input.stream_channel_capacity.max(8);
    let (body_tx, body_rx) = mpsc::channel::<Bytes>(channel_cap);
    let tx_watch = body_tx.clone();
    let tool_name_restore = input.draft.id_map.tool_name_restore_map();
    let tool_id_restore = input.draft.id_map.tool_id_restore_map();
    let effective_tool_id_seed = input
        .draft
        .id_map
        .tool_id_seed()
        .map(str::to_owned)
        .or_else(|| input.slot_ctx.tool_id_seed.as_deref().map(str::to_owned));
    let remap_errors = !effective_strict_passthrough;
    let transform_plan =
        if tool_name_restore.is_empty() && tool_id_restore.is_empty() && !remap_errors {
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
        native_handoff: input.native_handoff_v1,
        strict_passthrough: effective_strict_passthrough,
        panel_diagnostics: input.panel_diagnostics,
        tool_id_seed: effective_tool_id_seed,
        origin_account_id: Some(input.slot_ctx.account_id.clone()),
        persona_hide: input.attempt_persona_hide.cloned(),
        persona_mask: input.attempt_persona_mask.cloned(),
        max_response_capture_bytes: if input.log_cfg.is_debug() {
            DebugResponseCapture::byte_budget(input.log_cfg.max_debug_body_chars)
        } else {
            0
        },
        defer_pre_commit_frames: true,
        ..Default::default()
    };
    let text_path_id_map = input
        .draft
        .id_map
        .has_text_path_rewrites()
        .then(|| Arc::new(input.draft.id_map.clone()));
    let processor =
        SseStreamProcessor::with_config(input.delivery_mode, transform_plan, sse_cfg, body_tx)
            .with_public_sse_fields(input.native_caller_sse)
            .with_cc_identity(input.cc_identity.cloned())
            .with_text_path_id_map(text_path_id_map);

    Some(BuiltRawSseProcessor {
        delivery_mode: input.delivery_mode,
        channel_cap,
        body_rx,
        tx_watch,
        processor,
    })
}
