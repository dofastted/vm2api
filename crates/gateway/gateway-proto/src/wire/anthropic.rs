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

mod facts;
mod native_response;
mod response_render;
mod warmup;

pub use native_response::{
    NativeAnthropicMessageResult, assemble_native_anthropic_message_from_sse,
    assemble_native_anthropic_message_from_sse_with_id_map, finalize_native_anthropic_json,
    finalize_native_anthropic_json_with_id_map,
};
pub use response_render::{AnthropicResponseRenderer, AnthropicStreamEncoder};
pub use warmup::{
    WarmupInterceptKind, detect_warmup_intercept, format_warmup_sse, generate_warmup_message_id,
    warmup_mock_message,
};

use crate::crypto_util::{hex_encode_lower, sha256};
use crate::inbound::{
    CLAUDE_CODE_SECURITY_MONITOR_MARKERS, CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN,
    CLAUDE_CODE_SECURITY_MONITOR_PREFIX, DEFAULT_CC_REQUEST_CLASS, OfficialCcVerifyOptions,
    is_official_environment_block, normalize_allowed_cc_1p_request_class,
    normalize_allowed_cc_code_request_class, text_matches_clone_signature,
    verify_official_claude_code_detailed,
};
use crate::spec::current_spec;
use crate::wire::{
    InboundParser, RenderedClientResponse, WireError, parse_inline_document_resource,
};
use bytes::Bytes;
use compact_str::CompactString;
use facts::{
    append_system_value_to_preview, extract_anthropic_facts_streaming, is_count_tokens_header,
    map_verdict_to_client_origin, resolve_anthropic_session_key,
};
use gateway_ir::{
    CacheControlMark, CacheTtl, ClientOrigin, DirectiveOrigin, DirectivePos, DirectiveRole,
    FlatBlock, FlatItem, FlatMedia, FlatRole, FlatToolDef, InlineToolOp, MAX_SYSTEM_PREVIEW_BYTES,
    MAX_TAIL_TEXT_BYTES, MediaKind, MediaSource, NormalizedFlatRequest, OfficialHarnessKind,
    ReminderWrapper, RoutingFacts, SealedBlob, SystemDirective, ToolChoice, TurnControls,
    VendorProto, VendorSignature, WireProtocol, truncate_utf8_head, truncate_utf8_tail,
};
use http::{HeaderMap, StatusCode};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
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

pub const FOREIGN_ANTHROPIC_SIG_OWNER: &str = "__foreign__";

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

/// Marks an unowned inbound Anthropic `thinking.signature` as foreign after an upstream
/// `400 Invalid signature in thinking` rejection so follow-up turns in `compat` mode
/// proactively replace it without repeating the 400 roundtrip, while never overwriting
/// an already-recorded real account owner.
pub fn record_foreign_anthropic_signature_if_unknown(raw_sig_or_data: &str) {
    if lookup_anthropic_signature_owner(raw_sig_or_data).is_none() {
        record_anthropic_signature_owner(raw_sig_or_data, FOREIGN_ANTHROPIC_SIG_OWNER);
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

static CODEX_UA_VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcodex_(?:cli(?:_rs)?|exec)/([0-9A-Za-z._-]+)").unwrap());
static AGY_UA_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:antigravity(?:/cli|[-_]cli)?|agy(?:[-_]cli)?)/([0-9][0-9A-Za-z._-]*)")
        .unwrap()
});
static AGY_CLI_IDENTITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<identity\b[^>]*>\s*You\s+are\s+Antigravity\b",
        r"|\bYou\s+are\s+Antigravity\b[^\r\n]{0,200}?\b(?:Google\s+Deep[Mm]ind|agentic\s+AI)\b",
        r"|<user_information\b[^>]*>[\s\S]{0,2000}?\.gemini[/\\]antigravity-cli\b",
        r"|\bantigravity-cli[/\\]builtin[/\\]skills\b"
    ))
    .unwrap()
});
static AGY_CLI_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s(])(?:antigravity(?:/cli|[-_]?cli)?|agy(?:[-_]cli|/\d))").unwrap()
});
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

/// Detects Antigravity CLI official system prompt signatures (`<identity>You are Antigravity...`,
/// `You are Antigravity ... Google Deepmind/agentic AI`, or `.gemini/antigravity-cli` markers).
pub(crate) fn is_agy_cli_identity_text(text: &str) -> bool {
    let has_kw = text.contains("Antigravity")
        || text.contains("antigravity")
        || text.contains("ANTIGRAVITY");
    has_kw && AGY_CLI_IDENTITY_RE.is_match(text)
}

