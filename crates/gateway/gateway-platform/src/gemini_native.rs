//! Gemini / CRAGGemini Native Builder (`GeminiNativeBuilder`) and symmetric upstream event decoder
//! (`GeminiUpstreamEventDecoder`).
//!
//! Enforces `#22` Rules 5 & 6 and `#29` contracts:
//! - Maps cleaned `Leading` directives to `systemInstruction.parts[]`, mid-turn `AfterItem`
//!   directives to `<system-reminder>` blocks in-turn, and `items[]` to strictly alternating
//!   `user`/`model` `contents[]`.
//! - `ToolResult` -> `functionResponse`: reverse-resolves non-empty `"name"` via `call_id -> name`
//!   map, forces `"response"` to be a JSON Object (`{"result": text}` / `{"error": text}`), and
//!   emits embedded media attachments as sibling `inlineData` parts in the same `user` turn.
//! - Places `Thinking` first in `model` turns, maps `thinkingBudget` (Gemini 2.5) vs
//!   `thinkingLevel` (Gemini 3.x/4.x), strips dummy `"skip_thought_signature_validator"` markers,
//!   and only forwards same-origin `VendorProto::Gemini` `thoughtSignature`s.
//! - Enforces the 3 CRAGGemini key allowlists (`TOP`, `PART`, `TOOL`), omits `tools` when
//!   `ToolChoice::None`, injects `body.model`, attaches `system_prompt_mode` (`"official_full"` |
//!   `"zero"`), and guards `max_acp_prompt_text_bytes` on `CRAGGemini` `/internal/v1/messages`.
//! - `GeminiUpstreamEventDecoder` decodes both SSE `data: {...}` frames and incremental JSON Array
//!   `[{...}, {...}]` streams, normalizes `usageMetadata` with `input_tokens = promptTokenCount -
//!   cachedContentTokenCount` (`#22` Rule 6), and fails closed in `finish()` if `finishReason`
//!   was missing.

mod acp_budget;

#[cfg(test)]
use acp_budget::measure_acp_prompt_text_bytes;
pub use acp_budget::{
    AcpPromptOverflowPolicy, DEFAULT_MAX_ACP_OOM_TEXT_BYTES, DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES,
};

use crate::google_interactions::{
    GoogleAiPlanConfig, GoogleAiPlanSystemPromptMode, GoogleInteractionsPayload,
};
use crate::{BuildError, DecodeError, OutboundRequest, PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, AttemptIdMap, CanonicalStreamError, DirectiveOrigin, DirectivePos, FlatBlock,
    FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage, MediaKind, MediaSource,
    ReminderWrapper, SealedBlob, SlotContext, SystemDirective, TargetChannel, ThinkingMode,
    ToolChoice, VendorProto, VendorSignature,
};
use gateway_proto::{PersonaHideConfig, PersonaResponseMaskConfig};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static GEMINI_RESPONSE_ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub enum GeminiPromptPayload<'a> {
    Crag(&'a GeminiNativePayload),
    Plan(&'a GoogleAiPlanConfig, &'a GoogleInteractionsPayload),
}

// Keep part numbering identical in the builder and audit even when the draft includes
// empty envelopes, official harness blocks or mid-turn reminders.
fn rendered_directives(
    draft: &AttemptDraft,
    is_crag: bool,
) -> impl Iterator<Item = (usize, &SystemDirective)> {
    draft
        .directives()
        .iter()
        .enumerate()
        .filter(move |(_, dir)| {
            if is_crag && matches!(dir.origin, DirectiveOrigin::OfficialHarness(_)) {
                return false;
            }
            let (_, inner) = ReminderWrapper::detect_and_unwrap(dir.text.trim());
            !inner.trim().is_empty()
        })
}

/// The shared request is the pre-pool, pre-WAF parse of all inbound wire formats. It retains
/// caller directives even when placement has since moved them to contents or stripped them.
pub fn build_gemini_persona_mask_audit(
    draft: &AttemptDraft,
    payload: GeminiPromptPayload<'_>,
) -> (Option<PersonaHideConfig>, Option<PersonaResponseMaskConfig>) {
    if draft.gateway_injected_system_indices.is_empty()
        && matches!(payload, GeminiPromptPayload::Crag(_))
    {
        return (None, None);
    }
    prompt_sources(draft, payload).finish(&draft.id_map, None)
}

#[derive(Default)]
struct PromptSources {
    caller_texts: HashSet<String>,
    caller_chars: usize,
    injected: Vec<String>,
    // Only leading system parts pass through the kernel's system rewriter.
    parts: Vec<(String, bool)>,
}

fn prompt_sources(draft: &AttemptDraft, payload: GeminiPromptPayload<'_>) -> PromptSources {
    let mut crag_parts = match payload {
        GeminiPromptPayload::Plan(..) => None,
        GeminiPromptPayload::Crag(body) => Some(
            body.system_instruction
                .as_ref()
                .and_then(|sys| sys.get("parts"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        ),
    };
    let mut caller_texts: HashSet<_> = draft
        .shared_base()
        .directives
        .iter()
        .map(|dir| {
            draft
                .id_map
                .restore_mapped_text_cow(dir.text.trim())
                .into_owned()
        })
        .collect();
    let mut injected_texts = Vec::new();
    let mut parts = Vec::new();
    let mut caller_chars = 0;
    let mut replaced = false;
    if let GeminiPromptPayload::Plan(cfg, body) = payload {
        replaced = cfg.system_prompt_mode == GoogleAiPlanSystemPromptMode::Override;
        if let Some(text) = plan_injection(cfg, body.system_instruction.as_deref()) {
            injected_texts.push(text.to_owned());
        }
    }
    for (index, dir) in rendered_directives(draft, crag_parts.is_some()) {
        // Override removes every leading source, even if the new text contains an old one.
        if replaced && dir.position == DirectivePos::Leading {
            continue;
        }
        // ACP trimming rewrites parts in place. It can shorten multiple parts in one
        // pass, so consume one final part for every emitted leading directive.
        let wire = match (&mut crag_parts, dir.position) {
            (Some(parts), DirectivePos::Leading) => parts
                .next()
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim(),
            _ => dir.text.trim(),
        };
        if wire.is_empty() {
            continue;
        }
        // Responses have placeholders restored before masking. Usage, in contrast, is
        // measured on the exact redacted text that reached the provider.
        let injected = draft.gateway_injected_system_indices.contains(&index);
        if crag_parts.is_some() && dir.position == DirectivePos::Leading {
            parts.push((wire.to_owned(), injected));
        } else if injected {
            if let GeminiPromptPayload::Plan(_, body) = payload
                && !body
                    .system_instruction
                    .as_deref()
                    .is_some_and(|system| system.contains(wire))
            {
                continue;
            }
            injected_texts.push(wire.to_owned());
        } else {
            caller_chars += wire.encode_utf16().count();
            caller_texts.insert(draft.id_map.restore_mapped_text_cow(wire).into_owned());
        }
    }
    // Placement wraps relocated caller system text in its own first-turn item.
    for item in draft.items().iter().take_while(|item| item.turn_index == 0) {
        if item.is_system_context
            && let FlatBlock::Text { text, .. } = &item.block
            && let Some((_, body)) = text.split_once('\n')
            && let Some((body, _)) = body.rsplit_once('\n')
        {
            caller_chars += body.encode_utf16().count();
            caller_texts.insert(draft.id_map.restore_mapped_text_cow(body).into_owned());
        }
    }
    PromptSources {
        caller_texts,
        caller_chars,
        injected: injected_texts,
        parts,
    }
}

#[derive(Deserialize)]
struct KernelPromptReport {
    v: u8,
    segments: Vec<String>,
    caller: String,
    steps: u8,
}

impl PromptSources {
    fn retained_parts<'a>(
        &'a self,
        report: Option<&'a KernelPromptReport>,
    ) -> Vec<(&'a str, bool)> {
        let Some(report) = report else {
            return self
                .parts
                .iter()
                .map(|(text, injected)| (text.as_str(), *injected))
                .collect();
        };
        let intact = self
            .parts
            .iter()
            .try_fold(report.caller.as_str(), |rest, (text, _)| {
                rest.trim_start().strip_prefix(text.as_str())
            });
        if intact.is_some_and(|rest| rest.trim().is_empty()) {
            return self.retained_parts(None);
        }
        // Reserve caller copies first: an operator prefix can be removed while an equal
        // string survives inside a caller directive. Never count that occurrence twice.
        let mut retained = Vec::new();
        let mut remaining = report.caller.as_str();
        let mut pending = Vec::new();
        for (part, injected) in &self.parts {
            if *injected {
                pending.push(part.as_str());
            } else if let Some((before, after)) = remaining.split_once(part.as_str()) {
                retain_operator_parts(&mut retained, &pending, before);
                pending.clear();
                retained.push((part.as_str(), false));
                remaining = after;
            } else {
                // A transformed caller block has no reliable boundary. Only credit
                // intact operator copies and keep the caller protected for matching.
                remaining = report.caller.as_str();
                return self
                    .parts
                    .iter()
                    .filter_map(|(text, injected)| {
                        if !*injected {
                            return remaining.contains(text).then_some((text.as_str(), false));
                        }
                        if self.caller_texts.iter().any(|caller| caller.contains(text)) {
                            return None;
                        }
                        let (_, after) = remaining.split_once(text.as_str())?;
                        remaining = after;
                        Some((text.as_str(), true))
                    })
                    .collect();
            }
        }
        retain_operator_parts(&mut retained, &pending, remaining);
        retained
    }

    fn finish(
        &self,
        ids: &AttemptIdMap,
        report: Option<&KernelPromptReport>,
    ) -> (Option<PersonaHideConfig>, Option<PersonaResponseMaskConfig>) {
        let mut caller_texts = self.caller_texts.clone();
        let mut caller_chars = self.caller_chars;
        let mut injected_chars = 0;
        let mut targets = Vec::new();
        let mut inject = |wire: &str| {
            injected_chars += wire.encode_utf16().count();
            targets.push(ids.restore_mapped_text_cow(wire).into_owned());
        };
        for text in &self.injected {
            inject(text);
        }
        for (part, injected) in self.retained_parts(report) {
            if injected {
                inject(part);
            } else {
                caller_chars += part.encode_utf16().count();
                caller_texts.insert(ids.restore_mapped_text_cow(part).into_owned());
            }
        }
        let mut steps = 1;
        if let Some(report) = report {
            steps = usize::from(report.steps);
            for segment in &report.segments {
                inject(segment);
            }
            // The XML wrapper is paid for once. Its inner text can also be echoed alone.
            for segment in &report.segments {
                for section in segment.split("</") {
                    let Some((_, tag_body)) = section.rsplit_once('<') else {
                        continue;
                    };
                    if let Some((_, inner)) = tag_body.split_once('>')
                        && !inner.trim().is_empty()
                    {
                        targets.push(ids.restore_mapped_text_cow(inner.trim()).into_owned());
                    }
                }
            }
        }
        finish_prompt_audit(
            &targets,
            &caller_texts,
            injected_chars * steps,
            caller_chars * steps,
        )
    }
}

fn retain_operator_parts<'a>(out: &mut Vec<(&'a str, bool)>, parts: &[&'a str], wire: &'a str) {
    if parts.is_empty() || wire.trim().is_empty() {
        return;
    }
    // Only operator directives lie between these two known caller boundaries. Keep
    // the kernel's actual text even when it removed lines or escaped XML tags.
    let mut remaining = wire;
    for part in parts {
        if let Some((before, after)) = remaining.split_once(part) {
            if !before.trim().is_empty() {
                out.push((before.trim(), true));
            }
            out.push((part, true));
            remaining = after;
        }
    }
    if !remaining.trim().is_empty() {
        out.push((remaining.trim(), true));
    }
}

fn plan_injection<'a>(cfg: &'a GoogleAiPlanConfig, system: Option<&str>) -> Option<&'a str> {
    use GoogleAiPlanSystemPromptMode::{Append, Override, Passthrough, Prepend};
    let text = cfg.system_prompt_text.trim();
    let system = system?;
    let retained = match cfg.system_prompt_mode {
        Passthrough => false,
        Override => system == text,
        Prepend => system.starts_with(text),
        Append => system.ends_with(text),
    };
    (retained && !text.is_empty()).then_some(text)
}

pub fn native_plan_prompt_audit(
    cfg: &GoogleAiPlanConfig,
    incoming: Option<&str>,
) -> (Option<PersonaHideConfig>, Option<PersonaResponseMaskConfig>) {
    let system = cfg.apply_system_prompt_rewrite(incoming);
    let Some(text) = plan_injection(cfg, system.as_deref()) else {
        return (None, None);
    };
    let caller = incoming.unwrap_or_default().trim();
    let caller_chars = if cfg.system_prompt_mode == GoogleAiPlanSystemPromptMode::Override {
        0
    } else {
        caller.encode_utf16().count()
    };
    finish_prompt_audit(
        &[text.to_owned()],
        &HashSet::from([caller.to_owned()]),
        text.encode_utf16().count(),
        caller_chars,
    )
}

fn finish_prompt_audit(
    injected_texts: &[String],
    caller_texts: &HashSet<String>,
    injected_chars: usize,
    caller_chars: usize,
) -> (Option<PersonaHideConfig>, Option<PersonaResponseMaskConfig>) {
    let estimate = |chars: usize| {
        (chars as f64 / crate::cc_native::PERSONA_HIDE_TOKEN_CHAR_DIVISOR).floor() as u64
    };
    let tokens = estimate(injected_chars);
    // Gemini implicitly caches the prefix. The shared deduction falls back to uncached
    // input on cold turns and caps the deduction at the cache size on warm turns.
    let hide = (tokens > 0).then(|| PersonaHideConfig {
        official: tokens,
        cache_hide: tokens,
        cache_read_only: true,
        min_input_tokens: estimate(caller_chars),
        ..Default::default()
    });
    let mask = PersonaResponseMaskConfig::build(injected_texts, caller_texts, "", false);
    (hide, mask)
}

/// Generates a unique opaque 22-char base64url Gemini `responseId` fallback
/// (matching official Gemini `responseId` shape; never static `"msg_gemini"`).
fn generate_gemini_response_id() -> String {
    const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    let seq = GEMINI_RESPONSE_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    let hi = splitmix64(nanos ^ (pid << 32) ^ seq.wrapping_mul(0x517c_c1b7_2722_0a95));
    let lo = splitmix64(hi ^ seq ^ 0xa076_1d64_78bd_642f);
    let mut raw = [0u8; 16];
    raw[..8].copy_from_slice(&hi.to_be_bytes());
    raw[8..].copy_from_slice(&lo.to_be_bytes());
    let mut out = String::with_capacity(22);
    for chunk in raw.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(URL_SAFE[((n >> 18) & 0x3f) as usize] as char);
        out.push(URL_SAFE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(URL_SAFE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(URL_SAFE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

const VALID_CRAG_ASPECT_RATIOS: &[&str] = &[
    "1:1", "1:4", "4:1", "1:8", "8:1", "3:4", "4:3", "9:16", "16:9", "2:3", "3:2", "4:5", "5:4",
    "21:9",
];

const VALID_CRAG_IMAGE_SIZES: &[&str] = &["1K", "2K", "4K"];

/// Dummy placeholder signature used by third-party shims that MUST be stripped before upstream send.
pub const DUMMY_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

const ALLOWED_TOP_KEYS: &[&str] = &[
    "model",
    "contents",
    "systemInstruction",
    "tools",
    "toolConfig",
    "generationConfig",
    "response_format",
    "safetySettings",
    "cachedContent",
];

const ALLOWED_PART_KEYS: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
];

const ALLOWED_PART_KEYS_CRAG_LEGACY: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
    "videoMetadata",
    "mediaResolution",
];

/// Native Gemini / Google AI Plan and agy 1.6.1-capable CRAGGemini accept these Part-level media
/// hints. An older CRAGGemini worker uses the published 0.6.64 subset in
/// [`ALLOWED_PART_KEYS_CRAG_LEGACY`].
const ALLOWED_PART_KEYS_NATIVE: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
    "videoMetadata",
    "mediaResolution",
    "documentMetadata",
    "spreadsheetMetadata",
    "audioMetadata",
    "mediaProcessing",
];

const ALLOWED_PART_KEYS_MEDIA_OPTIONS: &[&str] = ALLOWED_PART_KEYS_NATIVE;

const ALLOWED_TOOL_KEYS: &[&str] = &[
    "functionDeclarations",
    "googleSearch",
    "googleSearchRetrieval",
    "urlContext",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiNativePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<Value>,
    pub contents: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<Value>,
    /// Canonical OpenAI-style `response_format` (`json_object` / `json_schema`) emitted ONLY on
    /// `TargetChannel::GeminiCrag` so `craggemini` compiles structured-output constraints into
    /// Layer ② `static_system` (`_meta.antigravity.systemPrompt.append`) across all inbound
    /// protocols (Gemini `generationConfig`, OpenAI Chat, OpenAI Responses, Anthropic).
    #[serde(rename = "response_format", skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_settings: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<String>,
}

/// Builder policy configuration for [`GeminiNativeBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeminiNativeBuilderConfig {
    pub max_acp_prompt_text_bytes: usize,
    /// Explicit admin `routing.gemini.acp_overrides.max_acp_prompt_text_bytes`; wins over the
    /// legacy `acp_policy` / `acp_spec` value carried in `extra_fields`.
    pub admin_max_acp_prompt_text_bytes: Option<usize>,
    pub max_oom_text_bytes: usize,
    pub prompt_overflow_policy: AcpPromptOverflowPolicy,
    /// When `true` on `TargetChannel::GeminiCrag`, automatically appends `{"googleSearch": {}}`
    /// (deduplicated) to every non-compact request unless the caller disables tools or forces
    /// a specific function call.
    pub default_google_search: bool,
}

impl Default for GeminiNativeBuilderConfig {
    fn default() -> Self {
        Self {
            max_acp_prompt_text_bytes: DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES,
            admin_max_acp_prompt_text_bytes: None,
            max_oom_text_bytes: DEFAULT_MAX_ACP_OOM_TEXT_BYTES,
            prompt_overflow_policy: AcpPromptOverflowPolicy::Truncate,
            default_google_search: false,
        }
    }
}

