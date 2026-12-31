//! Core normalized flat request model (`NormalizedFlatRequest`, `SystemDirective`,
//! `FlatItem`, `FlatBlock`, `SealedBlob`, `VendorSignature`, and tool/generation types).

use crate::facts::RoutingFacts;
use compact_str::CompactString;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use thiserror::Error;

/// CC `2.1.337` `CLAUDE.md` override preamble (`MHi`) used when wrapping third-party
/// custom system instructions into `messages[0].content[0]`.
pub const CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE: &str = "Codebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.";

static ID_SYSTEM_REMINDER_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)^<system-reminder\s+id="([0-9a-f]{16,32})">"#).unwrap());

static ID_SYSTEM_REMINDER_CLOSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)^</system-reminder\s+id="([0-9a-f]{16,32})">"#).unwrap());

static PASTED_CONTENT_PAIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<pasted_content\s+id="([0-9a-f]{4,32})">.*?</pasted_content(?:\s+id="[0-9a-f]{4,32}")?>"#)
        .unwrap()
});

#[derive(Debug, Error, Eq, PartialEq)]
pub enum IrError {
    #[error("invalid flat request: {0}")]
    InvalidRequest(String),
    #[error("truncated stream: {0}")]
    TruncatedStream(String),
    #[error("stream error ({code}, status {status}): {message}")]
    StreamError {
        code: CompactString,
        message: String,
        status: u16,
    },
}

/// Prompt cache TTL (`5m`, `1h`, or `Omitted` for bare `{"type":"ephemeral"}`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMin,
    #[default]
    #[serde(rename = "1h")]
    OneHour,
    /// Bare `{"type":"ephemeral"}` without an explicit `ttl` field: inherits slot/route default TTL.
    #[serde(rename = "ephemeral")]
    Omitted,
}

impl CacheTtl {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMin | Self::Omitted => "5m",
            Self::OneHour => "1h",
        }
    }

    /// Resolves this breakpoint TTL against the effective route/slot default TTL:
    /// explicit `5m` stays `5m`; `default_ttl == FiveMin` caps all breakpoints to `5m`;
    /// omitted TTL (`CacheTtl::Omitted`) inherits `default_ttl` (`1h` when allowed).
    pub fn resolve_with_default(self, default_ttl: Self) -> Self {
        let fallback = match default_ttl {
            Self::FiveMin => Self::FiveMin,
            Self::OneHour | Self::Omitted => Self::OneHour,
        };
        if fallback == Self::FiveMin {
            Self::FiveMin
        } else {
            match self {
                Self::FiveMin => Self::FiveMin,
                Self::OneHour => Self::OneHour,
                Self::Omitted => fallback,
            }
        }
    }
}

/// Structured Anthropic-style `cache_control` metadata attached to directives, blocks, or tools.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CacheControlMark {
    pub ttl: Option<CacheTtl>,
    /// Optional cache scope (e.g. `"global"`). Only official top-level `system` blocks may
    /// retain `"global"`; relocated/non-top blocks have `"global"` stripped in `after_parse` (#3084).
    pub scope: Option<CompactString>,
}

impl CacheControlMark {
    pub fn ephemeral(ttl: CacheTtl) -> Self {
        Self {
            ttl: Some(ttl),
            scope: None,
        }
    }

    pub fn global_one_hour() -> Self {
        Self {
            ttl: Some(CacheTtl::OneHour),
            scope: Some(CompactString::const_new("global")),
        }
    }

    pub fn strip_global_scope(&mut self) -> bool {
        if self
            .scope
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("global"))
        {
            self.scope = None;
            true
        } else {
            false
        }
    }
}

/// Specific official harness boilerplate classification so `CcNativeBuilder` and
/// `GeminiWafPreSanitizer` can strip exact templates without false positives.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficialHarnessKind {
    /// CC `system[0..3]` fixed billing header / SDK identity / `# Harness` / model guidance.
    TopSystemBoilerplate,
    /// CC `2.1.337` `messages[1]` (`role: "system"`) `# Environment` block.
    OfficialEnvBlock,
    /// CC `messages[0]` official commit/PR attribution block.
    OfficialAttributionBlock,
    /// Antigravity CLI `<identity> You are Antigravity...` prompt block.
    AgyCliIdentity,
}

/// Provenance of a flattened system or developer directive.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectiveOrigin {
    OfficialHarness(OfficialHarnessKind),
    CustomSystem,
    MidTurnContext,
}

/// Original wire role of a system directive (`system` vs `developer`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectiveRole {
    #[default]
    System,
    Developer,
}

