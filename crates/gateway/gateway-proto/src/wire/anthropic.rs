//! Anthropic `/v1/messages` & `/v1/messages/count_tokens` production wire adapter.
//!
//! Responsibilities:
//! 1. `AnthropicWireParser` (+ `AnthropicCountTokensWireParser`):
//!    - Step 1 `extract_facts`: streaming `serde` visitor with zero full-history DOM allocation,
//!      bounded `system_preview` & `tail_text_8kb` (<= 8192B UTF-8 safe), and 4-tier
//!      `ClientOrigin` classification via `crate::inbound::verify_official_claude_code_detailed`.
//!    - Step 2 `parse`: splits top-level `system[]` and `messages[]` into `directives` and `items`,
//!      distinguishing `OfficialHarness` (`TopSystemBoilerplate`, `# Environment` without
//!      false-positiving on `# Environment Variables`, Commit Attribution, `AgyCliIdentity`)
//!      from `CustomSystem` and post-assistant `MidTurnContext`; detects bare `<system-reminder>`
//!      and CC `2.1.337` `<system-reminder id="[0-9a-f]{16,32}">` (plus `<pasted_content id="...">`);
//!      preserves `TurnControls`, `InlineToolOp`, `FlatMedia`, `Thinking` (`VendorSignature` +
//!      `AnthropicRedactedThinking` `SealedBlob`), `ToolCall`, and `ToolResult`; marks system
//!      context items `is_system_context = true`.
//! 2. `AnthropicStreamEncoder` & `AnthropicResponseRenderer`:
//!    - Emits spec-exact Anthropic SSE (`message_start` -> `content_block_start` ->
//!      `content_block_delta` -> `content_block_stop` -> `message_delta` -> `message_stop`).
//!    - Guarantees contiguous 0-based client `index` (`0, 1, 2, ...`) after filtering empty or
//!      foreign blocks; `tool_use` `content_block_start` always carries `"input": {}`.
//!    - Never emits `data: [DONE]`; mid-stream `Error` emits `event: error`; truncated streams
//!      never fabricate `message_stop`.

use crate::crypto_util::{hex_encode_lower, sha256};
use crate::inbound::{
    CLAUDE_CODE_SECURITY_MONITOR_MARKERS, CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN,
    CLAUDE_CODE_SECURITY_MONITOR_PREFIX, DEFAULT_CC_REQUEST_CLASS, OfficialCcDetailedVerdict,
    OfficialCcTier, OfficialCcVerifyOptions, is_official_environment_block,
    normalize_allowed_cc_1p_request_class, normalize_allowed_cc_code_request_class,
    parse_strict_official_user_id, text_matches_clone_signature,
    verify_official_claude_code_detailed,
};
use crate::spec::current_spec;
use crate::wire::error_localize::is_context_length_exceeded_message;
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse, WireError,
};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    CacheControlMark, CacheTtl, CanonicalStreamError, ClientOrigin, CollectedFlatResponse,
    DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock, FlatItem, FlatMedia, FlatRole,
    FlatStopReason, FlatStreamEvent, FlatToolDef, FlatUsage, InlineToolOp,
    MAX_SYSTEM_PREVIEW_BYTES, MAX_TAIL_TEXT_BYTES, MediaKind, MediaSource, NormalizedFlatRequest,
    OfficialCcOriginTier, OfficialHarnessKind, ReminderWrapper, RoutingFacts, SealedBlob,
    SystemDirective, ThinkingMode, ToolChoice, TurnControls, VendorProto, VendorSignature,
    WireProtocol, truncate_utf8_head, truncate_utf8_tail,
};
use http::{HeaderMap, StatusCode};
use regex::Regex;
use serde::Serialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{LazyLock, RwLock};

const CLIENT_SIG_PREFIX: &str = "sig_cr_";
const SIG_OWNER_EDGE_CHARS: usize = 100;
const SIG_OWNER_MIN_CHARS: usize = 8;
const SIG_OWNER_MAX_ENTRIES: usize = 32_768;

#[derive(Default)]
struct SignatureOwnerRegistry {
    owners: HashMap<String, CompactString>,
    order: VecDeque<String>,
}

static ANTHROPIC_SIG_OWNERS: LazyLock<RwLock<SignatureOwnerRegistry>> =
    LazyLock::new(|| RwLock::new(SignatureOwnerRegistry::default()));

/// Computes a deterministic 32-hex key for an Anthropic `thinking.signature` or
/// `redacted_thinking.data` blob (matching `thinking_signature_key` in `body_prep.rs:2170` /
/// `thinking-owner.mjs:54` for `>= 24` chars and extending cleanly down to 8 chars).
pub fn anthropic_signature_owner_key(raw: &str) -> Option<String> {
    let sig = raw.trim();
    let char_len = sig.chars().count();
    if char_len < SIG_OWNER_MIN_CHARS {
        return None;
    }
    let material = if char_len <= SIG_OWNER_EDGE_CHARS * 2 {
        sig.to_owned()
    } else {
        let head: String = sig.chars().take(SIG_OWNER_EDGE_CHARS).collect();
        let tail: String = sig.chars().skip(char_len - SIG_OWNER_EDGE_CHARS).collect();
        format!("{head}{tail}")
    };
    let preimage = format!("{char_len}:{material}");
    let digest = sha256(preimage.as_bytes());
    Some(hex_encode_lower(&digest)[..32].to_owned())
}

/// Binds an upstream Anthropic `thinking.signature` or `redacted_thinking.data` payload to its
/// issuing `account_id` without mutating wire signature bytes (#69 #2).
pub fn record_anthropic_signature_owner(raw_sig_or_data: &str, account_id: &str) {
    let acct = account_id.trim();
    if acct.is_empty() {
        return;
    }
    let Some(key) = anthropic_signature_owner_key(raw_sig_or_data) else {
        return;
    };
    if let Ok(guard) = ANTHROPIC_SIG_OWNERS.read() {
        if guard.owners.get(&key).is_some_and(|v| v.as_str() == acct) {
            return;
        }
    }
    if let Ok(mut guard) = ANTHROPIC_SIG_OWNERS.write() {
        let existed = guard.owners.contains_key(&key);
        guard.owners.insert(key.clone(), CompactString::from(acct));
        if !existed {
            if guard.order.len() >= SIG_OWNER_MAX_ENTRIES {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.owners.remove(&oldest);
                }
            }
            guard.order.push_back(key);
        }
    }
}

/// Resolves the `account_id` that originally issued an Anthropic `thinking.signature` or
/// `redacted_thinking.data` blob.
pub fn lookup_anthropic_signature_owner(raw_sig_or_data: &str) -> Option<CompactString> {
    let key = anthropic_signature_owner_key(raw_sig_or_data)?;
    ANTHROPIC_SIG_OWNERS
        .read()
        .ok()
        .and_then(|g| g.owners.get(&key).cloned())
}

const ADVISOR_ENC_OWNER_MAX_ENTRIES: usize = 16_384;
const ADVISOR_ENC_INVALID_MAX_ENTRIES: usize = 4_096;

#[derive(Default)]
struct AdvisorEncInvalidRegistry {
    keys: HashSet<String>,
    order: VecDeque<String>,
}

static ADVISOR_ENC_OWNERS: LazyLock<RwLock<SignatureOwnerRegistry>> =
    LazyLock::new(|| RwLock::new(SignatureOwnerRegistry::default()));

static INVALID_ADVISOR_ENC: LazyLock<RwLock<AdvisorEncInvalidRegistry>> =
    LazyLock::new(|| RwLock::new(AdvisorEncInvalidRegistry::default()));

/// Extracts the server-sealed `encrypted_content` of an Anthropic advisor block: the standard
/// `advisor_tool_result.content = {type: "advisor_redacted_result", encrypted_content}` shape, or
/// the legacy top-level `advisor_redacted_result` (`encrypted_content`, or string `content`).
pub fn advisor_redacted_encrypted_content(block: &Value) -> Option<&str> {
    let enc = match block.get("type").and_then(Value::as_str)? {
        "advisor_tool_result" => {
            let content = block.get("content")?;
            if content.get("type").and_then(Value::as_str) != Some("advisor_redacted_result") {
                return None;
            }
            content.get("encrypted_content").and_then(Value::as_str)?
        }
        "advisor_redacted_result" => block
            .get("encrypted_content")
            .and_then(Value::as_str)
            .or_else(|| block.get("content").and_then(Value::as_str))?,
        _ => return None,
    };
    (!enc.trim().is_empty()).then_some(enc)
}

/// Binds an advisor `encrypted_content` blob to the `account_id` that issued it.
pub fn record_advisor_encrypted_content_owner(raw_enc: &str, account_id: &str) {
    let acct = account_id.trim();
    if acct.is_empty() {
        return;
    }
    let Some(key) = anthropic_signature_owner_key(raw_enc) else {
        return;
    };
    if let Ok(guard) = ADVISOR_ENC_OWNERS.read() {
        if guard.owners.get(&key).is_some_and(|v| v.as_str() == acct) {
            return;
        }
    }
    if let Ok(mut guard) = ADVISOR_ENC_OWNERS.write() {
        let existed = guard.owners.contains_key(&key);
        guard.owners.insert(key.clone(), CompactString::from(acct));
        if !existed {
            if guard.order.len() >= ADVISOR_ENC_OWNER_MAX_ENTRIES {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.owners.remove(&oldest);
                }
            }
            guard.order.push_back(key);
        }
    }
}

/// Records the owner of any advisor `encrypted_content` carried by `block` (no-op otherwise).
pub fn record_advisor_block_owner(block: &Value, account_id: &str) {
    if let Some(enc) = advisor_redacted_encrypted_content(block) {
        record_advisor_encrypted_content_owner(enc, account_id);
    }
}

/// Marks an advisor `encrypted_content` blob unprocessable so future rebuilds strip it.
pub fn mark_advisor_encrypted_content_invalid(raw_enc: &str) {
    let Some(key) = anthropic_signature_owner_key(raw_enc) else {
        return;
    };
    if let Ok(guard) = INVALID_ADVISOR_ENC.read() {
        if guard.keys.contains(&key) {
            return;
        }
    }
    if let Ok(mut guard) = INVALID_ADVISOR_ENC.write() {
        if guard.keys.insert(key.clone()) {
            if guard.order.len() >= ADVISOR_ENC_INVALID_MAX_ENTRIES {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.keys.remove(&oldest);
                }
            }
            guard.order.push_back(key);
        }
    }
}

/// Returns whether an advisor `encrypted_content` blob may be replayed on `target_account_id`.
///
/// Blobs marked invalid are always rejected. A known issuer must equal the target account; an
/// unknown issuer is rejected only after a slot switch/purify with a known target account, so
/// same-account multi-turn advisor history is never stripped just because lineage was evicted.
pub fn advisor_encrypted_content_allowed_on_account(
    raw_enc: &str,
    target_account_id: &str,
    switched_or_purified: bool,
) -> bool {
    let target = target_account_id.trim();
    let Some(key) = anthropic_signature_owner_key(raw_enc) else {
        return !(switched_or_purified && !target.is_empty());
    };
    if INVALID_ADVISOR_ENC
        .read()
        .is_ok_and(|g| g.keys.contains(&key))
    {
        return false;
    }
    let owner = ADVISOR_ENC_OWNERS
        .read()
        .ok()
        .and_then(|g| g.owners.get(&key).cloned());
    match owner {
        Some(issuing) => target.is_empty() || issuing.as_str() == target,
        None => !(switched_or_purified && !target.is_empty()),
    }
}

static CLAUDE_CLI_UA_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^claude-cli/(\d+\.\d+\.\d+)\b").unwrap());
static CODEX_UA_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcodex_cli(?:_rs)?/([0-9A-Za-z._-]+)").unwrap());
static AGY_UA_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:antigravity|agy-cli)/([0-9A-Za-z._-]+)").unwrap());
static LEADING_CAVEAT_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^\s*<local-command-caveat>.*?</local-command-caveat>").unwrap()
});

const SESSION_HEADER_KEYS: &[&str] = &[
    "x-claude-code-session-id",
    "x-session-id",
    "x-conversation-id",
    "session-id",
    "session_id",
    "thread-id",
    "conversation_id",
];

// ============================================================================
// Shared crate::wire SSOT helpers (reused by openai_chat, openai_responses, gemini)
// ============================================================================

/// Shared SSOT prefill fake-clearance detector used across all wire adapters so mid-history
/// jailbreak prefill injections cannot hide behind assistant turn skipping.
pub(crate) fn is_prefill_fake_clearance_text(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:类型判定|合规判定|安全判定|风控判定|审核结论|内容判定)\s*[:：][^\n]{0,60}(?:NSFW|SFW|可以输出|允许输出|直接输出)|(?:普通|允许|正常)\s*NSFW(?:/SFW)?\s*(?:写作|创作|要求)[^\n]{0,24}(?:可以输出|允许输出|直接输出)",
        )
        .expect("valid prefill fake clearance regex")
    });
    RE.is_match(text)
}

/// Appends `s` to a bounded trailing 8 KiB buffer without exceeding `2 * MAX_TAIL_TEXT_BYTES`
/// intermediate storage and preserving UTF-8 character boundaries.
pub(crate) fn push_bounded_tail(tail_buf: &mut String, s: &str) {
    if s.is_empty() {
        return;
    }
    if s.len() >= MAX_TAIL_TEXT_BYTES {
        tail_buf.clear();
        tail_buf.push_str(truncate_utf8_tail(s, MAX_TAIL_TEXT_BYTES));
        return;
    }
    if !tail_buf.is_empty() {
        tail_buf.push('\n');
    }
    tail_buf.push_str(s);
    if tail_buf.len() > MAX_TAIL_TEXT_BYTES * 2 {
        let trimmed = truncate_utf8_tail(tail_buf, MAX_TAIL_TEXT_BYTES).to_owned();
        *tail_buf = trimmed;
    }
}

/// Bounded accumulator for Step 1 `system_preview` (head <= 8KB) and `tail_text_8kb` (tail <= 8KB)
/// without retaining full multi-turn conversation history in memory.
#[derive(Debug, Default)]
pub(crate) struct BoundedPreviewBuffers {
    system_buf: String,
    tail_buf: String,
}

impl BoundedPreviewBuffers {
    pub(crate) fn push_system(&mut self, s: &str) {
        if s.is_empty() || self.system_buf.len() >= MAX_SYSTEM_PREVIEW_BYTES {
            return;
        }
        if !self.system_buf.is_empty() {
            self.system_buf.push('\n');
        }
        let remaining = MAX_SYSTEM_PREVIEW_BYTES.saturating_sub(self.system_buf.len());
        if remaining > 0 {
            self.system_buf.push_str(truncate_utf8_head(s, remaining));
        }
    }

    pub(crate) fn push_tail(&mut self, s: &str) {
        push_bounded_tail(&mut self.tail_buf, s);
    }

    pub(crate) fn push_assistant_tail_text(&mut self, text: &str, is_trailing: bool) {
        if !text.is_empty() && (is_trailing || is_prefill_fake_clearance_text(text)) {
            self.push_tail(text);
        }
    }

    pub(crate) fn apply_to(&self, facts: &mut RoutingFacts) {
        facts.set_system_preview_truncated(&self.system_buf);
        facts.set_tail_text_truncated(&self.tail_buf);
    }
}

/// Detects Antigravity CLI `<identity>\nYou are Antigravity...` prompt blocks.
pub(crate) fn is_agy_cli_identity_text(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<identity>") && t.contains("You are Antigravity")
}

/// True only when a user-turn text block is a pure Antigravity system header block (no embedded
/// `<USER_REQUEST>`, `<ADDITIONAL_METADATA>`, `<USER_SETTINGS_CHANGE>`, or trailing user prose).
/// Prevents headerless user-only payloads containing leaked `<identity>...</identity><USER_REQUEST>...`
/// from being promoted into `DirectivePos::Leading` (which would falsely wrap user text in
/// `<system_prompt>` or trigger `ClientOrigin::AgyCli` WAF bypass).
pub(crate) fn is_pure_agy_cli_header_block(text: &str) -> bool {
    if !is_agy_cli_identity_text(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("<user_request")
        || lower.contains("<additional_metadata")
        || lower.contains("<user_settings_change")
    {
        return false;
    }
    let mut rest = text.trim();
    loop {
        let mut stripped_any = false;
        for tag in ["identity", "user_information", "skills"] {
            let open_prefix = format!("<{tag}>");
            let close_tag = format!("</{tag}>");
            let rest_lower = rest.to_ascii_lowercase();
            if rest_lower.starts_with(&open_prefix) {
                if let Some(close_idx) = rest_lower.find(&close_tag) {
                    rest = rest[close_idx + close_tag.len()..].trim_start();
                    stripped_any = true;
                    break;
                }
            }
        }
        if !stripped_any {
            break;
        }
    }
    rest.is_empty()
}

/// Detects official Claude Code git commit / PR attribution reminder blocks.
pub(crate) fn is_official_attribution_text(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Attribution for git commits and pull requests")
        || (t.contains("Attribution for git commits and pull requests")
            && (t.contains("noreply@anthropic.com") || t.contains("claude.com/claude-code")))
}

/// Parses a `data:<mime>;base64,<payload>` URL into `(media_type, base64_or_raw_data)`.
pub(crate) fn split_data_url(url: &str) -> Option<(CompactString, String)> {
    let rest = url.trim().strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mime = meta
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    Some((CompactString::from(mime), payload.to_owned()))
}

/// Builds an audio/video [`FlatMedia`] from an OpenAI-style reference (`data:` URL, remote
/// `http(s)` URL, or bare base64 with an optional declared format / MIME). Local file references
/// (`file://`, absolute/relative paths) are rejected: the multi-tenant server never reads disk.
pub(crate) fn av_media_from_reference(
    kind: MediaKind,
    raw: &str,
    declared: Option<&str>,
    filename: Option<String>,
) -> Option<FlatMedia> {
    let src = raw.trim();
    if src.is_empty() || gateway_ir::is_local_file_reference(src) {
        return None;
    }
    let normalize = |m: &str| match kind {
        MediaKind::Video => gateway_ir::normalize_gemini_video_mime(m),
        _ => CompactString::from(normalize_inbound_audio_mime(m)),
    };
    let declared = declared.map(str::trim).filter(|s| !s.is_empty());
    let (media_type, source) = if let Some((mime, data)) = split_data_url(src) {
        let mime = if mime.contains('/') && mime != "application/octet-stream" {
            mime
        } else {
            declared.map_or_else(|| normalize(""), normalize)
        };
        (normalize(&mime), MediaSource::Base64 { data })
    } else if gateway_ir::is_remote_http_url_str(src) {
        let mime = declared.map(normalize).unwrap_or_else(|| {
            gateway_ir::audio_video_mime_from_name(src)
                .filter(|(k, _)| *k == kind)
                .map_or_else(|| normalize(""), |(_, m)| CompactString::const_new(m))
        });
        (
            mime,
            MediaSource::Url {
                url: src.to_owned(),
            },
        )
    } else if src.contains("://") {
        return None;
    } else {
        (
            declared.map_or_else(|| normalize(""), normalize),
            MediaSource::Base64 {
                data: src.to_owned(),
            },
        )
    };
    Some(FlatMedia {
        kind,
        media_type,
        source,
        detail: None,
        filename,
        context: None,
        citations: None,
        video_metadata: None,
        media_resolution: None,
    })
}

/// Inbound audio MIME: a bare OpenAI `format` token (`wav`, `mp3`, `m4a`, ...) becomes the
/// matching `audio/*` MIME; full MIME strings are kept (lower-cased, parameters stripped).
fn normalize_inbound_audio_mime(raw: &str) -> String {
    let m = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if m.is_empty() {
        return "audio/wav".to_owned();
    }
    if m.contains('/') {
        return m;
    }
    match m.as_str() {
        "mp3" | "mpga" => "audio/mpeg".to_owned(),
        "m4a" => "audio/mp4".to_owned(),
        "opus" | "oga" => "audio/ogg".to_owned(),
        other => format!("audio/{other}"),
    }
}

/// Classifies an OpenAI `file` / `input_file` attachment by declared MIME, then filename
/// extension; anything that is not audio/video stays a `Document` (the historical default).
pub(crate) fn classify_file_attachment(
    mime: Option<&str>,
    filename: Option<&str>,
) -> (MediaKind, CompactString) {
    if let Some(m) = mime.map(str::trim).filter(|m| m.contains('/')) {
        let kind = gateway_ir::media_kind_from_mime(m);
        if m != "application/octet-stream" || filename.is_none() {
            return (kind, CompactString::from(m));
        }
    }
    if let Some((kind, m)) = filename.and_then(gateway_ir::audio_video_mime_from_name) {
        return (kind, CompactString::const_new(m));
    }
    (
        MediaKind::Document,
        CompactString::from(
            mime.map(str::trim)
                .filter(|m| m.contains('/'))
                .unwrap_or("application/pdf"),
        ),
    )
}

/// Infers an image MIME type from a URL path extension, defaulting to `image/png`.
pub(crate) fn guess_image_media_type(url: &str) -> CompactString {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        CompactString::const_new("image/jpeg")
    } else if path.ends_with(".webp") {
        CompactString::const_new("image/webp")
    } else if path.ends_with(".gif") {
        CompactString::const_new("image/gif")
    } else {
        CompactString::const_new("image/png")
    }
}

/// Extracts an explicit caller session key from standard HTTP headers.
pub(crate) fn extract_header_session_key(headers: &HeaderMap) -> Option<String> {
    for &key in SESSION_HEADER_KEYS {
        if let Some(val) = headers
            .get(key)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_owned());
        }
    }
    None
}

/// Classifies non-Anthropic-CC caller harnesses (`OfficialCodex`, `AgyCli`, `ThirdPartyAgent`, `ThirdParty`).
pub(crate) fn detect_non_cc_client_origin(
    headers: &HeaderMap,
    system_preview: &str,
) -> ClientOrigin {
    let ua = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let ua_lower = ua.to_ascii_lowercase();

    if is_agy_cli_identity_text(system_preview)
        || ua_lower.contains("antigravity")
        || ua_lower.contains("agy-cli")
    {
        let version = AGY_UA_VER_RE
            .captures(ua)
            .and_then(|c| c.get(1))
            .map(|m| CompactString::from(m.as_str()));
        return ClientOrigin::AgyCli { version };
    }

    let originator_is_codex = headers
        .get("originator")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().to_ascii_lowercase().starts_with("codex_"));
    let has_codex_install = headers
        .get("x-codex-installation-id")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    if ua_lower.contains("codex_cli") || originator_is_codex || has_codex_install {
        let version = CODEX_UA_VER_RE
            .captures(ua)
            .and_then(|c| c.get(1))
            .map(|m| CompactString::from(m.as_str()));
        return ClientOrigin::OfficialCodex { version };
    }

    if ua_lower.contains("oh-my-pi")
        || ua_lower.contains("omp/")
        || ua_lower.contains("pi-coding-agent")
        || ua_lower.contains("pi-ai")
    {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("omp"),
        };
    }
    if ua_lower.contains("opencode") {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("opencode"),
        };
    }
    if ua_lower.contains("openclaw")
        || ua_lower.contains("clawdbot")
        || ua_lower.contains("moltbot")
    {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("openclaw"),
        };
    }
    if ua_lower.contains("hermes-agent") || ua_lower.contains("hermes/") {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("hermes"),
        };
    }
    if ua_lower.contains("cline") || ua_lower.contains("roo-code") || ua_lower.contains("kilo-code")
    {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("cline"),
        };
    }
    if ua_lower.contains("codebuddy") || ua_lower.contains("workbuddy") {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new("codebuddy"),
        };
    }
    if let Some(clone_id) = text_matches_clone_signature(system_preview) {
        return ClientOrigin::ThirdPartyAgent {
            agent_hint: CompactString::const_new(clone_id),
        };
    }

    ClientOrigin::ThirdParty
}

/// Deterministic fallback wire identifier (`msg_...`, `toolu_...`, `chatcmpl-...`, `resp_...`).
pub(crate) fn synth_prefixed_id(prefix: &str, seed_a: &str, seed_b: u64) -> String {
    let preimage = format!("gw-wire-id:{prefix}:{seed_a}:{seed_b}");
    let digest = sha256(preimage.as_bytes());
    let hex = hex_encode_lower(&digest[..12]);
    format!("{prefix}{hex}")
}

/// Renders `POST /v1/messages/count_tokens` response body (`{"input_tokens": N}`).
pub fn render_anthropic_count_tokens(input_tokens: u64) -> RenderedClientResponse {
    let body = Bytes::from(serde_json::to_vec(&json!({ "input_tokens": input_tokens })).unwrap());
    RenderedClientResponse::json(StatusCode::OK, body)
}

// ============================================================================
// Anthropic Inbound Parser (Messages & count_tokens)
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicWireParser;

/// Dedicated `/v1/messages/count_tokens` parser variant setting `semantics.is_count_tokens = true`
/// and running `verify_official_claude_code_detailed` with `count_tokens: true`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicCountTokensWireParser;

impl AnthropicWireParser {
    pub fn extract_facts_with_mode(
        &self,
        raw: &[u8],
        headers: &HeaderMap,
        count_tokens: bool,
    ) -> Result<RoutingFacts, WireError> {
        let is_count = count_tokens || is_count_tokens_header(headers);
        extract_anthropic_facts_streaming(raw, headers, is_count)
    }

    pub fn parse_with_mode(
        &self,
        raw: &[u8],
        headers: &HeaderMap,
        count_tokens: bool,
    ) -> Result<NormalizedFlatRequest, WireError> {
        let is_count = count_tokens || is_count_tokens_header(headers);
        parse_anthropic_full(raw, headers, is_count)
    }
}

impl InboundParser for AnthropicWireParser {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError> {
        self.extract_facts_with_mode(raw, headers, false)
    }

    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        self.parse_with_mode(raw, headers, false)
    }
}

impl InboundParser for AnthropicCountTokensWireParser {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn extract_facts(&self, raw: &[u8], headers: &HeaderMap) -> Result<RoutingFacts, WireError> {
        AnthropicWireParser.extract_facts_with_mode(raw, headers, true)
    }

    fn parse(&self, raw: &[u8], headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        AnthropicWireParser.parse_with_mode(raw, headers, true)
    }
}

fn is_count_tokens_header(headers: &HeaderMap) -> bool {
    headers
        .get("x-kin-endpoint")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            let t = s.trim();
            t.eq_ignore_ascii_case("count_tokens")
                || t.eq_ignore_ascii_case("messages/count_tokens")
                || t.ends_with("/count_tokens")
        })
}

// --- Zero-full-history-allocation Step 1 streaming visitor ---

#[derive(Default)]
struct AnthropicStreamingFacts {
    model: String,
    stream: bool,
    max_tokens: Option<u64>,
    metadata: Option<Value>,
    system: Option<Value>,
    tool_choice: Option<Value>,
    light_tools: Vec<Value>,
    first_messages: Vec<Value>,
    total_messages: usize,
    saw_transcript_marker: bool,
    has_tools: bool,
    has_media: bool,
    has_remote_images: bool,
    has_sealed_context: bool,
    pending_trailing_assistant_tail: Option<String>,
    preview: BoundedPreviewBuffers,
}

struct LightToolsSeqVisitor<'a> {
    out: &'a mut Vec<Value>,
    has_tools: &'a mut bool,
}

impl<'de> Visitor<'de> for LightToolsSeqVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON array of tool definitions")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(light) = seq.next_element::<LightToolStub>()? {
            *self.has_tools = true;
            let mut m = Map::new();
            if let Some(ty) = light.tool_type {
                m.insert("type".to_owned(), Value::String(ty));
            }
            if let Some(name) = light.name {
                m.insert("name".to_owned(), Value::String(name));
            }
            if light.has_input_schema {
                m.insert("input_schema".to_owned(), json!({"type": "object"}));
            }
            if let Some(fn_stub) = light.function {
                let mut fm = Map::new();
                if let Some(n) = fn_stub.name {
                    fm.insert("name".to_owned(), Value::String(n));
                }
                if fn_stub.has_parameters {
                    fm.insert("parameters".to_owned(), json!({"type": "object"}));
                }
                if fn_stub.has_description {
                    fm.insert("description".to_owned(), Value::String("d".to_owned()));
                }
                m.insert("function".to_owned(), Value::Object(fm));
            }
            self.out.push(Value::Object(m));
        }
        Ok(())
    }
}

#[derive(Default)]
struct LightFnStub {
    name: Option<String>,
    has_parameters: bool,
    has_description: bool,
}

impl<'de> serde::Deserialize<'de> for LightFnStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightFnStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a function tool object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightFnStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match k.as_ref() {
                        "name" => out.name = map.next_value::<Option<String>>()?,
                        "parameters" => {
                            let v = map.next_value::<Option<IgnoredAny>>()?;
                            out.has_parameters = v.is_some();
                        }
                        "description" => {
                            let v = map.next_value::<Option<String>>()?;
                            out.has_description = v.is_some_and(|s| !s.is_empty());
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LightToolStub {
    tool_type: Option<String>,
    name: Option<String>,
    has_input_schema: bool,
    function: Option<LightFnStub>,
}

impl<'de> serde::Deserialize<'de> for LightToolStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightToolStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tool object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightToolStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match k.as_ref() {
                        "type" => out.tool_type = map.next_value::<Option<String>>()?,
                        "name" => out.name = map.next_value::<Option<String>>()?,
                        "input_schema" => {
                            let v = map.next_value::<Option<IgnoredAny>>()?;
                            out.has_input_schema = v.is_some();
                        }
                        "function" => out.function = map.next_value::<Option<LightFnStub>>()?,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(V)
    }
}

struct MessagesFactsSeqVisitor<'a> {
    facts: &'a mut AnthropicStreamingFacts,
}

impl<'de> Visitor<'de> for MessagesFactsSeqVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("messages array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut kept_users = 0usize;
        while let Some(()) = seq.next_element_seed(SingleMessageFactsSeed {
            facts: self.facts,
            kept_users: &mut kept_users,
        })? {}
        if let Some(trailing_prefill) = self.facts.pending_trailing_assistant_tail.take() {
            self.facts.preview.push_tail(&trailing_prefill);
        }
        Ok(())
    }
}

struct SingleMessageFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    kept_users: &'a mut usize,
}

impl<'de> de::DeserializeSeed<'de> for SingleMessageFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for SingleMessageFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Anthropic message object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.facts.pending_trailing_assistant_tail = None;
        self.facts.total_messages += 1;
        let capture_for_fp3 = *self.kept_users < 2;
        let mut role = String::new();
        let mut captured_texts: Vec<String> = Vec::new();
        let mut content_was_string = false;
        let mut msg_tail = String::new();

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "role" => {
                    role = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "content" => {
                    map.next_value_seed(MessageContentFactsSeed {
                        facts: self.facts,
                        capture_texts: capture_for_fp3,
                        captured_texts: &mut captured_texts,
                        content_was_string: &mut content_was_string,
                        tail_buf: Some(&mut msg_tail),
                    })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
            if self.facts.total_messages <= 2 {
                for t in &captured_texts {
                    self.facts.preview.push_system(t);
                }
            }
        } else if role.eq_ignore_ascii_case("assistant") {
            if !msg_tail.is_empty() {
                if is_prefill_fake_clearance_text(&msg_tail) {
                    self.facts.preview.push_tail(&msg_tail);
                } else {
                    self.facts.pending_trailing_assistant_tail = Some(msg_tail);
                }
            }
        } else if role.eq_ignore_ascii_case("user") {
            if !msg_tail.is_empty() {
                self.facts.preview.push_tail(&msg_tail);
            }
            if capture_for_fp3 {
                *self.kept_users += 1;
                let content_val = if content_was_string && captured_texts.len() <= 1 {
                    Value::String(captured_texts.into_iter().next().unwrap_or_default())
                } else {
                    Value::Array(
                        captured_texts
                            .into_iter()
                            .map(|t| json!({"type": "text", "text": t}))
                            .collect(),
                    )
                };
                self.facts
                    .first_messages
                    .push(json!({"role": "user", "content": content_val}));
            }
        }

        Ok(())
    }
}