/// SSOT reader for `routing.gemini.default_google_search` (matches Node `routing-config.mjs`).
/// Defaults to `true`.
pub fn resolve_gemini_default_google_search(routing: &Value) -> bool {
    let root = routing
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing);
    root.get("gemini")
        .and_then(Value::as_object)
        .and_then(|gem| {
            gem.get("default_google_search")
                .or_else(|| gem.get("defaultGoogleSearch"))
        })
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

#[derive(Clone, Debug, Default)]
pub struct GeminiNativeBuilder {
    config: GeminiNativeBuilderConfig,
}

impl GeminiNativeBuilder {
    pub fn new(config: GeminiNativeBuilderConfig) -> Self {
        Self { config }
    }

    pub fn with_default_google_search(mut self, enabled: bool) -> Self {
        self.config.default_google_search = enabled;
        self
    }

    /// Applies admin `routing.gemini.acp_overrides`: `max_acp_prompt_text_bytes` replaces the
    /// builder ceiling as configured, and `reject` overrides `truncate`. Without `acp_overrides`
    /// the builder is left untouched.
    pub fn with_routing_acp_overrides(mut self, routing: &Value) -> Self {
        let root = routing
            .get("routing")
            .filter(|v| v.is_object())
            .unwrap_or(routing);
        let Some(overrides) = root.get("gemini").and_then(|g| g.get("acp_overrides")) else {
            return self;
        };
        if let Some(max) = overrides
            .get("max_acp_prompt_text_bytes")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
        {
            self.config.max_acp_prompt_text_bytes = max as usize;
            self.config.admin_max_acp_prompt_text_bytes = Some(max as usize);
        }
        if overrides
            .get("prompt_overflow_policy")
            .and_then(Value::as_str)
            == Some("reject")
        {
            self.config.prompt_overflow_policy = AcpPromptOverflowPolicy::Reject;
        }
        self
    }

    /// Creates a builder with an explicit byte ceiling enforced under [`AcpPromptOverflowPolicy::Reject`].
    pub fn with_max_acp_prompt_text_bytes(max_bytes: usize) -> Self {
        Self {
            config: GeminiNativeBuilderConfig {
                max_acp_prompt_text_bytes: max_bytes,
                admin_max_acp_prompt_text_bytes: None,
                max_oom_text_bytes: DEFAULT_MAX_ACP_OOM_TEXT_BYTES.max(max_bytes),
                prompt_overflow_policy: AcpPromptOverflowPolicy::Reject,
                default_google_search: false,
            },
        }
    }
}

impl PlatformBuilder for GeminiNativeBuilder {
    type NativePayload = GeminiNativePayload;

    fn builder_name(&self) -> &'static str {
        "gemini_crag_native"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let is_crag = ctx.channel == TargetChannel::GeminiCrag;
        let preserve_signatures = is_crag && draft.preserve_thinking_signatures;
        let raw_model = ctx
            .model_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| draft.effective_model());
        let (base_model, implied_effort) = normalize_gemini_model_and_effort(raw_model);
        if base_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "target Gemini model name must not be empty".to_owned(),
            ));
        }

        let system_prompt_mode = resolve_system_prompt_mode(draft, ctx);

        // 1. Leading directives -> `systemInstruction.parts[]`; `AfterItem(idx)` -> mid-turn map
        let mut sys_parts: Vec<Value> = Vec::new();
        let mut mid_turn_reminders: HashMap<usize, Vec<String>> = HashMap::new();

        for (_, dir) in rendered_directives(draft, is_crag) {
            match dir.position {
                DirectivePos::Leading => {
                    let rendered = if dir.wrapper == ReminderWrapper::Plain {
                        dir.text.clone()
                    } else {
                        dir.wrapper.wrap_idempotent(&dir.text, false)
                    };
                    sys_parts.push(filter_allowed_keys(
                        json!({ "text": rendered }),
                        ALLOWED_PART_KEYS,
                    ));
                }
                DirectivePos::AfterItem(idx) => {
                    let wrapped = ReminderWrapper::wrap_bare_idempotent(&dir.text, false);
                    if !wrapped.trim().is_empty() {
                        mid_turn_reminders.entry(idx).or_default().push(wrapped);
                    }
                }
            }
        }

        // 2. Pre-index `call_id -> wire_tool_name` across all `ToolCall` items for `functionResponse`
        let wire_tool_name_limit = if is_crag {
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN
        } else {
            gateway_proto::wire::gemini::MAX_DIRECT_GEMINI_WIRE_TOOL_NAME_LEN
        };
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for item in draft.items() {
            if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
                let wire_name = gemini_wire_func_name_with_limit(
                    draft.id_map.to_upstream_tool_name(name.trim()),
                    wire_tool_name_limit,
                );
                if !call_id.trim().is_empty() && !wire_name.is_empty() {
                    call_id_to_name.insert(call_id.clone(), wire_name);
                }
            }
        }

        let is_responses_compact_route = draft
            .passthrough()
            .extra_fields
            .get("is_responses_compact_route")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let body_is_compact = draft
            .passthrough()
            .extra_fields
            .get("body_is_compact")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_compact = is_responses_compact_route
            || draft
                .passthrough()
                .extra_fields
                .get("is_compact")
                .and_then(Value::as_bool)
                .unwrap_or(false);

        // 3. Convert `items[]` into strictly alternating `"user"` / `"model"` `contents[]`
        let mut raw_turns: Vec<(String, Vec<Value>)> = Vec::new();
        let crag_supports_media_options_v1 = draft
            .passthrough()
            .extra_fields
            .get("native_media_options_v1")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let crag_media_options_runtime_ready = draft
            .passthrough()
            .extra_fields
            .get("native_media_options_runtime_ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let crag_supports_media_options =
            crag_supports_media_options_v1 && crag_media_options_runtime_ready;
        let crag_media_options_filter_reason = if !crag_supports_media_options_v1 {
            "kernel_capability_legacy_or_missing"
        } else if !crag_media_options_runtime_ready {
            "runtime_not_ready"
        } else {
            "none"
        };
        let part_keys = if is_crag && !crag_supports_media_options {
            ALLOWED_PART_KEYS_CRAG_LEGACY
        } else {
            ALLOWED_PART_KEYS_MEDIA_OPTIONS
        };
        let push_part = |turns: &mut Vec<(String, Vec<Value>)>, role: &str, part: Value| {
            if is_crag && !crag_supports_media_options {
                let dropped_fields: Vec<_> = [
                    "documentMetadata",
                    "spreadsheetMetadata",
                    "audioMetadata",
                    "mediaProcessing",
                ]
                .into_iter()
                .filter(|key| part.get(*key).is_some())
                .collect();
                if !dropped_fields.is_empty() {
                    tracing::info!(
                        target: "gateway_platform::gemini_media_options",
                        dropped_fields = ?dropped_fields,
                        reason = crag_media_options_filter_reason,
                        "CRAGGemini filtered unsupported part media options"
                    );
                }
            }
            let clean_part = filter_allowed_keys(part, part_keys);
            let Some(obj) = clean_part.as_object() else {
                return;
            };
            if obj.is_empty() {
                return;
            }
            if let Some((last_role, last_parts)) = turns.last_mut() {
                if last_role == role {
                    last_parts.push(clean_part);
                    return;
                }
            }
            turns.push((role.to_owned(), vec![clean_part]));
        };

        for (idx, item) in draft.items().iter().enumerate() {
            let wire_role = match item.role {
                FlatRole::User => "user",
                FlatRole::Assistant => "model",
            };

            match &item.block {
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    let valid_sig = if is_compact {
                        None
                    } else {
                        valid_gemini_signature_str(signature.as_ref(), ctx, preserve_signatures)
                    };
                    if !text.is_empty() || valid_sig.is_some() {
                        let mut part = Map::new();
                        part.insert("text".to_owned(), Value::String(text.clone()));
                        if let Some(sig) = valid_sig {
                            part.insert("thoughtSignature".to_owned(), Value::String(sig));
                        }
                        push_part(&mut raw_turns, wire_role, Value::Object(part));
                    }
                }
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(blob) = sealed {
                        if let SealedBlob::Opaque { proto, payload } = blob {
                            if *proto == VendorProto::OpenAiResponses {
                                if let Some((call_id, tool_name, args_obj)) =
                                    responses_builtin_opaque_to_gemini_call(payload)
                                {
                                    let mapped_name =
                                        draft.id_map.to_upstream_tool_name(&tool_name);
                                    let wire_name = gemini_wire_func_name_with_limit(
                                        mapped_name,
                                        wire_tool_name_limit,
                                    );
                                    if !wire_name.is_empty() {
                                        let mut fc = Map::new();
                                        fc.insert(
                                            "name".to_owned(),
                                            Value::String(wire_name.clone()),
                                        );
                                        fc.insert("args".to_owned(), args_obj);
                                        let clean_call_id = call_id.trim();
                                        if !clean_call_id.is_empty() {
                                            if !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                                clean_call_id,
                                            ) {
                                                let up_id =
                                                    draft.id_map.to_upstream_tool_id(clean_call_id);
                                                fc.insert(
                                                    "id".to_owned(),
                                                    Value::String(up_id.to_owned()),
                                                );
                                            }
                                            call_id_to_name.insert(call_id, wire_name);
                                        }
                                        push_part(
                                            &mut raw_turns,
                                            "model",
                                            json!({ "functionCall": Value::Object(fc) }),
                                        );
                                    }
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                                if let Some((call_id, fallback_name, output_text)) =
                                    responses_builtin_opaque_to_gemini_output(payload)
                                {
                                    let resolved_name = call_id_to_name
                                        .get(&call_id)
                                        .cloned()
                                        .unwrap_or_else(|| {
                                            gemini_wire_func_name_with_limit(
                                                draft.id_map.to_upstream_tool_name(&fallback_name),
                                                wire_tool_name_limit,
                                            )
                                        });
                                    let response_obj =
                                        build_function_response_object(&output_text, false, false);
                                    let mut fr = Map::new();
                                    fr.insert("name".to_owned(), Value::String(resolved_name));
                                    fr.insert("response".to_owned(), Value::Object(response_obj));
                                    let clean_call_id = call_id.trim();
                                    if !clean_call_id.is_empty()
                                        && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                            clean_call_id,
                                        )
                                    {
                                        let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                                        fr.insert("id".to_owned(), Value::String(up_id.to_owned()));
                                    }
                                    push_part(
                                        &mut raw_turns,
                                        "user",
                                        json!({ "functionResponse": Value::Object(fr) }),
                                    );
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            }
                            if let Some(obj) = payload.as_object() {
                                if obj.get("type").and_then(Value::as_str).is_some_and(
                                    gateway_proto::wire::openai_responses::is_compaction_block_type,
                                ) {
                                    if let Some(compaction_text) =
                                        gateway_proto::wire::openai_responses::extract_compaction_item_text(obj)
                                    {
                                        let trimmed = compaction_text.trim();
                                        if !trimmed.is_empty() {
                                            push_part(
                                                &mut raw_turns,
                                                wire_role,
                                                json!({ "text": trimmed }),
                                            );
                                        }
                                    }
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                        if matches!(
                            blob,
                            SealedBlob::AnthropicRedactedThinking { .. }
                                | SealedBlob::ResponsesEncryptedContent { .. }
                        ) {
                            // Foreign vendor sealed blobs cannot be sent to Gemini.
                            if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                for rem in reminders {
                                    push_part(&mut raw_turns, "user", json!({ "text": rem }));
                                }
                            }
                            continue;
                        }
                    }
                    if is_compact {
                        // Drop historical thinking blocks during compaction to save context tokens
                        // and avoid thought-signature / thinking-order validation errors.
                        if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                            for rem in reminders {
                                push_part(&mut raw_turns, "user", json!({ "text": rem }));
                            }
                        }
                        continue;
                    }
                    let valid_sig =
                        valid_gemini_signature_str(signature.as_ref(), ctx, preserve_signatures);
                    let drop_unverified_thought =
                        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                    if drop_unverified_thought && valid_sig.is_none() {
                        if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                            for rem in reminders {
                                push_part(&mut raw_turns, "user", json!({ "text": rem }));
                            }
                        }
                        continue;
                    }
                    let thought_text = text.as_deref().unwrap_or("");
                    if !thought_text.is_empty() || valid_sig.is_some() {
                        let mut part = Map::new();
                        part.insert("text".to_owned(), Value::String(thought_text.to_owned()));
                        part.insert("thought".to_owned(), Value::Bool(true));
                        if let Some(sig) = valid_sig {
                            part.insert("thoughtSignature".to_owned(), Value::String(sig));
                        }
                        push_part(&mut raw_turns, "model", Value::Object(part));
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    let mapped_name = draft.id_map.to_upstream_tool_name(name.trim());
                    let wire_name =
                        gemini_wire_func_name_with_limit(mapped_name, wire_tool_name_limit);
                    if !wire_name.is_empty() {
                        let args_obj = parse_tool_call_args_object(args_json, name, &draft.id_map);
                        let mut fc = Map::new();
                        fc.insert("name".to_owned(), Value::String(wire_name.clone()));
                        fc.insert("args".to_owned(), Value::Object(args_obj));
                        let clean_call_id = call_id.trim();
                        if !clean_call_id.is_empty() {
                            if !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                clean_call_id,
                            ) {
                                let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                                fc.insert("id".to_owned(), Value::String(up_id.to_owned()));
                            }
                            call_id_to_name.insert(call_id.clone(), wire_name);
                        }
                        let mut part = Map::new();
                        part.insert("functionCall".to_owned(), Value::Object(fc));
                        if !is_compact {
                            if let Some(sig) = valid_gemini_signature_str(
                                signature.as_ref(),
                                ctx,
                                preserve_signatures,
                            ) {
                                part.insert("thoughtSignature".to_owned(), Value::String(sig));
                            }
                        }
                        push_part(&mut raw_turns, "model", Value::Object(part));
                    }
                }
                FlatBlock::ToolResult {
                    call_id,
                    tool_name,
                    output_text,
                    attachments,
                    is_error,
                    ..
                } => {
                    // #22 Rule 5: Reverse-lookup non-empty `name` from `call_id -> name`, never empty!
                    let resolved_name = call_id_to_name
                        .get(call_id)
                        .cloned()
                        .or_else(|| {
                            tool_name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|n| {
                                    gemini_wire_func_name_with_limit(
                                        draft.id_map.to_upstream_tool_name(n),
                                        wire_tool_name_limit,
                                    )
                                })
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| "tool".to_owned());

                    let response_obj = build_function_response_object(
                        output_text,
                        *is_error,
                        !is_compact && !attachments.is_empty(),
                    );
                    let mut fr = Map::new();
                    fr.insert("name".to_owned(), Value::String(resolved_name));
                    fr.insert("response".to_owned(), Value::Object(response_obj));
                    let clean_call_id = call_id.trim();
                    if !clean_call_id.is_empty()
                        && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(clean_call_id)
                    {
                        let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                        fr.insert("id".to_owned(), Value::String(up_id.to_owned()));
                    }
                    if !is_compact {
                        let native_document_parts = attachments
                            .iter()
                            .filter(|media| is_native_document(media))
                            .filter_map(|media| media_to_gemini_part(media, is_crag))
                            .collect::<Vec<_>>();
                        if !native_document_parts.is_empty() {
                            fr.insert("parts".to_owned(), Value::Array(native_document_parts));
                        }
                    }
                    push_part(
                        &mut raw_turns,
                        "user",
                        Value::Object({
                            let mut p = Map::new();
                            p.insert("functionResponse".to_owned(), Value::Object(fr));
                            p
                        }),
                    );

                    // Compact history omits attachment payloads. Native document attachments use
                    // the functionResponse.parts shape, while other media keeps its sibling shape.
                    if is_compact {
                        if !attachments.is_empty() {
                            push_part(
                                &mut raw_turns,
                                "user",
                                json!({ "text": "[omitted inline media during context compaction]" }),
                            );
                        }
                    } else {
                        for media in attachments {
                            if !is_native_document(media) {
                                if let Some(mpart) = media_to_gemini_part(media, is_crag) {
                                    push_part(&mut raw_turns, "user", mpart);
                                }
                            }
                        }
                    }
                }
                FlatBlock::Media(media) => {
                    if is_compact {
                        push_part(
                            &mut raw_turns,
                            wire_role,
                            json!({ "text": "[omitted inline media during context compaction]" }),
                        );
                    } else if let Some(mpart) = media_to_gemini_part(media, is_crag) {
                        push_part(&mut raw_turns, wire_role, mpart);
                    }
                }
                FlatBlock::InlineToolOp(_) => {}
            }

            if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                for rem in reminders {
                    push_part(&mut raw_turns, "user", json!({ "text": rem }));
                }
            }
        }

        // Flush any remaining mid-turn reminders
        for (_idx, reminders) in mid_turn_reminders {
            for rem in reminders {
                push_part(&mut raw_turns, "user", json!({ "text": rem }));
            }
        }

        // Remove empty turns, hoist `thought: true` first in `model` turns, and enforce user boundaries
        raw_turns.retain(|(_, parts)| !parts.is_empty());
        if raw_turns.is_empty() {
            return Err(BuildError::InvalidDraft(
                "Gemini contents cannot be empty after normalization".to_owned(),
            ));
        }

        for (role, parts) in &mut raw_turns {
            if role == "model" {
                ensure_thought_parts_first(parts);
            }
        }

        if raw_turns[0].0 == "model" {
            raw_turns.insert(
                0,
                (
                    "user".to_owned(),
                    vec![json!({ "text": "[Continuing from previous AI thoughts...]" })],
                ),
            );
        }

        if is_responses_compact_route && !body_is_compact {
            push_part(
                &mut raw_turns,
                "user",
                json!({ "text": gateway_proto::wire::openai_responses::DEFAULT_RESPONSES_COMPACT_PROMPT }),
            );
        } else if raw_turns.last().is_some_and(|(r, _)| r == "model")
            && (is_crag || draft.semantics().last_is_turn)
        {
            let tail_prompt = if is_compact {
                gateway_proto::wire::openai_responses::DEFAULT_RESPONSES_COMPACT_PROMPT
            } else {
                "Continue."
            };
            raw_turns.push(("user".to_owned(), vec![json!({ "text": tail_prompt })]));
        }

        let contents: Vec<Value> = raw_turns
            .into_iter()
            .map(|(role, parts)| json!({ "role": role, "parts": parts }))
            .collect();

        // 4. Tools & ToolConfig (omitting `tools` completely on compact turns or `ToolChoice::None`)
        let passthrough_mode_is_none = draft
            .passthrough()
            .extra_fields
            .get("toolConfig")
            .and_then(|tc| tc.get("functionCallingConfig"))
            .and_then(|fcc| fcc.get("mode"))
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("NONE"));
        let mode_is_none = is_compact
            || matches!(draft.tool_choice(), ToolChoice::None)
            || passthrough_mode_is_none;

        let (tools, tool_config) = if mode_is_none {
            let tc = if is_crag {
                None
            } else {
                Some(json!({ "functionCallingConfig": { "mode": "NONE" } }))
            };
            (None, tc)
        } else {
            let inject_default_google_search =
                is_crag && self.config.default_google_search && !forces_specific_tool(draft);
            let (built_tools, has_func_decls) =
                build_gemini_tools(draft, wire_tool_name_limit, inject_default_google_search);
            let built_tc = build_gemini_tool_config(draft, has_func_decls, wire_tool_name_limit);
            (built_tools, built_tc)
        };

        // 5. GenerationConfig, Structured Output Forwarding & Model-Generation Thinking Mapping
        let BuiltGeminiGenerationConfig {
            generation_config,
            response_format,
            enum_directive,
        } = build_gemini_generation_config(
            draft,
            &base_model,
            implied_effort.as_deref(),
            is_crag,
            is_compact,
        )?;
        if let Some(enum_dir) = enum_directive {
            sys_parts.push(filter_allowed_keys(
                json!({ "text": enum_dir }),
                ALLOWED_PART_KEYS,
            ));
        }
        let system_instruction = (!sys_parts.is_empty()).then(|| json!({ "parts": sys_parts }));

        let safety_settings = if is_crag {
            None
        } else {
            draft.passthrough().gemini_safety_settings.clone()
        };

        let cached_content = if is_crag || ctx.slot_switched || ctx.session_purified {
            None
        } else {
            draft
                .passthrough()
                .extra_fields
                .get("cachedContent")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };

        let mut payload = GeminiNativePayload {
            model: Some(base_model.clone()),
            system_instruction,
            contents,
            tools,
            tool_config,
            generation_config,
            response_format,
            safety_settings,
            cached_content,
        };

        // 6. Enforce ACP prompt byte guard on CRAGGemini channel (`truncate` default vs `reject` configurable)
        if is_crag {
            acp_budget::enforce_crag_acp_prompt_budget(
                &self.config,
                draft,
                is_compact,
                &mut payload,
            )?;
        }

        // 7. Serialize & filter top-level allowlist for CRAGGemini internal envelope
        let raw_body_val = serde_json::to_value(&payload)?;
        let filtered_body = filter_allowed_keys(raw_body_val, ALLOWED_TOP_KEYS);

        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));

        let (endpoint_path, transport_envelope) = if is_crag {
            headers.insert(
                "x-craggemini-wire-protocol",
                HeaderValue::from_static("gemini"),
            );
            if is_compact {
                headers.insert("x-craggemini-compact", HeaderValue::from_static("1"));
                headers.insert(
                    "x-craggemini-session-ephemeral",
                    HeaderValue::from_static("1"),
                );
            } else {
                headers.insert(
                    "x-craggemini-provider-result",
                    HeaderValue::from_static("1"),
                );
                if ctx.slot_switched {
                    headers.insert("x-craggemini-session-reset", HeaderValue::from_static("1"));
                }
            }
            let path = if is_responses_compact_route {
                if ctx.account_id.is_empty() {
                    CompactString::const_new("/internal/v1/responses/compact")
                } else {
                    CompactString::new(format!(
                        "/internal/v1/accounts/{}/responses/compact",
                        ctx.account_id
                    ))
                }
            } else if ctx.account_id.is_empty() {
                CompactString::const_new("/internal/v1/messages")
            } else {
                CompactString::new(format!("/internal/v1/accounts/{}/messages", ctx.account_id))
            };
            let extra = &draft.passthrough().extra_fields;
            let request_id = extra
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("req_gemini_flat");
            let supports_acp_admission_v1 = draft_supports_acp_admission_v1(draft);
            let supports_acp_custom_agent_v1 = draft_supports_acp_custom_agent_v1(draft);

            let mut env_obj = Map::new();
            env_obj.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
            env_obj.insert("stream".to_owned(), Value::Bool(true));
            // Emit `system_prompt_mode="zero"` when legacy non-ACP or when target `craggemini`
            // advertises `acp_custom_agent_v1` (routing zero-prompt traffic onto `agy acp --agent`).
            if system_prompt_mode == "zero"
                && (supports_acp_custom_agent_v1 || !supports_acp_admission_v1)
            {
                env_obj.insert(
                    "system_prompt_mode".to_owned(),
                    Value::String("zero".to_owned()),
                );
                if supports_acp_custom_agent_v1 {
                    env_obj.insert(
                        "custom_agent_profile".to_owned(),
                        Value::String(resolve_brand_neutral_custom_agent_profile(draft).to_owned()),
                    );
                }
            }
            if !is_compact {
                let explicit_continuation_conv_id = extra
                    .get("gemini_continuation_conversation_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_valid_gemini_conversation_id(s));
                let is_ephemeral_probe =
                    extra.get("is_ephemeral_probe").and_then(Value::as_bool) == Some(true);
                if let Some(conv_id) = explicit_continuation_conv_id {
                    if let Ok(hv) = HeaderValue::from_str(conv_id) {
                        headers.insert("x-craggemini-conversation-id", hv);
                    }
                    env_obj.insert(
                        "conversation_id".to_owned(),
                        Value::String(conv_id.to_owned()),
                    );
                } else if is_ephemeral_probe {
                    headers.insert(
                        "x-craggemini-session-ephemeral",
                        HeaderValue::from_static("1"),
                    );
                } else if let Some(session_seed) = draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        extra
                            .get("scheduler_session_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                {
                    let owner_scope = extra.get("owner_scope").and_then(Value::as_str);
                    let pool_id = extra.get("pool_id").and_then(Value::as_str);
                    let api_key_id = extra.get("api_key_id").and_then(Value::as_str);
                    let scoped_conv_id = derive_scoped_gemini_conversation_id_with_reset(
                        owner_scope,
                        pool_id,
                        api_key_id,
                        ctx.account_id.as_str(),
                        session_seed,
                        ctx.reset_generation,
                    );
                    if let Ok(hv) = HeaderValue::from_str(&scoped_conv_id) {
                        headers.insert("x-craggemini-conversation-id", hv);
                    }
                    env_obj.insert("conversation_id".to_owned(), Value::String(scoped_conv_id));
                }
            }
            if let Some(gp_obj) = extra
                .get("gateway_policy")
                .and_then(Value::as_object)
                .filter(|o| !o.is_empty())
            {
                env_obj.insert("gateway_policy".to_owned(), Value::Object(gp_obj.clone()));
            }
            env_obj.insert("body".to_owned(), filtered_body);
            (path, Some(Value::Object(env_obj)))
        } else {
            let action = if draft.facts().stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            let path = CompactString::new(format!("/v1beta/models/{base_model}:{action}"));
            (path, None)
        };

        // Ensure strongly-typed `payload` also matches `filtered_body`.
        let clean_payload: GeminiNativePayload = serde_json::from_value(
            transport_envelope
                .as_ref()
                .and_then(|env| env.get("body"))
                .cloned()
                .unwrap_or_else(|| serde_json::to_value(&payload).unwrap_or(Value::Null)),
        )?;

        Ok(OutboundRequest {
            payload: clean_payload,
            headers,
            endpoint_path,
            transport_envelope,
        })
    }
}