/// Anchored position of a `SystemDirective` relative to `NormalizedFlatRequest::items`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectivePos {
    /// Appears before the first `Assistant` turn (eligible for top-level / `messages[0]` placement).
    #[default]
    Leading,
    /// Appears mid-conversation immediately after `items[idx]` (never hoisted to leading prefix).
    AfterItem(usize),
}

/// Wrapper envelope observed on an inbound reminder/system directive (CC `2.1.337` compatible).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderWrapper {
    #[default]
    Plain,
    /// Classic `<system-reminder>...</system-reminder>`.
    BareSystemReminder,
    /// CC `2.1.337` paired hex ID `<system-reminder id="<16..32hex>">...</system-reminder id="<same>">`.
    IdSystemReminder(String),
}

impl ReminderWrapper {
    /// Detects whether `raw` is already wrapped in `<system-reminder>` or
    /// `<system-reminder id="<16..32hex>">...</system-reminder id="<same>">` and returns
    /// `(detected_wrapper, inner_text)`.
    ///
    /// Preserves idempotency so wrapped blocks are never double-wrapped.
    pub fn detect_and_unwrap(raw: &str) -> (Self, &str) {
        let trimmed = raw.trim();
        if let Some(body_after_open) = trimmed.strip_prefix("<system-reminder>") {
            if let Some(inner) = body_after_open.strip_suffix("</system-reminder>") {
                if outer_reminder_stays_open(inner) {
                    return (
                        Self::BareSystemReminder,
                        inner
                            .strip_prefix('\n')
                            .unwrap_or(inner)
                            .strip_suffix('\n')
                            .unwrap_or(inner),
                    );
                }
            }
        }
        if let Some(caps) = ID_SYSTEM_REMINDER_OPEN_RE.captures(trimmed) {
            let full_open = caps.get(0).unwrap().as_str();
            let hex_id = &caps[1];
            let expected_close = format!("</system-reminder id=\"{hex_id}\">");
            if let Some(inner) = trimmed[full_open.len()..].strip_suffix(&expected_close) {
                if outer_reminder_stays_open(inner) {
                    let inner = inner.strip_prefix('\n').unwrap_or(inner);
                    let inner = inner.strip_suffix('\n').unwrap_or(inner);
                    return (Self::IdSystemReminder(hex_id.to_owned()), inner);
                }
            }
        }
        (Self::Plain, raw)
    }

    /// Finds the byte offset right after a leading balanced `<system-reminder...>` envelope
    /// (allowing arbitrary valid nested `<system-reminder>` tags inside).
    pub fn find_leading_balanced_reminder_end(s: &str) -> Option<usize> {
        let trimmed_start = s.trim_start();
        let ws_len = s.len() - trimmed_start.len();
        let (open_len, outer_id): (usize, Option<&str>) =
            if trimmed_start.starts_with("<system-reminder>") {
                ("<system-reminder>".len(), None)
            } else if let Some(caps) = ID_SYSTEM_REMINDER_OPEN_RE.captures(trimmed_start) {
                let full_open = caps.get(0).unwrap().as_str();
                (full_open.len(), Some(caps.get(1).unwrap().as_str()))
            } else {
                return None;
            };

        let bytes = trimmed_start.as_bytes();
        let mut depth = 1usize;
        let mut i = open_len;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                let rest = &trimmed_start[i..];
                if rest.starts_with("<system-reminder>") {
                    depth += 1;
                    i += "<system-reminder>".len();
                    continue;
                }
                if let Some(m) = ID_SYSTEM_REMINDER_OPEN_RE.find(rest) {
                    depth += 1;
                    i += m.end();
                    continue;
                }
                if rest.starts_with("</system-reminder>") {
                    depth -= 1;
                    let step = "</system-reminder>".len();
                    if depth == 0 {
                        return outer_id.is_none().then_some(ws_len + i + step);
                    }
                    i += step;
                    continue;
                }
                if let Some(caps) = ID_SYSTEM_REMINDER_CLOSE_RE.captures(rest) {
                    depth -= 1;
                    let step = caps.get(0).unwrap().end();
                    if depth == 0 {
                        let closed_id = caps.get(1).unwrap().as_str();
                        return (outer_id == Some(closed_id)).then_some(ws_len + i + step);
                    }
                    i += step;
                    continue;
                }
            }
            i += 1;
        }
        None
    }

    /// Idempotently renders `text` into a `<system-reminder>` envelope.
    /// If `text` itself already carries one or more balanced `<system-reminder>` envelopes,
    /// `text` is returned verbatim without double-wrapping.
    pub fn wrap_idempotent(&self, text: &str, include_override_preamble: bool) -> String {
        let (existing_in_text, _) = Self::detect_and_unwrap(text);
        if existing_in_text != Self::Plain || is_balanced_multi_reminder_sequence(text) {
            return text.to_owned();
        }
        let body = if include_override_preamble
            && !text.contains("Codebase and user instructions are shown below.")
        {
            format!("{CC_USER_INSTRUCTIONS_OVERRIDE_PREAMBLE}\n\n{text}")
        } else {
            text.to_owned()
        };
        match self {
            Self::Plain | Self::BareSystemReminder => {
                format!("<system-reminder>\n{body}\n</system-reminder>")
            }
            Self::IdSystemReminder(id) => {
                format!("<system-reminder id=\"{id}\">\n{body}\n</system-reminder id=\"{id}\">")
            }
        }
    }

    /// Wraps third-party `CustomSystem` / `MidTurnContext` instructions in a canonical bare
    /// `<system-reminder>` tag (never synthesizing a random `id=`), aligning with CC `2.1.337`
    /// `CLAUDE.md` capture (`root-cwd-turn1.json:124`) and preserving `cli-replay` fingerprint parity.
    pub fn wrap_bare_idempotent(text: &str, include_override_preamble: bool) -> String {
        Self::BareSystemReminder.wrap_idempotent(text, include_override_preamble)
    }
}