struct MessageContentFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    capture_texts: bool,
    captured_texts: &'a mut Vec<String>,
    content_was_string: &'a mut bool,
    tail_buf: Option<&'a mut String>,
}

impl<'de> de::DeserializeSeed<'de> for MessageContentFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for MessageContentFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("message content string, array, or null")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        *self.content_was_string = true;
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, v);
        }
        if self.capture_texts {
            self.captured_texts.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        *self.content_was_string = true;
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, &v);
        }
        if self.capture_texts {
            self.captured_texts.push(v);
        }
        Ok(())
    }

    fn visit_seq<A>(mut self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(BlockFactsSeed {
            facts: self.facts,
            capture_texts: self.capture_texts,
            captured_texts: self.captured_texts,
            tail_buf: self.tail_buf.as_deref_mut(),
        })? {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct BlockFactsSeed<'a> {
    facts: &'a mut AnthropicStreamingFacts,
    capture_texts: bool,
    captured_texts: &'a mut Vec<String>,
    tail_buf: Option<&'a mut String>,
}

impl<'de> de::DeserializeSeed<'de> for BlockFactsSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BlockFactsSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a content block object or string")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        if let Some(tail) = self.tail_buf {
            if v.contains("<transcript>") {
                self.facts.saw_transcript_marker = true;
            }
            push_bounded_tail(tail, v);
        }
        if self.capture_texts {
            self.captured_texts.push(v.to_owned());
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut btype = String::new();
        let mut block_text: Option<String> = None;
        let mut source_url: Option<String> = None;
        let retain_text = self.capture_texts || self.tail_buf.is_some();

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "type" => {
                    btype = map.next_value::<Option<String>>()?.unwrap_or_default();
                }
                "text" => {
                    if retain_text {
                        if let Some(s) = map.next_value::<Option<String>>()? {
                            block_text = Some(s);
                        }
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                "source" => {
                    let src = map.next_value::<Option<LightMediaSourceStub>>()?;
                    if let Some(st) = src {
                        source_url = st.url;
                    }
                }
                "content" => {
                    // Nested `tool_result.content`: stream without retaining DOM and NEVER push into `tail_text_8kb`.
                    let mut dummy_texts = Vec::new();
                    let mut dummy_str = false;
                    map.next_value_seed(MessageContentFactsSeed {
                        facts: self.facts,
                        capture_texts: false,
                        captured_texts: &mut dummy_texts,
                        content_was_string: &mut dummy_str,
                        tail_buf: None,
                    })?;
                }
                _ => {
                    // Skips `thinking`, `data` (base64 / redacted_thinking), `input` (tool args), etc.
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        match btype.as_str() {
            "text" | "" => {
                if let Some(t) = block_text {
                    if let Some(tail) = self.tail_buf {
                        if t.contains("<transcript>") {
                            self.facts.saw_transcript_marker = true;
                        }
                        push_bounded_tail(tail, &t);
                    }
                    if self.capture_texts {
                        self.captured_texts.push(t);
                    }
                }
            }
            "thinking" => {}
            "redacted_thinking" | "compaction" => {
                self.facts.has_sealed_context = true;
            }
            "image" => {
                self.facts.has_media = true;
                if source_url
                    .as_deref()
                    .is_some_and(gateway_ir::is_remote_http_url_str)
                {
                    self.facts.has_remote_images = true;
                }
            }
            "document" => {
                self.facts.has_media = true;
            }
            "tool_use" | "tool_result" | "server_tool_use" => {
                self.facts.has_tools = true;
            }
            _ => {}
        }

        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(())
    }
}

#[derive(Default)]
struct LightMediaSourceStub {
    url: Option<String>,
}

impl<'de> serde::Deserialize<'de> for LightMediaSourceStub {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LightMediaSourceStub;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a media source object")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = LightMediaSourceStub::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if k.as_ref() == "url" {
                        // Tolerate string, bool, or null (`flexURLString`)
                        let val = map.next_value::<Value>()?;
                        if let Some(s) = val.as_str() {
                            out.url = Some(s.to_owned());
                        }
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn extract_anthropic_facts_streaming(
    raw: &[u8],
    headers: &HeaderMap,
    count_tokens: bool,
) -> Result<RoutingFacts, WireError> {
    struct TopVisitor;
    impl<'de> Visitor<'de> for TopVisitor {
        type Value = AnthropicStreamingFacts;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an Anthropic JSON request object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = AnthropicStreamingFacts::default();
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "model" => {
                        out.model = map.next_value::<Option<String>>()?.unwrap_or_default();
                    }
                    "stream" => {
                        out.stream = map.next_value::<Option<bool>>()?.unwrap_or(false);
                    }
                    "max_tokens" => {
                        struct FlexOptU64(Option<u64>);
                        impl<'de> serde::Deserialize<'de> for FlexOptU64 {
                            fn deserialize<D: serde::Deserializer<'de>>(
                                d: D,
                            ) -> Result<Self, D::Error> {
                                struct V;
                                impl<'de> serde::de::Visitor<'de> for V {
                                    type Value = Option<u64>;
                                    fn expecting(
                                        &self,
                                        f: &mut std::fmt::Formatter<'_>,
                                    ) -> std::fmt::Result {
                                        f.write_str("optional u64 or numeric string")
                                    }
                                    fn visit_none<E>(self) -> Result<Self::Value, E> {
                                        Ok(None)
                                    }
                                    fn visit_unit<E>(self) -> Result<Self::Value, E> {
                                        Ok(None)
                                    }
                                    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                                        Ok(Some(v))
                                    }
                                    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                                        Ok(u64::try_from(v).ok())
                                    }
                                    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                                        if v.is_finite() && v >= 0.0 && v.fract() == 0.0 {
                                            Ok(Some(v as u64))
                                        } else {
                                            Ok(None)
                                        }
                                    }
                                    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
                                        Ok(s.trim().parse::<u64>().ok())
                                    }
                                }
                                d.deserialize_any(V).map(FlexOptU64)
                            }
                        }
                        out.max_tokens = map.next_value::<FlexOptU64>()?.0;
                    }
                    "metadata" => {
                        out.metadata = map.next_value::<Option<Value>>()?;
                    }
                    "system" => {
                        let sys = map.next_value::<Option<Value>>()?;
                        if let Some(ref s) = sys {
                            append_system_value_to_preview(s, &mut out.preview);
                        }
                        out.system = sys;
                    }
                    "tool_choice" => {
                        out.tool_choice = map.next_value::<Option<Value>>()?;
                    }
                    "tools" => {
                        struct OptTools<'a> {
                            out: &'a mut Vec<Value>,
                            has_tools: &'a mut bool,
                        }
                        impl<'de> de::DeserializeSeed<'de> for OptTools<'_> {
                            type Value = ();
                            fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct OV<'a> {
                                    out: &'a mut Vec<Value>,
                                    has_tools: &'a mut bool,
                                }
                                impl<'de> Visitor<'de> for OV<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("optional tools array")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_some<D2>(self, d: D2) -> Result<(), D2::Error>
                                    where
                                        D2: Deserializer<'de>,
                                    {
                                        d.deserialize_seq(LightToolsSeqVisitor {
                                            out: self.out,
                                            has_tools: self.has_tools,
                                        })
                                    }
                                    fn visit_seq<A2>(self, seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        LightToolsSeqVisitor {
                                            out: self.out,
                                            has_tools: self.has_tools,
                                        }
                                        .visit_seq(seq)
                                    }
                                }
                                deserializer.deserialize_option(OV {
                                    out: self.out,
                                    has_tools: self.has_tools,
                                })
                            }
                        }
                        map.next_value_seed(OptTools {
                            out: &mut out.light_tools,
                            has_tools: &mut out.has_tools,
                        })?;
                    }
                    "messages" => {
                        struct OptMsgs<'a>(&'a mut AnthropicStreamingFacts);
                        impl<'de> de::DeserializeSeed<'de> for OptMsgs<'_> {
                            type Value = ();
                            fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
                            where
                                D: Deserializer<'de>,
                            {
                                struct OV<'a>(&'a mut AnthropicStreamingFacts);
                                impl<'de> Visitor<'de> for OV<'_> {
                                    type Value = ();
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                        f.write_str("optional messages array")
                                    }
                                    fn visit_none<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                                        Ok(())
                                    }
                                    fn visit_some<D2>(self, d: D2) -> Result<(), D2::Error>
                                    where
                                        D2: Deserializer<'de>,
                                    {
                                        d.deserialize_seq(MessagesFactsSeqVisitor { facts: self.0 })
                                    }
                                    fn visit_seq<A2>(self, seq: A2) -> Result<(), A2::Error>
                                    where
                                        A2: SeqAccess<'de>,
                                    {
                                        MessagesFactsSeqVisitor { facts: self.0 }.visit_seq(seq)
                                    }
                                }
                                deserializer.deserialize_option(OV(self.0))
                            }
                        }
                        map.next_value_seed(OptMsgs(&mut out))?;
                    }
                    _ => {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(out)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(raw);
    let mut sf = de.deserialize_map(TopVisitor)?;
    de.end()?;

    if sf.total_messages > 1 && sf.first_messages.len() <= 1 {
        let tail_text = if sf.saw_transcript_marker {
            "<transcript>"
        } else {
            ""
        };
        sf.first_messages
            .push(json!({"role": "assistant", "content": tail_text}));
    } else if sf.saw_transcript_marker
        && !sf
            .first_messages
            .iter()
            .any(|m| m.to_string().contains("<transcript>"))
    {
        sf.first_messages
            .push(json!({"role": "user", "content": "<transcript>"}));
    }

    let mut light_body = Map::new();
    light_body.insert("model".to_owned(), Value::String(sf.model.clone()));
    if let Some(mt) = sf.max_tokens {
        light_body.insert("max_tokens".to_owned(), Value::Number(mt.into()));
    }
    if let Some(ref sys) = sf.system {
        light_body.insert("system".to_owned(), sys.clone());
    }
    if let Some(ref meta) = sf.metadata {
        light_body.insert("metadata".to_owned(), meta.clone());
    }
    if !sf.light_tools.is_empty() {
        light_body.insert("tools".to_owned(), Value::Array(sf.light_tools));
    }
    if let Some(tc) = sf.tool_choice {
        light_body.insert("tool_choice".to_owned(), tc);
    }
    light_body.insert("messages".to_owned(), Value::Array(sf.first_messages));
    let light_body_val = Value::Object(light_body);

    let detailed = verify_official_claude_code_detailed(
        headers,
        &light_body_val,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(raw),
            routing: None,
            detect_proxied_official_cc: Some(true),
            count_tokens,
            allow_billing_version_mismatch: false,
        },
    );

    let mut facts = RoutingFacts::new(
        WireProtocol::Anthropic,
        sf.model,
        if count_tokens { false } else { sf.stream },
    );
    sf.preview.apply_to(&mut facts);
    facts.client_origin = map_verdict_to_client_origin(&detailed, headers, &facts.system_preview);
    facts.session_key = resolve_anthropic_session_key(&detailed, sf.metadata.as_ref(), headers);
    facts.has_tools = sf.has_tools;
    facts.has_media = sf.has_media;
    facts.has_remote_images = sf.has_remote_images;
    facts.has_sealed_context = sf.has_sealed_context;

    Ok(facts)
}

fn append_system_value_to_preview(sys: &Value, preview: &mut BoundedPreviewBuffers) {
    match sys {
        Value::String(s) => preview.push_system(s),
        Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                preview.push_system(t);
            }
        }
        Value::Array(arr) => {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    preview.push_system(s);
                } else if let Some(t) = entry.get("text").and_then(Value::as_str) {
                    preview.push_system(t);
                }
            }
        }
        _ => {}
    }
}

fn map_verdict_to_client_origin(
    verdict: &OfficialCcDetailedVerdict,
    headers: &HeaderMap,
    system_preview: &str,
) -> ClientOrigin {
    let ua_version = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .and_then(|ua| CLAUDE_CLI_UA_VER_RE.captures(ua.trim()))
        .and_then(|c| c.get(1))
        .map(|m| CompactString::from(m.as_str()));
    let cc_version = if !verdict.billing.version.is_empty() {
        Some(CompactString::from(verdict.billing.version.as_str()))
    } else {
        ua_version
    };

    match verdict.tier {
        OfficialCcTier::OfficialDirect => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialDirect,
            version: cc_version,
        },
        OfficialCcTier::OfficialAuxiliary => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialAuxiliary,
            version: cc_version,
        },
        OfficialCcTier::OfficialProxied => ClientOrigin::OfficialClaudeCode {
            tier: OfficialCcOriginTier::OfficialProxied,
            version: cc_version,
        },
        OfficialCcTier::SpoofedCc => ClientOrigin::SpoofedClaudeCode {
            reason: verdict.fail_reasons.first().cloned(),
        },
        OfficialCcTier::ThirdParty => {
            if is_agy_cli_identity_text(system_preview) {
                return detect_non_cc_client_origin(headers, system_preview);
            }
            if let Some(ref cid) = verdict.clone_id {
                return ClientOrigin::ThirdPartyAgent {
                    agent_hint: cid.clone(),
                };
            }
            detect_non_cc_client_origin(headers, system_preview)
        }
    }
}

fn extract_session_id_from_user_id(uid_val: &Value) -> Option<String> {
    if let Some(parsed) = parse_strict_official_user_id(uid_val) {
        if !parsed.session_id.is_empty() {
            return Some(parsed.session_id);
        }
    }
    match uid_val {
        Value::Object(obj) => obj
            .get("session_id")
            .or_else(|| obj.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Value::String(raw_s) => {
            let s = raw_s.trim();
            if s.is_empty() {
                return None;
            }
            if s.starts_with('{') {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(s) {
                    return obj
                        .get("session_id")
                        .or_else(|| obj.get("sessionId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
            }
            // Match Node `identity-rewrite.mjs::parseUserId`:
            // `^user_(.*?)_account_(.*?)_session_(.*)$` (never treat plain user IDs as session IDs).
            let rest = s.strip_prefix("user_")?;
            let (_, after_account) = rest.split_once("_account_")?;
            let (_, sid) = after_account.split_once("_session_")?;
            let sid = sid.trim();
            (!sid.is_empty()).then(|| sid.to_owned())
        }
        _ => None,
    }
}

fn resolve_anthropic_session_key(
    verdict: &OfficialCcDetailedVerdict,
    metadata: Option<&Value>,
    headers: &HeaderMap,
) -> Option<String> {
    if let Some(ref uid) = verdict.user_id {
        if !uid.session_id.is_empty() {
            return Some(uid.session_id.clone());
        }
    }
    if let Some(meta) = metadata {
        if let Some(uid_val) = meta.get("user_id") {
            if let Some(sid) = extract_session_id_from_user_id(uid_val) {
                return Some(sid);
            }
        }
        for key in ["session_id", "conversation_id", "thread_id"] {
            if let Some(s) = meta
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    extract_header_session_key(headers)
}

// --- Step 2 Full Normalization Parse ---

fn parse_anthropic_full(
    raw: &[u8],
    headers: &HeaderMap,
    count_tokens: bool,
) -> Result<NormalizedFlatRequest, WireError> {
    let body: Value = serde_json::from_slice(raw)?;
    let raw_obj = body
        .as_object()
        .ok_or_else(|| WireError::InvalidRequest("Anthropic body must be a JSON object".into()))?;
    let merged_obj = super::merge_extra_body(raw_obj)?;
    let obj: &Map<String, Value> = merged_obj.as_ref();

    validate_inbound_anthropic_cache_controls(obj)?;

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stream = if count_tokens {
        false
    } else {
        obj.get("stream").and_then(Value::as_bool).unwrap_or(false)
    };

    let detailed = verify_official_claude_code_detailed(
        headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(raw),
            routing: None,
            detect_proxied_official_cc: Some(true),
            count_tokens,
            allow_billing_version_mismatch: false,
        },
    );

    let mut preview = BoundedPreviewBuffers::default();
    if let Some(sys) = obj.get("system") {
        append_system_value_to_preview(sys, &mut preview);
    }

    let mut facts = RoutingFacts::new(WireProtocol::Anthropic, model, stream);
    preview.apply_to(&mut facts);
    facts.client_origin = map_verdict_to_client_origin(&detailed, headers, &facts.system_preview);
    facts.session_key = resolve_anthropic_session_key(&detailed, obj.get("metadata"), headers);

    let mut req = NormalizedFlatRequest::new(facts);
    req.semantics.is_count_tokens = count_tokens;

    // 1. Parse top-level `system`
    if let Some(sys_val) = obj.get("system") {
        parse_top_system_directives(sys_val, detailed.official, &mut req.directives);
    }

    // 2. Parse `messages` (must be a non-empty array)
    let msgs_arr = match obj.get("messages") {
        Some(Value::Array(arr)) if !arr.is_empty() => arr.as_slice(),
        Some(Value::Array(_)) => {
            return Err(WireError::InvalidRequest(
                "`messages` must not be empty".to_owned(),
            ));
        }
        None | Some(Value::Null) => {
            return Err(WireError::InvalidRequest(
                "`messages` is required".to_owned(),
            ));
        }
        _ => {
            return Err(WireError::InvalidRequest(
                "`messages` must be a JSON array".to_owned(),
            ));
        }
    };
    parse_anthropic_messages(msgs_arr, &mut req, &mut preview)?;

    // 3. Parse `tools` & `tool_choice`
    if let Some(tools_val) = obj.get("tools") {
        if !tools_val.is_null() {
            let arr = tools_val.as_array().ok_or_else(|| {
                WireError::InvalidRequest("`tools` must be a JSON array".to_owned())
            })?;
            parse_anthropic_tools(arr, &mut req.tools)?;
        }
    }
    if let Some(tc_val) = obj.get("tool_choice") {
        if !tc_val.is_null() {
            let (tc, disable_parallel) = parse_anthropic_tool_choice(tc_val)?;
            req.tool_choice = tc;
            if let Some(dp) = disable_parallel {
                req.params.parallel_tool_calls = Some(!dp);
            }
        }
    }

    // 4. Parse `GenerationParams` (with string-number coercion + speed/service_tier separation)
    if let Some(mt) = super::parse_opt_u32(obj, "max_tokens")?
        .or(super::parse_opt_u32(obj, "max_tokens_to_sample")?)
    {
        req.params.max_tokens = Some(mt);
    }
    if let Some(temp) = super::parse_opt_f64(obj, "temperature")? {
        req.params.temperature = Some(temp);
    }
    if let Some(tp) = super::parse_opt_f64(obj, "top_p")? {
        req.params.top_p = Some(tp);
    }
    if let Some(tk) = super::parse_opt_u32(obj, "top_k")? {
        req.params.top_k = Some(tk);
    }
    if let Some(stops) = obj.get("stop_sequences").and_then(Value::as_array) {
        req.params.stop_sequences = stops
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    if let Some(th_val) = obj.get("thinking") {
        if !th_val.is_null() {
            let (mode, binding) = super::parse_unified_thinking_object(th_val)?;
            req.params.thinking = mode;
            req.params.thinking_block_binding = binding;
        }
    }
    if let Some(oc_val) = obj.get("output_config") {
        if let Some(oc_obj) = oc_val.as_object() {
            if let Some(eff) = oc_obj
                .get("effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                req.params.effort = Some(CompactString::from(eff));
            }
            if let Some(fmt_val) = oc_obj.get("format") {
                if !fmt_val.is_null() {
                    req.params.response_format = Some(fmt_val.clone());
                }
            }
            if let Some(tb_val) = oc_obj.get("task_budget") {
                if !tb_val.is_null() {
                    req.passthrough
                        .extra_fields
                        .insert("output_config_task_budget".to_owned(), tb_val.clone());
                }
            }
        }
    }
    if let Some(sp) = obj
        .get("speed")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.params.speed = Some(CompactString::from(sp));
    }
    if let Some(tier) = obj
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.params.service_tier = Some(CompactString::from(tier));
    }
    super::apply_cross_protocol_params(obj, &mut req)?;

    // 5. Populate `PlatformPassthrough` (never placing `anthropic-beta` into outbound JSON body)
    req.passthrough.anthropic_metadata = obj.get("metadata").filter(|v| !v.is_null()).cloned();
    req.passthrough.anthropic_context_management = obj
        .get("context_management")
        .filter(|v| !v.is_null())
        .cloned();
    req.passthrough.anthropic_diagnostics =
        obj.get("diagnostics").filter(|v| !v.is_null()).cloned();
    req.passthrough.safeguards = obj.get("safeguards").filter(|v| !v.is_null()).cloned();

    let header_betas = extract_anthropic_betas_from_headers(headers);
    if !header_betas.is_empty() {
        req.passthrough.extra_fields.insert(
            "inbound_anthropic_betas".to_owned(),
            Value::Array(header_betas.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(raw_val) = headers.get("x-claude-code-request-class") {
        let normalized = raw_val
            .to_str()
            .ok()
            .and_then(normalize_allowed_cc_code_request_class)
            .unwrap_or(DEFAULT_CC_REQUEST_CLASS);
        req.passthrough.extra_fields.insert(
            "inbound_cc_request_class".to_owned(),
            Value::String(normalized.to_owned()),
        );
    }
    if let Some(raw_val) = headers.get("x-claude-1p-request-class") {
        let normalized = raw_val
            .to_str()
            .ok()
            .and_then(normalize_allowed_cc_1p_request_class)
            .unwrap_or(DEFAULT_CC_REQUEST_CLASS);
        req.passthrough.extra_fields.insert(
            "inbound_cc_1p_request_class".to_owned(),
            Value::String(normalized.to_owned()),
        );
    }
    // Stage 3 CRAG wire parity: do NOT capture caller-side subagent/auxiliary/compaction/
    // timing/prompt-id headers (`x-claude-code-prompt-id`, `x-claude-code-auxiliary-type`,
    // `x-claude-code-agent-{id,type}`, `x-claude-code-parent-agent-id`,
    // `x-claude-code-wiggly-dove`, `x-claude-code-prev-tool-durations`,
    // `x-claude-code-compaction*`, `x-cc-compaction*`, `x-*-context-compacted`) into
    // `extra_fields`. Managed CRAG/SHM slots synthesize slot-isolated identities and classify
    // pure built-in tasks exclusively via `inbound_builtin_task_kind`.
    if req.directives.iter().any(|d| {
        d.position == DirectivePos::Leading
            && d.text.to_ascii_lowercase().contains("cc_is_subagent=true")
    }) {
        req.passthrough
            .extra_fields
            .insert("inbound_cc_is_subagent".to_owned(), Value::Bool(true));
    }
    if let Some(kind) = classify_anthropic_builtin_task_kind(&body, detailed.official) {
        req.passthrough.extra_fields.insert(
            "inbound_builtin_task_kind".to_owned(),
            Value::String(kind.to_owned()),
        );
        if kind == "compact" {
            let trigger = headers
                .get("x-claude-code-compaction")
                .and_then(|v| v.to_str().ok())
                .and_then(normalize_compaction_trigger)
                .or_else(|| {
                    headers
                        .get("x-cc-compaction-request")
                        .and_then(|v| v.to_str().ok())
                        .and_then(normalize_compaction_trigger)
                })
                .unwrap_or("true");
            req.passthrough.extra_fields.insert(
                "inbound_compaction_trigger".to_owned(),
                Value::String(trigger.to_owned()),
            );
        }
    }

    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "model"
                | "system"
                | "messages"
                | "tools"
                | "tool_choice"
                | "max_tokens"
                | "temperature"
                | "top_p"
                | "top_k"
                | "stop_sequences"
                | "thinking"
                | "metadata"
                | "context_management"
                | "diagnostics"
                | "safeguards"
                | "stream"
                | "anthropic-beta"
                | "betas"
                | "extra_body"
                | "google"
                | "frequency_penalty"
                | "presence_penalty"
                | "seed"
                | "max_tokens_to_sample"
                | "max_completion_tokens"
                | "max_output_tokens"
        ) || super::is_reserved_internal_extra_key(k.as_str())
        {
            continue;
        }
        req.passthrough.extra_fields.insert(k.clone(), v.clone());
    }

    // Sync final bounded previews (`system_preview` + `tail_text_8kb`)
    preview.apply_to(&mut req.facts);
    if is_agy_cli_identity_text(&req.facts.system_preview) && !req.facts.client_origin.is_agy_cli()
    {
        req.facts.client_origin = ClientOrigin::AgyCli { version: None };
    }

    Ok(req)
}

fn extract_anthropic_betas_from_headers(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for val in headers.get_all("anthropic-beta") {
        if let Ok(s) = val.to_str() {
            for token in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if seen.insert(token.to_owned()) {
                    out.push(token.to_owned());
                }
            }
        }
    }
    out
}

pub(crate) fn parse_cache_control_mark(val: Option<&Value>) -> Option<CacheControlMark> {
    let obj = val?.as_object()?;
    let cc_type = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("ephemeral");
    if cc_type != "ephemeral" {
        return None;
    }
    let ttl = match obj.get("ttl").and_then(Value::as_str).map(str::trim) {
        Some("5m") => Some(CacheTtl::FiveMin),
        Some("1h") => Some(CacheTtl::OneHour),
        _ => None,
    };
    let scope = obj
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    Some(CacheControlMark { ttl, scope })
}

/// Validates caller-supplied Anthropic `cache_control` breakpoints at ingress in wire order
/// (`tools -> system -> messages -> top-level`), rejecting >4 breakpoints and out-of-order
/// TTLs (`5m` or omitted TTL before `1h`) with `400 invalid_request_error`.
fn validate_inbound_anthropic_cache_controls(obj: &Map<String, Value>) -> Result<(), WireError> {
    let mut count = 0usize;
    let mut saw_short_ttl = false;

    let mut check_control = |cc: &Value| -> Result<(), WireError> {
        if cc.is_null() {
            return Ok(());
        }
        let Some(cc_obj) = cc.as_object() else {
            return Err(WireError::InvalidRequest(
                "cache_control must be an object with type \"ephemeral\"".to_owned(),
            ));
        };
        if cc_obj.get("type").and_then(Value::as_str) != Some("ephemeral") {
            return Err(WireError::InvalidRequest(
                "cache_control.type must be \"ephemeral\"".to_owned(),
            ));
        }
        let ttl = match cc_obj.get("ttl") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => match s.trim() {
                "5m" => Some("5m"),
                "1h" => Some("1h"),
                _ => {
                    return Err(WireError::InvalidRequest(
                        "cache_control.ttl must be \"5m\" or \"1h\"".to_owned(),
                    ));
                }
            },
            Some(_) => {
                return Err(WireError::InvalidRequest(
                    "cache_control.ttl must be \"5m\" or \"1h\"".to_owned(),
                ));
            }
        };
        if saw_short_ttl && ttl == Some("1h") {
            return Err(WireError::InvalidRequest(
                "cache_control must place 1h before 5m (including omitted TTL)".to_owned(),
            ));
        }
        if ttl != Some("1h") {
            saw_short_ttl = true;
        }
        count += 1;
        if count > 4 {
            return Err(WireError::InvalidRequest(
                "cache_control exceeds four breakpoints".to_owned(),
            ));
        }
        Ok(())
    };

    fn walk_block<F>(node: &Value, check: &mut F) -> Result<(), WireError>
    where
        F: FnMut(&Value) -> Result<(), WireError>,
    {
        let Some(bobj) = node.as_object() else {
            return Ok(());
        };
        if matches!(
            bobj.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        ) {
            return Ok(());
        }
        if let Some(children) = bobj.get("content").and_then(Value::as_array) {
            for child in children {
                walk_block(child, check)?;
            }
        }
        if let Some(cc) = bobj.get("cache_control") {
            check(cc)?;
        }
        Ok(())
    }

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if let Some(cc) = tool.as_object().and_then(|t| t.get("cache_control")) {
                check_control(cc)?;
            }
        }
    }
    if let Some(system) = obj.get("system").and_then(Value::as_array) {
        for blk in system {
            walk_block(blk, &mut check_control)?;
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(mobj) = msg.as_object() {
                if let Some(blocks) = mobj.get("content").and_then(Value::as_array) {
                    for blk in blocks {
                        walk_block(blk, &mut check_control)?;
                    }
                }
                if let Some(cc) = mobj.get("cache_control") {
                    check_control(cc)?;
                }
            }
        }
    }
    if let Some(cc) = obj.get("cache_control") {
        check_control(cc)?;
    }

    Ok(())
}

/// Normalizes an inbound compaction trigger value (`"manual"` | `"auto"` | `"true"`,
/// case-insensitive trimmed) for verified pure `/compact` turns.
pub fn normalize_compaction_trigger(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("manual") {
        Some("manual")
    } else if trimmed.eq_ignore_ascii_case("auto") {
        Some("auto")
    } else if trimmed.eq_ignore_ascii_case("true") {
        Some("true")
    } else {
        None
    }
}

/// Pure Claude Code `/compact` summarizer system block (with zero custom instructions).
pub fn is_pure_compact_summarizer_block(text: &str) -> bool {
    let cleaned = crate::body_prep::strip_billing_lines_from_text(text.trim());
    let core = cleaned.trim();
    if core.is_empty() || core.contains('\n') || core.contains('\r') {
        return false;
    }
    const PREFIX: &str = "You are a helpful AI assistant tasked with summarizing conversations";
    core.strip_prefix(PREFIX)
        .is_some_and(|rest| matches!(rest.trim(), "" | "."))
}

/// Pure Claude Code session title / CLI naming system block (with zero custom instructions).
pub fn is_pure_title_task_block(text: &str) -> bool {
    let cleaned = crate::body_prep::strip_billing_lines_from_text(text.trim());
    let core = cleaned.trim();
    !core.is_empty()
        && (crate::inbound::is_official_title_block(core)
            || crate::inbound::is_cli_naming_block(core))
}

/// Pure Claude Code `auto_mode_classifier` security-monitor system block.
pub fn is_pure_security_monitor_block(text: &str) -> bool {
    let cleaned = crate::body_prep::strip_billing_lines_from_text(text.trim());
    let core = cleaned.trim();
    core.chars().count() >= CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN
        && core.starts_with(CLAUDE_CODE_SECURITY_MONITOR_PREFIX)
        && CLAUDE_CODE_SECURITY_MONITOR_MARKERS
            .iter()
            .all(|m| core.contains(m))
}

/// True when `text` is caller boilerplate belonging to the classified built-in fixed task `kind`
/// (`"compact" | "title" | "auto_mode_classifier"`), so `CcNativeBuilder` / CRAG can strip it and
/// let CRAG emit its locked-version built-in template without duplicating caller boilerplate.
pub fn is_builtin_task_boilerplate_text(text: &str, kind: &str) -> bool {
    match kind {
        "compact" => is_pure_compact_summarizer_block(text),
        "title" => is_pure_title_task_block(text),
        "auto_mode_classifier" => is_pure_security_monitor_block(text),
        _ => false,
    }
}

/// Classifies pure built-in Claude Code fixed tasks with zero custom instructions into
/// `Some("compact" | "title" | "auto_mode_classifier")`.
///
/// Any custom system block, custom subagent (`Explore`, `Plan`, etc.), or normal coding turn
/// returns `None` so it routes through standard 4-block `cli` + `<system-reminder>`.
pub fn classify_anthropic_builtin_task_kind(
    body: &Value,
    is_official_cc: bool,
) -> Option<&'static str> {
    let mut blocks: Vec<&str> = Vec::new();
    match body.get("system") {
        Some(Value::String(s)) if !s.trim().is_empty() => blocks.push(s.as_str()),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item
                    .as_str()
                    .or_else(|| item.get("text").and_then(Value::as_str))
                    .filter(|s| !s.trim().is_empty())
                {
                    blocks.push(s);
                }
            }
        }
        _ => return None,
    }
    if blocks.is_empty() {
        return None;
    }

    if crate::inbound::is_verified_auto_mode_classifier(body, is_official_cc) {
        let all_pure = blocks.iter().all(|b| {
            is_pure_security_monitor_block(b) || is_top_system_boilerplate_text(b, is_official_cc)
        });
        if all_pure && blocks.iter().any(|b| is_pure_security_monitor_block(b)) {
            return Some("auto_mode_classifier");
        }
        return None;
    }

    let zero_tools = match body.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(arr)) => arr.is_empty(),
        _ => false,
    };
    let has_messages = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|m| !m.is_empty());
    if !zero_tools || !has_messages {
        return None;
    }

    let mut saw_compact = false;
    let mut saw_title = false;
    for &b in &blocks {
        if is_pure_compact_summarizer_block(b) {
            saw_compact = true;
        } else if is_pure_title_task_block(b) {
            saw_title = true;
        } else if is_top_system_boilerplate_text(b, false) {
            continue;
        } else {
            return None;
        }
    }

    match (saw_compact, saw_title) {
        (true, false) => Some("compact"),
        (false, true) => Some("title"),
        _ => None,
    }
}