// ============================================================================
// Builder Helpers
// ============================================================================

fn extract_acp_admission_from_lookup<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Option<bool> {
    if let Some(v) = get("acp_admission_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_spec")
        .and_then(|s| s.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_admission_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_spec")
                    .and_then(|s| s.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("acp_admission_v1")))
    {
        return Some(true);
    }
    None
}

fn draft_supports_acp_admission_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    if let Some(flag) = extract_acp_admission_from_lookup(|k| extra.get(k)) {
        return flag;
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(obj) = root.as_object() {
                if let Some(flag) = extract_acp_admission_from_lookup(|k| obj.get(k)) {
                    return flag;
                }
            }
        }
    }
    false
}

fn extract_acp_custom_agent_from_lookup<'a>(
    get: impl Fn(&str) -> Option<&'a Value>,
) -> Option<bool> {
    if let Some(v) = get("acp_custom_agent_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_custom_agent_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_custom_agent_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some("acp_custom_agent_v1"))
        })
    {
        return Some(true);
    }
    None
}

fn draft_supports_acp_custom_agent_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| extra.get(k)) {
        return flag;
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(obj) = root.as_object() {
                if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| obj.get(k)) {
                    return flag;
                }
            }
        }
    }
    false
}

const DEFAULT_CUSTOM_AGENT_PROFILE: &str = "coding-agent";
/// Mirrors `gateway-sanitize::gemini_waf` (no crate edge); shared vectors:
/// `test/fixtures/gemini-custom-agent-profile-golden.json`.
const CUSTOM_AGENT_RESERVED_NAMES: &[&str] = &[
    "all",
    "default",
    "coordinator",
    "zero",
    "general",
    "software",
    "terminal",
    "shell",
    "coding",
];
const CUSTOM_AGENT_FORBIDDEN_TOKENS: &[&str] = &[
    "crag",
    "claude",
    "anthropic",
    "codex",
    "openai",
    "chatgpt",
    "gpt-",
    "gpt4",
    "gpt5",
    "cursor",
    "cline",
    "windsurf",
    "copilot",
    "aider",
    "deepseek",
    "kimi",
    "qwen",
    "minimax",
    "grok",
    "mistral",
    "llama",
    "workbuddy",
    "opencode",
    "openclaw",
    "roocode",
    "kilocode",
];

fn is_valid_custom_agent_profile(raw: &str) -> bool {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 64 {
        return false;
    }
    let bytes = slug.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return false;
    }
    if CUSTOM_AGENT_RESERVED_NAMES.contains(&slug) || slug.starts_with("coordinator-") {
        return false;
    }
    !CUSTOM_AGENT_FORBIDDEN_TOKENS
        .iter()
        .any(|tok| slug.contains(tok))
}

fn resolve_brand_neutral_custom_agent_profile(draft: &AttemptDraft) -> String {
    if let Some(raw) = draft
        .passthrough()
        .extra_fields
        .get("custom_agent_profile")
        .and_then(Value::as_str)
    {
        let slug = raw.trim();
        if is_valid_custom_agent_profile(slug) {
            return slug.to_owned();
        }
    }
    DEFAULT_CUSTOM_AGENT_PROFILE.to_owned()
}

fn is_zero_preset_str(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "zero"
            | "0"
            | "replace"
            | "zero-inject"
            | "zero_inject"
            | "0-inject"
            | "0inject"
            | "override"
    )
}

fn resolve_system_prompt_mode(draft: &AttemptDraft, ctx: &SlotContext) -> &'static str {
    if let Some(preset) = ctx
        .persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return if is_zero_preset_str(preset) {
            "zero"
        } else {
            "official_full"
        };
    }
    let extra = &draft.passthrough().extra_fields;
    if let Some(pool_mode) = extra.get("pool_prompt_mode").and_then(Value::as_str) {
        let lower = pool_mode.trim().to_ascii_lowercase();
        if is_zero_preset_str(&lower) {
            return "zero";
        }
        if matches!(lower.as_str(), "official" | "official_full") {
            return "official_full";
        }
    }
    if let Some(preset) = extra
        .get("craggemini_persona_preset")
        .or_else(|| extra.get("persona_preset"))
        .and_then(Value::as_str)
    {
        return if is_zero_preset_str(preset) {
            "zero"
        } else {
            "official_full"
        };
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            let preset = root
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_persona_preset")
                        .or_else(|| c.get("persona_preset"))
                })
                .or_else(|| root.get("craggemini_persona_preset"))
                .or_else(|| root.get("persona_preset"))
                .and_then(Value::as_str);
            if let Some(p) = preset {
                return if is_zero_preset_str(p) {
                    "zero"
                } else {
                    "official_full"
                };
            }
        }
    }
    "official_full"
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GeminiEffortSignal {
    Disabled,
    Auto,
    Level(&'static str),
    Budget(u32),
}

pub(crate) fn classify_gemini_effort(raw: &str) -> GeminiEffortSignal {
    let lower = raw.trim().to_ascii_lowercase();
    let norm = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    match norm {
        "none" | "off" | "disabled" | "0" => GeminiEffortSignal::Disabled,
        "auto" | "adaptive" => GeminiEffortSignal::Auto,
        "minimal" | "min" => GeminiEffortSignal::Level("minimal"),
        "low" => GeminiEffortSignal::Level("low"),
        "medium" | "med" => GeminiEffortSignal::Level("medium"),
        "high" => GeminiEffortSignal::Level("high"),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => {
            GeminiEffortSignal::Level("xhigh")
        }
        other => match other.parse::<i64>() {
            Ok(0) => GeminiEffortSignal::Disabled,
            Ok(b) if b > 0 => GeminiEffortSignal::Budget(b.min(u32::MAX as i64) as u32),
            // Negative budgets (including `-1` dynamic auto) and any unrecognized string fall back to `auto`.
            _ => GeminiEffortSignal::Auto,
        },
    }
}

pub(crate) fn is_non_thinking_gemini_model(model: &str) -> bool {
    let lower_model = model.trim().to_ascii_lowercase();
    lower_model.contains("-image")
        || lower_model.contains("imagen")
        || lower_model.contains("nano-banana")
        || lower_model.starts_with("gemini-1")
        || (lower_model.starts_with("gemini-2.0") && !lower_model.contains("thinking"))
}

/// Canonicalizes `gemini-4-helium` (alias) and case-insensitive `gemini-Helium` / `gemini-4-Helium`
/// variants (preserving any lowercase suffix such as `-high` / `-xhigh`) to canonical `gemini-helium*`.
pub fn canonicalize_gemini_helium_model(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "gemini-4-helium" {
        Some("gemini-helium".to_owned())
    } else if let Some(rest) = lower.strip_prefix("gemini-4-helium-") {
        (!rest.is_empty()).then(|| format!("gemini-helium-{rest}"))
    } else if lower == "gemini-helium" || lower.starts_with("gemini-helium-") {
        Some(lower)
    } else {
        None
    }
}

pub(crate) fn is_gemini_helium_model(lower_model: &str) -> bool {
    lower_model == "gemini-helium"
        || lower_model.starts_with("gemini-helium-")
        || lower_model == "gemini-4-helium"
        || lower_model.starts_with("gemini-4-helium-")
}

/// The model name a request for `raw` leaves the gateway with, and the thinking effort its spelling
/// asks for.
pub fn normalize_gemini_model_and_effort(raw: &str) -> (String, Option<String>) {
    let mut s = raw.trim();
    if s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"models/") {
        s = s[7..].trim();
    }
    if let Some(stripped) = s.strip_suffix("[1m]").or_else(|| s.strip_suffix("[1M]")) {
        s = stripped.trim();
    }
    let mut implied_effort = None;
    if let Some(open_paren) = s.rfind('(') {
        if s.ends_with(')') && open_paren > 0 {
            let stem = s[..open_paren].trim();
            let inner = s[open_paren + 1..s.len() - 1].trim();
            let is_google = stem.to_ascii_lowercase().starts_with("gemini-");
            let recognized = match classify_gemini_effort(inner) {
                GeminiEffortSignal::Disabled => Some("none".to_owned()),
                GeminiEffortSignal::Level(lvl) => Some(lvl.to_owned()),
                GeminiEffortSignal::Budget(b) => Some(b.to_string()),
                GeminiEffortSignal::Auto => {
                    let lower = inner.to_ascii_lowercase();
                    if matches!(lower.as_str(), "auto" | "adaptive" | "-1") || is_google {
                        Some("auto".to_owned())
                    } else {
                        None
                    }
                }
            };
            if let Some(eff) = recognized {
                implied_effort = Some(eff);
                s = stem;
            }
        }
    }
    if let Some(rest) = s
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("anti-"))
        .and_then(|_| s.get(5..))
    {
        if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            s = rest.trim();
        }
    }
    let normalized = canonicalize_gemini_helium_model(s).unwrap_or_else(|| s.to_owned());
    (normalized, implied_effort)
}

fn gemini_wire_func_name_with_limit(raw: &str, max_len: usize) -> String {
    gateway_proto::wire::gemini::make_gemini_wire_tool_name(raw, max_len, None)
}

fn valid_gemini_signature_str(
    sig: Option<&VendorSignature>,
    ctx: &SlotContext,
    preserve: bool,
) -> Option<String> {
    let signature = sig?;
    let trimmed = signature.raw_signature.trim();
    if signature.proto != VendorProto::Gemini
        || trimmed.is_empty()
        || gateway_proto::wire::gemini::is_forged_gemini_thought_signature(trimmed)
        || gateway_proto::wire::gemini::is_mock_thought_signature(trimmed)
    {
        return None;
    }
    if preserve {
        return Some(signature.raw_signature.clone());
    }
    if !signature.matches_account(VendorProto::Gemini, &ctx.account_id) {
        return None;
    }
    let require_known_owner =
        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
    if require_known_owner {
        let target_acct = ctx.account_id.trim();
        let owner = signature
            .origin_account_id
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty());
        if target_acct.is_empty() || owner != Some(target_acct) {
            return None;
        }
    }
    Some(trimmed.to_owned())
}