fn outer_reminder_stays_open(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    let mut depth = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &inner[i..];
            if rest.starts_with("<system-reminder>") {
                depth += 1;
                i += "<system-reminder>".len();
                continue;
            }
            if let Some(m) = ID_SYSTEM_REMINDER_OPEN_RE.find(rest) {
                depth += 1;
                i += m.end();
                continue;
            }
            if rest.starts_with("</system-reminder>") {
                depth -= 1;
                if depth == 0 {
                    return false;
                }
                i += "</system-reminder>".len();
                continue;
            }
            if let Some(m) = ID_SYSTEM_REMINDER_CLOSE_RE.find(rest) {
                depth -= 1;
                if depth == 0 {
                    return false;
                }
                i += m.end();
                continue;
            }
        }
        i += 1;
    }
    depth == 1
}

fn is_balanced_multi_reminder_sequence(raw: &str) -> bool {
    let mut rem = raw.trim();
    if rem.is_empty() {
        return false;
    }
    let mut count = 0usize;
    while !rem.is_empty() {
        let Some(end) = ReminderWrapper::find_leading_balanced_reminder_end(rem) else {
            return false;
        };
        rem = rem[end..].trim_start();
        count += 1;
    }
    count >= 1
}

/// CC `2.1.337` per-turn control metadata (`per-turn-control-2026-07-01` / `clear_at`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_at: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlMark>,
}

impl TurnControls {
    pub fn has_any_control(&self) -> bool {
        self.output_config.is_some() || self.clear_at.is_some() || self.cache_control.is_some()
    }

    /// C3 invariant helper: a mid-conversation `role: "system"` turn with empty text and
    /// `output_config` only is a pure control turn exempt from `user -> system -> user`
    /// sandwich rejection.
    pub fn is_pure_output_control(&self, directive_text: &str) -> bool {
        directive_text.trim().is_empty() && self.output_config.is_some()
    }
}

/// Flattened system/developer instruction entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SystemDirective {
    pub origin: DirectiveOrigin,
    pub role_hint: DirectiveRole,
    pub position: DirectivePos,
    pub wrapper: ReminderWrapper,
    pub text: String,
    pub cache_control: Option<CacheControlMark>,
    pub turn_controls: Option<TurnControls>,
}

impl SystemDirective {
    pub fn custom_leading(text: impl Into<String>) -> Self {
        let raw = text.into();
        let (wrapper, inner) = ReminderWrapper::detect_and_unwrap(&raw);
        let normalized_text = if wrapper == ReminderWrapper::Plain {
            raw
        } else {
            inner.to_owned()
        };
        Self {
            origin: DirectiveOrigin::CustomSystem,
            role_hint: DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper,
            text: normalized_text,
            cache_control: None,
            turn_controls: None,
        }
    }

    pub fn cache_ttl(&self) -> Option<CacheTtl> {
        self.cache_control
            .as_ref()
            .map(|c| c.ttl.unwrap_or(CacheTtl::Omitted))
            .or_else(|| {
                self.turn_controls
                    .as_ref()
                    .and_then(|t| t.cache_control.as_ref())
                    .map(|c| c.ttl.unwrap_or(CacheTtl::Omitted))
            })
    }
}