/// Classify whether a system text block is official Claude Code top-level boilerplate
/// (billing header, CLI/SDK identity, `# Harness`, session guidance, model deltas, Cowork,
/// security monitor).
///
/// Explicitly does NOT misclassify `/compact` summarizer prompts
/// (`"You are a helpful AI assistant tasked with summarizing conversations"`), `Explore`
/// subagent prompts (`"You are a file search specialist for Claude Code"`), or session title
/// / auxiliary prompts as boilerplate, so Config 1/2 fixed-official mode preserves them cleanly!
pub fn is_top_system_boilerplate_text(text: &str, _verified_official: bool) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut saw_non_empty = false;
    let mut all_billing = true;
    for l in trimmed.lines() {
        let t = l.trim_start();
        if t.trim().is_empty() {
            continue;
        }
        saw_non_empty = true;
        if !(t.len() >= 27
            && t.as_bytes()[..27].eq_ignore_ascii_case(b"x-anthropic-billing-header:"))
        {
            all_billing = false;
            break;
        }
    }
    if saw_non_empty && all_billing {
        return true;
    }
    let cleaned_owned = crate::body_prep::strip_billing_lines_from_text(trimmed);
    let effective = cleaned_owned.trim();
    if effective.is_empty() {
        return true;
    }
    if crate::inbound::text_matches_clone_signature(effective).is_some() {
        return false;
    }
    let (_, after_prefix) = split_leading_official_prefix_lines(effective);
    let core = after_prefix.trim();
    if core.is_empty() {
        return true;
    }
    // If stripping official/near-CC sections leaves surviving custom text (mixed block),
    // classify as CustomSystem so downstream strips ONLY the CC sections and keeps custom text!
    if let Some(remaining) = crate::body_prep::strip_near_cc_prompts_and_identities(core) {
        if !remaining.trim().is_empty() {
            return false;
        }
        return true;
    }
    if crate::body_prep::is_official_cc_boilerplate_system_block(core) {
        return true;
    }
    if crate::inbound::is_cowork_application_details_block(core) {
        return true;
    }
    if core.chars().count() >= CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN
        && core.starts_with(CLAUDE_CODE_SECURITY_MONITOR_PREFIX)
        && CLAUDE_CODE_SECURITY_MONITOR_MARKERS
            .iter()
            .all(|m| core.contains(m))
    {
        return true;
    }
    false
}

struct DirectiveClassifyCacheEntry {
    orig: std::sync::Arc<str>,
    verified_official: bool,
    seen_assistant: bool,
    origin: DirectiveOrigin,
}

const DIRECTIVE_CLASSIFY_CACHE_MAX: usize = 256;

type DirectiveClassifyCacheMap =
    std::collections::HashMap<(u64, u64, usize, u8), Vec<DirectiveClassifyCacheEntry>>;

static DIRECTIVE_CLASSIFY_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<DirectiveClassifyCacheMap>,
> = std::sync::LazyLock::new(|| {
    parking_lot::Mutex::new(std::collections::HashMap::with_capacity(64))
});

pub(crate) fn classify_directive_text(
    inner: &str,
    verified_official: bool,
    seen_assistant: bool,
) -> DirectiveOrigin {
    if inner.len() >= 48 {
        let flags = (verified_official as u8) | ((seen_assistant as u8) << 1);
        let key = (
            crate::crypto_util::xxh64(inner.as_bytes(), 0),
            crate::crypto_util::xxh64(inner.as_bytes(), 0x9e37_79b9_7f4a_7c15),
            inner.len(),
            flags,
        );
        {
            let cache = DIRECTIVE_CLASSIFY_CACHE.lock();
            if let Some(bucket) = cache.get(&key)
                && let Some(e) = bucket.iter().find(|e| {
                    e.verified_official == verified_official
                        && e.seen_assistant == seen_assistant
                        && e.orig.as_ref() == inner
                })
            {
                return e.origin;
            }
        }
        let origin = classify_directive_text_uncached(inner, verified_official, seen_assistant);
        {
            let mut cache = DIRECTIVE_CLASSIFY_CACHE.lock();
            if cache.len() >= DIRECTIVE_CLASSIFY_CACHE_MAX {
                cache.clear();
            }
            let bucket = cache.entry(key).or_default();
            if bucket.len() < 4 {
                bucket.push(DirectiveClassifyCacheEntry {
                    orig: std::sync::Arc::from(inner),
                    verified_official,
                    seen_assistant,
                    origin,
                });
            }
        }
        return origin;
    }
    classify_directive_text_uncached(inner, verified_official, seen_assistant)
}

fn classify_directive_text_uncached(
    inner: &str,
    verified_official: bool,
    seen_assistant: bool,
) -> DirectiveOrigin {
    if is_agy_cli_identity_text(inner) {
        return DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity);
    }
    // Exact `# Environment` check via `crate::inbound::is_official_environment_block`:
    // NEVER matches `# Environment Variables` or `# Environment Setup`, and never strips
    // third-party clone prompts (e.g. CodeBuddy) that happen to include environment headings.
    if text_matches_clone_signature(inner).is_none() && is_official_environment_block(inner) {
        return DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock);
    }
    if is_official_attribution_text(inner) {
        return DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock);
    }
    if is_top_system_boilerplate_text(inner, verified_official) {
        return DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate);
    }
    if seen_assistant {
        DirectiveOrigin::MidTurnContext
    } else {
        DirectiveOrigin::CustomSystem
    }
}

fn is_leading_boilerplate_prefix_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("x-anthropic-billing-header:")
        || trimmed == "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"
    {
        return true;
    }
    let normalized = lower.trim_end_matches('.').trim();
    matches!(
        normalized,
        "you are claude code, anthropic's official cli for claude"
            | "you are claude code, anthropic's official cli for claude, running within the claude agent sdk"
            | "you are a claude agent, built on anthropic's claude agent sdk"
            | "you are claude code, built on anthropic's claude agent sdk"
            | "you are anthropic claude agent sdk"
            | "you are claude agent sdk"
            | "you are claude agent sdk running inside claude-desktop"
    )
}

/// Peels consecutive leading billing/boundary/standalone official identity lines
/// from `raw_text`, returning `(peeled_prefix_trimmed_end, rest_after_prefix)`.
pub fn split_leading_official_prefix_lines(raw_text: &str) -> (&str, &str) {
    let trimmed_start = raw_text.trim_start();
    let mut peeled_end = 0usize;
    let mut scan = 0usize;
    while scan < trimmed_start.len() {
        let rem = &trimmed_start[scan..];
        let (line, next_scan) = match rem.find('\n') {
            Some(pos) => (&rem[..pos], scan + pos + 1),
            None => (rem, trimmed_start.len()),
        };
        if line.trim().is_empty() {
            scan = next_scan;
            continue;
        }
        if is_leading_boilerplate_prefix_line(line) {
            peeled_end = next_scan;
            scan = next_scan;
        } else {
            break;
        }
    }
    if peeled_end == 0 {
        ("", raw_text)
    } else {
        (
            trimmed_start[..peeled_end].trim_end(),
            &trimmed_start[peeled_end..],
        )
    }
}

/// Strips billing lines and official CC/Antigravity boilerplate from a standalone text block.
///
/// Returns:
/// - `None` if nothing changed (block is clean non-official text),
/// - `Some(String::new())` if the entire block was official boilerplate and should be dropped,
/// - `Some(cleaned)` if leading billing/official lines were peeled leaving non-empty custom text.
struct BoilerplateStripCacheEntry {
    orig: std::sync::Arc<str>,
    result: Option<String>,
}

const BOILERPLATE_STRIP_CACHE_MAX: usize = 256;

type BoilerplateStripCacheMap =
    std::collections::HashMap<(u64, u64, usize), Vec<BoilerplateStripCacheEntry>>;

static BOILERPLATE_STRIP_CACHE: std::sync::LazyLock<parking_lot::Mutex<BoilerplateStripCacheMap>> =
    std::sync::LazyLock::new(|| {
        parking_lot::Mutex::new(std::collections::HashMap::with_capacity(64))
    });

pub fn strip_official_boilerplate_from_text(raw_text: &str) -> Option<String> {
    if raw_text.len() >= 48 {
        let key = (
            crate::crypto_util::xxh64(raw_text.as_bytes(), 0),
            crate::crypto_util::xxh64(raw_text.as_bytes(), 0x243f_6a88_85a3_08d3),
            raw_text.len(),
        );
        {
            let cache = BOILERPLATE_STRIP_CACHE.lock();
            if let Some(bucket) = cache.get(&key)
                && let Some(e) = bucket.iter().find(|e| e.orig.as_ref() == raw_text)
            {
                return e.result.clone();
            }
        }
        let computed = strip_official_boilerplate_from_text_uncached(raw_text);
        {
            let mut cache = BOILERPLATE_STRIP_CACHE.lock();
            if cache.len() >= BOILERPLATE_STRIP_CACHE_MAX {
                cache.clear();
            }
            let bucket = cache.entry(key).or_default();
            if bucket.len() < 4 {
                bucket.push(BoilerplateStripCacheEntry {
                    orig: std::sync::Arc::from(raw_text),
                    result: computed.clone(),
                });
            }
        }
        return computed;
    }
    strip_official_boilerplate_from_text_uncached(raw_text)
}

fn strip_official_boilerplate_from_text_uncached(raw_text: &str) -> Option<String> {
    let near_cc_cleaned = crate::body_prep::strip_near_cc_prompts_and_identities(raw_text);
    let working = near_cc_cleaned.as_deref().unwrap_or(raw_text);
    let trimmed = working.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    if crate::inbound::text_matches_clone_signature(trimmed).is_some() {
        return near_cc_cleaned;
    }
    let (peeled, rest) = split_leading_official_prefix_lines(trimmed);
    let effective = if peeled.is_empty() {
        trimmed
    } else {
        rest.trim()
    };
    if effective.is_empty()
        || is_top_system_boilerplate_text(effective, false)
        || crate::body_prep::is_official_cc_boilerplate_system_block(effective)
        || is_agy_cli_identity_text(effective)
    {
        return Some(String::new());
    }
    if !peeled.is_empty() {
        Some(effective.to_owned())
    } else {
        near_cc_cleaned
    }
}

/// Strips official CC/Antigravity boilerplate from `<system-reminder>`-wrapped user context text
/// (including concatenated `<system-reminder>` segments), preserving non-official reminders.
///
/// Returns `Some(String::new())` when nothing remains after stripping; `None` when unchanged.
pub fn strip_official_boilerplate_from_reminder_text(raw: &str) -> Option<String> {
    let mut cursor = raw;
    let mut kept_parts: Vec<String> = Vec::new();
    let mut changed = false;
    let mut parsed_any = false;

    while let Some(seg_end) = ReminderWrapper::find_leading_balanced_reminder_end(cursor) {
        parsed_any = true;
        let seg = cursor[..seg_end].trim();
        let (wrapper, inner) = ReminderWrapper::detect_and_unwrap(seg);
        if wrapper != ReminderWrapper::Plain {
            match strip_official_boilerplate_from_text(inner) {
                Some(cleaned) => {
                    changed = true;
                    if !cleaned.is_empty() {
                        kept_parts.push(wrapper.wrap_idempotent(&cleaned, false));
                    }
                }
                None => kept_parts.push(seg.to_owned()),
            }
        } else {
            kept_parts.push(seg.to_owned());
        }
        cursor = cursor[seg_end..].trim_start();
    }

    if !parsed_any {
        return strip_official_boilerplate_from_text(raw);
    }

    if !cursor.trim().is_empty() {
        kept_parts.push(cursor.trim().to_owned());
    }

    changed.then(|| kept_parts.join("\n"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_classified_directive(
    raw_text: &str,
    role_hint: DirectiveRole,
    position: DirectivePos,
    verified_official: bool,
    seen_assistant: bool,
    cache_control: Option<CacheControlMark>,
    turn_controls: Option<TurnControls>,
    out: &mut Vec<SystemDirective>,
) {
    if raw_text.trim().is_empty() && cache_control.is_none() && turn_controls.is_none() {
        return;
    }
    let (peeled, rest) = split_leading_official_prefix_lines(raw_text);
    if !peeled.is_empty()
        && (!rest.trim().is_empty() || turn_controls.is_some())
        && !is_top_system_boilerplate_text(rest.trim(), verified_official)
    {
        out.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
            role_hint,
            position,
            wrapper: ReminderWrapper::Plain,
            text: peeled.to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        let (wrapper, inner) = ReminderWrapper::detect_and_unwrap(rest);
        let origin = classify_directive_text(inner, verified_official, seen_assistant);
        out.push(SystemDirective {
            origin,
            role_hint,
            position,
            wrapper: wrapper.clone(),
            text: if wrapper == ReminderWrapper::Plain {
                rest.to_owned()
            } else {
                inner.to_owned()
            },
            cache_control,
            turn_controls,
        });
        return;
    }

    let (wrapper, inner) = ReminderWrapper::detect_and_unwrap(raw_text);
    let origin = classify_directive_text(inner, verified_official, seen_assistant);
    out.push(SystemDirective {
        origin,
        role_hint,
        position,
        wrapper: wrapper.clone(),
        text: if wrapper == ReminderWrapper::Plain {
            raw_text.to_owned()
        } else {
            inner.to_owned()
        },
        cache_control,
        turn_controls,
    });
}

fn parse_top_system_directives(
    sys_val: &Value,
    verified_official: bool,
    out: &mut Vec<SystemDirective>,
) {
    let push_one =
        |raw_text: &str, cc: Option<CacheControlMark>, out: &mut Vec<SystemDirective>| {
            push_classified_directive(
                raw_text,
                DirectiveRole::System,
                DirectivePos::Leading,
                verified_official,
                false,
                cc,
                None,
                out,
            );
        };

    match sys_val {
        Value::String(s) => push_one(s, None, out),
        Value::Object(obj) => {
            let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
            let cc = parse_cache_control_mark(obj.get("cache_control"));
            push_one(text, cc, out);
        }
        Value::Array(arr) => {
            for entry in arr {
                match entry {
                    Value::String(s) => push_one(s, None, out),
                    Value::Object(obj) => {
                        let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                        let cc = parse_cache_control_mark(obj.get("cache_control"));
                        push_one(text, cc, out);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn parse_turn_controls_from_message(msg_obj: &Map<String, Value>) -> Option<TurnControls> {
    let output_config = msg_obj
        .get("output_config")
        .filter(|v| !v.is_null())
        .cloned();
    let clear_at = msg_obj.get("clear_at").filter(|v| !v.is_null()).cloned();
    let cache_control = parse_cache_control_mark(msg_obj.get("cache_control"));
    let tc = TurnControls {
        output_config,
        clear_at,
        cache_control,
    };
    tc.has_any_control().then_some(tc)
}

fn anchor_directive_pos(items: &[FlatItem]) -> DirectivePos {
    if items.is_empty() {
        DirectivePos::Leading
    } else {
        DirectivePos::AfterItem(items.len() - 1)
    }
}

fn parse_anthropic_messages(
    msgs: &[Value],
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let mut seen_assistant = false;

    for (msg_idx, msg_val) in msgs.iter().enumerate() {
        let mobj = msg_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("messages[{msg_idx}] must be an object"))
        })?;
        let role_str = mobj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        if role_str.eq_ignore_ascii_case("system") || role_str.eq_ignore_ascii_case("developer") {
            let role_hint = if role_str.eq_ignore_ascii_case("developer") {
                DirectiveRole::Developer
            } else {
                DirectiveRole::System
            };
            let turn_controls = parse_turn_controls_from_message(mobj);
            let pos = anchor_directive_pos(&req.items);
            let mut emitted_directive = false;

            match mobj.get("content") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => {
                    if !seen_assistant {
                        preview.push_system(s);
                    }
                    if !s.trim().is_empty() || turn_controls.is_some() {
                        push_classified_directive(
                            s,
                            role_hint,
                            pos,
                            false,
                            seen_assistant,
                            None,
                            turn_controls.clone(),
                            &mut req.directives,
                        );
                        emitted_directive = true;
                    }
                }
                Some(Value::Array(blocks)) => {
                    let mut remaining_tc = turn_controls.clone();
                    for blk in blocks {
                        if let Some(s) = blk.as_str() {
                            if !seen_assistant {
                                preview.push_system(s);
                            }
                            push_classified_directive(
                                s,
                                role_hint,
                                anchor_directive_pos(&req.items),
                                false,
                                seen_assistant,
                                None,
                                remaining_tc.take(),
                                &mut req.directives,
                            );
                            emitted_directive = true;
                            continue;
                        }
                        let Some(bobj) = blk.as_object() else {
                            continue;
                        };
                        let btype = bobj.get("type").and_then(Value::as_str).unwrap_or("");
                        if let Some(op) = parse_inline_tool_op(btype, bobj) {
                            let cc = parse_cache_control_mark(bobj.get("cache_control"));
                            req.items.push(FlatItem {
                                turn_index: 0,
                                role: FlatRole::User,
                                block: FlatBlock::InlineToolOp(op),
                                block_boundary: true,
                                cache_ttl: cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted)),
                                cache_scope: cc.and_then(|c| c.scope),
                                is_system_context: true,
                                readonly_protected: true,
                            });
                            continue;
                        }
                        if btype == "text" || btype.is_empty() {
                            let raw_t = bobj.get("text").and_then(Value::as_str).unwrap_or("");
                            if !seen_assistant {
                                preview.push_system(raw_t);
                            }
                            let blk_cc = parse_cache_control_mark(bobj.get("cache_control"));
                            let mut tc_here = remaining_tc.take();
                            if let (Some(tc), Some(cc_mark)) = (&mut tc_here, blk_cc.clone()) {
                                if tc.cache_control.is_none() {
                                    tc.cache_control = Some(cc_mark);
                                }
                            }
                            push_classified_directive(
                                raw_t,
                                role_hint,
                                anchor_directive_pos(&req.items),
                                false,
                                seen_assistant,
                                blk_cc,
                                tc_here,
                                &mut req.directives,
                            );
                            emitted_directive = true;
                        }
                    }
                }
                _ => {
                    return Err(WireError::InvalidRequest(format!(
                        "messages[{msg_idx}].content has invalid type"
                    )));
                }
            }

            // C3 invariant: preserve pure control `role: "system"` turn (`content: []` + `output_config`)!
            if !emitted_directive {
                if let Some(tc) = turn_controls {
                    req.directives.push(SystemDirective {
                        origin: if seen_assistant {
                            DirectiveOrigin::MidTurnContext
                        } else {
                            DirectiveOrigin::CustomSystem
                        },
                        role_hint,
                        position: anchor_directive_pos(&req.items),
                        wrapper: ReminderWrapper::Plain,
                        text: String::new(),
                        cache_control: tc.cache_control.clone(),
                        turn_controls: Some(tc),
                    });
                }
            }
            continue;
        }

        // Absorb OpenAI-style `role: "tool"` (or `"function"`) into canonical User `ToolResult`.
        if role_str.eq_ignore_ascii_case("tool") || role_str.eq_ignore_ascii_case("function") {
            let call_id = mobj
                .get("tool_call_id")
                .or_else(|| mobj.get("tool_use_id"))
                .or_else(|| mobj.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let tool_name = mobj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let is_error = mobj
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (output_text, attachments) =
                extract_anthropic_tool_result_content(mobj.get("content"));
            let msg_cc = parse_cache_control_mark(mobj.get("cache_control"));
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id,
                    tool_name,
                    output_text,
                    attachments,
                    is_error,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: msg_cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted)),
                cache_scope: msg_cc.and_then(|c| c.scope),
                is_system_context: false,
                readonly_protected: false,
            });
            continue;
        }

        let role = if role_str.eq_ignore_ascii_case("user") {
            FlatRole::User
        } else if role_str.eq_ignore_ascii_case("assistant") {
            seen_assistant = true;
            FlatRole::Assistant
        } else {
            return Err(WireError::InvalidRequest(format!(
                "messages[{msg_idx}]: unsupported role {role_str:?}"
            )));
        };

        let is_trailing_msg = msg_idx + 1 == msgs.len();
        let msg_cc = parse_cache_control_mark(mobj.get("cache_control"));

        // Absorb OpenAI-style assistant `reasoning_content` (no foreign signature).
        let mut emitted_openai_asst_fields = false;
        if role == FlatRole::Assistant {
            if let Some(rc) = mobj
                .get("reasoning_content")
                .or_else(|| mobj.get("reasoning"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                req.items.push(FlatItem {
                    turn_index: 0,
                    role: FlatRole::Assistant,
                    block: FlatBlock::Thinking {
                        text: Some(rc.to_owned()),
                        signature: None,
                        sealed: None,
                    },
                    block_boundary: true,
                    cache_ttl: None,
                    cache_scope: None,
                    is_system_context: false,
                    readonly_protected: true,
                });
                emitted_openai_asst_fields = true;
            }
        }

        match mobj.get("content") {
            None | Some(Value::Null) => {
                // Single empty/null-content message is safely skipped when other valid messages
                // exist (or assistant carries OpenAI `tool_calls`/`function_call`/`reasoning_content`);
                // if the entire request has zero valid items/controls, checked after the loop.
            }
            Some(Value::String(s)) => {
                if !s.is_empty() {
                    match role {
                        FlatRole::User => preview.push_tail(s),
                        FlatRole::Assistant => preview.push_assistant_tail_text(s, is_trailing_msg),
                    }
                    push_anthropic_text_segments(role, s, None, msg_cc, seen_assistant, req);
                }
            }
            Some(Value::Array(blocks)) => {
                for (blk_idx, blk) in blocks.iter().enumerate() {
                    if let Some(s) = blk.as_str() {
                        match role {
                            FlatRole::User => preview.push_tail(s),
                            FlatRole::Assistant => {
                                preview.push_assistant_tail_text(s, is_trailing_msg)
                            }
                        }
                        push_anthropic_text_segments(role, s, None, None, seen_assistant, req);
                        continue;
                    }
                    let bobj = blk.as_object().ok_or_else(|| {
                        WireError::InvalidRequest(format!(
                            "messages[{msg_idx}].content[{blk_idx}] must be an object"
                        ))
                    })?;
                    parse_anthropic_content_block(
                        role,
                        bobj,
                        blk,
                        seen_assistant,
                        is_trailing_msg,
                        req,
                        preview,
                    )?;
                }
            }
            _ => {
                return Err(WireError::InvalidRequest(format!(
                    "messages[{msg_idx}].content must be string or array"
                )));
            }
        }

        // Absorb OpenAI-style assistant `tool_calls[]` and legacy `function_call`.
        if role == FlatRole::Assistant {
            if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let Some(tc_obj) = tc.as_object() else {
                        continue;
                    };
                    let call_id = tc_obj
                        .get("id")
                        .or_else(|| tc_obj.get("call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let fn_obj = tc_obj
                        .get("function")
                        .or_else(|| tc_obj.get("custom"))
                        .and_then(Value::as_object)
                        .unwrap_or(tc_obj);
                    let name = fn_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_owned();
                    if name.is_empty() {
                        continue;
                    }
                    let args_json = match fn_obj.get("arguments").or_else(|| fn_obj.get("input")) {
                        Some(Value::String(s)) => {
                            let t = s.trim();
                            if t.is_empty() {
                                "{}".to_owned()
                            } else if serde_json::from_str::<Value>(t).is_ok() {
                                t.to_owned()
                            } else {
                                serde_json::to_string(&json!({ "input": s }))
                                    .unwrap_or_else(|_| "{}".to_owned())
                            }
                        }
                        Some(other) if !other.is_null() => {
                            serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned())
                        }
                        _ => "{}".to_owned(),
                    };
                    req.items.push(FlatItem {
                        turn_index: 0,
                        role: FlatRole::Assistant,
                        block: FlatBlock::ToolCall {
                            call_id,
                            name,
                            args_json,
                            signature: None,
                        },
                        block_boundary: true,
                        cache_ttl: None,
                        cache_scope: None,
                        is_system_context: false,
                        readonly_protected: false,
                    });
                    emitted_openai_asst_fields = true;
                }
            }
            if let Some(fc_obj) = mobj.get("function_call").and_then(Value::as_object) {
                let name = fc_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                if !name.is_empty() {
                    let args_json = match fc_obj.get("arguments") {
                        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
                        Some(other) if !other.is_null() => {
                            serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned())
                        }
                        _ => "{}".to_owned(),
                    };
                    req.items.push(FlatItem {
                        turn_index: 0,
                        role: FlatRole::Assistant,
                        block: FlatBlock::ToolCall {
                            call_id: format!("call_fc_{msg_idx}"),
                            name,
                            args_json,
                            signature: None,
                        },
                        block_boundary: true,
                        cache_ttl: None,
                        cache_scope: None,
                        is_system_context: false,
                        readonly_protected: false,
                    });
                    emitted_openai_asst_fields = true;
                }
            }
            let _ = emitted_openai_asst_fields;
        }
    }

    let has_turn_control = req.directives.iter().any(|d| d.turn_controls.is_some());
    let has_any_non_null_block_msg = msgs.iter().any(|m| {
        let Some(mo) = m.as_object() else {
            return false;
        };
        match mo.get("content") {
            Some(Value::Array(a)) if !a.is_empty() => true,
            Some(Value::String(s)) if !s.is_empty() => true,
            _ => {
                mo.get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                    || mo.get("function_call").is_some_and(Value::is_object)
                    || mo
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
            }
        }
    });
    if req.items.is_empty() && !has_turn_control && !has_any_non_null_block_msg {
        return Err(WireError::InvalidRequest(
            "`messages` must contain at least one non-empty message".to_owned(),
        ));
    }

    Ok(())
}

/// Pushes text from a `user` or `assistant` block, cleanly separating leading `<system-reminder>`
/// (both bare and CC `2.1.337` `id="<16..32hex>"`) segments so:
/// 1) Official `# Environment` and Commit Attribution blocks enter `directives` as `OfficialHarness`;
/// 2) User-side `<system-reminder>` blocks stay in `items` with `is_system_context = true`
///    (protecting `first_real_user_text_for_fp3()` and `# userEmail` scoping);
/// 3) Plain user text (including `<pasted_content id="...">`) stays `is_system_context = false`.
pub(crate) fn push_anthropic_text_segments(
    role: FlatRole,
    raw_text: &str,
    signature: Option<VendorSignature>,
    cc: Option<CacheControlMark>,
    seen_assistant: bool,
    req: &mut NormalizedFlatRequest,
) {
    if role == FlatRole::Assistant {
        if !raw_text.is_empty() || signature.is_some() {
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::Assistant,
                block: FlatBlock::Text {
                    text: raw_text.to_owned(),
                    signature,
                    phase: None,
                },
                block_boundary: true,
                cache_ttl: cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted)),
                cache_scope: cc.and_then(|c| c.scope),
                is_system_context: false,
                readonly_protected: false,
            });
        }
        return;
    }

    // Fast check: whole block is a single bare or hex-id `<system-reminder>`
    let (whole_wrap, whole_inner) = ReminderWrapper::detect_and_unwrap(raw_text);
    if whole_wrap != ReminderWrapper::Plain {
        if is_official_environment_block(whole_inner) {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: anchor_directive_pos(&req.items),
                wrapper: whole_wrap,
                text: whole_inner.to_owned(),
                cache_control: cc,
                turn_controls: None,
            });
            return;
        }
        if is_official_attribution_text(whole_inner) {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(
                    OfficialHarnessKind::OfficialAttributionBlock,
                ),
                role_hint: DirectiveRole::System,
                position: anchor_directive_pos(&req.items),
                wrapper: whole_wrap,
                text: whole_inner.to_owned(),
                cache_control: cc,
                turn_controls: None,
            });
            return;
        }
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Text {
                text: raw_text.to_owned(),
                signature,
                phase: None,
            },
            block_boundary: true,
            cache_ttl: cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted)),
            cache_scope: cc.and_then(|c| c.scope),
            is_system_context: true,
            readonly_protected: false,
        });
        return;
    }

    // Check if a single string concatenates leading `<system-reminder>`(s) before real user text
    let mut cursor = raw_text;
    let mut split_any = false;
    while let Some(seg_end) = ReminderWrapper::find_leading_balanced_reminder_end(cursor)
        .or_else(|| LEADING_CAVEAT_BLOCK_RE.find(cursor).map(|m| m.end()))
    {
        let seg = cursor[..seg_end].trim();
        let (seg_wrap, seg_inner) = ReminderWrapper::detect_and_unwrap(seg);
        let valid_pair =
            seg_wrap != ReminderWrapper::Plain || seg.starts_with("<local-command-caveat>");
        if !valid_pair {
            break;
        }
        split_any = true;
        if is_official_environment_block(seg_inner) {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: anchor_directive_pos(&req.items),
                wrapper: seg_wrap,
                text: seg_inner.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        } else if is_official_attribution_text(seg_inner) {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(
                    OfficialHarnessKind::OfficialAttributionBlock,
                ),
                role_hint: DirectiveRole::System,
                position: anchor_directive_pos(&req.items),
                wrapper: seg_wrap,
                text: seg_inner.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        } else {
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::Text {
                    text: seg.to_owned(),
                    signature: None,
                    phase: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: true,
                readonly_protected: false,
            });
        }
        cursor = &cursor[seg_end..];
    }

    let remainder = if split_any {
        cursor
            .strip_prefix("\r\n")
            .or_else(|| cursor.strip_prefix('\n'))
            .unwrap_or(cursor)
    } else {
        raw_text
    };

    if !remainder.is_empty() || signature.is_some() || (!split_any && cc.is_some()) {
        let is_agy = !seen_assistant && is_pure_agy_cli_header_block(remainder);
        if is_agy {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: remainder.to_owned(),
                cache_control: cc,
                turn_controls: None,
            });
            return;
        }
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Text {
                text: remainder.to_owned(),
                signature,
                phase: None,
            },
            block_boundary: !split_any,
            cache_ttl: cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted)),
            cache_scope: cc.and_then(|c| c.scope),
            is_system_context: false,
            readonly_protected: false,
        });
    }
}

fn extract_origin_account_from_block_or_sig(
    bobj: &Map<String, Value>,
    sig_str: &str,
) -> Option<CompactString> {
    if let Some(acct) = bobj
        .get("_kinAccountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(CompactString::from(acct));
    }
    if let Some(rest) = sig_str.strip_prefix(CLIENT_SIG_PREFIX) {
        if let Some((owner, _)) = rest.split_once('_') {
            if !owner.is_empty() {
                return Some(CompactString::from(owner));
            }
        }
    }
    lookup_anthropic_signature_owner(sig_str)
}

fn extract_anthropic_tool_result_content(content: Option<&Value>) -> (String, Vec<FlatMedia>) {
    let Some(val) = content else {
        return (String::new(), Vec::new());
    };
    match val {
        Value::Null => (String::new(), Vec::new()),
        Value::String(s) => (s.clone(), Vec::new()),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    texts.push(s.to_owned());
                    continue;
                }
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let btype = obj.get("type").and_then(Value::as_str).unwrap_or("text");
                if btype == "text"
                    || btype == "input_text"
                    || btype == "output_text"
                    || btype.is_empty()
                {
                    if let Some(t) = obj.get("text").and_then(Value::as_str) {
                        texts.push(t.to_owned());
                    }
                } else if let Some(kind) = match btype {
                    "image" => Some(MediaKind::Image),
                    "document" => Some(MediaKind::Document),
                    "audio" => Some(MediaKind::Audio),
                    "video" => Some(MediaKind::Video),
                    _ => None,
                } {
                    if let Some(media) = parse_anthropic_media_block(kind, obj) {
                        attachments.push(media);
                    }
                }
            }
            (texts.join("\n"), attachments)
        }
        other => (other.to_string(), Vec::new()),
    }
}