fn parse_tool_call_args_object(
    args_json: &str,
    client_tool_name: &str,
    id_map: &AttemptIdMap,
) -> Map<String, Value> {
    let trimmed = args_json.trim();
    if trimmed.is_empty() {
        return Map::new();
    }
    let parsed = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(obj)) => obj,
        Ok(other) => {
            let mut wrap = Map::new();
            wrap.insert("value".to_owned(), other);
            wrap
        }
        Err(_) => {
            let mut wrap = Map::new();
            wrap.insert("_raw".to_owned(), Value::String(trimmed.to_owned()));
            wrap
        }
    };

    let mut out = Map::with_capacity(parsed.len());
    for (k, v) in parsed {
        if v.as_str() == Some("[undefined]") {
            continue;
        }
        let mapped_k = id_map.to_upstream_tool_param(client_tool_name, &k);
        out.insert(mapped_k.to_owned(), clean_undefined_value(v, 0));
    }
    out
}

fn build_function_response_object(
    output_text: &str,
    is_error: bool,
    has_attachments: bool,
) -> Map<String, Value> {
    let cleaned = strip_illegal_ctrl(output_text);
    let trimmed = cleaned.trim();

    if !trimmed.is_empty() {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            let mut cleaned_obj = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if v.as_str() != Some("[undefined]") {
                    cleaned_obj.insert(k, clean_undefined_value(v, 0));
                }
            }
            if !cleaned_obj.is_empty() {
                if is_error && !cleaned_obj.contains_key("error") {
                    cleaned_obj.insert("is_error".to_owned(), Value::Bool(true));
                }
                return cleaned_obj;
            }
        }
    }

    let mut out = Map::new();
    if is_error {
        let msg = if trimmed.is_empty() {
            if has_attachments {
                "See attached media.".to_owned()
            } else {
                "Tool execution failed with no output.".to_owned()
            }
        } else {
            cleaned
        };
        out.insert("error".to_owned(), Value::String(msg));
    } else {
        let msg = if trimmed.is_empty() {
            if has_attachments {
                "See attached media.".to_owned()
            } else {
                "Command executed successfully.".to_owned()
            }
        } else {
            cleaned
        };
        out.insert("result".to_owned(), Value::String(msg));
    }
    out
}

fn strip_illegal_ctrl(s: &str) -> String {
    if !s.chars().any(|ch| {
        let c = ch as u32;
        (c <= 0x1F && ch != '\t' && ch != '\n' && ch != '\r')
            || c == 0x7F
            || (0x80..=0x9F).contains(&c)
    }) {
        return s.to_owned();
    }
    s.chars()
        .filter(|&ch| {
            let c = ch as u32;
            !((c <= 0x1F && ch != '\t' && ch != '\n' && ch != '\r')
                || c == 0x7F
                || (0x80..=0x9F).contains(&c))
        })
        .collect()
}

fn clean_undefined_value(val: Value, depth: usize) -> Value {
    if depth > 12 {
        return val;
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if v.as_str() != Some("[undefined]") {
                    out.insert(k, clean_undefined_value(v, depth + 1));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| clean_undefined_value(v, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

fn media_to_gemini_part(media: &FlatMedia, is_crag: bool) -> Option<Value> {
    let raw_mime = media.media_type.trim();
    let mime: CompactString = match media.kind {
        // Audio/video MIME aliases (`mp3`, `audio/mpeg`, `x-m4a`, `mov`, ...) fold onto the
        // Gemini-supported set so `inlineData` / `fileData` never carries an unknown alias.
        MediaKind::Audio => gateway_ir::normalize_gemini_audio_mime(raw_mime),
        MediaKind::Video => gateway_ir::normalize_gemini_video_mime(raw_mime),
        _ if raw_mime.is_empty() => CompactString::const_new("application/octet-stream"),
        _ => CompactString::from(raw_mime),
    };
    let mut part = match &media.source {
        MediaSource::Base64 { data } => {
            if data.trim().is_empty() {
                return None;
            }
            json!({
                "inlineData": {
                    "mimeType": mime.as_str(),
                    "data": data
                }
            })
        }
        MediaSource::Text { data } => {
            if data.is_empty() {
                return None;
            }
            return Some(json!({ "text": data }));
        }
        MediaSource::Url { url } | MediaSource::FileId { file_id: url } => {
            if url.trim().is_empty() || gateway_ir::is_local_file_reference(url) {
                return None;
            }
            if is_crag {
                // CRAGGemini rejects `fileData` (external URI references) outright, so a remote
                // reference degrades to an explicit text marker instead of a 400 or a silent drop.
                return Some(json!({
                    "text": format!(
                        "[Attached {mime} by reference (not fetched by this channel): {url}]"
                    )
                }));
            }
            json!({
                "fileData": {
                    "mimeType": mime.as_str(),
                    "fileUri": url
                }
            })
        }
    };
    if let Some(obj) = part.as_object_mut() {
        if let Some(vm) = media.video_metadata.as_ref().filter(|v| !v.is_empty()) {
            let mut out = Map::new();
            if let Some(s) = &vm.start_offset {
                out.insert("startOffset".to_owned(), Value::String(s.to_string()));
            }
            if let Some(e) = &vm.end_offset {
                out.insert("endOffset".to_owned(), Value::String(e.to_string()));
            }
            if let Some(fps) = &vm.fps {
                out.insert("fps".to_owned(), Value::Number(fps.clone()));
            }
            if let Some(layers) = &vm.content_layers {
                out.insert(
                    "contentLayers".to_owned(),
                    Value::Array(
                        layers
                            .iter()
                            .map(|layer| Value::String(layer.to_string()))
                            .collect(),
                    ),
                );
            }
            obj.insert("videoMetadata".to_owned(), Value::Object(out));
        }
        if let Some(res) = &media.media_resolution {
            obj.insert("mediaResolution".to_owned(), res.clone());
        }
        if let Some(options) = &media.media_options {
            if let Some(value) = &options.document_metadata {
                obj.insert("documentMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.spreadsheet_metadata {
                obj.insert("spreadsheetMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.audio_metadata {
                obj.insert("audioMetadata".to_owned(), value.clone());
            }
            if let Some(value) = &options.media_processing {
                obj.insert("mediaProcessing".to_owned(), value.clone());
            }
        }
    }
    Some(part)
}

fn is_native_document(media: &FlatMedia) -> bool {
    media.kind == MediaKind::Document
        && (media
            .media_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
            || gateway_proto::wire::is_native_office_document_mime(media.media_type.as_str()))
}

fn ensure_thought_parts_first(parts: &mut Vec<Value>) {
    let has_misplaced = parts
        .iter()
        .skip_while(|p| p.get("thought").and_then(Value::as_bool) == Some(true))
        .any(|p| p.get("thought").and_then(Value::as_bool) == Some(true));
    if !has_misplaced {
        return;
    }
    let mut thoughts = Vec::with_capacity(parts.len());
    let mut rest = Vec::with_capacity(parts.len());
    for p in parts.drain(..) {
        if p.get("thought").and_then(Value::as_bool) == Some(true) {
            thoughts.push(p);
        } else {
            rest.push(p);
        }
    }
    thoughts.extend(rest);
    *parts = thoughts;
}

fn filter_allowed_keys(val: Value, allowed: &[&str]) -> Value {
    let Value::Object(map) = val else {
        return val;
    };
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        if allowed.contains(&k.as_str()) && v.as_str() != Some("[undefined]") {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}

pub(crate) fn sanitize_gemini_parameters_schema(schema: &Value, depth: usize) -> Value {
    if depth > 24 {
        return json!({ "type": "object" });
    }
    let Some(obj) = schema.as_object() else {
        return json!({ "type": "object" });
    };
    const SUPPORTED_SCHEMA_KEYS: &[&str] = &[
        "type",
        "format",
        "title",
        "description",
        "nullable",
        "maxItems",
        "minItems",
        "properties",
        "required",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
        "pattern",
        "example",
        "anyOf",
        "propertyOrdering",
        "default",
        "items",
        "minimum",
        "maximum",
    ];

    let mut out = Map::new();
    for (k, v) in obj {
        if !SUPPORTED_SCHEMA_KEYS.contains(&k.as_str()) {
            continue;
        }
        match k.as_str() {
            "type" => {
                if let Some(t_str) = v.as_str() {
                    out.insert("type".to_owned(), Value::String(t_str.to_owned()));
                } else if let Some(arr) = v.as_array() {
                    // JSON Schema `["string", "null"]` -> `type: "string", nullable: true`
                    let mut primary: Option<String> = None;
                    let mut nullable = false;
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            if s.eq_ignore_ascii_case("null") {
                                nullable = true;
                            } else if primary.is_none() {
                                primary = Some(s.to_owned());
                            }
                        }
                    }
                    if let Some(p) = primary {
                        out.insert("type".to_owned(), Value::String(p));
                    }
                    if nullable {
                        out.insert("nullable".to_owned(), Value::Bool(true));
                    }
                }
            }
            "properties" => {
                if let Some(props) = v.as_object() {
                    let mut clean_props = Map::with_capacity(props.len());
                    for (pk, pv) in props {
                        clean_props
                            .insert(pk.clone(), sanitize_gemini_parameters_schema(pv, depth + 1));
                    }
                    out.insert("properties".to_owned(), Value::Object(clean_props));
                }
            }
            "items" => {
                if v.is_object() {
                    out.insert(
                        "items".to_owned(),
                        sanitize_gemini_parameters_schema(v, depth + 1),
                    );
                } else if let Some(first) = v.as_array().and_then(|a| a.first()) {
                    out.insert(
                        "items".to_owned(),
                        sanitize_gemini_parameters_schema(first, depth + 1),
                    );
                }
            }
            "anyOf" => {
                if let Some(arr) = v.as_array() {
                    let cleaned: Vec<Value> = arr
                        .iter()
                        .map(|elem| sanitize_gemini_parameters_schema(elem, depth + 1))
                        .collect();
                    if !cleaned.is_empty() {
                        out.insert("anyOf".to_owned(), Value::Array(cleaned));
                    }
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if !out.contains_key("type") && out.contains_key("properties") && !out.contains_key("anyOf") {
        out.insert("type".into(), json!("object"));
    }
    string_only_enum(obj, &mut out);
    if !out.contains_key("type") && !out.contains_key("anyOf") && depth == 0 {
        out.insert("type".to_owned(), Value::String("object".to_owned()));
    }
    Value::Object(out)
}

// Gemini rejects the entire function declaration if even a nested enum is not STRING.
fn string_only_enum(schema: &Map<String, Value>, out: &mut Map<String, Value>) {
    let constant;
    let values = match (schema.get("enum"), schema.get("const")) {
        (Some(Value::Array(values)), _) => values.as_slice(),
        (None, Some(v @ (Value::String(_) | Value::Bool(_) | Value::Number(_)))) => {
            constant = Value::String(v.as_str().map_or_else(|| v.to_string(), str::to_owned));
            std::slice::from_ref(&constant)
        }
        _ => return,
    };
    if out
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| t.eq_ignore_ascii_case("string"))
    {
        let strings: Vec<_> = values.iter().filter(|v| v.is_string()).cloned().collect();
        if !strings.is_empty() {
            out.entry("type").or_insert_with(|| json!("string"));
            out.insert("enum".into(), Value::Array(strings));
            return;
        }
    }
    let allowed: Vec<_> = values
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
            _ => None,
        })
        .take(16)
        .collect();
    if allowed.is_empty() {
        return;
    }
    let hint = format!("Allowed values: {}", allowed.join(" | "));
    let description = match out.get("description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{desc} ({hint})"),
        _ => hint,
    };
    out.insert("description".into(), Value::String(description));
}

fn forces_specific_tool(draft: &AttemptDraft) -> bool {
    match draft.tool_choice() {
        ToolChoice::Tool { .. } => return true,
        ToolChoice::Allowed { submode, tools } => {
            let mode = submode.trim().to_ascii_uppercase();
            let allows_search = tools.iter().any(|name| {
                let lower = name.trim().to_ascii_lowercase();
                lower == "google_search"
                    || lower == "googlesearch"
                    || lower == "search_web"
                    || lower.starts_with("web_search")
            });
            if mode == "NONE" || (!tools.is_empty() && !allows_search) {
                return true;
            }
        }
        ToolChoice::Auto | ToolChoice::Any | ToolChoice::None => {}
    }

    draft
        .passthrough()
        .extra_fields
        .get("toolConfig")
        .and_then(|tc| tc.get("functionCallingConfig"))
        .and_then(Value::as_object)
        .is_some_and(|fcc| {
            let mode = fcc
                .get("mode")
                .and_then(Value::as_str)
                .map(|m| m.trim().to_ascii_uppercase());
            let has_allowed_names = fcc
                .get("allowedFunctionNames")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            matches!(mode.as_deref(), Some("ANY" | "REQUIRED")) && has_allowed_names
        })
}

fn has_google_search_tool(tools: &[Value]) -> bool {
    tools.iter().any(|tool| {
        tool.as_object().is_some_and(|obj| {
            obj.contains_key("googleSearch")
                || obj.contains_key("google_search")
                || obj.contains_key("googleSearchRetrieval")
                || obj.contains_key("google_search_retrieval")
        })
    })
}

/// Filters a raw server tool spec to Gemini-allowed tool keys (`ALLOWED_TOOL_KEYS`), returning
/// `None` if no valid Gemini tool key remains (prevents OpenAI/Anthropic server tools leaking).
pub(crate) fn filter_gemini_google_tool_spec(raw: &Value) -> Option<Value> {
    let filtered = filter_allowed_keys(raw.clone(), ALLOWED_TOOL_KEYS);
    filtered
        .as_object()
        .is_some_and(|o| !o.is_empty())
        .then_some(filtered)
}

/// Maps OpenAI Responses built-in client tools (`local_shell`, `shell`, `apply_patch`,
/// `computer`, `computer_use_preview`, `tool_search`) to Gemini `functionDeclarations` aligned
/// with Node `BUILTIN_CLIENT_TOOL_SCHEMAS` (`gemini-convert.mjs:165-247, 2619-2658`).
pub(crate) fn responses_builtin_client_tool_gemini_decl(
    srv_type: &str,
    tool: &gateway_ir::FlatToolDef,
) -> Option<Value> {
    let lower = srv_type.trim().to_ascii_lowercase();
    let (name, default_desc, default_schema): (&str, &str, Value) = match lower.as_str() {
        "local_shell" => (
            "local_shell",
            "Execute a shell command on the local machine.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "description": "Command and arguments to execute." },
                    "timeout_ms": { "type": "integer", "description": "Optional execution timeout in milliseconds." },
                    "working_directory": { "type": "string", "description": "Working directory for the command." },
                    "env": { "type": "object", "description": "Optional environment variables." },
                    "user": { "type": "string", "description": "Optional user to execute as." }
                },
                "required": ["command"]
            }),
        ),
        "shell" => (
            "shell",
            "Execute one or more shell commands in the client environment.",
            json!({
                "type": "object",
                "properties": {
                    "commands": { "type": "array", "items": { "type": "string" }, "description": "Shell commands to execute." },
                    "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds." },
                    "max_output_length": { "type": "integer", "description": "Maximum output length." }
                },
                "required": ["commands"]
            }),
        ),
        "apply_patch" => (
            "apply_patch",
            "Create, update, or delete a file using a patch operation.",
            json!({
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["create_file", "delete_file", "update_file"] },
                    "path": { "type": "string", "description": "Target file path." },
                    "diff": { "type": "string", "description": "Patch diff or file content." }
                },
                "required": ["type", "path"]
            }),
        ),
        "computer" => (
            "computer",
            "Execute one or more GUI computer actions.",
            json!({
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "Sequence of computer actions to perform."
                    }
                },
                "required": ["actions"]
            }),
        ),
        "computer_use_preview" => (
            "computer",
            "Execute a single GUI computer action.",
            json!({
                "type": "object",
                "properties": {
                    "type": {
                        "type": "string",
                        "description": "Action type (click, double_click, type, keypress, scroll, screenshot, wait, move, drag)."
                    },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string" },
                    "text": { "type": "string" },
                    "keys": { "type": "array", "items": { "type": "string" } },
                    "scroll_x": { "type": "integer" },
                    "scroll_y": { "type": "integer" },
                    "ms": { "type": "integer" }
                },
                "required": ["type"]
            }),
        ),
        "tool_search" => (
            "tool_search",
            "Search and dynamically load client-side tools.",
            tool.raw_server_spec
                .as_ref()
                .and_then(|raw| raw.get("parameters"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Search query for tools." }
                        }
                    })
                }),
        ),
        _ => return None,
    };

    let description = tool
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_desc);
    let parameters = sanitize_gemini_parameters_schema(&default_schema, 0);
    let mut decl = Map::new();
    decl.insert("name".to_owned(), Value::String(name.to_owned()));
    decl.insert(
        "description".to_owned(),
        Value::String(description.to_owned()),
    );
    decl.insert("parameters".to_owned(), parameters);
    Some(Value::Object(decl))
}

/// Translates an opaque `OpenAiResponses` built-in client tool call item into
/// `(call_id, tool_name, args_object)` for Gemini `functionCall` parts (`gemini-convert.mjs:2853-2922`).
pub(crate) fn responses_builtin_opaque_to_gemini_call(
    payload: &Value,
) -> Option<(String, String, Value)> {
    let obj = payload.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str)?;
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    match ty {
        "local_shell_call" => {
            let mut action = obj
                .get("action")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            action.remove("type");
            Some((call_id, "local_shell".to_owned(), Value::Object(action)))
        }
        "shell_call" => {
            let action = obj
                .get("action")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some((call_id, "shell".to_owned(), Value::Object(action)))
        }
        "apply_patch_call" => {
            let op = obj
                .get("operation")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some((call_id, "apply_patch".to_owned(), Value::Object(op)))
        }
        "computer_call" => {
            let args = if let Some(actions) = obj.get("actions").and_then(Value::as_array) {
                json!({ "actions": actions })
            } else if let Some(action) = obj.get("action").and_then(Value::as_object) {
                Value::Object(action.clone())
            } else {
                json!({})
            };
            Some((call_id, "computer".to_owned(), args))
        }
        "tool_search_call" => {
            let args = match obj.get("arguments") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({})),
                _ => json!({}),
            };
            Some((call_id, "tool_search".to_owned(), args))
        }
        _ => None,
    }
}