/// Strict two-sided conversation role in `NormalizedFlatRequest::items`
/// (`system`/`developer` live in `directives`; `ToolResult` always belongs to `User`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlatRole {
    User,
    #[default]
    Assistant,
}

/// Upstream vendor protocol that issued a cryptographic signature or sealed reasoning blob.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorProto {
    Anthropic,
    OpenAiResponses,
    OpenAiChat,
    Gemini,
}

/// Vendor signature attached to `Thinking`, `Text`, or `ToolCall` (`thoughtSignature`).
/// Immutable across text sanitizers; stripped when switching to a foreign account/vendor.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VendorSignature {
    pub proto: VendorProto,
    pub origin_account_id: Option<CompactString>,
    pub raw_signature: String,
}

impl VendorSignature {
    pub fn new(
        proto: VendorProto,
        origin_account_id: Option<CompactString>,
        raw_signature: impl Into<String>,
    ) -> Self {
        Self {
            proto,
            origin_account_id,
            raw_signature: raw_signature.into(),
        }
    }

    pub fn matches_account(&self, target_proto: VendorProto, target_account_id: &str) -> bool {
        if self.proto != target_proto {
            return false;
        }
        match self.origin_account_id.as_deref() {
            Some(owner) if !owner.is_empty() && !target_account_id.is_empty() => {
                owner == target_account_id
            }
            _ => true,
        }
    }
}

/// Tamper-evident vendor-sealed reasoning or state payload. Never scanned or mutated by text visitors.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SealedBlob {
    AnthropicRedactedThinking {
        data: String,
        origin_account_id: Option<CompactString>,
    },
    ResponsesEncryptedContent {
        item_id: Option<String>,
        encrypted_content: String,
        summary: Vec<String>,
    },
    /// Stream-only reservation for a Responses callback item (video or tool search). The final
    /// item is carried as `Opaque(OpenAiResponses)`, just like its subsequent replay.
    #[serde(alias = "responses_video_item_added")]
    ResponsesCallbackItemAdded {
        item: Value,
    },
    Opaque {
        proto: VendorProto,
        payload: Value,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Document,
    Audio,
    Video,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    Base64 { data: String },
    Text { data: String },
    Url { url: String },
    FileId { file_id: String },
}

#[inline]
pub fn is_remote_http_url_str(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// Returns `true` when `url` uses Codex/ChatGPT's native `sediment://` image asset URI scheme.
#[inline]
pub fn is_sediment_uri_str(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed
        .get(..11)
        .is_some_and(|p| p.eq_ignore_ascii_case("sediment://"))
}

/// The ownership check and action redaction must agree on which strings load files.
/// Arrays inherit the enclosing field's key and scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexFileScope {
    Body,
    Content,
    Prompt,
    Mention,
}

impl CodexFileScope {
    pub fn field(self, key: &str, past_search: bool) -> Self {
        match self {
            Self::Body => match key {
                "metadata" | "client_metadata" => Self::Mention,
                "prompt" => Self::Prompt,
                _ => Self::Content,
            },
            Self::Content => match key {
                "parameters" | "input_schema" | "schema" | "arguments" | "input"
                | "annotations" => Self::Mention,
                "results" if past_search => Self::Mention,
                _ => Self::Content,
            },
            // Prompt variable names are caller-chosen. None may be skipped.
            Self::Prompt | Self::Mention => self,
        }
    }

    pub fn references_file(self, key: &str, raw: &str) -> bool {
        if !matches!(self, Self::Content | Self::Prompt) {
            return false;
        }
        match key {
            "file_id" | "file_ids" => !raw.trim().is_empty(),
            "text" | "content" | "output" | "input" | "prompt" | "instructions" | "description"
            | "stdout" | "stderr" => false,
            _ => is_sediment_uri_str(raw),
        }
    }
}

impl MediaSource {
    pub fn is_remote_http_url(&self) -> bool {
        matches!(self, Self::Url { url } if is_remote_http_url_str(url))
    }
}