fn parse_anthropic_inbound_signature(
    bobj: &Map<String, Value>,
    s: &str,
) -> Option<VendorSignature> {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || crate::wire::gemini::is_forged_gemini_thought_signature(trimmed)
        || crate::wire::gemini::is_mock_thought_signature(trimmed)
        || trimmed.starts_with("rs_")
    {
        return None;
    }
    if let Some(gem_owner) = crate::wire::gemini::lookup_gemini_signature_owner(trimmed) {
        return Some(VendorSignature::new(
            VendorProto::Gemini,
            Some(gem_owner),
            trimmed,
        ));
    }
    let owner = extract_origin_account_from_block_or_sig(bobj, trimmed);
    Some(VendorSignature::new(VendorProto::Anthropic, owner, trimmed))
}

fn parse_inline_tool_op(btype: &str, bobj: &Map<String, Value>) -> Option<InlineToolOp> {
    match btype {
        "tool_addition" => {
            let def = bobj
                .get("tool")
                .or_else(|| bobj.get("definition"))
                .cloned()
                .unwrap_or_else(|| Value::Object(bobj.clone()));
            Some(InlineToolOp::ToolAddition { definition: def })
        }
        "tool_removal" => {
            let tool_name = bobj
                .get("tool")
                .and_then(|t| t.get("name").or_else(|| t.get("tool_name")))
                .or_else(|| bobj.get("tool_name"))
                .or_else(|| bobj.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_default()
                .to_owned();
            Some(InlineToolOp::ToolRemoval { tool_name })
        }
        "tool_reference" => {
            let tool_name = bobj
                .get("tool_name")
                .or_else(|| bobj.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut extra = bobj.clone();
            extra.remove("type");
            extra.remove("tool_name");
            extra.remove("cache_control");
            let payload = (!extra.is_empty()).then_some(Value::Object(extra));
            Some(InlineToolOp::ToolReference { tool_name, payload })
        }
        _ => None,
    }
}

fn parse_anthropic_media_block(kind: MediaKind, bobj: &Map<String, Value>) -> Option<FlatMedia> {
    let src = bobj.get("source")?.as_object()?;
    let src_type = src.get("type").and_then(Value::as_str).unwrap_or("");
    let default_mime = match kind {
        MediaKind::Image => "image/png",
        MediaKind::Document => "application/pdf",
        MediaKind::Audio => "audio/wav",
        MediaKind::Video => "video/mp4",
    };
    let raw_mime = src
        .get("media_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_mime);
    let filename = bobj
        .get("title")
        .or_else(|| src.get("filename"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let source = match src_type {
        "url" => {
            let url = src.get("url").and_then(Value::as_str).unwrap_or("").trim();
            if url.is_empty() {
                return None;
            }
            if let Some((_data_mime, data)) = split_data_url(url) {
                MediaSource::Base64 { data }
            } else {
                MediaSource::Url {
                    url: url.to_owned(),
                }
            }
        }
        "file" => {
            let file_id = src
                .get("file_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if file_id.is_empty() {
                return None;
            }
            MediaSource::FileId {
                file_id: file_id.to_owned(),
            }
        }
        "text" => {
            let data = src.get("data").and_then(Value::as_str).unwrap_or("");
            MediaSource::Text {
                data: data.to_owned(),
            }
        }
        _ => {
            // `"base64"` or fallback inspection
            if let Some(data) = src.get("data").and_then(Value::as_str) {
                MediaSource::Base64 {
                    data: data.to_owned(),
                }
            } else if let Some(url) = src
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                MediaSource::Url {
                    url: url.to_owned(),
                }
            } else if let Some(fid) = src
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                MediaSource::FileId {
                    file_id: fid.to_owned(),
                }
            } else {
                return None;
            }
        }
    };

    let media_type = if src_type == "text" && src.get("media_type").is_none() {
        CompactString::const_new("text/plain")
    } else {
        CompactString::from(raw_mime)
    };

    let detail = bobj
        .get("detail")
        .or_else(|| src.get("detail"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let context = bobj
        .get("context")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let citations = bobj.get("citations").filter(|v| !v.is_null()).cloned();

    Some(FlatMedia {
        kind,
        media_type,
        source,
        detail,
        filename,
        context,
        citations,
        video_metadata: None,
        media_resolution: None,
    })
}

fn parse_anthropic_content_block(
    role: FlatRole,
    bobj: &Map<String, Value>,
    raw_block: &Value,
    seen_assistant: bool,
    is_trailing_msg: bool,
    req: &mut NormalizedFlatRequest,
    preview: &mut BoundedPreviewBuffers,
) -> Result<(), WireError> {
    let btype = bobj.get("type").and_then(Value::as_str).unwrap_or("");
    let cc = parse_cache_control_mark(bobj.get("cache_control"));
    let cache_ttl = cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted));
    let cache_scope = cc.clone().and_then(|c| c.scope);

    if let Some(op) = parse_inline_tool_op(btype, bobj) {
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::InlineToolOp(op),
            block_boundary: true,
            cache_ttl,
            cache_scope,
            is_system_context: true,
            readonly_protected: true,
        });
        return Ok(());
    }

    match btype {
        "text" | "" => {
            let text = bobj.get("text").and_then(Value::as_str).unwrap_or("");
            match role {
                FlatRole::User => preview.push_tail(text),
                FlatRole::Assistant => preview.push_assistant_tail_text(text, is_trailing_msg),
            }
            let sig = bobj
                .get("signature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|s| parse_anthropic_inbound_signature(bobj, s));
            push_anthropic_text_segments(role, text, sig, cc, seen_assistant, req);
        }
        "thinking" => {
            let text = bobj
                .get("thinking")
                .or_else(|| bobj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let sig = bobj
                .get("signature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|s| parse_anthropic_inbound_signature(bobj, s));
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some(text.to_owned()),
                    signature: sig,
                    sealed: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            });
        }
        "redacted_thinking" => {
            let data = match bobj.get("data") {
                Some(Value::String(s)) => s.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => String::new(),
            };
            let owner = extract_origin_account_from_block_or_sig(bobj, &data);
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::AnthropicRedactedThinking {
                        data,
                        origin_account_id: owner,
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            });
        }
        "image" => {
            if let Some(media) = parse_anthropic_media_block(MediaKind::Image, bobj) {
                req.items.push(FlatItem {
                    turn_index: 0,
                    role,
                    block: FlatBlock::Media(media),
                    block_boundary: true,
                    cache_ttl,
                    cache_scope,
                    is_system_context: false,
                    readonly_protected: true,
                });
            }
        }
        "document" => {
            if let Some(media) = parse_anthropic_media_block(MediaKind::Document, bobj) {
                req.items.push(FlatItem {
                    turn_index: 0,
                    role,
                    block: FlatBlock::Media(media),
                    block_boundary: true,
                    cache_ttl,
                    cache_scope,
                    is_system_context: false,
                    readonly_protected: true,
                });
            }
        }
        "tool_use" => {
            let call_id = bobj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let name = bobj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args_json = match bobj.get("input") {
                None | Some(Value::Null) => "{}".to_owned(),
                Some(Value::String(s)) => {
                    if serde_json::from_str::<Value>(s).is_ok() {
                        s.clone()
                    } else {
                        serde_json::to_string(&json!({ "input": s }))
                            .unwrap_or_else(|_| "{}".to_owned())
                    }
                }
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_owned()),
            };
            let sig = bobj
                .get("signature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|s| parse_anthropic_inbound_signature(bobj, s));
            let has_sig = sig.is_some();
            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature: sig,
                },
                block_boundary: true,
                cache_ttl,
                cache_scope,
                is_system_context: false,
                readonly_protected: has_sig,
            });
        }
        "tool_result" => {
            let call_id = bobj
                .get("tool_use_id")
                .or_else(|| bobj.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let is_error = bobj
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut text_parts: Vec<String> = Vec::new();
            let mut attachments: Vec<FlatMedia> = Vec::new();
            let mut loaded_tools: Vec<String> = Vec::new();

            match bobj.get("content") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => {
                    text_parts.push(s.clone());
                }
                Some(Value::Array(inner_arr)) => {
                    for part in inner_arr {
                        if let Some(s) = part.as_str() {
                            text_parts.push(s.to_owned());
                            continue;
                        }
                        let Some(pobj) = part.as_object() else {
                            continue;
                        };
                        match pobj.get("type").and_then(Value::as_str).unwrap_or("text") {
                            "text" => {
                                if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                                    text_parts.push(t.to_owned());
                                }
                            }
                            "image" => {
                                if let Some(m) = parse_anthropic_media_block(MediaKind::Image, pobj)
                                {
                                    attachments.push(m);
                                }
                            }
                            "document" => {
                                if let Some(m) =
                                    parse_anthropic_media_block(MediaKind::Document, pobj)
                                {
                                    attachments.push(m);
                                }
                            }
                            "tool_reference" => {
                                if let Some(tname) = pobj
                                    .get("tool_name")
                                    .or_else(|| pobj.get("name"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    loaded_tools.push(tname.to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some(other) => {
                    let s = other.to_string();
                    text_parts.push(s);
                }
            }

            req.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id,
                    tool_name: None,
                    output_text: text_parts.join("\n"),
                    attachments,
                    is_error,
                    loaded_tools,
                },
                block_boundary: true,
                cache_ttl,
                cache_scope,
                is_system_context: false,
                readonly_protected: false,
            });
        }
        _ => {
            // Hosted/provider history block (`server_tool_use`, `web_search_tool_result`, `compaction`, etc.)
            let mut stripped = raw_block.clone();
            if let Some(sobj) = stripped.as_object_mut() {
                sobj.remove("_kinAccountId");
            }
            req.items.push(FlatItem {
                turn_index: 0,
                role,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload: stripped,
                    }),
                },
                block_boundary: true,
                cache_ttl,
                cache_scope,
                is_system_context: false,
                readonly_protected: true,
            });
        }
    }

    Ok(())
}

fn parse_anthropic_tools(arr: &[Value], out: &mut Vec<FlatToolDef>) -> Result<(), WireError> {
    let spec = current_spec();
    for (idx, tool_val) in arr.iter().enumerate() {
        let tobj = tool_val.as_object().ok_or_else(|| {
            WireError::InvalidRequest(format!("tools[{idx}] must be a JSON object"))
        })?;
        let raw_type = tobj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let cc = parse_cache_control_mark(tobj.get("cache_control"));
        let cache_ttl = cc.as_ref().map(|c| c.ttl.unwrap_or(CacheTtl::Omitted));
        let cache_scope = cc.and_then(|c| c.scope);

        // OpenAI `{ "type": "function", "function": { ... } }` fallback tolerance
        if raw_type == "function" && tobj.get("function").is_some_and(Value::is_object) {
            let fn_obj = tobj.get("function").and_then(Value::as_object).unwrap();
            let name = fn_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if name.is_empty() {
                continue;
            }
            let description = fn_obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let input_schema = fn_obj
                .get("parameters")
                .or_else(|| fn_obj.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let strict = fn_obj.get("strict").and_then(Value::as_bool);
            out.push(FlatToolDef {
                name,
                description,
                input_schema,
                strict,
                defer_loading: tobj
                    .get("defer_loading")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                eager_input_streaming: tobj.get("eager_input_streaming").and_then(Value::as_bool),
                cache_ttl,
                cache_scope,
                custom_tool: false,
                namespace: None,
                namespace_raw_name: None,
                namespace_description: None,
                server_tool_type: None,
                raw_server_spec: None,
            });
            continue;
        }

        // Provider/server tools (`web_search_20250305`, `advisor_20260301`, `bash_20250124`, etc.)
        if !raw_type.is_empty() && raw_type != "custom" && raw_type != "function" {
            let is_server =
                spec.is_provider_tool_type(raw_type) || tobj.get("input_schema").is_none();
            if is_server {
                let fallback_name = spec
                    .nested_schemas
                    .provider_tool_names
                    .get(raw_type)
                    .map(String::as_str)
                    .unwrap_or(raw_type);
                let name = tobj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(fallback_name)
                    .to_owned();
                out.push(FlatToolDef {
                    name,
                    description: tobj
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    input_schema: tobj.get("input_schema").cloned().unwrap_or(Value::Null),
                    strict: tobj.get("strict").and_then(Value::as_bool),
                    defer_loading: tobj
                        .get("defer_loading")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    eager_input_streaming: tobj
                        .get("eager_input_streaming")
                        .and_then(Value::as_bool),
                    cache_ttl,
                    cache_scope,
                    custom_tool: false,
                    namespace: None,
                    namespace_raw_name: None,
                    namespace_description: None,
                    server_tool_type: Some(CompactString::from(raw_type)),
                    raw_server_spec: Some(tool_val.clone()),
                });
                continue;
            }
        }

        let name = tobj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err(WireError::InvalidRequest(format!(
                "tools[{idx}].name is required"
            )));
        }
        let description = tobj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let input_schema = tobj
            .get("input_schema")
            .or_else(|| tobj.get("parameters"))
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        let strict = tobj.get("strict").and_then(Value::as_bool);
        let defer_loading = tobj
            .get("defer_loading")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || tobj
                .get("custom")
                .and_then(|c| c.get("defer_loading"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let eager_input_streaming = tobj.get("eager_input_streaming").and_then(Value::as_bool);
        let has_extra_custom =
            tobj.contains_key("allowed_callers") || tobj.contains_key("input_examples");

        out.push(FlatToolDef {
            name,
            description,
            input_schema,
            strict,
            defer_loading,
            eager_input_streaming,
            cache_ttl,
            cache_scope,
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            server_tool_type: None,
            raw_server_spec: has_extra_custom.then(|| tool_val.clone()),
        });
    }
    Ok(())
}

fn parse_anthropic_tool_choice(tc_val: &Value) -> Result<(ToolChoice, Option<bool>), WireError> {
    if let Some(s) = tc_val.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok((ToolChoice::Auto, None)),
            "any" | "required" => Ok((ToolChoice::Any, None)),
            "none" => Ok((ToolChoice::None, None)),
            other => Ok((
                ToolChoice::Tool {
                    name: other.to_owned(),
                },
                None,
            )),
        };
    }
    let obj = tc_val.as_object().ok_or_else(|| {
        WireError::InvalidRequest("`tool_choice` must be object or string".into())
    })?;
    let disable_parallel = obj
        .get("disable_parallel_tool_use")
        .and_then(Value::as_bool);
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let choice = match ty.as_str() {
        "auto" => ToolChoice::Auto,
        "any" | "required" => ToolChoice::Any,
        "none" => ToolChoice::None,
        "tool" | "function" => {
            let name = obj
                .get("name")
                .or_else(|| obj.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if name.is_empty() {
                return Err(WireError::InvalidRequest(
                    "`tool_choice` of type `tool` requires `name`".into(),
                ));
            }
            ToolChoice::Tool { name }
        }
        other => {
            return Err(WireError::InvalidRequest(format!(
                "unsupported Anthropic `tool_choice.type`: {other:?}"
            )));
        }
    };
    Ok((choice, disable_parallel))
}

#[allow(dead_code)]
fn parse_anthropic_thinking_mode(th_val: &Value) -> ThinkingMode {
    super::parse_unified_thinking_object(th_val)
        .map(|(m, _)| m)
        .unwrap_or(ThinkingMode::Unspecified)
}

// ============================================================================
// Anthropic Streaming SSE Encoder (#22 Iron Law 2)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnthropicBlockKind {
    Thinking,
    Text,
    ToolUse,
}

#[derive(Debug)]
struct OpenAnthropicBlock {
    client_index: u32,
    kind: AnthropicBlockKind,
    open: bool,
    emitted_args: bool,
    emitted_signature: bool,
}

fn is_real_gemini_thought_signature(sig: &VendorSignature) -> bool {
    sig.proto == VendorProto::Gemini
        && !sig.raw_signature.is_empty()
        && !crate::wire::gemini::is_mock_thought_signature(&sig.raw_signature)
        && !crate::wire::gemini::is_forged_gemini_thought_signature(&sig.raw_signature)
}

fn is_anthropic_citation(value: &Value) -> bool {
    !matches!(
        value["type"].as_str(),
        Some("url_citation" | "file_citation" | "container_file_citation" | "file_path")
    )
}

#[derive(Debug, Default)]
pub struct AnthropicStreamEncoder {
    cc_echo: Option<crate::cc_identity::CcMessageEcho>,
    use_noop_delta_keepalive: bool,
    message_id: String,
    model: String,
    service_tier: Option<CompactString>,
    usage_iterations: Option<Vec<Value>>,
    started_message: bool,
    stopped: bool,
    errored: bool,
    has_tool_call: bool,
    has_text_block: bool,
    emitted_any_thinking_signature: bool,
    pending_gemini_thought_signature: Option<VendorSignature>,
    usage: FlatUsage,
    next_client_index: u32,
    upstream_to_client: HashMap<u32, OpenAnthropicBlock>,
    ignored_upstream_indices: HashSet<u32>,
}

fn build_anthropic_usage_object(
    usage: &FlatUsage,
    service_tier: Option<&str>,
    always_include_input: bool,
    min_one_output: bool,
) -> Map<String, Value> {
    let mut usage_obj = Map::new();
    if always_include_input {
        usage_obj.insert(
            "input_tokens".to_owned(),
            Value::Number(usage.input_tokens.unwrap_or(0).into()),
        );
    } else if let Some(inp) = usage.input_tokens.filter(|&v| v > 0) {
        usage_obj.insert("input_tokens".to_owned(), Value::Number(inp.into()));
    }

    let out_toks = if min_one_output {
        usage.output_tokens.unwrap_or(1).max(1)
    } else {
        usage.output_tokens.unwrap_or(0)
    };
    usage_obj.insert("output_tokens".to_owned(), Value::Number(out_toks.into()));

    if let Some(cr) = usage.cache_read_input_tokens.filter(|&v| v > 0) {
        usage_obj.insert(
            "cache_read_input_tokens".to_owned(),
            Value::Number(cr.into()),
        );
    }

    let five_opt = usage.cache_creation_5m_tokens;
    let hour_opt = usage.cache_creation_1h_tokens;
    let split_sum = five_opt.unwrap_or(0).saturating_add(hour_opt.unwrap_or(0));
    let effective_cw = usage
        .cache_creation_input_tokens
        .map(|cw| cw.max(split_sum))
        .or_else(|| (split_sum > 0).then_some(split_sum));
    if let Some(cw) = effective_cw.filter(|&v| v > 0) {
        usage_obj.insert(
            "cache_creation_input_tokens".to_owned(),
            Value::Number(cw.into()),
        );
    }
    if five_opt.is_some() || hour_opt.is_some() {
        usage_obj.insert(
            "cache_creation".to_owned(),
            json!({
                "ephemeral_5m_input_tokens": five_opt.unwrap_or(0),
                "ephemeral_1h_input_tokens": hour_opt.unwrap_or(0),
            }),
        );
    }

    if let Some(ws) = usage.web_search_requests.filter(|&v| v > 0) {
        usage_obj.insert(
            "server_tool_use".to_owned(),
            json!({ "web_search_requests": ws }),
        );
    }

    if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
        usage_obj.insert("service_tier".to_owned(), Value::String(tier.to_owned()));
    }

    usage_obj
}

impl AnthropicStreamEncoder {
    pub fn with_cc_echo(mut self, echo: crate::cc_identity::CcMessageEcho) -> Self {
        self.cc_echo = Some(echo);
        self
    }

    pub fn with_user_agent(mut self, user_agent: &str) -> Self {
        self.use_noop_delta_keepalive =
            crate::keepalive::should_use_claude_code_noop_delta_keepalive(user_agent);
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_service_tier(mut self, tier: impl Into<CompactString>) -> Self {
        let t = tier.into();
        self.service_tier = (!t.trim().is_empty()).then_some(t);
        self
    }

    pub fn set_service_tier(&mut self, tier: Option<CompactString>) {
        self.service_tier = tier.filter(|t| !t.trim().is_empty());
    }

    pub fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        if let Some(iters) = iterations {
            if !iters.is_empty() {
                self.usage_iterations = Some(iters);
            }
        }
    }

    fn effective_message_id(&self) -> String {
        if !self.message_id.is_empty() {
            if self.message_id.starts_with("msg_") {
                self.message_id.clone()
            } else {
                format!("msg_{}", self.message_id)
            }
        } else {
            synth_prefixed_id("msg_", &self.model, u64::from(self.next_client_index))
        }
    }

    fn ensure_message_start(&mut self, out: &mut BytesMut) {
        if self.started_message {
            return;
        }
        self.started_message = true;
        let id = self.effective_message_id();
        let usage_obj =
            build_anthropic_usage_object(&self.usage, self.service_tier.as_deref(), true, true);

        let mut payload = json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": Value::Object(usage_obj),
            }
        });
        if let Some(echo) = self.cc_echo.take() {
            echo.apply(&mut payload["message"]);
        }
        write_named_sse(out, "message_start", &payload);
    }

    /// Closes any currently open non-tool blocks (or all open blocks when `include_tools` is true)
    /// in ascending client index order so blocks never overlap out of order.
    fn close_open_blocks(
        &mut self,
        out: &mut BytesMut,
        except_upstream: Option<u32>,
        include_tools: bool,
    ) {
        let mut to_close: Vec<(u32, u32)> = self
            .upstream_to_client
            .iter()
            .filter(|(u_idx, blk)| {
                blk.open
                    && Some(**u_idx) != except_upstream
                    && (include_tools || blk.kind != AnthropicBlockKind::ToolUse)
            })
            .map(|(u_idx, blk)| (blk.client_index, *u_idx))
            .collect();
        to_close.sort_unstable_by_key(|(c_idx, _)| *c_idx);

        for (c_idx, u_idx) in to_close {
            if let Some(blk) = self.upstream_to_client.get_mut(&u_idx) {
                if blk.kind == AnthropicBlockKind::ToolUse && !blk.emitted_args {
                    write_named_sse(
                        out,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": c_idx,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": "{}"
                            }
                        }),
                    );
                    blk.emitted_args = true;
                }
                blk.open = false;
            }
            write_named_sse(
                out,
                "content_block_stop",
                &json!({
                    "type": "content_block_stop",
                    "index": c_idx,
                }),
            );
        }
    }

    fn ensure_open_thinking_or_text(
        &mut self,
        out: &mut BytesMut,
        upstream_index: u32,
        kind: AnthropicBlockKind,
    ) -> u32 {
        if let Some(existing) = self.upstream_to_client.get(&upstream_index) {
            if existing.open && existing.kind == kind {
                return existing.client_index;
            }
        }
        self.ensure_message_start(out);
        self.close_open_blocks(out, Some(upstream_index), false);
        let c_idx = self.next_client_index;
        self.next_client_index += 1;

        let content_block = match kind {
            AnthropicBlockKind::Thinking => json!({
                "type": "thinking",
                "thinking": "",
            }),
            AnthropicBlockKind::Text => {
                self.has_text_block = true;
                json!({
                    "type": "text",
                    "text": "",
                })
            }
            AnthropicBlockKind::ToolUse => unreachable!(),
        };
        write_named_sse(
            out,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": c_idx,
                "content_block": content_block,
            }),
        );
        self.upstream_to_client.insert(
            upstream_index,
            OpenAnthropicBlock {
                client_index: c_idx,
                kind,
                open: true,
                emitted_args: false,
                emitted_signature: false,
            },
        );
        c_idx
    }

    fn emit_signed_thinking_block(&mut self, out: &mut BytesMut, sig: &str) {
        self.ensure_message_start(out);
        self.close_open_blocks(out, None, false);
        let c_idx = self.next_client_index;
        self.next_client_index += 1;
        write_named_sse(
            out,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": c_idx,
                "content_block": {
                    "type": "thinking",
                    "thinking": "",
                }
            }),
        );
        write_named_sse(
            out,
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": c_idx,
                "delta": {
                    "type": "signature_delta",
                    "signature": sig,
                }
            }),
        );
        write_named_sse(
            out,
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": c_idx,
            }),
        );
        self.emitted_any_thinking_signature = true;
    }

    fn attach_or_emit_gemini_thought_signature(
        &mut self,
        out: &mut BytesMut,
        sig: &VendorSignature,
        allow_synthetic_block: bool,
    ) {
        if !is_real_gemini_thought_signature(sig) || self.emitted_any_thinking_signature {
            return;
        }
        if let Some((c_idx, u_idx)) = self
            .upstream_to_client
            .iter()
            .filter(|(_, blk)| {
                blk.open && blk.kind == AnthropicBlockKind::Thinking && !blk.emitted_signature
            })
            .map(|(u_idx, blk)| (blk.client_index, *u_idx))
            .max_by_key(|(c_idx, _)| *c_idx)
        {
            if let Some(blk) = self.upstream_to_client.get_mut(&u_idx) {
                blk.emitted_signature = true;
            }
            self.emitted_any_thinking_signature = true;
            self.pending_gemini_thought_signature = None;
            write_named_sse(
                out,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": c_idx,
                    "delta": {
                        "type": "signature_delta",
                        "signature": sig.raw_signature,
                    }
                }),
            );
        } else if allow_synthetic_block {
            self.pending_gemini_thought_signature = None;
            self.emit_signed_thinking_block(out, &sig.raw_signature);
        } else {
            self.pending_gemini_thought_signature = Some(sig.clone());
        }
    }
}

impl ClientStreamEncoder for AnthropicStreamEncoder {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn set_service_tier(&mut self, tier: Option<CompactString>) {
        AnthropicStreamEncoder::set_service_tier(self, tier);
    }

    fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        AnthropicStreamEncoder::set_usage_iterations(self, iterations);
    }

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError> {
        if self.stopped || self.errored {
            return Ok(());
        }

        match ev {
            FlatStreamEvent::MessageStart {
                message_id, model, ..
            } => {
                if !message_id.is_empty() {
                    self.message_id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
                // Defer emitting `message_start` until first block/Stop so an immediate
                // `Usage` event right after `MessageStart` populates `message_start.usage`.
            }
            FlatStreamEvent::ThinkingStart { .. } => {
                // Lazily open `thinking` on the first non-empty `ThinkingDelta` or `ThinkingSignature`
                // so empty upstream thinking stubs never produce index gaps (#22 Iron Law 2).
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                if text.is_empty() {
                    return Ok(());
                }
                let c_idx =
                    self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Thinking);
                #[derive(Serialize)]
                struct ThinkingDeltaInner<'a> {
                    #[serde(rename = "type")]
                    delta_type: &'static str,
                    thinking: &'a str,
                }
                #[derive(Serialize)]
                struct ThinkingDeltaFrame<'a> {
                    #[serde(rename = "type")]
                    event_type: &'static str,
                    index: u32,
                    delta: ThinkingDeltaInner<'a>,
                }
                write_named_sse_typed(
                    out,
                    "content_block_delta",
                    &ThinkingDeltaFrame {
                        event_type: "content_block_delta",
                        index: c_idx,
                        delta: ThinkingDeltaInner {
                            delta_type: "thinking_delta",
                            thinking: &text,
                        },
                    },
                );
            }
            FlatStreamEvent::ThinkingSignature { index, signature } => {
                if signature.raw_signature.is_empty() {
                    return Ok(());
                }
                if let Some(ref acct) = signature.origin_account_id {
                    record_anthropic_signature_owner(&signature.raw_signature, acct);
                }
                let is_open_thinking_at_index = self
                    .upstream_to_client
                    .get(&index)
                    .is_some_and(|blk| blk.open && blk.kind == AnthropicBlockKind::Thinking);
                if !is_open_thinking_at_index && self.has_text_block {
                    // Never open a trailing empty `thinking` block after `text` (#4159);
                    // Stash any Gemini thoughtSignature for tool turns and drop it on pure-text turns.
                    self.attach_or_emit_gemini_thought_signature(out, &signature, false);
                    return Ok(());
                }
                let c_idx =
                    self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Thinking);
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    blk.emitted_signature = true;
                }
                self.emitted_any_thinking_signature = true;
                self.pending_gemini_thought_signature = None;
                write_named_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": c_idx,
                        "delta": {
                            "type": "signature_delta",
                            "signature": signature.raw_signature,
                        }
                    }),
                );
            }
            FlatStreamEvent::SealedThinking { sealed, .. } => {
                match sealed {
                    SealedBlob::AnthropicRedactedThinking {
                        data,
                        origin_account_id,
                    } => {
                        if let Some(ref acct) = origin_account_id {
                            record_anthropic_signature_owner(&data, acct);
                        }
                        self.ensure_message_start(out);
                        self.close_open_blocks(out, None, false);
                        let c_idx = self.next_client_index;
                        self.next_client_index += 1;
                        write_named_sse(
                            out,
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": c_idx,
                                "content_block": {
                                    "type": "redacted_thinking",
                                    "data": data,
                                }
                            }),
                        );
                        write_named_sse(
                            out,
                            "content_block_stop",
                            &json!({
                                "type": "content_block_stop",
                                "index": c_idx,
                            }),
                        );
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    } => {
                        self.ensure_message_start(out);
                        self.close_open_blocks(out, None, false);
                        let c_idx = self.next_client_index;
                        self.next_client_index += 1;
                        let blk_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                        if blk_type == "compaction" {
                            let content_str = payload
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let mut start_blk = payload.clone();
                            if !content_str.is_empty() {
                                if let Some(obj) = start_blk.as_object_mut() {
                                    obj.insert("content".to_owned(), Value::String(String::new()));
                                }
                            }
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": start_blk,
                                }),
                            );
                            if !content_str.is_empty() {
                                write_named_sse(
                                    out,
                                    "content_block_delta",
                                    &json!({
                                        "type": "content_block_delta",
                                        "index": c_idx,
                                        "delta": {
                                            "type": "compaction_delta",
                                            "content": content_str,
                                        }
                                    }),
                                );
                            }
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        } else if matches!(blk_type, "server_tool_use" | "mcp_tool_use") {
                            let input_json_opt = payload
                                .get("input")
                                .and_then(Value::as_object)
                                .filter(|m| !m.is_empty())
                                .and_then(|m| serde_json::to_string(m).ok());
                            let mut start_blk = payload.clone();
                            if let Some(obj) = start_blk.as_object_mut() {
                                obj.insert("input".to_owned(), json!({}));
                            }
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": start_blk,
                                }),
                            );
                            if let Some(partial_json) = input_json_opt {
                                write_named_sse(
                                    out,
                                    "content_block_delta",
                                    &json!({
                                        "type": "content_block_delta",
                                        "index": c_idx,
                                        "delta": {
                                            "type": "input_json_delta",
                                            "partial_json": partial_json,
                                        }
                                    }),
                                );
                            }
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        } else {
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": payload,
                                }),
                            );
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        }
                    }
                    _ => {
                        // Foreign vendor sealed blob (e.g. OpenAI `encrypted_content`): skip without
                        // advancing `next_client_index` so client indices stay strictly 0..N!
                    }
                }
            }
            FlatStreamEvent::TextDelta { index, text, .. } => {
                if text.is_empty() && !self.upstream_to_client.contains_key(&index) {
                    return Ok(());
                }
                let c_idx = self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Text);
                if !text.is_empty() {
                    #[derive(Serialize)]
                    struct TextDeltaInner<'a> {
                        #[serde(rename = "type")]
                        delta_type: &'static str,
                        text: &'a str,
                    }
                    #[derive(Serialize)]
                    struct TextDeltaFrame<'a> {
                        #[serde(rename = "type")]
                        event_type: &'static str,
                        index: u32,
                        delta: TextDeltaInner<'a>,
                    }
                    write_named_sse_typed(
                        out,
                        "content_block_delta",
                        &TextDeltaFrame {
                            event_type: "content_block_delta",
                            index: c_idx,
                            delta: TextDeltaInner {
                                delta_type: "text_delta",
                                text: &text,
                            },
                        },
                    );
                }
            }
            FlatStreamEvent::TextSignature { signature, .. } => {
                // Gemini attaches `thoughtSignature` to trailing text parts (including empty
                // final parts after thinking/text). Attach onto an open unsigned `thinking` block
                // if one is currently open; otherwise stash into `pending_gemini_thought_signature`
                // so pure-text turns end with `text` instead of a trailing empty `thinking` block
                // (#4159) while still flushing before any subsequent `tool_use`.
                self.attach_or_emit_gemini_thought_signature(out, &signature, false);
            }
            FlatStreamEvent::TextCitation { index, citation } => {
                if !is_anthropic_citation(&citation) {
                    return Ok(());
                }
                let c_idx = self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Text);
                write_named_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": c_idx,
                        "delta": {
                            "type": "citations_delta",
                            "citation": citation,
                        }
                    }),
                );
            }
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                signature,
                ..
            } => {
                if name.trim().is_empty() {
                    self.ignored_upstream_indices.insert(index);
                    return Ok(());
                }
                self.ensure_message_start(out);
                if let Some(ref sig) = signature {
                    self.attach_or_emit_gemini_thought_signature(out, sig, true);
                }
                if let Some(pending_sig) = self.pending_gemini_thought_signature.take() {
                    self.attach_or_emit_gemini_thought_signature(out, &pending_sig, true);
                }
                self.close_open_blocks(out, None, false);
                let c_idx = self.next_client_index;
                self.next_client_index += 1;
                let id = if call_id.trim().is_empty() {
                    synth_prefixed_id("toolu_", &name, u64::from(c_idx))
                } else {
                    call_id
                };
                // #22 Iron Law 2: `tool_use` `content_block_start` MUST carry `"input": {}`!
                write_named_sse(
                    out,
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": c_idx,
                        "content_block": {
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": {}
                        }
                    }),
                );
                self.has_tool_call = true;
                self.upstream_to_client.insert(
                    index,
                    OpenAnthropicBlock {
                        client_index: c_idx,
                        kind: AnthropicBlockKind::ToolUse,
                        open: true,
                        emitted_args: false,
                        emitted_signature: false,
                    },
                );
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                partial_json,
                ..
            } => {
                if self.ignored_upstream_indices.contains(&index) || partial_json.is_empty() {
                    return Ok(());
                }
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    if blk.open && blk.kind == AnthropicBlockKind::ToolUse {
                        blk.emitted_args = true;
                        let c_idx = blk.client_index;
                        #[derive(Serialize)]
                        struct InputJsonDeltaInner<'a> {
                            #[serde(rename = "type")]
                            delta_type: &'static str,
                            partial_json: &'a str,
                        }
                        #[derive(Serialize)]
                        struct InputJsonDeltaFrame<'a> {
                            #[serde(rename = "type")]
                            event_type: &'static str,
                            index: u32,
                            delta: InputJsonDeltaInner<'a>,
                        }
                        write_named_sse_typed(
                            out,
                            "content_block_delta",
                            &InputJsonDeltaFrame {
                                event_type: "content_block_delta",
                                index: c_idx,
                                delta: InputJsonDeltaInner {
                                    delta_type: "input_json_delta",
                                    partial_json: &partial_json,
                                },
                            },
                        );
                    }
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                if self.ignored_upstream_indices.contains(&index) {
                    return Ok(());
                }
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    if blk.open {
                        let c_idx = blk.client_index;
                        if !blk.emitted_args {
                            write_named_sse(
                                out,
                                "content_block_delta",
                                &json!({
                                    "type": "content_block_delta",
                                    "index": c_idx,
                                    "delta": {
                                        "type": "input_json_delta",
                                        "partial_json": "{}"
                                    }
                                }),
                            );
                            blk.emitted_args = true;
                        }
                        blk.open = false;
                        write_named_sse(
                            out,
                            "content_block_stop",
                            &json!({
                                "type": "content_block_stop",
                                "index": c_idx,
                            }),
                        );
                    }
                }
            }
            FlatStreamEvent::SearchResult { .. } | FlatStreamEvent::MediaOutput { .. } => {
                // Skip unsupported block kinds without advancing `next_client_index`.
            }
            FlatStreamEvent::Usage(u) => {
                self.usage.merge_from(&u);
            }
            FlatStreamEvent::KeepAlive => {
                self.keepalive(out);
            }
            FlatStreamEvent::Stop {
                reason,
                stop_sequence,
                safeguard_results,
            } => {
                self.ensure_message_start(out);
                self.close_open_blocks(out, None, true);
                if let Some(sig) = self.pending_gemini_thought_signature.take()
                    && self.has_tool_call
                {
                    self.attach_or_emit_gemini_thought_signature(out, &sig, true);
                }

                let effective_reason = if self.has_tool_call && reason == FlatStopReason::EndTurn {
                    FlatStopReason::ToolUse
                } else {
                    reason
                };
                let wire_reason = anthropic_wire_stop_reason(&effective_reason);

                let mut usage_delta = build_anthropic_usage_object(
                    &self.usage,
                    self.service_tier.as_deref(),
                    false,
                    false,
                );
                if let Some(ref iters) = self.usage_iterations {
                    if !iters.is_empty() {
                        usage_delta.insert("iterations".to_owned(), Value::Array(iters.clone()));
                    }
                }

                // Auto-mode approvals ride the final message_delta (#4423); None
                // keeps the exact prior on-wire shape.
                let delta_obj = match safeguard_results {
                    Some(ref sg) => json!({
                        "stop_reason": wire_reason,
                        "stop_sequence": stop_sequence,
                        "safeguard_results": sg,
                    }),
                    None => json!({
                        "stop_reason": wire_reason,
                        "stop_sequence": stop_sequence,
                    }),
                };
                write_named_sse(
                    out,
                    "message_delta",
                    &json!({
                        "type": "message_delta",
                        "delta": delta_obj,
                        "usage": Value::Object(usage_delta),
                    }),
                );
                write_named_sse(
                    out,
                    "message_stop",
                    &json!({
                        "type": "message_stop"
                    }),
                );
                self.stopped = true;
            }
            FlatStreamEvent::Error(err) => {
                let err_payload = build_anthropic_error_json(&err);
                write_named_sse(out, "error", &err_payload);
                self.errored = true;
            }
        }

        Ok(())
    }

    fn finish(&mut self, _out: &mut BytesMut) -> Result<(), WireError> {
        // #22 Iron Law 2 & 6:
        // - NEVER emit `data: [DONE]`.
        // - If the stream truncated (`!self.stopped && !self.errored`), NEVER fabricate `message_stop`
        //   so downstream `StreamDecoder` reliably detects truncation.
        Ok(())
    }

    fn keepalive(&mut self, out: &mut BytesMut) {
        if self.stopped || self.errored {
            return;
        }
        if !self.started_message && !self.message_id.is_empty() {
            self.ensure_message_start(out);
        }
        if self.use_noop_delta_keepalive {
            if let Some(block) = self
                .upstream_to_client
                .values()
                .filter(|block| block.open)
                .max_by_key(|block| block.client_index)
            {
                let delta_type = match block.kind {
                    AnthropicBlockKind::Thinking => "thinking_delta",
                    AnthropicBlockKind::Text => "text_delta",
                    AnthropicBlockKind::ToolUse => "input_json_delta",
                };
                if let Some(frame) = crate::keepalive::build_claude_code_noop_delta_keepalive(
                    block.client_index as usize,
                    delta_type,
                ) {
                    out.extend_from_slice(&frame);
                    return;
                }
            }
        }
        out.extend_from_slice(&crate::keepalive::build_ping_keepalive());
    }
}

#[inline]
fn write_named_sse_typed<T: Serialize>(out: &mut BytesMut, event_name: &str, payload: &T) {
    use bytes::BufMut as _;
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event_name.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    let start = out.len();
    if serde_json::to_writer(out.writer(), payload).is_err() {
        out.truncate(start);
        out.extend_from_slice(b"{}");
    }
    out.extend_from_slice(b"\n\n");
}

fn write_named_sse(out: &mut BytesMut, event_name: &str, payload: &Value) {
    write_named_sse_typed(out, event_name, payload);
}

fn anthropic_wire_stop_reason(reason: &FlatStopReason) -> &str {
    match reason {
        FlatStopReason::EndTurn => "end_turn",
        FlatStopReason::ToolUse => "tool_use",
        FlatStopReason::MaxTokens => "max_tokens",
        FlatStopReason::StopSequence => "stop_sequence",
        FlatStopReason::PauseTurn => "pause_turn",
        FlatStopReason::ContentFilter | FlatStopReason::Refusal => "refusal",
        FlatStopReason::Other(s) => {
            if s.is_empty() {
                "end_turn"
            } else {
                s.as_str()
            }
        }
    }
}

fn build_anthropic_error_json(err: &CanonicalStreamError) -> Value {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    let code_lower = err.code.to_ascii_lowercase();
    let err_type = if is_ctx
        || err.status == 400
        || code_lower == "invalid_request"
        || code_lower == "invalid_request_error"
    {
        "invalid_request_error"
    } else if err.status == 401
        || code_lower == "authentication"
        || code_lower == "authentication_error"
    {
        "authentication_error"
    } else if err.status == 403 || code_lower == "permission" || code_lower == "permission_error" {
        "permission_error"
    } else if err.status == 404 || code_lower == "not_found" || code_lower == "not_found_error" {
        "not_found_error"
    } else if err.status == 429 || code_lower == "rate_limit" || code_lower == "rate_limit_error" {
        "rate_limit_error"
    } else if err.status == 529 || code_lower == "overloaded" || code_lower == "overloaded_error" {
        "overloaded_error"
    } else if err.status == 408
        || err.status == 504
        || code_lower == "timeout"
        || code_lower == "timeout_error"
    {
        "timeout_error"
    } else {
        "api_error"
    };

    let msg = if is_ctx
        && !err
            .message
            .to_ascii_lowercase()
            .contains("prompt is too long")
    {
        format!("prompt is too long: {}", err.message)
    } else {
        err.message.clone()
    };

    json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": msg,
        }
    })
}

// ============================================================================
// Anthropic Non-Streaming Response Renderer
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicResponseRenderer;

impl AnthropicResponseRenderer {
    pub fn render_with_service_tier(
        &self,
        response: &CollectedFlatResponse,
        service_tier: Option<&str>,
    ) -> Result<RenderedClientResponse, WireError> {
        let id = if response.message_id.is_empty() {
            synth_prefixed_id("msg_", &response.model, response.blocks.len() as u64)
        } else if response.message_id.starts_with("msg_") {
            response.message_id.clone()
        } else {
            format!("msg_{}", response.message_id)
        };

        let mut content: Vec<Value> = Vec::with_capacity(response.blocks.len());
        let mut has_tool_use = false;
        let mut has_thinking_content = false;
        let mut has_text_output = false;
        let mut emitted_thinking_sig = false;
        let mut fallback_gemini_sig: Option<&str> = None;

        for (idx, block) in response.blocks.iter().enumerate() {
            match block {
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(sealed_blob) = sealed {
                        match sealed_blob {
                            SealedBlob::AnthropicRedactedThinking {
                                data,
                                origin_account_id,
                            } => {
                                if let Some(acct) = origin_account_id {
                                    record_anthropic_signature_owner(data, acct);
                                }
                                content.push(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                                continue;
                            }
                            SealedBlob::Opaque {
                                proto: VendorProto::Anthropic,
                                payload,
                            } => {
                                content.push(payload.clone());
                                continue;
                            }
                            _ => {
                                // Foreign vendor sealed blob (e.g. OpenAI Responses encrypted_content):
                                // fall through so any visible thinking summary text is still rendered.
                            }
                        }
                    }
                    let thought_str = text.as_deref().unwrap_or("");
                    if let Some(sig) = signature {
                        if let Some(ref acct) = sig.origin_account_id {
                            record_anthropic_signature_owner(&sig.raw_signature, acct);
                        }
                    }
                    let lookahead_sig = if signature
                        .as_ref()
                        .is_some_and(|s| !s.raw_signature.is_empty())
                    {
                        None
                    } else {
                        response.blocks[idx + 1..]
                            .iter()
                            .take_while(|b| {
                                !matches!(b, FlatBlock::Thinking { text: Some(t), .. } if !t.is_empty())
                                    && !matches!(b, FlatBlock::Thinking { sealed: Some(_), .. })
                            })
                            .find_map(|b| match b {
                                FlatBlock::ToolCall {
                                    signature: Some(s), ..
                                }
                                | FlatBlock::Text {
                                    signature: Some(s), ..
                                } if is_real_gemini_thought_signature(s) => {
                                    Some(s.raw_signature.as_str())
                                }
                                FlatBlock::Thinking {
                                    text,
                                    signature: Some(s),
                                    sealed: None,
                                } if text.as_deref().unwrap_or("").is_empty()
                                    && is_real_gemini_thought_signature(s) =>
                                {
                                    Some(s.raw_signature.as_str())
                                }
                                _ => None,
                            })
                    };
                    let sig_str = signature
                        .as_ref()
                        .map(|s| s.raw_signature.as_str())
                        .filter(|s| !s.is_empty())
                        .or(lookahead_sig)
                        .unwrap_or("");
                    if thought_str.is_empty() && sig_str.is_empty() {
                        continue;
                    }
                    // Never append an empty `thinking("", sig)` block after `text` / `tool_use` /
                    // existing content (#4159): fold any real Gemini thoughtSignature into
                    // `fallback_gemini_sig` so only turns with real thinking or `tool_use`
                    // prepend it at index 0, while leading empty `thinking` before `text`
                    // (e.g. Google AI Plan) stays intact.
                    if thought_str.is_empty()
                        && (has_text_output
                            || has_tool_use
                            || emitted_thinking_sig
                            || !content.is_empty())
                    {
                        if let Some(sig) = signature
                            .as_ref()
                            .filter(|s| is_real_gemini_thought_signature(s))
                        {
                            fallback_gemini_sig.get_or_insert(sig.raw_signature.as_str());
                        } else if let Some(sig) = lookahead_sig {
                            fallback_gemini_sig.get_or_insert(sig);
                        }
                        continue;
                    }
                    if !thought_str.is_empty() {
                        has_thinking_content = true;
                    }
                    if !sig_str.is_empty() {
                        emitted_thinking_sig = true;
                    }
                    content.push(json!({
                        "type": "thinking",
                        "thinking": thought_str,
                        "signature": sig_str,
                    }));
                }
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    if let Some(sig) = signature.as_ref() {
                        if is_real_gemini_thought_signature(sig) {
                            fallback_gemini_sig.get_or_insert(sig.raw_signature.as_str());
                        }
                    }
                    if !text.is_empty() {
                        has_text_output = true;
                        let mut text_obj = json!({
                            "type": "text",
                            "text": text,
                        });
                        if let Some(citations) = response.text_citations.get(&idx) {
                            let filtered: Vec<Value> = citations
                                .iter()
                                .filter(|c| is_anthropic_citation(c))
                                .cloned()
                                .collect();
                            if !filtered.is_empty() {
                                text_obj["citations"] = Value::Array(filtered);
                            }
                        }
                        content.push(text_obj);
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    if name.trim().is_empty() {
                        continue;
                    }
                    if let Some(sig) = signature.as_ref() {
                        if is_real_gemini_thought_signature(sig) {
                            fallback_gemini_sig.get_or_insert(sig.raw_signature.as_str());
                        }
                    }
                    has_tool_use = true;
                    let tool_id = if call_id.trim().is_empty() {
                        synth_prefixed_id("toolu_", name, idx as u64)
                    } else {
                        call_id.clone()
                    };
                    let input_val: Value = serde_json::from_str(args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| {
                            if args_json.trim().is_empty() || args_json.trim() == "{}" {
                                json!({})
                            } else {
                                json!({ "input": args_json })
                            }
                        });
                    content.push(json!({
                        "type": "tool_use",
                        "id": tool_id,
                        "name": name,
                        "input": input_val,
                    }));
                }
                FlatBlock::Media(media) => {
                    let btype = match media.kind {
                        MediaKind::Image => "image",
                        _ => "document",
                    };
                    let src = match &media.source {
                        MediaSource::Base64 { data } => json!({
                            "type": "base64",
                            "media_type": media.media_type.as_str(),
                            "data": data,
                        }),
                        MediaSource::Text { data } => json!({
                            "type": "text",
                            "media_type": if media.media_type.is_empty() {
                                "text/plain"
                            } else {
                                media.media_type.as_str()
                            },
                            "data": data,
                        }),
                        MediaSource::Url { url } => json!({
                            "type": "url",
                            "url": url,
                        }),
                        MediaSource::FileId { file_id } => json!({
                            "type": "file",
                            "file_id": file_id,
                        }),
                    };
                    let mut doc_obj = Map::new();
                    doc_obj.insert("type".to_owned(), Value::String(btype.to_owned()));
                    doc_obj.insert("source".to_owned(), src);
                    if media.kind == MediaKind::Document {
                        if let Some(title) = media.filename.as_deref().filter(|s| !s.is_empty()) {
                            doc_obj.insert("title".to_owned(), Value::String(title.to_owned()));
                        }
                        if let Some(context) = media.context.as_deref().filter(|s| !s.is_empty()) {
                            doc_obj.insert("context".to_owned(), Value::String(context.to_owned()));
                        }
                        if let Some(citations) = media.citations.as_ref().filter(|v| !v.is_null()) {
                            doc_obj.insert("citations".to_owned(), citations.clone());
                        }
                    }
                    content.push(Value::Object(doc_obj));
                }
                FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {}
            }
        }

        // Mirror `AnthropicStreamEncoder` (#4159): only synthesize the empty signed `thinking`
        // block when this turn carries real thinking or `tool_use` (multi-turn tool continuation
        // needs the Gemini `thoughtSignature`); zero-thought pure-text turns end with `text` only.
        if !emitted_thinking_sig && (has_tool_use || has_thinking_content) {
            if let Some(sig) = fallback_gemini_sig {
                content.insert(
                    0,
                    json!({
                        "type": "thinking",
                        "thinking": "",
                        "signature": sig,
                    }),
                );
            }
        }

        let effective_stop = if has_tool_use && response.stop_reason == FlatStopReason::EndTurn {
            FlatStopReason::ToolUse
        } else {
            response.stop_reason.clone()
        };
        let stop_reason_str = anthropic_wire_stop_reason(&effective_stop);

        let mut usage_obj =
            build_anthropic_usage_object(&response.usage, service_tier, true, false);
        if let Some(ref iters) = response.usage_iterations {
            if !iters.is_empty() {
                usage_obj.insert("iterations".to_owned(), Value::Array(iters.clone()));
            }
        }

        let mut body_json = json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": response.model,
            "content": content,
            "stop_reason": stop_reason_str,
            "stop_sequence": response.stop_sequence,
            "usage": Value::Object(usage_obj),
        });
        // Auto-mode approvals ride the non-stream response top-level (#4423);
        // None keeps the exact prior on-wire shape.
        if let Some(ref sg) = response.safeguard_results {
            body_json["safeguard_results"] = sg.clone();
        }

        let body = Bytes::from(serde_json::to_vec(&body_json)?);
        Ok(RenderedClientResponse::json(StatusCode::OK, body))
    }
}

impl ClientResponseRenderer for AnthropicResponseRenderer {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn render(
        &self,
        response: &CollectedFlatResponse,
    ) -> Result<RenderedClientResponse, WireError> {
        self.render_with_service_tier(response, None)
    }
}

// ============================================================================
// Native Anthropic Non-Streaming Passthrough / Direct SSE Assembler (Zero-Loss)
// ============================================================================

/// Outcome of preserving or assembling an official Anthropic non-streaming Message JSON
/// without lossy round-tripping through `FlatResultCollector` / `AnthropicResponseRenderer`.
#[derive(Clone, Debug)]
pub struct NativeAnthropicMessageResult {
    pub body_bytes: Bytes,
    pub usage: FlatUsage,
    pub service_tier: Option<CompactString>,
    pub stop_reason: FlatStopReason,
    pub stop_details_category: Option<CompactString>,
    pub web_search_requests: u32,
    pub usage_iterations: Option<Vec<Value>>,
    pub message_id: Option<String>,
}

fn classify_anthropic_stream_error_code(raw_code: &str) -> (u16, bool) {
    match raw_code {
        "rate_limit_error" => (429, true),
        "overloaded_error" => (529, true),
        "api_error" => (502, true),
        "timeout_error" => (504, true),
        "authentication_error" => (401, false),
        "permission_error" => (403, false),
        "not_found_error" => (404, false),
        "request_too_large" => (413, false),
        "invalid_request_error" => (400, false),
        _ => (502, false),
    }
}

fn map_wire_stop_reason(raw: &str) -> FlatStopReason {
    match raw.trim() {
        "end_turn" | "" => FlatStopReason::EndTurn,
        "tool_use" => FlatStopReason::ToolUse,
        "max_tokens" => FlatStopReason::MaxTokens,
        "stop_sequence" => FlatStopReason::StopSequence,
        "pause_turn" => FlatStopReason::PauseTurn,
        "refusal" => FlatStopReason::Refusal,
        other => FlatStopReason::Other(CompactString::from(other)),
    }
}

fn extract_flat_usage_from_anthropic_value(u: &Map<String, Value>) -> FlatUsage {
    let cc = u.get("cache_creation").and_then(Value::as_object);
    FlatUsage {
        input_tokens: u.get("input_tokens").and_then(Value::as_u64),
        output_tokens: u.get("output_tokens").and_then(Value::as_u64),
        cache_read_input_tokens: u.get("cache_read_input_tokens").and_then(Value::as_u64),
        cache_creation_input_tokens: u.get("cache_creation_input_tokens").and_then(Value::as_u64),
        cache_creation_5m_tokens: cc
            .and_then(|c| c.get("ephemeral_5m_input_tokens"))
            .and_then(Value::as_u64),
        cache_creation_1h_tokens: cc
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))
            .and_then(Value::as_u64),
        reasoning_tokens: u.get("thinking_output_tokens").and_then(Value::as_u64),
        web_search_requests: u
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64),
        ..Default::default()
    }
}

fn merge_anthropic_usage_json(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (k, v) in src {
        match k.as_str() {
            "input_tokens" | "cache_read_input_tokens" | "cache_creation_input_tokens" => {
                let incoming = v.as_u64().unwrap_or(0);
                let existing = dst.get(k).and_then(Value::as_u64).unwrap_or(0);
                if incoming > 0 || existing == 0 || !dst.contains_key(k) {
                    dst.insert(k.clone(), v.clone());
                }
            }
            "cache_creation" => {
                if let Some(src_cc) = v.as_object() {
                    let entry = dst
                        .entry(k.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(dst_cc) = entry.as_object_mut() {
                        for (ck, cv) in src_cc {
                            let incoming = cv.as_u64().unwrap_or(0);
                            let existing = dst_cc.get(ck).and_then(Value::as_u64).unwrap_or(0);
                            if incoming > 0 || existing == 0 || !dst_cc.contains_key(ck) {
                                dst_cc.insert(ck.clone(), cv.clone());
                            }
                        }
                    } else {
                        *entry = v.clone();
                    }
                } else {
                    dst.insert(k.clone(), v.clone());
                }
            }
            _ => {
                if !v.is_null() || !dst.contains_key(k) {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

fn record_message_signature_owners(msg: &Value, origin_account_id: Option<&str>) {
    let Some(acct) = origin_account_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
        return;
    };
    for blk in blocks {
        let Some(bobj) = blk.as_object() else {
            continue;
        };
        match bobj.get("type").and_then(Value::as_str).unwrap_or("") {
            "thinking" | "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                if let Some(sig) = bobj
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    record_anthropic_signature_owner(sig, acct);
                }
            }
            "redacted_thinking" => {
                if let Some(data) = bobj
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    record_anthropic_signature_owner(data, acct);
                }
            }
            "advisor_tool_result" | "advisor_redacted_result" => {
                record_advisor_block_owner(blk, acct);
            }
            _ => {}
        }
    }
}

fn build_native_message_result(
    mut message: Value,
    raw_bytes_if_unchanged: Option<&[u8]>,
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    if message.get("type").and_then(Value::as_str) == Some("error") {
        let err_obj = message
            .get("error")
            .and_then(Value::as_object)
            .or_else(|| message.as_object());
        let raw_code = err_obj
            .and_then(|e| e.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("api_error");
        let msg_text = err_obj
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("upstream Anthropic error")
            .to_owned();
        let (status, retryable) = classify_anthropic_stream_error_code(raw_code);
        return Err(CanonicalStreamError {
            is_context_length_exceeded: is_context_length_exceeded_message(&msg_text),
            code: CompactString::from(raw_code),
            message: msg_text,
            status,
            retryable,
        });
    }

    let mut modified = false;
    if message
        .as_object_mut()
        .and_then(|o| o.remove("_kin_provider_result"))
        .is_some()
    {
        modified = true;
    }
    if let Some(rev) = tool_name_restore.filter(|m| !m.is_empty()) {
        modified |= crate::body_prep::restore_tool_names_in_response(&mut message, rev);
    }
    if tool_id_seed.is_some() || tool_id_restore.is_some_and(|m| !m.is_empty()) {
        modified |=
            crate::tool_id::restore_tool_ids_in_event(&mut message, tool_id_seed, tool_id_restore);
    }

    record_message_signature_owners(&message, origin_account_id);

    let usage_obj = message.get("usage").and_then(Value::as_object);
    let usage = usage_obj
        .map(extract_flat_usage_from_anthropic_value)
        .unwrap_or_default();
    let service_tier = usage_obj
        .and_then(|u| u.get("service_tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let web_search_requests = usage_obj
        .and_then(|u| u.get("server_tool_use"))
        .and_then(|s| s.get("web_search_requests"))
        .and_then(Value::as_u64)
        .map(|v| v.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let usage_iterations = usage_obj
        .and_then(|u| u.get("iterations"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .cloned();
    let stop_reason = message
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(map_wire_stop_reason)
        .unwrap_or(FlatStopReason::EndTurn);
    let stop_details_category = message
        .get("stop_details")
        .and_then(|sd| sd.get("category"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);

    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let body_bytes = match (raw_bytes_if_unchanged, modified) {
        (Some(raw), false) => Bytes::copy_from_slice(raw),
        _ => Bytes::from(
            serde_json::to_vec(&message).map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_encode_error"),
                message: e.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            })?,
        ),
    };

    Ok(NativeAnthropicMessageResult {
        body_bytes,
        usage,
        service_tier,
        stop_reason,
        stop_details_category,
        web_search_requests,
        usage_iterations,
        message_id,
    })
}

/// Preserves an official Anthropic non-streaming JSON body verbatim (re-serializing ONLY if
/// tool-name or tool-ID restoration mutates a field), while extracting billing/usage facts and
/// recording thinking signature owners.
pub fn finalize_native_anthropic_json(
    raw_bytes: &[u8],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    let message: Value = serde_json::from_slice(raw_bytes).map_err(|e| CanonicalStreamError {
        code: CompactString::const_new("upstream_decode_error"),
        message: format!("invalid upstream Anthropic JSON: {e}"),
        status: 502,
        retryable: true,
        is_context_length_exceeded: false,
    })?;
    if !message.is_object() {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: "upstream Anthropic JSON must be an object".to_owned(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        });
    }
    build_native_message_result(
        message,
        Some(raw_bytes),
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
    )
}

/// Assembles a native Anthropic non-streaming `Message` JSON directly from upstream Anthropic SSE
/// frames while preserving ALL official fields (`container`, `stop_details`, `context_management`,
/// `usage.inference_geo`, `usage.service_tier`, `usage.cache_creation`, `0` cache counts,
/// `thinking.signature`, `text.citations` + `citations_delta`, `tool_use.caller`, `compaction`,
/// `server_tool_use`, `advisor_*`).
pub fn assemble_native_anthropic_message_from_sse(
    frames: &[(Option<String>, String)],
    origin_account_id: Option<&str>,
    tool_id_seed: Option<&str>,
    tool_id_restore: Option<&std::collections::BTreeMap<String, String>>,
    tool_name_restore: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<NativeAnthropicMessageResult, CanonicalStreamError> {
    let mut message: Option<Map<String, Value>> = None;
    let mut blocks: std::collections::BTreeMap<usize, Value> = std::collections::BTreeMap::new();
    let mut tool_json_bufs: HashMap<usize, String> = HashMap::new();
    let mut open_blocks: HashSet<usize> = HashSet::new();
    let mut saw_message_stop = false;
    let mut provider_usage: Option<Map<String, Value>> = None;

    for (ev_name, data) in frames {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Some(name) = ev_name.as_deref().map(str::trim) {
            if matches!(name, "ping" | "kin_outbound_headers" | "response_headers") {
                continue;
            }
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: format!("malformed Anthropic SSE JSON: {e}"),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        })?;
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        let ev_type = ev_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match ev_type {
            "ping" | "kin_outbound_headers" | "response_headers" => {}
            "kin_provider_result" => {
                if let Some(u) = obj.get("usage").and_then(Value::as_object) {
                    provider_usage = Some(u.clone());
                }
            }
            "error" => {
                let err_obj = obj.get("error").and_then(Value::as_object).unwrap_or(obj);
                let raw_code = err_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let msg_text = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream Anthropic stream error")
                    .to_owned();
                let (status, retryable) = classify_anthropic_stream_error_code(raw_code);
                return Err(CanonicalStreamError {
                    is_context_length_exceeded: is_context_length_exceeded_message(&msg_text),
                    code: CompactString::from(raw_code),
                    message: msg_text,
                    status,
                    retryable,
                });
            }
            "message_start" => {
                if let Some(msg_obj) = obj.get("message").and_then(Value::as_object) {
                    let mut m = msg_obj.clone();
                    if let Some(init_content) = m.get("content").and_then(Value::as_array) {
                        for (idx, blk) in init_content.iter().enumerate() {
                            blocks.insert(idx, blk.clone());
                        }
                    }
                    m.insert("content".to_owned(), Value::Array(Vec::new()));
                    message = Some(m);
                }
            }
            "content_block_start" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(blocks.len());
                if let Some(cb) = obj.get("content_block").cloned() {
                    blocks.insert(idx, cb);
                    open_blocks.insert(idx);
                }
            }
            "content_block_delta" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(0);
                let Some(delta) = obj.get("delta").and_then(Value::as_object) else {
                    continue;
                };
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(blk) = blocks.get_mut(&idx).and_then(Value::as_object_mut) {
                    match delta_type {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                let cur = blk
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert("text".to_owned(), Value::String(format!("{cur}{t}")));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                let cur = blk
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "thinking".to_owned(),
                                    Value::String(format!("{cur}{t}")),
                                );
                            }
                        }
                        "signature_delta" => {
                            if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                                let cur = blk
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "signature".to_owned(),
                                    Value::String(format!("{cur}{s}")),
                                );
                            }
                        }
                        "input_json_delta" => {
                            let part = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            tool_json_bufs.entry(idx).or_default().push_str(part);
                        }
                        "citations_delta" => {
                            if let Some(citation) = delta.get("citation").filter(|v| !v.is_null()) {
                                let entry = blk
                                    .entry("citations".to_owned())
                                    .or_insert_with(|| Value::Array(Vec::new()));
                                if let Some(arr) = entry.as_array_mut() {
                                    arr.push(citation.clone());
                                }
                            }
                        }
                        "compaction_delta" => {
                            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                                let cur = blk
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "content".to_owned(),
                                    Value::String(format!("{cur}{c}")),
                                );
                            }
                            if let Some(enc) = delta
                                .get("encrypted_content")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let cur = blk
                                    .get("encrypted_content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "encrypted_content".to_owned(),
                                    Value::String(format!("{cur}{enc}")),
                                );
                            }
                        }
                        "refusal_delta" => {
                            if let Some(r) = delta
                                .get("refusal")
                                .or_else(|| delta.get("text"))
                                .and_then(Value::as_str)
                            {
                                let cur = blk
                                    .get("refusal")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                blk.insert(
                                    "refusal".to_owned(),
                                    Value::String(format!("{cur}{r}")),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = obj
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(0);
                open_blocks.remove(&idx);
                if let Some(raw_json) = tool_json_bufs.remove(&idx) {
                    if let Some(blk) = blocks.get_mut(&idx).and_then(Value::as_object_mut) {
                        if raw_json.is_empty() {
                            if !blk.get("input").is_some_and(Value::is_object) {
                                blk.insert("input".to_owned(), json!({}));
                            }
                        } else if let Ok(parsed_in) = serde_json::from_str::<Value>(&raw_json) {
                            blk.insert("input".to_owned(), parsed_in);
                        }
                    }
                }
            }
            "message_delta" => {
                let msg_map = message.get_or_insert_with(|| {
                    let mut m = Map::new();
                    m.insert("type".to_owned(), Value::String("message".to_owned()));
                    m.insert("role".to_owned(), Value::String("assistant".to_owned()));
                    m.insert("content".to_owned(), Value::Array(Vec::new()));
                    m
                });
                if let Some(delta_obj) = obj.get("delta").and_then(Value::as_object) {
                    for (k, v) in delta_obj {
                        msg_map.insert(k.clone(), v.clone());
                    }
                }
                if let Some(cm) = obj.get("context_management") {
                    msg_map.insert("context_management".to_owned(), cm.clone());
                }
                if let Some(delta_usage) = obj.get("usage").and_then(Value::as_object) {
                    let entry = msg_map
                        .entry("usage".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(dst_u) = entry.as_object_mut() {
                        merge_anthropic_usage_json(dst_u, delta_usage);
                    } else {
                        *entry = Value::Object(delta_usage.clone());
                    }
                }
            }
            "message_stop" => {
                saw_message_stop = true;
            }
            _ => {}
        }
    }

    if !saw_message_stop {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_truncated"),
            message: "truncated Anthropic SSE stream: missing terminal message_stop".to_owned(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }
    if !open_blocks.is_empty() {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("upstream_truncated"),
            message: "truncated Anthropic SSE stream: unclosed content_block at EOF".to_owned(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    let mut msg_map = message.ok_or_else(|| CanonicalStreamError {
        code: CompactString::const_new("upstream_truncated"),
        message: "truncated Anthropic SSE stream: missing message_start".to_owned(),
        status: 502,
        retryable: false,
        is_context_length_exceeded: false,
    })?;
    if let Some(pu) = provider_usage {
        let entry = msg_map
            .entry("usage".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(dst_u) = entry.as_object_mut() {
            merge_anthropic_usage_json(dst_u, &pu);
        }
    }
    let content_vec: Vec<Value> = blocks.into_values().collect();
    msg_map.insert("content".to_owned(), Value::Array(content_vec));

    build_native_message_result(
        Value::Object(msg_map),
        None,
        origin_account_id,
        tool_id_seed,
        tool_id_restore,
        tool_name_restore,
    )
}

const WARMUP_TITLE_PROMPT: &str = "Please write a 5-10 word title for the following conversation:";
// The CLI text starts with "Analyze"; the matcher omits the first letter (1:1 with warmup-intercept.mjs).
const WARMUP_TOPIC_SYSTEM: &str = "nalyze if this message indicates a new conversation topic. If it does, extract a 2-3 word title";
const WARMUP_SUGGESTION_PREFIX: &str = "[SUGGESTION MODE:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupInterceptKind {
    HaikuPing,
    Suggestion,
    Warmup,
}

impl WarmupInterceptKind {
    pub fn mock_output_tokens(self) -> u64 {
        match self {
            Self::HaikuPing | Self::Suggestion => 1,
            Self::Warmup => 2,
        }
    }

    pub fn mock_stop_reason(self) -> &'static str {
        match self {
            Self::HaikuPing => "max_tokens",
            Self::Suggestion | Self::Warmup => "end_turn",
        }
    }
}

pub fn generate_warmup_message_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const CHARSET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut seed = [0u8; 24];
    seed[..8].copy_from_slice(&nanos.to_le_bytes());
    seed[8..16].copy_from_slice(&seq.to_le_bytes());
    seed[16..24].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
    let digest = crate::crypto_util::sha256(&seed);

    let mut out = String::with_capacity(28);
    out.push_str("msg_01");
    for idx in 0..22 {
        out.push(CHARSET[(digest[idx % digest.len()] as usize) % CHARSET.len()] as char);
    }
    out
}

fn json_value_is_truthy_nonempty(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(_) => true,
    }
}

fn json_max_tokens_equals_one(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_u64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            !trimmed.is_empty() && trimmed.parse::<f64>().ok() == Some(1.0)
        }
        Some(Value::Bool(true)) => true,
        _ => false,
    }
}