/// Translates an opaque `OpenAiResponses` built-in client tool output item into
/// `(call_id, tool_name, output_text)` for Gemini `functionResponse` parts (`gemini-convert.mjs:2924-2973`).
pub(crate) fn responses_builtin_opaque_to_gemini_output(
    payload: &Value,
) -> Option<(String, String, String)> {
    let obj = payload.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str)?;
    let fallback_name = match ty {
        "local_shell_call_output" => "local_shell",
        "shell_call_output" => "shell",
        "apply_patch_call_output" => "apply_patch",
        "computer_call_output" => "computer",
        "tool_search_output" => "tool_search",
        _ => return None,
    };
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name)
        .to_owned();
    let output_text = if ty == "apply_patch_call_output" {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("completed");
        let output = obj.get("output").cloned().unwrap_or_else(|| json!(""));
        serde_json::to_string(&json!({ "status": status, "output": output }))
            .unwrap_or_else(|_| "ok".to_owned())
    } else if ty == "tool_search_output" && obj.get("output").is_none_or(Value::is_null) {
        let loaded: Vec<Value> = obj
            .get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .map(|n| Value::String(n.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        serde_json::to_string(&json!({ "loaded_tools": loaded }))
            .unwrap_or_else(|_| "ok".to_owned())
    } else {
        match obj.get("output") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "ok".to_owned(),
            Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "ok".to_owned()),
        }
    };
    let final_out = if output_text.trim().is_empty() {
        "ok".to_owned()
    } else {
        output_text
    };
    Some((call_id, name, final_out))
}

fn build_gemini_tools(
    draft: &AttemptDraft,
    wire_tool_name_limit: usize,
    inject_default_google_search: bool,
) -> (Option<Vec<Value>>, bool) {
    let mut func_decls: Vec<Value> = Vec::new();
    let mut extra_google_tools: Vec<Value> = Vec::new();

    for tool in draft.tools() {
        if let Some(srv_type) = tool.server_tool_type.as_deref() {
            if srv_type.eq_ignore_ascii_case("image_generation") {
                // Mapped to `generationConfig.responseModalities` / `imageConfig` in `build_gemini_generation_config`.
                continue;
            }
            if srv_type.contains("web_search") || srv_type.contains("google_search") {
                if !has_google_search_tool(&extra_google_tools) {
                    extra_google_tools.push(json!({ "googleSearch": {} }));
                }
            } else if let Some(builtin_decl) =
                responses_builtin_client_tool_gemini_decl(srv_type, tool)
            {
                func_decls.push(builtin_decl);
            } else if let Some(raw) = &tool.raw_server_spec {
                if let Some(filtered) = filter_gemini_google_tool_spec(raw) {
                    extra_google_tools.push(filtered);
                }
            }
            continue;
        }
        let mapped_name = draft.id_map.to_upstream_tool_name(tool.name.trim());
        let wire_name = gemini_wire_func_name_with_limit(mapped_name, wire_tool_name_limit);
        if wire_name.is_empty() {
            continue;
        }
        let mut decl = Map::new();
        decl.insert("name".to_owned(), Value::String(wire_name));
        if let Some(desc) = crate::custom_tool_folded_description(tool).filter(|s| !s.is_empty()) {
            decl.insert("description".to_owned(), Value::String(desc));
        }
        let params = sanitize_gemini_parameters_schema(&tool.input_schema, 0);
        decl.insert("parameters".to_owned(), params);
        func_decls.push(Value::Object(decl));
    }

    for gtool in &draft.passthrough().gemini_google_tools {
        let filtered = filter_allowed_keys(gtool.clone(), ALLOWED_TOOL_KEYS);
        if filtered.as_object().is_some_and(|o| !o.is_empty()) {
            extra_google_tools.push(filtered);
        }
    }

    if inject_default_google_search && !has_google_search_tool(&extra_google_tools) {
        extra_google_tools.push(json!({ "googleSearch": {} }));
    }

    let has_func_decls = !func_decls.is_empty();
    let mut tools_out: Vec<Value> = Vec::new();
    if has_func_decls {
        tools_out.push(json!({ "functionDeclarations": func_decls }));
    }
    tools_out.extend(extra_google_tools);
    ((!tools_out.is_empty()).then_some(tools_out), has_func_decls)
}

fn build_gemini_tool_config(
    draft: &AttemptDraft,
    has_tools: bool,
    wire_tool_name_limit: usize,
) -> Option<Value> {
    if !has_tools {
        return None;
    }
    match draft.tool_choice() {
        ToolChoice::Auto => None,
        ToolChoice::None => None,
        ToolChoice::Any => Some(json!({
            "functionCallingConfig": { "mode": "ANY" }
        })),
        ToolChoice::Tool { name } => {
            let wire_name = gemini_wire_func_name_with_limit(
                draft.id_map.to_upstream_tool_name(name.trim()),
                wire_tool_name_limit,
            );
            Some(json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": [wire_name]
                }
            }))
        }
        ToolChoice::Allowed { submode, tools } => {
            let mode = match submode.to_ascii_uppercase().as_str() {
                "ANY" | "REQUIRED" => "ANY",
                "NONE" => "NONE",
                _ => "AUTO",
            };
            let names: Vec<String> = tools
                .iter()
                .map(|n| {
                    gemini_wire_func_name_with_limit(
                        draft.id_map.to_upstream_tool_name(n.trim()),
                        wire_tool_name_limit,
                    )
                })
                .filter(|n| !n.is_empty())
                .collect();
            Some(json!({
                "functionCallingConfig": {
                    "mode": mode,
                    "allowedFunctionNames": names
                }
            }))
        }
    }
}

enum ResolvedGeminiResponseFormat {
    JsonObject,
    JsonSchema {
        name: Option<String>,
        description: Option<String>,
        schema: Value,
    },
    Enum {
        values: Vec<String>,
    },
}

fn parse_gemini_mime_response_format(
    mime: &str,
    raw_json_schema: Option<&Value>,
    raw_openapi_schema: Option<&Value>,
) -> Result<Option<ResolvedGeminiResponseFormat>, BuildError> {
    let mime_lower = mime.trim().to_ascii_lowercase();
    if mime_lower.starts_with("application/json") {
        let schema_opt = if let Some(js) = raw_json_schema.filter(|v| !v.is_null()) {
            if !js.is_object() {
                return Err(BuildError::InvalidDraft(
                    "generationConfig.responseJsonSchema must be a JSON object".to_owned(),
                ));
            }
            Some(gateway_proto::wire::gemini::lower_openapi_schema_types(js))
        } else if let Some(os) = raw_openapi_schema.filter(|v| !v.is_null()) {
            if !os.is_object() {
                return Err(BuildError::InvalidDraft(
                    "generationConfig.responseSchema must be a JSON object".to_owned(),
                ));
            }
            Some(gateway_proto::wire::gemini::lower_openapi_schema_types(os))
        } else {
            None
        };
        Ok(Some(match schema_opt {
            Some(schema) => ResolvedGeminiResponseFormat::JsonSchema {
                name: None,
                description: None,
                schema,
            },
            None => ResolvedGeminiResponseFormat::JsonObject,
        }))
    } else if mime_lower == "text/x.enum" {
        let schema_obj = raw_json_schema
            .filter(|v| !v.is_null())
            .or_else(|| raw_openapi_schema.filter(|v| !v.is_null()))
            .and_then(Value::as_object);
        let values: Vec<String> = schema_obj
            .and_then(|s| s.get("enum"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if values.is_empty() {
            return Err(BuildError::InvalidDraft(
                "generationConfig.responseMimeType text/x.enum requires non-empty string enum values in responseSchema".to_owned(),
            ));
        }
        Ok(Some(ResolvedGeminiResponseFormat::Enum { values }))
    } else {
        Ok(None)
    }
}

fn resolve_gemini_response_format(
    draft: &AttemptDraft,
    normalized_gc: &Map<String, Value>,
) -> Result<Option<ResolvedGeminiResponseFormat>, BuildError> {
    if let Some(rf) = draft
        .params()
        .response_format
        .as_ref()
        .and_then(Value::as_object)
    {
        if let Some(ty) = rf.get("type").and_then(Value::as_str).map(str::trim) {
            match ty.to_ascii_lowercase().as_str() {
                "text" => return Ok(None),
                "json_object" => return Ok(Some(ResolvedGeminiResponseFormat::JsonObject)),
                "json_schema" => {
                    let inner = rf
                        .get("json_schema")
                        .and_then(Value::as_object)
                        .unwrap_or(rf);
                    let raw_schema =
                        inner
                            .get("schema")
                            .filter(|v| !v.is_null())
                            .ok_or_else(|| {
                                BuildError::InvalidDraft(
                                    "response_format json_schema requires a 'schema' object"
                                        .to_owned(),
                                )
                            })?;
                    if !raw_schema.is_object() {
                        return Err(BuildError::InvalidDraft(
                            "response_format json_schema.schema must be a JSON object".to_owned(),
                        ));
                    }
                    let schema =
                        gateway_proto::wire::gemini::lower_openapi_schema_types(raw_schema);
                    let name = inner
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let description = inner
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    return Ok(Some(ResolvedGeminiResponseFormat::JsonSchema {
                        name,
                        description,
                        schema,
                    }));
                }
                "enum" => {
                    let values: Vec<String> = rf
                        .get("values")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    if values.is_empty() {
                        return Err(BuildError::InvalidDraft(
                            "response_format enum requires non-empty string values".to_owned(),
                        ));
                    }
                    return Ok(Some(ResolvedGeminiResponseFormat::Enum { values }));
                }
                _ => {}
            }
        }
        // Backwards compatibility if a caller populated legacy `{ mime_type, schema }`.
        if let Some(mime) = rf
            .get("mime_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return parse_gemini_mime_response_format(mime, None, rf.get("schema"));
        }
    }

    if let Some(mime) = normalized_gc
        .get("responseMimeType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return parse_gemini_mime_response_format(
            mime,
            normalized_gc.get("responseJsonSchema"),
            normalized_gc.get("responseSchema"),
        );
    }

    Ok(None)
}

struct BuiltGeminiGenerationConfig {
    generation_config: Option<Value>,
    response_format: Option<Value>,
    enum_directive: Option<String>,
}

fn build_gemini_generation_config(
    draft: &AttemptDraft,
    base_model: &str,
    implied_effort: Option<&str>,
    is_crag: bool,
    is_compact: bool,
) -> Result<BuiltGeminiGenerationConfig, BuildError> {
    let mut cfg = draft
        .passthrough()
        .gemini_generation_config
        .as_ref()
        .and_then(Value::as_object)
        .map(gateway_proto::wire::gemini::normalize_gemini_generation_config_map)
        .unwrap_or_default();

    let params = draft.params();
    if let Some(max_tok) = params.max_tokens {
        cfg.insert("maxOutputTokens".to_owned(), Value::from(max_tok));
    }
    if let Some(temp) = params.temperature {
        cfg.insert("temperature".to_owned(), Value::from(temp));
    }
    if let Some(top_p) = params.top_p {
        cfg.insert("topP".to_owned(), Value::from(top_p));
    }
    if let Some(top_k) = params.top_k {
        cfg.insert("topK".to_owned(), Value::from(top_k));
    }
    if !params.stop_sequences.is_empty() {
        cfg.insert(
            "stopSequences".to_owned(),
            Value::Array(
                params
                    .stop_sequences
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(seed) = params.seed {
        if !is_crag {
            cfg.insert("seed".to_owned(), Value::from(seed));
        }
    }

    if let Some(img_cfg) = &draft.passthrough().gemini_image_config {
        if !is_crag || !cfg.contains_key("imageConfig") {
            cfg.insert(
                "imageConfig".to_owned(),
                gateway_proto::wire::gemini::normalize_gemini_image_config_value(img_cfg),
            );
        }
    }

    let resolved_rf = if is_crag && is_compact {
        cfg.remove("responseMimeType");
        cfg.remove("responseSchema");
        cfg.remove("responseJsonSchema");
        None
    } else {
        resolve_gemini_response_format(draft, &cfg)?
    };
    let mut crag_response_format: Option<Value> = None;
    let mut crag_enum_directive: Option<String> = None;
    if let Some(rf) = resolved_rf {
        if is_crag {
            match rf {
                ResolvedGeminiResponseFormat::JsonObject => {
                    crag_response_format = Some(json!({ "type": "json_object" }));
                }
                ResolvedGeminiResponseFormat::JsonSchema {
                    name,
                    description,
                    schema,
                } => {
                    let mut inner = Map::new();
                    if let Some(n) = name {
                        inner.insert("name".to_owned(), Value::String(n));
                    }
                    if let Some(d) = description {
                        inner.insert("description".to_owned(), Value::String(d));
                    }
                    inner.insert("schema".to_owned(), schema);
                    crag_response_format = Some(json!({
                        "type": "json_schema",
                        "json_schema": Value::Object(inner),
                    }));
                }
                ResolvedGeminiResponseFormat::Enum { values } => {
                    crag_enum_directive = Some(format!(
                        "Respond with exactly one of the following values, without quotes, Markdown code fences or any other text:\n{}",
                        values.join("\n")
                    ));
                    // Strip enum MIME/schema from `generationConfig` on CRAGGemini so upgraded
                    // kernels that also parse `generationConfig.responseMimeType == "text/x.enum"`
                    // do not append a duplicate enum directive into Layer ② `static_system`.
                    cfg.remove("responseMimeType");
                    cfg.remove("responseSchema");
                    cfg.remove("responseJsonSchema");
                }
            }
        } else if !cfg.contains_key("responseMimeType") {
            match rf {
                ResolvedGeminiResponseFormat::JsonObject => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("application/json".to_owned()),
                    );
                }
                ResolvedGeminiResponseFormat::JsonSchema { schema, .. } => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("application/json".to_owned()),
                    );
                    cfg.insert("responseJsonSchema".to_owned(), schema);
                }
                ResolvedGeminiResponseFormat::Enum { values } => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("text/x.enum".to_owned()),
                    );
                    cfg.insert(
                        "responseSchema".to_owned(),
                        json!({ "type": "STRING", "enum": values }),
                    );
                }
            }
        }
    }

    apply_openai_image_generation_tool_to_config(draft, &mut cfg);

    if is_crag {
        sanitize_crag_image_generation_fields(&mut cfg);
    }

    // Model-generation thinking config (`thinkingBudget` on 2.5 vs `thinkingLevel` on 3.x/4.x)
    cfg.remove("thinkingConfig");
    cfg.remove("thinking_config");
    let lower_model = base_model.to_ascii_lowercase();
    let is_non_thinking_model = is_non_thinking_gemini_model(&lower_model);

    if !(is_non_thinking_model || (is_crag && is_compact)) {
        let is_google_gemini = lower_model.starts_with("gemini-");
        let is_helium = is_gemini_helium_model(&lower_model);
        let is_gen3_or_newer =
            lower_model.starts_with("gemini-3") || lower_model.starts_with("gemini-4") || is_helium;
        let is_partner_crag = is_crag && !is_google_gemini;
        let use_thinking_level = is_gen3_or_newer || is_partner_crag;
        let supports_xhigh = lower_model.starts_with("gemini-4") || is_helium || is_partner_crag;
        let supports_minimal = lower_model.contains("flash") || is_helium;
        let effort_hint = params
            .effort
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(implied_effort);

        if let Some(thinking_cfg) = resolve_thinking_config(
            &params.thinking,
            effort_hint,
            is_google_gemini,
            use_thinking_level,
            is_partner_crag,
            supports_xhigh,
            supports_minimal,
        ) {
            cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
        }
    }

    Ok(BuiltGeminiGenerationConfig {
        generation_config: (!cfg.is_empty()).then_some(Value::Object(cfg)),
        response_format: crag_response_format,
        enum_directive: crag_enum_directive,
    })
}

fn resolve_thinking_config(
    mode: &ThinkingMode,
    effort_hint: Option<&str>,
    is_google_gemini: bool,
    use_thinking_level: bool,
    allow_none_level: bool,
    supports_xhigh: bool,
    is_flash: bool,
) -> Option<Value> {
    if use_thinking_level {
        // Gemini 3.x / 4.x and non-Google partner models on CRAGGemini use `thinkingLevel`
        // (never `thinkingBudget`, which partner models ignore).
        // Semantic `auto` (missing or invalid thinking param) defaults to `"medium"` (`DEFAULT_GEMINI_EFFORT`).
        let disabled_level = if allow_none_level { "none" } else { "low" };
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingLevel": disabled_level,
                "includeThoughts": false
            })),
            ThinkingMode::Level { level } => Some(gemini3_thinking_config_for_effort(
                level,
                is_flash,
                supports_xhigh,
                allow_none_level,
                true,
            )),
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            }
            | ThinkingMode::BetweenTools {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({
                        "thinkingLevel": disabled_level,
                        "includeThoughts": false
                    }));
                }
                let inc = display.as_deref() != Some("omitted");
                match budget_tokens {
                    Some(b) => Some(json!({
                        "thinkingLevel": gemini3_level_from_budget(*b, is_flash, supports_xhigh),
                        "includeThoughts": inc
                    })),
                    None => match effort_hint {
                        Some(eff) => Some(gemini3_thinking_config_for_effort(
                            eff,
                            is_flash,
                            supports_xhigh,
                            allow_none_level,
                            inc,
                        )),
                        None => Some(json!({
                            "thinkingLevel": "medium",
                            "includeThoughts": inc
                        })),
                    },
                }
            }
            ThinkingMode::Adaptive { display } => {
                let inc = display.as_deref() != Some("omitted");
                match effort_hint {
                    Some(eff) => Some(gemini3_thinking_config_for_effort(
                        eff,
                        is_flash,
                        supports_xhigh,
                        allow_none_level,
                        inc,
                    )),
                    None => Some(json!({
                        "thinkingLevel": "medium",
                        "includeThoughts": inc
                    })),
                }
            }
            ThinkingMode::Unspecified => match effort_hint {
                Some(eff) => Some(gemini3_thinking_config_for_effort(
                    eff,
                    is_flash,
                    supports_xhigh,
                    allow_none_level,
                    true,
                )),
                None if is_google_gemini => Some(json!({
                    "thinkingLevel": "medium",
                    "includeThoughts": true
                })),
                None => None,
            },
        }
    } else {
        // Gemini 2.5 uses `thinkingBudget` (never `thinkingLevel`).
        // Semantic `auto` (missing or invalid thinking param) defaults to `8_192` (`medium` policy default).
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingBudget": 0,
                "includeThoughts": false
            })),
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            }
            | ThinkingMode::BetweenTools {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({ "thinkingBudget": 0, "includeThoughts": false }));
                }
                let inc = display.as_deref() != Some("omitted");
                match budget_tokens {
                    Some(b) => Some(json!({
                        "thinkingBudget": (*b).clamp(128, 24_576),
                        "includeThoughts": inc
                    })),
                    None => match effort_hint {
                        Some(eff) => Some(gemini25_thinking_config_for_effort(eff, inc)),
                        None => Some(json!({
                            "thinkingBudget": 8_192,
                            "includeThoughts": inc
                        })),
                    },
                }
            }
            ThinkingMode::Adaptive { display } => {
                let inc = display.as_deref() != Some("omitted");
                match effort_hint {
                    Some(eff) => Some(gemini25_thinking_config_for_effort(eff, inc)),
                    None => Some(json!({
                        "thinkingBudget": 8_192,
                        "includeThoughts": inc
                    })),
                }
            }
            ThinkingMode::Level { level } => Some(gemini25_thinking_config_for_effort(level, true)),
            ThinkingMode::Unspecified => match effort_hint {
                Some(eff) => Some(gemini25_thinking_config_for_effort(eff, true)),
                None if is_google_gemini => Some(json!({
                    "thinkingBudget": 8_192,
                    "includeThoughts": true
                })),
                None => None,
            },
        }
    }
}