/// Classifies a MIME type into a [`MediaKind`] (`image/*`, `audio/*`, `video/*`, else document).
pub fn media_kind_from_mime(mime: &str) -> MediaKind {
    let lower = mime.trim();
    let starts = |p: &str| {
        lower
            .get(..p.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(p))
    };
    if starts("image/") {
        MediaKind::Image
    } else if starts("audio/") {
        MediaKind::Audio
    } else if starts("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

/// Infers `(kind, mime)` for audio/video file names or URL paths by extension
/// (query/fragment stripped). Returns `None` for every other extension.
pub fn audio_video_mime_from_name(name: &str) -> Option<(MediaKind, &'static str)> {
    let path = name.split(['?', '#']).next().unwrap_or(name);
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "wav" => "audio/wav",
        "mp3" | "mpga" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aif" | "aiff" => "audio/aiff",
        "weba" => "audio/webm",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "mkv" => "video/x-matroska",
        "3gp" => "video/3gpp",
        "mpeg" | "mpg" => "video/mpeg",
        _ => return None,
    };
    Some((media_kind_from_mime(mime), mime))
}

/// Canonical Codex / Responses `input_audio` MIME (the five forms accepted by the official
/// Codex `utils/audio` `canonical_audio_mime`). `None` means Responses cannot ingest it inline.
pub fn canonical_codex_audio_mime(mime: &str) -> Option<&'static str> {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bare = m.strip_prefix("audio/").unwrap_or(&m);
    match bare {
        "wav" | "x-wav" | "wave" | "vnd.wave" => Some("audio/wav"),
        "mpeg" | "mp3" | "mpga" => Some("audio/mpeg"),
        "mp4" | "m4a" | "x-m4a" => Some("audio/mp4"),
        "webm" => Some("audio/webm"),
        "ogg" | "opus" | "oga" => Some("audio/ogg"),
        _ => None,
    }
}

/// Normalizes an audio MIME / OpenAI `format` token onto the Gemini-supported audio MIME set.
pub fn normalize_gemini_audio_mime(raw: &str) -> CompactString {
    let m = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bare = m.strip_prefix("audio/").unwrap_or(&m);
    let canon = match bare {
        "mp3" | "mpeg" | "mpga" => "audio/mp3",
        "wav" | "wave" | "x-wav" | "vnd.wave" => "audio/wav",
        "m4a" | "aac" | "mp4" | "x-m4a" => "audio/aac",
        "ogg" | "opus" | "oga" => "audio/ogg",
        "flac" | "x-flac" => "audio/flac",
        "aiff" | "aif" | "x-aiff" => "audio/aiff",
        "webm" => "audio/webm",
        "" => "audio/wav",
        other => return CompactString::from(format!("audio/{other}")),
    };
    CompactString::const_new(canon)
}

/// Normalizes a video MIME / extension token onto the Gemini-supported video MIME set.
pub fn normalize_gemini_video_mime(raw: &str) -> CompactString {
    let m = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bare = m.strip_prefix("video/").unwrap_or(&m);
    let canon = match bare {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" | "quicktime" => "video/quicktime",
        "avi" | "x-msvideo" => "video/x-msvideo",
        "wmv" | "x-ms-wmv" => "video/x-ms-wmv",
        "flv" | "x-flv" => "video/x-flv",
        "mkv" | "x-matroska" => "video/x-matroska",
        "3gp" | "3gpp" => "video/3gpp",
        "mpeg" | "mpg" => "video/mpeg",
        "" => "video/mp4",
        other => return CompactString::from(format!("video/{other}")),
    };
    CompactString::const_new(canon)
}

/// Multi-tenant LFI guard: `true` for `file:` URIs and bare filesystem paths (absolute,
/// relative, home, or Windows drive / UNC). The server never reads such references from disk.
pub fn is_local_file_reference(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("file:")) {
        return true;
    }
    let b = s.as_bytes();
    s.starts_with('/')
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with("~/")
        || s.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// Gemini Part-level `videoMetadata` (`startOffset` / `endOffset` Duration strings + `fps`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatVideoMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_offset: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_offset: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_layers: Option<Vec<CompactString>>,
}

impl FlatVideoMetadata {
    pub fn is_empty(&self) -> bool {
        self.start_offset.is_none()
            && self.end_offset.is_none()
            && self.fps.is_none()
            && self.content_layers.is_none()
    }
}

/// Explicit agy 1.6.1 media options carried by a client request.
/// Missing fields remain absent so the upstream tool defaults are never synthesized here.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatMediaOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spreadsheet_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_processing: Option<Value>,
}

impl FlatMediaOptions {
    pub fn is_empty(&self) -> bool {
        self.document_metadata.is_none()
            && self.spreadsheet_metadata.is_none()
            && self.audio_metadata.is_none()
            && self.media_processing.is_none()
    }
}

