//! Single-pass streaming SSE state machine with UTF-8-safe incremental `Bytes`
//! framing, bounded `tokio::sync::mpsc` backpressure, `native_handoff_v1` /
//! `provider_result_v2`, Raw-SSE zero-parse fast path, `realtime` vs `verified`
//! delivery modes, tool/persona transforms, and `stream-truncation` recovery.

mod errors;
mod framing;
mod restore;

pub use errors::{
    anthropic_response_headers_veto, anthropic_retry_veto, anthropic_sse_error,
    sse_error_type_allows_policy_refusal,
};
pub use framing::{SseEventData, Utf8SseFrameDecoder, parse_sse_frame_event};

use crate::body_prep::restore_tool_names_in_event;
use crate::error::ProtoError;
use crate::headers::extract_official_response_headers_from_json;
use crate::keepalive::KeepaliveState;
use crate::native_handoff::{MAX_BUFFER_BYTES, NativeHandoffState};
use crate::persona::{
    PersonaHideConfig, PersonaResponseMaskConfig, PersonaTextStreamMasker,
    hide_persona_usage_in_event,
};
use crate::tool_id::restore_tool_ids_in_event;
use crate::truncation::{
    AnthropicStreamTracker, build_recovered_thinking_only_sse_frames,
    build_retryable_truncation_error, is_recoverable_thinking_only, remap_sse_error_event_in_place,
};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use errors::{error_class_from_sse_error, extract_sse_error_parts, sse_error_class};
use framing::{
    inspect_frame_text, is_business_commit_event_name, is_internal_event_name,
    is_public_type_prefix, only_unknown_public_events,
};
use gateway_ir::CanonicalStreamError;
use scheduler_proto::ErrorClass;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use tokio::sync::mpsc;