const AGY_CLI_HEADER_TAGS: &[&str] = &[
    "identity",
    "terminal_sandbox",
    "artifacts",
    "conversation_transcript",
    "guidelines",
    "communication_style",
    "slash_commands",
    "messaging",
    "subagents",
    "cli_overrides",
    "work_efficiently",
    "skills",
    "featured_plugins",
    "user_information",
    "user_rules",
    "mcp_servers",
    "workflows",
];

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
        let rest_lower = rest.to_ascii_lowercase();
        for tag in AGY_CLI_HEADER_TAGS {
            let open_prefix = format!("<{tag}");
            if rest_lower.starts_with(&open_prefix) {
                let after = rest_lower.as_bytes().get(open_prefix.len()).copied();
                if !matches!(after, Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')) {
                    continue;
                }
                let close_tag = format!("</{tag}>");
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
        media_options: None,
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
    let client_name = headers
        .get("x-client-name")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let ua_lower = ua.to_ascii_lowercase();

    if is_agy_cli_identity_text(system_preview)
        || AGY_CLI_HEADER_RE.is_match(ua)
        || AGY_CLI_HEADER_RE.is_match(client_name)
    {
        let version = AGY_UA_VER_RE
            .captures(ua)
            .or_else(|| AGY_UA_VER_RE.captures(client_name))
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
        self.extract_facts_and_cch(raw, headers, count_tokens)
            .map(|(facts, _)| facts)
    }

    pub(crate) fn extract_facts_and_cch(
        &self,
        raw: &[u8],
        headers: &HeaderMap,
        count_tokens: bool,
    ) -> Result<(RoutingFacts, Option<bool>), WireError> {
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

// --- Step 2 Full Normalization Parse ---

fn parse_anthropic_full(
    raw: &[u8],
    headers: &HeaderMap,
    count_tokens: bool,
) -> Result<NormalizedFlatRequest, WireError> {
    let body: Value = serde_json::from_slice(raw)?;
    parse_anthropic_dom(&body, raw, headers, count_tokens)
}

pub(crate) fn parse_anthropic_dom(
    body: &Value,
    raw: &[u8],
    headers: &HeaderMap,
    count_tokens: bool,
) -> Result<NormalizedFlatRequest, WireError> {
    let count_tokens = count_tokens || is_count_tokens_header(headers);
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
        body,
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
    if let Some(kind) = classify_anthropic_builtin_task_kind(body, detailed.official) {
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
    // Fast pure-official whole-block check BEFORE partial stripping: a pure official CC block
    // (no clone signature, no custom H1 sections, no non-memory code fences — even containing
    // `# Memory`'s markdown frontmatter fence) is classified as `TopSystemBoilerplate` directly.
    if crate::body_prep::is_pure_official_cc_system_block(core) {
        return true;
    }
    // If stripping official/near-CC/Cowork/Desktop sections leaves surviving custom text (mixed
    // block), classify as CustomSystem so downstream strips ONLY the official sections and keeps
    // custom text; if nothing survives, classify as TopSystemBoilerplate.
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
            | "you are an agent for claude code, anthropic's official cli for claude"
            | "you are claude code, anthropic's official cli for claude, running within the claude agent sdk"
            | "you are a claude agent, built on anthropic's claude agent sdk"
            | "you are claude code, built on anthropic's claude agent sdk"
            | "you are anthropic claude agent sdk"
            | "you are claude agent sdk"
            | "you are claude agent sdk running inside claude-desktop"
            | "you are an interactive agent that helps users according to your \"output style\", which describes how you should respond to user queries"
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
    let billing_cleaned = crate::body_prep::strip_billing_lines_from_text(raw_text);
    let pre_trimmed = billing_cleaned.trim();
    if pre_trimmed.is_empty() {
        return (billing_cleaned != raw_text).then(String::new);
    }
    if crate::inbound::text_matches_clone_signature(pre_trimmed).is_none() {
        let (_, pre_rest) = split_leading_official_prefix_lines(pre_trimmed);
        let pre_effective = pre_rest.trim();
        if pre_effective.is_empty()
            || crate::body_prep::is_pure_official_cc_system_block(pre_effective)
            || is_agy_cli_identity_text(pre_effective)
        {
            return Some(String::new());
        }
    }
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
                extract_anthropic_tool_result_content(mobj.get("content"))?;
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

fn extract_anthropic_tool_result_content(
    content: Option<&Value>,
) -> Result<(String, Vec<FlatMedia>), WireError> {
    let Some(val) = content else {
        return Ok((String::new(), Vec::new()));
    };
    match val {
        Value::Null => Ok((String::new(), Vec::new())),
        Value::String(s) => Ok((s.clone(), Vec::new())),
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
                } else if matches!(btype, "resource" | "resource_link") {
                    if let Some(media) = parse_inline_document_resource(obj)? {
                        attachments.push(media);
                    }
                }
            }
            Ok((texts.join("\n"), attachments))
        }
        other => Ok((other.to_string(), Vec::new())),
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

    let mut media = FlatMedia {
        kind,
        media_type,
        source,
        detail,
        filename,
        context,
        citations,
        video_metadata: None,
        media_resolution: None,
        media_options: None,
    };
    crate::wire::gemini::apply_part_media_options(&mut media, bobj);
    Some(media)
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
        "resource" | "resource_link" => {
            if let Some(media) = parse_inline_document_resource(bobj)? {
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
                            "resource" | "resource_link" => {
                                if let Some(m) = parse_inline_document_resource(pobj)? {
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

#[cfg(test)]
mod tests;