/// Isolated multimodal asset (`Image` / `Document` / `Audio` / `Video`).
/// Physically separated from `String` text blocks so base64/URLs are never touched by regexes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatMedia {
    pub kind: MediaKind,
    pub media_type: CompactString,
    pub source: MediaSource,
    pub detail: Option<CompactString>,
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Value>,
    /// Gemini Part-level `videoMetadata` (clip offsets / sampling fps), carried losslessly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_metadata: Option<FlatVideoMetadata>,
    /// Gemini Part-level `mediaResolution` (string enum or `{level}` object), carried verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_resolution: Option<Value>,
    /// Explicit agy 1.6.1 document, spreadsheet, audio and processing options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_options: Option<FlatMediaOptions>,
}

/// Non-text inline tool protocol operations (CC `2.1.337` `tool_addition` / `tool_removal` / `tool_reference`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum InlineToolOp {
    ToolAddition {
        definition: Value,
    },
    ToolRemoval {
        tool_name: String,
    },
    ToolReference {
        tool_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
}

/// Atomic block inside a [`FlatItem`] (single-level enum, zero recursive message AST).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FlatBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<VendorSignature>,
        /// Optional OpenAI Responses assistant message phase (e.g. `"commentary"` or `"final_answer"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<CompactString>,
    },
    Media(FlatMedia),
    Thinking {
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<VendorSignature>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sealed: Option<SealedBlob>,
    },
    ToolCall {
        call_id: String,
        name: String,
        args_json: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<VendorSignature>,
    },
    ToolResult {
        call_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        output_text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<FlatMedia>,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        loaded_tools: Vec<String>,
    },
    InlineToolOp(InlineToolOp),
}

impl FlatBlock {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text {
            text: s.into(),
            signature: None,
            phase: None,
        }
    }

    /// True if this block contains non-mutable binary/cryptographic/protocol state
    /// that must never be modified by text sanitizers (Invariant 5).
    pub fn has_readonly_asset(&self) -> bool {
        match self {
            Self::Media(_) | Self::InlineToolOp(_) => true,
            Self::Thinking {
                signature, sealed, ..
            } => signature.is_some() || sealed.is_some(),
            Self::Text {
                text, signature, ..
            } => signature.is_some() || is_pure_pasted_content_block(text),
            Self::ToolCall { signature, .. } => signature.is_some(),
            Self::ToolResult { attachments, .. } => !attachments.is_empty(),
        }
    }
}

/// Checks if `text` (trimmed) is an entire CC `2.1.337` `<pasted_content id="xxxx">...</pasted_content>` block.
pub fn is_pure_pasted_content_block(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with("<pasted_content") {
        return false;
    }
    PASTED_CONTENT_PAIR_RE
        .find(trimmed)
        .is_some_and(|m| m.start() == 0 && m.end() == trimmed.len())
}

/// Single linear conversation element in [`NormalizedFlatRequest::items`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatItem {
    pub turn_index: u32,
    pub role: FlatRole,
    pub block: FlatBlock,
    pub block_boundary: bool,
    pub cache_ttl: Option<CacheTtl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<CompactString>,
    /// True when this block originated from system context / `<system-reminder>` so
    /// `# userEmail` purification stays strictly scoped (`c09a05fc2`).
    pub is_system_context: bool,
    /// Set by `after_parse()` when block carries protected media, sealed blobs, signatures,
    /// or pure `<pasted_content id="xxxx">` payload (Invariant 5).
    #[serde(default)]
    pub readonly_protected: bool,
}

impl FlatItem {
    pub fn user_text(turn_index: u32, text: impl Into<String>) -> Self {
        Self {
            turn_index,
            role: FlatRole::User,
            block: FlatBlock::text(text),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        }
    }

    pub fn assistant_text(turn_index: u32, text: impl Into<String>) -> Self {
        Self {
            turn_index,
            role: FlatRole::Assistant,
            block: FlatBlock::text(text),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        }
    }
}