fn gemini3_level_from_budget(budget: u32, is_flash: bool, supports_xhigh: bool) -> &'static str {
    if budget <= 1_024 {
        if is_flash { "minimal" } else { "low" }
    } else if budget <= 4_096 {
        "low"
    } else if budget <= 8_192 {
        "medium"
    } else if supports_xhigh && budget > 24_576 {
        "xhigh"
    } else {
        "high"
    }
}

fn gemini3_thinking_config_for_effort(
    raw: &str,
    is_flash: bool,
    supports_xhigh: bool,
    allow_none_level: bool,
    include_thoughts: bool,
) -> Value {
    match classify_gemini_effort(raw) {
        GeminiEffortSignal::Disabled => json!({
            "thinkingLevel": if allow_none_level { "none" } else { "low" },
            "includeThoughts": false
        }),
        GeminiEffortSignal::Auto => json!({
            "thinkingLevel": "medium",
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Level(lvl) => json!({
            "thinkingLevel": normalize_gemini3_level(lvl, is_flash, supports_xhigh),
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Budget(b) => json!({
            "thinkingLevel": gemini3_level_from_budget(b, is_flash, supports_xhigh),
            "includeThoughts": include_thoughts
        }),
    }
}

fn gemini25_thinking_config_for_effort(raw: &str, include_thoughts: bool) -> Value {
    match classify_gemini_effort(raw) {
        GeminiEffortSignal::Disabled => json!({
            "thinkingBudget": 0,
            "includeThoughts": false
        }),
        GeminiEffortSignal::Auto => json!({
            "thinkingBudget": 8_192,
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Level(lvl) => {
            let budget = effort_to_gemini25_budget(lvl);
            json!({
                "thinkingBudget": budget,
                "includeThoughts": include_thoughts && budget > 0
            })
        }
        GeminiEffortSignal::Budget(b) => json!({
            "thinkingBudget": b.clamp(128, 24_576),
            "includeThoughts": include_thoughts
        }),
    }
}

fn normalize_gemini3_level(raw: &str, is_flash: bool, supports_xhigh: bool) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" | "min" => {
            if is_flash {
                "minimal"
            } else {
                "low"
            }
        }
        "low" => "low",
        "medium" | "med" | "auto" | "adaptive" => "medium",
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => {
            if supports_xhigh {
                "xhigh"
            } else {
                "high"
            }
        }
        "high" => "high",
        _ => "medium",
    }
}

fn effort_to_gemini25_budget(raw: &str) -> u32 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" | "0" => 0,
        "minimal" | "min" => 1_024,
        "low" => 4_096,
        "medium" | "med" | "auto" | "adaptive" => 8_192,
        "high" => 16_384,
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => 24_576,
        _ => 8_192,
    }
}

fn image_config_from_openai_size_quality(
    size: Option<&str>,
    quality: Option<&str>,
) -> Option<Map<String, Value>> {
    let mut cfg = Map::new();
    if let Some(raw_size) = size.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw_size.to_ascii_lowercase();
        let ratio = match lower.as_str() {
            "1024x1024" | "512x512" | "1:1" => Some("1:1"),
            "1536x1024" | "3:2" => Some("3:2"),
            "1024x1536" | "2:3" => Some("2:3"),
            "1792x1024" | "16:9" => Some("16:9"),
            "1024x1792" | "9:16" => Some("9:16"),
            _ if VALID_CRAG_ASPECT_RATIOS.contains(&raw_size) => Some(raw_size),
            _ => None,
        };
        if let Some(r) = ratio {
            cfg.insert("aspectRatio".to_owned(), Value::String(r.to_owned()));
        }
    }
    if let Some(raw_quality) = quality.map(str::trim).filter(|s| !s.is_empty()) {
        let img_size = match raw_quality.to_ascii_lowercase().as_str() {
            "low" | "1k" => Some("1K"),
            "medium" | "standard" | "2k" => Some("2K"),
            "high" | "hd" | "4k" => Some("4K"),
            _ => None,
        };
        if let Some(sz) = img_size {
            cfg.insert("imageSize".to_owned(), Value::String(sz.to_owned()));
        }
    }
    (!cfg.is_empty()).then_some(cfg)
}

fn apply_openai_image_generation_tool_to_config(
    draft: &AttemptDraft,
    cfg: &mut Map<String, Value>,
) {
    let Some(ig_tool) = draft.tools().iter().find(|t| {
        t.server_tool_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("image_generation"))
    }) else {
        return;
    };
    if !cfg.contains_key("responseModalities") && !cfg.contains_key("response_modalities") {
        cfg.insert("responseModalities".to_owned(), json!(["TEXT", "IMAGE"]));
    }
    if !cfg.contains_key("imageConfig") && !cfg.contains_key("image_config") {
        if let Some(spec) = ig_tool.raw_server_spec.as_ref().and_then(Value::as_object) {
            let size = spec.get("size").and_then(Value::as_str);
            let quality = spec.get("quality").and_then(Value::as_str);
            if let Some(img_cfg) = image_config_from_openai_size_quality(size, quality) {
                cfg.insert("imageConfig".to_owned(), Value::Object(img_cfg));
            }
        }
    }
}