// --- Frozen public DTOs (preserved verbatim from Wave 1 contract #13) ---

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SseMode {
    #[default]
    Realtime,
    Verified,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SseTransformOptions {
    pub tool_name_restore: BTreeMap<String, String>,
    pub tool_id_restore: BTreeMap<String, String>,
    pub strip_slot_markers: bool,
    pub remap_errors: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SseTransformPlan {
    #[default]
    RawFastPath,
    StatefulTransform(SseTransformOptions),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapturedSseResponse {
    pub body: String,
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamOutcome {
    pub committed: bool,
    pub terminal_verified: bool,
    pub usage: TokenUsage,
    pub stop_reason: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details_category: Option<CompactString>,
    #[serde(default)]
    pub has_incomplete_tool_use: bool,
    pub error_class: Option<ErrorClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status: Option<u16>,
    /// Captured `error.type` (or `error.code`) from a committed mid-stream `event: error` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<CompactString>,
    /// Captured `error.message` from a committed mid-stream `event: error` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Captured non-empty `usage.iterations` array (e.g. advisor iterations) for billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_iterations: Option<Vec<Value>>,
    /// Captured `usage.server_tool_use.web_search_requests` for billing on raw SSE passthrough.
    #[serde(default)]
    pub web_search_requests: u32,
    /// Captured `usage.cache_creation.ephemeral_5m_input_tokens` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_5m_tokens: Option<u64>,
    /// Captured `usage.cache_creation.ephemeral_1h_input_tokens` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_1h_tokens: Option<u64>,
    /// Captured `usage.service_tier` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<CompactString>,
    /// Captured `kin_outbound_headers` event emitted by CRAG/CLI (debug mode observability).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound_headers: Option<Value>,
    /// Captured downstream-emitted SSE response bytes when `SseProcessorConfig::max_response_capture_bytes > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_response: Option<CapturedSseResponse>,
    #[serde(skip)]
    pub pre_commit_error: Option<PreCommitSseError>,
    /// Captured `message.id` (`msg_...`) from `message_start` for `--resume` `diagnostics.previous_message_id` chaining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

// --- Extended runtime configuration (optional, zero breakage to `SseStreamProcessor::new`) ---

#[derive(Clone, Debug, Default)]
pub struct SseProcessorConfig {
    pub native_handoff: bool,
    pub strict_passthrough: bool,
    pub panel_diagnostics: bool,
    pub tool_id_seed: Option<String>,
    pub origin_account_id: Option<CompactString>,
    pub persona_hide: Option<PersonaHideConfig>,
    pub persona_mask: Option<PersonaResponseMaskConfig>,
    pub max_buffer_bytes: Option<usize>,
    pub timed_out: bool,
    /// When > 0 (debug mode only), captures up to this many bytes of client-facing SSE output.
    pub max_response_capture_bytes: usize,
    /// When true in `SseMode::Realtime`, stages pre-commit non-substantive frames (`ping`,
    /// `message_start`) until the first substantive content/terminal frame arrives, and captures
    /// pre-commit `event: error` frames instead of emitting them to the downstream channel.
    pub defer_pre_commit_frames: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreCommitSseError {
    pub error_class: ErrorClass,
    pub error_type: CompactString,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
    /// Unlike an inferred `retryable: false`, this also forbids repair and account failover.
    pub retry_veto: bool,
}

struct ParsedFrameMeta<'a> {
    event_name: Option<&'a str>,
    data_payload: Option<String>,
    is_comment_only: bool,
}

// SSE and serde_json both use the last matching field. Raw forwarding also
// exposes the earlier bytes, so ambiguous control envelopes must not pass.
fn check_caller_frame(frame: &str, meta: &ParsedFrameMeta<'_>) -> Result<(), ProtoError> {
    if frame
        .split('\r')
        .skip(1)
        .any(|s| !s.is_empty() && !s.starts_with('\n'))
    {
        return Err(ProtoError::MalformedSse(
            "ambiguous SSE line delimiter".into(),
        ));
    }
    if !meta.event_name.is_some_and(is_internal_event_name)
        && frame
            .lines()
            .filter_map(|s| s.strip_prefix("event:"))
            .any(|name| is_internal_event_name(name.trim()))
    {
        return Err(ProtoError::MalformedSse(
            "conflicting SSE control event names".into(),
        ));
    }
    if let Some(data) = meta.data_payload.as_deref()
        && data.trim_start().starts_with('{')
        && (data.contains(r"\u") || data.match_indices(r#""type""#).nth(1).is_some())
    {
        // Inspect just the discriminator. Nested content blocks commonly
        // have a type of their own and remain valid.
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            _kind: Option<serde::de::IgnoredAny>,
        }
        serde_json::from_str::<Envelope>(data)
            .map_err(|_| ProtoError::MalformedSse("ambiguous SSE event type".into()))?;
    }
    Ok(())
}

fn pre_commit_sse_error(err: CanonicalStreamError, retry_veto: bool) -> PreCommitSseError {
    let error_class = sse_error_class(&err);
    // The scheduler distinguishes CRAG's exact first-output timeout marker.
    let timeout = err.code.trim() == "timeout_error";
    PreCommitSseError {
        error_class,
        error_type: if timeout {
            err.code
        } else {
            err.code.trim().into()
        },
        message: if timeout {
            err.message
        } else {
            err.message.trim().to_owned()
        },
        status: err.status,
        retryable: err.retryable,
        retry_veto,
    }
}

fn serialize_sse_frame(event_type: &str, payload: &Value) -> Bytes {
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("event: {event_type}\ndata: {json}\n\n"))
}

struct StagedPreCommitFrame {
    bytes: Bytes,
    evictable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathRestoreBlockKind {
    Text,
    Thinking,
    ToolUse,
}

type BadRequestMapper = Box<
    dyn FnOnce(
            CanonicalStreamError,
        )
            -> std::pin::Pin<Box<dyn Future<Output = Option<CanonicalStreamError>> + Send>>
        + Send
        + Sync,
>;

/// Single-pass streaming SSE state machine with bounded channel backpressure.
pub struct SseStreamProcessor {
    preserve_public_fields: bool,
    warned_invalid_data: bool,
    bad_request_mapper: Option<BadRequestMapper>,
    cc_identity: Option<std::sync::Arc<crate::cc_identity::CcIdentity>>,
    text_path_id_map: Option<std::sync::Arc<gateway_ir::AttemptIdMap>>,
    thinking_sig_cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    pinned_sig_snapshot: Option<std::sync::Arc<crate::thinking_sig_cipher::CipherSnapshot>>,
    recorded_thinking_response: bool,
    mode: SseMode,
    plan: SseTransformPlan,
    config: SseProcessorConfig,
    tx: mpsc::Sender<Bytes>,
    decoder: Utf8SseFrameDecoder,
    outcome: StreamOutcome,
    handoff: NativeHandoffState,
    tracker: AnthropicStreamTracker,
    keepalive: KeepaliveState,
    downstream_bytes_sent: u64,
    pending_verified: Vec<Bytes>,
    pending_verified_bytes: usize,
    pre_commit_staging: Vec<StagedPreCommitFrame>,
    pre_commit_staging_bytes: usize,
    pre_commit_error: Option<PreCommitSseError>,
    retry_veto: bool,
    upstream_headers: BTreeMap<String, String>,
    outbound_headers: Option<Value>,
    tool_indices: HashSet<usize>,
    tool_json: HashMap<usize, String>,
    thinking_sig_bufs: BTreeMap<usize, String>,
    saw_message_stop: bool,
    saw_error: bool,
    recovered_thinking_only: bool,
    path_restorers: BTreeMap<usize, gateway_ir::StreamingPathAndShaRestorer>,
    path_block_kinds: BTreeMap<usize, PathRestoreBlockKind>,
    path_tool_win_forward_slash: BTreeMap<usize, bool>,
    persona_maskers: BTreeMap<usize, PersonaTextStreamMasker>,
    persona_block_types: BTreeMap<usize, CompactString>,
    json_parse_count: usize,
    downstream_chunks_sent: u64,
    captured_response_buf: Vec<u8>,
    captured_response_total_bytes: usize,
    captured_response_truncated: bool,
}

impl SseStreamProcessor {
    pub fn new(mode: SseMode, plan: SseTransformPlan, tx: mpsc::Sender<Bytes>) -> Self {
        Self::with_config(mode, plan, SseProcessorConfig::default(), tx)
    }

    pub fn with_config(
        mode: SseMode,
        plan: SseTransformPlan,
        config: SseProcessorConfig,
        tx: mpsc::Sender<Bytes>,
    ) -> Self {
        let max_buf = config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
        let handoff = NativeHandoffState::new(config.native_handoff, config.strict_passthrough);
        Self {
            preserve_public_fields: false,
            warned_invalid_data: false,
            bad_request_mapper: None,
            mode,
            plan,
            config,
            tx,
            decoder: Utf8SseFrameDecoder::new(max_buf),
            cc_identity: None,
            text_path_id_map: None,
            thinking_sig_cipher: None,
            pinned_sig_snapshot: None,
            recorded_thinking_response: false,
            outcome: StreamOutcome::default(),
            handoff,
            tracker: AnthropicStreamTracker::default(),
            keepalive: KeepaliveState::default(),
            downstream_bytes_sent: 0,
            pending_verified: Vec::new(),
            pending_verified_bytes: 0,
            pre_commit_staging: Vec::new(),
            pre_commit_staging_bytes: 0,
            pre_commit_error: None,
            retry_veto: false,
            upstream_headers: BTreeMap::new(),
            outbound_headers: None,
            tool_indices: HashSet::new(),
            tool_json: HashMap::new(),
            thinking_sig_bufs: BTreeMap::new(),
            saw_message_stop: false,
            saw_error: false,
            recovered_thinking_only: false,
            path_restorers: BTreeMap::new(),
            path_block_kinds: BTreeMap::new(),
            path_tool_win_forward_slash: BTreeMap::new(),
            persona_maskers: BTreeMap::new(),
            persona_block_types: BTreeMap::new(),
            json_parse_count: 0,
            downstream_chunks_sent: 0,
            captured_response_buf: Vec::new(),
            captured_response_total_bytes: 0,
            captured_response_truncated: false,
        }
    }

    /// Native API endpoints can send comments, id/retry fields and empty events.
    /// Keep them behind the same commit and verification barriers as public data.
    pub fn with_public_sse_fields(mut self, enabled: bool) -> Self {
        self.preserve_public_fields = enabled;
        self
    }

    pub fn with_cc_identity(
        mut self,
        identity: Option<std::sync::Arc<crate::cc_identity::CcIdentity>>,
    ) -> Self {
        self.cc_identity = identity;
        self
    }

    pub fn with_text_path_id_map(
        mut self,
        id_map: Option<std::sync::Arc<gateway_ir::AttemptIdMap>>,
    ) -> Self {
        self.text_path_id_map = id_map.filter(|m| m.has_text_path_rewrites());
        self
    }

    pub fn with_thinking_sig_cipher(
        mut self,
        cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    ) -> Self {
        self.pinned_sig_snapshot = cipher.as_ref().map(|c| c.pin_stream_snapshot());
        self.thinking_sig_cipher = cipher;
        self
    }

    #[inline]
    fn sig_cipher_active(&self) -> bool {
        self.pinned_sig_snapshot
            .as_ref()
            .is_some_and(|s| s.effective_enabled)
    }

    fn flush_thinking_sig_entry(&mut self, idx: usize) -> Option<Bytes> {
        let sig = self.thinking_sig_bufs.remove(&idx)?;
        if sig.is_empty() {
            return None;
        }
        if let Some(acct) = self.config.origin_account_id.as_deref() {
            crate::wire::anthropic::record_anthropic_signature_owner(&sig, acct);
        }
        let snap = self.pinned_sig_snapshot.as_deref()?;
        if !snap.effective_enabled {
            return None;
        }
        let cipher = self.thinking_sig_cipher.as_deref()?;
        let enc = cipher.encrypt_outbound_with_snapshot(
            snap,
            &sig,
            gateway_ir::VendorProto::Anthropic,
            self.config.origin_account_id.as_deref(),
            true,
        );
        Some(serialize_sse_frame(
            "content_block_delta",
            &serde_json::json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {
                    "type": "signature_delta",
                    "signature": enc,
                }
            }),
        ))
    }

    fn drain_all_thinking_sig_entries(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.thinking_sig_bufs.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_thinking_sig_entry(idx) {
                out.push(frame);
            }
        }
        out
    }

    async fn send_downstream(&mut self, chunk: Bytes) -> Result<(), ProtoError> {
        let cap = self.config.max_response_capture_bytes;
        if cap > 0 {
            self.captured_response_total_bytes = self
                .captured_response_total_bytes
                .saturating_add(chunk.len());
            if !self.captured_response_truncated {
                let room = cap.saturating_sub(self.captured_response_buf.len());
                if chunk.len() <= room {
                    self.captured_response_buf.extend_from_slice(&chunk);
                } else {
                    if room > 0 {
                        self.captured_response_buf.extend_from_slice(&chunk[..room]);
                    }
                    self.captured_response_truncated = true;
                }
            }
        }
        let len = chunk.len() as u64;
        self.tx
            .send(chunk)
            .await
            .map_err(|_| ProtoError::DownstreamClosed)?;
        self.downstream_bytes_sent = self.downstream_bytes_sent.saturating_add(len);
        self.downstream_chunks_sent = self.downstream_chunks_sent.saturating_add(1);
        Ok(())
    }

    pub fn downstream_bytes_sent(&self) -> u64 {
        self.downstream_bytes_sent
    }

    pub fn take_captured_response(&mut self) -> Option<CapturedSseResponse> {
        if self.config.max_response_capture_bytes == 0 {
            return None;
        }
        let buf = std::mem::take(&mut self.captured_response_buf);
        let mut valid_len = buf.len();
        while valid_len > 0 && std::str::from_utf8(&buf[..valid_len]).is_err() {
            if buf.len().saturating_sub(valid_len) >= 4 {
                break;
            }
            valid_len -= 1;
        }
        let body = if valid_len == buf.len() || std::str::from_utf8(&buf[..valid_len]).is_ok() {
            String::from_utf8_lossy(&buf[..valid_len]).into_owned()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };
        Some(CapturedSseResponse {
            body,
            bytes: self.captured_response_total_bytes,
            truncated: self.captured_response_truncated,
        })
    }

    pub fn mode(&self) -> SseMode {
        self.mode
    }

    pub fn plan(&self) -> &SseTransformPlan {
        &self.plan
    }

    pub fn upstream_headers(&self) -> &BTreeMap<String, String> {
        &self.upstream_headers
    }

    pub fn outbound_headers(&self) -> Option<&Value> {
        self.outbound_headers.as_ref()
    }

    pub fn is_committed(&self) -> bool {
        self.outcome.committed
    }

    /// Map the first committed bad request before emission, keeping its original
    /// provider fields for accounting. Pre-commit errors go to the retry loop.
    pub fn set_bad_request_mapper<F, Fut>(&mut self, mapper: F)
    where
        F: FnOnce(CanonicalStreamError) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<CanonicalStreamError>> + Send + 'static,
    {
        self.bad_request_mapper = Some(Box::new(move |err| Box::pin(mapper(err))));
    }

    pub fn take_pre_commit_error(&mut self) -> Option<PreCommitSseError> {
        self.pre_commit_error.take()
    }

    pub fn retry_veto(&self) -> bool {
        self.retry_veto
    }

    pub fn recovered_thinking_only(&self) -> bool {
        self.recovered_thinking_only
    }

    /// Number of JSON parses performed across the entire stream (0 for RawFastPath deltas!).
    pub fn json_parse_count(&self) -> usize {
        self.json_parse_count
    }

    /// Number of downstream SSE chunks actually delivered through `tx`.
    pub fn downstream_chunks_sent(&self) -> u64 {
        self.downstream_chunks_sent
    }

    /// Emit a keepalive chunk directly through the bounded channel if not in-frame and not done.
    pub async fn emit_keepalive(
        &mut self,
        protocol: &str,
        user_agent: &str,
    ) -> Result<bool, ProtoError> {
        if self.keepalive.done || self.keepalive.in_frame {
            return Ok(false);
        }
        let Some(chunk) = self.keepalive.resolve_chunk(protocol, user_agent) else {
            return Ok(false);
        };
        self.send_downstream(chunk).await?;
        Ok(true)
    }

    /// Process an incoming raw byte chunk from upstream (arbitrary chunk boundaries, UTF-8 safe).
    pub async fn push_chunk(&mut self, chunk: &[u8]) -> Result<(), ProtoError> {
        let frames = self.decoder.push(chunk)?;
        for frame in frames {
            self.process_frame(frame).await?;
        }
        Ok(())
    }

    fn can_forward_public_fragment(&self) -> bool {
        self.preserve_public_fields
            && self.mode == SseMode::Realtime
            && self.outcome.committed
            && !self.saw_error
            && !self.config.native_handoff
            && self.cc_identity.is_none()
            && !self.sig_cipher_active()
            && !self.has_delta_transforms()
    }

    /// Last write after transport failure. Never finalize, recover, or infer usage.
    pub async fn flush_truncated_public_prefix(&mut self) -> Result<(), ProtoError> {
        if self.can_forward_public_fragment()
            && !self.saw_message_stop
            && let Some(tail) = self.decoder.finish()
            && is_public_type_prefix(&tail)
        {
            self.send_downstream(tail).await?;
        }
        Ok(())
    }

    /// Finalize the stream, flush any trailing frame, verify `native_handoff_v1` / `provider_result_v2`,
    /// run `recoverThinkingOnlyMaxTokens` or `stream-truncation` recovery if needed, and return `StreamOutcome`.
    pub async fn finish(mut self) -> Result<StreamOutcome, ProtoError> {
        if let Some(trailing) = self.decoder.finish() {
            self.process_frame(trailing).await?;
        }
        self.outcome.has_incomplete_tool_use = self.has_incomplete_tool_use();
        // Forwarding an untyped fragment is not evidence of completion. Preserve
        // incomplete-stream accounting instead of synthesizing success at EOF.
        if self.warned_invalid_data && !self.saw_message_stop && !self.saw_error {
            return Err(ProtoError::MalformedSse(
                "stream ended after invalid data without a terminal event".to_owned(),
            ));
        }

        // Flush any buffered virtual-path / persona-mask tails if stream didn't emit message_stop/error.
        if !self.saw_message_stop && !self.saw_error {
            if !self.path_restorers.is_empty() {
                let tail_frames = self.flush_all_path_restorers();
                for f in tail_frames {
                    self.emit_public_frame(f, false, false).await?;
                }
            }
            if !self.persona_maskers.is_empty() {
                let tail_frames = self.flush_all_persona_maskers();
                for f in tail_frames {
                    self.emit_public_frame(f, false, false).await?;
                }
            }
            let sig_frames = self.drain_all_thinking_sig_entries();
            for f in sig_frames {
                self.emit_public_frame(f, true, false).await?;
            }
        }

        // Check `recoverThinkingOnlyMaxTokens` before native handoff failure or truncation.
        let recoverable_thinking_only = !self.config.strict_passthrough
            && self
                .handoff
                .provider_result()
                .is_some_and(is_recoverable_thinking_only);

        if recoverable_thinking_only {
            let facts = self.handoff.provider_result().unwrap().clone();
            if self.mode == SseMode::Verified && !self.pending_verified.is_empty() {
                let buffered = std::mem::take(&mut self.pending_verified);
                self.pending_verified_bytes = 0;
                for frame in buffered {
                    self.send_downstream(frame).await?;
                }
                self.outcome.committed = true;
            } else if self.mode == SseMode::Realtime
                && self.config.defer_pre_commit_frames
                && !self.outcome.committed
                && !self.pre_commit_staging.is_empty()
            {
                let staged = std::mem::take(&mut self.pre_commit_staging);
                self.pre_commit_staging_bytes = 0;
                let frames: Vec<Bytes> = staged.into_iter().map(|f| f.bytes).collect();
                self.flush_coalesced_frames(frames, None).await?;
                self.outcome.committed = true;
            }
            if let Some(recovery_bytes) = build_recovered_thinking_only_sse_frames(
                &facts,
                self.outcome.committed && self.tracker.has_started(),
                self.tracker.open_indices(),
            ) {
                let sig_frames = self.drain_all_thinking_sig_entries();
                for f in sig_frames {
                    self.send_downstream(f).await?;
                }
                self.send_downstream(recovery_bytes).await?;
                self.outcome.committed = true;
                self.outcome.terminal_verified = true;
                self.outcome.stop_reason = Some(CompactString::const_new("max_tokens"));
                self.outcome.usage = self.handoff.authoritative_usage();
                self.outcome.outbound_headers = self.outbound_headers.take();
                self.outcome.captured_response = self.take_captured_response();
                self.outcome.pre_commit_error = self.pre_commit_error.take();
                self.recovered_thinking_only = true;
                return Ok(self.outcome);
            }
        }

        // Native handoff validation.
        if self.config.native_handoff {
            let all_tool_inputs_valid = self.tool_json.values().all(|raw| {
                if raw.is_empty() {
                    return true;
                }
                serde_json::from_str::<Value>(raw)
                    .map(|v| v.is_object())
                    .unwrap_or(false)
            });
            let handoff_res = self.handoff.validate_stream_completion(
                self.saw_message_stop,
                !self.tool_indices.is_empty(),
                all_tool_inputs_valid,
                !self.tracker.open_indices().is_empty(),
            );
            match handoff_res {
                Ok(true) => {
                    self.outcome.terminal_verified = true;
                }
                Ok(false) => {
                    self.outcome.terminal_verified = false;
                    if let Some(err_body) = self.handoff.error_body() {
                        self.outcome.error_class = Some(error_class_from_sse_error(&err_body));
                        if self.outcome.committed && !self.saw_error {
                            let frame = serialize_sse_frame("error", &err_body);
                            self.send_downstream(frame).await?;
                        }
                    } else {
                        self.outcome.error_class = Some(ErrorClass::Server5xx);
                    }
                }
                Err(err) => {
                    if !self.outcome.committed {
                        return Err(err);
                    }
                    self.outcome.terminal_verified = false;
                    self.outcome.error_class = Some(ErrorClass::Server5xx);
                    if !self.saw_error {
                        let frame = serialize_sse_frame(
                            "error",
                            &serde_json::json!({
                                "type": "error",
                                "error": {
                                    "type": "api_error",
                                    "message": err.to_string(),
                                }
                            }),
                        );
                        self.send_downstream(frame).await?;
                    }
                }
            }
        } else {
            self.outcome.terminal_verified = self.saw_message_stop && !self.saw_error;
        }

        // Verified mode: flush buffered frames ONLY when terminal_verified succeeded.
        if self.mode == SseMode::Verified {
            if self.outcome.terminal_verified && !self.saw_error {
                let buffered = std::mem::take(&mut self.pending_verified);
                self.pending_verified_bytes = 0;
                for frame in buffered {
                    self.send_downstream(frame).await?;
                }
                self.outcome.committed = true;
            } else {
                // Drop buffered output cleanly so caller can failover without corrupting client.
                self.pending_verified.clear();
                self.pending_verified_bytes = 0;
            }
        } else if self.config.defer_pre_commit_frames
            && !self.outcome.committed
            && !self.saw_error
            && self.saw_message_stop
        {
            let staged = std::mem::take(&mut self.pre_commit_staging);
            self.pre_commit_staging_bytes = 0;
            let frames: Vec<Bytes> = staged.into_iter().map(|f| f.bytes).collect();
            self.flush_coalesced_frames(frames, None).await?;
            self.outcome.committed = true;
        } else if self.config.defer_pre_commit_frames && !self.outcome.committed {
            self.pre_commit_staging.clear();
            self.pre_commit_staging_bytes = 0;
        } else if self.outcome.committed && !self.saw_message_stop && !self.saw_error {
            // Realtime stream-truncation recovery:
            // - Non-native-handoff, non-timeout, closable block (None | text | tool_use) -> max_tokens
            // - Open thinking block or timeout -> retryable rate_limit_error
            let recoverable = !self.config.native_handoff && !self.config.timed_out;
            if recoverable {
                if let Some(closing) = self.tracker.closing_events() {
                    self.send_downstream(closing).await?;
                    self.outcome.stop_reason = Some(CompactString::const_new("max_tokens"));
                } else {
                    // Thinking block open — cannot synthesize signature, emit retryable 429 error.
                    let err_frame = build_retryable_truncation_error();
                    self.send_downstream(err_frame).await?;
                    self.outcome.error_class = Some(ErrorClass::RateLimit429);
                }
            } else if self.config.timed_out {
                let err_frame = build_retryable_truncation_error();
                self.send_downstream(err_frame).await?;
                self.outcome.error_class = Some(ErrorClass::Timeout);
            }
        }

        // Populate authoritative usage & stop_reason from native handoff or observed events.
        let auth_usage = self.handoff.authoritative_usage();
        if auth_usage != TokenUsage::default() {
            if auth_usage.input_tokens > 0 || self.outcome.usage.input_tokens == 0 {
                self.outcome.usage.input_tokens = auth_usage.input_tokens;
            }
            if auth_usage.output_tokens > 0 || self.outcome.usage.output_tokens == 0 {
                self.outcome.usage.output_tokens = auth_usage.output_tokens;
            }
            if auth_usage.cache_read_input_tokens > 0
                || self.outcome.usage.cache_read_input_tokens == 0
            {
                self.outcome.usage.cache_read_input_tokens = auth_usage.cache_read_input_tokens;
            }
            if auth_usage.cache_creation_input_tokens > 0
                || self.outcome.usage.cache_creation_input_tokens == 0
            {
                self.outcome.usage.cache_creation_input_tokens =
                    auth_usage.cache_creation_input_tokens;
            }
        }
        if self.outcome.stop_reason.is_none() {
            self.outcome.stop_reason = self.handoff.authoritative_stop_reason();
        }
        self.outcome.outbound_headers = self.outbound_headers.take();
        self.outcome.captured_response = self.take_captured_response();
        self.outcome.pre_commit_error = self.pre_commit_error.take();

        Ok(self.outcome)
    }

    // `tool_json` stays empty on the raw fast path, so nothing is parsed there.
    fn has_incomplete_tool_use(&self) -> bool {
        self.tool_indices
            .iter()
            .any(|idx| self.tracker.open_indices().contains(idx))
            || self.tool_json.values().any(|raw| {
                !raw.trim().is_empty()
                    && serde_json::from_str::<serde::de::IgnoredAny>(raw).is_err()
            })
    }

    fn has_delta_transforms(&self) -> bool {
        let plan_modifies_deltas = match &self.plan {
            SseTransformPlan::RawFastPath => false,
            SseTransformPlan::StatefulTransform(opts) => {
                !opts.tool_name_restore.is_empty()
                    || !opts.tool_id_restore.is_empty()
                    || opts.strip_slot_markers
            }
        };
        plan_modifies_deltas
            || self.config.tool_id_seed.is_some()
            || self.text_path_id_map.is_some()
            || self
                .config
                .persona_hide
                .as_ref()
                .is_some_and(PersonaHideConfig::is_active)
            || self.config.persona_mask.is_some()
    }

    async fn process_frame(&mut self, raw_frame: Bytes) -> Result<(), ProtoError> {
        let frame_str = std::str::from_utf8(&raw_frame)
            .map_err(|e| ProtoError::MalformedSse(format!("invalid UTF-8 in SSE frame: {e}")))?;
        let frame_str = if self.preserve_public_fields {
            frame_str.strip_prefix('\u{feff}').unwrap_or(frame_str)
        } else {
            frame_str
        };
        let meta = inspect_frame_text(frame_str);
        if self.preserve_public_fields {
            check_caller_frame(frame_str, &meta)?;
        }

        if self.preserve_public_fields
            && meta.data_payload.as_deref().is_none_or(|data| {
                let data = data.trim();
                data.is_empty() || data == "[DONE]"
            })
        {
            if meta.event_name.is_some_and(is_internal_event_name) {
                return Ok(());
            }
            return self.emit_public_frame(raw_frame, false, false).await;
        }

        if meta.is_comment_only {
            // Comment / keepalive line: pass through in Realtime if already committed, never commit.
            if self.mode == SseMode::Realtime && self.outcome.committed {
                self.send_downstream(raw_frame).await?;
            }
            return Ok(());
        }

        let Some(data_str) = meta.data_payload else {
            return Ok(());
        };
        let trimmed_data = data_str.trim();
        if trimmed_data.is_empty() || trimmed_data == "[DONE]" {
            return Ok(());
        }

        // --- ZERO-JSON-PARSE RAW FAST PATH for `content_block_delta` & `ping` ---
        // A public-looking event name alone cannot rule out an internal or error
        // payload on a caller endpoint. Inspect its JSON before releasing it.
        if !self.preserve_public_fields && !self.has_delta_transforms() {
            if meta.event_name == Some("ping") {
                return self.emit_public_frame(raw_frame, false, true).await;
            }
            let sig_cipher_active = self.sig_cipher_active();
            let needs_sig_track = (self.config.origin_account_id.is_some() || sig_cipher_active)
                && (frame_str.contains("\"signature_delta\"")
                    || (sig_cipher_active && frame_str.contains("\\u")));
            if meta.event_name == Some("content_block_delta")
                && !needs_sig_track
                && (!self.config.native_handoff || self.tool_indices.is_empty())
            {
                return self.emit_public_frame(raw_frame, true, false).await;
            }
        }

        // --- SINGLE-PASS JSON PARSE (at most 1 parse per frame!) ---
        self.json_parse_count += 1;
        let mut event: Value = match serde_json::from_str(trimmed_data) {
            Ok(event) => event,
            Err(_)
                if self.can_forward_public_fragment()
                && only_unknown_public_events(frame_str)
                // Malformed typed envelopes cannot be classified safely. Escaped
                // JSON keys may conceal a reserved type or an error.
                && !trimmed_data.contains(r#""type""#)
                && !trimmed_data.contains(r#""error""#)
                && !trimmed_data.contains(r"\u") =>
            {
                if !self.warned_invalid_data {
                    self.warned_invalid_data = true;
                    tracing::warn!(
                        bytes = raw_frame.len(),
                        "unparseable public SSE data after commit"
                    );
                }
                // No lifecycle or accounting transition. Later frames still go
                // through the normal usage, refusal and terminal checks.
                return self.send_downstream(raw_frame).await;
            }
            Err(e) => return Err(ProtoError::MalformedSse(format!("malformed SSE JSON: {e}"))),
        };

        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .or(meta.event_name)
            .unwrap_or("")
            .to_owned();

        // 1. Intercept and strip internal frames (NEVER forwarded downstream).
        if meta.event_name.is_some_and(is_internal_event_name)
            || is_internal_event_name(&event_type)
        {
            match event_type.as_str() {
                "kin_provider_result" => {
                    self.handoff.observe_result(&event);
                    if let Some(u) = event.get("usage") {
                        self.merge_observed_token_usage(u);
                    }
                }
                "kin_outbound_headers" => {
                    self.outbound_headers = Some(event);
                }
                "response_headers" => {
                    self.retry_veto |= anthropic_response_headers_veto(&event);
                    if let Some(hdrs) = event.get("headers").and_then(Value::as_object) {
                        if let Some(pr_hdr) =
                            hdrs.get("x-kin-provider-result").and_then(Value::as_str)
                        {
                            self.handoff.observe_header_value(pr_hdr);
                        }
                        let allowed = extract_official_response_headers_from_json(hdrs);
                        self.upstream_headers.extend(allowed);
                    }
                }
                _ => {
                    if meta.event_name == Some("kin_provider_result") {
                        self.handoff.observe_result(&event);
                        if let Some(u) = event.get("usage") {
                            self.merge_observed_token_usage(u);
                        }
                    } else if meta.event_name == Some("kin_outbound_headers") {
                        self.outbound_headers = Some(event);
                    }
                }
            }
            return Ok(());
        }

        let mut mapped_bad_request = false;
        let mut sig_start_cleared = false;
        let mut suppress_sig_delta = false;
        let mut sig_stop_idx: Option<usize> = None;
        let mut sig_flush_all = false;
        let sig_cipher_active = self.sig_cipher_active();
        // 2. Observe lifecycle, usage, tool accumulation, and native handoff facts.
        match event_type.as_str() {
            "message_start" => {
                if let Some(msg) = event.get("message") {
                    if let Some(msg_id) = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.outcome.message_id = Some(msg_id.to_owned());
                    }
                    self.handoff.observe_message_fields(
                        msg.get("id").and_then(Value::as_str),
                        msg.get("model").and_then(Value::as_str),
                        msg.get("stop_reason").and_then(Value::as_str),
                        msg.get("stop_sequence").and_then(Value::as_str),
                        msg.get("usage"),
                    );
                    if let Some(cat) = msg
                        .get("stop_details")
                        .and_then(|sd| sd.get("category"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.outcome.stop_details_category = Some(CompactString::from(cat));
                    }
                    if let Some(u) = msg.get("usage") {
                        self.merge_observed_token_usage(u);
                    }
                }
                if (self.config.origin_account_id.is_some() || sig_cipher_active)
                    && let Some(content_arr) = event
                        .get_mut("message")
                        .and_then(Value::as_object_mut)
                        .and_then(|m| m.get_mut("content"))
                        .and_then(Value::as_array_mut)
                {
                    for (idx, cb_val) in content_arr.iter_mut().enumerate() {
                        let Some(cb) = cb_val.as_object_mut() else {
                            continue;
                        };
                        let cb_type = cb
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if cb_type == "tool_use" {
                            self.tool_indices.insert(idx);
                            self.tool_json.entry(idx).or_default();
                        }
                        if sig_cipher_active
                            && let (Some(cipher), Some(snap)) = (
                                self.thinking_sig_cipher.as_deref(),
                                self.pinned_sig_snapshot.as_deref(),
                            )
                        {
                            match cb_type.as_str() {
                                "thinking" => {
                                    cipher.record_outbound_thinking_block_with_snapshot(
                                        snap,
                                        &mut self.recorded_thinking_response,
                                    );
                                }
                                "redacted_thinking" => {
                                    cipher.record_outbound_redacted_thinking_block_with_snapshot(
                                        snap,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if cb_type == "thinking" {
                            let sig = cb
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if sig_cipher_active && !sig.is_empty() {
                                cb.insert("signature".to_owned(), Value::String(String::new()));
                                sig_start_cleared = true;
                            }
                            self.thinking_sig_bufs.insert(idx, sig);
                        }
                        if let Some(ref acct) = self.config.origin_account_id {
                            match cb_type.as_str() {
                                "redacted_thinking" => {
                                    if let Some(data) = cb
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            data,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                                    if let Some(sig) = cb
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            sig,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "advisor_tool_result" | "advisor_redacted_result" => {
                                    crate::wire::anthropic::record_advisor_block_owner(
                                        &Value::Object(cb.clone()),
                                        acct.as_str(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "content_block_start" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    if let Some(cb) = event
                        .get_mut("content_block")
                        .and_then(Value::as_object_mut)
                    {
                        let cb_type = cb
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if cb_type == "tool_use" {
                            self.tool_indices.insert(idx);
                            self.tool_json.insert(idx, String::new());
                        }
                        if sig_cipher_active
                            && let (Some(cipher), Some(snap)) = (
                                self.thinking_sig_cipher.as_deref(),
                                self.pinned_sig_snapshot.as_deref(),
                            )
                        {
                            match cb_type.as_str() {
                                "thinking" => {
                                    cipher.record_outbound_thinking_block_with_snapshot(
                                        snap,
                                        &mut self.recorded_thinking_response,
                                    );
                                }
                                "redacted_thinking" => {
                                    cipher.record_outbound_redacted_thinking_block_with_snapshot(
                                        snap,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if cb_type == "thinking"
                            && (self.config.origin_account_id.is_some() || sig_cipher_active)
                        {
                            let sig = cb
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if sig_cipher_active && !sig.is_empty() {
                                cb.insert("signature".to_owned(), Value::String(String::new()));
                                sig_start_cleared = true;
                            }
                            self.thinking_sig_bufs.insert(idx, sig);
                        }
                        if let Some(ref acct) = self.config.origin_account_id {
                            match cb_type.as_str() {
                                "redacted_thinking" => {
                                    if let Some(data) = cb
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            data,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                                    if let Some(sig) = cb
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            sig,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "advisor_tool_result" | "advisor_redacted_result" => {
                                    crate::wire::anthropic::record_advisor_block_owner(
                                        event.get("content_block").unwrap_or(&Value::Null),
                                        acct.as_str(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "content_block_delta" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    let delta_type = event
                        .get("delta")
                        .and_then(|d| d.get("type"))
                        .and_then(Value::as_str);
                    if self.tool_indices.contains(&idx) && delta_type == Some("input_json_delta") {
                        if let Some(partial) = event
                            .get("delta")
                            .and_then(|d| d.get("partial_json"))
                            .and_then(Value::as_str)
                        {
                            self.tool_json.entry(idx).or_default().push_str(partial);
                        }
                    } else if (self.config.origin_account_id.is_some() || sig_cipher_active)
                        && delta_type == Some("signature_delta")
                    {
                        if let Some(sig_part) = event
                            .get("delta")
                            .and_then(|d| d.get("signature"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.thinking_sig_bufs
                                .entry(idx)
                                .or_default()
                                .push_str(sig_part);
                        }
                        if sig_cipher_active {
                            suppress_sig_delta = true;
                        }
                    }
                }
            }
            "content_block_stop" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    sig_stop_idx = Some(idx);
                }
            }
            "message_delta" => {
                sig_flush_all = true;
                let stop_reason = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str);
                let stop_seq = event
                    .get("delta")
                    .and_then(|d| d.get("stop_sequence"))
                    .and_then(Value::as_str);
                self.handoff.observe_message_fields(
                    None,
                    None,
                    stop_reason,
                    stop_seq,
                    event.get("usage"),
                );
                if let Some(sr) = stop_reason {
                    self.outcome.stop_reason = Some(CompactString::from(sr));
                }
                if let Some(cat) = event
                    .get("delta")
                    .and_then(|d| d.get("stop_details"))
                    .and_then(|sd| sd.get("category"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.outcome.stop_details_category = Some(CompactString::from(cat));
                }
                if let Some(u) = event.get("usage") {
                    self.merge_observed_token_usage(u);
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                sig_flush_all = true;
            }
            "error" => {
                self.saw_error = true;
                self.handoff.observe_error(&event);
                self.retry_veto |= anthropic_retry_veto(&event);
                let err = anthropic_sse_error(&event);
                self.outcome.error_class = Some(sse_error_class(&err));
                self.outcome.error_status = Some(err.status);
                self.outcome.error_type = Some(err.code.clone());
                self.outcome.error_message = Some(err.message.clone());
                if self.config.defer_pre_commit_frames
                    && !self.outcome.committed
                    && (self.mode == SseMode::Realtime || err.status == 400)
                {
                    self.pre_commit_error = Some(pre_commit_sse_error(err, self.retry_veto));
                    self.pre_commit_staging.clear();
                    self.pre_commit_staging_bytes = 0;
                    return Ok(());
                }
                if err.status == 400
                    && let Some(mapper) = self.bad_request_mapper.take()
                    && let Some(client) = mapper(err).await
                {
                    event = serde_json::json!({"type":"error", "error":{
                        "type":"invalid_request_error", "code":client.code, "status":client.status, "message":client.message,
                    }});
                    mapped_bad_request = true;
                }
            }
            _ => {}
        }

        // 3. Apply single-pass stateful output transforms in-place.
        let mut modified = mapped_bad_request || sig_start_cleared;
        let mut extra_prefix_frames: Vec<Bytes> = Vec::new();
        let mut suppress_frame = suppress_sig_delta;

        if let SseTransformPlan::StatefulTransform(ref opts) = self.plan {
            if !opts.tool_name_restore.is_empty() {
                modified |= restore_tool_names_in_event(&mut event, &opts.tool_name_restore);
            }
            if !opts.tool_id_restore.is_empty() || self.config.tool_id_seed.is_some() {
                modified |= restore_tool_ids_in_event(
                    &mut event,
                    self.config.tool_id_seed.as_deref(),
                    (!opts.tool_id_restore.is_empty()).then_some(&opts.tool_id_restore),
                );
            }
            if !mapped_bad_request && opts.remap_errors && event_type == "error" {
                let remapped = remap_sse_error_event_in_place(
                    &mut event,
                    self.tracker.has_started(),
                    self.config.strict_passthrough,
                    self.config.panel_diagnostics,
                );
                if remapped {
                    modified = true;
                    self.outcome.error_class = Some(error_class_from_sse_error(&event));
                    let (err_ty, err_msg) = extract_sse_error_parts(&event);
                    self.outcome.error_type = err_ty;
                    self.outcome.error_message = err_msg;
                }
            }
        } else if self.config.tool_id_seed.is_some() {
            modified |=
                restore_tool_ids_in_event(&mut event, self.config.tool_id_seed.as_deref(), None);
        }

        if let Some(ref hide_cfg) = self.config.persona_hide {
            if hide_cfg.is_active() {
                modified |= hide_persona_usage_in_event(&mut event, hide_cfg);
            }
        }

        if self.text_path_id_map.is_some() {
            let (m, sup, extras) = self.apply_text_path_restore_to_event(&event_type, &mut event);
            modified |= m;
            suppress_frame |= sup;
            extra_prefix_frames.extend(extras);
        }

        if !suppress_frame && self.config.persona_mask.is_some() {
            let (m, sup, extras) = self.apply_persona_mask_to_event(&event_type, &mut event);
            modified |= m;
            suppress_frame |= sup;
            extra_prefix_frames.extend(extras);
        }

        if let Some(identity) = &self.cc_identity {
            modified |= identity.restore_event(&event_type, &mut event);
        }

        // Flush buffered thinking signatures AFTER path-restore and persona-mask tails so
        // `thinking_delta` always precedes the encrypted `signature_delta`.
        if let Some(idx) = sig_stop_idx {
            if let Some(sig_frame) = self.flush_thinking_sig_entry(idx) {
                extra_prefix_frames.push(sig_frame);
            }
        }
        if sig_flush_all {
            extra_prefix_frames.extend(self.drain_all_thinking_sig_entries());
        }

        // 4. Update stream tracker & keepalive state.
        self.tracker.observe_event(&event);
        self.keepalive.observe_event(&event);

        // 5. Emit any flushed persona tail frames before the current frame.
        for extra in extra_prefix_frames {
            self.emit_public_frame(extra, true, false).await?;
        }
        if suppress_frame {
            return Ok(());
        }

        // 6. Emit the frame (re-serialize ONCE only if modified; otherwise forward raw bytes!).
        let commit_eligible = is_business_commit_event_name(&event_type);
        let evictable = !commit_eligible && event_type == "ping";
        let out_bytes = if modified {
            serialize_sse_frame(&event_type, &event)
        } else {
            raw_frame
        };
        self.emit_public_frame(out_bytes, commit_eligible, evictable)
            .await
    }

    fn merge_observed_token_usage(&mut self, u: &Value) {
        if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.input_tokens == 0 {
                self.outcome.usage.input_tokens = v;
            }
        }
        if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.output_tokens == 0 {
                self.outcome.usage.output_tokens = v;
            }
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.cache_read_input_tokens == 0 {
                self.outcome.usage.cache_read_input_tokens = v;
            }
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.cache_creation_input_tokens == 0 {
                self.outcome.usage.cache_creation_input_tokens = v;
            }
        }
        if let Some(cc) = u.get("cache_creation").and_then(Value::as_object) {
            if let Some(v) = cc.get("ephemeral_5m_input_tokens").and_then(Value::as_u64) {
                if v > 0 || self.outcome.cache_creation_5m_tokens.is_none() {
                    self.outcome.cache_creation_5m_tokens = Some(v);
                }
            }
            if let Some(v) = cc.get("ephemeral_1h_input_tokens").and_then(Value::as_u64) {
                if v > 0 || self.outcome.cache_creation_1h_tokens.is_none() {
                    self.outcome.cache_creation_1h_tokens = Some(v);
                }
            }
        }
        if let Some(st) = u
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.outcome.service_tier = Some(CompactString::from(st));
        }
        if let Some(iters) = u.get("iterations").and_then(Value::as_array) {
            if !iters.is_empty() {
                self.outcome.usage_iterations = Some(iters.clone());
            }
        }
        if let Some(ws) = u
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64)
        {
            self.outcome.web_search_requests = self
                .outcome
                .web_search_requests
                .max(ws.min(u32::MAX as u64) as u32);
        }
    }

    /// Coalesce buffered pre-commit / verified frames into a single bounded channel
    /// send so large frame counts never deadlock an un-polled downstream `mpsc::Receiver`.
    async fn flush_coalesced_frames(
        &mut self,
        frames: Vec<Bytes>,
        trailing: Option<Bytes>,
    ) -> Result<(), ProtoError> {
        let total_len: usize = frames
            .iter()
            .map(Bytes::len)
            .sum::<usize>()
            .saturating_add(trailing.as_ref().map_or(0, Bytes::len));
        if total_len == 0 {
            return Ok(());
        }
        let mut combined = BytesMut::with_capacity(total_len);
        for prev in frames {
            combined.extend_from_slice(&prev);
        }
        if let Some(tail) = trailing {
            combined.extend_from_slice(&tail);
        }
        self.send_downstream(combined.freeze()).await
    }

    async fn emit_public_frame(
        &mut self,
        frame: Bytes,
        commit_eligible: bool,
        evictable: bool,
    ) -> Result<(), ProtoError> {
        match self.mode {
            SseMode::Realtime => {
                if self.config.defer_pre_commit_frames && !self.outcome.committed {
                    if !commit_eligible {
                        const MAX_PRE_COMMIT_STAGING_PINGS: usize = 4;
                        let max_buf = self.config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
                        let evictable = evictable && !self.preserve_public_fields;
                        if evictable {
                            while self
                                .pre_commit_staging
                                .iter()
                                .filter(|f| f.evictable)
                                .count()
                                >= MAX_PRE_COMMIT_STAGING_PINGS
                            {
                                let Some(idx) =
                                    self.pre_commit_staging.iter().position(|f| f.evictable)
                                else {
                                    break;
                                };
                                let dropped = self.pre_commit_staging.remove(idx);
                                self.pre_commit_staging_bytes = self
                                    .pre_commit_staging_bytes
                                    .saturating_sub(dropped.bytes.len());
                            }
                        }
                        while self.pre_commit_staging_bytes.saturating_add(frame.len()) > max_buf {
                            let Some(idx) =
                                self.pre_commit_staging.iter().position(|f| f.evictable)
                            else {
                                break;
                            };
                            let dropped = self.pre_commit_staging.remove(idx);
                            self.pre_commit_staging_bytes = self
                                .pre_commit_staging_bytes
                                .saturating_sub(dropped.bytes.len());
                        }
                        if self.pre_commit_staging_bytes.saturating_add(frame.len()) > max_buf {
                            if evictable {
                                return Ok(());
                            }
                            return Err(ProtoError::BufferLimitExceeded(max_buf));
                        }
                        self.pre_commit_staging_bytes += frame.len();
                        self.pre_commit_staging.push(StagedPreCommitFrame {
                            bytes: frame,
                            evictable,
                        });
                        return Ok(());
                    }
                    let staged = std::mem::take(&mut self.pre_commit_staging);
                    self.pre_commit_staging_bytes = 0;
                    let frames: Vec<Bytes> = staged.into_iter().map(|prev| prev.bytes).collect();
                    self.flush_coalesced_frames(frames, Some(frame)).await?;
                    self.outcome.committed = true;
                    return Ok(());
                }
                if commit_eligible {
                    self.outcome.committed = true;
                }
                self.send_downstream(frame).await?;
                Ok(())
            }
            SseMode::Verified => {
                let max_buf = self.config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
                if self.pending_verified_bytes.saturating_add(frame.len()) > max_buf {
                    return Err(ProtoError::BufferLimitExceeded(max_buf));
                }
                self.pending_verified_bytes += frame.len();
                self.pending_verified.push(frame);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