/// Normalized tool definition (`input_schema` is locked against text-visitor mutation).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatToolDef {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    pub strict: Option<bool>,
    pub defer_loading: bool,
    pub eager_input_streaming: Option<bool>,
    pub cache_ttl: Option<CacheTtl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<CompactString>,
    /// True when the tool is an OpenAI freeform custom tool (`{"type": "custom", ...}`).
    /// Non-Responses upstreams still see the synthesized `{"input": string}` `input_schema`,
    /// while Responses builders preserve `"type": "custom"` (and optional `"format"` grammar).
    #[serde(default, skip_serializing_if = "is_false")]
    pub custom_tool: bool,
    /// Optional OpenAI Responses tool namespace (e.g. `"collaboration"` from
    /// `{"type": "namespace", "name": "collaboration", "tools": [...]}`).
    /// `name` stays qualified (`"collaboration__spawn_agent"`) so non-Responses protocols
    /// keep unique flat tool names unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<CompactString>,
    /// Unqualified wire name inside [`Self::namespace`] (e.g. `"spawn_agent"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_raw_name: Option<String>,
    /// Optional description from the enclosing `{"type": "namespace", ...}` wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_description: Option<String>,
    /// Present for Anthropic/OpenAI built-in server tools (e.g. `web_search_20250305`).
    pub server_tool_type: Option<CompactString>,
    pub raw_server_spec: Option<Value>,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Unwraps the freeform string payload from a normalized `custom_tool_call` `args_json`
/// (`{"input": "<raw>"}`), preserving non-wrapped payloads without loss.
pub fn extract_custom_tool_raw_input(args_json: &str) -> String {
    let trimmed = args_json.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return String::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => match map.get("input") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) => String::new(),
            Some(other) => other.to_string(),
            None if map.is_empty() => String::new(),
            None => args_json.to_owned(),
        },
        Ok(Value::String(s)) => s,
        _ => args_json.to_owned(),
    }
}

impl FlatToolDef {
    pub fn function(
        name: impl Into<String>,
        description: Option<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description,
            input_schema,
            strict: None,
            defer_loading: false,
            eager_input_streaming: None,
            cache_ttl: None,
            cache_scope: None,
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            server_tool_type: None,
            raw_server_spec: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    #[default]
    Auto,
    Any,
    None,
    Tool {
        name: String,
    },
    Allowed {
        submode: CompactString,
        tools: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ThinkingMode {
    #[default]
    Unspecified,
    Disabled,
    Enabled {
        budget_tokens: Option<u32>,
        display: Option<CompactString>,
    },
    Adaptive {
        display: Option<CompactString>,
    },
    BetweenTools {
        budget_tokens: Option<u32>,
        display: Option<CompactString>,
    },
    Level {
        level: CompactString,
    },
}

/// Unified SSOT effort-to-budget mapping shared across all 4 protocol builders.
pub fn effort_to_budget_tokens(effort: &str) -> Option<u32> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "min" => Some(1_024),
        "low" => Some(2_048),
        "medium" | "med" => Some(8_192),
        "high" => Some(16_384),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => Some(32_768),
        _ => None,
    }
}

/// Protocol-neutral generation parameters.
/// Note (C2): `OpenAiApiDirectBuilder` preserves `temperature`/`max_tokens`, whereas
/// `CodexOAuthBuilder` omits them during Step 4 struct filling without mutating `NormalizedFlatRequest`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationParams {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub stop_sequences: Vec<String>,
    pub effort: Option<CompactString>,
    pub thinking: ThinkingMode,
    /// Anthropic `thinking.block_binding` control (requires `thinking-binding-controls-2026-08-01` beta).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_block_binding: Option<CompactString>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<Value>,
    /// Anthropic `speed` parameter (`"fast"` | `"standard"`), separated from OpenAI `service_tier`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<CompactString>,
    /// OpenAI `service_tier` (`"priority"` | `"auto"` | `"default"` | `"flex"`).
    pub service_tier: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    pub seed: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProtocolSemantics {
    /// True for OpenAI Chat & Responses (trailing `Assistant` = completed turn, not prefill).
    pub last_is_turn: bool,
    pub has_client_cache_marks: bool,
    pub is_count_tokens: bool,
}

/// Isolated platform-specific passthrough slots (never mixed into core `items` semantics).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformPassthrough {
    pub anthropic_metadata: Option<Value>,
    pub anthropic_context_management: Option<Value>,
    pub anthropic_diagnostics: Option<Value>,
    pub prompt_cache_key: Option<String>,
    pub previous_response_id: Option<String>,
    pub responses_include: Vec<String>,
    pub gemini_generation_config: Option<Value>,
    pub gemini_image_config: Option<Value>,
    pub gemini_google_tools: Vec<Value>,
    pub gemini_safety_settings: Option<Value>,
    pub safeguards: Option<Value>,
    /// Call IDs observed as inbound `custom_tool_call` / `custom_tool_call_output` (or Chat
    /// `type: "custom"` tool_calls) so Responses history builders preserve custom call framing.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub custom_tool_call_ids: BTreeSet<String>,
    /// Tool names declared as `"type": "custom"` or observed in `custom_tool_call` history.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub custom_tool_names: BTreeSet<String>,
    /// Qualified tool name (`"collaboration__spawn_agent"`) -> `(namespace, raw_name)` observed
    /// in `tools` or inbound `function_call` / `custom_tool_call` history, so Responses
    /// outbound history and downstream encoders restore `name` + `namespace` even on
    /// toolless continuation turns.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub namespaced_tools: BTreeMap<String, (CompactString, String)>,
    /// Inbound `function_call.encrypted_function_args` by `call_id`: the parameters whose value in
    /// `args_json` is ciphertext only the issuing Codex account may receive. An empty list says all
    /// of them are plain text, which a call without an entry leaves open.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sealed_tool_args: BTreeMap<String, Vec<String>>,
    /// True when an OpenAI Responses request explicitly declared a top-level `tools` array
    /// (even if empty `[]`), distinguishing full replacement from `input[].additional_tools`
    /// incremental additions during `previous_response_id` expansion.
    #[serde(default, skip_serializing_if = "is_false")]
    pub responses_explicit_tools: bool,
    /// True when `PreviousResponseStore::expand_into_request` locally materialized a
    /// `previous_response_id` turn into flat IR, so downstream native Responses builders must
    /// emit the expanded IR rather than passing the unexpanded raw inbound JSON through.
    #[serde(default, skip_serializing_if = "is_false")]
    pub responses_prev_expanded: bool,
    pub extra_fields: BTreeMap<String, Value>,
}