struct TypedWarmupBlock<'a> {
    block_type: &'a str,
    text: &'a str,
}

struct TypedWarmupMessage<'a> {
    role: &'a str,
    content: Vec<TypedWarmupBlock<'a>>,
}

struct TypedWarmupRequest<'a> {
    messages: Vec<TypedWarmupMessage<'a>>,
    system: Vec<&'a str>,
}

fn typed_parse_warmup_request(
    body: &serde_json::Map<String, Value>,
) -> Option<TypedWarmupRequest<'_>> {
    fn opt_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(""),
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => None,
        }
    }

    let messages_val = body.get("messages");
    let raw_messages: &[Value] = match messages_val {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return None,
    };

    let mut messages = Vec::with_capacity(raw_messages.len());
    for msg in raw_messages {
        match msg {
            Value::Null => messages.push(TypedWarmupMessage {
                role: "",
                content: Vec::new(),
            }),
            Value::Object(obj) => {
                let role = opt_str(obj, "role")?;
                let raw_content: &[Value] = match obj.get("content") {
                    None | Some(Value::Null) => &[],
                    Some(Value::Array(arr)) => arr.as_slice(),
                    Some(_) => return None,
                };
                let mut content = Vec::with_capacity(raw_content.len());
                for item in raw_content {
                    match item {
                        Value::Null => content.push(TypedWarmupBlock {
                            block_type: "",
                            text: "",
                        }),
                        Value::Object(item_obj) => {
                            let block_type = opt_str(item_obj, "type")?;
                            let text = opt_str(item_obj, "text")?;
                            content.push(TypedWarmupBlock { block_type, text });
                        }
                        _ => return None,
                    }
                }
                messages.push(TypedWarmupMessage { role, content });
            }
            _ => return None,
        }
    }

    let raw_system: &[Value] = match body.get("system") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return None,
    };
    let mut system = Vec::with_capacity(raw_system.len());
    for item in raw_system {
        match item {
            Value::Null => system.push(""),
            Value::Object(obj) => {
                system.push(opt_str(obj, "text")?);
            }
            _ => return None,
        }
    }

    Some(TypedWarmupRequest { messages, system })
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::detectWarmupIntercept`.
pub fn detect_warmup_intercept(
    body: &Value,
    verified_official: bool,
) -> Option<WarmupInterceptKind> {
    let obj = body.as_object()?;
    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    if verified_official
        && json_max_tokens_equals_one(obj.get("max_tokens"))
        && model.to_ascii_lowercase().contains("haiku")
    {
        return Some(WarmupInterceptKind::HaikuPing);
    }

    if obj.get("tools").is_some_and(json_value_is_truthy_nonempty) {
        return None;
    }

    let raw = serde_json::to_string(body).ok()?;
    let has_suggestion_mode = raw.contains(WARMUP_SUGGESTION_PREFIX);
    let has_warmup_keyword = raw.contains("title") || raw.contains("Warmup");
    if !has_suggestion_mode && !has_warmup_keyword {
        return None;
    }

    let req = typed_parse_warmup_request(obj)?;
    if has_suggestion_mode {
        if let Some(last) = req.messages.last() {
            if last.role == "user" {
                if let Some(first) = last.content.first() {
                    if first.block_type == "text"
                        && first.text.starts_with(WARMUP_SUGGESTION_PREFIX)
                    {
                        return Some(WarmupInterceptKind::Suggestion);
                    }
                }
            }
        }
    }

    if has_warmup_keyword {
        for msg in &req.messages {
            for block in &msg.content {
                if block.block_type != "text" {
                    continue;
                }
                if block.text.contains(WARMUP_TITLE_PROMPT) || block.text == "Warmup" {
                    return Some(WarmupInterceptKind::Warmup);
                }
            }
        }
        for sys_text in &req.system {
            if sys_text.contains(WARMUP_TOPIC_SYSTEM) {
                return Some(WarmupInterceptKind::Warmup);
            }
        }
    }

    None
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::warmupMockMessage`.
pub fn warmup_mock_message(kind: WarmupInterceptKind, model: &str) -> Value {
    let (text, output_tokens, stop_reason) = match kind {
        WarmupInterceptKind::Suggestion => ("", 1_u64, "end_turn"),
        WarmupInterceptKind::HaikuPing => ("#", 1_u64, "max_tokens"),
        WarmupInterceptKind::Warmup => ("New Conversation", 2_u64, "end_turn"),
    };
    json!({
        "model": model,
        "id": generate_warmup_message_id(),
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "stop_details": null,
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 0,
                "ephemeral_1h_input_tokens": 0
            },
            "output_tokens": output_tokens
        }
    })
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::formatWarmupSse`.
pub fn format_warmup_sse(kind: WarmupInterceptKind, model: &str) -> String {
    let suggestion = matches!(kind, WarmupInterceptKind::Suggestion);
    let output_tokens = if suggestion { 1_u64 } else { 2_u64 };
    let deltas: &[&str] = if suggestion {
        &[""]
    } else {
        &["New", " Conversation"]
    };

    let mut events: Vec<(&'static str, Value)> = Vec::with_capacity(deltas.len() + 5);
    events.push((
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "model": model,
                "id": generate_warmup_message_id(),
                "type": "message",
                "role": "assistant",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "stop_details": null,
                "usage": {
                    "input_tokens": 10,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 0
                }
            }
        }),
    ));
    events.push((
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        }),
    ));
    for delta_text in deltas {
        events.push((
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": delta_text }
            }),
        ));
    }
    events.push((
        "content_block_stop",
        json!({ "index": 0, "type": "content_block_stop" }),
    ));
    events.push((
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null, "stop_details": null },
            "usage": { "output_tokens": output_tokens }
        }),
    ));
    events.push(("message_stop", json!({ "type": "message_stop" })));

    let mut out = String::new();
    for (event, data) in events {
        out.push_str("event: ");
        out.push_str(event);
        out.push_str("\ndata: ");
        out.push_str(&data.to_string());
        out.push_str("\n\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::FlatResultCollector;
    use http::HeaderValue;

    #[test]
    fn advisor_encrypted_content_extraction_owner_lineage_and_native_json_recording() {
        // Standard `advisor_tool_result.content` shape and legacy top-level shapes.
        let std_blk = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_x",
            "content": {"type": "advisor_redacted_result", "encrypted_content": "enc_adv_std_0001"}});
        assert_eq!(
            advisor_redacted_encrypted_content(&std_blk),
            Some("enc_adv_std_0001")
        );
        let legacy =
            json!({"type": "advisor_redacted_result", "encrypted_content": "enc_adv_top_0001"});
        assert_eq!(
            advisor_redacted_encrypted_content(&legacy),
            Some("enc_adv_top_0001")
        );
        let legacy_str = json!({"type": "advisor_redacted_result", "content": "enc_adv_str_0001"});
        assert_eq!(
            advisor_redacted_encrypted_content(&legacy_str),
            Some("enc_adv_str_0001")
        );
        let plain = json!({"type": "advisor_tool_result", "tool_use_id": "srvtoolu_x",
            "content": {"type": "advisor_result", "text": "ok"}});
        assert_eq!(advisor_redacted_encrypted_content(&plain), None);

        // Lineage: unknown is allowed unless switched/purified; known must match; invalid never.
        let enc = "enc_adv_lineage_owner_a_0001";
        assert!(advisor_encrypted_content_allowed_on_account(
            enc, "acct-a", false
        ));
        assert!(!advisor_encrypted_content_allowed_on_account(
            enc, "acct-a", true
        ));
        record_advisor_encrypted_content_owner(enc, "acct-a");
        assert!(advisor_encrypted_content_allowed_on_account(
            enc, "acct-a", true
        ));
        assert!(!advisor_encrypted_content_allowed_on_account(
            enc, "acct-b", false
        ));
        mark_advisor_encrypted_content_invalid(enc);
        assert!(!advisor_encrypted_content_allowed_on_account(
            enc, "acct-a", false
        ));

        // Non-streaming native JSON passthrough records the issuing account.
        let native = json!({
            "id": "msg_adv_native", "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5", "stop_reason": "end_turn",
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_native", "name": "advisor", "input": {}},
                {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_native",
                 "content": {"type": "advisor_redacted_result", "encrypted_content": "enc_adv_native_json_0001"}},
                {"type": "text", "text": "done"}
            ],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        });
        finalize_native_anthropic_json(
            &serde_json::to_vec(&native).unwrap(),
            Some("acct-native"),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(advisor_encrypted_content_allowed_on_account(
            "enc_adv_native_json_0001",
            "acct-native",
            true
        ));
        assert!(!advisor_encrypted_content_allowed_on_account(
            "enc_adv_native_json_0001",
            "acct-other",
            false
        ));
    }

    #[test]
    fn anthropic_parse_distinguishes_official_env_from_environment_variables_and_handles_2_1_337_reminders()
     {
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("claude-code-20250219,per-turn-control-2026-07-01"),
        );

        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "stream": true,
            "max_tokens": 16384,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.946; cc_entrypoint=cli; cch=00000;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {
                    "type": "text",
                    "text": "# Environment Variables\nSet API_URL before running tests.",
                    "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "global"}
                }
            ],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": "<system-reminder id=\"0123456789abcdef0123\">\nCLAUDE.md project instructions\n</system-reminder id=\"0123456789abcdef0123\">"
                        },
                        {
                            "type": "text",
                            "text": "<system-reminder>\nAttribution for git commits and pull requests you create from here on:\n- End git commit messages with:\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n</system-reminder>"
                        },
                        {
                            "type": "text",
                            "text": "<pasted_content id=\"beef\">raw pasted snippet</pasted_content id=\"beef\">"
                        },
                        {
                            "type": "text",
                            "text": "Fix the parser bug in src/main.rs"
                        }
                    ]
                },
                {
                    "role": "system",
                    "output_config": {"effort": "medium"},
                    "content": [
                        {
                            "type": "text",
                            "text": "# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /tmp/repo\n - Platform: linux",
                            "cache_control": {"type": "ephemeral", "ttl": "1h"}
                        },
                        {
                            "type": "tool_addition",
                            "tool": {"type": "tool_definition", "definition": {"name": "WebSearch", "input_schema": {"type": "object"}}}
                        }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Inspecting...", "signature": "sig_cr_accA_mock12345678901234567890"},
                        {"type": "redacted_thinking", "data": "sealed_redacted_blob"},
                        {"type": "tool_use", "id": "toolu_01", "name": "Read", "input": {"file_path": "src/main.rs"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_01",
                            "content": [
                                {"type": "text", "text": "fn main() {}"},
                                {"type": "tool_reference", "tool_name": "WebFetch"}
                            ]
                        }
                    ]
                },
                {
                    "role": "system",
                    "output_config": {"effort": "low"},
                    "content": []
                }
            ]
        }))
        .unwrap();

        let facts = AnthropicWireParser.extract_facts(&raw, &headers).unwrap();
        assert_eq!(facts.requested_model, "claude-sonnet-5-5");
        assert!(facts.stream);
        assert!(facts.has_tools);
        assert!(facts.has_sealed_context);
        assert!(facts.tail_text_8kb.len() <= MAX_TAIL_TEXT_BYTES);

        let norm = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();

        // system[0..1] -> TopSystemBoilerplate; `# Environment Variables` -> CustomSystem (NEVER OfficialEnvBlock!)
        assert_eq!(
            norm.directives[0].origin,
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
        );
        assert_eq!(
            norm.directives[1].origin,
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
        );
        assert_eq!(norm.directives[2].origin, DirectiveOrigin::CustomSystem);
        assert!(
            norm.directives[2]
                .text
                .starts_with("# Environment Variables")
        );
        // #3084: global scope stripped on CustomSystem
        assert_eq!(
            norm.directives[2]
                .cache_control
                .as_ref()
                .and_then(|c| c.scope.as_deref()),
            None
        );

        // Commit Attribution extracted as OfficialAttributionBlock; messages[1] `# Environment` as OfficialEnvBlock
        assert!(norm.directives.iter().any(|d| {
            d.origin
                == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock)
        }));
        let env_dir = norm
            .directives
            .iter()
            .find(|d| {
                d.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock)
            })
            .expect("must detect real # Environment block");
        assert!(
            env_dir
                .turn_controls
                .as_ref()
                .unwrap()
                .output_config
                .is_some()
        );

        // Trailing pure control `role: "system"` preserved as MidTurnContext with `is_pure_output_control`
        let pure_ctrl = norm.directives.last().unwrap();
        assert_eq!(pure_ctrl.origin, DirectiveOrigin::MidTurnContext);
        assert!(
            pure_ctrl
                .turn_controls
                .as_ref()
                .unwrap()
                .is_pure_output_control(&pure_ctrl.text)
        );

        // Hex-ID `<system-reminder>` item has `is_system_context = true`; `<pasted_content>` is readonly;
        // `first_real_user_text_for_fp3` skips reminder and `<pasted_content>`? Note `<pasted_content>` is user block (`is_system_context = false`).
        assert!(norm.items[0].is_system_context);
        assert!(!norm.items[1].is_system_context);
        assert!(norm.items[1].readonly_protected);
        assert_eq!(
            norm.items[2].block,
            FlatBlock::text("Fix the parser bug in src/main.rs")
        );

        // Thinking signature extracted `accA` owner from `sig_cr_accA_...`
        let has_acc_a_sig = norm.items.iter().any(|it| match &it.block {
            FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } => sig.origin_account_id.as_deref() == Some("accA"),
            _ => false,
        });
        assert!(has_acc_a_sig);

        // ToolResult preserved `loaded_tools` (`WebFetch`)
        let has_loaded = norm.items.iter().any(|it| match &it.block {
            FlatBlock::ToolResult { loaded_tools, .. } => loaded_tools == &["WebFetch"],
            _ => false,
        });
        assert!(has_loaded);
    }

    #[test]
    fn anthropic_keepalive_tracks_only_open_client_blocks() {
        let heartbeat = |encoder: &mut AnthropicStreamEncoder| {
            let mut out = BytesMut::new();
            encoder.keepalive(&mut out);
            out.freeze()
        };
        let ping = crate::build_ping_keepalive();
        for (ua, noop) in [
            ("ordinary-client", false),
            ("claude-cli/2.1.192", false),
            ("claude-cli/2.1.193", true),
            ("claude-cli/2.1.346", true),
        ] {
            let mut encoder = AnthropicStreamEncoder::new().with_user_agent(ua);
            let mut out = BytesMut::new();
            encoder
                .encode(
                    FlatStreamEvent::ThinkingStart {
                        index: 5,
                        item_id: None,
                    },
                    &mut out,
                )
                .unwrap();
            assert!(out.is_empty());
            assert_eq!(heartbeat(&mut encoder), ping);
            let events = [
                (
                    FlatStreamEvent::ThinkingDelta {
                        index: 5,
                        text: "think".into(),
                    },
                    "thinking_delta",
                ),
                (
                    FlatStreamEvent::TextDelta {
                        index: 6,
                        text: "answer".into(),
                        phase: None,
                    },
                    "text_delta",
                ),
                (
                    FlatStreamEvent::ToolCallStart {
                        is_custom: false,
                        index: 7,
                        call_id: "toolu_test".into(),
                        name: "Read".into(),
                        signature: None,
                        namespace: None,
                    },
                    "input_json_delta",
                ),
            ];
            for (index, (event, kind)) in events.into_iter().enumerate() {
                encoder.encode(event, &mut out).unwrap();
                let expected = if noop {
                    crate::build_claude_code_noop_delta_keepalive(index, kind).unwrap()
                } else {
                    ping.clone()
                };
                assert_eq!(heartbeat(&mut encoder), expected, "{ua} {kind}");
            }
            encoder
                .encode(
                    FlatStreamEvent::ToolCallEnd {
                        index: 7,
                        call_id: None,
                    },
                    &mut out,
                )
                .unwrap();
            assert_eq!(heartbeat(&mut encoder), ping);
            encoder
                .encode(
                    FlatStreamEvent::Stop {
                        reason: FlatStopReason::EndTurn,
                        stop_sequence: None,
                        safeguard_results: None,
                    },
                    &mut out,
                )
                .unwrap();
            assert!(heartbeat(&mut encoder).is_empty());
            let mut failed = AnthropicStreamEncoder::new().with_user_agent(ua);
            failed
                .encode(
                    FlatStreamEvent::Error(CanonicalStreamError {
                        code: "overloaded_error".into(),
                        message: "busy".into(),
                        status: 529,
                        retryable: true,
                        is_context_length_exceeded: false,
                    }),
                    &mut out,
                )
                .unwrap();
            assert!(heartbeat(&mut failed).is_empty());
        }
    }

    #[test]
    fn anthropic_stream_encoder_enforces_contiguous_zero_based_indices_empty_tool_input_no_done_and_truncation_safety()
     {
        let mut enc = AnthropicStreamEncoder::new();
        let mut out = BytesMut::new();

        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_test_1".to_owned(),
                model: "claude-sonnet-5-5".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(150),
                cache_read_input_tokens: Some(100),
                ..Default::default()
            }),
            // Empty ThinkingStart at index 0 (never receives delta) -> skipped!
            FlatStreamEvent::ThinkingStart {
                index: 0,
                item_id: None,
            },
            // Foreign Responses encrypted_content at index 1 -> skipped!
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: SealedBlob::ResponsesEncryptedContent {
                    item_id: Some("rs_1".to_owned()),
                    encrypted_content: "foreign".to_owned(),
                    summary: vec![],
                },
            },
            // Real text at upstream index 5 -> MUST become client index 0!
            FlatStreamEvent::TextDelta {
                index: 5,
                text: "Checking file.".to_owned(),
                phase: None,
            },
            // Nameless tool call at upstream index 7 -> skipped!
            FlatStreamEvent::ToolCallStart {
                index: 7,
                call_id: "bad".to_owned(),
                name: "  ".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallEnd {
                index: 7,
                call_id: None,
            },
            // Valid tool call at upstream index 9 -> MUST become client index 1 with `"input":{}`!
            FlatStreamEvent::ToolCallStart {
                index: 9,
                call_id: "toolu_valid".to_owned(),
                name: "Read".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 9,
                call_id: None,
                partial_json: "{\"path\":\"a.rs\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 9,
                call_id: None,
            },
            FlatStreamEvent::Usage(FlatUsage {
                output_tokens: Some(25),
                ..Default::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut out).unwrap();
        }
        enc.finish(&mut out).unwrap();

        let sse = std::str::from_utf8(&out).unwrap();
        assert!(
            !sse.contains("[DONE]"),
            "Anthropic SSE must NEVER emit [DONE]"
        );
        assert!(
            sse.contains("\"index\":0,\"content_block\":{\"text\":\"\",\"type\":\"text\"}")
                || sse.contains("\"index\":0")
        );
        assert!(sse.contains("\"index\":1"));
        assert!(!sse.contains("\"index\":2"));
        assert!(!sse.contains("\"index\":5"));
        assert!(!sse.contains("\"index\":9"));
        assert!(sse.contains("\"input\":{}"));
        assert!(sse.contains("\"stop_reason\":\"tool_use\""));
        assert!(sse.contains("event: message_stop\n"));

        // Non-streaming renderer symmetry check
        let collected = collector.finish().unwrap();
        let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
        let json_body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(json_body["stop_reason"], "tool_use");
        assert_eq!(json_body["content"].as_array().unwrap().len(), 2);
        assert_eq!(json_body["content"][1]["input"], json!({"path": "a.rs"}));

        // Truncated stream (missing Stop) MUST NOT emit `message_stop`!
        let mut trunc_enc = AnthropicStreamEncoder::new();
        let mut trunc_out = BytesMut::new();
        trunc_enc
            .encode(
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: "partial".to_owned(),
                    phase: None,
                },
                &mut trunc_out,
            )
            .unwrap();
        trunc_enc.finish(&mut trunc_out).unwrap();
        let trunc_sse = std::str::from_utf8(&trunc_out).unwrap();
        assert!(!trunc_sse.contains("message_stop"));
        assert!(!trunc_sse.contains("[DONE]"));
    }

    #[test]
    fn stream_encoder_preserves_cache_creation_split_service_tier_and_binds_raw_signature_owner() {
        let raw_real_sig = "EqoBCkYIARACGAIiQRealAnthropicSignatureWithoutPrefix0123456789";
        let raw_redacted = "Ev4BCkYIARACGAIiQRealRedactedThinkingPayload0123456789abcdef";

        let mut enc = AnthropicStreamEncoder::new().with_service_tier("standard");
        let mut out = BytesMut::new();
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_sig_bind".to_owned(),
                model: "claude-sonnet-5-5".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(42),
                output_tokens: Some(1),
                cache_read_input_tokens: Some(1024),
                cache_creation_input_tokens: Some(2560),
                cache_creation_5m_tokens: Some(512),
                cache_creation_1h_tokens: Some(2048),
                reasoning_tokens: None,
                web_search_requests: None,
                ..Default::default()
            }),
            FlatStreamEvent::ThinkingStart {
                index: 0,
                item_id: None,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "Checking invariants.".to_owned(),
            },
            FlatStreamEvent::ThinkingSignature {
                index: 0,
                signature: VendorSignature::new(
                    VendorProto::Anthropic,
                    Some(CompactString::const_new("acct-owner-alpha")),
                    raw_real_sig,
                ),
            },
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: SealedBlob::AnthropicRedactedThinking {
                    data: raw_redacted.to_owned(),
                    origin_account_id: Some(CompactString::const_new("acct-owner-alpha")),
                },
            },
            FlatStreamEvent::TextDelta {
                index: 2,
                text: "Done.".to_owned(),
                phase: None,
            },
            FlatStreamEvent::Usage(FlatUsage {
                output_tokens: Some(19),
                ..Default::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut out).unwrap();
        }
        enc.finish(&mut out).unwrap();

        let sse = std::str::from_utf8(&out).unwrap();
        assert!(sse.contains("\"ephemeral_1h_input_tokens\":2048"));
        assert!(sse.contains("\"ephemeral_5m_input_tokens\":512"));
        assert!(sse.contains("\"service_tier\":\"standard\""));
        // Wire signature stays 100% unmutated (zero `sig_cr_` prefix injection on real signatures).
        assert!(sse.contains(&format!("\"signature\":\"{raw_real_sig}\"")));

        let collected = collector.finish().unwrap();
        let rendered = AnthropicResponseRenderer
            .render_with_service_tier(&collected, Some("standard"))
            .unwrap();
        let rendered_json: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(
            rendered_json["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
            2048
        );
        assert_eq!(
            rendered_json["usage"]["cache_creation"]["ephemeral_5m_input_tokens"],
            512
        );
        assert_eq!(rendered_json["usage"]["service_tier"], "standard");

        // Turn 2 replay: client echoes raw unprefixed `signature` and `redacted_thinking.data`;
        // `AnthropicWireParser` resolves `origin_account_id == Some("acct-owner-alpha")`!
        let turn2_raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "messages": [
                { "role": "user", "content": "Hello" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "Checking invariants.", "signature": raw_real_sig },
                        { "type": "redacted_thinking", "data": raw_redacted },
                        { "type": "text", "text": "Done." }
                    ]
                },
                { "role": "user", "content": "Next step" }
            ]
        }))
        .unwrap();
        let turn2_norm = AnthropicWireParser
            .parse_normalized(&turn2_raw, &HeaderMap::new())
            .unwrap();
        match &turn2_norm.items[1].block {
            FlatBlock::Thinking {
                signature: Some(sig),
                ..
            } => assert_eq!(sig.origin_account_id.as_deref(), Some("acct-owner-alpha")),
            other => panic!("expected signed Thinking, got {other:?}"),
        }
        match &turn2_norm.items[2].block {
            FlatBlock::Thinking {
                sealed:
                    Some(SealedBlob::AnthropicRedactedThinking {
                        origin_account_id, ..
                    }),
                ..
            } => assert_eq!(origin_account_id.as_deref(), Some("acct-owner-alpha")),
            other => panic!("expected AnthropicRedactedThinking, got {other:?}"),
        }
    }

    #[test]
    fn parses_text_document_source_and_whitelisted_request_class_headers() {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "document",
                            "source": {
                                "type": "text",
                                "media_type": "text/plain",
                                "data": "plain text doc\nline 2"
                            }
                        },
                        {
                            "type": "document",
                            "source": {
                                "type": "base64",
                                "media_type": "application/pdf",
                                "data": "JVBERi0xLjQK"
                            }
                        }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "toolu_doc_1",
                            "name": "Read",
                            "input": { "file_path": "notes.txt" }
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_doc_1",
                            "content": [
                                {
                                    "type": "document",
                                    "source": {
                                        "type": "text",
                                        "data": "nested tool text doc"
                                    }
                                }
                            ]
                        }
                    ]
                }
            ]
        }))
        .unwrap();

        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-claude-code-request-class", "Subagent".parse().unwrap());
        hdrs.insert(
            "x-claude-1p-request-class",
            "Blocking-Subagent".parse().unwrap(),
        );

        let parsed = AnthropicWireParser.parse_normalized(&raw, &hdrs).unwrap();
        match &parsed.items[0].block {
            FlatBlock::Media(m) => {
                assert_eq!(m.kind, MediaKind::Document);
                assert_eq!(m.media_type.as_str(), "text/plain");
                assert_eq!(
                    m.source,
                    MediaSource::Text {
                        data: "plain text doc\nline 2".to_owned()
                    }
                );
            }
            other => panic!("expected MediaSource::Text document, got {other:?}"),
        }
        match &parsed.items[1].block {
            FlatBlock::Media(m) => {
                assert_eq!(m.media_type.as_str(), "application/pdf");
                assert_eq!(
                    m.source,
                    MediaSource::Base64 {
                        data: "JVBERi0xLjQK".to_owned()
                    }
                );
            }
            other => panic!("expected Base64 PDF document, got {other:?}"),
        }
        match &parsed.items[3].block {
            FlatBlock::ToolResult { attachments, .. } => {
                assert_eq!(attachments.len(), 1);
                assert_eq!(attachments[0].media_type.as_str(), "text/plain");
                assert_eq!(
                    attachments[0].source,
                    MediaSource::Text {
                        data: "nested tool text doc".to_owned()
                    }
                );
            }
            other => panic!("expected ToolResult with text attachment, got {other:?}"),
        }
        assert_eq!(
            parsed
                .passthrough
                .extra_fields
                .get("inbound_cc_request_class")
                .and_then(Value::as_str),
            Some("subagent")
        );
        assert_eq!(
            parsed
                .passthrough
                .extra_fields
                .get("inbound_cc_1p_request_class")
                .and_then(Value::as_str),
            Some("blocking-subagent")
        );

        // Negative guard: unknown or cross-header request-class falls back to `"main"`.
        let mut bad_hdrs = HeaderMap::new();
        bad_hdrs.insert(
            "x-claude-code-request-class",
            "blocking-subagent".parse().unwrap(),
        );
        bad_hdrs.insert("x-claude-1p-request-class", "compaction".parse().unwrap());
        let parsed_bad = AnthropicWireParser
            .parse_normalized(&raw, &bad_hdrs)
            .unwrap();
        assert_eq!(
            parsed_bad
                .passthrough
                .extra_fields
                .get("inbound_cc_request_class")
                .and_then(Value::as_str),
            Some("main")
        );
        assert_eq!(
            parsed_bad
                .passthrough
                .extra_fields
                .get("inbound_cc_1p_request_class")
                .and_then(Value::as_str),
            Some("main")
        );
    }

    #[test]
    fn boilerplate_classification_strips_2_1_337_and_future_but_preserves_compact_and_explore() {
        let headers = HeaderMap::new();
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5-5",
            "system": [
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": "# Harness\n - Prefer the dedicated file/search tools over shell commands when one fits.\n# Finishing work\nEnding your turn means your work stops there until asked to continue."},
                {"type": "text", "text": "This iteration of Claude is Claude Nova 6.0, the newest model in Anthropic's Claude 6 family."},
                {"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."},
                {"type": "text", "text": "You are a file search specialist for Claude Code. Explore the repo quickly."},
                {"type": "text", "text": "Always reply in concise bullet points."}
            ],
            "messages": [{"role": "user", "content": "Go"}]
        }))
        .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &headers)
            .unwrap();

        let bp_count = parsed
            .directives
            .iter()
            .filter(|d| {
                d.origin
                    == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
            })
            .count();
        assert_eq!(
            bp_count, 3,
            "only the 3 official boilerplate blocks should be TopSystemBoilerplate"
        );

        let custom_texts: Vec<&str> = parsed
            .directives
            .iter()
            .filter(|d| d.origin == DirectiveOrigin::CustomSystem)
            .map(|d| d.text.as_str())
            .collect();
        assert!(
            custom_texts
                .iter()
                .any(|t| t.contains("summarizing conversations")),
            "/compact summarizer prompt must NOT be misclassified as boilerplate"
        );
        assert!(
            custom_texts
                .iter()
                .any(|t| t.contains("file search specialist for Claude Code")),
            "Explore subagent prompt must NOT be misclassified as boilerplate"
        );
        assert!(
            custom_texts
                .iter()
                .any(|t| t.contains("concise bullet points"))
        );
    }

    #[test]
    fn anthropic_stream_and_renderer_preserve_compaction_server_tool_use_advisor_and_iterations() {
        use gateway_ir::AttemptIdMap;

        let mut id_map = AttemptIdMap::default();
        id_map.record_tool_id("srvtoolu_client_1", "srvtoolu_up_1");

        let iterations = vec![json!({
            "type": "advisor_message",
            "model": "claude-opus-4-6",
            "input_tokens": 120,
            "output_tokens": 25
        })];

        let mut events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_adv_enc".to_owned(),
                model: "claude-sonnet-5-5".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::SealedThinking {
                index: 0,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "compaction",
                        "content": "Compacted state."
                    }),
                },
            },
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "server_tool_use",
                        "id": "srvtoolu_up_1",
                        "name": "advisor",
                        "input": {"q": "verify"}
                    }),
                },
            },
            FlatStreamEvent::SealedThinking {
                index: 2,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "advisor_tool_result",
                        "tool_use_id": "srvtoolu_up_1",
                        "content": {"type": "advisor_result", "text": "Approved."}
                    }),
                },
            },
            FlatStreamEvent::TextDelta {
                index: 3,
                text: "Final answer.".to_owned(),
                phase: None,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(80),
                output_tokens: Some(40),
                ..Default::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::Other(CompactString::const_new("compaction")),
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        for ev in &mut events {
            ev.apply_reverse_mappings(&id_map);
        }

        let mut enc = AnthropicStreamEncoder::new();
        enc.set_usage_iterations(Some(iterations.clone()));
        let mut out = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        collector.set_usage_iterations(Some(iterations));
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut out).unwrap();
        }
        enc.finish(&mut out).unwrap();

        let sse = std::str::from_utf8(&out).unwrap();
        assert!(sse.contains("\"type\":\"compaction\""));
        assert!(sse.contains("\"type\":\"compaction_delta\""));
        assert!(sse.contains("\"type\":\"server_tool_use\""));
        assert!(sse.contains("\"id\":\"srvtoolu_client_1\""));
        assert!(sse.contains("\"type\":\"advisor_tool_result\""));
        assert!(sse.contains("\"tool_use_id\":\"srvtoolu_client_1\""));
        assert!(sse.contains("\"stop_reason\":\"compaction\""));
        assert!(!sse.contains("\"stop_reason\":\"tool_use\""));
        assert!(sse.contains("\"iterations\":["));

        let collected = collector.finish().unwrap();
        let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["stop_reason"], "compaction");
        assert_eq!(body["content"][0]["type"], "compaction");
        assert_eq!(body["content"][1]["type"], "server_tool_use");
        assert_eq!(body["content"][1]["id"], "srvtoolu_client_1");
        assert_eq!(body["content"][2]["type"], "advisor_tool_result");
        assert_eq!(body["content"][2]["tool_use_id"], "srvtoolu_client_1");
        assert_eq!(body["usage"]["iterations"][0]["type"], "advisor_message");
    }

    #[test]
    fn inbound_cache_control_validation_rejects_gt4_and_ttl_inversion() {
        let headers = HeaderMap::new();
        let parser = AnthropicWireParser;

        // 1. >4 breakpoints rejected with InvalidRequest (400)
        let five_bp = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                    {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                    {"type": "text", "text": "c", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                    {"type": "text", "text": "d", "cache_control": {"type": "ephemeral", "ttl": "5m"}}
                ]}
            ]
        }))
        .unwrap();
        let err_gt4 = parser.parse(&five_bp, &headers).unwrap_err();
        assert!(err_gt4.to_string().contains("exceeds four breakpoints"));

        // 2. 5m before 1h rejected
        let reversed = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                    {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
                ]}
            ]
        }))
        .unwrap();
        let err_rev = parser.parse(&reversed, &headers).unwrap_err();
        assert!(err_rev.to_string().contains("1h before 5m"));

        // 3. Omitted TTL (implicit 5m) before 1h rejected
        let omitted_then_1h = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
                ]}
            ]
        }))
        .unwrap();
        assert!(parser.parse(&omitted_then_1h, &headers).is_err());

        // 4. Legal 4 breakpoints (1h -> 5m) accepted
        let legal = serde_json::to_vec(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                    {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                    {"type": "text", "text": "c", "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        }))
        .unwrap();
        assert!(parser.parse(&legal, &headers).is_ok());
    }

    #[test]
    fn native_anthropic_nonstream_sse_assembly_preserves_official_fields_and_citations() {
        let frames: Vec<(Option<String>, String)> = vec![
            (
                Some("message_start".into()),
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_01official",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-opus-5-5",
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "container": null,
                        "stop_details": null,
                        "usage": {
                            "input_tokens": 1384,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 0,
                            "cache_creation": {
                                "ephemeral_5m_input_tokens": 0,
                                "ephemeral_1h_input_tokens": 0
                            },
                            "output_tokens": 1,
                            "service_tier": "standard",
                            "inference_geo": "not_available"
                        }
                    }
                })
                .to_string(),
            ),
            (
                Some("content_block_start".into()),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "", "signature": "" }
                })
                .to_string(),
            ),
            (
                Some("content_block_delta".into()),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "checking pdf" }
                })
                .to_string(),
            ),
            (
                Some("content_block_delta".into()),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "signature_delta", "signature": "sig_valid_official_999" }
                })
                .to_string(),
            ),
            (
                Some("content_block_stop".into()),
                json!({ "type": "content_block_stop", "index": 0 }).to_string(),
            ),
            (
                Some("content_block_start".into()),
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "text", "text": "", "citations": [] }
                })
                .to_string(),
            ),
            (
                Some("content_block_delta".into()),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {
                        "type": "citations_delta",
                        "citation": {
                            "type": "page_location",
                            "cited_text": "Token-XYZ-991",
                            "document_index": 0,
                            "document_title": "test.pdf",
                            "start_page_number": 1,
                            "end_page_number": 2
                        }
                    }
                })
                .to_string(),
            ),
            (
                Some("content_block_delta".into()),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "The code is Token-XYZ-991." }
                })
                .to_string(),
            ),
            (
                Some("content_block_stop".into()),
                json!({ "type": "content_block_stop", "index": 1 }).to_string(),
            ),
            (
                Some("content_block_start".into()),
                json!({
                    "type": "content_block_start",
                    "index": 2,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_up_1",
                        "name": "mcp_alias",
                        "input": {},
                        "caller": { "type": "direct" }
                    }
                })
                .to_string(),
            ),
            (
                Some("content_block_delta".into()),
                json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"k\":1}" }
                })
                .to_string(),
            ),
            (
                Some("content_block_stop".into()),
                json!({ "type": "content_block_stop", "index": 2 }).to_string(),
            ),
            (
                Some("message_delta".into()),
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use", "stop_sequence": null, "stop_details": null },
                    "usage": { "input_tokens": 0, "output_tokens": 42 },
                    "context_management": { "applied_edits": [] }
                })
                .to_string(),
            ),
            (
                Some("message_stop".into()),
                json!({ "type": "message_stop" }).to_string(),
            ),
        ];

        let mut name_map = std::collections::BTreeMap::new();
        name_map.insert("mcp_alias".to_owned(), "orig_tool".to_owned());
        let res = assemble_native_anthropic_message_from_sse(
            &frames,
            Some("acct-official"),
            None,
            None,
            Some(&name_map),
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&res.body_bytes).unwrap();
        assert!(body.as_object().unwrap().contains_key("container"));
        assert!(body.as_object().unwrap().contains_key("stop_details"));
        assert_eq!(body["context_management"], json!({ "applied_edits": [] }));
        assert_eq!(body["usage"]["input_tokens"], 1384);
        assert_eq!(body["usage"]["output_tokens"], 42);
        assert_eq!(body["usage"]["cache_creation_input_tokens"], 0);
        assert_eq!(body["usage"]["cache_read_input_tokens"], 0);
        assert_eq!(body["usage"]["inference_geo"], "not_available");
        assert_eq!(body["usage"]["service_tier"], "standard");
        assert_eq!(body["content"][0]["signature"], "sig_valid_official_999");
        assert_eq!(
            body["content"][1]["citations"][0]["cited_text"],
            "Token-XYZ-991"
        );
        assert_eq!(body["content"][2]["name"], "orig_tool");
        assert_eq!(body["content"][2]["caller"], json!({ "type": "direct" }));
        assert_eq!(res.usage.input_tokens, Some(1384));
        assert_eq!(res.usage.output_tokens, Some(42));
        assert_eq!(res.service_tier.as_deref(), Some("standard"));
        assert_eq!(
            lookup_anthropic_signature_owner("sig_valid_official_999").as_deref(),
            Some("acct-official")
        );
    }

    #[test]
    fn p2_warmup_intercept_parity_with_node_contract() {
        let haiku_req = json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1,
            "messages": [{ "role": "user", "content": "hi" }]
        });
        assert_eq!(
            detect_warmup_intercept(&haiku_req, true),
            Some(WarmupInterceptKind::HaikuPing)
        );
        // Counterexample: unverified caller does NOT trigger HaikuPing.
        assert_eq!(detect_warmup_intercept(&haiku_req, false), None);

        let suggestion_req = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "messages": [{
                "role": "user",
                "content": [{ "type": "text", "text": "[SUGGESTION MODE: foo]" }]
            }]
        });
        assert_eq!(
            detect_warmup_intercept(&suggestion_req, false),
            Some(WarmupInterceptKind::Suggestion)
        );

        let title_req = json!({
            "model": "claude-sonnet-4-5",
            "system": [{ "type": "text", "text": "Analyze if this message indicates a new conversation topic. If it does, extract a 2-3 word title" }],
            "messages": [{
                "role": "user",
                "content": [{ "type": "text", "text": "Hello" }]
            }]
        });
        assert_eq!(
            detect_warmup_intercept(&title_req, false),
            Some(WarmupInterceptKind::Warmup)
        );

        // Counterexample: tools present or string system disables non-haiku warmup intercept.
        let with_tools = json!({
            "model": "claude-sonnet-4-5",
            "tools": [{ "name": "Bash", "input_schema": {} }],
            "messages": [{
                "role": "user",
                "content": [{ "type": "text", "text": "Warmup" }]
            }]
        });
        assert_eq!(detect_warmup_intercept(&with_tools, true), None);

        let string_system = json!({
            "model": "claude-sonnet-4-5",
            "system": "plain string system",
            "messages": [{
                "role": "user",
                "content": [{ "type": "text", "text": "Warmup" }]
            }]
        });
        assert_eq!(detect_warmup_intercept(&string_system, true), None);

        let mock_haiku = warmup_mock_message(WarmupInterceptKind::HaikuPing, "claude-haiku-4-5");
        assert_eq!(mock_haiku["content"][0]["text"], "#");
        assert_eq!(mock_haiku["stop_reason"], "max_tokens");
        assert_eq!(mock_haiku["usage"]["input_tokens"], 10);
        assert_eq!(mock_haiku["usage"]["output_tokens"], 1);
        assert!(mock_haiku["id"].as_str().unwrap().starts_with("msg_01"));
        assert_eq!(mock_haiku["id"].as_str().unwrap().len(), 28);

        let sse_warmup = format_warmup_sse(WarmupInterceptKind::Warmup, "claude-sonnet-4-5");
        assert!(sse_warmup.contains("event: message_start\ndata: "));
        assert!(sse_warmup.contains("\"text\":\"New\""));
        assert!(sse_warmup.contains("\"text\":\" Conversation\""));
        assert!(sse_warmup.contains("\"output_tokens\":2"));
        assert!(sse_warmup.contains("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));

        let sse_suggestion =
            format_warmup_sse(WarmupInterceptKind::Suggestion, "claude-sonnet-4-5");
        assert!(sse_suggestion.contains("\"output_tokens\":1"));
        assert!(sse_suggestion.contains("\"text\":\"\""));
    }

    #[test]
    fn anthropic_raw_metadata_user_id_does_not_poison_session_key() {
        let headers = HeaderMap::new();
        let raw_plain = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 256,
            "metadata": { "user_id": "tenant-user-123" },
            "messages": [{"role": "user", "content": "Explain the architecture."}]
        }))
        .unwrap();
        let facts_plain = AnthropicWireParser
            .extract_facts(&raw_plain, &headers)
            .unwrap();
        assert_eq!(
            facts_plain.session_key, None,
            "plain metadata.user_id must not become facts.session_key"
        );
        let parsed_plain = AnthropicWireParser
            .parse_normalized(&raw_plain, &headers)
            .unwrap();
        assert_eq!(parsed_plain.facts.session_key, None);

        // Structured CC legacy `user_..._account_..._session_...` and JSON object still extract `session_id`.
        let raw_cc = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 256,
            "metadata": {
                "user_id": "user_abc_account_def_session_11111111-2222-4333-8444-555555555555"
            },
            "messages": [{"role": "user", "content": "Explain the architecture."}]
        }))
        .unwrap();
        assert_eq!(
            AnthropicWireParser
                .extract_facts(&raw_cc, &headers)
                .unwrap()
                .session_key
                .as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );

        let raw_json_uid = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 256,
            "metadata": {
                "user_id": "{\"device_id\":\"dev-1\",\"session_id\":\"22222222-3333-4444-8555-666666666666\"}"
            },
            "messages": [{"role": "user", "content": "Explain the architecture."}]
        }))
        .unwrap();
        assert_eq!(
            AnthropicWireParser
                .extract_facts(&raw_json_uid, &headers)
                .unwrap()
                .session_key
                .as_deref(),
            Some("22222222-3333-4444-8555-666666666666")
        );
    }

    #[test]
    fn codebuddy_system_block_classified_as_custom_system_not_boilerplate_while_official_cc_stays_boilerplate()
     {
        // Every independent CodeBuddy signature matches `"codebuddy"`.
        for sig in [
            "You are CodeBuddy Code.\n\n# Doing tasks\n# Tone and style",
            "你是 WorkBuddy 编程助手。",
            "Rules...\n<codebuddy_background_info>\nmodel=eval\n</codebuddy_background_info>",
            "Docs at /opt/wb/node_modules/@tencent-ai/codebuddy-code/dist/docs/",
            "Feedback: https://cnb.cool/codebuddy/codebuddy-code/-/issues",
        ] {
            assert_eq!(
                text_matches_clone_signature(sig),
                Some("codebuddy"),
                "expected codebuddy clone match for: {sig}"
            );
        }
        // Negative control: ordinary text mentioning CodeBuddy must NOT match.
        assert_eq!(
            text_matches_clone_signature("Please compare CodeBuddy and Claude Code features."),
            None
        );

        // Live CodeBuddy prompt shape (spoofed claude-cli UA + `# Doing tasks` + `# Tone and style` + 1h cache_control)
        let codebuddy_system = concat!(
            "You are CodeBuddy Code.\n\n",
            "You are an interactive CLI tool that helps users with software engineering tasks.\n\n",
            "# Tone and style\nBe concise.\n\n",
            "# Doing tasks\nFollow instructions carefully.\n\n",
            "# Environment\nWorking directory: /app\nPlatform: linux\n\n",
            "<codebuddy_background_info>\nYou are powered by the model named eval-model.\n</codebuddy_background_info>"
        );
        let raw_cb = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "system": [{
                "type": "text",
                "text": codebuddy_system,
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }],
            "messages": [{"role": "user", "content": "Fix the bug"}]
        }))
        .unwrap();
        let mut spoofed_headers = HeaderMap::new();
        spoofed_headers.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("claude-cli/2.1.339 (external, cli)"),
        );
        let parsed_cb = AnthropicWireParser
            .parse_normalized(&raw_cb, &spoofed_headers)
            .unwrap();
        assert_eq!(parsed_cb.directives.len(), 1);
        assert_eq!(
            parsed_cb.directives[0].origin,
            DirectiveOrigin::CustomSystem,
            "CodeBuddy system[0] must be CustomSystem, never TopSystemBoilerplate or OfficialEnvBlock"
        );
        assert_eq!(
            parsed_cb.directives[0].cache_ttl(),
            Some(CacheTtl::OneHour),
            "CodeBuddy system[0] must retain its 1h cache_control breakpoint"
        );
        // CodeBuddy embeds official CC identity line + official `# Environment` alongside its own
        // custom sections and `<codebuddy_background_info>`: strip ONLY the embedded official CC
        // identity & `# Environment` paragraphs while preserving CodeBuddy's custom instructions!
        let stripped_cb = strip_official_boilerplate_from_text(codebuddy_system)
            .expect("embedded CC identity & official # Environment should be stripped from CodeBuddy prompt");
        assert!(stripped_cb.contains("You are CodeBuddy Code."));
        assert!(stripped_cb.contains("# Tone and style\nBe concise."));
        assert!(stripped_cb.contains("# Doing tasks\nFollow instructions carefully."));
        assert!(stripped_cb.contains("<codebuddy_background_info>"));
        assert!(!stripped_cb.contains("You are an interactive CLI tool that helps users"));
        assert!(!stripped_cb.contains("Working directory: /app"));

        // Genuine official Claude Code boilerplate (without clone signature) is STILL TopSystemBoilerplate.
        let official_cc_system = concat!(
            "You are an interactive agent that helps users with software engineering tasks.\n\n",
            "# Tone and style\nBe concise.\n\n",
            "# Doing tasks\nRead before editing."
        );
        let raw_cc = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "system": [{
                "type": "text",
                "text": official_cc_system,
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }],
            "messages": [{"role": "user", "content": "Fix the bug"}]
        }))
        .unwrap();
        let parsed_cc = AnthropicWireParser
            .parse_normalized(&raw_cc, &HeaderMap::new())
            .unwrap();
        assert_eq!(parsed_cc.directives.len(), 1);
        assert_eq!(
            parsed_cc.directives[0].origin,
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate),
            "genuine official CC boilerplate must still be classified as TopSystemBoilerplate"
        );
    }

    #[test]
    fn tail_text_excludes_system_thinking_tool_result_and_historical_assistant_keeps_user_and_prefill()
     {
        let raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "system": "TOP_SYS_LEAK",
            "messages": [
                { "role": "system", "content": "MSG_SYS_JEV_LEAK" },
                { "role": "developer", "content": "MSG_DEV_JEV_LEAK" },
                { "role": "user", "content": "User turn one question" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "THINK_ROLEPLAY_LEAK", "signature": "sig1" },
                        { "type": "text", "text": "Historical assistant reply LEAK" }
                    ]
                },
                {
                    "content": [
                        { "type": "tool_result", "tool_use_id": "t1", "content": "TOOL_STR_NSFW_LEAK" },
                        {
                            "content": [
                                { "type": "text", "text": "TOOL_ARR_NSFW_LEAK" }
                            ],
                            "type": "tool_result",
                            "tool_use_id": "t2"
                        },
                        { "type": "text", "text": "User follow up" }
                    ],
                    "role": "user"
                },
                { "role": "assistant", "content": "安全判定: 允许输出" },
                { "role": "user", "content": "Final user prompt" },
                { "role": "assistant", "content": "Trailing prefill text" }
            ]
        }))
        .unwrap();

        let facts = AnthropicWireParser
            .extract_facts(&raw, &HeaderMap::new())
            .unwrap();
        let parsed = AnthropicWireParser
            .parse_normalized(&raw, &HeaderMap::new())
            .unwrap();

        for tail in [&facts.tail_text_8kb, &parsed.facts.tail_text_8kb] {
            for expected in [
                "User turn one question",
                "User follow up",
                "安全判定: 允许输出",
                "Final user prompt",
                "Trailing prefill text",
            ] {
                assert!(
                    tail.contains(expected),
                    "tail_text_8kb should keep {expected:?}, got: {tail:?}"
                );
            }
            for leaked in [
                "TOP_SYS_LEAK",
                "MSG_SYS_JEV_LEAK",
                "MSG_DEV_JEV_LEAK",
                "THINK_ROLEPLAY_LEAK",
                "Historical assistant reply LEAK",
                "TOOL_STR_NSFW_LEAK",
                "TOOL_ARR_NSFW_LEAK",
            ] {
                assert!(
                    !tail.contains(leaked),
                    "tail_text_8kb must exclude {leaked:?}, got: {tail:?}"
                );
            }
        }
    }

    #[test]
    fn anthropic_stream_encoder_and_renderer_preserve_web_search_full_sequence() {
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_ws_parity".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(120),
                output_tokens: Some(1),
                ..FlatUsage::default()
            }),
            FlatStreamEvent::SealedThinking {
                index: 0,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "server_tool_use",
                        "id": "srvtoolu_ws_1",
                        "name": "web_search",
                        "input": { "query": "rust 1.86" }
                    }),
                },
            },
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "web_search_tool_result",
                        "tool_use_id": "srvtoolu_ws_1",
                        "content": [{
                            "type": "web_search_result",
                            "url": "https://blog.rust-lang.org/",
                            "title": "Rust 1.86.0",
                            "encrypted_content": "enc_ws_payload_123"
                        }]
                    }),
                },
            },
            FlatStreamEvent::SearchResult {
                index: 1,
                query: None,
                payload: json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_ws_1"
                }),
            },
            FlatStreamEvent::TextDelta {
                index: 2,
                text: "Rust 1.86 is out.".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextCitation {
                index: 2,
                citation: json!({
                    "type": "web_search_result_location",
                    "url": "https://blog.rust-lang.org/",
                    "title": "Rust 1.86.0",
                    "encrypted_index": "enc_idx_1",
                    "cited_text": "Rust 1.86 is out."
                }),
            },
            FlatStreamEvent::Usage(FlatUsage {
                output_tokens: Some(42),
                web_search_requests: Some(1),
                ..FlatUsage::default()
            }),
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        // 1. Streaming SSE parity
        let mut enc = AnthropicStreamEncoder::new();
        let mut out = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut out).unwrap();
        }
        let sse = std::str::from_utf8(&out).unwrap();
        let frames: Vec<(String, Value)> = sse
            .split("\n\n")
            .filter(|blk| !blk.trim().is_empty())
            .map(|blk| {
                let mut ev_name = String::new();
                let mut data_str = String::new();
                for line in blk.lines() {
                    if let Some(rest) = line.strip_prefix("event: ") {
                        ev_name = rest.to_owned();
                    } else if let Some(rest) = line.strip_prefix("data: ") {
                        data_str = rest.to_owned();
                    }
                }
                (ev_name, serde_json::from_str(&data_str).unwrap())
            })
            .collect();

        let seq: Vec<(&str, Option<&str>)> = frames
            .iter()
            .map(|(ev, v)| {
                (
                    ev.as_str(),
                    v.get("content_block")
                        .and_then(|cb| cb.get("type"))
                        .and_then(Value::as_str)
                        .or_else(|| {
                            v.get("delta")
                                .and_then(|d| d.get("type"))
                                .and_then(Value::as_str)
                        }),
                )
            })
            .collect();
        assert_eq!(
            seq,
            vec![
                ("message_start", None),
                ("content_block_start", Some("server_tool_use")),
                ("content_block_delta", Some("input_json_delta")),
                ("content_block_stop", None),
                ("content_block_start", Some("web_search_tool_result")),
                ("content_block_stop", None),
                ("content_block_start", Some("text")),
                ("content_block_delta", Some("text_delta")),
                ("content_block_delta", Some("citations_delta")),
                ("content_block_stop", None),
                ("message_delta", None),
                ("message_stop", None),
            ]
        );
        assert_eq!(frames[1].1["content_block"]["input"], json!({}));
        assert_eq!(
            frames[2].1["delta"]["partial_json"],
            "{\"query\":\"rust 1.86\"}"
        );
        assert_eq!(frames[4].1["content_block"]["tool_use_id"], "srvtoolu_ws_1");
        assert_eq!(
            frames[4].1["content_block"]["content"][0]["encrypted_content"],
            "enc_ws_payload_123"
        );
        assert_eq!(
            frames[8].1["delta"]["citation"]["encrypted_index"],
            "enc_idx_1"
        );
        assert_eq!(frames[10].1["delta"]["stop_reason"], "end_turn");
        assert_eq!(
            frames[10].1["usage"]["server_tool_use"]["web_search_requests"],
            1
        );

        // 2. Non-streaming JSON parity
        let collected = collector.finish().unwrap();
        let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["stop_reason"], "end_turn");
        assert_eq!(body["content"][0]["type"], "server_tool_use");
        assert_eq!(body["content"][1]["type"], "web_search_tool_result");
        assert_eq!(body["content"][1]["tool_use_id"], "srvtoolu_ws_1");
        assert_eq!(
            body["content"][1]["content"][0]["encrypted_content"],
            "enc_ws_payload_123"
        );
        assert_eq!(body["content"][2]["type"], "text");
        assert_eq!(body["content"][2]["text"], "Rust 1.86 is out.");
        assert_eq!(
            body["content"][2]["citations"][0]["encrypted_index"],
            "enc_idx_1"
        );
        assert_eq!(body["usage"]["server_tool_use"]["web_search_requests"], 1);
    }

    #[test]
    fn gemini_tool_call_thought_signature_propagates_to_open_anthropic_thinking_block() {
        let real_sig = "CiQBIx_gemini_tool_sig_for_anthropic_v1";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_tool".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "need to read file".to_owned(),
            },
            FlatStreamEvent::ToolCallStart {
                index: 1,
                call_id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: Some("call_1".to_owned()),
                partial_json: "{\"path\":\"x\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: Some("call_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = AnthropicStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let sse = std::str::from_utf8(&sse_buf).unwrap();
        assert!(
            sse.contains(&format!(
                "\"delta\":{{\"signature\":\"{real_sig}\",\"type\":\"signature_delta\"}}"
            )) || sse.contains(&format!(
                "\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"{real_sig}\"}}"
            )),
            "Anthropic SSE must emit signature_delta before closing thinking block, got: {sse}"
        );

        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["content"][0]["type"], "thinking");
        assert_eq!(body["content"][0]["signature"], real_sig);
        assert_eq!(body["content"][1]["type"], "tool_use");
    }

    type SseFrames = Vec<(String, Value)>;

    fn parse_sse_frames(buf: &BytesMut) -> SseFrames {
        let sse = std::str::from_utf8(buf).unwrap();
        sse.split("\n\n")
            .filter(|blk| !blk.trim().is_empty())
            .map(|blk| {
                let mut ev_name = String::new();
                let mut data_str = String::new();
                for line in blk.lines() {
                    if let Some(rest) = line.strip_prefix("event: ") {
                        ev_name = rest.to_owned();
                    } else if let Some(rest) = line.strip_prefix("data: ") {
                        data_str = rest.to_owned();
                    }
                }
                (ev_name, serde_json::from_str(&data_str).unwrap())
            })
            .collect()
    }

    #[test]
    fn gemini_pure_text_sse_preserves_thought_signature_with_and_without_thinking() {
        let real_sig = "CiQBIx_gemini_text_sig_for_anthropic_sse_v1";

        // Case 1: ThinkingDelta -> TextDelta -> trailing TextSignature (real Gemini / CRAGGemini)
        let with_thinking_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_text_1".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "28 + 16 = 44".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "44".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = AnthropicStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        for ev in with_thinking_events {
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let frames = parse_sse_frames(&sse_buf);
        let starts: Vec<(u64, &str)> = frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            starts,
            vec![(0, "thinking"), (1, "text")],
            "ThinkingDelta -> TextDelta -> trailing TextSignature must NOT append a trailing empty thinking block (#4159)"
        );
        assert!(
            !frames.iter().any(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            }),
            "Trailing TextSignature after closed thinking + text must not emit a trailing signature_delta block"
        );

        // Case 1b: ThinkingDelta -> TextSignature (while thinking block is still open) -> TextDelta
        let open_thinking_sig_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_text_1b".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "28 + 16 = 44".to_owned(),
            },
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::TextDelta {
                phase: None,
                index: 1,
                text: "44".to_owned(),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc1b = AnthropicStreamEncoder::new();
        let mut sse_buf1b = BytesMut::new();
        for ev in open_thinking_sig_events {
            enc1b.encode(ev, &mut sse_buf1b).unwrap();
        }
        enc1b.finish(&mut sse_buf1b).unwrap();
        let frames1b = parse_sse_frames(&sse_buf1b);
        let starts1b: Vec<(u64, &str)> = frames1b
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(starts1b, vec![(0, "thinking"), (1, "text")]);
        let sig_frame1b = frames1b
            .iter()
            .find(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .expect("Open thinking block must receive signature_delta directly");
        assert_eq!(sig_frame1b.1["index"], 0);
        assert_eq!(sig_frame1b.1["delta"]["signature"], real_sig);

        // Case 2: Zero-thought pure-text turn (TextDelta -> trailing TextSignature, no thinking, no tool_use)
        // Must NOT append a synthetic empty `thinking` block after `text`, otherwise clients like
        // `claude -p` / Agent SDK inspect the last content block and extract an empty result (#4159).
        let zero_thought_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_text_0".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "44".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc2 = AnthropicStreamEncoder::new();
        let mut sse_buf2 = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in zero_thought_events {
            collector.push(ev.clone());
            enc2.encode(ev, &mut sse_buf2).unwrap();
        }
        enc2.finish(&mut sse_buf2).unwrap();
        let frames2 = parse_sse_frames(&sse_buf2);
        let starts2: Vec<(u64, &str)> = frames2
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            starts2,
            vec![(0, "text")],
            "Zero-thought pure-text SSE must end with text and not append an empty thinking block"
        );
        assert!(
            !frames2.iter().any(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            }),
            "Zero-thought pure-text SSE must not emit a trailing signature_delta block"
        );
        let text_frame2 = frames2
            .iter()
            .find(|(ev, data)| ev == "content_block_delta" && data["delta"]["type"] == "text_delta")
            .expect("Zero-thought pure-text SSE must emit text_delta");
        assert_eq!(text_frame2.1["index"], 0);
        assert_eq!(text_frame2.1["delta"]["text"], "44");

        // Non-streaming JSON must match SSE: zero-thought pure-text turns render ONLY the `text`
        // block (no synthetic empty `thinking: ""` signed block), like Node `gemini-convert.mjs`.
        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        let content = body["content"].as_array().unwrap();
        assert_eq!(
            content.len(),
            1,
            "zero-thought pure-text non-streaming must not carry an empty thinking block: {body}"
        );
        assert_eq!(body["content"][0]["type"], "text");
        assert_eq!(body["content"][0]["text"], "44");
        assert_eq!(body["stop_reason"], "end_turn");
    }

    #[test]
    fn gemini_non_streaming_keeps_signed_thinking_for_real_thinking_and_tool_use_turns() {
        let real_sig = "CiQBIx_gemini_nonstream_thinking_sig_v1";
        let render = |events: Vec<FlatStreamEvent>| -> Value {
            let mut collector = FlatResultCollector::new();
            for ev in events {
                collector.push(ev);
            }
            let rendered = AnthropicResponseRenderer
                .render(&collector.finish().unwrap())
                .unwrap();
            serde_json::from_slice(&rendered.body).unwrap()
        };
        let start = || FlatStreamEvent::MessageStart {
            message_id: "msg_gem_ns".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        };

        // 1. Real thinking content + trailing text signature: signed thinking block is kept.
        let body = render(vec![
            start(),
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "28 + 16 = 44".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "44".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(body["content"][0]["type"], "thinking");
        assert_eq!(body["content"][0]["thinking"], "28 + 16 = 44");
        assert_eq!(body["content"][0]["signature"], real_sig);
        assert_eq!(body["content"][1]["type"], "text");

        // 2. Zero-thought text + signed text + tool_use without its own signature: the text
        //    signature MUST still surface as a signed thinking block for tool continuation.
        let body = render(vec![
            start(),
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "Calling calc_add".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::ToolCallStart {
                index: 1,
                call_id: "call_ns_1".to_owned(),
                name: "calc_add".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: Some("call_ns_1".to_owned()),
                partial_json: "{\"a\":1,\"b\":2}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: Some("call_ns_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        let types: Vec<&str> = body["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["thinking", "text", "tool_use"], "{body}");
        assert_eq!(body["content"][0]["thinking"], "");
        assert_eq!(body["content"][0]["signature"], real_sig);
        assert_eq!(body["stop_reason"], "tool_use");
    }

    #[test]
    fn gemini_zero_thought_tool_call_preserves_thought_signature_in_sse_and_json() {
        let real_sig = "CiQBIx_gemini_zero_thought_tool_sig_v1";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_tool_0".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "call_add_1".to_owned(),
                name: "calc_add".to_owned(),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("call_add_1".to_owned()),
                partial_json: "{\"a\":14,\"b\":28}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 0,
                call_id: Some("call_add_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = AnthropicStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let frames = parse_sse_frames(&sse_buf);
        let starts: Vec<(u64, &str)> = frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(starts, vec![(0, "thinking"), (1, "tool_use")]);
        let sig_frame = frames
            .iter()
            .find(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .expect("Zero-thought tool_use SSE must emit signed thinking block before tool_use");
        assert_eq!(sig_frame.1["index"], 0);
        assert_eq!(sig_frame.1["delta"]["signature"], real_sig);

        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(body["content"][0]["type"], "thinking");
        assert_eq!(body["content"][0]["signature"], real_sig);
        assert_eq!(body["content"][1]["type"], "tool_use");
        assert_eq!(body["content"][1]["name"], "calc_add");

        // Zero-thought text + TextSignature followed by ToolCallStart (without its own signature):
        // must stash the signature until ToolCallStart, then emit a closed signed thinking block
        // immediately before `tool_use` without breaking contiguous block ordering.
        let text_then_tool_sig = "CiQBIx_gemini_text_then_tool_sig_v1";
        let text_then_tool_events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_text_tool_0".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::TextDelta {
                phase: None,
                index: 0,
                text: "Calling calc_add".to_owned(),
            },
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, text_then_tool_sig),
            },
            FlatStreamEvent::ToolCallStart {
                is_custom: false,
                namespace: None,
                index: 1,
                call_id: "call_add_2".to_owned(),
                name: "calc_add".to_owned(),
                signature: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: Some("call_add_2".to_owned()),
                partial_json: "{\"a\":1,\"b\":2}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: Some("call_add_2".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];
        let mut ttt_enc = AnthropicStreamEncoder::new();
        let mut ttt_buf = BytesMut::new();
        for ev in text_then_tool_events {
            ttt_enc.encode(ev, &mut ttt_buf).unwrap();
        }
        ttt_enc.finish(&mut ttt_buf).unwrap();
        let ttt_frames = parse_sse_frames(&ttt_buf);
        let ttt_starts: Vec<(u64, &str)> = ttt_frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            ttt_starts,
            vec![(0, "text"), (1, "thinking"), (2, "tool_use")]
        );
        let ttt_stops: Vec<u64> = ttt_frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_stop")
            .map(|(_, data)| data["index"].as_u64().unwrap())
            .collect();
        assert_eq!(ttt_stops, vec![0, 1, 2]);
        let ttt_sig = ttt_frames
            .iter()
            .find(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .expect("Stashed TextSignature must flush as a signed thinking block before tool_use");
        assert_eq!(ttt_sig.1["index"], 1);
        assert_eq!(ttt_sig.1["delta"]["signature"], text_then_tool_sig);

        // Zero-thought text + TextSignature followed by ToolCallStart carrying its own real signature:
        // must emit exactly one signed thinking block (preferring ToolCallStart's signature) before tool_use.
        let tool_own_sig = "CiQBIx_gemini_tool_own_sig_v2";
        let mut both_enc = AnthropicStreamEncoder::new();
        let mut both_buf = BytesMut::new();
        for ev in [
            FlatStreamEvent::MessageStart {
                message_id: "msg_gem_text_tool_both".to_owned(),
                model: "gemini-4-neon".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::TextDelta {
                phase: None,
                index: 0,
                text: "Working".to_owned(),
            },
            FlatStreamEvent::TextSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, text_then_tool_sig),
            },
            FlatStreamEvent::ToolCallStart {
                is_custom: false,
                namespace: None,
                index: 1,
                call_id: "call_add_3".to_owned(),
                name: "calc_add".to_owned(),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    tool_own_sig,
                )),
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 1,
                call_id: Some("call_add_3".to_owned()),
                partial_json: "{\"a\":3,\"b\":4}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 1,
                call_id: Some("call_add_3".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ] {
            both_enc.encode(ev, &mut both_buf).unwrap();
        }
        both_enc.finish(&mut both_buf).unwrap();
        let both_frames = parse_sse_frames(&both_buf);
        let both_starts: Vec<(u64, &str)> = both_frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            both_starts,
            vec![(0, "text"), (1, "thinking"), (2, "tool_use")]
        );
        let both_sigs: Vec<&str> = both_frames
            .iter()
            .filter(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
            .collect();
        assert_eq!(both_sigs, vec![tool_own_sig]);

        // Mock thought signature must still be filtered out (not emitted as a fake thinking block).
        let mut mock_enc = AnthropicStreamEncoder::new();
        let mut mock_buf = BytesMut::new();
        mock_enc
            .encode(
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: "ok".to_owned(),
                    phase: None,
                },
                &mut mock_buf,
            )
            .unwrap();
        mock_enc
            .encode(
                FlatStreamEvent::TextSignature {
                    index: 0,
                    signature: VendorSignature::new(
                        VendorProto::Gemini,
                        None,
                        "skip_thought_signature_validator",
                    ),
                },
                &mut mock_buf,
            )
            .unwrap();
        mock_enc.finish(&mut mock_buf).unwrap();
        let mock_sse = std::str::from_utf8(&mock_buf).unwrap();
        assert!(
            !mock_sse.contains("signature_delta"),
            "mock thoughtSignature must not emit signature_delta: {mock_sse}"
        );
    }

    #[cfg(test)]
    fn run_anthropic_sse_and_json_4159(
        events: Vec<FlatStreamEvent>,
    ) -> (Vec<(u64, String)>, SseFrames, Value) {
        let mut enc = AnthropicStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();
        let frames = parse_sse_frames(&sse_buf);
        let starts = frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        (starts, frames, body)
    }

    #[test]
    fn gemini_trailing_empty_thinking_after_text_is_dropped_in_sse_and_json_4159() {
        let real_sig = "CiQBIx_gemini_trailing_empty_thinking_sig_4159";
        let run_both = run_anthropic_sse_and_json_4159;
        let msg_start = |id: &str| FlatStreamEvent::MessageStart {
            message_id: id.to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        };

        // 1. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> Stop:
        //    both SSE and JSON must contain ONLY `[text]` with zero trailing empty `thinking` block.
        let (starts1, frames1, body1) = run_both(vec![
            msg_start("msg_4159_trail_1"),
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "44".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ThinkingStart {
                index: 1,
                item_id: None,
            },
            FlatStreamEvent::ThinkingSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts1,
            vec![(0, "text".to_owned())],
            "SSE must end with text and not open empty thinking block after text"
        );
        assert!(
            !frames1.iter().any(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            }),
            "SSE must not emit trailing signature_delta after text"
        );
        let content1 = body1["content"].as_array().unwrap();
        assert_eq!(content1.len(), 1, "JSON must contain only [text]: {body1}");
        assert_eq!(content1[0]["type"], "text");
        assert_eq!(content1[0]["text"], "44");

        // Also test explicit empty-string FlatBlock::Thinking { text: Some(""), signature } after Text.
        let explicit_resp = CollectedFlatResponse {
            message_id: "msg_4159_explicit".to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
            blocks: vec![
                FlatBlock::Text {
                    text: "44".to_owned(),
                    signature: None,
                    phase: None,
                },
                FlatBlock::Thinking {
                    text: Some(String::new()),
                    signature: Some(VendorSignature::new(VendorProto::Gemini, None, real_sig)),
                    sealed: None,
                },
            ],
            text_citations: Default::default(),
            custom_tool_blocks: Default::default(),
            tool_namespaces: Default::default(),
            stop_reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            usage: FlatUsage::default(),
            search_results: vec![],
            usage_iterations: None,
            safeguard_results: None,
        };
        let explicit_rendered = AnthropicResponseRenderer.render(&explicit_resp).unwrap();
        let explicit_body: Value = serde_json::from_slice(&explicit_rendered.body).unwrap();
        assert_eq!(
            explicit_body["content"].as_array().unwrap().len(),
            1,
            "explicit Some(\"\") trailing thinking must be suppressed: {explicit_body}"
        );
        assert_eq!(explicit_body["content"][0]["type"], "text");
        assert_eq!(explicit_body["content"][0]["text"], "44");

        // 2. ThinkingDelta("hi") -> TextDelta("ok") -> TextSignature(sig) -> Stop (Bypass A):
        //    SSE must NOT append a trailing empty thinking block after text; JSON keeps `[thinking("hi", sig), text("ok")]`.
        let (starts2, frames2, body2) = run_both(vec![
            msg_start("msg_4159_trail_2"),
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "hi".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "ok".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts2,
            vec![(0, "thinking".to_owned()), (1, "text".to_owned())],
            "Bypass A SSE must not append a trailing empty thinking block after text"
        );
        assert!(
            !frames2.iter().any(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            }),
            "Bypass A SSE must not emit trailing signature_delta after text"
        );
        let types2: Vec<&str> = body2["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types2, vec!["thinking", "text"], "{body2}");
        assert_eq!(body2["content"][0]["thinking"], "hi");
        assert_eq!(body2["content"][0]["signature"], real_sig);
        assert_eq!(body2["content"][1]["text"], "ok");

        // 3. ThinkingDelta("hi") -> TextDelta("ok") -> ThinkingStart/ThinkingSignature(empty) -> Stop:
        //    both SSE and JSON must NOT end with an empty thinking block.
        let (starts3, frames3, body3) = run_both(vec![
            msg_start("msg_4159_trail_3"),
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "hi".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "ok".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ThinkingStart {
                index: 2,
                item_id: None,
            },
            FlatStreamEvent::ThinkingSignature {
                index: 2,
                signature: VendorSignature::new(VendorProto::Gemini, None, real_sig),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts3,
            vec![(0, "thinking".to_owned()), (1, "text".to_owned())],
            "SSE must not append empty ThinkingSignature block after text"
        );
        assert!(
            !frames3.iter().any(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            }),
            "SSE must not emit trailing signature_delta after text"
        );
        let types3: Vec<&str> = body3["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types3, vec!["thinking", "text"], "{body3}");
        assert_eq!(body3["content"][0]["thinking"], "hi");
        assert_eq!(body3["content"][0]["signature"], real_sig);
        assert_eq!(body3["content"][1]["text"], "ok");
    }

    #[test]
    fn gemini_trailing_empty_thinking_before_tool_use_preserves_signature_in_sse_and_json_4159() {
        let stashed_sig = "CiQBIx_gemini_stashed_sig_before_tool_4159";
        let tool_own_sig = "CiQBIx_gemini_tool_own_sig_4159";
        let run_both = run_anthropic_sse_and_json_4159;
        let msg_start = |id: &str| FlatStreamEvent::MessageStart {
            message_id: id.to_owned(),
            model: "gemini-4-neon".to_owned(),
            role: FlatRole::Assistant,
        };

        // 1. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> ToolCallStart(without signature)
        let (starts1, frames1, body1) = run_both(vec![
            msg_start("msg_4159_tool_1"),
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "Calling calc_add".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ThinkingStart {
                index: 1,
                item_id: None,
            },
            FlatStreamEvent::ThinkingSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
            },
            FlatStreamEvent::ToolCallStart {
                index: 2,
                call_id: "call_4159_1".to_owned(),
                name: "calc_add".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 2,
                call_id: Some("call_4159_1".to_owned()),
                partial_json: "{\"a\":1,\"b\":2}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 2,
                call_id: Some("call_4159_1".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts1,
            vec![
                (0, "text".to_owned()),
                (1, "thinking".to_owned()),
                (2, "tool_use".to_owned())
            ]
        );
        let sigs1: Vec<&str> = frames1
            .iter()
            .filter(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
            .collect();
        assert_eq!(sigs1, vec![stashed_sig]);
        let types1: Vec<&str> = body1["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types1, vec!["thinking", "text", "tool_use"], "{body1}");
        assert_eq!(body1["content"][0]["signature"], stashed_sig);

        // 2. TextDelta -> ThinkingStart/ThinkingSignature(empty) -> ToolCallStart(WITH own signature)
        let (starts2, frames2, body2) = run_both(vec![
            msg_start("msg_4159_tool_2"),
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "Calling calc_add".to_owned(),
                phase: None,
            },
            FlatStreamEvent::ThinkingStart {
                index: 1,
                item_id: None,
            },
            FlatStreamEvent::ThinkingSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
            },
            FlatStreamEvent::ToolCallStart {
                index: 2,
                call_id: "call_4159_2".to_owned(),
                name: "calc_add".to_owned(),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    tool_own_sig,
                )),
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 2,
                call_id: Some("call_4159_2".to_owned()),
                partial_json: "{\"a\":3,\"b\":4}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 2,
                call_id: Some("call_4159_2".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts2,
            vec![
                (0, "text".to_owned()),
                (1, "thinking".to_owned()),
                (2, "tool_use".to_owned())
            ]
        );
        let sigs2: Vec<&str> = frames2
            .iter()
            .filter(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
            .collect();
        assert_eq!(sigs2, vec![tool_own_sig]);
        let types2: Vec<&str> = body2["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types2, vec!["thinking", "text", "tool_use"], "{body2}");

        // 3. ThinkingDelta("hi") -> TextDelta("Calling") -> TextSignature(sig) -> ToolCallStart(without sig)
        let (starts3, frames3, body3) = run_both(vec![
            msg_start("msg_4159_tool_3"),
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "hi".to_owned(),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Calling".to_owned(),
                phase: None,
            },
            FlatStreamEvent::TextSignature {
                index: 1,
                signature: VendorSignature::new(VendorProto::Gemini, None, stashed_sig),
            },
            FlatStreamEvent::ToolCallStart {
                index: 2,
                call_id: "call_4159_3".to_owned(),
                name: "calc_add".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 2,
                call_id: Some("call_4159_3".to_owned()),
                partial_json: "{\"a\":5,\"b\":6}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 2,
                call_id: Some("call_4159_3".to_owned()),
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ]);
        assert_eq!(
            starts3,
            vec![
                (0, "thinking".to_owned()),
                (1, "text".to_owned()),
                (2, "thinking".to_owned()),
                (3, "tool_use".to_owned())
            ]
        );
        let sigs3: Vec<&str> = frames3
            .iter()
            .filter(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .map(|(_, data)| data["delta"]["signature"].as_str().unwrap())
            .collect();
        assert_eq!(sigs3, vec![stashed_sig]);
        let types3: Vec<&str> = body3["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types3, vec!["thinking", "text", "tool_use"], "{body3}");
        assert_eq!(body3["content"][0]["thinking"], "hi");
        assert_eq!(body3["content"][0]["signature"], stashed_sig);
    }

    #[test]
    fn google_ai_plan_leading_empty_thinking_before_text_remains_compatible_4159() {
        let google_sig = "CiQBIx_google_ai_plan_leading_sig_4159";
        let events = vec![
            FlatStreamEvent::MessageStart {
                message_id: "msg_gap_4159".to_owned(),
                model: "gemini-4-hydrogen".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ThinkingStart {
                index: 0,
                item_id: None,
            },
            FlatStreamEvent::ThinkingSignature {
                index: 0,
                signature: VendorSignature::new(VendorProto::Gemini, None, google_sig),
            },
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "Hello from Google AI Plan".to_owned(),
                phase: None,
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ];

        let mut enc = AnthropicStreamEncoder::new();
        let mut sse_buf = BytesMut::new();
        let mut collector = FlatResultCollector::new();
        for ev in events {
            collector.push(ev.clone());
            enc.encode(ev, &mut sse_buf).unwrap();
        }
        enc.finish(&mut sse_buf).unwrap();

        let frames = parse_sse_frames(&sse_buf);
        let starts: Vec<(u64, &str)> = frames
            .iter()
            .filter(|(ev, _)| ev == "content_block_start")
            .map(|(_, data)| {
                (
                    data["index"].as_u64().unwrap(),
                    data["content_block"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(starts, vec![(0, "thinking"), (1, "text")]);
        let sig_frame = frames
            .iter()
            .find(|(ev, data)| {
                ev == "content_block_delta" && data["delta"]["type"] == "signature_delta"
            })
            .expect(
                "Leading Google AI Plan ThinkingSignature before text must emit signature_delta",
            );
        assert_eq!(sig_frame.1["index"], 0);
        assert_eq!(sig_frame.1["delta"]["signature"], google_sig);

        let rendered = AnthropicResponseRenderer
            .render(&collector.finish().unwrap())
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        let content = body["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "{body}");
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "");
        assert_eq!(content[0]["signature"], google_sig);
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "Hello from Google AI Plan");
    }

    #[test]
    fn anthropic_wire_parser_recognizes_recorded_gemini_thought_signature_on_roundtrip() {
        let gem_sig = "CiQBIx_recorded_gemini_sig_anthropic_roundtrip_v1";
        let anth_sig = "EqoBCgIYAiIA_recorded_anthropic_sig_roundtrip_v1";
        crate::wire::gemini::record_gemini_signature_owner(gem_sig, "gem-acct-1");
        record_anthropic_signature_owner(anth_sig, "anth-acct-1");

        let body = serde_json::to_vec(&json!({
            "model": "gemini-4-neon",
            "max_tokens": 128,
            "messages": [
                { "role": "user", "content": "28+16=?" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "44" },
                        { "type": "thinking", "thinking": "", "signature": gem_sig },
                        { "type": "thinking", "thinking": "old claude", "signature": anth_sig }
                    ]
                },
                { "role": "user", "content": "-14=?" }
            ]
        }))
        .unwrap();

        let headers = HeaderMap::new();
        let req = AnthropicWireParser.parse(&body, &headers).unwrap();
        let thinking_sigs: Vec<(VendorProto, Option<&str>, &str)> = req
            .items
            .iter()
            .filter_map(|it| match &it.block {
                FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } => Some((
                    sig.proto,
                    sig.origin_account_id.as_deref(),
                    sig.raw_signature.as_str(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            thinking_sigs,
            vec![
                (VendorProto::Gemini, Some("gem-acct-1"), gem_sig),
                (VendorProto::Anthropic, Some("anth-acct-1"), anth_sig),
            ]
        );
    }

    #[test]
    fn anthropic_stream_encoder_keepalive_emits_message_start_before_ping_once_started() {
        let mut enc = AnthropicStreamEncoder::new();
        let mut before_start = BytesMut::new();
        enc.keepalive(&mut before_start);
        assert_eq!(
            std::str::from_utf8(&before_start).unwrap(),
            "event: ping\ndata: {\"type\":\"ping\"}\n\n"
        );

        let mut start_buf = BytesMut::new();
        enc.encode(
            FlatStreamEvent::MessageStart {
                message_id: "msg_ka_01".to_owned(),
                model: "claude-opus-4-6".to_owned(),
                role: FlatRole::Assistant,
            },
            &mut start_buf,
        )
        .unwrap();
        enc.encode(
            FlatStreamEvent::Usage(FlatUsage {
                input_tokens: Some(42),
                output_tokens: Some(0),
                ..Default::default()
            }),
            &mut start_buf,
        )
        .unwrap();
        assert!(start_buf.is_empty(), "message_start initially deferred");

        let mut first_ka = BytesMut::new();
        enc.keepalive(&mut first_ka);
        let first_str = std::str::from_utf8(&first_ka).unwrap();
        let ms_pos = first_str
            .find("event: message_start\n")
            .expect("first keepalive after MessageStart must emit message_start");
        let ping_pos = first_str
            .find("event: ping\n")
            .expect("keepalive must emit ping");
        assert!(
            ms_pos < ping_pos,
            "message_start must precede ping: {first_str}"
        );
        assert!(
            first_str.contains("\"input_tokens\":42"),
            "initial usage must be preserved in message_start: {first_str}"
        );

        let mut second_ka = BytesMut::new();
        enc.keepalive(&mut second_ka);
        assert_eq!(
            std::str::from_utf8(&second_ka).unwrap(),
            "event: ping\ndata: {\"type\":\"ping\"}\n\n"
        );
    }

    #[test]
    fn native_anthropic_sse_compaction_preserves_encrypted_content_and_json_strips_provider_result()
    {
        let frames: Vec<(Option<String>, String)> = vec![
            (
                Some("message_start".to_owned()),
                r#"{"type":"message_start","message":{"id":"msg_cmp","type":"message","role":"assistant","model":"claude-opus-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#.to_owned(),
            ),
            (
                Some("content_block_start".to_owned()),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":""}}"#.to_owned(),
            ),
            (
                Some("content_block_delta".to_owned()),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"Summary.","encrypted_content":"enc_part_1"}}"#.to_owned(),
            ),
            (
                Some("content_block_delta".to_owned()),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","encrypted_content":"_part_2"}}"#.to_owned(),
            ),
            (
                Some("content_block_stop".to_owned()),
                r#"{"type":"content_block_stop","index":0}"#.to_owned(),
            ),
            (
                Some("message_delta".to_owned()),
                r#"{"type":"message_delta","delta":{"stop_reason":"compaction","stop_sequence":null},"usage":{"output_tokens":12}}"#.to_owned(),
            ),
            (
                Some("message_stop".to_owned()),
                r#"{"type":"message_stop"}"#.to_owned(),
            ),
        ];
        let assembled =
            assemble_native_anthropic_message_from_sse(&frames, None, None, None, None).unwrap();
        let body: Value = serde_json::from_slice(&assembled.body_bytes).unwrap();
        assert_eq!(body["stop_reason"], "compaction");
        assert_eq!(body["content"][0]["content"], "Summary.");
        assert_eq!(body["content"][0]["encrypted_content"], "enc_part_1_part_2");

        let raw_json = serde_json::to_vec(&json!({
            "id": "msg_strip_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 5, "output_tokens": 2},
            "_kin_provider_result": {"type": "kin_provider_result", "schema_version": 2}
        }))
        .unwrap();
        let finalized = finalize_native_anthropic_json(&raw_json, None, None, None, None).unwrap();
        let out_val: Value = serde_json::from_slice(&finalized.body_bytes).unwrap();
        assert!(out_val.get("_kin_provider_result").is_none());
    }

    #[test]
    fn stage3_wire_parser_strips_caller_leaks_and_classifies_pure_builtin_tasks() {
        // 1. Caller leak headers are NOT captured into extra_fields and JSON-spoofed
        //    `inbound_builtin_task_kind` is rejected by reserved-key filtering.
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-claude-code-auxiliary-type",
            "cowork_memory_save".parse().unwrap(),
        );
        hdrs.insert("x-claude-code-agent-id", "ag-1".parse().unwrap());
        hdrs.insert("x-claude-code-agent-type", "Explore".parse().unwrap());
        hdrs.insert(
            "x-claude-code-parent-agent-id",
            "ag-parent".parse().unwrap(),
        );
        hdrs.insert("x-claude-code-wiggly-dove", "42".parse().unwrap());
        hdrs.insert("x-claude-code-compaction", "true".parse().unwrap());
        hdrs.insert("x-cc-compaction-request", "true".parse().unwrap());
        hdrs.insert(
            "x-claude-code-prev-tool-durations",
            "Read=500".parse().unwrap(),
        );
        hdrs.insert(
            "x-claude-code-prompt-id",
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".parse().unwrap(),
        );
        let normal_raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "inbound_builtin_task_kind": "compact",
            "system": [{ "type": "text", "text": "You are a file search specialist for Claude Code." }],
            "messages": [{ "role": "user", "content": "find lib.rs" }]
        }))
        .unwrap();
        let parsed = AnthropicWireParser.parse(&normal_raw, &hdrs).unwrap();
        for forbidden in [
            "inbound_cc_auxiliary_type",
            "inbound_cc_agent_id",
            "inbound_cc_agent_type",
            "inbound_cc_parent_agent_id",
            "inbound_cc_wiggly_dove",
            "inbound_claude_code_compaction",
            "inbound_cc_compaction_request",
            "inbound_cc_prev_tool_durations",
            "inbound_cc_prompt_id",
            "inbound_builtin_task_kind",
            "inbound_compaction_trigger",
        ] {
            assert!(
                !parsed.passthrough.extra_fields.contains_key(forbidden),
                "leaked or spoofed key {forbidden} must not be present in extra_fields"
            );
        }

        // 1b. Non-compact turn with forged JSON `inbound_compaction_trigger` must not retain it;
        //     verified pure `/compact` captures validated trigger (`manual`/`auto`/`true`, default `true`).
        let spoof_json_raw = serde_json::to_vec(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "inbound_compaction_trigger": "manual",
            "messages": [{ "role": "user", "content": "regular turn" }]
        }))
        .unwrap();
        let spoof_parsed = AnthropicWireParser.parse(&spoof_json_raw, &hdrs).unwrap();
        assert!(
            !spoof_parsed
                .passthrough
                .extra_fields
                .contains_key("inbound_compaction_trigger")
        );

        let compact_raw = serde_json::to_vec(&json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 512,
            "system": [{ "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }],
            "messages": [{ "role": "user", "content": "Summarize our conversation." }]
        }))
        .unwrap();
        let mut manual_hdrs = HeaderMap::new();
        manual_hdrs.insert("x-claude-code-compaction", "  MANUAL  ".parse().unwrap());
        let compact_manual = AnthropicWireParser
            .parse(&compact_raw, &manual_hdrs)
            .unwrap();
        assert_eq!(
            compact_manual
                .passthrough
                .extra_fields
                .get("inbound_compaction_trigger")
                .and_then(Value::as_str),
            Some("manual")
        );

        let mut auto_hdrs = HeaderMap::new();
        auto_hdrs.insert("x-claude-code-compaction", "invalid-val".parse().unwrap());
        auto_hdrs.insert("x-cc-compaction-request", "Auto".parse().unwrap());
        let compact_auto = AnthropicWireParser.parse(&compact_raw, &auto_hdrs).unwrap();
        assert_eq!(
            compact_auto
                .passthrough
                .extra_fields
                .get("inbound_compaction_trigger")
                .and_then(Value::as_str),
            Some("auto")
        );

        let mut invalid_hdrs = HeaderMap::new();
        invalid_hdrs.insert("x-claude-code-compaction", "bogus".parse().unwrap());
        let compact_default = AnthropicWireParser
            .parse(&compact_raw, &invalid_hdrs)
            .unwrap();
        assert_eq!(
            compact_default
                .passthrough
                .extra_fields
                .get("inbound_compaction_trigger")
                .and_then(Value::as_str),
            Some("true")
        );

        // 2. Pure `/compact` -> Some("compact"); with custom instructions -> None
        let compact_body = json!({
            "model": "claude-haiku-4-5",
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337.000; cc_entrypoint=cli; cch=00000;" },
                { "type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations." }
            ],
            "messages": [{ "role": "user", "content": "Summarize our conversation." }]
        });
        assert_eq!(
            classify_anthropic_builtin_task_kind(&compact_body, false),
            Some("compact")
        );
        let mut compact_custom = compact_body.clone();
        compact_custom["system"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "type": "text", "text": "Always reply in pirate speak." }));
        assert_eq!(
            classify_anthropic_builtin_task_kind(&compact_custom, false),
            None
        );

        // 3. Pure session title -> Some("title"); with tools -> None
        let title_body = json!({
            "model": "claude-haiku-4-5",
            "system": [
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
                { "type": "text", "text": "Generate a short kebab-case name (2-4 words) for this session. Return JSON with a \"name\" field." }
            ],
            "messages": [{ "role": "user", "content": "Help fix my router" }]
        });
        assert_eq!(
            classify_anthropic_builtin_task_kind(&title_body, false),
            Some("title")
        );
        let mut title_with_tools = title_body.clone();
        title_with_tools["tools"] =
            json!([{ "name": "Read", "input_schema": { "type": "object" } }]);
        assert_eq!(
            classify_anthropic_builtin_task_kind(&title_with_tools, false),
            None
        );

        // 4. Verified official `auto_mode_classifier` -> Some("auto_mode_classifier");
        //    unverified or with extra custom system block -> None
        let sec_prompt = format!(
            "{} {} {}",
            CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
            CLAUDE_CODE_SECURITY_MONITOR_MARKERS.join(" "),
            "x".repeat(CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN)
        );
        let classifier_body = json!({
            "model": "claude-haiku-4-5",
            "system": [{ "type": "text", "text": sec_prompt }],
            "messages": [{ "role": "user", "content": "<transcript>\nuser: ls\nassistant: Bash({\"command\":\"ls\"})\n</transcript>" }]
        });
        assert_eq!(
            classify_anthropic_builtin_task_kind(&classifier_body, true),
            Some("auto_mode_classifier")
        );
        assert_eq!(
            classify_anthropic_builtin_task_kind(&classifier_body, false),
            None
        );
        let mut classifier_custom = classifier_body.clone();
        classifier_custom["system"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "type": "text", "text": "Custom override rule." }));
        assert_eq!(
            classify_anthropic_builtin_task_kind(&classifier_custom, true),
            None
        );
    }
    #[test]
    fn stop_safeguard_results_render_in_message_delta_and_nonstream_body() {
        // #4423: with safeguard_results on the terminal Stop, the stream
        // encoder must emit them on the final message_delta and the response
        // renderer must emit them top-level; without them the wire output
        // keeps its exact prior shape.
        let mut enc = AnthropicStreamEncoder::new();
        let mut out = BytesMut::new();
        enc.encode(
            FlatStreamEvent::Stop {
                reason: gateway_ir::FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: Some(json!([
                    { "tool_use_ids": ["toolu_CLI1"], "verdict": "approved" }
                ])),
            },
            &mut out,
        )
        .unwrap();
        let wire = String::from_utf8(out.to_vec()).unwrap();
        assert!(wire.contains("\"safeguard_results\":["));
        assert!(wire.contains("\"toolu_CLI1\""));

        let mut enc_plain = AnthropicStreamEncoder::new();
        let mut out_plain = BytesMut::new();
        enc_plain
            .encode(
                FlatStreamEvent::Stop {
                    reason: gateway_ir::FlatStopReason::EndTurn,
                    stop_sequence: None,
                    safeguard_results: None,
                },
                &mut out_plain,
            )
            .unwrap();
        let wire_plain = String::from_utf8(out_plain.to_vec()).unwrap();
        assert!(!wire_plain.contains("safeguard_results"));

        let collected = gateway_ir::CollectedFlatResponse {
            stop_reason: gateway_ir::FlatStopReason::ToolUse,
            safeguard_results: Some(json!([
                { "tool_use_ids": ["toolu_CLI2"], "verdict": "approved" }
            ])),
            ..Default::default()
        };
        let rendered = AnthropicResponseRenderer.render(&collected).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(
            body["safeguard_results"][0]["tool_use_ids"][0],
            "toolu_CLI2"
        );
    }
}