fn sanitize_crag_image_generation_fields(cfg: &mut Map<String, Value>) {
    // 1. `responseModalities`: preserve `TEXT`/`IMAGE` array when `"IMAGE"` is present (`direct-client.mjs:262-269`).
    let raw_mods = cfg
        .remove("responseModalities")
        .or_else(|| cfg.remove("response_modalities"));
    let mut has_image_mod = false;
    if let Some(Value::Array(arr)) = raw_mods {
        let mods: Vec<Value> = arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_uppercase()))
            .filter(|m| m == "TEXT" || m == "IMAGE")
            .map(|m| {
                if m == "IMAGE" {
                    has_image_mod = true;
                }
                Value::String(m)
            })
            .collect();
        if has_image_mod {
            cfg.insert("responseModalities".to_owned(), Value::Array(mods));
        }
    }

    // 2. `imageConfig`: allowlist `aspectRatio` and `imageSize` (`direct-client.mjs:270-282`).
    let raw_img = cfg
        .remove("imageConfig")
        .or_else(|| cfg.remove("image_config"));
    let mut has_image_cfg = false;
    if let Some(Value::Object(img_map)) = raw_img {
        let mut clean_img = Map::new();
        if let Some(ratio) = img_map
            .get("aspectRatio")
            .or_else(|| img_map.get("aspect_ratio"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| VALID_CRAG_ASPECT_RATIOS.contains(r))
        {
            clean_img.insert("aspectRatio".to_owned(), Value::String(ratio.to_owned()));
        }
        if let Some(size) = img_map
            .get("imageSize")
            .or_else(|| img_map.get("image_size"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| VALID_CRAG_IMAGE_SIZES.contains(&s.as_str()))
        {
            clean_img.insert("imageSize".to_owned(), Value::String(size));
        }
        if !clean_img.is_empty() {
            has_image_cfg = true;
            cfg.insert("imageConfig".to_owned(), Value::Object(clean_img));
        }
    }

    // 3. `candidateCount`: preserve `1..=8` iff `responseModalities` or `imageConfig` is present (`direct-client.mjs:283-291`).
    let raw_cand = cfg
        .remove("candidateCount")
        .or_else(|| cfg.remove("candidate_count"));
    if let Some(cnt) = (has_image_mod || has_image_cfg)
        .then_some(raw_cand)
        .flatten()
        .as_ref()
        .and_then(Value::as_u64)
        .filter(|&c| (1..=8).contains(&c))
    {
        cfg.insert("candidateCount".to_owned(), Value::from(cnt));
    }
}

/// Validates a CRAGGemini `conversation_id` against Node SSOT (`CONV_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/`).
pub fn is_valid_gemini_conversation_id(raw: &str) -> bool {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Deterministic per-account CRAGGemini `conversation_id` (`cs_<24hex>`) matching
/// `src/lib/gemini/scheduler.mjs::scopedConversationId` (`#75 #2`).
/// Includes `|acct:<account_id>|` so cross-account failover never collides on the same session ID!
pub fn derive_scoped_gemini_conversation_id(
    owner_scope: Option<&str>,
    pool_id: Option<&str>,
    api_key_id: Option<&str>,
    account_id: &str,
    session_seed: &str,
) -> String {
    derive_scoped_gemini_conversation_id_with_reset(
        owner_scope,
        pool_id,
        api_key_id,
        account_id,
        session_seed,
        0,
    )
}

/// Reset-generation-aware variant of [`derive_scoped_gemini_conversation_id`].
/// When `reset_generation == 0`, output is byte-identical to [`derive_scoped_gemini_conversation_id`];
/// when `reset_generation > 0`, appends `:rg<gen>` so reset/switched sessions never collide with
/// stale CRAGGemini native sessions upon returning to a previously visited account.
pub fn derive_scoped_gemini_conversation_id_with_reset(
    owner_scope: Option<&str>,
    pool_id: Option<&str>,
    api_key_id: Option<&str>,
    account_id: &str,
    session_seed: &str,
    reset_generation: u64,
) -> String {
    let owner = owner_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("platform");
    let pool = pool_id.unwrap_or("");
    let key = api_key_id.unwrap_or("");
    let acct = account_id.trim();
    let seed_trimmed = session_seed.trim();
    let effective_seed = if reset_generation > 0 {
        format!("{seed_trimmed}:rg{reset_generation}")
    } else {
        seed_trimmed.to_owned()
    };
    let scope_input = if acct.is_empty() {
        format!("{owner}|{pool}|{key}|{effective_seed}")
    } else {
        format!("{owner}|{pool}|{key}|acct:{acct}|{effective_seed}")
    };
    let digest_hex = sha256_hex_string(scope_input.as_bytes());
    format!("cs_{}", &digest_hex[..24])
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero external crate dependency).
fn sha256_hex_string(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let rem = (input.len() + 9) % 64;
    let pad_zeros = if rem == 0 { 0 } else { 64 - rem };
    let mut padded = Vec::with_capacity(input.len() + 9 + pad_zeros);
    padded.extend_from_slice(input);
    padded.push(0x80);
    padded.resize(input.len() + 1 + pad_zeros, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

// ============================================================================
// Upstream Event Decoder (`GeminiUpstreamEventDecoder`)
// ============================================================================

/// Provider-result / continuation telemetry captured from CRAGGemini response headers,
/// `event: kin_provider_result` frames, inline `craggeminiMeta`, and native `modelVersion`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GeminiProviderResultMeta {
    pub conversation_id: Option<String>,
    pub awaiting_tool_results: bool,
    pub local_tool_drain: bool,
    pub provider_model_version: Option<String>,
    pub response_id: Option<String>,
}

/// Observed Gemini `functionCall` emitted by upstream on this turn (for tool-continuation tracking).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiObservedToolCall {
    pub call_id: String,
    pub raw_call_id: Option<String>,
    pub name: String,
}

const MAX_PROVIDER_RESULT_HEADER_BYTES: usize = 16 * 1024;

pub const KERNEL_PROMPT_MASK_HEADER: &str = "x-craggemini-prompt-mask";

struct KernelPromptAudit {
    sources: PromptSources,
    steps: u8,
    sse: bool,
    hide: Option<PersonaHideConfig>,
    mask: Option<PersonaResponseMaskConfig>,
}

impl std::fmt::Debug for KernelPromptAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelPromptAudit")
            .field("steps", &self.steps)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct GeminiUpstreamEventDecoder {
    prompt_audit: Option<Box<KernelPromptAudit>>,
    origin_account_id: Option<CompactString>,
    fallback_model: String,
    id_map: Option<AttemptIdMap>,
    json_stream_buf: String,
    emitted_message_start: bool,
    next_block_index: u32,
    active_thinking_idx: Option<u32>,
    active_text_idx: Option<u32>,
    ids: gateway_proto::wire::ResponseIds,
    saw_tool_call: bool,
    saw_finish_reason: bool,
    saw_terminal_error: bool,
    pending_finish_reason: Option<String>,
    last_raw_finish_reason: Option<String>,
    emitted_stop: bool,
    cum_prompt_tokens: u64,
    cum_candidates_tokens: u64,
    cum_thoughts_tokens: u64,
    cum_cached_tokens: u64,
    cum_cache_creation_tokens: u64,
    cum_total_tokens: u64,
    provider_result_meta: GeminiProviderResultMeta,
    observed_tool_calls: Vec<GeminiObservedToolCall>,
    last_error_json: Option<String>,
    diag_frames_seen: u32,
    diag_text_parts: u32,
    diag_thought_parts: u32,
    diag_tool_parts: u32,
    diag_usage_frames: u32,
    diag_empty_candidates_frames: u32,
    diag_saw_unspecified_finish_reason: bool,
    diag_last_chunk_keys: String,
    diag_provider_result: String,
}

impl GeminiUpstreamEventDecoder {
    pub fn new(
        origin_account_id: Option<CompactString>,
        fallback_model: impl Into<String>,
    ) -> Self {
        Self {
            origin_account_id,
            fallback_model: fallback_model.into(),
            ..Self::default()
        }
    }

    pub fn with_id_map(mut self, id_map: AttemptIdMap) -> Self {
        self.id_map = Some(id_map);
        self
    }

    pub fn expect_kernel_prompt_mask(
        &mut self,
        draft: &AttemptDraft,
        body: &GeminiNativePayload,
        sse: bool,
    ) {
        self.prompt_audit = Some(Box::new(KernelPromptAudit {
            sources: prompt_sources(draft, GeminiPromptPayload::Crag(body)),
            steps: 0,
            sse,
            hide: None,
            mask: None,
        }));
    }

    pub fn kernel_prompt_audit(
        &self,
    ) -> Option<(
        Option<&PersonaHideConfig>,
        Option<&PersonaResponseMaskConfig>,
    )> {
        let audit = self.prompt_audit.as_ref()?;
        (audit.steps != 0).then_some((audit.hide.as_ref(), audit.mask.as_ref()))
    }

    fn consume_prompt_report(&mut self, raw: Value) -> Result<(), DecodeError> {
        let Some(audit) = self.prompt_audit.as_mut() else {
            return Ok(());
        };
        let invalid = || DecodeError::MalformedFrame("invalid kernel prompt report".into());
        let report: KernelPromptReport = serde_json::from_value(raw).map_err(|_| invalid())?;
        if report.v != 1
            || !(1..=2).contains(&report.steps)
            || report.steps <= audit.steps
            || report.segments.len() > 4096
            || report.segments.iter().map(String::len).sum::<usize>() > 1024 * 1024
        {
            return Err(invalid());
        }
        let ids = self.id_map.as_ref().ok_or_else(invalid)?;
        (audit.hide, audit.mask) = audit.sources.finish(ids, Some(&report));
        audit.steps = report.steps;
        Ok(())
    }

    pub fn provider_result_meta(&self) -> &GeminiProviderResultMeta {
        &self.provider_result_meta
    }

    pub fn last_error_json(&self) -> Option<&str> {
        self.last_error_json.as_deref()
    }

    pub fn last_raw_finish_reason(&self) -> Option<&str> {
        self.last_raw_finish_reason.as_deref()
    }

    pub fn observed_tool_calls(&self) -> &[GeminiObservedToolCall] {
        &self.observed_tool_calls
    }

    /// Captures CRAGGemini provider-result telemetry from HTTP response headers
    /// (`x-kin-provider-result` JSON and `x-craggemini-conversation-id`).
    pub fn observe_response_headers(&mut self, headers: &HeaderMap) {
        if let Some(raw) = headers
            .get("x-kin-provider-result")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_PROVIDER_RESULT_HEADER_BYTES)
        {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
                self.merge_provider_result_object(&obj);
            }
        }
        if let Some(conv_id) = headers
            .get("x-craggemini-conversation-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| is_valid_gemini_conversation_id(s))
        {
            self.provider_result_meta.conversation_id = Some(conv_id.to_owned());
        }
    }

    fn merge_provider_result_object(&mut self, obj: &Map<String, Value>) {
        if let Some(conv_id) = obj
            .get("conversation_id")
            .or_else(|| obj.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_gemini_conversation_id(s))
        {
            self.provider_result_meta.conversation_id = Some(conv_id.to_owned());
        }
        if obj
            .get("awaiting_tool_results")
            .or_else(|| obj.get("awaitingToolResults"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            self.provider_result_meta.awaiting_tool_results = true;
        }
        if obj
            .get("local_tool_drain")
            .or_else(|| obj.get("localToolDrain"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            self.provider_result_meta.local_tool_drain = true;
        }
        if let Some(model_ver) = obj
            .get("reported_model")
            .or_else(|| obj.get("reportedModel"))
            .or_else(|| obj.get("model_version"))
            .or_else(|| obj.get("modelVersion"))
            .or_else(|| obj.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.provider_model_version = Some(model_ver.to_owned());
        }
        if let Some(resp_id) = obj
            .get("response_id")
            .or_else(|| obj.get("responseId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.response_id = Some(resp_id.to_owned());
        }
    }

    fn alloc_block_index(&mut self) -> u32 {
        let idx = self.next_block_index;
        self.next_block_index += 1;
        idx
    }

    fn emit_pending_stop(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.emitted_stop || self.saw_terminal_error {
            return;
        }
        if let Some(fr) = self.pending_finish_reason.take() {
            self.emitted_stop = true;
            let reason = map_gemini_finish_reason(&fr, self.saw_tool_call);
            out.push(FlatStreamEvent::Stop {
                reason,
                stop_sequence: None,
                safeguard_results: None,
            });
        }
    }

    fn ensure_message_start(&mut self, chunk: &Value, out: &mut Vec<FlatStreamEvent>) {
        if self.emitted_message_start {
            return;
        }
        self.emitted_message_start = true;
        let msg_id = chunk
            .get("responseId")
            .or_else(|| chunk.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(self.provider_result_meta.response_id.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(generate_gemini_response_id);
        let default_model = if self.fallback_model.is_empty() {
            "gemini"
        } else {
            self.fallback_model.as_str()
        };
        let model = chunk
            .get("modelVersion")
            .or_else(|| chunk.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_model)
            .to_owned();
        out.push(FlatStreamEvent::MessageStart {
            message_id: msg_id,
            model,
            role: FlatRole::Assistant,
        });
    }

    fn process_gemini_object(
        &mut self,
        event_hint: Option<&str>,
        mut raw_obj: Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if event_hint == Some("kin_prompt_mask") {
            return self.consume_prompt_report(raw_obj);
        }
        if let Some(audit) = &self.prompt_audit
            && audit.steps == 0
        {
            if audit.sse || raw_obj.get("kin_prompt_mask").is_none() {
                return Err(DecodeError::MalformedFrame(
                    "missing kernel prompt report".into(),
                ));
            }
            self.consume_prompt_report(raw_obj["kin_prompt_mask"].take())?;
        }
        let outer_meta = raw_obj
            .get("craggeminiMeta")
            .and_then(Value::as_object)
            .cloned();
        let chunk = match raw_obj.get("response") {
            Some(inner) if inner.is_object() => inner.clone(),
            _ => raw_obj,
        };
        self.diag_frames_seen = self.diag_frames_seen.saturating_add(1);
        if let Some(obj) = chunk.as_object() {
            self.diag_last_chunk_keys.clear();
            for (i, k) in obj.keys().take(12).enumerate() {
                if i > 0 {
                    self.diag_last_chunk_keys.push(',');
                }
                self.diag_last_chunk_keys.push_str(k);
            }
            self.diag_provider_result = provider_result_diag(obj);
        }
        if let Some(meta_obj) = outer_meta.as_ref() {
            self.merge_provider_result_object(meta_obj);
        } else if let Some(meta_obj) = chunk.get("craggeminiMeta").and_then(Value::as_object) {
            self.merge_provider_result_object(meta_obj);
        }
        if outer_meta.is_none() && is_empty_candidate_heartbeat(&chunk) {
            out.push(FlatStreamEvent::KeepAlive);
            return Ok(());
        }

        // 1. Upstream error frame check (supports both Google `{"error":{"code":429,...}}`
        //    and CRAGGemini RawEnvelope `{"code":"gemini_quota_exhausted","error":"...","status":429,"upstream_status":429,"message":"..."}`)
        if event_hint == Some("error") || chunk.get("error").is_some_and(|e| !e.is_null()) {
            let err_val = chunk
                .get("error")
                .filter(|e| e.is_object())
                .unwrap_or(&chunk);
            let status = err_val
                .get("code")
                .and_then(Value::as_u64)
                .or_else(|| err_val.get("upstream_status").and_then(Value::as_u64))
                .or_else(|| err_val.get("status").and_then(Value::as_u64))
                .or_else(|| chunk.get("upstream_status").and_then(Value::as_u64))
                .or_else(|| chunk.get("status").and_then(Value::as_u64))
                .and_then(|c| u16::try_from(c).ok())
                .filter(|c| (400..=599).contains(c))
                .unwrap_or(502);
            let is_cooldown_fast_fail = err_val
                .get("cooldown_fast_fail")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || chunk
                    .get("cooldown_fast_fail")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            // Preserve exempt local/worker 429 codes (parity with `gateway_risk::is_gemini_non_ban_429_code`)
            // even when an object-shaped `error` also carries a generic `status`/`type`.
            let exempt_code = [
                err_val.get("code"),
                err_val.get("upstream_code"),
                err_val.get("worker_code"),
                err_val.get("type"),
                chunk.get("code"),
                chunk.get("upstream_code"),
                chunk.get("worker_code"),
                chunk.get("type"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|code| {
                matches!(
                    code.to_ascii_lowercase().as_str(),
                    "cooldown_fast_fail"
                        | "gemini_pool_overloaded"
                        | "gemini_no_account"
                        | "pool_exhausted"
                        | "pool_overloaded"
                        | "session_queue_timeout"
                )
            });
            let code_str = if is_cooldown_fast_fail {
                "cooldown_fast_fail"
            } else if let Some(exempt) = exempt_code {
                exempt
            } else {
                err_val
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| err_val.get("type").and_then(Value::as_str))
                    .or_else(|| err_val.get("code").and_then(Value::as_str))
                    .or_else(|| chunk.get("code").and_then(Value::as_str))
                    .unwrap_or("upstream_error")
            };
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    chunk
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    chunk
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Gemini upstream stream error")
                .to_owned();
            let lower_msg = msg.to_ascii_lowercase();
            let is_ctx_len = status != 429
                && (gateway_proto::wire::error_localize::is_context_length_exceeded_message(&msg)
                    || lower_msg.contains("context length")
                    || lower_msg.contains("exceeds the maximum number of tokens"));
            self.saw_terminal_error = true;
            self.last_error_json = serde_json::to_string(&chunk).ok();
            out.push(FlatStreamEvent::Error(CanonicalStreamError {
                code: CompactString::new(code_str),
                message: msg,
                status,
                retryable: matches!(status, 429 | 500 | 502 | 503 | 504 | 529),
                is_context_length_exceeded: is_ctx_len,
            }));
            return Ok(());
        }

        // 2. Provider telemetry frame (`kin_provider_result`)
        if event_hint == Some("kin_provider_result") {
            if let Some(obj) = chunk.as_object() {
                self.merge_provider_result_object(obj);
            }
            if let Some(usage_obj) = chunk
                .get("usageMetadata")
                .or_else(|| chunk.get("usage_metadata"))
                .and_then(Value::as_object)
            {
                self.emit_normalized_usage(usage_obj, out);
            } else if let Some(usage_obj) = chunk.get("usage").and_then(Value::as_object) {
                self.emit_provider_result_usage(usage_obj, out);
            }
            return Ok(());
        }

        // Capture native Gemini upstream evidence (`modelVersion` / `responseId`) for #2435 drain guard.
        if let Some(mv) = chunk
            .get("modelVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.provider_model_version = Some(mv.to_owned());
        }
        if self.provider_result_meta.response_id.is_none() {
            if let Some(rid) = chunk
                .get("responseId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.provider_result_meta.response_id = Some(rid.to_owned());
            }
        }

        // 3. Candidate parts & grounding
        let mut frame_finish_reason: Option<String> = None;
        if let Some(cands) = chunk.get("candidates").and_then(Value::as_array) {
            if cands.is_empty() {
                self.diag_empty_candidates_frames =
                    self.diag_empty_candidates_frames.saturating_add(1);
            }
            if let Some(cand) = cands.first() {
                self.ensure_message_start(&chunk, out);

                if let Some(parts) = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            self.diag_thought_parts = self.diag_thought_parts.saturating_add(1);
                        } else if part.get("functionCall").is_some() {
                            self.diag_tool_parts = self.diag_tool_parts.saturating_add(1);
                        } else if part.get("text").is_some() {
                            self.diag_text_parts = self.diag_text_parts.saturating_add(1);
                        }
                        self.decode_candidate_part(part, out);
                    }
                }

                if let Some(gm) = cand.get("groundingMetadata").filter(|v| v.is_object()) {
                    let idx = self.alloc_block_index();
                    let query = gm
                        .get("webSearchQueries")
                        .and_then(Value::as_array)
                        .and_then(|q| q.first())
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    out.push(FlatStreamEvent::SearchResult {
                        index: idx,
                        query,
                        payload: gm.clone(),
                    });
                }

                if let Some(raw_fr) = cand
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                {
                    if raw_fr.is_empty() || raw_fr.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED")
                    {
                        self.diag_saw_unspecified_finish_reason = true;
                    } else {
                        frame_finish_reason = Some(raw_fr.to_owned());
                    }
                }
            }

            // Preserve generated `inlineData` images returned across additional candidates (`candidateCount > 1`).
            for extra_cand in cands.iter().skip(1) {
                if let Some(parts) = extra_cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if part.as_object().is_some_and(|o| {
                            o.contains_key("inlineData") || o.contains_key("inline_data")
                        }) {
                            self.decode_candidate_part(part, out);
                        }
                    }
                }
            }
        }

        // 4. `usageMetadata` / `usage_metadata` (#22 Rule 6: `input_tokens = promptTokenCount - cachedContentTokenCount`)
        if let Some(usage_obj) = chunk
            .get("usageMetadata")
            .or_else(|| chunk.get("usage_metadata"))
            .and_then(Value::as_object)
        {
            self.diag_usage_frames = self.diag_usage_frames.saturating_add(1);
            self.ensure_message_start(&chunk, out);
            self.emit_normalized_usage(usage_obj, out);
        }

        // 5. Defer `finishReason` -> canonical `FlatStreamEvent::Stop` until `[DONE]` or `finish()`
        //    so any trailing usage-only `usageMetadata` frame precedes `Stop` for downstream encoders.
        if let Some(fr) = frame_finish_reason {
            self.saw_finish_reason = true;
            self.last_raw_finish_reason = Some(fr.clone());
            if !self.emitted_stop {
                self.pending_finish_reason = Some(fr);
            }
        }

        Ok(())
    }

    fn decode_candidate_part(&mut self, part: &Value, out: &mut Vec<FlatStreamEvent>) {
        let Some(obj) = part.as_object() else {
            return;
        };

        let sig = obj
            .get("thoughtSignature")
            .or_else(|| obj.get("thought_signature"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE)
                    && !gateway_proto::wire::gemini::is_mock_thought_signature(s)
            })
            .map(|s| {
                if let Some(ref acct) = self.origin_account_id {
                    gateway_proto::wire::gemini::record_gemini_signature_owner(s, acct.as_str());
                }
                VendorSignature::new(VendorProto::Gemini, self.origin_account_id.clone(), s)
            });

        let is_thought = obj.get("thought").and_then(Value::as_bool) == Some(true);

        // Case 1: Explicit `thought: true` part
        if is_thought {
            self.active_text_idx = None;
            let idx = match self.active_thinking_idx {
                Some(existing) => existing,
                None => {
                    let i = self.alloc_block_index();
                    self.active_thinking_idx = Some(i);
                    out.push(FlatStreamEvent::ThinkingStart {
                        index: i,
                        item_id: None,
                    });
                    i
                }
            };
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                if !t.is_empty() {
                    out.push(FlatStreamEvent::ThinkingDelta {
                        index: idx,
                        text: t.to_owned(),
                    });
                }
            }
            if let Some(vsig) = sig {
                out.push(FlatStreamEvent::ThinkingSignature {
                    index: idx,
                    signature: vsig,
                });
            }
            return;
        }

        // Case 2: `functionCall`
        if let Some(fc) = obj.get("functionCall").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            self.active_text_idx = None;

            let sig = sig.or_else(|| {
                fc.get("thoughtSignature")
                    .or_else(|| fc.get("thought_signature"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && !s.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE)
                            && !gateway_proto::wire::gemini::is_mock_thought_signature(s)
                    })
                    .map(|s| {
                        if let Some(ref acct) = self.origin_account_id {
                            gateway_proto::wire::gemini::record_gemini_signature_owner(
                                s,
                                acct.as_str(),
                            );
                        }
                        VendorSignature::new(VendorProto::Gemini, self.origin_account_id.clone(), s)
                    })
            });

            let raw_name = fc
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let clean_name = restore_inbound_gemini_tool_name(raw_name, self.id_map.as_ref());
            if clean_name.trim().is_empty() {
                return;
            }

            let idx = self.alloc_block_index();
            let raw_id = fc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let mut call_id = self
                .ids
                .resolve(raw_id.unwrap_or_default(), "call_", idx as usize);
            let mut observed_call_id = call_id.clone();
            if let Some(ref map) = self.id_map {
                let from_table = map.to_client_tool_id(&call_id);
                if from_table != call_id {
                    call_id = from_table.to_owned();
                    observed_call_id = call_id.clone();
                } else if raw_id.is_some() {
                    if let Some(seed) = map.tool_id_seed() {
                        let unmapped =
                            gateway_proto::tool_id::unmap_tool_use_id_from_account(seed, &call_id);
                        if unmapped != call_id {
                            observed_call_id = unmapped;
                        }
                    }
                }
            }

            let args_val = fc.get("args").cloned().unwrap_or_else(|| json!({}));
            let restored_args = restore_tool_call_args(args_val, &clean_name, self.id_map.as_ref());
            let args_json =
                serde_json::to_string(&restored_args).unwrap_or_else(|_| "{}".to_owned());

            self.saw_tool_call = true;
            self.observed_tool_calls.push(GeminiObservedToolCall {
                call_id: observed_call_id,
                raw_call_id: raw_id.map(ToOwned::to_owned),
                name: clean_name.clone(),
            });
            out.push(FlatStreamEvent::ToolCallStart {
                index: idx,
                call_id: call_id.clone(),
                name: clean_name,
                signature: sig,
                is_custom: false,
                namespace: None,
            });
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: idx,
                call_id: Some(call_id.clone()),
                partial_json: args_json,
            });
            out.push(FlatStreamEvent::ToolCallEnd {
                index: idx,
                call_id: Some(call_id),
            });
            return;
        }

        // Case 3: `inlineData` / `inline_data` media output
        if let Some(inline) = obj
            .get("inlineData")
            .or_else(|| obj.get("inline_data"))
            .and_then(Value::as_object)
        {
            self.active_thinking_idx = None;
            self.active_text_idx = None;
            let mime = inline
                .get("mimeType")
                .or_else(|| inline.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            if let Some(data) = inline.get("data").and_then(Value::as_str) {
                if !data.is_empty() {
                    let idx = self.alloc_block_index();
                    out.push(FlatStreamEvent::MediaOutput {
                        index: idx,
                        media: FlatMedia {
                            kind: infer_media_kind(mime),
                            media_type: CompactString::new(mime),
                            source: MediaSource::Base64 {
                                data: data.to_owned(),
                            },
                            detail: None,
                            filename: None,
                            context: None,
                            citations: None,
                            video_metadata: None,
                            media_resolution: None,
                            media_options: None,
                        },
                    });
                }
            }
            return;
        }

        // Case 4: `executableCode` / `codeExecutionResult`
        if let Some(exec) = obj.get("executableCode").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            let lang = exec
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("python")
                .to_ascii_lowercase();
            let code = exec.get("code").and_then(Value::as_str).unwrap_or("");
            if !code.is_empty() {
                let idx = match self.active_text_idx {
                    Some(i) => i,
                    None => {
                        let i = self.alloc_block_index();
                        self.active_text_idx = Some(i);
                        i
                    }
                };
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: format!("\n```{lang}\n{code}\n```\n"),
                    phase: None,
                });
            }
            return;
        }
        if let Some(res) = obj.get("codeExecutionResult").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            let output = res.get("output").and_then(Value::as_str).unwrap_or("");
            if !output.is_empty() {
                let idx = match self.active_text_idx {
                    Some(i) => i,
                    None => {
                        let i = self.alloc_block_index();
                        self.active_text_idx = Some(i);
                        i
                    }
                };
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: format!("\n```output\n{output}\n```\n"),
                    phase: None,
                });
            }
            return;
        }

        // Case 5: Regular `text` or trailing signature part
        let text_str = obj.get("text").and_then(Value::as_str).unwrap_or("");
        if text_str.is_empty() && sig.is_some() && self.active_thinking_idx.is_some() {
            let t_idx = self.active_thinking_idx.unwrap();
            out.push(FlatStreamEvent::ThinkingSignature {
                index: t_idx,
                signature: sig.unwrap(),
            });
            return;
        }

        if !text_str.is_empty() || sig.is_some() {
            self.active_thinking_idx = None;
            let idx = match self.active_text_idx {
                Some(i) => i,
                None => {
                    let i = self.alloc_block_index();
                    self.active_text_idx = Some(i);
                    i
                }
            };
            if !text_str.is_empty() {
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: text_str.to_owned(),
                    phase: None,
                });
            }
            if let Some(vsig) = sig {
                out.push(FlatStreamEvent::TextSignature {
                    index: idx,
                    signature: vsig,
                });
            }
        }
    }

    fn emit_normalized_usage(
        &mut self,
        usage_obj: &Map<String, Value>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let read_u64 = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|k| usage_obj.get(*k).and_then(Value::as_u64))
                .unwrap_or(0)
        };

        let prompt = read_u64(&["promptTokenCount", "prompt_token_count"]);
        let candidates = read_u64(&["candidatesTokenCount", "candidates_token_count"]);
        let thoughts = read_u64(&[
            "thoughtsTokenCount",
            "thoughts_token_count",
            "reasoning_tokens",
            "thinking_tokens",
        ]);
        let cached = read_u64(&["cachedContentTokenCount", "cached_content_token_count"]);
        let cache_creation = read_u64(&[
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheCreationInputTokenCount",
            "cache_creation_input_tokens",
        ]);
        let total = read_u64(&["totalTokenCount", "total_token_count"]);

        if prompt > 0 {
            self.cum_prompt_tokens = self.cum_prompt_tokens.max(prompt);
        }
        if candidates > 0 {
            self.cum_candidates_tokens = self.cum_candidates_tokens.max(candidates);
        }
        if thoughts > 0 {
            self.cum_thoughts_tokens = self.cum_thoughts_tokens.max(thoughts);
        }
        if cached > 0 {
            self.cum_cached_tokens = self.cum_cached_tokens.max(cached);
        }
        if cache_creation > 0 {
            self.cum_cache_creation_tokens = self.cum_cache_creation_tokens.max(cache_creation);
        }
        if total > 0 {
            self.cum_total_tokens = self.cum_total_tokens.max(total);
        }

        self.emit_cumulative_usage(out);
    }

    /// Normalizes CRAGGemini `event: kin_provider_result` `usage` payloads into the decoder's
    /// cumulative Gemini coordinates without double-counting thinking tokens or double-subtracting
    /// cached input tokens:
    /// - `input_tokens` is UNCACHED input (`promptTokenCount - cachedContentTokenCount`)
    /// - `output_tokens` is TOTAL output INCLUDING thoughts (`candidatesTokenCount + thoughtsTokenCount`)
    /// - `thinking_tokens` / `reasoning_tokens` is the thinking subset already included in `output_tokens`
    fn emit_provider_result_usage(
        &mut self,
        usage_obj: &Map<String, Value>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if usage_obj.contains_key("promptTokenCount")
            || usage_obj.contains_key("prompt_token_count")
            || usage_obj.contains_key("candidatesTokenCount")
            || usage_obj.contains_key("candidates_token_count")
        {
            self.emit_normalized_usage(usage_obj, out);
            return;
        }

        let read_u64 = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|k| usage_obj.get(*k).and_then(Value::as_u64))
                .unwrap_or(0)
        };

        let input_uncached = read_u64(&["input_tokens"]);
        let cached = read_u64(&[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cachedContentTokenCount",
            "cached_content_token_count",
        ]);
        let cache_creation = read_u64(&[
            "cache_creation_input_tokens",
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheCreationInputTokenCount",
        ]);
        let output_total = read_u64(&["output_tokens"]);
        let thoughts = read_u64(&[
            "thinking_tokens",
            "reasoning_tokens",
            "thoughtsTokenCount",
            "thoughts_token_count",
        ]);
        let total = read_u64(&["total_tokens", "totalTokenCount", "total_token_count"]);

        let prompt_incl_cache = input_uncached.saturating_add(cached);
        if prompt_incl_cache > 0 {
            self.cum_prompt_tokens = self.cum_prompt_tokens.max(prompt_incl_cache);
        }
        if cached > 0 {
            self.cum_cached_tokens = self.cum_cached_tokens.max(cached);
        }
        if cache_creation > 0 {
            self.cum_cache_creation_tokens = self.cum_cache_creation_tokens.max(cache_creation);
        }
        if thoughts > 0 {
            self.cum_thoughts_tokens = self.cum_thoughts_tokens.max(thoughts);
        }
        let candidates = output_total.saturating_sub(self.cum_thoughts_tokens);
        if candidates > 0 {
            self.cum_candidates_tokens = self.cum_candidates_tokens.max(candidates);
        }
        if total > 0 {
            self.cum_total_tokens = self.cum_total_tokens.max(total);
        }

        self.emit_cumulative_usage(out);
    }

    fn emit_cumulative_usage(&self, out: &mut Vec<FlatStreamEvent>) {
        let output_tokens = self.cum_candidates_tokens + self.cum_thoughts_tokens;
        let prompt_raw = if self.cum_prompt_tokens > 0 {
            self.cum_prompt_tokens
        } else if self.cum_total_tokens > output_tokens {
            self.cum_total_tokens - output_tokens
        } else {
            self.cum_cached_tokens
        };
        let effective_cached = self.cum_cached_tokens.min(prompt_raw);
        // #22 Rule 6: `input_tokens = PromptTokens - cachedContentTokenCount`
        let input_tokens = prompt_raw.saturating_sub(effective_cached);

        out.push(FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_read_input_tokens: (effective_cached > 0).then_some(effective_cached),
            cache_creation_input_tokens: (self.cum_cache_creation_tokens > 0)
                .then_some(self.cum_cache_creation_tokens),
            cache_creation_5m_tokens: None,
            cache_creation_1h_tokens: None,
            reasoning_tokens: (self.cum_thoughts_tokens > 0).then_some(self.cum_thoughts_tokens),
            ..FlatUsage::default()
        }));
    }

    fn drain_complete_json_objects(
        &mut self,
        event_hint: Option<&str>,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let bytes = self.json_stream_buf.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut in_string = false;
        let mut escape = false;
        let mut brace_depth = 0usize;
        let mut obj_start: Option<usize> = None;
        let mut consumed_until = 0usize;
        let mut extracted: Vec<String> = Vec::new();

        while i < len {
            let b = bytes[i];
            if in_string {
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }

            match b {
                b'"' => {
                    if brace_depth == 0 {
                        return Err(DecodeError::MalformedFrame(
                            "unexpected top-level string literal in Gemini stream".to_owned(),
                        ));
                    }
                    in_string = true;
                }
                b'{' => {
                    if brace_depth == 0 {
                        obj_start = Some(i);
                    }
                    brace_depth += 1;
                }
                b'}' => {
                    if brace_depth == 0 {
                        return Err(DecodeError::MalformedFrame(
                            "unmatched closing '}' in Gemini stream".to_owned(),
                        ));
                    }
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        let start = obj_start.take().unwrap();
                        extracted.push(self.json_stream_buf[start..=i].to_owned());
                        consumed_until = i + 1;
                    }
                }
                b'[' | b']' | b',' | b' ' | b'\t' | b'\r' | b'\n' if brace_depth == 0 => {
                    consumed_until = i + 1;
                }
                _ if brace_depth == 0 => {
                    return Err(DecodeError::MalformedFrame(format!(
                        "unexpected byte 0x{b:02x} outside JSON object in Gemini stream"
                    )));
                }
                _ => {}
            }
            i += 1;
        }

        if consumed_until > 0 {
            self.json_stream_buf.drain(..consumed_until);
        }

        for raw_json in extracted {
            let val: Value = serde_json::from_str(&raw_json)?;
            self.process_gemini_object(event_hint, val, out)?;
        }

        Ok(())
    }
}