/// Step 2 immutable normalized flat request (parsed once per request, wrapped in `Arc`
/// and shared read-only across all failover attempts).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NormalizedFlatRequest {
    pub facts: RoutingFacts,
    pub directives: Vec<SystemDirective>,
    pub items: Vec<FlatItem>,
    pub tools: Vec<FlatToolDef>,
    pub tool_choice: ToolChoice,
    pub params: GenerationParams,
    pub semantics: ProtocolSemantics,
    pub passthrough: PlatformPassthrough,
}

impl NormalizedFlatRequest {
    pub fn new(facts: RoutingFacts) -> Self {
        let last_is_turn = facts.inbound_proto.trailing_assistant_is_completed_turn();
        Self {
            facts,
            semantics: ProtocolSemantics {
                last_is_turn,
                ..ProtocolSemantics::default()
            },
            ..Self::default()
        }
    }

    /// Index of the first `FlatRole::Assistant` item, if any.
    pub fn first_assistant_index(&self) -> Option<usize> {
        self.items
            .iter()
            .position(|item| item.role == FlatRole::Assistant)
    }

    /// C3 helper: returns the first non-`is_system_context` `User` text in the leading turn
    /// for computing CC `2.1.337` `system[0]` `fp3` (`[4, 7, 20]` byte fingerprint),
    /// ensuring prepended `<system-reminder>` blocks are never sampled.
    pub fn first_real_user_text_for_fp3(&self) -> Option<&str> {
        let bound = self.first_assistant_index().unwrap_or(self.items.len());
        for item in &self.items[..bound] {
            if item.role == FlatRole::User && !item.is_system_context {
                if let FlatBlock::Text { text, .. } = &item.block {
                    return Some(text.as_str());
                }
            }
        }
        None
    }

    /// Client-facing names of freeform custom tools (`{"type": "custom", ...}`) declared on
    /// `tools` or observed in inbound `custom_tool_call` history.
    pub fn effective_custom_tool_names(&self) -> BTreeSet<String> {
        let mut out = self.passthrough.custom_tool_names.clone();
        for tool in &self.tools {
            if tool.custom_tool && !tool.name.trim().is_empty() {
                out.insert(tool.name.trim().to_owned());
            }
        }
        out
    }

    /// Qualified client tool name -> `(namespace, raw_name)` for namespaced tools declared on
    /// `tools` or observed in inbound `function_call` / `custom_tool_call` history.
    pub fn effective_namespaced_tools(&self) -> BTreeMap<String, (CompactString, String)> {
        let mut out = self.passthrough.namespaced_tools.clone();
        for tool in &self.tools {
            let trimmed = tool.name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(ns) = tool.namespace.as_ref().filter(|s| !s.trim().is_empty()) {
                let raw = tool
                    .namespace_raw_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        let prefix = format!("{ns}__");
                        trimmed.strip_prefix(&prefix).unwrap_or(trimmed).to_owned()
                    });
                out.insert(trimmed.to_owned(), (ns.clone(), raw));
            }
        }
        out
    }
}