/// `{"candidates":[{"content":{"role":"model","parts":[]},"index":0}]}` (the `?alt=sse`
/// keepalive frame, `gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME`): only candidates with no parts,
/// finish reason or other fields, and nothing else at the top level. It must not open the message
/// (which would lose the real `responseId` / `modelVersion` of the first content chunk).
fn is_empty_candidate_heartbeat(chunk: &Value) -> bool {
    let Some(obj) = chunk.as_object() else {
        return false;
    };
    if obj.len() != 1 {
        return false;
    }
    let Some(cands) = obj.get("candidates").and_then(Value::as_array) else {
        return false;
    };
    !cands.is_empty()
        && cands.iter().all(|c| {
            let Some(c) = c.as_object() else {
                return false;
            };
            c.keys().all(|k| k == "content" || k == "index")
                && c.get("content").is_some_and(|content| {
                    content.as_object().is_some_and(|co| {
                        co.keys().all(|k| k == "role" || k == "parts")
                            && co
                                .get("parts")
                                .is_none_or(|p| p.as_array().is_some_and(Vec::is_empty))
                    })
                })
        })
}

impl UpstreamEventDecoder for GeminiUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "gemini_upstream_decoder"
    }

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed == "[DONE]" {
            if !self.json_stream_buf.trim().is_empty() {
                self.drain_complete_json_objects(event, out)?;
            }
            self.emit_pending_stop(out);
            return Ok(());
        }
        if trimmed.starts_with(':') {
            out.push(FlatStreamEvent::KeepAlive);
            return Ok(());
        }

        // Support raw SSE line blocks (`event: ...\ndata: {...}`) if passed unparsed, as well as
        // pre-extracted `data` payloads (both SSE JSON objects and JSON Array chunks).
        if self.json_stream_buf.is_empty()
            && (trimmed.starts_with("data:") || trimmed.starts_with("event:"))
        {
            let mut cur_event: Option<&str> = event;
            for line in trimmed.lines() {
                let l = line.trim();
                if let Some(ev) = l.strip_prefix("event:") {
                    cur_event = Some(ev.trim());
                } else if let Some(d) = l.strip_prefix("data:") {
                    let d_trim = d.trim();
                    if d_trim.is_empty() {
                        continue;
                    }
                    if d_trim == "[DONE]" {
                        if !self.json_stream_buf.trim().is_empty() {
                            self.drain_complete_json_objects(cur_event, out)?;
                        }
                        self.emit_pending_stop(out);
                        continue;
                    }
                    self.json_stream_buf.push_str(d_trim);
                    self.drain_complete_json_objects(cur_event, out)?;
                }
            }
            return Ok(());
        }

        // Fast typed single-part text/thought delta path: avoids json_stream_buf copy + Value DOM.
        if self.json_stream_buf.is_empty()
            && !matches!(event, Some("kin_provider_result" | "kin_prompt_mask"))
            && self.prompt_audit.as_ref().is_none_or(|a| a.steps > 0)
            && trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && !trimmed.contains("\"error\"")
            && !trimmed.contains("\"usageMetadata\"")
            && !trimmed.contains("\"usage_metadata\"")
            && !trimmed.contains("\"finishReason\"")
            && !trimmed.contains("\"functionCall\"")
            && !trimmed.contains("\"thoughtSignature\"")
            && !trimmed.contains("\"thought_signature\"")
            && !trimmed.contains("\"groundingMetadata\"")
            && !trimmed.contains("\"inlineData\"")
            && !trimmed.contains("\"inline_data\"")
            && !trimmed.contains("\"executableCode\"")
            && !trimmed.contains("\"codeExecutionResult\"")
        {
            #[derive(Deserialize)]
            struct FastGeminiChunk<'a> {
                #[serde(rename = "modelVersion", default, borrow)]
                model_version: Option<std::borrow::Cow<'a, str>>,
                #[serde(rename = "responseId", default, borrow)]
                response_id: Option<std::borrow::Cow<'a, str>>,
                #[serde(borrow)]
                candidates: [FastGeminiCand<'a>; 1],
            }
            #[derive(Deserialize)]
            struct FastGeminiCand<'a> {
                #[serde(default, borrow)]
                content: Option<FastGeminiContent<'a>>,
            }
            #[derive(Deserialize)]
            struct FastGeminiContent<'a> {
                #[serde(borrow)]
                parts: [FastGeminiPart<'a>; 1],
            }
            #[derive(Deserialize)]
            struct FastGeminiPart<'a> {
                #[serde(default)]
                thought: Option<bool>,
                #[serde(default, borrow)]
                text: Option<std::borrow::Cow<'a, str>>,
            }

            if let Ok(fc) = serde_json::from_str::<FastGeminiChunk<'_>>(trimmed) {
                if let Some(mv) = fc
                    .model_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if self.provider_result_meta.provider_model_version.as_deref() != Some(mv) {
                        self.provider_result_meta.provider_model_version = Some(mv.to_owned());
                    }
                }
                if self.provider_result_meta.response_id.is_none()
                    && let Some(rid) = fc
                        .response_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    self.provider_result_meta.response_id = Some(rid.to_owned());
                }
                if !self.emitted_message_start {
                    self.emitted_message_start = true;
                    let default_model = if self.fallback_model.is_empty() {
                        "gemini"
                    } else {
                        self.fallback_model.as_str()
                    };
                    let model = fc
                        .model_version
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(self.provider_result_meta.provider_model_version.as_deref())
                        .unwrap_or(default_model)
                        .to_owned();
                    let msg_id = fc
                        .response_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(self.provider_result_meta.response_id.as_deref())
                        .map(str::to_owned)
                        .unwrap_or_else(generate_gemini_response_id);
                    out.push(FlatStreamEvent::MessageStart {
                        message_id: msg_id,
                        model,
                        role: FlatRole::Assistant,
                    });
                }
                if let Some(content) = fc.candidates.into_iter().next().and_then(|c| c.content) {
                    for part in content.parts {
                        if part.thought == Some(true) {
                            self.active_text_idx = None;
                            let idx = match self.active_thinking_idx {
                                Some(existing) => existing,
                                None => {
                                    let i = self.alloc_block_index();
                                    self.active_thinking_idx = Some(i);
                                    out.push(FlatStreamEvent::ThinkingStart {
                                        index: i,
                                        item_id: None,
                                    });
                                    i
                                }
                            };
                            if let Some(t) = part.text
                                && !t.is_empty()
                            {
                                out.push(FlatStreamEvent::ThinkingDelta {
                                    index: idx,
                                    text: t.into_owned(),
                                });
                            }
                        } else if let Some(t) = part.text
                            && !t.is_empty()
                        {
                            self.active_thinking_idx = None;
                            let idx = match self.active_text_idx {
                                Some(i) => i,
                                None => {
                                    let i = self.alloc_block_index();
                                    self.active_text_idx = Some(i);
                                    i
                                }
                            };
                            out.push(FlatStreamEvent::TextDelta {
                                index: idx,
                                text: t.into_owned(),
                                phase: None,
                            });
                        }
                    }
                }
                return Ok(());
            }
        }

        self.json_stream_buf.push_str(data);
        self.drain_complete_json_objects(event, out)
    }

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if !self.json_stream_buf.trim().is_empty() {
            self.drain_complete_json_objects(None, out)?;
            let leftover = self
                .json_stream_buf
                .trim()
                .trim_matches(|c| matches!(c, '[' | ']' | ','));
            if !leftover.trim().is_empty() {
                return Err(DecodeError::MalformedFrame(
                    "truncated Gemini JSON stream: unclosed object at EOF".to_owned(),
                ));
            }
            self.json_stream_buf.clear();
        }

        if self.saw_terminal_error {
            return Ok(());
        }

        if !self.saw_finish_reason {
            tracing::warn!(
                target: "gateway_platform::gemini_truncated",
                account_id = %self.origin_account_id.as_deref().unwrap_or(""),
                model = %self.fallback_model,
                frames_seen = self.diag_frames_seen,
                emitted_message_start = self.emitted_message_start,
                text_parts = self.diag_text_parts,
                thought_parts = self.diag_thought_parts,
                tool_parts = self.diag_tool_parts,
                usage_frames = self.diag_usage_frames,
                empty_candidates_frames = self.diag_empty_candidates_frames,
                saw_unspecified_finish_reason = self.diag_saw_unspecified_finish_reason,
                saw_tool_call = self.saw_tool_call,
                saw_terminal_error = self.saw_terminal_error,
                last_chunk_keys = %self.diag_last_chunk_keys,
                provider_result = %self.diag_provider_result,
                leftover_buf_len = self.json_stream_buf.len(),
                "truncated Gemini stream: missing terminal finishReason"
            );
            return Err(DecodeError::MalformedFrame(
                "truncated Gemini stream: missing terminal finishReason".to_owned(),
            ));
        }

        self.emit_pending_stop(out);
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        self.process_gemini_object(None, val.clone(), out)?;
        self.finish(out)
    }
}

fn restore_inbound_gemini_tool_name(raw: &str, id_map: Option<&AttemptIdMap>) -> String {
    let stripped = gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(raw);
    if let Some(map) = id_map {
        let mapped = map.to_client_tool_name(stripped);
        if mapped != stripped {
            return mapped.to_owned();
        }
    }
    let without_lead = stripped
        .strip_prefix(gateway_proto::wire::gemini::GEMINI_WIRE_TOOL_NAME_LEAD)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(stripped);
    if let Some(map) = id_map {
        return map.to_client_tool_name(without_lead).to_owned();
    }
    without_lead.to_owned()
}

fn restore_tool_call_args(
    args_val: Value,
    client_tool_name: &str,
    id_map: Option<&AttemptIdMap>,
) -> Value {
    let Value::Object(obj) = args_val else {
        return json!({});
    };
    let mut out = Map::with_capacity(obj.len());
    for (k, v) in obj {
        let restored_key = if let Some(map) = id_map {
            map.to_client_tool_param(client_tool_name, &k).to_owned()
        } else if k == "_client_toolSummary" {
            "toolSummary".to_owned()
        } else {
            k
        };
        out.insert(restored_key, v);
    }
    Value::Object(out)
}

fn infer_media_kind(mime: &str) -> MediaKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MediaKind::Image
    } else if lower.starts_with("audio/") {
        MediaKind::Audio
    } else if lower.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

/// The kernel's own verdict on the turn, for the truncated-stream log. Flags and short machine
/// codes only, never free text.
fn provider_result_diag(obj: &Map<String, Value>) -> String {
    let mut out = String::new();
    for key in [
        "finish_reason",
        "provider_complete",
        "visible_output",
        "awaiting_tool_results",
        "local_tool_drain",
        "session_mode",
    ] {
        let value = match obj.get(key) {
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Null) => "null".to_owned(),
            Some(Value::String(code))
                if code.len() <= 64
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
            {
                code.clone()
            }
            Some(_) => "other".to_owned(),
            None => continue,
        };
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(key);
        out.push('=');
        out.push_str(&value);
    }
    out
}

fn map_gemini_finish_reason(raw: &str, saw_tool_call: bool) -> FlatStopReason {
    match raw.trim().to_ascii_uppercase().as_str() {
        "STOP" => {
            if saw_tool_call {
                FlatStopReason::ToolUse
            } else {
                FlatStopReason::EndTurn
            }
        }
        "MAX_TOKENS" => FlatStopReason::MaxTokens,
        "CONTENT_FILTER" => FlatStopReason::ContentFilter,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
        | "LANGUAGE" => FlatStopReason::Refusal,
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => {
            if saw_tool_call {
                FlatStopReason::ToolUse
            } else {
                FlatStopReason::Other(CompactString::new(raw.trim()))
            }
        }
        other => FlatStopReason::Other(CompactString::new(other.to_ascii_lowercase())),
    }
}

#[cfg(test)]
mod tests;
